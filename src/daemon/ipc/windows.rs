use std::{
    ffi::{CStr, c_void},
    io,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    ptr::null_mut,
    time::Duration,
};

use tokio::{
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
    task::JoinSet,
};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE, LocalFree};

use super::InstanceMetadata;

// SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION: a compromised pipe server
// may only identify the client, never impersonate it. Local constants because
// the crate does not enable windows-sys's Win32_Security feature.
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetTokenInformation(token: HANDLE, class: i32, data: *mut c_void, size: u32, used: *mut u32) -> i32;
    fn ConvertSidToStringSidA(sid: *mut c_void, text: *mut *mut u8) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorA(
        sddl: *const u8,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: HANDLE,
        kind: i32,
        info: u32,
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
    fn GetNamedPipeClientProcessId(pipe: HANDLE, client_process_id: *mut u32) -> i32;
}

pub(super) fn peer_pid(pipe: &NamedPipeServer) -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is an open connected NamedPipeServer handle and `pid` is a valid out pointer.
    let ok = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) };
    (ok != 0 && pid != 0).then_some(pid)
}

fn with_user_sid<T>(f: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
    const TOKEN_USER: i32 = 1;
    // GetCurrentProcessToken() is an inline SDK pseudo-handle.
    const PROCESS_TOKEN: HANDLE = -4isize as HANDLE;
    // TOKEN_USER begins with the SID pointer and is followed by its SID
    // (SECURITY_MAX_SID_SIZE = 68). Use pointer-aligned storage.
    let mut data = [0usize; 2 + 68usize.div_ceil(size_of::<usize>())];
    let mut used = 0;
    // SAFETY: The aligned buffer covers both fields and remains live through f.
    unsafe {
        if GetTokenInformation(
            PROCESS_TOKEN,
            TOKEN_USER,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut used,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        f(*data.as_ptr().cast::<*mut c_void>())
    }
}

pub(super) fn user_sid() -> io::Result<String> {
    with_user_sid(|sid| {
        let mut text = null_mut();
        // SAFETY: sid is valid for this call. Win32 allocates a NUL-terminated
        // SID string, released immediately after constructing the SDDL.
        unsafe {
            if ConvertSidToStringSidA(sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let user = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
            LocalFree(text.cast());
            Ok(user)
        }
    })
}

fn create(endpoint: &Path, sddl: &str, first: bool) -> io::Result<NamedPipeServer> {
    let mut attrs = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        descriptor: null_mut(),
        inherit_handle: 0,
    };
    // SAFETY: bind supplies NUL-terminated SDDL. Both attrs and its
    // self-relative descriptor remain valid until CreateNamedPipe returns.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorA(sddl.as_ptr(), 1, &mut attrs.descriptor, null_mut())
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(endpoint, (&raw mut attrs).cast());
        LocalFree(attrs.descriptor);
        result
    }
}

const LISTEN_BACKLOG: usize = 8;

pub(super) struct Listener {
    endpoint: PathBuf,
    sddl: String,
    accepting: JoinSet<io::Result<NamedPipeServer>>,
}

impl Listener {
    pub(super) fn bind(endpoint: PathBuf, _: &InstanceMetadata) -> io::Result<Self> {
        let user = user_sid()?;
        let sddl = format!("O:{user}D:P(A;;GA;;;{user})\0");
        let first = create(&endpoint, &sddl, true)?;
        let mut listener = Self {
            endpoint,
            sddl,
            accepting: JoinSet::new(),
        };
        listener.listen_on(first);
        listener.refill()?;
        Ok(listener)
    }

    fn listen_on(&mut self, pipe: NamedPipeServer) {
        self.accepting.spawn(async move {
            pipe.connect().await?;
            Ok(pipe)
        });
    }

    fn refill(&mut self) -> io::Result<()> {
        while self.accepting.len() < LISTEN_BACKLOG {
            let pipe = create(&self.endpoint, &self.sddl, false)?;
            self.listen_on(pipe);
        }
        Ok(())
    }

    /// Fails for one broken instance or when no instance can be created at
    /// all; either way the next call refills the pool, so callers may retry.
    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let refilled = self.refill();
        let Some(joined) = self.accepting.join_next().await else {
            return Err(refilled.err().unwrap_or_else(|| {
                io::Error::other("named pipe accept pool unexpectedly empty")
            }));
        };
        let connected = joined.map_err(io::Error::other)??;
        // This client is already connected: a failed replacement must not drop it.
        let _ = self.refill();
        Ok(connected)
    }
}

fn check_owner(pipe: &NamedPipeClient) -> io::Result<()> {
    const SE_KERNEL_OBJECT: i32 = 6;
    const OWNER_SECURITY_INFORMATION: u32 = 1;
    with_user_sid(|sid| {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: The handle stays open. The returned SID belongs to descriptor
        // and is compared before the allocation is released.
        unsafe {
            let error = GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            );
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let verdict = if owner.is_null() {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "named pipe endpoint has no owner SID",
                ))
            } else if EqualSid(owner, sid) == 0 {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "named pipe endpoint is owned by another user",
                ))
            } else {
                Ok(())
            };
            LocalFree(descriptor);
            verdict
        }
    })
}

pub(super) async fn connect(endpoint: &Path) -> io::Result<NamedPipeClient> {
    if !endpoint.starts_with(r"\\.\pipe") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION);
    let mut attempts = 0u32;
    loop {
        match options.open(endpoint) {
            Ok(pipe) => {
                check_owner(&pipe)?;
                return Ok(pipe);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && tokio::time::Instant::now() < deadline => {
                attempts = attempts.saturating_add(1);
                if attempts <= 2 {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    fn test_pipe(label: &str) -> PathBuf {
        PathBuf::from(format!(
            r"\\.\pipe\deskdive-test-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ))
    }

    fn metadata() -> InstanceMetadata {
        InstanceMetadata {
            pid: std::process::id(),
            nonce: Uuid::new_v4(),
            protocol_version: cua_contract::IPC_PROTOCOL_VERSION,
        }
    }

    #[tokio::test]
    async fn first_pipe_instance_rejects_second_listener_on_same_name() {
        let endpoint = test_pipe("exclusive");
        let meta = metadata();
        let first = Listener::bind(endpoint.clone(), &meta).unwrap();
        let error = match Listener::bind(endpoint, &meta) {
            Ok(_) => panic!("second listener must not claim an owned pipe"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        drop(first);
    }

    #[tokio::test]
    async fn a_failed_instance_is_replaced_on_the_next_accept() {
        let endpoint = test_pipe("refill");
        let mut listener = Listener::bind(endpoint.clone(), &metadata()).unwrap();
        listener
            .accepting
            .spawn(async { Err(io::ErrorKind::BrokenPipe.into()) });
        assert!(listener.accept().await.is_err());
        let (server, client) = tokio::join!(listener.accept(), connect(&endpoint));
        server.unwrap();
        client.unwrap();

        // Every instance gone, and closed: a client cannot reach an old one.
        listener.accepting.shutdown().await;
        let (server, client) = tokio::join!(listener.accept(), connect(&endpoint));
        server.unwrap();
        client.unwrap();
    }

    #[tokio::test]
    async fn connect_validates_owner_and_round_trips_bytes() {
        let endpoint = test_pipe("owner");
        let meta = metadata();
        let mut listener = Listener::bind(endpoint.clone(), &meta).unwrap();
        let accept = tokio::spawn(async move { listener.accept().await });
        let mut client = connect(&endpoint).await.unwrap();
        check_owner(&client).unwrap();
        let mut server = accept.await.unwrap().unwrap();
        client.write_all(b"ping").await.unwrap();
        client.flush().await.unwrap();
        let mut request = [0u8; 4];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"ping");
        server.write_all(b"pong").await.unwrap();
        server.flush().await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");
    }
}
