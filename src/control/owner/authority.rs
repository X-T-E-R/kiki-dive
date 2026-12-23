// Ported from upstream lymvista/DeskDive (src/control/owner/authority.rs:5-33)
// Extended for client-bound, domain-scoped, service-instance-bound leases.

use std::time::{Duration, Instant};

use cua_contract::IpcErrorCode;
pub use cua_contract::{ClientIdentity, ExecutionEpoch, GrantId, GrantOwner, InputDomain, LeaseToken};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::holder_process::HolderProcess;

/// Provenance attached to an asynchronously proposed control step or review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalOrigin {
    pub session_id: String,
    pub epoch: ExecutionEpoch,
    pub generation_id: u64,
    pub turn_id: u64,
}

/// Handle returned when an execution grant is acquired from [`Authority`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantLease {
    pub id: GrantId,
    pub owner: GrantOwner,
    pub epoch: ExecutionEpoch,
    pub expires_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct Grant {
    id: GrantId,
    owner: GrantOwner,
    epoch: ExecutionEpoch,
    expires_at: Option<Instant>,
}

/// Individual-client lease bound to one input domain and service instance.
#[derive(Debug)]
struct ActiveLease {
    token: LeaseToken,
    expires_at: Option<Instant>,
    expiry_handled: bool,
    holder_process: Option<HolderProcess>,
}

/// Outcome of detecting an exited holder process on the recorded lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeadHolderReclaim {
    /// Live lease reclaimed and removed; the old token is now stale.
    Active(GrantId),
    /// Expired lease record retained for `LeaseExpired` semantics; residual
    /// held inputs still need cleanup before a new lease takes over.
    Expired(GrantId),
}

/// Rejection causes for client-bound, domain-scoped execution leases.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LeaseError {
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Execution authority is blocked")]
    Blocked,
    #[error("Invalid lease: {0}")]
    LeaseInvalid(String),
    #[error("Execution lease has expired")]
    LeaseExpired,
    #[error("Lease domain '{actual}' does not match active domain '{expected}'")]
    DomainMismatch { expected: String, actual: String },
    #[error("Lease belongs to a different service instance")]
    InstanceMismatch,
    #[error("Lease holder mismatch: {0}")]
    HolderMismatch(String),
}

impl LeaseError {
    /// Contract wire code corresponding to this lease rejection.
    pub fn code(&self) -> IpcErrorCode {
        match self {
            Self::Busy(_) => IpcErrorCode::Busy,
            Self::Blocked => IpcErrorCode::Blocked,
            Self::LeaseInvalid(_) => IpcErrorCode::LeaseInvalid,
            Self::LeaseExpired => IpcErrorCode::LeaseExpired,
            Self::DomainMismatch { .. } => IpcErrorCode::DomainMismatch,
            Self::InstanceMismatch => IpcErrorCode::InstanceMismatch,
            Self::HolderMismatch(_) => IpcErrorCode::HolderMismatch,
        }
    }
}

/// Single authoritative arbiter of `ExecutionEpoch` and active execution grants.
#[derive(Debug)]
pub struct Authority {
    epoch: ExecutionEpoch,
    active: bool,
    next_id: u64,
    grant: Option<Grant>,
    active_lease: Option<ActiveLease>,
    service_instance_id: Uuid,
    domain: InputDomain,
}

impl Default for Authority {
    fn default() -> Self {
        Self::new()
    }
}

impl Authority {
    pub fn new() -> Self {
        Self::with_scope(Uuid::new_v4(), InputDomain::local_desktop())
    }

    /// Creates an authority bound to one service instance and one real input domain.
    pub fn with_scope(service_instance_id: Uuid, domain: InputDomain) -> Self {
        Self {
            epoch: ExecutionEpoch(1),
            active: true,
            next_id: 1,
            grant: None,
            active_lease: None,
            service_instance_id,
            domain,
        }
    }

    pub fn service_instance_id(&self) -> Uuid {
        self.service_instance_id
    }

    pub fn domain(&self) -> &InputDomain {
        &self.domain
    }

    pub fn epoch(&self) -> ExecutionEpoch {
        self.epoch
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    fn clear_expired_or_stale(&mut self, now: Instant) {
        if !self.active
            || self
                .grant
                .is_some_and(|grant| grant.epoch != self.epoch || grant.expires_at.is_some_and(|exp| now >= exp))
        {
            self.grant = None;
        }
        // Retain an expired active_lease record while its expiry has not yet been
        // drained via `expire_lease_if_due` so callers never lose the expired
        // `GrantId` during boundary handovers; stale-epoch / inactive records
        // are cleared immediately.
        if !self.active
            || self
                .active_lease
                .as_ref()
                .is_some_and(|lease| lease.token.epoch != self.epoch)
        {
            self.active_lease = None;
        }
    }

    /// Returns the active grant owner as of `now`, clearing any expired lease.
    pub fn owner(&mut self, now: Instant) -> Option<GrantOwner> {
        self.clear_expired_or_stale(now);
        self.grant.map(|g| g.owner)
    }

    /// Non-mutating snapshot of the current owner without updating expiry state.
    pub fn current_owner(&self) -> Option<GrantOwner> {
        self.grant
            .filter(|g| self.active && g.epoch == self.epoch && g.expires_at.is_none_or(|exp| Instant::now() < exp))
            .map(|g| g.owner)
    }

    /// Acquires the single foreground grant if unheld or expired.
    pub fn acquire(
        &mut self,
        owner: GrantOwner,
        ttl: Option<Duration>,
        now: Instant,
    ) -> Result<GrantLease, GrantOwner> {
        if let Some(holder) = self.owner(now) {
            return Err(holder);
        }
        // Handing the foreground grant over to a legacy owner clears the expired
        // lease's process tracking so a later old-process exit cannot release
        // inputs belonging to the new holder; the record itself stays for LeaseExpired.
        if let Some(lease) = self.active_lease.as_mut()
            && lease.expires_at.is_some_and(|exp| now >= exp)
        {
            lease.holder_process = None;
        }
        let id = GrantId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let expires_at = ttl.and_then(|dur| now.checked_add(dur));
        let grant = Grant {
            id,
            owner,
            epoch: self.epoch,
            expires_at,
        };
        self.grant = Some(grant);
        Ok(GrantLease {
            id,
            owner,
            epoch: self.epoch,
            expires_at,
        })
    }

    /// Acquires a client-bound lease for `domain` if the authority is active and unheld.
    pub fn acquire_lease(
        &mut self,
        holder: ClientIdentity,
        domain: &InputDomain,
        ttl: Option<Duration>,
        now: Instant,
    ) -> Result<LeaseToken, LeaseError> {
        self.acquire_lease_with_peer_pid(holder, domain, ttl, now, None)
    }

    /// Acquires a client-bound lease while recording the OS-verified peer
    /// process from the IPC transport for dead-holder detection.
    pub(crate) fn acquire_lease_with_peer_pid(
        &mut self,
        holder: ClientIdentity,
        domain: &InputDomain,
        ttl: Option<Duration>,
        now: Instant,
        peer_pid: Option<u32>,
    ) -> Result<LeaseToken, LeaseError> {
        if !self.active {
            return Err(LeaseError::Blocked);
        }
        if !holder.is_valid() {
            return Err(LeaseError::HolderMismatch("Client identity must be non-empty".into()));
        }
        if domain != &self.domain {
            return Err(LeaseError::DomainMismatch {
                expected: self.domain.0.clone(),
                actual: domain.0.clone(),
            });
        }
        if let Some(owner) = self.owner(now) {
            return Err(LeaseError::Busy(owner));
        }
        if let Some(lease) = &self.active_lease {
            if lease.expires_at.is_some_and(|exp| now >= exp) {
                self.active_lease = None;
            } else {
                return Err(LeaseError::Busy(lease.token.holder.owner));
            }
        }
        let id = GrantId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let expires_at = ttl.and_then(|dur| now.checked_add(dur));
        let epoch = self.epoch;
        self.grant = Some(Grant {
            id,
            owner: holder.owner,
            epoch,
            expires_at,
        });
        let token = LeaseToken {
            lease_id: id,
            holder,
            domain: domain.clone(),
            service_instance_id: self.service_instance_id,
            epoch,
            ttl_ms: ttl
                .filter(|_| expires_at.is_some())
                .map(|dur| u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)),
        };
        self.active_lease = Some(ActiveLease {
            token: token.clone(),
            expires_at,
            expiry_handled: false,
            holder_process: peer_pid.map(HolderProcess::new),
        });
        Ok(token)
    }

    /// Atomically detects a lease whose recorded OS holder process is confirmed
    /// exited. A live lease is removed so its old token becomes stale; an
    /// expired lease record is kept so late callers still observe
    /// `LeaseExpired`, while consuming its process tracking so cleanup is
    /// reported once. Revoked and legacy grant states are never touched.
    pub(crate) fn reclaim_dead_holder_lease(&mut self, now: Instant) -> Option<DeadHolderReclaim> {
        if !self.active {
            return None;
        }
        self.clear_expired_or_stale(now);
        let active = self.active_lease.as_ref()?;
        if active.token.epoch != self.epoch
            || !active.holder_process.as_ref().is_some_and(HolderProcess::is_dead)
        {
            return None;
        }
        let lease_id = active.token.lease_id;
        let expired = active.expiry_handled || active.expires_at.is_some_and(|exp| now >= exp);
        if self.grant.is_some_and(|grant| grant.id == lease_id) {
            self.grant = None;
        }
        if expired {
            if let Some(active) = self.active_lease.as_mut() {
                active.holder_process = None;
            }
            Some(DeadHolderReclaim::Expired(lease_id))
        } else {
            self.active_lease = None;
            Some(DeadHolderReclaim::Active(lease_id))
        }
    }

    /// Releases a lease only when `holder` is the exact individual client that acquired it.
    pub fn release_lease(
        &mut self,
        lease_id: GrantId,
        holder: &ClientIdentity,
        now: Instant,
    ) -> Result<bool, LeaseError> {
        self.clear_expired_or_stale(now);
        let Some(active) = self.active_lease.as_ref() else {
            return Ok(false);
        };
        if active.expires_at.is_some_and(|exp| now >= exp) {
            if active.expiry_handled {
                self.active_lease = None;
            }
            return Ok(false);
        }
        if active.token.lease_id != lease_id {
            return Ok(false);
        }
        if active.token.holder != *holder {
            return Err(LeaseError::HolderMismatch(
                "Only the lease holder may release this lease".into(),
            ));
        }
        if self.grant.is_some_and(|grant| grant.id == lease_id) {
            self.grant = None;
        }
        self.active_lease = None;
        Ok(true)
    }

    /// Returns the currently active, unexpired lease token, if any.
    pub fn active_lease_token(&self, now: Instant) -> Option<LeaseToken> {
        if !self.active {
            return None;
        }
        let active = self.active_lease.as_ref()?;
        if active.token.epoch != self.epoch || active.expires_at.is_some_and(|exp| now >= exp) {
            return None;
        }
        Some(active.token.clone())
    }

    /// Returns the active lease's `(lease_id, expires_at)` deadline when a TTL is set
    /// and its expiry has not yet been handled.
    pub fn active_lease_deadline(&self) -> Option<(GrantId, Instant)> {
        let active = self.active_lease.as_ref().filter(|a| !a.expiry_handled)?;
        let deadline = active.expires_at?;
        Some((active.token.lease_id, deadline))
    }

    /// Marks the active lease's expiry handled and frees the grant slot when its
    /// server deadline has elapsed, returning its `GrantId`. The expired record is
    /// retained until replaced or revoked so late callers still observe `LeaseExpired`.
    pub fn expire_lease_if_due(&mut self, now: Instant) -> Option<GrantId> {
        let active = self.active_lease.as_mut()?;
        if active.expiry_handled || !active.expires_at.is_some_and(|exp| now >= exp) {
            return None;
        }
        active.expiry_handled = true;
        let expired_id = active.token.lease_id;
        if self.grant.is_some_and(|grant| grant.id == expired_id) {
            self.grant = None;
        }
        Some(expired_id)
    }

    /// Checks whether an asynchronous proposal remains valid under current authority.
    pub fn permits(&self, origin: &ProposalOrigin) -> bool {
        self.active && origin.epoch == self.epoch
    }

    /// Verifies that `presented` names the currently active, unexpired lease.
    pub fn permits_lease(&self, presented: &LeaseToken, now: Instant) -> Result<(), LeaseError> {
        self.verify_lease(presented, None, now)
    }

    /// Verifies both the proposal's epoch and the presented execution lease.
    pub fn permits_with_lease(
        &self,
        origin: &ProposalOrigin,
        presented: &LeaseToken,
        now: Instant,
    ) -> Result<(), LeaseError> {
        self.verify_lease(presented, Some(origin.epoch), now)
    }

    fn verify_lease(
        &self,
        presented: &LeaseToken,
        origin_epoch: Option<ExecutionEpoch>,
        now: Instant,
    ) -> Result<(), LeaseError> {
        if !self.active {
            return Err(LeaseError::Blocked);
        }
        if presented.service_instance_id != self.service_instance_id {
            return Err(LeaseError::InstanceMismatch);
        }
        if presented.domain != self.domain {
            return Err(LeaseError::DomainMismatch {
                expected: self.domain.0.clone(),
                actual: presented.domain.0.clone(),
            });
        }
        if !presented.holder.is_valid() {
            return Err(LeaseError::HolderMismatch("Client identity must be non-empty".into()));
        }
        if presented.epoch != self.epoch || origin_epoch.is_some_and(|epoch| epoch != self.epoch) {
            return Err(LeaseError::LeaseInvalid("Execution lease epoch is stale".into()));
        }
        let Some(active) = self.active_lease.as_ref() else {
            return Err(LeaseError::LeaseInvalid(
                "No active lease matches the presented token".into(),
            ));
        };
        if active.token.epoch != self.epoch {
            return Err(LeaseError::LeaseInvalid("Execution lease epoch is stale".into()));
        }
        if active.token.lease_id != presented.lease_id {
            return Err(LeaseError::LeaseInvalid(
                "Execution lease ID is stale or released".into(),
            ));
        }
        if active.token.holder != presented.holder {
            return Err(LeaseError::HolderMismatch(
                "Execution lease holder identity mismatch".into(),
            ));
        }
        if active.expires_at.is_some_and(|exp| now >= exp) {
            return Err(LeaseError::LeaseExpired);
        }
        Ok(())
    }

    /// Immediately invalidates any active grant and bumps `ExecutionEpoch`.
    pub fn revoke(&mut self) -> ExecutionEpoch {
        self.epoch = ExecutionEpoch(self.epoch.0.saturating_add(1));
        self.active = false;
        self.grant = None;
        self.active_lease = None;
        self.epoch
    }

    /// Re-enables execution authority on explicit reactivation without restoring prior grants.
    pub fn reactivate(&mut self) -> ExecutionEpoch {
        self.active = true;
        self.epoch
    }

    /// Releases the held grant when `id` matches the active grant.
    ///
    /// A released lease can never pass [`Self::permits_lease`] afterward.
    pub fn release(&mut self, id: GrantId) -> bool {
        let held = self.grant.is_some_and(|grant| grant.id == id);
        if held {
            self.grant = None;
        }
        if self
            .active_lease
            .as_ref()
            .is_some_and(|lease| lease.token.lease_id == id)
        {
            self.active_lease = None;
        }
        held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holder(client_id: &str, owner: GrantOwner) -> ClientIdentity {
        ClientIdentity::new(client_id, owner, Some(4242))
    }

    fn proposal(epoch: ExecutionEpoch) -> ProposalOrigin {
        ProposalOrigin {
            session_id: "session-a".into(),
            epoch,
            generation_id: 1,
            turn_id: 1,
        }
    }

    #[test]
    fn new_and_with_scope_expose_instance_and_domain() {
        let first = Authority::new();
        let second = Authority::new();
        assert_eq!(first.domain(), &InputDomain::local_desktop());
        assert_eq!(first.epoch(), ExecutionEpoch(1));
        assert!(first.is_active());
        assert_ne!(first.service_instance_id(), Uuid::nil());
        assert_ne!(first.service_instance_id(), second.service_instance_id());

        let instance = Uuid::new_v4();
        let domain = InputDomain::new("remote:test");
        let scoped = Authority::with_scope(instance, domain.clone());
        assert_eq!(scoped.service_instance_id(), instance);
        assert_eq!(scoped.domain(), &domain);
        assert_eq!(Authority::default().domain(), &InputDomain::local_desktop());
    }

    #[test]
    fn lease_round_trip_and_permits_bind_all_fields() {
        let instance = Uuid::from_u128(7);
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::with_scope(instance, domain.clone());
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);

        let token = auth
            .acquire_lease(client.clone(), &domain, Some(Duration::from_secs(30)), now)
            .unwrap();
        assert_eq!(token.lease_id, GrantId(1));
        assert_eq!(token.holder, client);
        assert_eq!(token.domain, domain);
        assert_eq!(token.service_instance_id, instance);
        assert_eq!(token.epoch, ExecutionEpoch(1));
        assert_eq!(token.ttl_ms, Some(30_000));
        assert_eq!(auth.permits_lease(&token, now), Ok(()));
        assert_eq!(auth.permits_with_lease(&proposal(auth.epoch()), &token, now), Ok(()));
        assert_eq!(auth.owner(now), Some(GrantOwner::Cli));
        assert_eq!(auth.current_owner(), Some(GrantOwner::Cli));

        // Another client cannot acquire while this lease is held.
        assert_eq!(
            auth.acquire_lease(holder("cli-b", GrantOwner::Cli), &domain, None, now),
            Err(LeaseError::Busy(GrantOwner::Cli))
        );
        assert_eq!(
            auth.acquire_lease(holder("mcp-client", GrantOwner::Mcp), &domain, None, now),
            Err(LeaseError::Busy(GrantOwner::Cli))
        );
    }

    #[test]
    fn no_ttl_lease_never_expires_and_reports_no_ttl_ms() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);
        let token = auth.acquire_lease(client, &domain, None, now).unwrap();
        assert_eq!(token.ttl_ms, None);
        assert_eq!(auth.permits_lease(&token, now + Duration::from_secs(86_400)), Ok(()));
    }

    #[test]
    fn oversized_ttl_degrades_to_no_expiry_without_panicking() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let token = auth
            .acquire_lease(holder("cli-a", GrantOwner::Cli), &domain, Some(Duration::MAX), now)
            .unwrap();
        assert_eq!(token.ttl_ms, None);
        assert_eq!(auth.permits_lease(&token, now + Duration::from_secs(86_400)), Ok(()));

        let mut legacy = Authority::new();
        let grant = legacy.acquire(GrantOwner::Cli, Some(Duration::MAX), now).unwrap();
        assert_eq!(grant.expires_at, None);
    }

    #[test]
    fn inactive_authority_blocks_and_revoked_lease_stays_invalid_after_reactivate() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);
        let token = auth.acquire_lease(client.clone(), &domain, None, now).unwrap();

        auth.revoke();
        assert_eq!(
            auth.acquire_lease(client.clone(), &domain, None, now),
            Err(LeaseError::Blocked)
        );
        assert_eq!(auth.permits_lease(&token, now), Err(LeaseError::Blocked));
        assert_eq!(
            auth.permits_with_lease(&proposal(auth.epoch()), &token, now),
            Err(LeaseError::Blocked)
        );
        assert_eq!(LeaseError::Blocked.code(), cua_contract::IpcErrorCode::Blocked);

        auth.reactivate();
        assert_eq!(
            auth.permits_lease(&token, now),
            Err(LeaseError::LeaseInvalid("Execution lease epoch is stale".into()))
        );
        assert_eq!(
            auth.permits_with_lease(&proposal(auth.epoch()), &token, now),
            Err(LeaseError::LeaseInvalid("Execution lease epoch is stale".into()))
        );

        // Reactivation requires a brand new lease at the new epoch.
        let renewed = auth.acquire_lease(client, &domain, None, now).unwrap();
        assert_eq!(renewed.epoch, ExecutionEpoch(2));
        assert_ne!(renewed.lease_id, token.lease_id);
        assert_eq!(auth.permits_lease(&renewed, now), Ok(()));
        assert_eq!(
            auth.permits_lease(&token, now),
            Err(LeaseError::LeaseInvalid("Execution lease epoch is stale".into()))
        );
    }

    #[test]
    fn blank_holder_is_rejected_for_acquire_and_permits() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();

        for blank in ["", "   ", "\t\n"] {
            let result = auth.acquire_lease(ClientIdentity::new(blank, GrantOwner::Cli, None), &domain, None, now);
            assert!(matches!(result, Err(LeaseError::HolderMismatch(_))));
        }
        assert_eq!(auth.owner(now), None);

        let token = auth
            .acquire_lease(holder("cli-a", GrantOwner::Cli), &domain, None, now)
            .unwrap();
        let mut blank_token = token.clone();
        blank_token.holder = ClientIdentity::new("  ", GrantOwner::Cli, None);
        assert!(matches!(
            auth.permits_lease(&blank_token, now),
            Err(LeaseError::HolderMismatch(_))
        ));
        assert_eq!(
            auth.permits_lease(&blank_token, now).unwrap_err().code(),
            cua_contract::IpcErrorCode::HolderMismatch
        );
    }

    #[test]
    fn wrong_domain_is_rejected_for_acquire_and_permits() {
        let domain = InputDomain::local_desktop();
        let other = InputDomain::new("remote:other");
        let mut auth = Authority::with_scope(Uuid::from_u128(11), domain.clone());
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);

        assert_eq!(
            auth.acquire_lease(client.clone(), &other, None, now),
            Err(LeaseError::DomainMismatch {
                expected: "local:desktop".into(),
                actual: "remote:other".into(),
            })
        );
        assert_eq!(auth.owner(now), None);

        let token = auth.acquire_lease(client, &domain, None, now).unwrap();
        let mut wrong_domain = token.clone();
        wrong_domain.domain = other.clone();
        assert_eq!(
            auth.permits_lease(&wrong_domain, now),
            Err(LeaseError::DomainMismatch {
                expected: "local:desktop".into(),
                actual: "remote:other".into(),
            })
        );
        assert_eq!(
            auth.permits_lease(&wrong_domain, now).unwrap_err().code(),
            cua_contract::IpcErrorCode::DomainMismatch
        );
        assert_eq!(
            auth.permits_with_lease(&proposal(auth.epoch()), &wrong_domain, now),
            Err(LeaseError::DomainMismatch {
                expected: "local:desktop".into(),
                actual: "remote:other".into(),
            })
        );
    }

    #[test]
    fn wrong_service_instance_is_rejected() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::with_scope(Uuid::from_u128(21), domain.clone());
        let now = Instant::now();
        let token = auth
            .acquire_lease(holder("cli-a", GrantOwner::Cli), &domain, None, now)
            .unwrap();

        let mut foreign = token.clone();
        foreign.service_instance_id = Uuid::nil();
        assert_eq!(auth.permits_lease(&foreign, now), Err(LeaseError::InstanceMismatch));
        assert_eq!(
            auth.permits_lease(&foreign, now).unwrap_err().code(),
            cua_contract::IpcErrorCode::InstanceMismatch
        );
        assert_eq!(
            auth.permits_with_lease(&proposal(auth.epoch()), &foreign, now),
            Err(LeaseError::InstanceMismatch)
        );
    }

    #[test]
    fn stale_lease_id_or_epoch_is_rejected() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);

        // No active lease: a self-consistent token is still rejected.
        let unheld = LeaseToken {
            lease_id: GrantId(1),
            holder: client.clone(),
            domain: domain.clone(),
            service_instance_id: auth.service_instance_id(),
            epoch: auth.epoch(),
            ttl_ms: None,
        };
        assert!(matches!(
            auth.permits_lease(&unheld, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert_eq!(
            auth.permits_lease(&unheld, now).unwrap_err().code(),
            cua_contract::IpcErrorCode::LeaseInvalid
        );

        let token = auth.acquire_lease(client, &domain, None, now).unwrap();
        assert_eq!(auth.permits_lease(&token, now), Ok(()));

        let mut wrong_id = token.clone();
        wrong_id.lease_id = GrantId(999);
        assert!(matches!(
            auth.permits_lease(&wrong_id, now),
            Err(LeaseError::LeaseInvalid(_))
        ));

        let mut stale_epoch = token.clone();
        stale_epoch.epoch = ExecutionEpoch(auth.epoch().0 + 1);
        assert!(matches!(
            auth.permits_lease(&stale_epoch, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert!(matches!(
            auth.permits_with_lease(&proposal(ExecutionEpoch(0)), &token, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert!(matches!(
            auth.permits_with_lease(&proposal(ExecutionEpoch(auth.epoch().0 + 1)), &token, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
    }

    #[test]
    fn same_grant_owner_class_with_different_client_id_cannot_validate_release_or_acquire() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client_a = holder("cli-a", GrantOwner::Cli);
        let client_b = holder("cli-b", GrantOwner::Cli);
        assert_eq!(client_a.owner, client_b.owner);

        let token = auth.acquire_lease(client_a.clone(), &domain, None, now).unwrap();

        // Client B (same GrantOwner::Cli class) cannot replay Client A's token.
        let mut forged = token.clone();
        forged.holder = client_b.clone();
        assert!(matches!(
            auth.permits_lease(&forged, now),
            Err(LeaseError::HolderMismatch(_))
        ));
        assert_eq!(
            auth.permits_lease(&forged, now).unwrap_err().code(),
            cua_contract::IpcErrorCode::HolderMismatch
        );
        assert_eq!(
            auth.permits_with_lease(&proposal(auth.epoch()), &forged, now),
            Err(LeaseError::HolderMismatch(
                "Execution lease holder identity mismatch".into()
            ))
        );

        // Client B cannot release Client A's lease.
        assert!(matches!(
            auth.release_lease(token.lease_id, &client_b, now),
            Err(LeaseError::HolderMismatch(_))
        ));
        assert_eq!(auth.permits_lease(&token, now), Ok(()));

        // Same client_id but a different process id is still a different holder.
        let other_pid = ClientIdentity::new("cli-a", GrantOwner::Cli, Some(9999));
        let mut pid_forged = token.clone();
        pid_forged.holder = other_pid.clone();
        assert!(matches!(
            auth.permits_lease(&pid_forged, now),
            Err(LeaseError::HolderMismatch(_))
        ));
        assert!(matches!(
            auth.release_lease(token.lease_id, &other_pid, now),
            Err(LeaseError::HolderMismatch(_))
        ));

        // B also cannot acquire while A holds the lease.
        assert_eq!(
            auth.acquire_lease(client_b, &domain, None, now),
            Err(LeaseError::Busy(GrantOwner::Cli))
        );

        // The true holder still releases successfully.
        assert_eq!(auth.release_lease(token.lease_id, &client_a, now), Ok(true));
        assert!(matches!(
            auth.permits_lease(&token, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
    }

    #[test]
    fn expired_lease_is_rejected_and_can_be_reacquired() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client_a = holder("cli-a", GrantOwner::Cli);
        let client_b = holder("cli-b", GrantOwner::Mcp);
        let token = auth
            .acquire_lease(client_a, &domain, Some(Duration::from_secs(1)), now)
            .unwrap();

        assert_eq!(auth.permits_lease(&token, now + Duration::from_millis(999)), Ok(()));
        assert_eq!(
            auth.permits_lease(&token, now + Duration::from_secs(1)),
            Err(LeaseError::LeaseExpired)
        );
        assert_eq!(
            auth.permits_lease(&token, now + Duration::from_secs(2))
                .unwrap_err()
                .code(),
            cua_contract::IpcErrorCode::LeaseExpired
        );
        assert_eq!(
            auth.permits_with_lease(&proposal(auth.epoch()), &token, now + Duration::from_secs(2)),
            Err(LeaseError::LeaseExpired)
        );

        // Expired leases no longer block a new holder.
        assert_eq!(auth.owner(now + Duration::from_secs(2)), None);
        let renewed = auth
            .acquire_lease(client_b, &domain, None, now + Duration::from_secs(2))
            .unwrap();
        assert_eq!(renewed.lease_id, GrantId(2));
        assert_eq!(auth.permits_lease(&renewed, now + Duration::from_secs(2)), Ok(()));
        assert!(matches!(
            auth.permits_lease(&token, now + Duration::from_secs(2)),
            Err(LeaseError::LeaseInvalid(_))
        ));
    }

    #[test]
    fn release_lease_enforces_holder_and_clears_active_lease() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client_a = holder("cli-a", GrantOwner::Cli);
        let client_b = holder("cli-b", GrantOwner::Cli);
        let token = auth.acquire_lease(client_a.clone(), &domain, None, now).unwrap();

        // Releasing an unrelated lease id is a no-op.
        assert_eq!(auth.release_lease(GrantId(77), &client_a, now), Ok(false));
        assert_eq!(auth.permits_lease(&token, now), Ok(()));

        assert_eq!(auth.release_lease(token.lease_id, &client_a, now), Ok(true));
        assert!(matches!(
            auth.permits_lease(&token, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert_eq!(auth.owner(now), None);
        assert_eq!(auth.release_lease(token.lease_id, &client_a, now), Ok(false));

        // An expired lease clears first, so releasing it reports "not held".
        let expiring = auth
            .acquire_lease(client_a.clone(), &domain, Some(Duration::from_secs(1)), now)
            .unwrap();
        assert_eq!(
            auth.release_lease(expiring.lease_id, &client_a, now + Duration::from_secs(2)),
            Ok(false)
        );
        let renewed = auth
            .acquire_lease(client_b, &domain, None, now + Duration::from_secs(2))
            .unwrap();
        assert_eq!(renewed.lease_id, GrantId(3));
        assert_eq!(renewed.holder, holder("cli-b", GrantOwner::Cli));
        assert_eq!(renewed.domain, domain);
        assert_eq!(renewed.service_instance_id, auth.service_instance_id());
        assert_eq!(renewed.epoch, auth.epoch());
        assert_eq!(renewed.ttl_ms, None);
    }

    #[test]
    fn ordinary_release_and_revoke_clear_active_lease() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);

        let token = auth.acquire_lease(client.clone(), &domain, None, now).unwrap();
        assert!(auth.release(token.lease_id));
        assert!(matches!(
            auth.permits_lease(&token, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert!(!auth.release(token.lease_id));

        let token = auth.acquire_lease(client.clone(), &domain, None, now).unwrap();
        auth.revoke();
        assert!(matches!(auth.permits_lease(&token, now), Err(LeaseError::Blocked)));
        auth.reactivate();
        assert!(matches!(
            auth.permits_lease(&token, now),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert_eq!(auth.owner(now), None);
    }

    #[test]
    fn ordinary_grant_makes_acquire_lease_busy() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let grant = auth.acquire(GrantOwner::Mcp, None, now).unwrap();
        assert_eq!(
            auth.acquire_lease(holder("cli-a", GrantOwner::Cli), &domain, None, now),
            Err(LeaseError::Busy(GrantOwner::Mcp))
        );
        assert!(auth.release(grant.id));
        assert!(
            auth.acquire_lease(holder("cli-a", GrantOwner::Cli), &domain, None, now)
                .is_ok()
        );
    }

    #[test]
    fn check_order_prioritizes_blocked_instance_domain_holder_epoch() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::with_scope(Uuid::from_u128(31), domain.clone());
        let now = Instant::now();
        let client = holder("cli-a", GrantOwner::Cli);
        let token = auth.acquire_lease(client, &domain, None, now).unwrap();

        let mut everything_wrong = token.clone();
        everything_wrong.service_instance_id = Uuid::nil();
        everything_wrong.domain = InputDomain::new("other");
        everything_wrong.holder = ClientIdentity::new(" ", GrantOwner::Cli, None);
        everything_wrong.epoch = ExecutionEpoch(99);
        everything_wrong.lease_id = GrantId(500);

        // Instance is checked before domain, holder, epoch, and lease identity.
        assert_eq!(
            auth.permits_lease(&everything_wrong, now),
            Err(LeaseError::InstanceMismatch)
        );

        let mut domain_wrong = everything_wrong.clone();
        domain_wrong.service_instance_id = auth.service_instance_id();
        assert!(matches!(
            auth.permits_lease(&domain_wrong, now),
            Err(LeaseError::DomainMismatch { .. })
        ));

        let mut holder_wrong = domain_wrong.clone();
        holder_wrong.domain = domain.clone();
        assert!(matches!(
            auth.permits_lease(&holder_wrong, now),
            Err(LeaseError::HolderMismatch(_))
        ));

        let mut epoch_wrong = holder_wrong;
        epoch_wrong.holder = holder("cli-a", GrantOwner::Cli);
        assert!(matches!(
            auth.permits_lease(&epoch_wrong, now),
            Err(LeaseError::LeaseInvalid(_))
        ));

        // Revocation takes priority over every presented-token defect.
        auth.revoke();
        assert_eq!(auth.permits_lease(&everything_wrong, now), Err(LeaseError::Blocked));
    }

    #[test]
    fn lease_error_codes_match_contract() {
        assert_eq!(
            LeaseError::Busy(GrantOwner::Cli).code(),
            cua_contract::IpcErrorCode::Busy
        );
        assert_eq!(LeaseError::Blocked.code(), cua_contract::IpcErrorCode::Blocked);
        assert_eq!(
            LeaseError::LeaseInvalid("x".into()).code(),
            cua_contract::IpcErrorCode::LeaseInvalid
        );
        assert_eq!(
            LeaseError::LeaseExpired.code(),
            cua_contract::IpcErrorCode::LeaseExpired
        );
        assert_eq!(
            LeaseError::DomainMismatch {
                expected: "a".into(),
                actual: "b".into()
            }
            .code(),
            cua_contract::IpcErrorCode::DomainMismatch
        );
        assert_eq!(
            LeaseError::InstanceMismatch.code(),
            cua_contract::IpcErrorCode::InstanceMismatch
        );
        assert_eq!(
            LeaseError::HolderMismatch("x".into()).code(),
            cua_contract::IpcErrorCode::HolderMismatch
        );
    }

    #[test]
    fn legacy_grant_and_permits_api_remains_intact() {
        let mut auth = Authority::new();
        let now = Instant::now();
        let proposal = proposal(auth.epoch());
        assert!(auth.permits(&proposal));

        let lease = auth
            .acquire(GrantOwner::Cli, Some(Duration::from_secs(1)), now)
            .unwrap();
        assert_eq!(auth.owner(now), Some(GrantOwner::Cli));
        assert_eq!(auth.current_owner(), Some(GrantOwner::Cli));
        assert_eq!(auth.acquire(GrantOwner::Mcp, None, now), Err(GrantOwner::Cli));
        assert_eq!(auth.owner(now + Duration::from_secs(1)), None);

        let fresh = auth
            .acquire(GrantOwner::Mcp, None, now + Duration::from_secs(1))
            .unwrap();
        assert!(!auth.release(lease.id));
        assert!(auth.release(fresh.id));

        let revoked = auth.revoke();
        assert_eq!(revoked, ExecutionEpoch(2));
        assert!(!auth.is_active());
        assert!(!auth.permits(&proposal));
        assert_eq!(auth.reactivate(), ExecutionEpoch(2));
        assert!(auth.is_active());
        assert!(!auth.permits(&proposal));

        let renewed = auth.acquire(GrantOwner::Mcp, None, now).unwrap();
        assert_eq!(renewed.epoch, ExecutionEpoch(2));
        assert!(auth.permits(&ProposalOrigin {
            epoch: renewed.epoch,
            ..proposal
        }));
    }

    #[test]
    fn dead_holder_process_is_reclaimed_but_live_unknown_and_legacy_holders_are_kept() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client = holder("cli-dead", GrantOwner::Cli);

        // No OS-recorded PID (even with a fake holder.pid): never reclaimed.
        let reported_dead = ClientIdentity::new("cli-a", GrantOwner::Cli, Some(i32::MAX as u32));
        let token = auth.acquire_lease(reported_dead, &domain, None, now).unwrap();
        assert_eq!(auth.reclaim_dead_holder_lease(now), None);
        assert_eq!(auth.permits_lease(&token, now), Ok(()));
        assert_eq!(auth.release_lease(token.lease_id, &token.holder, now), Ok(true));

        // Live recorded process: never reclaimed.
        let live = auth
            .acquire_lease_with_peer_pid(client.clone(), &domain, None, now, Some(std::process::id()))
            .unwrap();
        assert_eq!(auth.reclaim_dead_holder_lease(now), None);
        assert_eq!(auth.permits_lease(&live, now), Ok(()));
        assert_eq!(auth.release_lease(live.lease_id, &client, now), Ok(true));

        // Legacy grant without a client lease has no holder-process record.
        let legacy = auth.acquire(GrantOwner::Mcp, None, now).unwrap();
        assert_eq!(auth.reclaim_dead_holder_lease(now), None);
        assert_eq!(auth.owner(now), Some(GrantOwner::Mcp));
        assert!(auth.release(legacy.id));

        // Exited recorded process: reclaimed once, invalidating the old token.
        let dead = auth
            .acquire_lease_with_peer_pid(client.clone(), &domain, None, now, Some(i32::MAX as u32))
            .unwrap();
        assert_eq!(
            auth.reclaim_dead_holder_lease(now),
            Some(DeadHolderReclaim::Active(dead.lease_id))
        );
        assert_eq!(auth.reclaim_dead_holder_lease(now), None);
        assert_eq!(auth.owner(now), None);
        assert!(matches!(
            auth.permits_lease(&dead, now),
            Err(LeaseError::LeaseInvalid(_))
        ));

        let next_client = holder("cli-next", GrantOwner::Cli);
        let next = auth
            .acquire_lease_with_peer_pid(next_client.clone(), &domain, None, now, Some(std::process::id()))
            .unwrap();
        assert_ne!(next.lease_id, dead.lease_id);
        assert_eq!(next.epoch, dead.epoch);
        assert_eq!(auth.permits_lease(&next, now), Ok(()));
        assert_eq!(
            auth.permits_lease(&dead, now).unwrap_err(),
            LeaseError::LeaseInvalid("Execution lease ID is stale or released".into())
        );
        assert_eq!(auth.release_lease(next.lease_id, &next_client, now), Ok(true));
    }

    #[test]
    fn expired_dead_holder_lease_is_reported_once_without_clearing_lease_expired_record() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let client = holder("cli-dead", GrantOwner::Cli);

        // Runtime order: expiry drains first, then the dead holder is reported.
        let first = auth
            .acquire_lease_with_peer_pid(
                client.clone(),
                &domain,
                Some(Duration::from_secs(1)),
                now,
                Some(i32::MAX as u32),
            )
            .unwrap();
        let due = now + Duration::from_secs(1);
        assert_eq!(auth.expire_lease_if_due(due), Some(first.lease_id));
        assert_eq!(
            auth.reclaim_dead_holder_lease(due),
            Some(DeadHolderReclaim::Expired(first.lease_id))
        );
        assert_eq!(auth.reclaim_dead_holder_lease(due), None);
        assert_eq!(auth.owner(due), None);
        assert!(matches!(
            auth.permits_lease(&first, due),
            Err(LeaseError::LeaseExpired)
        ));

        // Detection before the expiry drain keeps the expired record drainable.
        let second = auth
            .acquire_lease_with_peer_pid(
                client.clone(),
                &domain,
                Some(Duration::from_secs(1)),
                due,
                Some(i32::MAX as u32),
            )
            .unwrap();
        let due_second = due + Duration::from_secs(1);
        assert_eq!(
            auth.reclaim_dead_holder_lease(due_second),
            Some(DeadHolderReclaim::Expired(second.lease_id))
        );
        assert_eq!(auth.reclaim_dead_holder_lease(due_second), None);
        assert_eq!(auth.expire_lease_if_due(due_second), Some(second.lease_id));
        assert!(matches!(
            auth.permits_lease(&second, due_second),
            Err(LeaseError::LeaseExpired)
        ));

        // A new lease replaces the retained expired record, making the old token stale.
        let next_client = holder("cli-next", GrantOwner::Cli);
        let next = auth
            .acquire_lease_with_peer_pid(next_client.clone(), &domain, None, due_second, Some(std::process::id()))
            .unwrap();
        assert!(matches!(
            auth.permits_lease(&second, due_second),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert_eq!(auth.release_lease(next.lease_id, &next_client, due_second), Ok(true));

        // Revoked dead-holder leases are never reclaimed.
        let revoked = auth
            .acquire_lease_with_peer_pid(client, &domain, None, due_second, Some(i32::MAX as u32))
            .unwrap();
        auth.revoke();
        assert_eq!(auth.reclaim_dead_holder_lease(due_second), None);
        assert!(matches!(auth.permits_lease(&revoked, due_second), Err(LeaseError::Blocked)));
    }

    #[test]
    fn legacy_grant_takeover_clears_expired_lease_process_tracking_but_keeps_lease_expired() {
        let domain = InputDomain::local_desktop();
        let mut auth = Authority::new();
        let now = Instant::now();
        let lease = auth
            .acquire_lease_with_peer_pid(
                holder("cli-dead", GrantOwner::Cli),
                &domain,
                Some(Duration::from_secs(1)),
                now,
                Some(i32::MAX as u32),
            )
            .unwrap();
        let due = now + Duration::from_secs(1);
        assert_eq!(auth.expire_lease_if_due(due), Some(lease.lease_id));

        // Legacy grant takeover clears expired holder tracking so the old
        // process exiting later cannot trigger cleanup of the new holder's inputs.
        let legacy = auth.acquire(GrantOwner::Mcp, None, due).unwrap();
        assert_eq!(auth.reclaim_dead_holder_lease(due), None);
        assert_eq!(auth.owner(due), Some(GrantOwner::Mcp));
        assert!(matches!(
            auth.permits_lease(&lease, due),
            Err(LeaseError::LeaseExpired)
        ));

        // A later lease replaces the retained expired record and stale token.
        assert!(auth.release(legacy.id));
        let next_client = holder("cli-next", GrantOwner::Cli);
        let next = auth
            .acquire_lease_with_peer_pid(next_client.clone(), &domain, None, due, Some(std::process::id()))
            .unwrap();
        assert!(matches!(
            auth.permits_lease(&lease, due),
            Err(LeaseError::LeaseInvalid(_))
        ));
        assert_eq!(auth.permits_lease(&next, due), Ok(()));
        assert_eq!(auth.release_lease(next.lease_id, &next_client, due), Ok(true));
    }
}
