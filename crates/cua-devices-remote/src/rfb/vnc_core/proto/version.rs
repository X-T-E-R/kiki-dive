//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/proto/version.rs`.
//!
//! RFB protocol version handshake (RFC 6143 §7.1.1).

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::rfb::vnc_core::error::{Result, VncError};

/// The RFB protocol versions we implement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProtocolVersion {
    V3_3,
    V3_7,
    V3_8,
}

impl ProtocolVersion {
    pub const fn major(self) -> u16 {
        3
    }

    pub const fn minor(self) -> u16 {
        match self {
            ProtocolVersion::V3_3 => 3,
            ProtocolVersion::V3_7 => 7,
            ProtocolVersion::V3_8 => 8,
        }
    }

    /// The 12-byte wire banner for this version.
    pub const fn banner(self) -> [u8; 12] {
        match self {
            ProtocolVersion::V3_3 => *b"RFB 003.003\n",
            ProtocolVersion::V3_7 => *b"RFB 003.007\n",
            ProtocolVersion::V3_8 => *b"RFB 003.008\n",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            ProtocolVersion::V3_3 => "3.3",
            ProtocolVersion::V3_7 => "3.7",
            ProtocolVersion::V3_8 => "3.8",
        }
    }
}

impl std::fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of parsing the server's version banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedVersion {
    pub version: ProtocolVersion,
    pub is_apple_screen_sharing: bool,
    pub server_major: u16,
    pub server_minor: u16,
}

impl NegotiatedVersion {
    pub fn client_reply(&self) -> [u8; 12] {
        self.version.banner()
    }
}

fn parse_u16_field(digits: &[u8]) -> Option<u16> {
    let mut v: u16 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u16)?;
    }
    Some(v)
}

/// Parse the server's 12-byte `RFB xxx.yyy\n` banner.
pub fn parse_server_banner(banner: &[u8; 12]) -> Result<NegotiatedVersion> {
    let bad = || VncError::UnsupportedVersion(String::from_utf8_lossy(banner).trim_end().to_string());

    if &banner[0..4] != b"RFB " || banner[7] != b'.' || banner[11] != b'\n' {
        return Err(bad());
    }
    let major = parse_u16_field(&banner[4..7]).ok_or_else(bad)?;
    let minor = parse_u16_field(&banner[8..11]).ok_or_else(bad)?;

    let (version, apple) = match (major, minor) {
        (3, 889) => (ProtocolVersion::V3_8, true),
        (3, m) if m >= 8 => (ProtocolVersion::V3_8, false),
        (3, 7) => (ProtocolVersion::V3_7, false),
        (3, m) if m >= 3 => (ProtocolVersion::V3_3, false),
        (m, _) if m > 3 => (ProtocolVersion::V3_8, false),
        _ => return Err(bad()),
    };

    Ok(NegotiatedVersion {
        version,
        is_apple_screen_sharing: apple,
        server_major: major,
        server_minor: minor,
    })
}

/// Perform the version handshake: read the server banner, reply with ours.
pub async fn negotiate<S>(stream: &mut S) -> Result<NegotiatedVersion>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut banner = [0u8; 12];
    stream.read_exact(&mut banner).await.map_err(map_eof)?;
    let negotiated = parse_server_banner(&banner)?;
    stream.write_all(&negotiated.client_reply()).await?;
    stream.flush().await?;
    Ok(negotiated)
}

pub(crate) fn map_eof(e: std::io::Error) -> VncError {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        VncError::ConnectionClosed
    } else {
        VncError::Io(e)
    }
}

