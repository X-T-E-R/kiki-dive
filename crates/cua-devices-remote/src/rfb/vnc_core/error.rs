//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/error.rs`, trimmed to the subset used by the RFB
//! client adapter (no TLS/VeNCrypt/Apple SRP/remote-core coupling).

use std::io;

/// Result alias used throughout the ported core.
pub type Result<T> = std::result::Result<T, VncError>;

#[derive(Debug, thiserror::Error)]
pub enum VncError {
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),

    #[error("connection closed by peer")]
    ConnectionClosed,

    #[error("connection timed out")]
    Timeout,

    #[error("unsupported RFB protocol version: {0}")]
    UnsupportedVersion(String),

    #[error("malformed protocol data: {0}")]
    Protocol(String),

    #[error("unsupported encoding: {0}")]
    UnsupportedEncoding(i32),

    #[error("decoder error in {encoding}: {message}")]
    Decode {
        encoding: &'static str,
        message: String,
    },

    #[error("no mutually supported security type (server offered: {0:?})")]
    NoSupportedSecurityType(Vec<u8>),

    #[error("unsupported security type: {0}")]
    UnsupportedSecurityType(u8),

    /// Authentication was rejected by the server. NEVER auto-retried.
    #[error("authentication failed: {0}")]
    AuthFailed(String),

    /// Credentials are required but were not supplied.
    #[error("credentials required: {0}")]
    CredentialsRequired(String),
}

impl VncError {
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            VncError::Io(_) | VncError::ConnectionClosed | VncError::Timeout
        )
    }
}
