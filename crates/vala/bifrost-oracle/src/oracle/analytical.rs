//! Oracle-owned distributed Analytical execution.
//!
//! An Interactive query executes its physical plan on the leader. A query whose
//! physical root is distributed is Analytical: this module runs its stages on
//! followers through Wyrd's already-authenticated Oracle peer ingress.
//!
//! The leader entry point is [`AnalyticalExecutionHandle::lease_session`].
//! Oracle routes an Analytical-class query there whenever this node composed a
//! handle, which requires peer mode (a stage authority plus peer mTLS).
//!
//! # Why the upstream crate rather than a Wyrd scheduler
//!
//! `datafusion-distributed` is pinned into the same native `DataFusion` 55 /
//! Arrow 60 cone Bifrost already uses (proved by
//! `tests/integration/distributed_compat.rs`). It supplies the distributed
//! physical planner, stage graph, network boundaries, and worker task cache.
//! Wyrd supplies exactly the three things the upstream crate deliberately
//! leaves to its embedder, and this module owns all three:
//!
//! 1. **Authority.** Wyrd's own [`AnalyticalChannelResolver`] is the coordinator
//!    transport, so every stage operation carries a typed, unsigned Wyrd peer
//!    context in its [`HeaderMap`] over the mTLS peer plane, and the worker
//!    checks it against its own state before any plan is decoded.
//! 2. **Runtime.** [`AnalyticalSessionBuilder`] resolves the *query-owned*
//!    [`OracleExecution`] — the runtime, memory pool, and spill limit already
//!    admitted for this query — and installs it on the follower session,
//!    replacing the worker's process-lifetime runtime.
//! 3. **Futures.** Upstream returns its task streams to the caller rather than
//!    detaching them, so [`AnalyticalSupervisor`] can retain, cancel, and join
//!    every descendant by exact attempt.
//!
//! [`AnalyticalSupervisor`]: crate::oracle::analytical_supervisor::AnalyticalSupervisor

use super::participant_cut::OracleQueryParticipant;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use datafusion::error::DataFusionError;
use datafusion::execution::SessionState;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::prelude::SessionContext;
use datafusion_distributed::SessionStateBuilderExt as _;
use datafusion_distributed::{DistributedExt as _, WorkerResolver};
use datafusion_distributed::{
    LocalWorkerContext, Worker, WorkerQueryContext, WorkerSessionBuilder,
};
use http::HeaderMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use url::Url;
use uuid::Uuid;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::NodeId;

pub use super::analytical_supervisor::AnalyticalSupervisor;

use super::AuthorizedQueryContext;
use super::admission::AdmittedQueryGuard;
use super::analytical_supervisor::{
    AnalyticalAttemptGuard, AnalyticalAttemptKey, AnalyticalAttemptRelease, AnalyticalGraphGuard,
    AnalyticalSupervisorInspection, StageId, TaskId,
};
use super::analytical_transport::AnalyticalDestination;
use super::analytical_transport::{
    AnalyticalChannelResolver, AnalyticalCoordinatorIdentity, AnalyticalParticipantCut,
    AnalyticalStageSigning, StageWireIdentity, read_context,
};
use super::dispatcher::{
    DispatchCandidate, GraphLeaseRequest, OraclePeerTransportDirectory, ParticipantGrant,
    PendingGraphActivation, ReservationRegistry,
};
use super::exec::TenantWarehouseReads;
use super::participant_cut::OracleQueryAttemptCut;
use super::peer::{AuthorizedStage, OracleStageAuthority, StageOperationV1};
use super::query_stream::RunningQueryTerminalOwner;
use super::telemetry::{
    AnalyticalAttemptOutcome, AnalyticalStageOperation, record_stage_operation,
};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::cluster::BifrostPeerTls;
use crate::resources::OracleExecution;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    AnalyticalGraphRef, FencingToken, QueryId, ReservationId, ReservationRejected,
    ReserveNodeSlotsRequest,
};

/// Header carrying the client-visible query identity on every stage operation.
pub(crate) const PUBLIC_QUERY_ID_HEADER: &str = "wyrd-oracle-public-query-id";

/// Header carrying the private distributed-graph identity on every stage operation.
pub(crate) const DATAFUSION_QUERY_ID_HEADER: &str = "wyrd-oracle-datafusion-query-id";

/// The one client-visible identity of an authenticated Oracle query.
///
/// Oracle allocates exactly one of these when an authenticated public query
/// starts, before any execution class is chosen. It owns the complete
/// client-visible lifecycle: running-query lookup, cancellation, WAL read
/// acceptance, terminal result, stable error, and audit correlation. T2
/// projects only this identity onto public surfaces.
///
/// It is deliberately a distinct newtype from [`DataFusionQueryId`]: the two
/// name different lifecycles, and a function that accepts one must not silently
/// accept the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicQueryId(Uuid);

impl PublicQueryId {
    /// Adopts the identity already minted for an authenticated public query.
    ///
    /// Oracle's public entry derives one request-scoped UUID before classifying
    /// the query; this constructor names that value as the public identity
    /// rather than allocating a competing one.
    #[must_use]
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    /// Returns the raw UUID for wire encoding and trace correlation.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl fmt::Display for PublicQueryId {
    /// Renders the public identity for headers, traces, and audit rows.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// The private identity of exactly one distributed physical plan and stage graph.
///
/// Oracle allocates this only after a validated exchange-bearing distributed
/// physical plan exists and Analytical execution has been irreversibly selected,
/// and before admission, ticket issuance, cache registration, or attempt
/// creation. Planning failure or an Interactive fallback allocates none.
///
/// It never becomes a public request field, a client control, or an
/// independently durable query record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DataFusionQueryId(Uuid);

impl DataFusionQueryId {
    /// Allocates the one private graph identity for a selected Analytical query.
    ///
    /// Call this exactly once per public query, at the point Analytical
    /// execution becomes irreversible.
    #[must_use]
    pub fn allocate() -> Self {
        Self(Uuid::new_v4())
    }

    /// Adopts a graph identity received on an authenticated stage operation.
    #[must_use]
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    /// Returns the raw UUID for wire encoding and upstream task keys.
    ///
    /// Upstream `datafusion-distributed` keys its task cache by a bare
    /// [`Uuid`]; this is the only value Wyrd ever gives it, so an upstream task
    /// key can never collide across two distinct Wyrd graphs.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl fmt::Display for DataFusionQueryId {
    /// Renders the private graph identity for headers and internal traces.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// The attempt ordinal within one distributed graph.
///
/// Exactly one value is reachable. A graph has one attempt: any failure after
/// selection is terminal, so no successor ordinal is representable and the wire
/// ordinal exists only because the distributed dependency encodes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AnalyticalAttemptNumber(u8);

impl AnalyticalAttemptNumber {
    /// The first attempt of a graph.
    pub const ZERO: Self = Self(0);

    /// Returns the ordinal for wire encoding, claims binding, and evidence.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }

    /// Adopts an attempt ordinal received on an authenticated stage operation.
    ///
    /// Returns `None` for any ordinal other than zero, so a forged successor is
    /// rejected at the parsing boundary rather than by a downstream policy.
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::ZERO),
            _ => None,
        }
    }
}

/// The two-identity parent of every stage, task, exchange, and lease.
///
/// Stage and task identifiers are graph-local and are never resolved without
/// both parents, so a sibling graph under the same public query cannot reach
/// this graph's cached plans, exchanges, or leases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AnalyticalGraphKey {
    /// The client-visible query this graph belongs to.
    pub public_query_id: PublicQueryId,
    /// The one private distributed plan identity.
    pub datafusion_query_id: DataFusionQueryId,
}

impl AnalyticalGraphKey {
    /// Names one distributed graph by both of its parent identities.
    #[must_use]
    pub const fn new(
        public_query_id: PublicQueryId,
        datafusion_query_id: DataFusionQueryId,
    ) -> Self {
        Self {
            public_query_id,
            datafusion_query_id,
        }
    }

    /// Renders both identities into the stage-operation header pair.
    ///
    /// This is the exact header set every Wyrd stage operation carries, and the
    /// only thing [`AnalyticalSessionBuilder`] consults to resolve a follower's
    /// query-owned runtime.
    ///
    /// # Panics
    ///
    /// Never panics: both identities render as hyphenated UUIDs, which are
    /// always valid header values.
    #[must_use]
    pub fn to_headers(self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let public = self.public_query_id.to_string();
        let private = self.datafusion_query_id.to_string();
        headers.insert(
            PUBLIC_QUERY_ID_HEADER,
            public
                .parse()
                .unwrap_or_else(|_| unreachable!("a hyphenated UUID is a valid header value")),
        );
        headers.insert(
            DATAFUSION_QUERY_ID_HEADER,
            private
                .parse()
                .unwrap_or_else(|_| unreachable!("a hyphenated UUID is a valid header value")),
        );
        headers
    }

    /// Recovers both identities from a stage operation's headers.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when either header is
    /// missing or is not a hyphenated UUID. Both identities are required: a
    /// request that names only one is refused rather than defaulted.
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, BifrostError> {
        let read = |name: &str| -> Result<Uuid, BifrostError> {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| Uuid::parse_str(value).ok())
                .ok_or(BifrostError::QueryExecutionFailed)
        };
        Ok(Self::new(
            PublicQueryId::from_uuid(read(PUBLIC_QUERY_ID_HEADER)?),
            DataFusionQueryId::from_uuid(read(DATAFUSION_QUERY_ID_HEADER)?),
        ))
    }
}

/// The node-local map from an authenticated graph identity to its query-owned
/// execution material.
///
/// A follower registers an entry only after a stage operation's ticket has been
/// verified and its reservation resolved; the registry itself is not an
/// authority. Removing the entry is what makes a graph's follower work
/// unresolvable, which is how attempt invalidation becomes observable to
/// upstream session construction.
#[derive(Debug, Default)]
pub struct AnalyticalRuntimeRegistry {
    /// Live graphs and the query-owned material plus cancellation token each
    /// one installs on follower stages.
    entries: Mutex<HashMap<AnalyticalGraphKey, (OracleExecution, CancellationToken)>>,
}

impl AnalyticalRuntimeRegistry {
    /// Creates an empty node-local registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the query-owned material for one authorized graph with a
    /// standalone cancellation token (convenience wrapper for isolated tests).
    ///
    /// Re-registering the same graph replaces its material, which is what an
    /// authenticated retry does after attempt zero has fully drained.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the registry lock is poisoned,
    /// which fails the operation closed rather than executing without a
    /// query-owned runtime.
    pub fn register(
        &self,
        key: AnalyticalGraphKey,
        runtime: OracleExecution,
    ) -> Result<(), BifrostError> {
        self.register_with_cancellation(key, runtime, CancellationToken::new())
    }

    /// Registers the query-owned material and attempt cancellation token for
    /// one authorized graph so follower stages receive both on session build.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the registry lock is poisoned.
    pub fn register_with_cancellation(
        &self,
        key: AnalyticalGraphKey,
        runtime: OracleExecution,
        cancel: CancellationToken,
    ) -> Result<(), BifrostError> {
        let mut entries = self.entries.lock().map_err(|_| poisoned_registry())?;
        entries.insert(key, (runtime, cancel));
        Ok(())
    }

    /// Resolves the query-owned material for one graph.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the graph is not
    /// registered — an invalidated attempt, a sibling graph, or a forged
    /// identity — and [`BifrostError::Internal`] on lock poisoning.
    pub fn resolve(&self, key: AnalyticalGraphKey) -> Result<OracleExecution, BifrostError> {
        self.resolve_with_cancellation(key)
            .map(|(runtime, _)| runtime)
    }

    /// Resolves both the query-owned material and its graph cancellation token
    /// for one authorized graph.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the graph is not
    /// registered and [`BifrostError::Internal`] on lock poisoning.
    pub fn resolve_with_cancellation(
        &self,
        key: AnalyticalGraphKey,
    ) -> Result<(OracleExecution, CancellationToken), BifrostError> {
        let entries = self.entries.lock().map_err(|_| poisoned_registry())?;
        entries
            .get(&key)
            .cloned()
            .ok_or(BifrostError::QueryExecutionFailed)
    }

    /// Removes one graph's material, making its follower work unresolvable.
    ///
    /// Returns whether an entry was present, so a caller can distinguish a
    /// first invalidation from a repeated one.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] on lock poisoning.
    pub fn invalidate(&self, key: AnalyticalGraphKey) -> Result<bool, BifrostError> {
        let mut entries = self.entries.lock().map_err(|_| poisoned_registry())?;
        Ok(entries.remove(&key).is_some())
    }

    /// Returns the number of graphs currently holding query-owned material.
    ///
    /// Terminal-cleanup evidence asserts this reaches zero on every node.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] on lock poisoning.
    pub fn len(&self) -> Result<usize, BifrostError> {
        let entries = self.entries.lock().map_err(|_| poisoned_registry())?;
        Ok(entries.len())
    }

    /// Returns whether no graph currently holds query-owned material.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] on lock poisoning.
    pub fn is_empty(&self) -> Result<bool, BifrostError> {
        Ok(self.len()? == 0)
    }
}

/// Builds the stable internal error for a poisoned registry lock.
fn poisoned_registry() -> BifrostError {
    BifrostError::Internal {
        detail: "Oracle analytical runtime registry lock is poisoned".to_owned(),
    }
}

/// Installs the query-owned runtime on every follower session for a graph.
///
/// This is Wyrd's implementation of the upstream [`WorkerSessionBuilder`] seam.
/// Upstream hands it a builder already carrying the *worker's* process-lifetime
/// runtime; this builder replaces that runtime with the one the leader admitted
/// for this exact query, so every descendant operator on the follower — including
/// spilling operators — charges the query's pool and writes into the query's
/// spill-limited disk manager.
///
/// A graph that is not registered is refused. There is deliberately no fallback
/// to the process runtime: an unresolvable graph is an invalidated attempt, a
/// sibling graph, or a forged identity, and none of those may execute.
pub struct AnalyticalSessionBuilder {
    /// Node-local graph material resolved per stage operation.
    registry: Arc<AnalyticalRuntimeRegistry>,
    /// Outbound capability this node's own middle stages sign through.
    egress: Arc<AnalyticalStageEgress>,
    /// Local-worker context installed in place of upstream's own.
    ///
    /// Upstream gives every follower session a context owning a clone of the
    /// graph's worker, and that worker's task cache owns the session: a cycle
    /// that keeps the query `RuntimeEnv`, its pool, and its spill directory
    /// alive after settlement, because the cache only releases an invalidated
    /// entry on a later cache operation a settled graph never makes. This one
    /// wraps an empty worker at an address no peer advertises, so the cycle
    /// cannot form and every stage operation takes the governed peer transport.
    detached_local_worker: Arc<LocalWorkerContext>,
    /// The node's warehouse store, which every decoded stage scan reads through
    /// behind the graph tenant's footer proof.
    objects: Arc<BifrostIcebergStorage>,
}

impl fmt::Debug for AnalyticalSessionBuilder {
    /// Renders the builder without exposing live graph identities.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalSessionBuilder")
            .finish_non_exhaustive()
    }
}

impl AnalyticalSessionBuilder {
    /// Binds the builder to one node-local runtime registry, egress owner,
    /// and warehouse store.
    ///
    /// # Panics
    ///
    /// Never in practice: the detached local-worker address is a fixed literal
    /// that always parses.
    #[must_use]
    pub fn new(
        registry: Arc<AnalyticalRuntimeRegistry>,
        egress: Arc<AnalyticalStageEgress>,
        objects: Arc<BifrostIcebergStorage>,
    ) -> Self {
        let detached_url = Url::parse("detached://oracle.invalid")
            .expect("the detached worker address is a valid URL");
        Self {
            registry,
            egress,
            detached_local_worker: Arc::new(
                Worker::default().to_local_worker_context(detached_url),
            ),
            objects,
        }
    }

    /// Resolves one graph's material from a stage operation's headers.
    ///
    /// Kept synchronous and separate from [`WorkerSessionBuilder`] so the
    /// identity-to-runtime decision can be exercised without an upstream
    /// session at all.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when either identity
    /// header is absent or malformed, or when the named graph holds no
    /// registered material.
    pub fn resolve_headers(&self, headers: &HeaderMap) -> Result<OracleExecution, BifrostError> {
        self.registry
            .resolve(AnalyticalGraphKey::from_headers(headers)?)
    }
}

#[async_trait]
impl WorkerSessionBuilder for AnalyticalSessionBuilder {
    /// Replaces the worker's process runtime with this query's own runtime,
    /// and binds every scan the decoded stage holds to the graph tenant's
    /// footer-proved warehouse reads.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when the stage operation's
    /// headers do not resolve to a registered graph, or this node recorded no
    /// authorized identity for it. Upstream surfaces this as the task's
    /// terminal error, so no partition of an unresolvable graph ever executes.
    async fn build_session_state(
        &self,
        ctx: WorkerQueryContext,
    ) -> Result<SessionState, DataFusionError> {
        let key = AnalyticalGraphKey::from_headers(&ctx.headers).map_err(|error| {
            DataFusionError::Execution(format!(
                "Oracle analytical stage carries no graph identity: {error}"
            ))
        })?;
        let (graph, attempt_cancel) =
            self.registry
                .resolve_with_cancellation(key)
                .map_err(|error| {
                    DataFusionError::Execution(format!(
                        "Oracle analytical stage has no query-owned runtime: {error}"
                    ))
                })?;
        // Parquet pushdown, page indexes, and bloom filters are leader
        // decisions that a follower must repeat: the leader planned the stage
        // graph against them, and a follower that reads without them scans more
        // than the plan says it does.
        let mut builder = ctx.builder;
        let mut config = graph.configure(builder.config().clone().unwrap_or_default());
        // A stage that only feeds the leader never opens a channel of its own.
        // A stage in the middle of a deeper graph does: it pulls from another
        // follower, so this session needs the same signed transport the leader
        // uses. Installing it unconditionally keeps the two cases identical;
        // an unrecorded graph resolves to no minter and refuses instead.
        let resolver = self.egress.resolver(key).map_err(|error| {
            DataFusionError::Execution(format!(
                "Oracle analytical stage cannot address its peers: {error}"
            ))
        })?;
        if let Some(resolver) = resolver {
            let urls = self.egress.peer_urls(key).map_err(|error| {
                DataFusionError::Execution(format!(
                    "Oracle analytical stage cannot address its peers: {error}"
                ))
            })?;
            config.set_distributed_worker_resolver(AnalyticalWorkerResolver { urls });
            config.set_distributed_channel_resolver(resolver);
        }
        // A decoded scan carries no reader factory; without this one it would
        // read through `DataFusion`'s default and skip the footer tenant proof.
        let tenant = self
            .egress
            .tenant(key)
            .map_err(|error| {
                DataFusionError::Execution(format!(
                    "Oracle analytical stage cannot resolve its tenant: {error}"
                ))
            })?
            .ok_or_else(|| {
                DataFusionError::Execution(
                    "Oracle analytical stage was never authorized on this node".to_owned(),
                )
            })?;
        // The leader's only user codec, at the same position: a stage's
        // Vortex scans decode with it and are then bound to this tenant.
        config.set_distributed_user_codec(super::vortex_scan::vortex_stage_codec());
        config.set_distributed_worker_plan_rewrite_handler(TenantWarehouseReads::with_attempt(
            Arc::clone(&self.objects),
            tenant,
            attempt_cancel,
            Some(Arc::clone(graph.memory_pool())),
        ));
        config.set_extension(Arc::clone(&self.detached_local_worker));
        if let Some(cache) = self.objects.storage().decoded_onpair_cache() {
            config.set_extension(Arc::clone(cache));
        }
        builder = builder.with_config(config);
        Ok(builder
            .with_runtime_env(Arc::clone(graph.runtime()))
            .build())
    }
}

/// Node-local capability a follower mints its own outbound stage tickets from.
///
/// A two-stage graph only ever pulls follower to leader, and the leader signs
/// those as the client. A deeper graph does not: a middle stage runs on a
/// follower and pulls from another follower, so that follower is itself a
/// coordinator and must sign. Everything it signs with is already verified —
/// both the identity and the addressable destinations come from the claims of
/// the ticket that authorized its own stage. This owner never reads live
/// membership: the participant cut was frozen by the leader at attempt start
/// and travels signed with every operation, so churn cannot move a destination
/// out from under an in-flight graph.
pub struct AnalyticalStageEgress {
    /// This node's own identity, carried as the source of every outbound context.
    node_id: NodeId,
    /// This node's own current Oracle role fence.
    oracle_fence: u64,
    /// Ticket lifetime, kept far shorter than the graph's own deadline.
    ticket_ttl: chrono::Duration,
    /// Immutable mTLS peer identity every outbound channel is dialed through.
    peer_tls: BifrostPeerTls,
    /// Per-graph outbound identity recorded when a stage was authorized.
    identities: Mutex<HashMap<AnalyticalGraphKey, AnalyticalEgressIdentity>>,
}

/// One graph's recorded egress state, read out from under the identity lock.
///
/// A copy rather than a borrow because the lock must not be held across
/// resolver construction, and both callers need the same three values.
struct RecordedEgress {
    /// Coordinator identity this node signs its own stage operations under.
    identity: Arc<AnalyticalCoordinatorIdentity>,
    /// Absolute graph deadline carried unchanged into every outbound ticket.
    deadline_ms: i64,
    /// Participant cut adopted from the ticket that authorized this graph.
    cut: Arc<AnalyticalParticipantCut>,
}

/// One graph's verified outbound identity, deadline, and frozen destinations.
struct AnalyticalEgressIdentity {
    /// Coordinator identity this node signs its own stage operations under.
    identity: Arc<AnalyticalCoordinatorIdentity>,
    /// Absolute graph deadline carried unchanged into every outbound ticket.
    deadline_ms: i64,
    /// Participant cut adopted from the ticket that authorized this graph.
    cut: Arc<AnalyticalParticipantCut>,
}

impl fmt::Debug for AnalyticalStageEgress {
    /// Reports node identity without rendering the authority or live graphs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnalyticalStageEgress")
            .field("node_id", &self.node_id.as_uuid())
            .field("oracle_fence", &self.oracle_fence)
            .finish_non_exhaustive()
    }
}

impl AnalyticalStageEgress {
    /// Composes the egress owner over this node's identity and mTLS peer identity.
    #[must_use]
    pub fn new(
        node_id: NodeId,
        oracle_fence: u64,
        ticket_ttl: chrono::Duration,
        peer_tls: BifrostPeerTls,
    ) -> Self {
        Self {
            node_id,
            oracle_fence,
            ticket_ttl,
            peer_tls,
            identities: Mutex::new(HashMap::new()),
        }
    }

    /// Records the outbound identity a graph's own stages will sign under.
    ///
    /// Every field is taken from the verified claims rather than from headers,
    /// so a follower can only ever re-emit the tenant, graph, attempt,
    /// reservation, and permissions it was itself authorized for. The source
    /// identity is this node's own, because this node is the coordinator of
    /// whatever it sends next.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the identity lock is poisoned or
    /// the ticket's participant cut is oversized, malformed, or plaintext, and
    /// [`BifrostError::QueryPeerSecurity`] when the claims name an invalid
    /// tenant.
    fn record(
        &self,
        graph: AnalyticalGraphKey,
        authorized: &AuthorizedStage,
    ) -> Result<(), BifrostError> {
        let claims = &authorized.claims;
        let tenant_id = Uuid::from_slice(&claims.tenant_id)
            .map_err(|_| BifrostError::QueryPeerSecurity)
            .and_then(|uuid| {
                wyrd_spec::DataTenantId::new(uuid).map_err(|_| BifrostError::QueryPeerSecurity)
            })?;
        let entry = AnalyticalEgressIdentity {
            identity: Arc::new(AnalyticalCoordinatorIdentity {
                source_node_id: self.node_id,
                source_fence: self.oracle_fence,
                tenant_id,
                graph,
                snapshot_digest: claims.snapshot_digest.clone(),
                attempt: claims.attempt,
                reservation_id: claims.reservation_id.clone(),
                permission_digest: claims.permission_digest.clone(),
            }),
            deadline_ms: claims.absolute_deadline_ms,
            // Adopted, never widened: this node can address exactly the
            // destinations its own coordinator was authorized to address.
            cut: Arc::new(AnalyticalParticipantCut::adopt(&claims.participants)?),
        };
        self.identities
            .lock()
            .map_err(|_| poisoned_ingress())?
            .insert(graph, entry);
        Ok(())
    }

    /// Releases one graph's outbound identity once nothing on this node owns it.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the identity lock is poisoned.
    fn release(&self, graph: AnalyticalGraphKey) -> Result<(), BifrostError> {
        self.identities
            .lock()
            .map_err(|_| poisoned_ingress())?
            .remove(&graph);
        Ok(())
    }

    /// Builds the channel resolver one authorized graph's stages send through.
    ///
    /// Returns `None` when this node holds no recorded identity for `graph`,
    /// which is the correct refusal: a stage that was never authorized here has
    /// nothing to sign with, and upstream then fails to open a channel rather
    /// than emitting an unsigned request.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the identity lock is poisoned.
    fn resolver(
        &self,
        graph: AnalyticalGraphKey,
    ) -> Result<Option<AnalyticalChannelResolver>, BifrostError> {
        let Some(recorded) = self.recorded(graph)? else {
            return Ok(None);
        };
        Ok(Some(AnalyticalChannelResolver::new(
            recorded.identity,
            self.peer_tls.clone(),
            // A follower adopts a cut that is already complete, so its cell is
            // published at construction and never observed unset.
            Arc::new(OnceLock::from(recorded.cut)),
            AnalyticalStageSigning {
                absolute_deadline_ms: recorded.deadline_ms,
                ticket_ttl: self.ticket_ttl,
            },
        )))
    }

    /// Returns the endpoints one authorized graph may address, for planning.
    ///
    /// These are the leader's frozen participants, not this node's membership
    /// view, so a stage planned here spans exactly the attempt's own cut.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the identity lock is poisoned.
    fn peer_urls(&self, graph: AnalyticalGraphKey) -> Result<Vec<Url>, BifrostError> {
        Ok(self
            .recorded(graph)?
            .map(|recorded| recorded.cut.urls())
            .unwrap_or_default())
    }

    /// Returns the tenant one authorized graph's stages read as.
    ///
    /// Returns `None` when this node holds no recorded identity for `graph`.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the identity lock is poisoned.
    fn tenant(&self, graph: AnalyticalGraphKey) -> Result<Option<DataTenantId>, BifrostError> {
        Ok(self
            .recorded(graph)?
            .map(|recorded| recorded.identity.tenant_id))
    }

    /// Reads one graph's recorded identity, deadline, and frozen cut.
    ///
    /// Returns `None` when this node holds no recorded identity for `graph`.
    /// Split out because both the resolver and stage planning need the same
    /// entry and neither may hold the lock across the work that follows.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the identity lock is poisoned.
    fn recorded(&self, graph: AnalyticalGraphKey) -> Result<Option<RecordedEgress>, BifrostError> {
        let identities = self.identities.lock().map_err(|_| poisoned_ingress())?;
        Ok(identities.get(&graph).map(|entry| RecordedEgress {
            identity: Arc::clone(&entry.identity),
            deadline_ms: entry.deadline_ms,
            cut: Arc::clone(&entry.cut),
        }))
    }
}

/// The immutable authority one activated graph retains for its whole life.
///
/// A graph is addressed by many separate stage messages, and only the first one
/// gets to say what the graph *is*. This is the exact union the follower keeps
/// from that moment: the half it already proved when it accepted the leader's
/// grant stream — identity and the granting leader and fence — and the half
/// the first verified stage ticket carried, which the per-message binding
/// check does not cover.
///
/// It is a projection of already-verified material, never a second signed
/// inventory. [`super::peer::StageTicketClaims`] remains the only thing a peer
/// signs; this is what the follower chose to remember from it.
#[derive(Debug)]
pub(crate) struct GraphLeaseBinding {
    /// Reservation this graph was activated from.
    reservation_id: ReservationId,
    /// Exact graph the reservation was taken for.
    graph: AnalyticalGraphRef,
    /// Query identity the reservation was bound to.
    query_id: QueryId,
    /// Node identity of the leader that took the reservation.
    ///
    /// Reservation ownership, not stage authority. It authorizes a later
    /// coordinator only as itself, and it is deliberately not inserted into the
    /// participant cut: the leader is not a destination of this graph.
    reserving_leader_node_id: NodeId,
    /// Role fence the reserving leader held when it took the reservation.
    reserving_leader_fence: FencingToken,
    /// Authenticated data tenant of the graph.
    tenant_id: DataTenantId,
    /// Client-visible query identity of the graph.
    public_query_id: Uuid,
    /// Private distributed-graph identity.
    datafusion_query_id: Uuid,
    /// This follower's own node identity, as the first ticket addressed it.
    destination_node_id: NodeId,
    /// This follower's own role fence, as the first ticket addressed it.
    destination_fence: u64,
    /// Membership digest of the immutable destination participant cut.
    participant_cut_fingerprint: String,
    /// The frozen destination cut itself, for exact source membership.
    participant_cut: AnalyticalParticipantCut,
    /// Pinned snapshot digest of the graph's cut.
    snapshot_digest: String,
    /// Permission digest the graph's authority was resolved under.
    permission_digest: String,
    /// Absolute wall-clock deadline of the whole graph.
    absolute_deadline_ms: i64,
}

impl GraphLeaseBinding {
    /// Derives the retained binding from a reservation and its first ticket.
    ///
    /// Both halves come from material this node already verified: the
    /// reservation it accepted, and the stage ticket the authority just
    /// returned. Nothing is read from wire framing, and no new wire field is
    /// required — the union already travels.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryPeerSecurity`] when the verified claims
    /// carry an unrepresentable identity, and [`BifrostError::Internal`] when
    /// the carried participant cut cannot be adopted.
    fn activate(
        activation: &PendingGraphActivation,
        request: &GraphLeaseRequest,
        authorized: &AuthorizedStage,
    ) -> Result<Self, BifrostError> {
        let claims = &authorized.claims;
        let (reserving_leader_node_id, reserving_leader_fence) = activation.reserving_leader();
        let participant_cut = AnalyticalParticipantCut::adopt(&claims.participants)?;
        Ok(Self {
            reservation_id: request.reservation_id,
            graph: request.graph,
            query_id: request.query_id,
            reserving_leader_node_id,
            reserving_leader_fence,
            tenant_id: authorized.tenant_id,
            public_query_id: request.graph.public_query_id,
            datafusion_query_id: request.graph.datafusion_query_id,
            destination_node_id: node_from_claim(&claims.destination_node_id)?,
            destination_fence: claims.destination_fence,
            participant_cut_fingerprint: participant_cut.fingerprint(),
            participant_cut,
            snapshot_digest: claims.snapshot_digest.clone(),
            permission_digest: claims.permission_digest.clone(),
            absolute_deadline_ms: claims.absolute_deadline_ms,
        })
    }

    /// Authorizes one later stage message against this graph's fixed authority.
    ///
    /// Two independent checks, in this order. First the presenting coordinator:
    /// its exact node and fence pair is valid only when it is the pair that
    /// reserved this graph, or an exact member of the immutable destination cut.
    /// Neither branch widens the other — the leader is not in the cut, and cut
    /// membership does not confer reservation ownership. Then the graph itself:
    /// every immutable field the first ticket fixed must still be identical.
    ///
    /// This is pure comparison. It runs before plan decode, cache lookup,
    /// runtime construction, provider resolution, and source IO, and a refusal
    /// leaves the live lease exactly as it was.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryPeerSecurity`] for an unauthorized source
    /// pair, any changed immutable field, or an unrepresentable identity.
    pub(crate) fn authorize(&self, authorized: &AuthorizedStage) -> Result<(), BifrostError> {
        let claims = &authorized.claims;
        let source_node_id = node_from_claim(&claims.source_node_id)?;
        let reserving_leader = source_node_id == self.reserving_leader_node_id
            && claims.source_fence == self.reserving_leader_fence;
        if !reserving_leader
            && !self
                .participant_cut
                .contains(source_node_id, claims.source_fence)
        {
            tracing::warn!(
                public_query_id = %self.public_query_id,
                "Oracle analytical stage source is neither the reserving leader nor a cut participant"
            );
            return Err(BifrostError::QueryPeerSecurity);
        }
        let carried = AnalyticalParticipantCut::adopt(&claims.participants)?;
        if authorized.tenant_id != self.tenant_id
            || claims.public_query_id != self.public_query_id.as_bytes()
            || claims.datafusion_query_id != self.datafusion_query_id.as_bytes()
            || node_from_claim(&claims.destination_node_id)? != self.destination_node_id
            || claims.destination_fence != self.destination_fence
            || claims.snapshot_digest != self.snapshot_digest
            || claims.permission_digest != self.permission_digest
            || claims.absolute_deadline_ms != self.absolute_deadline_ms
            || claims.reservation_id != self.reservation_id.as_uuid().to_string()
            || carried.fingerprint() != self.participant_cut_fingerprint
        {
            tracing::warn!(
                public_query_id = %self.public_query_id,
                "Oracle analytical stage message would change a live graph's fixed authority"
            );
            return Err(BifrostError::QueryPeerSecurity);
        }
        Ok(())
    }

    /// Returns the signed absolute wall-clock deadline of the whole graph.
    ///
    /// This is the graph's only time bound and it is immutable: every later
    /// stage message must carry the identical value or [`Self::authorize`]
    /// refuses it. The ingress reads it to know when a graph that no coordinator
    /// connection is holding must nevertheless be cancelled.
    pub(crate) const fn absolute_deadline_ms(&self) -> i64 {
        self.absolute_deadline_ms
    }

    /// Reports whether `request` names exactly this graph's reservation tuple.
    pub(crate) fn matches(&self, request: &GraphLeaseRequest) -> bool {
        self.reservation_id == request.reservation_id
            && self.graph == request.graph
            && self.query_id == request.query_id
    }
}

/// Reads one node identity from verified claims.
///
/// # Errors
///
/// Returns [`BifrostError::QueryPeerSecurity`] when the claim does not carry a
/// well-formed node UUID.
fn node_from_claim(claim: &[u8]) -> Result<NodeId, BifrostError> {
    Uuid::from_slice(claim)
        .map(NodeId::new)
        .map_err(|_| BifrostError::QueryPeerSecurity)
}

/// One follower's complete, exclusive ownership of one distributed graph.
///
/// Published only after every fallible activation step succeeded, and shared by
/// every later stage message for the graph. It owns the whole set at once — the
/// retained authority, the reservation residue, the supervisor's graph guard,
/// the query-owned runtime, the graph's cancellation child, its absolute
/// deadline, and its live attempts — so there is no window in which a graph is
/// visible while part of what it needs is missing, and no take-once hole a
/// second caller can find empty.
pub struct GraphLease {
    /// Fixed authority every later message for this graph is checked against.
    binding: GraphLeaseBinding,
    /// Graph this lease is the sole follower-local owner of.
    graph: AnalyticalGraphKey,
    /// Node supervisor holding this graph's admitted envelope.
    supervisor: Arc<AnalyticalSupervisor>,
    /// Outbound capability this graph's own middle stages sign through.
    egress: Arc<AnalyticalStageEgress>,
    /// Supervisor registration, released exactly once by settlement.
    guard: Mutex<Option<AnalyticalGraphGuard>>,
    /// Cancellation child covering every descendant of this graph.
    cancel: CancellationToken,
    /// Cancelled when the leader's grant stream this graph was built on ends.
    ///
    /// The leader's stream owns the graph: once this fires the settlement
    /// driver drains the graph however many coordinator connections remain.
    grant_closed: CancellationToken,
    /// Attempts admitted under this graph, joined before it may be released.
    attempts: Mutex<HashMap<AnalyticalAttemptKey, AnalyticalAttemptGuard>>,
    /// Whether settlement has already run, so it can never run twice.
    settled: AtomicBool,
    /// Upstream worker whose task cache is scoped to exactly this graph.
    ///
    /// Upstream caches a stage's decoded task data on the worker that served
    /// it, and those cached plans own the exchange connections that charge this
    /// graph's envelope. A worker shared by the whole process would therefore
    /// hold this envelope's reservations until its own idle timeout expired,
    /// long after the graph ended. Owning one worker per graph makes the cache
    /// die with the graph, which is what lets settlement actually join it.
    /// Taken by [`Self::settle`] before the drain, so the drain observes the
    /// release rather than waiting on a cache nothing will clear.
    worker: Mutex<Option<Worker>>,
}

impl fmt::Debug for GraphLease {
    /// Reports the graph identity without rendering owned ownership.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GraphLease")
            .field("graph", &self.graph)
            .field("settled", &self.settled.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl GraphLease {
    /// Returns the fixed authority this graph was activated with.
    #[must_use]
    pub(crate) fn binding(&self) -> &GraphLeaseBinding {
        &self.binding
    }

    /// Returns this graph's own upstream worker while the graph is unsettled.
    ///
    /// A clone shares the graph's task cache, so an in-flight request keeps it
    /// alive for exactly as long as it is being served. Settlement takes the
    /// lease's own handle, after which this returns `None` and no new stage
    /// operation can enter the graph's cache.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the worker lock is poisoned.
    pub(crate) fn worker(&self) -> Result<Option<Worker>, BifrostError> {
        Ok(self
            .worker
            .lock()
            .map_err(|_| poisoned_ingress())?
            .as_ref()
            .cloned())
    }

    /// Returns how many attempts of this graph are still admitted.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when the attempt lock is poisoned.
    pub(crate) fn live_attempts(&self) -> Result<usize, BifrostError> {
        Ok(self.attempts.lock().map_err(|_| poisoned_ingress())?.len())
    }

    /// Admits one attempt of this graph and retains its guard.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] on a poisoned lock, and the
    /// supervisor's refusal when the slot is occupied or the graph is unknown.
    fn admit_attempt(&self, key: AnalyticalAttemptKey) -> Result<(), BifrostError> {
        let mut attempts = self.attempts.lock().map_err(|_| poisoned_ingress())?;
        if attempts.contains_key(&key) {
            return Ok(());
        }
        let guard = self.supervisor.spawn_attempt(key)?;
        attempts.insert(key, guard);
        Ok(())
    }

    /// Settles one named attempt of this graph.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] on a poisoned lock,
    /// [`BifrostError::QueryExecutionFailed`] when `key` names no live attempt
    /// of this graph, and the supervisor's refusal when settlement fails.
    fn finish_attempt(
        &self,
        key: AnalyticalAttemptKey,
        outcome: AnalyticalAttemptOutcome,
    ) -> Result<(), BifrostError> {
        let guard = {
            let mut attempts = self.attempts.lock().map_err(|_| poisoned_ingress())?;
            attempts.remove(&key)
        };
        match guard {
            Some(guard) => guard.finish(outcome).map(|_| ()),
            None => Err(BifrostError::QueryExecutionFailed),
        }
    }

    /// Returns everything this graph owns, in one order, exactly once.
    ///
    /// The order is the invariant: stop admitting, cancel unless the graph
    /// succeeded, settle every attempt, drop the
    /// graph's worker cache and exchanges, and only then release the supervisor
    /// guard that returns the envelope, the egress record, and, when the last
    /// holder of this lease goes away, the reservation's running permit.
    ///
    /// A cleanup failure is never a successful release: the graph keeps every
    /// owner it still holds, so the residue stays attributable to this node.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::Internal`] when a lock is poisoned, and the
    /// supervisor's or egress owner's refusal when a release fails.
    pub(crate) fn settle(&self, outcome: AnalyticalAttemptOutcome) -> Result<(), BifrostError> {
        if self.settled.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        tracing::debug!(
            public_query_id = %self.graph.public_query_id,
            reservation_id = %self.binding.reservation_id.as_uuid(),
            outcome = ?outcome,
            "Oracle analytical follower is settling a graph"
        );
        // Stop admitting before the live attempts are read. A request that
        // resolved this lease earlier is then refused by the supervisor, or
        // its attempt was already inserted and is joined below.
        self.supervisor.begin_draining(self.graph)?;
        if outcome != AnalyticalAttemptOutcome::Success {
            self.cancel.cancel();
        }
        let live = {
            let attempts = self.attempts.lock().map_err(|_| poisoned_ingress())?;
            attempts.keys().copied().collect::<Vec<_>>()
        };
        for key in live {
            self.finish_attempt(key, outcome)?;
        }
        // Before the release, never after. Upstream's cached stage plans own
        // the worker connections that hold this envelope's reservations, so
        // the cache has to go first or the release would find bytes that
        // nothing in the graph's own lifetime will ever release.
        // Unconditional, and only after every attempt has been joined: the
        // graph is over on every terminal path. Cancelling any earlier would
        // have turned a successful graph into a cancelled one.
        self.cancel.cancel();
        drop(self.worker.lock().map_err(|_| poisoned_ingress())?.take());
        let guard = self.guard.lock().map_err(|_| poisoned_ingress())?.take();
        if let Some(guard) = guard {
            guard.release()?;
        }
        self.egress.release(self.graph)?;
        Ok(())
    }
}

/// One graph's exact state in this follower's ownership map.
///
/// There is one entry per graph, under one mutex, holding everything the
/// follower needs to answer both questions it is ever asked about a graph: may
/// this message address it, and may it be released yet. Splitting the graph
/// guard from its open-connection count is what previously let a graph be
/// released while a coordinator could still address it.
#[derive(Debug)]
enum AnalyticalGraphEntry {
    /// The graph is live and may be addressed.
    Active {
        /// The graph's sole follower-local owner.
        lease: Arc<GraphLease>,
        /// Coordinator calls currently open for the graph.
        open_connections: usize,
    },
    /// The graph is settling or has failed to settle, and admits nothing new.
    Draining {
        /// The graph's owner, retained until settlement actually succeeds.
        lease: Arc<GraphLease>,
        /// Why cleanup failed, when it did. `Some` fails readiness.
        settlement_failure: Option<String>,
    },
}

/// One graph handed to the ingress-owned settlement driver.
///
/// Deliberately self-contained: the driver settles through the lease it is
/// given, not through a map it re-reads, so a settlement in flight cannot be
/// confused by a later entry for the same identity.
struct GraphSettlement {
    /// Graph whose entry the driver updates after settlement.
    graph: AnalyticalGraphKey,
    /// The graph's owner, settled by the driver.
    lease: Arc<GraphLease>,
    /// Terminal outcome the settlement is performed under.
    outcome: AnalyticalAttemptOutcome,
}

impl GraphSettlement {
    /// Settles this graph's lease inline and records the result on the
    /// matching ingress entry, when the ingress still exists.
    ///
    /// A cleanup failure is logged and recorded; the failed graph stays owned
    /// and observable by the lease supervisor.
    fn settle(self, ingress: &Weak<AnalyticalStageIngress>) {
        let settled = self.lease.settle(self.outcome);
        if let Err(error) = &settled {
            tracing::warn!(
                error = %error,
                public_query_id = %self.graph.public_query_id,
                "Oracle analytical follower could not settle a closed graph"
            );
        }
        if let Some(node) = ingress.upgrade() {
            node.record_settlement(self.graph, &settled);
        }
    }
}

/// The closed set of commands the one settlement driver accepts.
///
/// Two, because the driver has exactly two reasons to run: a graph it must
/// settle now, and a change to the set of graphs whose deadlines it is
/// watching. Sharing one queue keeps the driver a single joined owner with a
/// single capacity root rather than two independently sized channels.
enum GraphSettlementCommand {
    /// A newly activated graph exists; rescan the deadline inventory.
    Wake,
    /// Settle exactly this graph, which has already left the active state.
    Settle(GraphSettlement),
}

/// Why the bounded settlement queue could not take a command.
///
/// Named rather than stringly because the two cases have different policies: a
/// lost settlement is a cleanup failure the graph must retain, while a full
/// queue is itself a wake and loses nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettlementQueueRefusal {
    /// Every slot is taken; the driver has unread commands to process.
    Full,
    /// The queue is closed or unreadable, so nothing will observe this graph.
    Closed,
}

impl SettlementQueueRefusal {
    /// Renders the retained cleanup-failure reason for this refusal.
    fn detail(self) -> String {
        match self {
            Self::Full => "Oracle analytical settlement queue is full".to_owned(),
            Self::Closed => "Oracle analytical settlement queue is closed".to_owned(),
        }
    }
}

mod execution;
mod ingress;
mod lifecycle;

pub use execution::{
    AnalyticalAttemptContext, AnalyticalAttemptOwnership, AnalyticalExecutionConfig,
    AnalyticalExecutionEvidence, AnalyticalExecutionHandle, AnalyticalExecutionOwners,
    AnalyticalLiveInspection, AnalyticalLiveOwnership, AnalyticalPhysicalEvidence,
    AnalyticalShutdownInspection, AnalyticalWorkerResolver,
};
pub(super) use execution::{
    AnalyticalGraphLifecycleOwners, AnalyticalGraphMetricFold, AnalyticalLeaseInputs,
};
#[cfg(feature = "test-support")]
pub use ingress::AnalyticalExecutePause;
pub use ingress::{AnalyticalStageIngress, AnalyticalStageIngressConfig};
pub(super) use lifecycle::AnalyticalGraphLifecycle;
#[cfg(feature = "test-support")]
pub use lifecycle::{AnalyticalCleanupPause, analytical_cleanup_pause_for_test};
pub use lifecycle::{AnalyticalConnectionLease, AnalyticalParticipantGrants};
use lifecycle::{attempt_key, graph_lease_request, poisoned_ingress};

#[cfg(test)]
fn install_graph_runtime(
    builder: datafusion::execution::SessionStateBuilder,
    graph: &OracleExecution,
) -> SessionState {
    builder
        .with_runtime_env(Arc::clone(graph.runtime()))
        .build()
}

/// Unit tests for distributed analytical execution and shared test fixtures.
#[cfg(test)]
pub(super) mod tests;
