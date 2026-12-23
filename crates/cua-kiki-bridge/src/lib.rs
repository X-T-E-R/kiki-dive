//! Form A thin bridge (`cua-kiki-bridge`): a model-free, recording-free process
//! that either speaks the Kiki driver stdio JSON-RPC protocol or exposes the
//! keyless stdio MCP subset, backed by the E1 core IPC service or an embedded
//! `CoreControlHandle` + `DesktopBackend`.
//!
//! Ported from integrations/kiki-cua/lib/win32-bridge.mjs:29-329 (Kiki driver
//! wire), src/daemon/ipc.rs:186-313 (framed IPC client wire) and
//! src/mcp.rs:52-129 (stdio MCP error and out-of-band stop conventions).

pub mod backend;
pub mod protocol;
