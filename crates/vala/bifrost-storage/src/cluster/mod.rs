//! Immutable, role-fenced membership snapshots for Scribe and Oracle runtime roles.

mod peer_tls;

pub use peer_tls::BifrostPeerTls;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::Utc;
use num_traits::ToPrimitive;
use thiserror::Error;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use vala_sql::queries::cluster_nodes::ClusterNodes;
use vala_sql::row_types::cluster_nodes::{RoleMutation, RoleRegistration};
use vala_sql::{SqlError, ValaPostgres};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    ClusterCapabilities, ClusterNodeKey, ClusterRole, ClusterRoleLease, NodeId,
    OracleCapabilitiesV1, ScribeCapabilitiesV1,
};

/// Production heartbeat period for independently fenced runtime roles.
pub const ROLE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub use vala_sql::queries::cluster_nodes::ROLE_LIVENESS_CUTOFF;

/// Test-support cadence for independently fenced role heartbeats and snapshots.
///
/// Production registry construction does not accept timing configuration and
/// retains the fixed five-second heartbeat and fifteen-second cutoff. This seam
/// does not alter Oracle dispatcher peer candidacy, which intentionally keeps
/// the production fifteen-second [`ROLE_LIVENESS_CUTOFF`].
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleTiming {
    /// Interval between durable readiness heartbeats.
    pub heartbeat_interval: Duration,
    /// Maximum heartbeat age included in live membership snapshots.
    pub liveness_cutoff: Duration,
}

#[cfg(feature = "test-support")]
impl RoleTiming {
    /// Returns the locked deterministic cadence used by heartbeat journeys.
    #[must_use]
    pub const fn deterministic_test() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(50),
            liveness_cutoff: Duration::from_millis(500),
        }
    }
}

/// Runtime-selected heartbeat and snapshot cadence owned by one registry.
#[derive(Debug, Clone, Copy)]
struct RegistryRoleTiming {
    /// Interval between durable readiness heartbeats.
    heartbeat_interval: Duration,
    /// Maximum heartbeat age included in live membership snapshots.
    liveness_cutoff: Duration,
}

/// Cluster membership operation failure.
#[derive(Debug, Error)]
pub enum ClusterError {
    /// The role registry could not complete its tenant-bound SQL operation.
    #[error("cluster membership operation failed: {0}")]
    Sql(#[from] SqlError),
    /// A role instance lost its independent fence before a lifecycle update.
    #[error("cluster role fence is stale")]
    StaleFence,
}

/// One role registration retained by its lifecycle owner.
#[derive(Debug, Clone)]
pub struct RegisteredRole {
    /// Composite node and role identity.
    pub key: ClusterNodeKey,
    /// Independent role fence returned by registration.
    pub fencing_token: u64,
    /// Capability document repeated on every fenced heartbeat.
    pub capabilities: ClusterCapabilities,
}

/// One recurring membership task and the only signal that stops it.
///
/// Readiness heartbeats and the membership poller outlive the process drain
/// signal, so each is owned by exactly one lifecycle owner through this
/// handle rather than by a shared cancellation token. Stopping is idempotent.
#[derive(Debug)]
pub struct ClusterTask {
    /// Cancelled when the owner stops the task.
    stop: CancellationToken,
    /// Joinable task, taken by the first [`Self::stop`].
    task: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// Aborts the task without taking the join lock.
    abort: tokio::task::AbortHandle,
}

impl ClusterTask {
    /// Spawns `run` with the token that will ask it to return.
    fn spawn<F>(run: impl FnOnce(CancellationToken) -> F) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let stop = CancellationToken::new();
        let task = tokio::spawn(run(stop.clone()));
        Self {
            abort: task.abort_handle(),
            task: std::sync::Mutex::new(Some(task)),
            stop,
        }
    }

    /// Asks the task to return and waits for it until `deadline`.
    ///
    /// A task still running at `deadline` is aborted. Returns whether it
    /// returned on its own; a repeated stop returns `true`.
    pub async fn stop(&self, deadline: tokio::time::Instant) -> bool {
        self.stop.cancel();
        let task = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(mut task) = task else {
            return true;
        };
        if tokio::time::timeout_at(deadline, &mut task).await.is_ok() {
            return true;
        }
        task.abort();
        false
    }

    /// Cancels and aborts the task without waiting.
    pub fn abort(&self) {
        self.stop.cancel();
        self.abort.abort();
    }

    /// Reports whether the task has ended.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.abort.is_finished()
    }
}

impl Drop for ClusterTask {
    /// Aborts a task its owner never stopped, such as after a failed boot.
    fn drop(&mut self) {
        self.abort();
    }
}

/// Immutable projection of ready, live cluster role leases.
#[derive(Debug, Clone, Default)]
pub struct ClusterSnapshot {
    /// Database-observation time represented by this immutable membership cut.
    observed_at: chrono::DateTime<Utc>,
    /// Whether construction received one role identity twice with disagreeing
    /// routing or fencing facts. An exact repeat is not a conflict.
    conflicting_roles: bool,
    /// Ready, fresh leases keyed by their composite node and closed role values.
    roles: HashMap<SnapshotKey, ClusterRoleLease>,
}

/// Hashable in-memory representation of the durable `(NodeId, ClusterRole)` key.
///
/// The T1 wire key intentionally does not commit to a collection trait. Snapshot
/// publication needs immutable constant-time lookup, so this private equivalent
/// preserves the same closed role values without widening the wire contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SnapshotKey {
    /// Physical pod identity.
    node_id: NodeId,
    /// Closed independently fenced role encoded for the immutable map.
    role: SnapshotRole,
}

/// Closed role values used only as the local snapshot-map key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SnapshotRole {
    /// WAL and live-tail owner.
    Scribe,
    /// Query leader and sealed-scan worker.
    Oracle,
}

impl From<ClusterNodeKey> for SnapshotKey {
    /// Converts the durable composite identity without changing its role meaning.
    fn from(value: ClusterNodeKey) -> Self {
        Self {
            node_id: value.node_id,
            role: match value.role {
                ClusterRole::Scribe => SnapshotRole::Scribe,
                ClusterRole::Oracle => SnapshotRole::Oracle,
            },
        }
    }
}

impl ClusterSnapshot {
    /// Builds an immutable snapshot from already validated live leases.
    #[must_use]
    pub fn new(roles: Vec<ClusterRoleLease>) -> Self {
        Self::observed(roles, Utc::now())
    }

    /// Builds an immutable snapshot with its authoritative observation time.
    #[must_use]
    pub fn observed(roles: Vec<ClusterRoleLease>, observed_at: chrono::DateTime<Utc>) -> Self {
        let mut conflicting_roles = false;
        let mut projected = HashMap::<SnapshotKey, ClusterRoleLease>::with_capacity(roles.len());
        for lease in roles {
            let key = SnapshotKey::from(lease.key);
            if let Some(existing) = projected.get(&key) {
                // A repeated identity is only a conflict when the two leases
                // disagree about where the role answers or which fence it holds.
                // Timestamps and capability documents skew benignly between two
                // observations of a healthy node, so comparing whole leases here
                // would refuse queries over ordinary heartbeat drift.
                if existing.fencing_token != lease.fencing_token
                    || existing.address != lease.address
                {
                    conflicting_roles = true;
                }
            }
            projected.insert(key, lease);
        }
        Self {
            observed_at,
            conflicting_roles,
            roles: projected,
        }
    }

    /// Returns when this immutable membership projection was observed.
    #[must_use]
    pub const fn observed_at(&self) -> chrono::DateTime<Utc> {
        self.observed_at
    }

    /// Reports whether one role identity was observed twice with disagreeing
    /// routing or fencing facts.
    ///
    /// An exact repeat is a registry anomaly and collapses silently, matching
    /// the ported design, which sorts and deduplicates membership rather than
    /// failing. A disagreeing repeat is different in kind: it means two live
    /// leases claim the same `(node_id, role)` from different addresses or
    /// under different fences, so the projection cannot say which one is
    /// authoritative. Callers that route work off this snapshot must fail
    /// closed rather than route to an arbitrary winner.
    #[must_use]
    pub const fn has_conflicting_roles(&self) -> bool {
        self.conflicting_roles
    }

    /// Returns the live Scribe projection without relying on a positional role order.
    #[must_use]
    pub fn live_scribes(&self) -> Vec<&ClusterRoleLease> {
        self.roles
            .values()
            .filter(|lease| lease.key.role == ClusterRole::Scribe)
            .collect()
    }

    /// Returns one ready Scribe lease only when its live snapshot fence is exact.
    #[must_use]
    pub fn live_scribe_at_fence(
        &self,
        node_id: NodeId,
        fencing_token: u64,
    ) -> Option<&ClusterRoleLease> {
        self.roles
            .get(&SnapshotKey {
                node_id,
                role: SnapshotRole::Scribe,
            })
            .filter(|lease| lease.fencing_token == fencing_token)
    }

    /// Returns the live Oracle projection without relying on a positional role order.
    #[must_use]
    pub fn live_oracles(&self) -> Vec<&ClusterRoleLease> {
        self.roles
            .values()
            .filter(|lease| lease.key.role == ClusterRole::Oracle)
            .collect()
    }

    /// Returns one ready, live Oracle lease from this immutable snapshot cut.
    ///
    /// The composite lookup prevents another role on the same physical node
    /// from being mistaken for an Oracle routing target.
    #[must_use]
    pub fn live_oracle(&self, node_id: NodeId) -> Option<&ClusterRoleLease> {
        self.roles.get(&SnapshotKey {
            node_id,
            role: SnapshotRole::Oracle,
        })
    }

    /// Returns one Oracle lease only when its live snapshot fence is exact.
    ///
    /// Dispatch uses this projection to prevent an address from a restarted
    /// role incarnation being paired with a candidate selected earlier.
    #[must_use]
    pub fn live_oracle_at_fence(
        &self,
        node_id: NodeId,
        fencing_token: u64,
    ) -> Option<&ClusterRoleLease> {
        self.live_oracle(node_id)
            .filter(|lease| lease.fencing_token == fencing_token)
    }
}

/// Concrete Redux owner for role registration, fenced lifecycle updates, and snapshots.
pub struct ClusterRegistry {
    /// The one role-fenced SQL owner used by every lifecycle operation.
    nodes: ClusterNodes,
    /// Physical pod identity shared by the independently fenced roles.
    node_id: NodeId,
    /// Atomically published immutable live-role snapshot.
    snapshot: ArcSwap<ClusterSnapshot>,
    /// Selected production or test-support heartbeat and snapshot cadence.
    role_timing: RegistryRoleTiming,
    /// Whether published snapshots contain only this node's own roles.
    process_local: bool,
}

impl ClusterRegistry {
    /// Creates a registry for the Vala runtime pool and pod node identity.
    #[must_use]
    pub fn new(postgres: ValaPostgres, node_id: NodeId) -> Self {
        Self {
            nodes: ClusterNodes::new(postgres),
            node_id,
            snapshot: ArcSwap::from_pointee(ClusterSnapshot::default()),
            role_timing: RegistryRoleTiming {
                heartbeat_interval: ROLE_HEARTBEAT_INTERVAL,
                liveness_cutoff: ROLE_LIVENESS_CUTOFF,
            },
            process_local: false,
        }
    }

    /// Restricts every published snapshot to this node's own roles.
    ///
    /// Used by a process that serves no private peer listener: co-located
    /// Scribe and Oracle call each other in-process, and a foreign row sharing
    /// the database is never offered as a dispatch or tail candidate this
    /// process has no transport to reach.
    #[must_use]
    pub fn process_local(mut self) -> Self {
        self.process_local = true;
        self
    }

    /// Creates a test-support registry with an explicit heartbeat cadence.
    ///
    /// # Panics
    ///
    /// Panics when either duration is zero or the liveness cutoff is not
    /// greater than the heartbeat interval.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn new_with_role_timing(
        postgres: ValaPostgres,
        node_id: NodeId,
        timing: RoleTiming,
    ) -> Self {
        assert!(
            !timing.heartbeat_interval.is_zero(),
            "role heartbeat interval must be nonzero"
        );
        assert!(
            timing.liveness_cutoff > timing.heartbeat_interval,
            "role liveness cutoff must exceed its heartbeat interval"
        );
        Self {
            nodes: ClusterNodes::new(postgres),
            node_id,
            snapshot: ArcSwap::from_pointee(ClusterSnapshot::default()),
            role_timing: RegistryRoleTiming {
                heartbeat_interval: timing.heartbeat_interval,
                liveness_cutoff: timing.liveness_cutoff,
            },
            process_local: false,
        }
    }

    /// Returns the heartbeat interval selected by this registry owner.
    #[must_use]
    fn heartbeat_interval(&self) -> Duration {
        self.role_timing.heartbeat_interval
    }

    /// Returns the liveness cutoff selected by this registry owner.
    #[must_use]
    fn liveness_cutoff(&self) -> Duration {
        self.role_timing.liveness_cutoff
    }

    /// Validates a peer's exact durable Oracle role fence before mutation.
    ///
    /// # Errors
    /// Returns [`ClusterError`] when the system-tenant membership query fails
    /// or the claimed node/fence is absent, stale, or not ready.
    pub async fn validate_live_oracle(
        &self,
        node_id: NodeId,
        fencing_token: u64,
    ) -> Result<(), ClusterError> {
        let mut conn = self
            .nodes
            .postgres()
            .tenant_conn(DataTenantId::SYSTEM_OWNER)
            .await?;
        self.nodes
            .validate_live_oracle(&mut conn, node_id, fencing_token, self.liveness_cutoff())
            .await?;
        conn.commit().await.map_err(ClusterError::Sql)
    }

    /// Registers one Scribe role and advances only the Scribe fence for this node.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError`] when registration or the initial fenced ready
    /// heartbeat cannot complete.
    pub async fn register_scribe(
        &self,
        address: &str,
        capabilities: ScribeCapabilitiesV1,
    ) -> Result<RegisteredRole, ClusterError> {
        let registered = self.reserve_scribe(address, capabilities).await?;
        self.activate(&registered).await?;
        Ok(registered)
    }

    /// Reserves one independently fenced Scribe row without advertising readiness.
    ///
    /// Server boot uses this phase to obtain the WAL writer epoch before recovery.
    /// The row cannot enter live snapshots until [`Self::activate`] succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError`] when the fenced row cannot be reserved.
    pub async fn reserve_scribe(
        &self,
        address: &str,
        capabilities: ScribeCapabilitiesV1,
    ) -> Result<RegisteredRole, ClusterError> {
        self.reserve_role(
            ClusterRole::Scribe,
            address,
            ClusterCapabilities::ScribeV1(capabilities),
        )
        .await
    }

    /// Registers one Oracle role and advances only the Oracle fence for this node.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError`] when registration or the initial fenced ready
    /// heartbeat cannot complete.
    pub async fn register_oracle(
        &self,
        address: &str,
        capabilities: OracleCapabilitiesV1,
    ) -> Result<RegisteredRole, ClusterError> {
        let registered = self.reserve_oracle(address, capabilities).await?;
        self.activate(&registered).await?;
        Ok(registered)
    }

    /// Reserves one independently fenced Oracle row without advertising readiness.
    ///
    /// The returned fence may construct the private worker and admission owner,
    /// but it is excluded from live capacity until [`Self::activate`] succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError`] when the fenced row cannot be reserved.
    pub async fn reserve_oracle(
        &self,
        address: &str,
        capabilities: OracleCapabilitiesV1,
    ) -> Result<RegisteredRole, ClusterError> {
        self.reserve_role(
            ClusterRole::Oracle,
            address,
            ClusterCapabilities::OracleV1(capabilities),
        )
        .await
    }

    /// Returns the most recently atomically published live-role snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ClusterSnapshot> {
        self.snapshot.load_full()
    }

    /// Publishes `snapshot` as the live-role snapshot without reading
    /// durable membership.
    ///
    /// Lets a database-free test route peer work to fixture endpoints. The
    /// next refresh, which no such test runs, would replace it.
    #[cfg(feature = "test-support")]
    pub fn publish_snapshot_for_test(&self, snapshot: ClusterSnapshot) {
        self.snapshot.store(Arc::new(snapshot));
    }

    /// Refreshes both role projections from durable membership and publishes one snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError`] if either closed role projection cannot be decoded
    /// or read from membership.
    pub async fn refresh_snapshot(&self) -> Result<(), ClusterError> {
        let liveness = self.liveness_cutoff();
        let mut conn = self
            .nodes
            .postgres()
            .tenant_conn(DataTenantId::SYSTEM_OWNER)
            .await?;
        let scribes = self
            .nodes
            .list_live(&mut conn, ClusterRole::Scribe, liveness)
            .await?;
        let oracles = self
            .nodes
            .list_live(&mut conn, ClusterRole::Oracle, liveness)
            .await?;
        conn.commit().await?;
        self.snapshot.store(Arc::new(ClusterSnapshot::new(
            scribes
                .into_iter()
                .chain(oracles)
                .filter(|lease| !self.process_local || lease.key.node_id == self.node_id)
                .collect(),
        )));
        metrics::gauge!("bifrost_cluster_roles_live", "role" => "scribe").set(
            self.snapshot()
                .live_scribes()
                .len()
                .to_f64()
                .unwrap_or(f64::MAX),
        );
        metrics::gauge!("bifrost_cluster_roles_live", "role" => "oracle").set(
            self.snapshot()
                .live_oracles()
                .len()
                .to_f64()
                .unwrap_or(f64::MAX),
        );
        Ok(())
    }

    /// Starts the fenced heartbeat for one role, preserving its readiness.
    ///
    /// Each tick republishes `ready`, so a draining role keeps its fence and
    /// heartbeat timestamp current without advertising itself as serving
    /// again. The returned handle is the task's only lifetime owner: the role
    /// stops it at final role shutdown or abort, never at `deactivate`. A stale
    /// fence ends the task because a replacement now owns the role.
    #[must_use]
    pub fn start_readiness_heartbeat(
        self: Arc<Self>,
        registered: RegisteredRole,
        ready: Arc<AtomicBool>,
    ) -> ClusterTask {
        ClusterTask::spawn(|stop| async move {
            let mut interval = tokio::time::interval(self.heartbeat_interval());
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    _ = interval.tick() => match self.set_readiness(
                        &registered,
                        ready.load(Ordering::Acquire),
                    ).await {
                        Ok(()) => {},
                        Err(ClusterError::StaleFence) => {
                            tracing::warn!(role = ?registered.key.role, "cluster role heartbeat lost its fence");
                            return;
                        }
                        Err(error) => tracing::warn!(role = ?registered.key.role, %error, "cluster role heartbeat failed"),
                    },
                }
            }
        })
    }

    /// Starts the process membership poller that publishes immutable snapshots.
    ///
    /// One poller serves every reader of this registry. The process owner
    /// stops the returned handle after every role and the Scribe outbox have
    /// drained, so membership stays current for the whole drain. A failed
    /// refresh leaves the last valid snapshot installed.
    #[must_use]
    pub fn start_snapshot_poller(self: Arc<Self>) -> ClusterTask {
        ClusterTask::spawn(|stop| async move {
            let mut interval = tokio::time::interval(self.heartbeat_interval());
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    _ = interval.tick() => {
                        if let Err(error) = self.refresh_snapshot().await {
                            tracing::warn!(%error, "cluster membership snapshot refresh failed");
                        }
                    }
                }
            }
        })
    }

    /// Applies one fenced ready heartbeat for a role this registry registered.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::StaleFence`] if a replacement role already owns
    /// the composite key, or [`ClusterError::Sql`] for membership failures.
    pub async fn heartbeat(&self, registered: &RegisteredRole) -> Result<(), ClusterError> {
        self.set_readiness(registered, true).await
    }

    /// Applies one injected readiness-heartbeat tick for deterministic lifecycle tests.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::StaleFence`] if a replacement owns the role, or
    /// [`ClusterError::Sql`] when the injected heartbeat cannot be persisted.
    #[cfg(feature = "test-support")]
    pub async fn heartbeat_readiness_for_test(
        &self,
        registered: &RegisteredRole,
        ready: bool,
    ) -> Result<(), ClusterError> {
        self.set_readiness(registered, ready).await
    }

    /// Fenced-activates a reserved role after all serving dependencies are ready.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::StaleFence`] if a replacement owns the role, or
    /// [`ClusterError::Sql`] when the ready heartbeat cannot be persisted.
    pub async fn activate(&self, registered: &RegisteredRole) -> Result<(), ClusterError> {
        self.set_readiness(registered, true).await
    }

    /// Removes a role from serving discovery while retaining its exact fence.
    ///
    /// Shutdown uses this before the transport drain window. The role can no
    /// longer become query or tail capacity, while its heartbeat timestamp and
    /// fence remain available for bounded in-flight cleanup.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::StaleFence`] if a replacement owns the role, or
    /// [`ClusterError::Sql`] when the not-ready heartbeat cannot be persisted.
    pub async fn deactivate(&self, registered: &RegisteredRole) -> Result<(), ClusterError> {
        self.set_readiness(registered, false).await
    }

    /// Applies one fenced readiness heartbeat without changing role identity.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::StaleFence`] when the fence no longer owns the
    /// row, or [`ClusterError::Sql`] for a durable membership failure.
    async fn set_readiness(
        &self,
        registered: &RegisteredRole,
        ready: bool,
    ) -> Result<(), ClusterError> {
        let mut conn = self
            .nodes
            .postgres()
            .tenant_conn(DataTenantId::SYSTEM_OWNER)
            .await?;
        let mutation = self
            .nodes
            .heartbeat(
                &mut conn,
                &registered.key,
                registered.fencing_token,
                ready,
                &registered.capabilities,
            )
            .await?;
        conn.commit().await?;
        match mutation {
            RoleMutation::Applied => Ok(()),
            RoleMutation::StaleFence => Err(ClusterError::StaleFence),
        }
    }

    /// Unregisters one exact role fence without touching another role on this node.
    ///
    /// # Errors
    ///
    /// Returns [`ClusterError::StaleFence`] if the role was replaced, or
    /// [`ClusterError::Sql`] if durable membership cannot be updated.
    pub async fn shutdown_role(&self, registered: RegisteredRole) -> Result<(), ClusterError> {
        let mut conn = self
            .nodes
            .postgres()
            .tenant_conn(DataTenantId::SYSTEM_OWNER)
            .await?;
        let mutation = self
            .nodes
            .unregister(&mut conn, &registered.key, registered.fencing_token)
            .await?;
        conn.commit().await?;
        match mutation {
            RoleMutation::Applied => Ok(()),
            RoleMutation::StaleFence => Err(ClusterError::StaleFence),
        }
    }

    /// Reserves one closed role under a new independent fence as not ready.
    async fn reserve_role(
        &self,
        role: ClusterRole,
        address: &str,
        capabilities: ClusterCapabilities,
    ) -> Result<RegisteredRole, ClusterError> {
        let key = ClusterNodeKey {
            node_id: self.node_id,
            role,
        };
        let registration = RoleRegistration {
            key,
            address: address.to_owned(),
            capabilities: capabilities.clone(),
            started_at: Utc::now(),
        };
        let mut conn = self
            .nodes
            .postgres()
            .tenant_conn(DataTenantId::SYSTEM_OWNER)
            .await?;
        let registered = self.nodes.register(&mut conn, &registration).await?;
        conn.commit().await?;
        let role = RegisteredRole {
            key,
            fencing_token: registered.lease.fencing_token,
            capabilities,
        };
        Ok(role)
    }
}

#[cfg(test)]
mod tests {
    use super::{ClusterSnapshot, ClusterTask};
    use chrono::Utc;
    use wyrd_spec::vala::api::{
        ClusterCapabilities, ClusterNodeKey, ClusterRole, ClusterRoleLease, ScribeCapabilitiesV1,
    };

    /// Projects each role by its composite key when both roles share a physical node.
    #[test]
    fn snapshot_projects_roles_by_composite_key() {
        let node_id = wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7());
        let lease = |role| ClusterRoleLease {
            key: ClusterNodeKey { node_id, role },
            address: "127.0.0.1:9000".to_owned(),
            fencing_token: 1,
            capability_version: 1,
            capabilities: ClusterCapabilities::ScribeV1(ScribeCapabilitiesV1 {
                tail_protocol_version: 1,
            }),
            ready: true,
            started_at: Utc::now(),
            heartbeat_at: Utc::now(),
        };
        let snapshot =
            ClusterSnapshot::new(vec![lease(ClusterRole::Oracle), lease(ClusterRole::Scribe)]);
        assert_eq!(snapshot.live_scribes().len(), 1);
        assert_eq!(snapshot.live_oracles().len(), 1);
    }

    /// Resolves only the exact live Oracle incarnation selected by planning.
    #[test]
    fn snapshot_resolves_oracle_by_node_and_exact_fence() {
        let node_id = wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7());
        let lease = ClusterRoleLease {
            key: ClusterNodeKey {
                node_id,
                role: ClusterRole::Oracle,
            },
            address: "https://worker.example:50052".to_owned(),
            fencing_token: 7,
            capability_version: 1,
            capabilities: ClusterCapabilities::ScribeV1(ScribeCapabilitiesV1 {
                tail_protocol_version: 1,
            }),
            ready: true,
            started_at: Utc::now(),
            heartbeat_at: Utc::now(),
        };
        let snapshot = ClusterSnapshot::new(vec![lease]);

        assert_eq!(
            snapshot
                .live_oracle_at_fence(node_id, 7)
                .map(|target| target.address.as_str()),
            Some("https://worker.example:50052")
        );
        assert!(snapshot.live_oracle_at_fence(node_id, 6).is_none());
        assert!(
            snapshot
                .live_oracle_at_fence(wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7()), 7)
                .is_none()
        );
    }

    /// Stopping a task cancels and joins it; a repeated stop is a no-op.
    ///
    /// # Panics
    ///
    /// Panics when the task outlives its stop or a second stop reports failure.
    #[tokio::test]
    async fn stop_joins_the_task_once() {
        let task = ClusterTask::spawn(|stop| async move { stop.cancelled().await });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        assert!(!task.is_finished());
        assert!(task.stop(deadline).await, "a cancelled task returns");
        assert!(task.is_finished());
        assert!(task.stop(deadline).await, "a second stop is a no-op");
    }

    /// Spawns a task that ignores cancellation, returning it with a receiver
    /// that resolves once the task is gone.
    fn stuck_task() -> (ClusterTask, tokio::sync::oneshot::Receiver<()>) {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let task = ClusterTask::spawn(|_| async move {
            let _held = sender;
            std::future::pending::<()>().await;
        });
        (task, receiver)
    }

    /// A task that ignores cancellation is aborted at the deadline.
    ///
    /// # Panics
    ///
    /// Panics when a stuck task is reported as joined or left running.
    #[tokio::test]
    async fn stop_aborts_a_task_past_its_deadline() {
        let (task, gone) = stuck_task();
        assert!(!task.stop(tokio::time::Instant::now()).await);
        assert!(gone.await.is_err(), "the stuck task was aborted");
    }

    /// Abort and drop both end a task without waiting for it.
    ///
    /// # Panics
    ///
    /// Panics when an aborted or dropped task keeps running.
    #[tokio::test]
    async fn abort_and_drop_end_the_task() {
        let (task, gone) = stuck_task();
        task.abort();
        assert!(gone.await.is_err(), "abort ends the task");
        let (task, gone) = stuck_task();
        drop(task);
        assert!(gone.await.is_err(), "dropping the handle ends the task");
    }
}
