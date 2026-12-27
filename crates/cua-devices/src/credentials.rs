//! Process-local, zero-disk, single-use in-memory credential vault (`CredentialVault`).
//!
//! Used to pass transient secrets (e.g. VNC passwords, ADB wireless pairing codes,
//! remote unlock passwords) over local same-user IPC without ever writing them to
//! `deskdive.toml`, `device-state.json`, CLI argv, logs, or error receipts.
//!
//! Invariants:
//! - Secrets live exclusively in RAM wrapped in [`zeroize::Zeroizing<String>`].
//! - Each issued `credential_ref` (`cred_<hex>`) is consumed AT MOST ONCE and
//!   immediately removed + zeroized on take, expiry, or vault drop.
//! - Expired entries are opportunistically purged on every issue/consume call.
//! - `Debug` implementations never print stored secret bytes.

use std::collections::HashMap;
use std::fmt;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::model::{DeviceError, now_unix_ms};

/// Default transient credential TTL (2 minutes), configurable per request or runtime.
pub const DEFAULT_CREDENTIAL_TTL_MS: u64 = 120_000;

/// Wire/API receipt returned when a transient secret is deposited into [`CredentialVault`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedCredentialRef {
    pub credential_ref: String,
    pub expires_at_ms: u64,
}

struct VaultEntry {
    secret: Zeroizing<String>,
    purpose: Option<String>,
    expires_at_ms: u64,
}

impl fmt::Debug for VaultEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultEntry")
            .field("secret", &"[REDACTED]")
            .field("purpose", &self.purpose)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// Process-local, single-use, zero-disk credential store.
pub struct CredentialVault {
    default_ttl_ms: u64,
    entries: Mutex<HashMap<String, VaultEntry>>,
}

impl fmt::Debug for CredentialVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_count = self.entries.lock().len();
        f.debug_struct("CredentialVault")
            .field("default_ttl_ms", &self.default_ttl_ms)
            .field("active_entries", &active_count)
            .finish()
    }
}

impl Default for CredentialVault {
    fn default() -> Self {
        Self::new(DEFAULT_CREDENTIAL_TTL_MS)
    }
}

impl CredentialVault {
    #[must_use]
    pub fn new(default_ttl_ms: u64) -> Self {
        Self {
            default_ttl_ms: if default_ttl_ms == 0 {
                DEFAULT_CREDENTIAL_TTL_MS
            } else {
                default_ttl_ms
            },
            entries: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn default_ttl_ms(&self) -> u64 {
        self.default_ttl_ms
    }

    #[must_use]
    pub fn active_len(&self) -> usize {
        let now = now_unix_ms();
        let mut guard = self.entries.lock();
        guard.retain(|_, entry| entry.expires_at_ms > now);
        guard.len()
    }

    /// Store one secret in memory only and return its opaque single-use reference.
    ///
    /// `ttl_ms: Some(0) | None` falls back to `default_ttl_ms` (120_000 ms by default):
    /// single-use transient credentials are never permitted to be non-expiring.
    /// Expiry consistently treats `now >= expires_at_ms` as expired (`expires_at_ms > now` as live).
    pub fn issue(
        &self,
        secret: String,
        purpose: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<IssuedCredentialRef, DeviceError> {
        // Wrap immediately so any early return still zeroizes the caller's secret buffer.
        let secret = Zeroizing::new(secret);
        if secret.is_empty() {
            return Err(DeviceError::InvalidRequest {
                message: "credential secret must not be empty".to_owned(),
            });
        }
        let now = now_unix_ms();
        let effective_ttl = match ttl_ms {
            Some(0) | None => self.default_ttl_ms,
            Some(ms) => ms,
        };
        let expires_at_ms = now.saturating_add(effective_ttl);
        let credential_ref = format!("cred_{}", Uuid::new_v4().simple());
        let cleaned_purpose = purpose
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());

        let mut guard = self.entries.lock();
        guard.retain(|_, entry| entry.expires_at_ms > now);
        guard.insert(
            credential_ref.clone(),
            VaultEntry {
                secret,
                purpose: cleaned_purpose,
                expires_at_ms,
            },
        );
        Ok(IssuedCredentialRef {
            credential_ref,
            expires_at_ms,
        })
    }

    /// Atomically remove and return the stored secret once.
    ///
    /// Any subsequent call with the same `credential_ref` fails with `InvalidRequest`.
    /// Expired entries are dropped (zeroized) immediately and return `InvalidRequest`.
    pub fn consume(&self, credential_ref: &str) -> Result<Zeroizing<String>, DeviceError> {
        let trimmed = credential_ref.trim();
        if trimmed.is_empty() {
            return Err(DeviceError::InvalidRequest {
                message: "credential_ref must not be empty".to_owned(),
            });
        }
        let now = now_unix_ms();
        let entry = {
            let mut guard = self.entries.lock();
            guard.retain(|k, entry| k == trimmed || entry.expires_at_ms > now);
            guard.remove(trimmed)
        };
        let Some(entry) = entry else {
            return Err(DeviceError::InvalidRequest {
                message: "credential_ref not found or already consumed".to_owned(),
            });
        };
        if now >= entry.expires_at_ms {
            drop(entry);
            return Err(DeviceError::InvalidRequest {
                message: "credential_ref expired".to_owned(),
            });
        }
        Ok(entry.secret)
    }

    /// Explicitly clear and zeroize all held credentials.
    pub fn clear_all(&self) {
        self.entries.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_consume_once_and_reject_second_use() {
        let vault = CredentialVault::default();
        let issued = vault
            .issue("super-secret-pass".to_owned(), Some("vnc".to_owned()), None)
            .expect("issue");
        assert!(issued.credential_ref.starts_with("cred_"));
        assert!(issued.expires_at_ms > now_unix_ms().saturating_sub(1_000));

        let debug_str = format!("{vault:?}");
        assert!(!debug_str.contains("super-secret-pass"));

        let first = vault.consume(&issued.credential_ref).expect("first consume");
        assert_eq!(first.as_str(), "super-secret-pass");
        drop(first);

        let second = vault.consume(&issued.credential_ref);
        assert!(matches!(second, Err(DeviceError::InvalidRequest { .. })));
        assert_eq!(vault.active_len(), 0);
    }

    #[test]
    fn rejects_empty_secret_and_expires_after_ttl() {
        let vault = CredentialVault::default();
        assert!(matches!(
            vault.issue(String::new(), None, None),
            Err(DeviceError::InvalidRequest { .. })
        ));

        let issued = vault
            .issue("short-lived".to_owned(), None, Some(1))
            .expect("issue short");
        std::thread::sleep(std::time::Duration::from_millis(15));
        let err = vault.consume(&issued.credential_ref);
        assert!(matches!(err, Err(DeviceError::InvalidRequest { .. })));
        assert_eq!(vault.active_len(), 0);
    }
}
