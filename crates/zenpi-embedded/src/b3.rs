//! Small, typed b3ehive bridge records.
//!
//! zenpi does not embed a scheduler or daemon.  These records are deliberately
//! inert: they carry bounded budgets, handoff context, and validation evidence
//! between agents while leaving admission and execution to the host.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// The on-disk handoff contract is intentionally small.  Keep these limits
/// public so protocol and integration tests can assert the same boundary
/// without duplicating magic numbers.
pub const HANDOFF_SCHEMA_VERSION: u16 = 1;
pub const MAX_HANDOFF_RECORD_BYTES: usize = 64 * 1024;
pub const MAX_HANDOFF_SUMMARY_BYTES: usize = 16 * 1024;
pub const MAX_HANDOFF_ARTIFACTS: usize = 64;
pub const MAX_ARTIFACT_PATH_BYTES: usize = 1024;

/// Format a Unix millisecond timestamp as UTC RFC3339 without pulling a time
/// runtime into the small binary. The conversion is deterministic and has no
/// fallible branches.
pub fn unix_ms_to_rfc3339(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    let days = (seconds / 86_400).min(i64::MAX as u64) as i64;
    let day_seconds = seconds % 86_400;
    let hour = day_seconds / 3_600;
    let minute = (day_seconds % 3_600) / 60;
    let second = day_seconds % 60;
    let (year, month, day) = civil_date_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_date_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    // Howard Hinnant's proleptic Gregorian conversion, shifted to 1970-01-01.
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = month_part + if month_part < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

const MAX_ID: usize = 256;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum B3Error {
    #[error("{field} must be non-empty")]
    Empty { field: &'static str },
    #[error("{field} exceeds {max} bytes")]
    TooLong { field: &'static str, max: usize },
    #[error("{field} contains a line break")]
    Newline { field: &'static str },
    #[error("{field} appears to contain secret material")]
    SecretPayload { field: &'static str },
    #[error("{field} contains an invalid identifier")]
    InvalidId { field: &'static str },
    #[error("{field} has too many entries (maximum {max})")]
    TooMany { field: &'static str, max: usize },
    #[error("resource budget exceeded for {field}")]
    BudgetExceeded { field: &'static str },
    #[error("lease is not active")]
    LeaseInactive,
    #[error("unsupported b3 schema version {found} (expected {expected})")]
    SchemaVersion { found: u16, expected: u16 },
    #[error("handoff record exceeds {max} bytes")]
    RecordTooLong { max: usize },
    #[error("handoff summary exceeds {max} bytes")]
    SummaryTooLong { max: usize },
    #[error("handoff contains too many artifacts (maximum {max})")]
    ArtifactLimit { max: usize },
    #[error("artifact path is not repository-relative: {path}")]
    InvalidArtifactPath { path: String },
    #[error("handoff digest does not match canonical content")]
    DigestMismatch,
    #[error("handoff recipient mismatch: expected {expected}, got {actual}")]
    RecipientMismatch { expected: String, actual: String },
    #[error("handoff session mismatch: expected {expected}, got {actual}")]
    SessionMismatch { expected: String, actual: String },
    #[error("invalid RFC3339 timestamp")]
    InvalidTimestamp,
}

fn id(value: &str, field: &'static str) -> Result<(), B3Error> {
    if value.is_empty() {
        return Err(B3Error::Empty { field });
    }
    if value.len() > MAX_ID {
        return Err(B3Error::TooLong { field, max: MAX_ID });
    }
    if value
        .chars()
        .any(|c| !(c.is_ascii_alphanumeric() || "._:/-".contains(c)))
    {
        return Err(B3Error::InvalidId { field });
    }
    Ok(())
}

fn bounded_single_line(value: &str, field: &'static str, max: usize) -> Result<(), B3Error> {
    if value.trim().is_empty() {
        return Err(B3Error::Empty { field });
    }
    if value.len() > max {
        return Err(B3Error::TooLong { field, max });
    }
    if value.contains(['\r', '\n', '\0']) {
        return Err(B3Error::Newline { field });
    }
    Ok(())
}

/// Validate a repository-relative path without touching the filesystem.
///
/// Paths are references in a handoff, never commands or file contents.  We
/// reject both Unix and Windows absolute/traversal spellings so a record
/// produced on one platform cannot become dangerous on another.
pub fn validate_artifact_path(path: &str) -> Result<(), B3Error> {
    if path.is_empty() || path.len() > MAX_ARTIFACT_PATH_BYTES {
        return Err(B3Error::InvalidArtifactPath {
            path: path.to_owned(),
        });
    }
    if path.starts_with('/')
        || path.starts_with('\\')
        || path.contains(':')
        || path.contains(['\r', '\n', '\0'])
        || path.contains("://")
    {
        return Err(B3Error::InvalidArtifactPath {
            path: path.to_owned(),
        });
    }
    let mut saw_component = false;
    for component in path.split(['/', '\\']) {
        if component.is_empty() || component == "." || component == ".." {
            return Err(B3Error::InvalidArtifactPath {
                path: path.to_owned(),
            });
        }
        if component.chars().any(char::is_control) {
            return Err(B3Error::InvalidArtifactPath {
                path: path.to_owned(),
            });
        }
        saw_component = true;
    }
    if !saw_component {
        return Err(B3Error::InvalidArtifactPath {
            path: path.to_owned(),
        });
    }
    // Handoffs may describe source artifacts, but must never carry common
    // credential files.  This is deliberately a small deny-list; callers can
    // apply stricter repository policy before accepting a record.
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    if matches!(
        basename,
        ".env" | ".env.local" | ".npmrc" | ".pypirc" | "id_rsa" | "id_ed25519"
    ) || basename.ends_with(".pem")
        || basename.ends_with(".key")
    {
        return Err(B3Error::InvalidArtifactPath {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn validate_timestamp(value: &str) -> Result<(), B3Error> {
    // Keep the boundary dependency-free while still rejecting ambiguous or
    // line-bearing values. Accept RFC3339 UTC/offset forms only.
    if value.len() < 20 || value.contains(['\r', '\n', '\0']) {
        return Err(B3Error::InvalidTimestamp);
    }
    let bytes = value.as_bytes();
    let separators = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    for (index, expected) in separators {
        if bytes.get(index).copied() != Some(expected) {
            return Err(B3Error::InvalidTimestamp);
        }
    }
    for index in [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18] {
        if !bytes.get(index).is_some_and(u8::is_ascii_digit) {
            return Err(B3Error::InvalidTimestamp);
        }
    }
    let month = value[5..7].parse::<u32>().ok();
    let day = value[8..10].parse::<u32>().ok();
    let hour = value[11..13].parse::<u32>().ok();
    let minute = value[14..16].parse::<u32>().ok();
    let second = value[17..19].parse::<u32>().ok();
    if !matches!(
        (month, day, hour, minute, second),
        (
            Some(1..=12),
            Some(1..=31),
            Some(0..=23),
            Some(0..=59),
            Some(0..=60)
        )
    ) {
        return Err(B3Error::InvalidTimestamp);
    }
    let zone_start = if bytes.get(19) == Some(&b'Z') {
        19
    } else if bytes.get(19) == Some(&b'.') {
        let end = value[20..]
            .bytes()
            .position(|byte| matches!(byte, b'Z' | b'+' | b'-'))
            .map(|offset| offset + 20)
            .ok_or(B3Error::InvalidTimestamp)?;
        if end == 20 || !value[20..end].bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(B3Error::InvalidTimestamp);
        }
        end
    } else {
        return Err(B3Error::InvalidTimestamp);
    };
    if bytes.get(zone_start) == Some(&b'Z') {
        if zone_start != value.len() - 1 {
            return Err(B3Error::InvalidTimestamp);
        }
    } else {
        if value.len() != zone_start + 6
            || !matches!(bytes.get(zone_start), Some(b'+') | Some(b'-'))
            || bytes.get(zone_start + 3) != Some(&b':')
            || !bytes
                .get(zone_start + 1..zone_start + 3)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_digit))
            || !bytes
                .get(zone_start + 4..zone_start + 6)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_digit))
        {
            return Err(B3Error::InvalidTimestamp);
        }
        let offset_hour = value[zone_start + 1..zone_start + 3].parse::<u32>().ok();
        let offset_minute = value[zone_start + 4..zone_start + 6].parse::<u32>().ok();
        if !matches!((offset_hour, offset_minute), (Some(0..=23), Some(0..=59))) {
            return Err(B3Error::InvalidTimestamp);
        }
    }
    Ok(())
}

fn digest_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        // Writing into a String cannot fail, so avoid an unwrap/expect on this
        // infallible formatting path.
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// A compact cross-agent handoff.  Artifacts are references, not file content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Handoff {
    pub handoff_id: String,
    pub from: String,
    pub to: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub artifacts: Vec<String>,
    pub created_at_ms: u64,
}

impl Handoff {
    pub fn new(
        handoff_id: impl Into<String>,
        from: impl Into<String>,
        to: Option<String>,
        summary: impl Into<String>,
        artifacts: Vec<String>,
        created_at_ms: u64,
    ) -> Result<Self, B3Error> {
        let handoff = Self {
            handoff_id: handoff_id.into(),
            from: from.into(),
            to,
            summary: summary.into(),
            artifacts,
            created_at_ms,
        };
        handoff.validate()?;
        Ok(handoff)
    }

    pub fn validate(&self) -> Result<(), B3Error> {
        id(&self.handoff_id, "handoff_id")?;
        id(&self.from, "from")?;
        if let Some(to) = &self.to {
            id(to, "to")?;
        }
        bounded_single_line(&self.summary, "summary", MAX_HANDOFF_SUMMARY_BYTES)?;
        if self.artifacts.len() > MAX_HANDOFF_ARTIFACTS {
            return Err(B3Error::ArtifactLimit {
                max: MAX_HANDOFF_ARTIFACTS,
            });
        }
        for artifact in &self.artifacts {
            validate_artifact_path(artifact)?;
        }
        Ok(())
    }
}

/// Versioned handoff exchanged by headless agents.
///
/// `digest` is the lowercase SHA-256 of the canonical JSON representation of
/// every field except `digest`.  The digest is computed over borrowed views,
/// so validating or signing a record does not clone its potentially large
/// summary or artifact list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HandoffRecord {
    pub schema_version: u16,
    pub from: String,
    pub to: String,
    pub claim_id: String,
    pub summary: String,
    pub artifacts: Vec<String>,
    pub session_id: String,
    pub created_at: String,
    pub digest: String,
}

#[derive(Debug, Serialize)]
struct HandoffUnsigned<'a> {
    schema_version: u16,
    from: &'a str,
    to: &'a str,
    claim_id: &'a str,
    summary: &'a str,
    artifacts: &'a [String],
    session_id: &'a str,
    created_at: &'a str,
}

impl HandoffRecord {
    /// Construct and sign a record in one operation.
    pub fn new(
        from: impl Into<String>,
        to: impl Into<String>,
        claim_id: impl Into<String>,
        summary: impl Into<String>,
        artifacts: Vec<String>,
        session_id: impl Into<String>,
        created_at: impl Into<String>,
    ) -> Result<Self, B3Error> {
        let mut record = Self {
            schema_version: HANDOFF_SCHEMA_VERSION,
            from: from.into(),
            to: to.into(),
            claim_id: claim_id.into(),
            summary: summary.into(),
            artifacts,
            session_id: session_id.into(),
            created_at: created_at.into(),
            digest: String::new(),
        };
        record.validate_without_digest()?;
        record.digest = record.compute_digest()?;
        record.validate()?;
        Ok(record)
    }

    /// Build a record from an existing wire value and verify its digest.
    pub fn from_wire(value: Self) -> Result<Self, B3Error> {
        value.validate()?;
        Ok(value)
    }

    pub fn decode_line(line: &str) -> Result<Self, B3Error> {
        if line.len() > MAX_HANDOFF_RECORD_BYTES
            || line.bytes().filter(|byte| *byte == b'\n').count() > 1
        {
            return Err(B3Error::RecordTooLong {
                max: MAX_HANDOFF_RECORD_BYTES,
            });
        }
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let value: Self = serde_json::from_str(line).map_err(|_| B3Error::InvalidId {
            field: "handoff_json",
        })?;
        Self::from_wire(value)
    }

    pub fn canonical_bytes(&self) -> Result<Vec<u8>, B3Error> {
        serde_json::to_vec(&HandoffUnsigned {
            schema_version: self.schema_version,
            from: &self.from,
            to: &self.to,
            claim_id: &self.claim_id,
            summary: &self.summary,
            artifacts: &self.artifacts,
            session_id: &self.session_id,
            created_at: &self.created_at,
        })
        .map_err(|_| B3Error::RecordTooLong {
            max: MAX_HANDOFF_RECORD_BYTES,
        })
    }

    pub fn compute_digest(&self) -> Result<String, B3Error> {
        Ok(digest_hex(&self.canonical_bytes()?))
    }

    pub fn verify_digest(&self) -> Result<(), B3Error> {
        let expected = self.compute_digest()?;
        if self.digest == expected {
            Ok(())
        } else {
            Err(B3Error::DigestMismatch)
        }
    }

    /// Validate schema, bounds, paths, and digest without mutating the record.
    pub fn validate(&self) -> Result<(), B3Error> {
        self.validate_without_digest()?;
        // An empty digest is only valid during construction, never on the
        // wire.  Enforce the exact SHA-256 text shape to reject ambiguity.
        if self.digest.len() != 64 || !self.digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(B3Error::DigestMismatch);
        }
        self.verify_digest()?;
        let wire_len = serde_json::to_vec(self)
            .map_err(|_| B3Error::RecordTooLong {
                max: MAX_HANDOFF_RECORD_BYTES,
            })?
            .len();
        if wire_len > MAX_HANDOFF_RECORD_BYTES {
            return Err(B3Error::RecordTooLong {
                max: MAX_HANDOFF_RECORD_BYTES,
            });
        }
        Ok(())
    }

    fn validate_without_digest(&self) -> Result<(), B3Error> {
        if self.schema_version != HANDOFF_SCHEMA_VERSION {
            return Err(B3Error::SchemaVersion {
                found: self.schema_version,
                expected: HANDOFF_SCHEMA_VERSION,
            });
        }
        id(&self.from, "from")?;
        id(&self.to, "to")?;
        id(&self.claim_id, "claim_id")?;
        id(&self.session_id, "session_id")?;
        if self.summary.trim().is_empty() {
            return Err(B3Error::Empty { field: "summary" });
        }
        if self.summary.len() > MAX_HANDOFF_SUMMARY_BYTES {
            return Err(B3Error::SummaryTooLong {
                max: MAX_HANDOFF_SUMMARY_BYTES,
            });
        }
        if self.summary.contains(['\r', '\n', '\0']) {
            return Err(B3Error::Newline { field: "summary" });
        }
        if looks_like_secret(&self.summary) {
            return Err(B3Error::SecretPayload { field: "summary" });
        }
        if self.artifacts.len() > MAX_HANDOFF_ARTIFACTS {
            return Err(B3Error::ArtifactLimit {
                max: MAX_HANDOFF_ARTIFACTS,
            });
        }
        for artifact in &self.artifacts {
            validate_artifact_path(artifact)?;
        }
        validate_timestamp(&self.created_at)?;
        Ok(())
    }

    /// Check recipient and session identity before a caller appends the
    /// record.  This method has no filesystem side effects.
    pub fn validate_for(&self, recipient: &str, session_id: &str) -> Result<(), B3Error> {
        self.validate()?;
        if self.to != recipient {
            return Err(B3Error::RecipientMismatch {
                expected: recipient.to_owned(),
                actual: self.to.clone(),
            });
        }
        if self.session_id != session_id {
            return Err(B3Error::SessionMismatch {
                expected: session_id.to_owned(),
                actual: self.session_id.clone(),
            });
        }
        Ok(())
    }

    /// Encode one bounded JSONL record.  The final newline is included.
    pub fn encode_line(&self) -> Result<String, B3Error> {
        self.validate()?;
        let mut bytes = serde_json::to_vec(self).map_err(|_| B3Error::RecordTooLong {
            max: MAX_HANDOFF_RECORD_BYTES,
        })?;
        if bytes.len() + 1 > MAX_HANDOFF_RECORD_BYTES {
            return Err(B3Error::RecordTooLong {
                max: MAX_HANDOFF_RECORD_BYTES,
            });
        }
        bytes.push(b'\n');
        String::from_utf8(bytes).map_err(|_| B3Error::RecordTooLong {
            max: MAX_HANDOFF_RECORD_BYTES,
        })
    }
}

fn looks_like_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("begin private key")
        || lower.contains("api_key=")
        || lower.contains("api-key=")
        || lower.contains("apikey=")
        || lower.contains("access_token=")
        || lower.contains("secret=")
        || lower
            .split(|character: char| {
                character.is_whitespace() || matches!(character, '"' | '\'' | '=' | ':' | ',')
            })
            .any(|token| {
                (token.starts_with("sk-") && token.len() >= 12)
                    || (token.starts_with("ghp_") && token.len() >= 12)
                    || (token.starts_with("akia") && token.len() >= 16)
            })
}

/// Schema and record bounds for historical external-runtime intent records
/// retained so legacy session journals continue to decode deterministically.
pub const RUNTIME_INTENT_SCHEMA_VERSION: u16 = 1;
pub const MAX_RUNTIME_INTENT_BYTES: usize = 64 * 1024;
pub const MAX_RUNTIME_ARGUMENTS: usize = 64;
pub const MAX_RUNTIME_ARGUMENT_BYTES: usize = 4096;
/// Correlation IDs originate in the bounded headless protocol. Keeping the
/// limit here avoids making durable b3 records depend on a transport module.
pub const MAX_RUNTIME_SOURCE_REQUEST_ID_BYTES: usize = 128;
pub const MAX_RUNTIME_TOKENS: u64 = 10_000_000;
pub const MAX_RUNTIME_WALL_CLOCK_MS: u64 = 24 * 60 * 60 * 1_000;
pub const MAX_RUNTIME_ATTEMPTS: u32 = 64;
pub const MAX_RUNTIME_DISK_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceBudget {
    pub tokens: u64,
    pub wall_clock_ms: u64,
    pub attempts: u32,
    pub disk_bytes: u64,
}

impl ResourceBudget {
    pub fn fits_within(self, limit: Self) -> bool {
        self.tokens <= limit.tokens
            && self.wall_clock_ms <= limit.wall_clock_ms
            && self.attempts <= limit.attempts
            && self.disk_bytes <= limit.disk_bytes
    }

    pub fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            tokens: self.tokens.checked_add(other.tokens)?,
            wall_clock_ms: self.wall_clock_ms.checked_add(other.wall_clock_ms)?,
            attempts: self.attempts.checked_add(other.attempts)?,
            disk_bytes: self.disk_bytes.checked_add(other.disk_bytes)?,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EnvelopeStatus {
    Active,
    Exhausted,
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceEnvelope {
    pub envelope_id: String,
    pub owner: String,
    pub limit: ResourceBudget,
    pub spent: ResourceBudget,
    pub status: EnvelopeStatus,
}

impl ResourceEnvelope {
    pub fn new(
        envelope_id: impl Into<String>,
        owner: impl Into<String>,
        limit: ResourceBudget,
    ) -> Result<Self, B3Error> {
        let value = Self {
            envelope_id: envelope_id.into(),
            owner: owner.into(),
            limit,
            spent: ResourceBudget::default(),
            status: EnvelopeStatus::Active,
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<(), B3Error> {
        id(&self.envelope_id, "envelope_id")?;
        id(&self.owner, "owner")?;
        if !self.spent.fits_within(self.limit) {
            return Err(B3Error::BudgetExceeded { field: "envelope" });
        }
        Ok(())
    }

    pub fn record(&mut self, cost: ResourceBudget) -> Result<(), B3Error> {
        if self.status != EnvelopeStatus::Active {
            return Err(B3Error::LeaseInactive);
        }
        let next = self
            .spent
            .checked_add(cost)
            .ok_or(B3Error::BudgetExceeded { field: "envelope" })?;
        if !next.fits_within(self.limit) {
            return Err(B3Error::BudgetExceeded { field: "envelope" });
        }
        self.spent = next;
        if self.spent == self.limit {
            self.status = EnvelopeStatus::Exhausted;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParentLeaseRef {
    pub parent_lease_id: String,
    pub nested_run_id: String,
    pub max_tokens: u64,
}

impl ParentLeaseRef {
    pub fn validate(&self) -> Result<(), B3Error> {
        id(&self.parent_lease_id, "parent_lease_id")?;
        id(&self.nested_run_id, "nested_run_id")
    }
}

/// The external b3ehive owner selected by a historical runtime slash command.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeIntentKind {
    Compete,
    Loop,
    Execute,
    Explore,
}

impl RuntimeIntentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compete => "compete",
            Self::Loop => "loop",
            Self::Execute => "execute",
            Self::Explore => "explore",
        }
    }
}

/// A durable request for an external b3ehive runtime.
///
/// The record is deliberately inert. It preserves the exact decoded slash
/// arguments, a route decision, and bounded resource attribution. Persisting
/// it means only that the intent is ready for a separate owner to consume; it
/// does not mean a competition, loop, scheduler, worker, or network call ran.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeIntent {
    pub schema_version: u16,
    pub intent_id: String,
    pub kind: RuntimeIntentKind,
    pub parent_ref: String,
    pub args: Vec<String>,
    pub route: RouteDecision,
    pub envelope: ResourceEnvelope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_lease: Option<ParentLeaseRef>,
    /// Optional durable idempotency key supplied by a composed headless
    /// client. TUI-created intents have no transport request ID and leave both
    /// source fields absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_request_id: Option<String>,
    /// Lowercase SHA-256 of the normalized source request, excluding its ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_fingerprint: Option<String>,
    pub session_id: String,
    pub created_at_ms: u64,
}

impl RuntimeIntent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        intent_id: impl Into<String>,
        kind: RuntimeIntentKind,
        parent_ref: impl Into<String>,
        args: Vec<String>,
        route: RouteDecision,
        envelope: ResourceEnvelope,
        parent_lease: Option<ParentLeaseRef>,
        session_id: impl Into<String>,
        created_at_ms: u64,
    ) -> Result<Self, B3Error> {
        let intent = Self {
            schema_version: RUNTIME_INTENT_SCHEMA_VERSION,
            intent_id: intent_id.into(),
            kind,
            parent_ref: parent_ref.into(),
            args,
            route,
            envelope,
            parent_lease,
            source_request_id: None,
            request_fingerprint: None,
            session_id: session_id.into(),
            created_at_ms,
        };
        intent.validate()?;
        Ok(intent)
    }

    /// Associate this inert intent with one durable headless idempotency key.
    /// Both values are validated together so a partially keyed record can
    /// never enter a session journal.
    pub fn with_source_request(
        mut self,
        request_id: impl Into<String>,
        fingerprint: impl Into<String>,
    ) -> Result<Self, B3Error> {
        self.source_request_id = Some(request_id.into());
        self.request_fingerprint = Some(fingerprint.into());
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), B3Error> {
        if self.schema_version != RUNTIME_INTENT_SCHEMA_VERSION {
            return Err(B3Error::SchemaVersion {
                found: self.schema_version,
                expected: RUNTIME_INTENT_SCHEMA_VERSION,
            });
        }
        id(&self.intent_id, "intent_id")?;
        id(&self.parent_ref, "parent_ref")?;
        id(&self.session_id, "session_id")?;
        if self.args.is_empty() {
            return Err(B3Error::Empty {
                field: "runtime args",
            });
        }
        if self.args.len() > MAX_RUNTIME_ARGUMENTS {
            return Err(B3Error::TooMany {
                field: "runtime args",
                max: MAX_RUNTIME_ARGUMENTS,
            });
        }
        for argument in &self.args {
            bounded_single_line(argument, "runtime argument", MAX_RUNTIME_ARGUMENT_BYTES)?;
            if looks_like_secret(argument) {
                return Err(B3Error::SecretPayload {
                    field: "runtime argument",
                });
            }
        }
        self.route.validate()?;
        self.envelope.validate()?;
        if self.route.parent_ref != self.parent_ref {
            return Err(B3Error::InvalidId {
                field: "route parent_ref",
            });
        }
        if self.envelope.owner != self.kind.as_str() {
            return Err(B3Error::InvalidId {
                field: "envelope owner",
            });
        }
        let expected_route = format!("external_{}", self.kind.as_str());
        if self.route.route_class != expected_route
            || self.route.runner != "external_b3ehive"
            || self.route.validator_strength != "host_selected"
            || self.envelope.status != EnvelopeStatus::Active
            || self.envelope.spent != ResourceBudget::default()
        {
            return Err(B3Error::InvalidId {
                field: "runtime route",
            });
        }
        let budget = self.envelope.limit;
        if budget.tokens == 0
            || budget.tokens > MAX_RUNTIME_TOKENS
            || budget.wall_clock_ms == 0
            || budget.wall_clock_ms > MAX_RUNTIME_WALL_CLOCK_MS
            || budget.attempts == 0
            || budget.attempts > MAX_RUNTIME_ATTEMPTS
            || budget.disk_bytes == 0
            || budget.disk_bytes > MAX_RUNTIME_DISK_BYTES
        {
            return Err(B3Error::BudgetExceeded {
                field: "runtime intent",
            });
        }
        if let Some(parent) = &self.parent_lease {
            parent.validate()?;
            if parent.max_tokens == 0 || parent.max_tokens < budget.tokens {
                return Err(B3Error::BudgetExceeded {
                    field: "parent lease",
                });
            }
        }
        match (&self.source_request_id, &self.request_fingerprint) {
            (Some(request_id), Some(fingerprint)) => {
                if request_id.trim().is_empty()
                    || request_id.len() > MAX_RUNTIME_SOURCE_REQUEST_ID_BYTES
                    || request_id.chars().any(char::is_control)
                {
                    return Err(B3Error::InvalidId {
                        field: "runtime source request_id",
                    });
                }
                if fingerprint.len() != 64
                    || !fingerprint
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err(B3Error::InvalidId {
                        field: "runtime request fingerprint",
                    });
                }
            }
            (None, None) => {}
            _ => {
                return Err(B3Error::InvalidId {
                    field: "runtime request identity",
                });
            }
        }
        let encoded = serde_json::to_vec(self).map_err(|_| B3Error::RecordTooLong {
            max: MAX_RUNTIME_INTENT_BYTES,
        })?;
        if encoded.len() > MAX_RUNTIME_INTENT_BYTES {
            return Err(B3Error::RecordTooLong {
                max: MAX_RUNTIME_INTENT_BYTES,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteDecision {
    pub route_id: String,
    pub parent_ref: String,
    pub route_class: String,
    pub runner: String,
    pub validator_strength: String,
}

impl RouteDecision {
    pub fn validate(&self) -> Result<(), B3Error> {
        id(&self.route_id, "route_id")?;
        id(&self.parent_ref, "parent_ref")?;
        bounded_single_line(&self.route_class, "route_class", 128)?;
        bounded_single_line(&self.runner, "runner", 128)?;
        bounded_single_line(&self.validator_strength, "validator_strength", 128)
    }
}
