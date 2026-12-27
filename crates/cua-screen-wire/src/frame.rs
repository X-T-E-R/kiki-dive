//! Pure `dive.screen.v2` 32-byte Big-Endian media frame header codec and packet framing.
//!
//! Wire layout (63A §6.1):
//! ```text
//! Offset  Size  Field
//! 0       2     magic        = *b"KD"
//! 2       1     version      = 2
//! 3       1     kind         (MediaKind: 1=Jpeg, 2=Png, 3=H264AnnexB, 4=RectV1, 5=RgbaRaw)
//! 4       2     flags        (bit0=CONFIG, bit1=KEYFRAME, bit2=FULL_FRAME, bit3=FRAGMENT_END)
//! 6       2     header_bytes = 32
//! 8       4     epoch        u32 BE
//! 12      4     geometry_rev u32 BE
//! 16      4     seq          u32 BE
//! 20      4     base_seq     u32 BE
//! 24      8     pts_us       u64 BE
//! ```
//! Payload bytes follow immediately (outer framing carries total byte length).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub const DIVE_SCREEN_MAGIC: [u8; 2] = *b"KD";
pub const DIVE_SCREEN_VERSION: u8 = 2;
pub const DIVE_SCREEN_HEADER_BYTES: u16 = 32;

/// Alias for [`DIVE_SCREEN_MAGIC`] for lightweight wire consumers.
pub const SCREEN_MAGIC: [u8; 2] = DIVE_SCREEN_MAGIC;
/// Alias for [`DIVE_SCREEN_VERSION`] for lightweight wire consumers.
pub const SCREEN_VERSION: u8 = DIVE_SCREEN_VERSION;
/// Fixed header byte length as `usize` (`32`).
pub const SCREEN_HEADER_LEN: usize = DIVE_SCREEN_HEADER_BYTES as usize;

/// Media flag bits carried in the 32-byte `dive.screen.v2` header.
pub mod media_flags {
    pub const NONE: u16 = 0;
    pub const CONFIG: u16 = 1 << 0;
    pub const KEYFRAME: u16 = 1 << 1;
    pub const FULL_FRAME: u16 = 1 << 2;
    pub const FRAGMENT_END: u16 = 1 << 3;
}

/// Wire media codec tag inside the 32-byte `dive.screen.v2` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum MediaKind {
    Jpeg = 1,
    Png = 2,
    H264AnnexB = 3,
    RectV1 = 4,
    RgbaRaw = 5,
}

impl MediaKind {
    pub fn from_u8(raw: u8) -> Result<Self, StreamFrameError> {
        match raw {
            1 => Ok(Self::Jpeg),
            2 => Ok(Self::Png),
            3 => Ok(Self::H264AnnexB),
            4 => Ok(Self::RectV1),
            5 => Ok(Self::RgbaRaw),
            other => Err(StreamFrameError::UnknownKind(other)),
        }
    }

    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::H264AnnexB => "h264-annexb",
            Self::RectV1 => "rect-v1",
            Self::RgbaRaw => "rgba-raw",
        }
    }
}

/// Errors decoding or validating a `dive.screen.v2` 32-byte binary frame header.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum StreamFrameError {
    #[error("dive.screen.v2 frame too short: {len} bytes (need at least 32)")]
    TooShort { len: usize },
    #[error("invalid dive.screen.v2 magic: {0:?}")]
    InvalidMagic([u8; 2]),
    #[error("unsupported dive.screen.v2 version: {0} (expected 2)")]
    UnsupportedVersion(u8),
    #[error("invalid dive.screen.v2 header_bytes: {0} (expected 32)")]
    InvalidHeaderBytes(u16),
    #[error("unknown dive.screen.v2 media kind: {0}")]
    UnknownKind(u8),
}

/// Fixed 32-byte Big-Endian `dive.screen.v2` media frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenFrameHeader {
    pub magic: [u8; 2],
    pub version: u8,
    pub kind: MediaKind,
    pub flags: u16,
    pub header_bytes: u16,
    pub epoch: u32,
    pub geometry_rev: u32,
    pub seq: u32,
    pub base_seq: u32,
    pub pts_us: u64,
}

impl ScreenFrameHeader {
    #[must_use]
    pub const fn new(
        kind: MediaKind,
        flags: u16,
        epoch: u32,
        geometry_rev: u32,
        seq: u32,
        base_seq: u32,
        pts_us: u64,
    ) -> Self {
        Self {
            magic: DIVE_SCREEN_MAGIC,
            version: DIVE_SCREEN_VERSION,
            kind,
            flags,
            header_bytes: DIVE_SCREEN_HEADER_BYTES,
            epoch,
            geometry_rev,
            seq,
            base_seq,
            pts_us,
        }
    }

    /// Encode into the canonical 32-byte Big-Endian wire header.
    #[must_use]
    pub fn encode(&self) -> [u8; SCREEN_HEADER_LEN] {
        let mut out = [0u8; SCREEN_HEADER_LEN];
        out[0..2].copy_from_slice(&self.magic);
        out[2] = self.version;
        out[3] = self.kind as u8;
        out[4..6].copy_from_slice(&self.flags.to_be_bytes());
        out[6..8].copy_from_slice(&self.header_bytes.to_be_bytes());
        out[8..12].copy_from_slice(&self.epoch.to_be_bytes());
        out[12..16].copy_from_slice(&self.geometry_rev.to_be_bytes());
        out[16..20].copy_from_slice(&self.seq.to_be_bytes());
        out[20..24].copy_from_slice(&self.base_seq.to_be_bytes());
        out[24..32].copy_from_slice(&self.pts_us.to_be_bytes());
        out
    }

    /// Decode and strictly validate a 32-byte Big-Endian wire header.
    pub fn decode(bytes: &[u8]) -> Result<Self, StreamFrameError> {
        if bytes.len() < SCREEN_HEADER_LEN {
            return Err(StreamFrameError::TooShort { len: bytes.len() });
        }
        let magic = [bytes[0], bytes[1]];
        if magic != DIVE_SCREEN_MAGIC {
            return Err(StreamFrameError::InvalidMagic(magic));
        }
        let version = bytes[2];
        if version != DIVE_SCREEN_VERSION {
            return Err(StreamFrameError::UnsupportedVersion(version));
        }
        let kind = MediaKind::from_u8(bytes[3])?;
        let flags = u16::from_be_bytes([bytes[4], bytes[5]]);
        let header_bytes = u16::from_be_bytes([bytes[6], bytes[7]]);
        if header_bytes != DIVE_SCREEN_HEADER_BYTES {
            return Err(StreamFrameError::InvalidHeaderBytes(header_bytes));
        }
        let epoch = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let geometry_rev = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let seq = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let base_seq = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        let pts_us = u64::from_be_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]);
        Ok(Self {
            magic,
            version,
            kind,
            flags,
            header_bytes,
            epoch,
            geometry_rev,
            seq,
            base_seq,
            pts_us,
        })
    }

    #[must_use]
    pub const fn is_config_or_keyframe(&self) -> bool {
        (self.flags & (media_flags::CONFIG | media_flags::KEYFRAME)) != 0
    }

    #[must_use]
    pub const fn is_keyframe(&self) -> bool {
        (self.flags & media_flags::KEYFRAME) != 0
    }

    #[must_use]
    pub const fn has_config(&self) -> bool {
        (self.flags & media_flags::CONFIG) != 0
    }

    #[must_use]
    pub const fn is_full_frame(&self) -> bool {
        (self.flags & media_flags::FULL_FRAME) != 0
    }
}

/// Complete `dive.screen.v2` media packet with zero-copy shared payload bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenFramePacket {
    pub header: ScreenFrameHeader,
    pub payload: Arc<[u8]>,
}

impl ScreenFramePacket {
    #[must_use]
    pub fn to_wire_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SCREEN_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn from_wire_bytes(bytes: &[u8]) -> Result<Self, StreamFrameError> {
        let header = ScreenFrameHeader::decode(bytes)?;
        let payload = Arc::from(&bytes[SCREEN_HEADER_LEN..]);
        Ok(Self { header, payload })
    }
}

/// Canonical wire epoch conversion shared across `ScreenReady`, `ScreenLost`,
/// `ScreenMeta`, and `ScreenFrameHeader`.
///
/// Saturates at `u32::MAX` so all four surfaces ALWAYS agree identically even
/// when `connection_generation > u32::MAX`.
#[must_use]
pub const fn generation_to_wire_epoch(generation: u64) -> u32 {
    if generation > u32::MAX as u64 {
        u32::MAX
    } else {
        generation as u32
    }
}
