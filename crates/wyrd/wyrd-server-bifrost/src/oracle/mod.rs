//! Private Oracle peer authority owned by the server boot boundary.

use bifrost_oracle::oracle::dispatcher::OraclePeerWorker;
use std::sync::Arc;

mod forwarding;
mod lifecycle_controls;
/// Private owner-local lifecycle transport over the canonical query runtime.
pub(crate) mod lifecycle_service;
mod lifecycle_transport;
mod peer_audit;
mod peer_authority;
mod peer_service;
mod tail_admission;
mod tail_discovery;

#[cfg(any(test, feature = "test-support"))]
pub use forwarding::SilentForwardPeer;
pub use forwarding::{ReadyOracleForwarder, ReadyOracleForwarderInputs};
pub use lifecycle_controls::RunningQueryControls;
pub use lifecycle_service::OracleLifecycleGrpc;
#[cfg(any(test, feature = "test-support"))]
pub use lifecycle_service::running_entry;
pub use lifecycle_transport::{
    OracleLifecycleNodeOutcome, OracleLifecycleOutcome, OracleLifecycleTransport,
};
pub use peer_audit::PostgresPeerSecurityAudit;
pub use peer_authority::OraclePeerAuthority;
pub use peer_service::{OraclePeerGrpc, ScribeFragmentExecutor};
#[cfg(any(test, feature = "test-support"))]
pub use peer_service::{
    ScribeFragmentFault, ScribeFragmentFaultGate, arm_gated_scribe_fragment_fault_for_test,
    arm_scribe_fragment_fault_for_test,
};
pub use tail_admission::{TailAdmission, TailListing};
pub use tail_discovery::RegistryTailStreamDiscovery;
#[cfg(any(test, feature = "test-support"))]
pub use tail_discovery::{
    arm_tail_listing_stale_for_test, arm_tail_listing_stall_for_test,
    reset_local_tail_captures_for_test, set_tail_listing_unavailable_for_table_for_test,
};

/// Oracle-owned private peer service retained by the Oracle runtime.
#[derive(Clone)]
pub struct OraclePeerRuntime {
    /// Fenced worker whose authority uses the retained verified audit writer.
    worker: Arc<OraclePeerWorker>,
    /// Verified writer retained for the full peer-service lifetime.
    security_audit: Arc<PostgresPeerSecurityAudit>,
    /// Canonical mTLS client retained for lifecycle control fanout.
    lifecycle_transport: Arc<OracleLifecycleTransport>,
    /// Receiver-side authority checking reservation and stage contexts.
    authority: Arc<OraclePeerAuthority>,
}

impl OraclePeerRuntime {
    /// Binds a worker to the exact audit writer used during its construction.
    #[must_use]
    pub fn new(
        worker: Arc<OraclePeerWorker>,
        security_audit: Arc<PostgresPeerSecurityAudit>,
        lifecycle_transport: Arc<OracleLifecycleTransport>,
        authority: Arc<OraclePeerAuthority>,
    ) -> Self {
        Self {
            worker,
            security_audit,
            lifecycle_transport,
            authority,
        }
    }

    /// Returns the authority the private adapter checks peer contexts with.
    #[must_use]
    pub fn authority(&self) -> &Arc<OraclePeerAuthority> {
        &self.authority
    }
}

impl OraclePeerRuntime {
    /// Returns the fenced worker mounted by the generated tonic service.
    #[must_use]
    pub fn worker(&self) -> Arc<OraclePeerWorker> {
        Arc::clone(&self.worker)
    }

    /// Returns the scrubbed security writer retained by the peer service.
    #[must_use]
    pub fn security_audit(&self) -> Arc<PostgresPeerSecurityAudit> {
        Arc::clone(&self.security_audit)
    }

    /// Returns the one lifecycle transport built at boot.
    #[must_use]
    pub fn lifecycle_transport(&self) -> Arc<OracleLifecycleTransport> {
        Arc::clone(&self.lifecycle_transport)
    }
}
