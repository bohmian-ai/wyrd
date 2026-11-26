//! Per-tenant health of Gateway call metadata recording on this replica.
//!
//! Every terminal call attempts one `bifrost.gateway.calls` row. A row lost
//! before staging, or shed by a full Scribe outbox, never fails the call; it
//! is counted here under the tenant so the loss is visible to that tenant's
//! administrators rather than only in fleet metrics.

use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};

use chrono::Utc;
use lru::LruCache;
use wyrd_spec::DataTenantId;
use wyrd_spec::gateway::GatewayRecordingHealth;

/// Tenants whose recording counts one replica remembers; the least recently
/// recorded tenant's counts are forgotten first.
const TENANTS: NonZeroUsize = NonZeroUsize::new(4_096).expect("4096 is non-zero");

/// One replica's recording counts per tenant since start.
pub struct GatewayRecorder {
    /// Counts by tenant.
    tenants: Mutex<LruCache<DataTenantId, GatewayRecordingHealth>>,
}

impl Default for GatewayRecorder {
    /// A recorder with no counts, remembering up to `TENANTS` tenants; a
    /// tenant with no counts reads as zero staged and zero dropped.
    fn default() -> Self {
        Self {
            tenants: Mutex::new(LruCache::new(TENANTS)),
        }
    }
}

impl GatewayRecorder {
    /// Counts one row of `tenant` staged for Bifrost.
    pub(crate) fn staged(&self, tenant: DataTenantId) {
        let mut tenants = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
        let health = tenants.get_or_insert_mut(tenant, GatewayRecordingHealth::default);
        health.staged = health.staged.saturating_add(1);
        health.last_staged_at = Some(Utc::now());
    }

    /// Counts one row of `tenant` lost for the closed `reason`.
    pub(crate) fn dropped(&self, tenant: DataTenantId, reason: &'static str) {
        let mut tenants = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
        let health = tenants.get_or_insert_mut(tenant, GatewayRecordingHealth::default);
        health.dropped = health.dropped.saturating_add(1);
        health.last_dropped_at = Some(Utc::now());
        health.last_drop_reason = Some(reason.to_owned());
    }

    /// The counts of `tenant`, zero when this replica recorded none.
    pub(crate) fn health(&self, tenant: DataTenantId) -> GatewayRecordingHealth {
        self.tenants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .peek(&tenant)
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Staged and lost rows count per tenant with the last loss reason, and
    /// an unrecorded tenant reads zero.
    #[test]
    fn recording_counts_are_per_tenant() {
        let recorder = GatewayRecorder::default();
        let (a, b) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        recorder.staged(a);
        recorder.staged(a);
        recorder.dropped(a, "shed");
        let health = recorder.health(a);
        assert_eq!((health.staged, health.dropped), (2, 1));
        assert_eq!(health.last_drop_reason.as_deref(), Some("shed"));
        assert!(health.last_staged_at.is_some() && health.last_dropped_at.is_some());
        assert_eq!(recorder.health(b), GatewayRecordingHealth::default());
    }
}
