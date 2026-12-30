//! GGUF capability probing and local model import (link or copy).
//!
//! The GGUF header reader is a source-level port of Handy's
//! `managers/gguf_meta.rs` + `managers/model_capabilities.rs`
//! (snapshot `da0efb5`, MIT). It parses only the metadata KV block before the
//! tensor data and stops once every wanted key has been read, so large
//! tokenizer arrays never get materialized.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, ImportLocalReceipt, ImportLocalVoiceModelRequest, InputCapability,
    InstalledFileRecord, InstalledPackageReceipt, LayoutEntry, LocalImportHandling,
    MappingSlotPrompt, ModelCapabilities, OutputCapability, PackageOwnership, PackageRef,
    VerificationLevel, VoiceError,
};
use kiki_dive_runtime::models::voice::receipts::{
    list_installed_receipts, write_receipt_atomic, VoiceStoragePaths,
};
use sha2::{Digest, Sha256};

use super::catalog::{ENGINE_AUDIO_CPP, ENGINE_SHERPA, ENGINE_TRANSCRIBE_CPP, HOST_TARGET};
use super::downloader::sha256_file;

// ═════════════════════════ GGUF metadata reader ═════════════════════════

/// GGUF magic: the ASCII bytes "GGUF" read as a little-endian u32.
const GGUF_MAGIC: u32 = 0x4655_4747;

const T_UINT8: u32 = 0;
const T_INT8: u32 = 1;
const T_UINT16: u32 = 2;
const T_INT16: u32 = 3;
const T_UINT32: u32 = 4;
const T_INT32: u32 = 5;
const T_FLOAT32: u32 = 6;
const T_BOOL: u32 = 7;
const T_STRING: u32 = 8;
const T_ARRAY: u32 = 9;
const T_UINT64: u32 = 10;
const T_INT64: u32 = 11;
const T_FLOAT64: u32 = 12;

const MAX_STRING_LEN: usize = 64 * 1024 * 1024;
const MAX_ARRAY_LEN: u64 = 16 * 1024 * 1024;
const MAX_STORED_ARRAY_LEN: u64 = 4096;
const MAX_KV_COUNT: u64 = 1_000_000;

/// First header read window; grows geometrically up to `MAX_HEADER_READ`.
const HEADER_READ_START: u64 = 64 * 1024;
const MAX_HEADER_READ: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum GgufValue {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    F32(f32),
    F64(f64),
    Bool(bool),
    String(String),
    Array(Vec<GgufValue>),
}

impl GgufValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            GgufValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            GgufValue::Bool(b) => Some(*b),
            GgufValue::U8(v) => Some(*v != 0),
            GgufValue::I8(v) => Some(*v != 0),
            GgufValue::U32(v) => Some(*v != 0),
            GgufValue::I32(v) => Some(*v != 0),
            _ => None,
        }
    }

    pub fn as_string_array(&self) -> Option<Vec<String>> {
        match self {
            GgufValue::Array(items) => items.iter().map(|v| v.as_str().map(str::to_string)).collect(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct GgufMetadata {
    pub kv: HashMap<String, GgufValue>,
}

impl GgufMetadata {
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.kv.get(key).and_then(GgufValue::as_str)
    }
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.kv.get(key).and_then(GgufValue::as_bool)
    }
    pub fn get_string_array(&self, key: &str) -> Option<Vec<String>> {
        self.kv.get(key).and_then(GgufValue::as_string_array)
    }
}

#[derive(Debug)]
pub enum GgufError {
    NotGguf,
    UnsupportedVersion(u32),
    Truncated { needed: usize },
    Malformed(&'static str),
    Io(String),
}

impl std::fmt::Display for GgufError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GgufError::NotGguf => write!(f, "not a GGUF file"),
            GgufError::UnsupportedVersion(v) => write!(f, "unsupported GGUF version {v}"),
            GgufError::Truncated { needed } => write!(f, "buffer truncated, need at least {needed} bytes"),
            GgufError::Malformed(why) => write!(f, "malformed GGUF: {why}"),
            GgufError::Io(why) => write!(f, "GGUF read failed: {why}"),
        }
    }
}
impl std::error::Error for GgufError {}

struct ByteCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        ByteCursor { buf, pos: 0 }
    }

    fn truncated(&self, more: usize) -> GgufError {
        GgufError::Truncated {
            needed: self.pos.saturating_add(more),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], GgufError> {
        let end = self.pos.checked_add(n).ok_or(GgufError::Malformed("length overflow"))?;
        if end > self.buf.len() {
            return Err(self.truncated(n));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn string_len(&mut self) -> Result<usize, GgufError> {
        let len = usize::try_from(self.u64()?).map_err(|_| GgufError::Malformed("string length too large"))?;
        if len > MAX_STRING_LEN {
            return Err(GgufError::Malformed("string length too large"));
        }
        Ok(len)
    }

    fn string(&mut self) -> Result<String, GgufError> {
        let len = self.string_len()?;
        let bytes = self.take(len)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn skip_string(&mut self) -> Result<(), GgufError> {
        let len = self.string_len()?;
        self.take(len)?;
        Ok(())
    }
}

fn read_value(cur: &mut ByteCursor, value_type: u32) -> Result<GgufValue, GgufError> {
    Ok(match value_type {
        T_UINT8 => GgufValue::U8(cur.take(1)?[0]),
        T_INT8 => GgufValue::I8(cur.take(1)?[0] as i8),
        T_UINT16 => {
            let b = cur.take(2)?;
            GgufValue::U16(u16::from_le_bytes([b[0], b[1]]))
        }
        T_INT16 => {
            let b = cur.take(2)?;
            GgufValue::I16(i16::from_le_bytes([b[0], b[1]]))
        }
        T_UINT32 => GgufValue::U32(cur.u32()?),
        T_INT32 => GgufValue::I32(cur.u32()? as i32),
        T_FLOAT32 => GgufValue::F32(f32::from_bits(cur.u32()?)),
        T_BOOL => GgufValue::Bool(cur.take(1)?[0] != 0),
        T_STRING => GgufValue::String(cur.string()?),
        T_UINT64 => GgufValue::U64(cur.u64()?),
        T_INT64 => GgufValue::I64(cur.u64()? as i64),
        T_FLOAT64 => GgufValue::F64(f64::from_bits(cur.u64()?)),
        T_ARRAY => {
            let elem_type = cur.u32()?;
            if elem_type == T_ARRAY {
                return Err(GgufError::Malformed("nested arrays are not allowed"));
            }
            let len = cur.u64()?;
            if len > MAX_ARRAY_LEN {
                return Err(GgufError::Malformed("array length too large"));
            }
            if len > MAX_STORED_ARRAY_LEN {
                return Err(GgufError::Malformed("stored array length too large"));
            }
            let mut items = Vec::with_capacity(len.min(1024) as usize);
            for _ in 0..len {
                items.push(read_value(cur, elem_type)?);
            }
            GgufValue::Array(items)
        }
        _ => return Err(GgufError::Malformed("unknown value type")),
    })
}

fn scalar_size(value_type: u32) -> Option<usize> {
    match value_type {
        T_UINT8 | T_INT8 | T_BOOL => Some(1),
        T_UINT16 | T_INT16 => Some(2),
        T_UINT32 | T_INT32 | T_FLOAT32 => Some(4),
        T_UINT64 | T_INT64 | T_FLOAT64 => Some(8),
        _ => None,
    }
}

fn skip_value(cur: &mut ByteCursor, value_type: u32) -> Result<(), GgufError> {
    if let Some(size) = scalar_size(value_type) {
        cur.take(size)?;
        return Ok(());
    }
    match value_type {
        T_STRING => cur.skip_string(),
        T_ARRAY => {
            let elem_type = cur.u32()?;
            if elem_type == T_ARRAY {
                return Err(GgufError::Malformed("nested arrays are not allowed"));
            }
            let len = cur.u64()?;
            if len > MAX_ARRAY_LEN {
                return Err(GgufError::Malformed("array length too large"));
            }
            if let Some(size) = scalar_size(elem_type) {
                let bytes = usize::try_from(len)
                    .ok()
                    .and_then(|len| len.checked_mul(size))
                    .ok_or(GgufError::Malformed("length overflow"))?;
                cur.take(bytes)?;
            } else if elem_type == T_STRING {
                for _ in 0..len {
                    cur.skip_string()?;
                }
            } else {
                return Err(GgufError::Malformed("unknown array element type"));
            }
            Ok(())
        }
        _ => Err(GgufError::Malformed("unknown value type")),
    }
}

/// Parse the GGUF metadata header from `bytes` (whole file or a leading prefix).
/// Only keys listed in `wanted_keys` are materialized; the rest are skipped.
pub fn parse_header(bytes: &[u8], wanted_keys: &[&str]) -> Result<GgufMetadata, GgufError> {
    let mut cur = ByteCursor::new(bytes);
    let magic = cur.u32()?;
    if magic != GGUF_MAGIC {
        return Err(GgufError::NotGguf);
    }
    let version = cur.u32()?;
    if version != 2 && version != 3 {
        return Err(GgufError::UnsupportedVersion(version));
    }
    // tensor count precedes the KV count in the header
    cur.u64()?;
    let kv_count = cur.u64()?;
    if kv_count > MAX_KV_COUNT {
        return Err(GgufError::Malformed("absurd metadata kv count"));
    }
    let mut kv = HashMap::with_capacity(wanted_keys.len());
    for _ in 0..kv_count {
        let key = cur.string()?;
        let value_type = cur.u32()?;
        if wanted_keys.contains(&key.as_str()) {
            let value = read_value(&mut cur, value_type)?;
            kv.insert(key, value);
            if kv.len() == wanted_keys.len() {
                break;
            }
        } else {
            skip_value(&mut cur, value_type)?;
        }
    }
    Ok(GgufMetadata { kv })
}

// ═════════════════════════ capability probing ═════════════════════════

pub const KEY_ARCH: &str = "general.architecture";
const KEY_NAME: &str = "general.name";
const KEY_VARIANT: &str = "stt.variant";
const KEY_LANGUAGES: &str = "general.languages";
const KEY_CAP_STREAMING: &str = "stt.capability.streaming";
const KEY_CAP_TRANSLATE: &str = "stt.capability.translate";
const KEY_CAP_LANG_DETECT: &str = "stt.capability.lang_detect";
const PROBE_KEYS: &[&str] = &[
    KEY_ARCH,
    KEY_NAME,
    KEY_VARIANT,
    KEY_LANGUAGES,
    KEY_CAP_STREAMING,
    KEY_CAP_TRANSLATE,
    KEY_CAP_LANG_DETECT,
];

/// Known GGUF architecture names used only as hints for automatic engine
/// detection and compatibility display (ported from Handy
/// `model_capabilities.rs::KNOWN_ARCHES`).
///
/// This list is NOT an import admission allowlist: unknown architectures (for
/// example a new `my-new-asr-v2` GGUF) still import successfully using the
/// default engine/role or an explicit user choice, and probe as
/// [`Compatibility::Unknown`].
pub const KNOWN_ARCHES: &[&str] = &[
    "whisper",
    "parakeet",
    "qwen3_asr",
    "voxtral",
    "voxtral_realtime",
    "cohere",
    "cohere_asr",
    "cohere_v2",
    "canary",
    "canary_qwen",
    "moonshine",
    "moonshine_streaming",
    "sensevoice",
    "gigaam",
    "granite",
    "granite_speech",
    "granite_nar",
    "granite_speech_nar",
    "funasr_nano",
    "granite5_ctc",
    "granite_speech5_ctc",
    "medasr",
    "moss",
    "sortformer",
];

/// Architecture hints that identify audio.cpp TTS GGUFs (not transcribe.cpp).
const TTS_ARCH_HINTS: &[&str] = &[
    "tts",
    "vits",
    "kokoro",
    "chatterbox",
    "supertonic",
    "cosyvoice",
    "moss_tts",
    "pocket",
    "kitten",
    "matcha",
    "piper",
    "melo",
    "index_tts",
    "f5",
    "voxcpm",
    "higgs",
    "dramabox",
    "maya",
    "vibevoice",
    "neutts",
    "magpie",
    "plapre",
    "dots",
    "firered",
    "irodori",
    "kugelaudio",
    "libra",
    "m5",
    "minimax",
    "omnivoice",
    "personaplex",
    "vevo",
    "voxtral_tts",
    "voxmel",
    "confucius",
    "breeze",
    "gradium",
    "inflect",
    "kale",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compatibility {
    Compatible,
    MaybeIncompatible,
    Unsupported,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Default)]
pub struct CapabilityProbe {
    pub verdict: Compatibility,
    pub display_name: Option<String>,
    pub architecture: Option<String>,
    pub variant: Option<String>,
    pub languages: Option<Vec<String>>,
    pub supports_streaming: Option<bool>,
    pub supports_translation: Option<bool>,
    pub supports_language_detect: Option<bool>,
}

impl CapabilityProbe {
    pub fn unsupported() -> Self {
        CapabilityProbe {
            verdict: Compatibility::Unsupported,
            ..Default::default()
        }
    }

    pub fn from_metadata(meta: &GgufMetadata) -> Self {
        let architecture = meta.get_str(KEY_ARCH).map(str::to_owned);
        let verdict = match architecture.as_deref() {
            Some(arch) if KNOWN_ARCHES.iter().any(|known| known.eq_ignore_ascii_case(arch)) => {
                Compatibility::Compatible
            }
            // Unknown architectures are reported as Unknown (informational
            // hint only) and are never rejected at import time.
            Some(_) | None => Compatibility::Unknown,
        };
        CapabilityProbe {
            verdict,
            display_name: meta.get_str(KEY_NAME).map(str::to_owned),
            architecture,
            variant: meta.get_str(KEY_VARIANT).map(str::to_owned),
            languages: meta.get_string_array(KEY_LANGUAGES),
            supports_streaming: meta.get_bool(KEY_CAP_STREAMING),
            supports_translation: meta.get_bool(KEY_CAP_TRANSLATE),
            supports_language_detect: meta.get_bool(KEY_CAP_LANG_DETECT),
        }
    }
}

/// Read the GGUF header metadata of a local file with growing read windows.
pub fn read_header_metadata(path: &Path) -> Result<GgufMetadata, GgufError> {
    let mut file = File::open(path).map_err(|e| GgufError::Io(e.to_string()))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut window = HEADER_READ_START.min(file_len.max(1));
    if file_len == 0 {
        return Err(GgufError::Truncated { needed: 24 });
    }
    loop {
        let mut buf = vec![0u8; window as usize];
        let read = read_exact_prefix(&mut file, &mut buf).map_err(|e| GgufError::Io(e.to_string()))?;
        buf.truncate(read);
        match parse_header(&buf, PROBE_KEYS) {
            Ok(meta) => return Ok(meta),
            Err(GgufError::Truncated { needed }) => {
                if read as u64 >= MAX_HEADER_READ {
                    return Err(GgufError::Malformed("GGUF metadata section exceeds read limit"));
                }
                let next = (window.saturating_mul(2)).max(needed as u64).min(MAX_HEADER_READ);
                if next <= window && read as u64 == file_len {
                    return Err(GgufError::Truncated { needed });
                }
                window = next;
            }
            Err(e) => return Err(e),
        }
    }
}

fn read_exact_prefix(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    file.seek(SeekFrom::Start(0))?;
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Probe a local GGUF file's header for upstream capabilities.
pub fn probe_gguf_file(path: &Path) -> CapabilityProbe {
    match read_header_metadata(path) {
        Ok(meta) => CapabilityProbe::from_metadata(&meta),
        Err(_) => CapabilityProbe::unsupported(),
    }
}

/// Alias kept for callers that just want "probe this model file".
pub fn probe_file(path: &Path) -> CapabilityProbe {
    probe_gguf_file(path)
}

// ═════════════════════════ local import ═════════════════════════

struct SourceFile {
    rel: String,
    abs: PathBuf,
    bytes: u64,
    sha256: String,
}

fn import_err(code: &str, field: &str, message: impl Into<String>) -> VoiceError {
    VoiceError::new(code, "import", message, false).with_field(field)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn to_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn rel_to_path(rel: &str) -> PathBuf {
    rel.split('/').fold(PathBuf::new(), |mut acc, seg| {
        acc.push(seg);
        acc
    })
}

fn absolute_clean(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Walk a file or directory into `(root, [relative files])`; symlinks and
/// special files are rejected so copies never leave the source tree.
fn collect_source(source: &Path) -> Result<(PathBuf, Vec<(String, PathBuf, u64)>), VoiceError> {
    let meta = fs::symlink_metadata(source)
        .map_err(|e| import_err("invalid_input", "path", format!("source path is not accessible: {e}")))?;
    if meta.file_type().is_symlink() {
        return Err(import_err("invalid_input", "path", "source path must not be a symbolic link"));
    }
    if meta.is_file() {
        let abs = absolute_clean(source);
        let parent = abs
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| import_err("invalid_input", "path", "source file has no parent directory"))?;
        let name = abs
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| import_err("invalid_input", "path", "source file name is not valid UTF-8"))?
            .to_owned();
        return Ok((parent, vec![(name, abs.clone(), meta.len())]));
    }
    if !meta.is_dir() {
        return Err(import_err("invalid_input", "path", "source path must be a file or directory"));
    }
    let root = absolute_clean(source);
    let mut files = Vec::new();
    walk_dir(&root, &root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((root, files))
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf, u64)>) -> Result<(), VoiceError> {
    let entries = fs::read_dir(dir)
        .map_err(|e| import_err("io_error", "path", format!("cannot read directory {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| import_err("io_error", "path", format!("directory entry failed: {e}")))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| import_err("io_error", "path", format!("cannot stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(import_err(
                "invalid_input",
                "path",
                format!("source directory contains a symbolic link: {}", path.display()),
            ));
        }
        if meta.is_dir() {
            walk_dir(root, &path, out)?;
        } else if meta.is_file() {
            let rel_path = path
                .strip_prefix(root)
                .map_err(|_| import_err("invalid_input", "path", "file outside source root"))?;
            out.push((to_slash(rel_path), path.clone(), meta.len()));
        } else {
            return Err(import_err(
                "invalid_input",
                "path",
                format!("source contains unsupported file type: {}", path.display()),
            ));
        }
    }
    Ok(())
}

fn sanitize_slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .take(24)
        .collect();
    let trimmed = slug.trim_matches('_').to_owned();
    if trimmed.is_empty() {
        "model".to_owned()
    } else {
        trimmed
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn normalize_rel(raw: &str) -> Option<String> {
    let normalized = raw.trim().replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    if normalized.is_empty() {
        return None;
    }
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
            return None;
        }
    }
    Some(normalized.to_owned())
}

fn entry_paths(entry: &LayoutEntry) -> Vec<&str> {
    match entry {
        LayoutEntry::Single(s) => vec![s.as_str()],
        LayoutEntry::Multiple(list) => list.iter().map(String::as_str).collect(),
    }
}

fn detect_gguf_architecture(gguf_abs: &Path) -> Option<String> {
    read_header_metadata(gguf_abs)
        .ok()
        .and_then(|meta| meta.get_str(KEY_ARCH).map(str::to_owned))
}

fn detect_engine(rel_files: &[(String, PathBuf, u64)], kind_hint: Option<CatalogEntryKind>) -> (Option<&'static str>, Option<String>) {
    let ggufs: Vec<&(String, PathBuf, u64)> = rel_files
        .iter()
        .filter(|(rel, _, _)| rel.to_ascii_lowercase().ends_with(".gguf"))
        .collect();
    if !ggufs.is_empty() {
        let arch = ggufs.iter().find_map(|(_, abs, _)| detect_gguf_architecture(abs));
        let engine = match arch.as_deref() {
            Some(a) => {
                let lower = a.to_ascii_lowercase();
                if KNOWN_ARCHES.contains(&lower.as_str()) {
                    ENGINE_TRANSCRIBE_CPP
                } else if TTS_ARCH_HINTS.iter().any(|hint| lower.contains(hint)) {
                    ENGINE_AUDIO_CPP
                } else if kind_hint == Some(CatalogEntryKind::Tts) {
                    ENGINE_AUDIO_CPP
                } else {
                    ENGINE_TRANSCRIBE_CPP
                }
            }
            None => {
                let tts_hint = kind_hint == Some(CatalogEntryKind::Tts)
                    || ggufs.iter().any(|(rel, _, _)| rel.to_ascii_lowercase().contains("tts"));
                if tts_hint {
                    ENGINE_AUDIO_CPP
                } else {
                    ENGINE_TRANSCRIBE_CPP
                }
            }
        };
        return (Some(engine), arch);
    }
    if rel_files.iter().any(|(rel, _, _)| {
        let l = rel.to_ascii_lowercase();
        l.ends_with(".onnx") || l.ends_with(".ort")
    }) {
        return (Some(ENGINE_SHERPA), None);
    }
    (None, None)
}

fn is_onnx_weight(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".onnx") || lower.ends_with(".ort")
}

fn file_basename(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn is_aux_onnx(rel: &str) -> bool {
    let base = file_basename(rel).to_ascii_lowercase();
    base.contains("silero") || base.contains("vocos") || base.contains("vocoder")
}

fn pick_primary_onnx_model(rels: &[String]) -> Option<String> {
    let weights: Vec<&String> = rels
        .iter()
        .filter(|rel| is_onnx_weight(rel) && !is_aux_onnx(rel))
        .collect();
    if weights.is_empty() {
        return None;
    }
    weights
        .iter()
        .find(|rel| !rel.contains('/') && file_basename(rel).to_ascii_lowercase().contains("model"))
        .or_else(|| weights.iter().find(|rel| !rel.contains('/')))
        .or_else(|| {
            weights
                .iter()
                .find(|rel| file_basename(rel).to_ascii_lowercase().contains("model"))
        })
        .or_else(|| weights.first())
        .map(|rel| (*rel).clone())
}

fn first_onnx_containing(rels: &[String], needle: &str) -> Option<String> {
    rels.iter()
        .find(|rel| is_onnx_weight(rel) && file_basename(rel).to_ascii_lowercase().contains(needle))
        .cloned()
}

fn is_plausible_lexicon_file(rel: &str, tokens: Option<&str>) -> bool {
    let lower = rel.to_ascii_lowercase();
    if !lower.ends_with(".txt") && !lower.ends_with(".lex") {
        return false;
    }
    if tokens.is_some_and(|t| t.eq_ignore_ascii_case(rel)) {
        return false;
    }
    if lower.starts_with("espeak-ng-data/") || lower.starts_with("dict/") {
        return false;
    }
    let base = file_basename(&lower);
    !matches!(
        base,
        "tokens.txt" | "readme.txt" | "license.txt" | "model_card.txt"
    )
}

fn discover_lexicons(rels: &[String], tokens: Option<&str>) -> Vec<String> {
    rels.iter()
        .filter(|rel| {
            is_plausible_lexicon_file(rel, tokens)
                && file_basename(rel).to_ascii_lowercase().contains("lexicon")
        })
        .cloned()
        .collect()
}

fn plausible_lexicon_candidates(rels: &[String], tokens: Option<&str>) -> Vec<String> {
    let named = discover_lexicons(rels, tokens);
    if !named.is_empty() {
        return named;
    }
    rels.iter()
        .filter(|rel| is_plausible_lexicon_file(rel, tokens))
        .cloned()
        .collect()
}

fn find_onnx_json_sidecar(rels: &[String], model: &str) -> Option<String> {
    let exact = format!("{model}.json");
    if let Some(matched) = rels.iter().find(|rel| rel.eq_ignore_ascii_case(&exact)) {
        return Some(matched.clone());
    }
    // Only fall back to an `.onnx.json` that does not belong to a different sibling `.onnx`
    // weight present in the same directory.
    rels.iter()
        .find(|rel| {
            let lower = rel.to_ascii_lowercase();
            if !lower.ends_with(".onnx.json") {
                return false;
            }
            let sibling_stem = &rel[..rel.len() - ".json".len()];
            !rels
                .iter()
                .any(|other| !other.eq_ignore_ascii_case(model) && other.eq_ignore_ascii_case(sibling_stem))
        })
        .cloned()
}

fn first_with_suffix(rels: &[String], suffix: &str) -> Option<String> {
    rels.iter()
        .find(|rel| !rel.contains('/') && rel.to_ascii_lowercase().ends_with(suffix))
        .or_else(|| {
            rels.iter()
                .find(|rel| rel.to_ascii_lowercase().ends_with(suffix))
        })
        .cloned()
}

fn missing_prompt(slot: &str, label: impl Into<String>, required: bool, candidates: Vec<String>) -> MappingSlotPrompt {
    MappingSlotPrompt {
        slot_key: slot.to_owned(),
        label: label.into(),
        required,
        candidates,
    }
}

/// Validate a user-provided layout map against the files present on disk.
fn validate_explicit_layout(
    layout: &BTreeMap<String, LayoutEntry>,
    rels: &[String],
) -> (BTreeMap<String, LayoutEntry>, Vec<MappingSlotPrompt>) {
    let present: HashSet<&str> = rels.iter().map(String::as_str).collect();
    let mut clean = BTreeMap::new();
    let mut missing = Vec::new();
    for (slot, entry) in layout {
        let mut valid = true;
        let mut paths = Vec::new();
        for raw in entry_paths(entry) {
            match normalize_rel(raw) {
                Some(rel) if present.contains(rel.as_str()) => paths.push(rel),
                Some(rel) => {
                    valid = false;
                    missing.push(missing_prompt(
                        slot,
                        format!("槽位 {slot} 指向的文件不存在：{rel}"),
                        true,
                        rels.to_vec(),
                    ));
                }
                None => {
                    valid = false;
                    missing.push(missing_prompt(
                        slot,
                        format!("槽位 {slot} 的路径不安全：{raw}"),
                        true,
                        rels.to_vec(),
                    ));
                }
            }
        }
        if valid && !paths.is_empty() {
            let value = if matches!(entry, LayoutEntry::Single(_)) && paths.len() == 1 {
                LayoutEntry::Single(paths.remove(0))
            } else {
                LayoutEntry::Multiple(paths)
            };
            clean.insert(slot.clone(), value);
        }
    }
    (clean, missing)
}

struct Inference {
    family: Option<String>,
    kind: CatalogEntryKind,
    layout: BTreeMap<String, LayoutEntry>,
    missing: Vec<MappingSlotPrompt>,
}

fn infer_gguf(rels: &[String], arch: Option<&str>, engine: &str, role: Option<CatalogEntryKind>) -> Inference {
    let ggufs: Vec<String> = rels
        .iter()
        .filter(|r| r.to_ascii_lowercase().ends_with(".gguf"))
        .cloned()
        .collect();
    let kind = role.unwrap_or(if engine == ENGINE_AUDIO_CPP {
        CatalogEntryKind::Tts
    } else {
        CatalogEntryKind::Asr
    });
    let mut layout = BTreeMap::new();
    let mut missing = Vec::new();
    if ggufs.len() == 1 {
        layout.insert("model".to_owned(), LayoutEntry::Single(ggufs[0].clone()));
    } else if ggufs.is_empty() {
        missing.push(missing_prompt("model", "主模型文件 (.gguf)", true, rels.to_vec()));
    } else {
        missing.push(missing_prompt("model", "选择主模型文件 (.gguf)", true, ggufs));
    }
    Inference {
        family: arch.map(str::to_owned),
        kind,
        layout,
        missing,
    }
}

fn infer_sherpa(
    root_abs: &Path,
    rels: &[String],
    role: Option<CatalogEntryKind>,
    preferred_model: Option<&str>,
) -> Result<Inference, VoiceError> {
    let root_name = root_abs
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let root_lower = root_name.to_ascii_lowercase();
    let has = |needle: &str| {
        rels.iter()
            .any(|r| r.to_ascii_lowercase().contains(needle))
            || root_lower.contains(needle)
    };
    let mut layout = BTreeMap::new();
    let mut missing = Vec::new();
    let mut family: Option<String> = None;
    let mut kind = role.unwrap_or(CatalogEntryKind::Asr);

    let tokens = first_with_suffix(rels, "tokens.txt").or_else(|| {
        rels.iter()
            .find(|rel| {
                let lower = rel.to_ascii_lowercase();
                lower.ends_with(".txt") && file_basename(&lower).contains("tokens")
            })
            .cloned()
    });
    let encoder = first_onnx_containing(rels, "encoder");
    let decoder = first_onnx_containing(rels, "decoder");
    let joiner = first_onnx_containing(rels, "joiner");

    if has("whisper") && encoder.is_some() && decoder.is_some() {
        family = Some("whisper".to_owned());
        layout.insert("encoder".to_owned(), LayoutEntry::Single(encoder.unwrap()));
        layout.insert("decoder".to_owned(), LayoutEntry::Single(decoder.unwrap()));
        if let Some(t) = tokens {
            layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
        } else {
            missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
        }
    } else if encoder.is_some() && decoder.is_some() && joiner.is_some() {
        family = Some("zipformer_transducer".to_owned());
        layout.insert("encoder".to_owned(), LayoutEntry::Single(encoder.unwrap()));
        layout.insert("decoder".to_owned(), LayoutEntry::Single(decoder.unwrap()));
        layout.insert("joiner".to_owned(), LayoutEntry::Single(joiner.unwrap()));
        if let Some(t) = tokens {
            layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
        } else {
            missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
        }
        if let Some(bpe) = first_with_suffix(rels, "bpe.model").or_else(|| first_with_suffix(rels, "bpe.vocab")) {
            layout.insert("bpe".to_owned(), LayoutEntry::Single(bpe));
        }
    } else if encoder.is_some() && decoder.is_some() {
        family = Some("paraformer".to_owned());
        layout.insert("encoder".to_owned(), LayoutEntry::Single(encoder.unwrap()));
        layout.insert("decoder".to_owned(), LayoutEntry::Single(decoder.unwrap()));
        if let Some(t) = tokens {
            layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
        } else {
            missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
        }
    } else if first_with_suffix(rels, "voice.bin").is_some()
        && first_with_suffix(rels, "unicode_indexer.bin").is_some()
        || has("supertonic")
    {
        family = Some("supertonic".to_owned());
        kind = role.unwrap_or(CatalogEntryKind::Tts);
        for (slot, suffix) in [
            ("text_encoder", "text_encoder.int8.onnx"),
            ("duration_predictor", "duration_predictor.int8.onnx"),
            ("vector_estimator", "vector_estimator.int8.onnx"),
            ("vocoder", "vocoder.int8.onnx"),
            ("voice", "voice.bin"),
            ("unicode_indexer", "unicode_indexer.bin"),
            ("config", "tts.json"),
        ] {
            if let Some(f) = first_with_suffix(rels, suffix) {
                layout.insert(slot.to_owned(), LayoutEntry::Single(f));
            }
        }
    } else if has("pocket")
        || (first_onnx_containing(rels, "text_conditioner").is_some()
            && first_onnx_containing(rels, "lm_flow").is_some())
    {
        family = Some("pocket_tts".to_owned());
        kind = role.unwrap_or(CatalogEntryKind::Tts);
        for (slot, suffix) in [
            ("text_conditioner", "text_conditioner.onnx"),
            ("encoder", "encoder.onnx"),
            ("lm_flow", "lm_flow.int8.onnx"),
            ("decoder", "decoder.int8.onnx"),
            ("lm_main", "lm_main.int8.onnx"),
            ("vocab", "vocab.json"),
            ("token_scores", "token_scores.json"),
        ] {
            if let Some(f) = first_with_suffix(rels, suffix) {
                layout.insert(slot.to_owned(), LayoutEntry::Single(f));
            }
        }
    } else if let Some(model) = preferred_model
        .filter(|rel| is_onnx_weight(rel) && rels.iter().any(|r| r == rel))
        .map(str::to_owned)
        .or_else(|| pick_primary_onnx_model(rels))
    {
        let lower_rels: Vec<String> = rels.iter().map(|r| r.to_ascii_lowercase()).collect();
        let any_l = |needle: &str| lower_rels.iter().any(|r| r.contains(needle));
        let lexicons = discover_lexicons(rels, tokens.as_deref());
        let voices_bin = first_with_suffix(rels, "voices.bin");
        let sidecar = find_onnx_json_sidecar(rels, &model);

        if has("kitten") {
            family = Some("kitten".to_owned());
            kind = role.unwrap_or(CatalogEntryKind::Tts);
            layout.insert("model".to_owned(), LayoutEntry::Single(model));
            if let Some(v) = voices_bin {
                layout.insert("voices".to_owned(), LayoutEntry::Single(v));
            }
            if let Some(t) = tokens.clone() {
                layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
            }
            if let Some(l) = lexicons.first() {
                layout.insert("lexicon".to_owned(), LayoutEntry::Single(l.clone()));
            } else {
                return Err(VoiceError::new(
                    "unsupported_package",
                    "import",
                    "该 Kitten TTS 模型包缺少词典文件，且旧版 espeak-ng 依赖已移除；请改用 Kokoro v1.1-zh、MeloTTS 或带词典的 Piper 模型。",
                    false,
                ));
            }
        } else if voices_bin.is_some() || has("kokoro") {
            // Structural Kokoro detection (`voices.bin` + ONNX weights + lexicons):
            // never let historical `espeak-ng-data/` or `dict/hmm_model.utf8` override Kokoro.
            family = Some("kokoro".to_owned());
            kind = role.unwrap_or(CatalogEntryKind::Tts);
            layout.insert("model".to_owned(), LayoutEntry::Single(model));
            if let Some(v) = voices_bin {
                layout.insert("voices".to_owned(), LayoutEntry::Single(v));
            } else {
                missing.push(missing_prompt("voices", "音色表 voices.bin", true, rels.to_vec()));
            }
            if let Some(t) = tokens.clone() {
                layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
            } else {
                missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
            }
            let mut has_lexicon = false;
            for (slot, suffix) in [
                ("lexicon_zh", "lexicon-zh.txt"),
                ("lexicon_en_us", "lexicon-us-en.txt"),
                ("lexicon_en_gb", "lexicon-gb-en.txt"),
                ("phone_zh", "phone-zh.fst"),
                ("date_zh", "date-zh.fst"),
                ("number_zh", "number-zh.fst"),
                ("phone", "phone.fst"),
                ("date", "date.fst"),
                ("number", "number.fst"),
            ] {
                if let Some(f) = first_with_suffix(rels, suffix) {
                    if slot.starts_with("lexicon") {
                        has_lexicon = true;
                    }
                    layout.insert(slot.to_owned(), LayoutEntry::Single(f));
                }
            }
            if !has_lexicon {
                if let Some(l) = lexicons.first() {
                    layout.insert("lexicon".to_owned(), LayoutEntry::Single(l.clone()));
                } else {
                    let candidates = plausible_lexicon_candidates(rels, tokens.as_deref());
                    missing.push(missing_prompt("lexicon", "词典文件 lexicon*.txt", true, candidates));
                }
            }
            if any_l("dict/") {
                layout.insert("dict".to_owned(), LayoutEntry::Single("dict".to_owned()));
            }
        } else if has("matcha") {
            family = Some("matcha_icefall".to_owned());
            kind = role.unwrap_or(CatalogEntryKind::Tts);
            layout.insert("model".to_owned(), LayoutEntry::Single(model));
            if let Some(t) = tokens.clone() {
                layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
            } else {
                missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
            }
            if let Some(l) = lexicons.first() {
                layout.insert("lexicon".to_owned(), LayoutEntry::Single(l.clone()));
            } else {
                let candidates = plausible_lexicon_candidates(rels, tokens.as_deref());
                missing.push(missing_prompt("lexicon", "词典文件 lexicon.txt", true, candidates));
            }
            for (slot, suffix) in [
                ("date", "date.fst"),
                ("date_zh", "date-zh.fst"),
                ("number", "number.fst"),
                ("number_zh", "number-zh.fst"),
                ("phone", "phone.fst"),
                ("phone_zh", "phone-zh.fst"),
            ] {
                if let Some(f) = first_with_suffix(rels, suffix) {
                    layout.insert(slot.to_owned(), LayoutEntry::Single(f));
                }
            }
            if any_l("dict/") {
                layout.insert("dict".to_owned(), LayoutEntry::Single("dict".to_owned()));
            }
            missing.push(missing_prompt(
                "vocoder",
                "Vocoder 模型 (vocos-22khz-univ.onnx)",
                true,
                vec![],
            ));
        } else if sidecar.is_some() || has("piper") || any_l("espeak-ng-data/") {
            // Check Piper `.onnx.json` sidecar metadata FIRST: legacy Chinese espeak Piper models
            // (`phoneme_type: "espeak"`, `voice: cmn/zh/yue`) cannot work with pinyin lexicons or
            // manual file mapping — fail fast with clear migration guidance instead of offering
            // fake lexicon candidates.
            #[cfg(feature = "voice-hub")]
            if let Some(cfg_rel) = sidecar.as_deref() {
                let cfg_abs = root_abs.join(rel_to_path(cfg_rel));
                if let Err(err) = kiki_dive_runtime::models::voice::sherpa_tts::check_legacy_chinese_espeak_sidecar(
                    &cfg_abs,
                    &format!("local import '{root_name}'"),
                ) {
                    return Err(VoiceError::new("unsupported_package", "import", err.to_string(), false));
                }
            }
            family = Some("vits_piper".to_owned());
            kind = role.unwrap_or(CatalogEntryKind::Tts);
            layout.insert("model".to_owned(), LayoutEntry::Single(model));
            if let Some(cfg) = sidecar {
                layout.insert("config".to_owned(), LayoutEntry::Single(cfg));
            }
            if let Some(t) = tokens.clone() {
                layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
            } else {
                missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
            }
            match lexicons.len() {
                1 => {
                    layout.insert("lexicon".to_owned(), LayoutEntry::Single(lexicons[0].clone()));
                }
                len if len > 1 => {
                    missing.push(missing_prompt(
                        "lexicon",
                        "选择词典文件 lexicon*.txt",
                        true,
                        lexicons,
                    ));
                }
                _ => {
                    let candidates = plausible_lexicon_candidates(rels, tokens.as_deref());
                    if candidates.is_empty() {
                        return Err(VoiceError::new(
                            "unsupported_package",
                            "import",
                            "旧版仅含 espeak-ng-data 的 Piper 模型包缺少词典文件且已不再支持（GPLv3 espeak-ng / piper-phonemize 已移除）；现有文件与设置保持不变，请改用带词典的 Piper（如 zh_CN-chaowen-medium）、Kokoro v1.1-zh 或 MeloTTS 模型。",
                            false,
                        ));
                    }
                    missing.push(missing_prompt(
                        "lexicon",
                        "词典文件 lexicon.txt",
                        true,
                        candidates,
                    ));
                }
            }
            for (slot, suffix) in [
                ("phone", "phone.fst"),
                ("date", "date.fst"),
                ("number", "number.fst"),
                ("heteronym", "new_heteronym.fst"),
                ("english_tn", "english_tn.fst"),
            ] {
                if let Some(f) = first_with_suffix(rels, suffix) {
                    layout.insert(slot.to_owned(), LayoutEntry::Single(f));
                }
            }
        } else if has("melo") || !lexicons.is_empty() {
            family = Some("vits_melo".to_owned());
            kind = role.unwrap_or(CatalogEntryKind::Tts);
            layout.insert("model".to_owned(), LayoutEntry::Single(model));
            if let Some(t) = tokens.clone() {
                layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
            } else {
                missing.push(missing_prompt("tokens", "词表 tokens.txt", true, rels.to_vec()));
            }
            match lexicons.len() {
                1 => {
                    layout.insert("lexicon".to_owned(), LayoutEntry::Single(lexicons[0].clone()));
                }
                len if len > 1 => {
                    missing.push(missing_prompt(
                        "lexicon",
                        "选择词典文件 lexicon*.txt",
                        true,
                        lexicons,
                    ));
                }
                _ => {
                    let candidates = plausible_lexicon_candidates(rels, tokens.as_deref());
                    missing.push(missing_prompt("lexicon", "词典文件 lexicon.txt", true, candidates));
                }
            }
            for (slot, suffix) in [
                ("date", "date.fst"),
                ("number", "number.fst"),
                ("phone", "phone.fst"),
                ("heteronym", "new_heteronym.fst"),
            ] {
                if let Some(f) = first_with_suffix(rels, suffix) {
                    layout.insert(slot.to_owned(), LayoutEntry::Single(f));
                }
            }
            if any_l("dict/") {
                layout.insert("dict".to_owned(), LayoutEntry::Single("dict".to_owned()));
            }
        } else {
            family = Some("sense_voice".to_owned());
            if role == Some(CatalogEntryKind::Tts) {
                kind = CatalogEntryKind::Tts;
            }
            layout.insert("model".to_owned(), LayoutEntry::Single(model));
            if let Some(t) = tokens.clone() {
                layout.insert("tokens".to_owned(), LayoutEntry::Single(t));
            }
        }
    } else if let Some(vocoder) = first_onnx_containing(rels, "vocos")
        .or_else(|| first_onnx_containing(rels, "vocoder"))
    {
        family = Some("vocos".to_owned());
        kind = role.unwrap_or(CatalogEntryKind::Asset);
        layout.insert("vocoder".to_owned(), LayoutEntry::Single(vocoder));
    } else if let Some(vad) = first_onnx_containing(rels, "silero") {
        family = Some("silero_vad".to_owned());
        kind = role.unwrap_or(CatalogEntryKind::Asset);
        layout.insert("vad".to_owned(), LayoutEntry::Single(vad));
    } else {
        missing.push(missing_prompt("model", "主模型文件 (.onnx / .ort)", true, rels.to_vec()));
    }

    Ok(Inference {
        family,
        kind,
        layout,
        missing,
    })
}

fn local_capabilities(
    engine: &str,
    kind: CatalogEntryKind,
    probe: Option<&CapabilityProbe>,
    layout: &BTreeMap<String, LayoutEntry>,
) -> ModelCapabilities {
    let mut features: Vec<String> = Vec::new();
    match engine {
        ENGINE_TRANSCRIBE_CPP => {
            let streaming = probe.and_then(|p| p.supports_streaming).unwrap_or(false);
            if streaming {
                features.push("streaming".to_owned());
            }
            if probe.and_then(|p| p.supports_translation).unwrap_or(false) {
                features.push("translate".to_owned());
            }
            if probe.and_then(|p| p.supports_language_detect).unwrap_or(false) {
                features.push("language_detection".to_owned());
            }
            ModelCapabilities {
                input: if streaming { InputCapability::Online } else { InputCapability::Segment },
                output: OutputCapability::None,
                voices: None,
                features,
                requires: vec![],
                options: None,
            }
        }
        ENGINE_AUDIO_CPP => ModelCapabilities {
            input: InputCapability::None,
            output: OutputCapability::Whole,
            voices: None,
            features: vec!["gguf".to_owned()],
            requires: vec![],
            options: None,
        },
        _ => {
            let is_tts = kind == CatalogEntryKind::Tts || layout.contains_key("vocoder") && layout.contains_key("model");
            if layout.values().any(|e| entry_paths(e).iter().any(|p| p.to_ascii_lowercase().ends_with(".onnx") || p.to_ascii_lowercase().ends_with(".ort"))) {
                features.push("onnx".to_owned());
            }
            ModelCapabilities {
                input: if kind == CatalogEntryKind::Asr { InputCapability::Segment } else { InputCapability::None },
                output: if is_tts { OutputCapability::Sentence } else { OutputCapability::None },
                voices: None,
                features,
                requires: vec![],
                options: None,
            }
        }
    }
}

fn build_receipt_and_commit(
    config_dir: &Path,
    req: &ImportLocalVoiceModelRequest,
    engine: &str,
    kind: CatalogEntryKind,
    layout: BTreeMap<String, LayoutEntry>,
    root_abs: &Path,
    raw_files: &[(String, PathBuf, u64)],
) -> Result<InstalledPackageReceipt, VoiceError> {
    let paths = VoiceStoragePaths::for_config_dir(config_dir);
    paths
        .ensure_dirs()
        .map_err(|e| VoiceError::new("io_error", "import", format!("cannot create voice storage: {e}"), true))?;

    // Hash every file and build the aggregate fingerprint.
    let mut files: Vec<SourceFile> = Vec::with_capacity(raw_files.len());
    for (rel, abs, bytes) in raw_files {
        let sha = sha256_file(abs)
            .map_err(|e| VoiceError::new("io_error", "import", format!("cannot hash {rel}: {e}"), true))?;
        files.push(SourceFile {
            rel: rel.clone(),
            abs: abs.clone(),
            bytes: *bytes,
            sha256: sha,
        });
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut fingerprint_lines: Vec<String> = files
        .iter()
        .map(|f| format!("{}:{}:{}\n", f.rel, f.bytes, f.sha256))
        .collect();
    fingerprint_lines.sort();
    let mut fp_hasher = Sha256::new();
    for line in &fingerprint_lines {
        fp_hasher.update(line.as_bytes());
    }
    let fingerprint = format!("{:x}", fp_hasher.finalize());

    let root_str = root_abs.to_string_lossy().into_owned();
    let root_name = root_abs
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("model");
    let slug = sanitize_slug(root_name);
    let path_hash = sha256_hex(root_str.as_bytes());
    let package = PackageRef {
        id: format!("local:{slug}-{}", &path_hash[..8]),
        revision: fingerprint[..12].to_owned(),
        package_key: "local".to_owned(),
        target: HOST_TARGET.to_owned(),
    };

    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
    let ownership = match req.handling {
        LocalImportHandling::Link => PackageOwnership::External,
        LocalImportHandling::Copy => PackageOwnership::Managed,
    };
    let target_dir = if req.handling == LocalImportHandling::Copy {
        paths.package_dir(&package)
    } else {
        root_abs.to_path_buf()
    };

    // Probe GGUF headers. When several GGUFs are present, probe the one the
    // layout actually binds to the main `model` slot so capabilities describe
    // the selected weights rather than whichever file sorts first.
    let is_gguf = |rel: &str| rel.to_ascii_lowercase().ends_with(".gguf");
    let layout_gguf_rel = layout
        .get("model")
        .map(entry_paths)
        .into_iter()
        .flatten()
        .chain(
            layout
                .iter()
                .filter(|(slot, _)| slot.as_str() != "model")
                .flat_map(|(_, entry)| entry_paths(entry)),
        )
        .find(|rel| is_gguf(rel))
        .map(str::to_owned);
    let probe_abs = layout_gguf_rel
        .and_then(|rel| {
            files
                .iter()
                .find(|f| f.rel == rel)
                .or_else(|| files.iter().find(|f| f.rel.eq_ignore_ascii_case(&rel)))
                .map(|f| f.abs.clone())
        })
        .or_else(|| files.iter().find(|f| is_gguf(&f.rel)).map(|f| f.abs.clone()));
    let probe = probe_abs.map(|abs| probe_gguf_file(&abs));
    let probed = Some(local_capabilities(engine, kind, probe.as_ref(), &layout));

    let name = req
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| root_name.to_owned());

    let mut receipt = InstalledPackageReceipt {
        package: package.clone(),
        engine: engine.to_owned(),
        kind,
        name,
        ownership,
        verification_level: VerificationLevel::LocalFingerprint,
        installed_at_ms: now_ms(),
        root_path: target_dir.to_string_lossy().into_owned(),
        total_bytes,
        expanded_bytes: total_bytes,
        files: files
            .iter()
            .map(|f| InstalledFileRecord {
                relative_path: f.rel.clone(),
                bytes: f.bytes,
                sha256: f.sha256.clone(),
            })
            .collect(),
        layout,
        dependencies: vec![],
        runtime_ref: None,
        missing_runtime: engine == ENGINE_AUDIO_CPP,
        source_summary: Some(format!(
            "local:{}:{}",
            match req.handling {
                LocalImportHandling::Link => "link",
                LocalImportHandling::Copy => "copy",
            },
            root_str
        )),
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: probed,
    };

    match req.handling {
        LocalImportHandling::Link => {
            write_receipt_atomic(config_dir, &receipt).map_err(|e| {
                VoiceError::new("io_error", "import", format!("cannot write receipt: {e}"), true)
            })?;
            // Same id + same root with an older revision is superseded: drop its receipt.
            for old in list_installed_receipts(config_dir) {
                if old.package.id == package.id && old.package != package && old.root_path == root_str {
                    let _ = fs::remove_file(paths.receipt_path(&old.package));
                }
            }
        }
        LocalImportHandling::Copy => {
            let target_dir = commit_copy(&paths, &package, &files)?;
            receipt.root_path = target_dir;
            write_receipt_atomic(config_dir, &receipt).map_err(|e| {
                VoiceError::new("io_error", "import", format!("cannot write receipt: {e}"), true)
            })?;
        }
    }
    Ok(receipt)
}

/// Copy files into a fresh staging work dir, then publish it as the package dir.
fn commit_copy(paths: &VoiceStoragePaths, package: &PackageRef, files: &[SourceFile]) -> Result<String, VoiceError> {
    let safe = VoiceStoragePaths::safe_package_key(package);
    let staging_root = paths.staging_dir.join(&safe);
    let work = staging_root.join("work");
    if staging_root.exists() {
        fs::remove_dir_all(&staging_root).map_err(|e| {
            VoiceError::new("io_error", "import", format!("cannot clear staging dir: {e}"), true)
        })?;
    }
    fs::create_dir_all(&work).map_err(|e| {
        VoiceError::new("io_error", "import", format!("cannot create staging work dir: {e}"), true)
    })?;
    let copy_result: Result<(), VoiceError> = (|| {
        for f in files {
            let dest = work.join(rel_to_path(&f.rel));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    VoiceError::new("io_error", "import", format!("mkdir failed for {}: {e}", f.rel), true)
                })?;
            }
            fs::copy(&f.abs, &dest).map_err(|e| {
                VoiceError::new("io_error", "import", format!("copy failed for {}: {e}", f.rel), true)
            })?;
        }
        Ok(())
    })();
    if let Err(e) = copy_result {
        let _ = fs::remove_dir_all(&staging_root);
        return Err(e);
    }

    let target = paths.package_dir(package);
    let backup = paths.packages_dir.join(format!(
        "{safe}.old-{}",
        &sha256_hex(format!("{}-{}", package.canonical_key(), now_ms()).as_bytes())[..8]
    ));
    let mut had_backup = false;
    if target.exists() {
        fs::rename(&target, &backup).map_err(|e| {
            let _ = fs::remove_dir_all(&staging_root);
            VoiceError::new("io_error", "commit", format!("cannot move old package aside: {e}"), true)
        })?;
        had_backup = true;
    }
    match fs::rename(&work, &target) {
        Ok(()) => {
            let _ = fs::remove_dir_all(&staging_root);
            if had_backup {
                let _ = fs::remove_dir_all(&backup);
            }
            Ok(target.to_string_lossy().into_owned())
        }
        Err(e) => {
            if had_backup {
                let _ = fs::rename(&backup, &target);
            }
            let _ = fs::remove_dir_all(&staging_root);
            Err(VoiceError::new(
                "io_error",
                "commit",
                format!("cannot publish copied package: {e}"),
                true,
            ))
        }
    }
}

/// Import a local model directory or file (link in place or copy into the
/// managed packages directory). Performs no network access.
pub fn import_local_model(
    config_dir: &Path,
    req: &ImportLocalVoiceModelRequest,
) -> Result<ImportLocalReceipt, VoiceError> {
    let operation_id = if req.request_id.trim().is_empty() {
        format!("op-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
    } else {
        req.request_id.clone()
    };
    let source = Path::new(&req.path);
    if req.path.trim().is_empty() {
        return Err(import_err("invalid_input", "path", "path must not be empty"));
    }
    let (root_abs, raw_files) = collect_source(source)?;
    if raw_files.is_empty() {
        return Err(import_err("invalid_input", "path", "source directory contains no files"));
    }
    let rels: Vec<String> = raw_files.iter().map(|(rel, _, _)| rel.clone()).collect();

    let explicit_engine = req.engine.clone().filter(|e| !e.trim().is_empty());
    let (detected_engine, arch) = detect_engine(&raw_files, req.role);
    let engine = explicit_engine.clone().or_else(|| detected_engine.map(str::to_owned));

    let mut missing: Vec<MappingSlotPrompt> = Vec::new();
    if engine.is_none() {
        missing.push(missing_prompt(
            "engine",
            "推理引擎",
            true,
            vec![
                ENGINE_SHERPA.to_owned(),
                ENGINE_TRANSCRIBE_CPP.to_owned(),
                ENGINE_AUDIO_CPP.to_owned(),
            ],
        ));
    }

    let mut detected_family: Option<String> = arch.clone();
    let mut chosen_layout: BTreeMap<String, LayoutEntry> = BTreeMap::new();
    let mut kind = req.role.unwrap_or(CatalogEntryKind::Asr);

    let preferred_model = req
        .layout
        .as_ref()
        .and_then(|m| m.get("model"))
        .and_then(|e| entry_paths(e).first().copied())
        .and_then(normalize_rel)
        .filter(|rel| rels.iter().any(|r| r == rel));

    // Always run structural inference first so legacy incompatible packages (e.g. Chinese
    // espeak-only Piper) fail fast and partial UI retries merge onto the inferred baseline
    // instead of writing a truncated layout containing only the retried slot.
    let inferred = if let Some(engine_name) = engine.as_deref() {
        let inf = if engine_name == ENGINE_SHERPA {
            infer_sherpa(&root_abs, &rels, req.role, preferred_model.as_deref())?
        } else if engine_name == ENGINE_AUDIO_CPP || engine_name == ENGINE_TRANSCRIBE_CPP {
            infer_gguf(&rels, detected_family.as_deref(), engine_name, req.role)
        } else if rels.iter().any(|r| r.to_ascii_lowercase().ends_with(".gguf")) {
            infer_gguf(&rels, detected_family.as_deref(), engine_name, req.role)
        } else {
            infer_sherpa(&root_abs, &rels, req.role, preferred_model.as_deref())?
        };
        if detected_family.is_none() {
            detected_family = inf.family.clone();
        }
        kind = inf.kind;
        Some(inf)
    } else {
        None
    };

    if let Some(explicit) = req.layout.as_ref().filter(|m| !m.is_empty()) {
        let (clean, layout_missing) = validate_explicit_layout(explicit, &rels);
        if let Some(inf) = inferred {
            chosen_layout = inf.layout;
            let model_overridden = clean.contains_key("model")
                && chosen_layout.get("model") != clean.get("model");
            chosen_layout.extend(clean.clone());
            if model_overridden && !clean.contains_key("config") {
                let rebind_sidecar = chosen_layout
                    .get("model")
                    .and_then(|e| entry_paths(e).first().copied())
                    .and_then(|model_rel| find_onnx_json_sidecar(&rels, model_rel));
                match rebind_sidecar {
                    Some(sidecar) => {
                        chosen_layout.insert("config".to_owned(), LayoutEntry::Single(sidecar));
                    }
                    None => {
                        if chosen_layout
                            .get("config")
                            .and_then(|e| entry_paths(e).first().copied())
                            .is_some_and(|cfg| cfg.to_ascii_lowercase().ends_with(".onnx.json"))
                        {
                            chosen_layout.remove("config");
                        }
                    }
                }
            }
            for slot_prompt in inf.missing {
                if !chosen_layout.contains_key(&slot_prompt.slot_key) {
                    missing.push(slot_prompt);
                }
            }
        } else {
            chosen_layout = clean;
        }
        missing.extend(layout_missing);
    } else if let Some(inf) = inferred {
        missing.extend(inf.missing);
        chosen_layout = inf.layout;
    }

    if !missing.is_empty() || engine.is_none() {
        return Ok(ImportLocalReceipt {
            operation_id,
            needs_mapping: true,
            detected_engine: engine,
            detected_family,
            missing_slots: missing,
            receipt: None,
        });
    }
    let engine_name = engine.unwrap_or_default();

    // When an explicit layout was supplied without an explicit role, keep structural TTS/Asset
    // signals aligned with the merged layout.
    if req.role.is_none() && req.layout.as_ref().is_some_and(|m| !m.is_empty()) {
        kind = match engine_name.as_str() {
            ENGINE_TRANSCRIBE_CPP => CatalogEntryKind::Asr,
            ENGINE_AUDIO_CPP => CatalogEntryKind::Tts,
            _ => {
                if chosen_layout.contains_key("vad") && chosen_layout.len() == 1 {
                    CatalogEntryKind::Asset
                } else if chosen_layout.contains_key("vocoder") && !chosen_layout.contains_key("model") {
                    CatalogEntryKind::Asset
                } else if chosen_layout.contains_key("voices")
                    || chosen_layout.keys().any(|key| key.starts_with("lexicon"))
                    || chosen_layout.contains_key("date")
                    || chosen_layout.contains_key("date_zh")
                    || matches!(
                        detected_family.as_deref(),
                        Some("kokoro" | "vits_piper" | "vits_melo" | "matcha_icefall" | "supertonic" | "pocket_tts")
                    )
                {
                    CatalogEntryKind::Tts
                } else {
                    CatalogEntryKind::Asr
                }
            }
        };
    }

    // Validate Sherpa TTS layouts against the exact runtime recipe contract BEFORE writing any
    // receipt so invalid lexicon mappings (e.g. pointing `lexicon` at `tokens.txt` or omitting
    // lexicon on an explicit Piper layout) can never produce a fake-ready receipt.
    if engine_name == ENGINE_SHERPA && kind == CatalogEntryKind::Tts {
        let tokens_path = chosen_layout
            .get("tokens")
            .and_then(|e| entry_paths(e).first().copied());
        for (slot, entry) in &chosen_layout {
            if slot.to_ascii_lowercase().starts_with("lexicon") {
                for rel in entry_paths(entry) {
                    if !is_plausible_lexicon_file(rel, tokens_path) {
                        return Err(import_err(
                            "invalid_input",
                            "layout",
                            format!("槽位 {slot} 不能指向非词典文件：{rel}"),
                        ));
                    }
                }
            }
        }
        #[cfg(feature = "voice-hub")]
        if !matches!(
            detected_family.as_deref(),
            Some("matcha_icefall" | "supertonic" | "pocket_tts" | "kitten")
        ) {
            let root_name = root_abs
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("model");
            let candidate = InstalledPackageReceipt {
                package: PackageRef {
                    id: format!("local:{}", sanitize_slug(root_name)),
                    revision: "validate".to_owned(),
                    package_key: "local".to_owned(),
                    target: HOST_TARGET.to_owned(),
                },
                engine: engine_name.clone(),
                kind,
                name: req
                    .name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| root_name.to_owned()),
                ownership: PackageOwnership::External,
                verification_level: VerificationLevel::LocalFingerprint,
                installed_at_ms: 0,
                root_path: root_abs.to_string_lossy().into_owned(),
                total_bytes: 0,
                expanded_bytes: 0,
                files: Vec::new(),
                layout: chosen_layout.clone(),
                dependencies: Vec::new(),
                runtime_ref: None,
                missing_runtime: false,
                source_summary: None,
                needs_relocate: false,
                pending_cleanup: false,
                probed_capabilities: None,
            };
            if let Err(err) = kiki_dive_runtime::models::voice::sherpa_tts::validate_tts_recipe_for_selection(
                &candidate,
                &BTreeMap::new(),
            ) {
                return Err(VoiceError::new(err.code, "import", err.message, false));
            }
        }
    }

    let receipt = build_receipt_and_commit(
        config_dir,
        req,
        &engine_name,
        kind,
        chosen_layout,
        &root_abs,
        &raw_files,
    )?;
    Ok(ImportLocalReceipt {
        operation_id,
        needs_mapping: false,
        detected_engine: Some(engine_name),
        detected_family,
        missing_slots: Vec::new(),
        receipt: Some(receipt),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_header_reads_wanted_and_skips_arrays() {
        let mut data = Vec::new();
        data.extend_from_slice(&GGUF_MAGIC.to_le_bytes());
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes());
        data.extend_from_slice(&2u64.to_le_bytes());
        let push_str = |out: &mut Vec<u8>, s: &str| {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        };
        push_str(&mut data, "tokenizer.ggml.tokens");
        data.extend_from_slice(&T_ARRAY.to_le_bytes());
        data.extend_from_slice(&T_STRING.to_le_bytes());
        data.extend_from_slice(&100u64.to_le_bytes());
        for i in 0..100 {
            push_str(&mut data, &format!("t{i}"));
        }
        push_str(&mut data, KEY_ARCH);
        data.extend_from_slice(&T_STRING.to_le_bytes());
        push_str(&mut data, "qwen3_asr");
        let meta = parse_header(&data, PROBE_KEYS).unwrap();
        assert_eq!(meta.get_str(KEY_ARCH), Some("qwen3_asr"));
    }
}
