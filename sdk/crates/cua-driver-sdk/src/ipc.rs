// Ported from upstream lymvista/DeskDive (src/daemon/ipc.rs:186-313) and
// upstream lymvista/DeskDive (src/daemon/ipc/{windows,unix}.rs:45-51,177-197)
// Client-only adaptation for the RustCUA SDK. Production code here only connects
// to the E1 service: it never binds a listener or opens a named pipe server.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cua_contract::{CoreIpcRequest, CoreIpcResponse, IpcWireEnvelope};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::DriverError;

#[cfg(unix)]
#[path = "ipc/unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "ipc/windows.rs"]
mod transport;

pub const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const MAX_REQUEST: usize = 1024 * 1024;
pub(crate) const MAX_RESPONSE: usize = 64 * 1024 * 1024;

/// Local endpoint used by the RustCUA E1 service, matching
/// `src/daemon/ipc.rs::default_ipc_endpoint`.
pub fn default_ipc_endpoint() -> PathBuf {
    transport::default_endpoint()
}

/// Loopback IPC client for `IpcWireEnvelope<CoreIpcRequest>` /
/// `CoreIpcResponse`. One connection carries one request and one response.
#[derive(Clone, Debug)]
pub struct CoreIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
}

impl CoreIpcClient {
    pub fn new(endpoint: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: IPC_CLIENT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn connect_default() -> Self {
        Self::new(default_ipc_endpoint())
    }

    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    pub fn endpoint_display(&self) -> String {
        self.endpoint.display().to_string()
    }

    /// Send one core request to the E1 service and wait for one response.
    pub async fn request(&self, request: CoreIpcRequest) -> Result<CoreIpcResponse, DriverError> {
        let endpoint = self.endpoint_display();
        let exchange = self.exchange(request);
        match tokio::time::timeout(self.timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(DriverError::RuntimeUnavailable {
                endpoint,
                reason: format!("IPC request timed out after {} ms", self.timeout.as_millis()),
            }),
        }
    }

    async fn exchange(&self, request: CoreIpcRequest) -> Result<CoreIpcResponse, DriverError> {
        let endpoint = self.endpoint_display();
        let unavailable = |reason: String| DriverError::RuntimeUnavailable {
            endpoint: endpoint.clone(),
            reason,
        };
        let mut stream = transport::connect(&self.endpoint)
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        let wire = IpcWireEnvelope::new(request);
        send(&mut stream, &wire, MAX_REQUEST).await.map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidInput {
                DriverError::Protocol {
                    reason: error.to_string(),
                }
            } else {
                unavailable(error.to_string())
            }
        })?;
        let bytes = receive_bytes(&mut stream, MAX_RESPONSE).await.map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData {
                DriverError::Protocol {
                    reason: error.to_string(),
                }
            } else {
                unavailable(error.to_string())
            }
        })?;
        rmp_serde::from_slice::<CoreIpcResponse>(&bytes).map_err(|error| DriverError::Protocol {
            reason: format!("decode CoreIpcResponse: {error}"),
        })
    }
}

/// Compatibility alias used by hosts that treat the SDK client as the local
/// transport client.
pub type LocalIpcClient = CoreIpcClient;

// One big-endian u32 length and one MessagePack object per direction, matching
// `src/daemon/ipc.rs::send` / `receive_bytes`.
pub(crate) async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let bytes = rmp_serde::to_vec_named(value).map_err(io::Error::other)?;
    if bytes.len() > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "IPC frame too large"));
    }
    let length = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "IPC frame length exceeds u32::MAX"))?;
    stream.write_u32(length).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

pub(crate) async fn receive_bytes(stream: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let length = stream.read_u32().await? as usize;
    if length > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC frame too large"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}
