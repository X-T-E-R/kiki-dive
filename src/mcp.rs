//! MCP protocol over JSON-RPC on stdio, byte streams and daemon IPC.
//!
//! There is one protocol implementation: `rmcp_adapter`, built on
//! `rmcp = "3.5.1"` (locked 3.16.0) and its `async_rw` transport. It serves
//! stdio, [`serve_rw`] / [`serve_rw_attached`] and [`serve_rw_over_ipc`], and
//! adds only the host-specific bounded queue (1 active + 32 pending, overflow
//! `-32003`), out-of-band `session_stop` and targeted `notifications/cancelled`
//! contracts.
//!
//! - `tools`: tool schemas, request parsing and tool execution;
//! - `response`: JSON-RPC error mapping and tool result envelopes;
//! - `rmcp_adapter`: the rmcp server, transport bridge and admission gate.
use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncWrite};

use crate::{
    control::{ControlError, ControlHandle},
    daemon::DaemonIpc,
    host::{HostError, IpcHost, LocalHost},
};

mod response;
mod rmcp_adapter;
mod tools;

/// Injected targeted-cancellation hook for MCP `notifications/cancelled`.
pub use rmcp_adapter::RequestCanceller;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP is unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Host(#[from] HostError),
}

/// All desktop requests go through the owner. Stdout is reserved for JSON-RPC.
pub async fn serve_stdio(host: &LocalHost) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged(
        Arc::new(host.clone()),
        None,
        rmcp_adapter::CancelHook::noop(),
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await
}

/// Stdio entry point with a targeted-cancellation hook for `notifications/cancelled`.
pub async fn serve_stdio_with_canceller(host: &LocalHost, canceller: &dyn RequestCanceller) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged_with_canceller(
        Arc::new(host.clone()),
        None,
        tokio::io::stdin(),
        tokio::io::stdout(),
        canceller,
    )
    .await
}

/// Resident-daemon IPC stdio entry point (dynamically exposes Operator tools when daemon advertises v1).
pub async fn serve_stdio_over_ipc(host: &IpcHost) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged(
        Arc::new(host.clone()),
        Some(host.ipc()),
        rmcp_adapter::CancelHook::noop(),
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await
}

/// Serve the rmcp stdio adapter backed by the same `ControlHandle` owner.
pub async fn serve_rmcp_stdio(control: ControlHandle) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged(
        Arc::new(LocalHost::new(control)),
        None,
        rmcp_adapter::CancelHook::noop(),
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await
}

/// Run the stdio protocol on any pair of asynchronous streams.
pub async fn serve_rw(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged(
        Arc::new(LocalHost::new(control)),
        None,
        rmcp_adapter::CancelHook::noop(),
        reader,
        writer,
    )
    .await
}

/// Stream entry point with a targeted-cancellation hook for `notifications/cancelled`.
pub async fn serve_rw_with_canceller(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    canceller: &dyn RequestCanceller,
) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged_with_canceller(
        Arc::new(LocalHost::new(control)),
        None,
        reader,
        writer,
        canceller,
    )
    .await
}

pub use serve_rw as serve_rw_attached;

pub async fn serve_rw_over_ipc(
    ipc: Arc<dyn DaemonIpc>,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    rmcp_adapter::serve_bridged(
        Arc::new(IpcHost::new(Arc::clone(&ipc))),
        Some(ipc),
        rmcp_adapter::CancelHook::noop(),
        reader,
        writer,
    )
    .await
}
