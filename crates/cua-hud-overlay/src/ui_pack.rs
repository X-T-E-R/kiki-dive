//! Tier-1 zero-code UI style pack loader (`<config_dir>/ui-packs/<pack-id>/manifest.json`).
//!
//! Enforces the same symlink-escape prevention and byte limits as `SkinCatalog`.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tiny_skia::Color;

pub const MAX_UI_PACKS: usize = 64;
pub const MAX_PACK_MANIFEST_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiPackStyle {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_fill_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_stroke_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keycap_bg_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keycap_fg_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_hold_ms: Option<u32>,
}

impl UiPackStyle {
    #[must_use]
    pub fn parse_hex(hex: &str) -> Option<Color> {
        let s = hex.trim().strip_prefix('#')?;
        if s.len() != 6 {
            return None;
        }
        let r = u8::from_str_radix(&s[0..2], 16).ok()?;
        let g = u8::from_str_radix(&s[2..4], 16).ok()?;
        let b = u8::from_str_radix(&s[4..6], 16).ok()?;
        Some(Color::from_rgba8(r, g, b, 255))
    }
}

pub struct UiPackLoader {
    root: PathBuf,
}

impl UiPackLoader {
    pub fn new(config_dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = config_dir.as_ref();
        if !dir.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "config_dir must be absolute",
            ));
        }
        Ok(Self {
            root: dir.join("ui-packs"),
        })
    }

    fn checked_root(&self) -> io::Result<PathBuf> {
        let parent = self
            .root
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent dir"))?;
        let root = parent.canonicalize()?.join("ui-packs");
        if !root.symlink_metadata()?.is_dir() || root.canonicalize()? != root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ui-packs must be a direct non-symlink directory",
            ));
        }
        Ok(root)
    }

    pub fn list(&self) -> io::Result<Vec<UiPackStyle>> {
        let entries = match self.checked_root().and_then(fs::read_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for entry in entries.take(MAX_UI_PACKS) {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if let Some(id) = entry.file_name().to_str()
                && let Some(style) = self.load(id)
            {
                out.push(style);
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    #[must_use]
    pub fn load(&self, pack_id: &str) -> Option<UiPackStyle> {
        if pack_id.is_empty()
            || pack_id.len() > 48
            || !pack_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        let pack_dir = self.checked_root().ok()?.join(pack_id);
        if !pack_dir.symlink_metadata().ok()?.is_dir() || pack_dir.canonicalize().ok()? != pack_dir {
            return None;
        }
        let manifest_path = pack_dir.join("manifest.json");
        let meta = manifest_path.symlink_metadata().ok()?;
        if !meta.is_file()
            || meta.len() > MAX_PACK_MANIFEST_BYTES as u64
            || manifest_path.canonicalize().ok()? != manifest_path
        {
            return None;
        }
        let file = fs::File::open(&manifest_path).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_PACK_MANIFEST_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_PACK_MANIFEST_BYTES {
            return None;
        }
        let style: UiPackStyle = serde_json::from_slice(&bytes).ok()?;
        (style.schema_version == 1 && style.id == pack_id).then_some(style)
    }
}
