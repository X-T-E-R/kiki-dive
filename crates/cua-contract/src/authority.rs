// Ported from upstream lymvista/DeskDive (src/control/owner/authority.rs:5-33)
// Extended for client-bound, domain-scoped, service-instance-bound leases.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Monotonically increasing epoch governing revocable execution authority.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ExecutionEpoch(pub u64);

/// Opaque identifier of a single acquired execution grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GrantId(pub u64);

/// Exclusive foreground controller identity for a desktop session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantOwner {
    Voice,
    Cli,
    Tui,
    Mcp,
    Uplink,
}

/// Concrete client process behind a grant. `GrantOwner` is only a class and
/// must never be used as an individual holder identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientIdentity {
    pub client_id: String,
    pub owner: GrantOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

impl ClientIdentity {
    pub fn new(client_id: impl Into<String>, owner: GrantOwner, pid: Option<u32>) -> Self {
        Self {
            client_id: client_id.into(),
            owner,
            pid,
        }
    }

    pub fn is_valid(&self) -> bool {
        !self.client_id.trim().is_empty()
    }
}

/// Real input domain that shares one exclusive writer regardless of which
/// configuration directory or temporary directory a client runs under.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InputDomain(pub String);

impl InputDomain {
    pub const LOCAL_DESKTOP: &'static str = "local:desktop";

    pub fn local_desktop() -> Self {
        Self(Self::LOCAL_DESKTOP.to_owned())
    }

    pub fn new(domain: impl Into<String>) -> Self {
        Self(domain.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Deterministic, filesystem-safe lock name for this input domain.
    ///
    /// The key depends only on the domain string, so different configuration
    /// or temporary directories that target the same input domain resolve to
    /// one lock. Only ASCII lowercase letters, digits, `-` and `_` are emitted
    /// verbatim; every other byte is percent-encoded with lowercase hex. The
    /// mapping is injective, and the lowercase-only output also prevents two
    /// distinct domains from colliding on case-insensitive filesystems.
    pub fn lock_key(&self) -> String {
        let mut key = String::from("cua-domain-");
        for &byte in self.0.as_bytes() {
            if byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_') {
                key.push(char::from(byte));
            } else {
                push_percent_encoded(&mut key, byte);
            }
        }
        key
    }
}

fn push_percent_encoded(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('%');
    for nibble in [byte >> 4, byte & 0x0f] {
        out.push(char::from(HEX[usize::from(nibble)]));
    }
}

/// Held lease required before any input action is accepted by the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseToken {
    pub lease_id: GrantId,
    pub holder: ClientIdentity,
    pub domain: InputDomain,
    pub service_instance_id: Uuid,
    pub epoch: ExecutionEpoch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
}

/// Provenance attached to an asynchronously proposed control step or review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalOrigin {
    pub session_id: String,
    pub epoch: ExecutionEpoch,
    pub generation_id: u64,
    pub turn_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseToken>,
}
