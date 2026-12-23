// Ported from upstream lymvista/DeskDive (src/daemon/ipc/unix.rs:12-51)
// Client-only Unix-domain socket transport. Production code never binds a listener.

use std::io;
use std::path::{Path, PathBuf};

use tokio::net::UnixStream;

const MAX_SOCKET_PATH_BYTES: usize = if cfg!(target_os = "macos") { 100 } else { 104 };

fn uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX geteuid takes no arguments and cannot fail.
    unsafe { geteuid() }
}

pub(super) fn default_endpoint() -> PathBuf {
    let preferred = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".config").join("deskdive").join("run").join("deskdive.sock"));
    match preferred {
        Some(path) if path.as_os_str().as_encoded_bytes().len() <= MAX_SOCKET_PATH_BYTES => path,
        _ => PathBuf::from(format!("/tmp/deskdive-{}/deskdive.sock", uid())),
    }
}

pub(super) async fn connect(endpoint: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(endpoint).await?;
    if stream.peer_cred()?.uid() != uid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}
