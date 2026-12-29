//! Thin async-cancellation and [`DeviceError`] bridge over the single
//! workspace-wide [`cua_contract::UnifiedDomainArbiter`].
//!
//! Zero duplicate state machine lives here: all locks, active grants,
//! quarantines, per-domain epochs, takeover states, emergency-stop state, and
//! listeners are stored solely inside `cua_contract::UnifiedDomainArbiter`.

use std::collections::BTreeMap;
use std::sync::Arc;

use cua_contract::{
    ArbiterCancelToken, DomainArbiter, DomainConflict, DomainReservation, DomainRevocationEvent,
    PhysicalDomainKey, ReservationReceipt, RevokedGrantSummary,
};
use tokio_util::sync::CancellationToken;

use crate::model::{
    ActorOrigin, ControlKind, ControlPolicy, ControlState, DeviceError,
};

fn bridge_cancel(token: &ArbiterCancelToken) -> CancellationToken {
    let tokio_cancel = CancellationToken::new();
    let cloned = tokio_cancel.clone();
    token.on_cancel(move || cloned.cancel());
    tokio_cancel
}

/// Result of acquiring a write lease inside `cua-devices`, carrying a per-lease
/// [`CancellationToken`] bridged directly from `cua_contract::ArbiterCancelToken`.
#[derive(Clone, Debug)]
pub struct AcquiredLease {
    pub receipt: ReservationReceipt,
    pub emergency_epoch: u64,
    pub cancel: CancellationToken,
}

/// Thin zero-state wrapper around the single authoritative
/// [`cua_contract::UnifiedDomainArbiter`].
#[derive(Clone, Default)]
pub struct UnifiedDomainArbiter {
    core: Arc<cua_contract::UnifiedDomainArbiter>,
}

impl UnifiedDomainArbiter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Wrap an existing shared `cua_contract::UnifiedDomainArbiter` instance so
    /// host `DaemonServer` and `DeviceRuntime` share the exact same underlying `Arc`.
    #[must_use]
    pub fn from_contract(core: Arc<cua_contract::UnifiedDomainArbiter>) -> Self {
        Self { core }
    }

    /// Access the underlying `cua_contract::UnifiedDomainArbiter` `Arc`.
    #[must_use]
    pub fn as_contract(&self) -> Arc<cua_contract::UnifiedDomainArbiter> {
        Arc::clone(&self.core)
    }

    #[must_use]
    pub fn emergency_epoch(&self) -> u64 {
        self.core.emergency_epoch()
    }

    #[must_use]
    pub fn domain_epoch(&self, key: &PhysicalDomainKey) -> u64 {
        self.core.domain_epoch(key)
    }

    #[must_use]
    pub fn domain_epochs(&self, domains: &[PhysicalDomainKey]) -> BTreeMap<PhysicalDomainKey, u64> {
        self.core.domain_epochs(domains)
    }

    pub fn verify_per_domain_epochs(
        &self,
        expected: &BTreeMap<PhysicalDomainKey, u64>,
    ) -> Result<(), DeviceError> {
        self.core
            .verify_per_domain_epochs(expected)
            .map_err(DeviceError::from)
    }

    #[must_use]
    pub fn control_state(&self, key: &PhysicalDomainKey) -> ControlState {
        self.core.control_state(key)
    }

    #[must_use]
    pub fn effective_control_state(&self, domains: &[PhysicalDomainKey]) -> ControlState {
        self.core.effective_control_state(domains)
    }

    #[must_use]
    pub fn has_active_human_gesture(&self, key: &PhysicalDomainKey) -> bool {
        self.core.has_active_human_gesture(key)
    }

    #[must_use]
    pub fn active_human_gesture_sessions(&self, key: &PhysicalDomainKey) -> Vec<String> {
        self.core.active_human_gesture_sessions(key)
    }

    pub fn set_policy(&self, key: PhysicalDomainKey, policy: ControlPolicy) -> ControlState {
        self.core.set_policy(key, policy)
    }

    #[must_use]
    pub fn persistent_manual_locks(&self) -> BTreeMap<PhysicalDomainKey, ControlState> {
        self.core.persistent_manual_locks()
    }

    pub fn restore_manual_lock(&self, key: PhysicalDomainKey, cause: Option<String>) {
        self.core.restore_manual_lock(key, cause);
    }

    pub fn acquire_lease(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        override_soft_takeover: bool,
    ) -> Result<AcquiredLease, Vec<DomainConflict>> {
        let acquired =
            self.core
                .acquire_lease(owner_id, reservations, override_soft_takeover)?;
        Ok(AcquiredLease {
            receipt: acquired.receipt,
            emergency_epoch: acquired.emergency_epoch,
            cancel: bridge_cancel(&acquired.cancel),
        })
    }

    pub fn acquire_lease_with_policy(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        soft_override: Option<bool>,
    ) -> Result<AcquiredLease, Vec<DomainConflict>> {
        let acquired =
            self.core
                .acquire_lease_with_policy(owner_id, reservations, soft_override)?;
        Ok(AcquiredLease {
            receipt: acquired.receipt,
            emergency_epoch: acquired.emergency_epoch,
            cancel: bridge_cancel(&acquired.cancel),
        })
    }

    pub fn acquire_ephemeral_lease(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        soft_override: Option<bool>,
    ) -> Result<AcquiredLease, Vec<DomainConflict>> {
        let acquired =
            self.core
                .acquire_ephemeral_lease(owner_id, reservations, soft_override)?;
        Ok(AcquiredLease {
            receipt: acquired.receipt,
            emergency_epoch: acquired.emergency_epoch,
            cancel: bridge_cancel(&acquired.cancel),
        })
    }

    pub fn active_grant_for_owner(
        &self,
        owner_id: &str,
        domains: &[PhysicalDomainKey],
    ) -> Result<Option<(u64, u64, CancellationToken)>, DeviceError> {
        let found = self
            .core
            .active_grant_for_owner(owner_id, domains)
            .map_err(DeviceError::from)?;
        Ok(found.map(|(gid, epoch, tok)| (gid, epoch, bridge_cancel(&tok))))
    }

    pub fn verify_dispatch_authority(
        &self,
        domains: &[PhysicalDomainKey],
        lease_id: Option<u64>,
        expected_epoch: u64,
        owner_id: &str,
    ) -> Result<Option<CancellationToken>, DeviceError> {
        let opt_tok = self
            .core
            .verify_dispatch_authority(domains, lease_id, expected_epoch, owner_id)
            .map_err(DeviceError::from)?;
        Ok(opt_tok.as_ref().map(bridge_cancel))
    }

    pub fn restore_emergency_state(&self, latched: bool, epoch: u64, reason: Option<String>) {
        self.core.restore_emergency_state(latched, epoch, reason);
    }

    #[must_use]
    pub fn emergency_reason(&self) -> Option<String> {
        self.core.emergency_reason()
    }

    pub fn revoke_domains_for_disconnect(
        &self,
        domains: &[PhysicalDomainKey],
        reason: impl Into<String>,
    ) -> u64 {
        self.core.revoke_domains_for_disconnect(domains, reason)
    }

    pub fn revoke_domains_detailed(
        &self,
        domains: &[PhysicalDomainKey],
        reason: impl Into<String>,
    ) -> (u64, Vec<RevokedGrantSummary>) {
        self.core.revoke_domains_detailed(domains, reason)
    }

    pub fn human_preempt_begin(
        &self,
        domains: &[PhysicalDomainKey],
        session_id: &str,
        owner_id: &str,
        cause: Option<String>,
    ) -> Result<(ControlState, u64, Vec<RevokedGrantSummary>), DeviceError> {
        self.core
            .human_preempt_begin(domains, session_id, owner_id, cause)
            .map_err(DeviceError::from)
    }

    pub fn human_gesture_end(
        &self,
        domains: &[PhysicalDomainKey],
        session_id: &str,
        cause: Option<String>,
    ) -> (ControlState, u64, bool) {
        self.core.human_gesture_end(domains, session_id, cause)
    }

    pub fn engage_takeover(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        kind: ControlKind,
        owner_id: &str,
        cause: Option<String>,
    ) -> Result<(ControlState, u64), DeviceError> {
        self.core
            .engage_takeover(domains, actor, kind, owner_id, cause)
            .map_err(DeviceError::from)
    }

    pub fn engage_takeover_detailed(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        kind: ControlKind,
        owner_id: &str,
        cause: Option<String>,
    ) -> Result<(ControlState, u64, Vec<RevokedGrantSummary>), DeviceError> {
        self.core
            .engage_takeover_detailed(domains, actor, kind, owner_id, cause)
            .map_err(DeviceError::from)
    }

    pub fn engage_host_soft_pause(
        &self,
        domains: &[PhysicalDomainKey],
        owner_id: &str,
        cause: Option<String>,
    ) -> Option<(ControlState, u64, Vec<RevokedGrantSummary>)> {
        self.core.engage_host_soft_pause(domains, owner_id, cause)
    }

    pub fn release_takeover(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        cause: Option<String>,
    ) -> Result<(ControlState, u64), DeviceError> {
        self.core
            .release_takeover(domains, actor, cause)
            .map_err(DeviceError::from)
    }

    pub fn release_takeover_for_owner(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        owner_id: Option<&str>,
        cause: Option<String>,
    ) -> Result<(ControlState, u64), DeviceError> {
        self.core
            .release_takeover_for_owner(domains, actor, owner_id, cause)
            .map_err(DeviceError::from)
    }

    pub fn release_soft_takeover_if_owner(
        &self,
        domains: &[PhysicalDomainKey],
        expected_owner_id: &str,
        cause: Option<String>,
    ) -> Option<(ControlState, u64)> {
        self.core
            .release_soft_takeover_if_owner(domains, expected_owner_id, cause)
    }

    pub fn record_pointer_motion(
        &self,
        key: &PhysicalDomainKey,
        displacement_px: u32,
    ) -> Result<bool, DeviceError> {
        self.core
            .record_pointer_motion(key, displacement_px)
            .map_err(DeviceError::from)
    }

    pub fn engage_emergency_stop(&self, reason: String) -> (u64, Vec<PhysicalDomainKey>) {
        self.core.engage_emergency_stop(reason)
    }

    pub fn clear_emergency_stop(&self, actor: ActorOrigin) -> Result<u64, DeviceError> {
        self.core
            .clear_emergency_stop(actor)
            .map_err(DeviceError::from)
    }

    pub fn quarantine_for_release(
        &self,
        grant_id: u64,
    ) -> Option<(u64, String, Vec<PhysicalDomainKey>)> {
        self.core.quarantine_for_release(grant_id)
    }

    pub fn quarantine_for_release_checked(
        &self,
        grant_id: u64,
        expected_owner_id: Option<&str>,
    ) -> Result<Option<(u64, String, Vec<PhysicalDomainKey>)>, DeviceError> {
        self.core
            .quarantine_for_release_checked(grant_id, expected_owner_id)
            .map_err(DeviceError::from)
    }
}

impl DomainArbiter for UnifiedDomainArbiter {
    fn try_acquire(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
    ) -> Result<ReservationReceipt, Vec<DomainConflict>> {
        self.core.try_acquire(owner_id, reservations)
    }

    fn release(&self, grant_id: u64) {
        self.core.release(grant_id);
    }

    fn quarantine(&self, grant_id: u64) -> Option<u64> {
        self.core.quarantine(grant_id)
    }

    fn quarantine_domains(
        &self,
        holder_id: &str,
        domains: &[PhysicalDomainKey],
    ) -> Option<u64> {
        self.core.quarantine_domains(holder_id, domains)
    }

    fn release_quarantine(&self, quarantine_id: u64) {
        self.core.release_quarantine(quarantine_id);
    }

    fn epoch_for(&self, key: &PhysicalDomainKey) -> u64 {
        self.core.epoch_for(key)
    }

    fn is_emergency_latched(&self) -> bool {
        self.core.is_emergency_latched()
    }

    fn has_active_write(&self, key: &PhysicalDomainKey) -> bool {
        self.core.has_active_write(key)
    }

    fn subscribe_revocations(&self, listener: Arc<dyn Fn(DomainRevocationEvent) + Send + Sync>) {
        self.core.subscribe_revocations(listener);
    }
}
