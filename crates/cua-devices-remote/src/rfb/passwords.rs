//! Route-isolated, memory-only VNC/PVE ticket password store.
//!
//! Secrets live exclusively in process memory keyed by the full
//! [`CanonicalRouteIdentity`] plus connection generation. They are never
//! persisted to disk and never included in `Debug`/`Display` or logs.
//!
//! Because `CanonicalRouteIdentity::SshTunnelVnc` includes `ssh_host`, two
//! tunnels that both point at `localhost:5900` through different bastion hosts
//! (`bastion-a` vs `bastion-b`) never collide or share credentials.

use std::collections::HashMap;
use std::fmt;

use crate::types::{CanonicalRouteIdentity, SecretString};

/// In-memory credential store cleared on disconnect/generation revocation.
#[derive(Default)]
pub struct RoutePasswordStore {
    entries: HashMap<(CanonicalRouteIdentity, u64), SecretString>,
}

impl RoutePasswordStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a password for the exact route and connection generation.
    pub fn store(&mut self, route: CanonicalRouteIdentity, generation: u64, password: SecretString) {
        self.entries.insert((route, generation), password);
    }

    /// Looks up the secret for an exact route+generation pair.
    #[must_use]
    pub fn get(&self, route: &CanonicalRouteIdentity, generation: u64) -> Option<&SecretString> {
        self.entries.get(&(route.clone(), generation))
    }

    /// Exposes the raw secret string for handshake construction only.
    #[must_use]
    pub fn get_secret(&self, route: &CanonicalRouteIdentity, generation: u64) -> Option<&str> {
        self.get(route, generation).map(|secret| secret.expose())
    }

    #[must_use]
    pub fn contains(&self, route: &CanonicalRouteIdentity, generation: u64) -> bool {
        self.entries.contains_key(&(route.clone(), generation))
    }

    /// Revokes a single connection generation for a route.
    pub fn clear_generation(&mut self, route: &CanonicalRouteIdentity, generation: u64) -> bool {
        self.entries.remove(&(route.clone(), generation)).is_some()
    }

    /// Revokes every generation stored for a route (disconnect/revocation).
    pub fn clear_route(&mut self, route: &CanonicalRouteIdentity) -> usize {
        let before = self.entries.len();
        self.entries.retain(|(stored_route, _), _| stored_route != route);
        before.saturating_sub(self.entries.len())
    }

    /// Clears all in-memory passwords.
    pub fn clear_all(&mut self) {
        self.entries.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl fmt::Debug for RoutePasswordStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutePasswordStore")
            .field("entries", &self.entries.len())
            .finish()
    }
}
