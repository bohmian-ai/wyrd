//! Three-stage authenticated physical-plan follower lifecycle.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::datatypes::SchemaRef;
use async_trait::async_trait;
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::execution::TaskContext;
use datafusion::execution::session_state::SessionState;
use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
use datafusion::physical_optimizer::filter_pushdown::FilterPushdown;
use datafusion::physical_plan::{ExecutionPlan, SendableRecordBatchStream, execute_stream};
use datafusion_proto::bytes::physical_plan_from_bytes_with_extension_codec;
use datafusion_proto::protobuf::{PhysicalPlanNode, physical_plan_node::PhysicalPlanType};
use prost::Message;
use thiserror::Error;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    ClusterRole, ExecuteFragmentRequest, FollowerScanAssignment, OracleRoleFence, ReservationId,
    TenantTableBinding,
};

use super::codec::{OraclePhysicalExtensionCodec, RemoteScanPayload, physical_plan_fingerprint};
use crate::catalog::layout::TimePartition;
use crate::catalog::{BifrostCatalog, TableRef};
use crate::contracts::ScribeError;
use crate::scribe::memtable::ReadRequirements;
use crate::scribe::tail_rpc::{FetchLiveTailRequest, FetchLiveTailService, LiveTailBatches};
use crate::stream_identity::StreamIdentity;

/// Hard private plan-size default enforced before protobuf decoding.
pub const DEFAULT_MAX_PHYSICAL_PLAN_BYTES: usize = 8 * 1024 * 1024;

/// Fail-closed follower lifecycle error.
#[derive(Debug, Error)]
pub enum PhysicalPlanFollowerError {
    /// The request or physical protobuf tree failed IO-free validation.
    #[error("physical-plan preflight rejected the request: {0}")]
    Preflight(String),
    /// A role-bound source could not be constructed.
    #[error("role-bound provider resolution failed: {0}")]
    Resolution(FollowerResolutionError),
    /// `DataFusion` rejected native physical fields after complete resolution.
    #[error("physical-plan decode failed after provider resolution: {0}")]
    PostResolutionDecode(String),
    /// The decoded plan could not create its output stream.
    #[error("physical-plan execution failed after decode: {0}")]
    Execution(String),
}

/// Why one role-bound source could not be resolved.
///
/// The class is decided where the cause is known and carried unchanged to the
/// role's dispatch mapping, which is the only place it becomes a wire
/// outcome. A Scribe follower degrades only `SourceLoss` and fails `Fault`.
#[derive(Debug, Error)]
pub enum FollowerResolutionError {
    /// Schema, projection, predicate, binding, integrity, or local execution
    /// fault. Every untyped resolver message is this class.
    #[error("{0}")]
    Fault(String),
    /// The assigned source no longer exists at the signed incarnation.
    #[error("assigned source is gone: {0}")]
    SourceLoss(String),
}

impl From<String> for FollowerResolutionError {
    /// Treats an unclassified resolver message as a fail-closed fault.
    fn from(detail: String) -> Self {
        Self::Fault(detail)
    }
}

/// One resolved role-local source and the authenticated schema it came from.
///
/// A follower has to keep two schemas distinct, and returning only the plan
/// would collapse them. `full_schema` is the authenticated catalog schema whose
/// fingerprint must equal `assignment.schema_fingerprint`; `plan` exposes the
/// projection of that schema by the signed ordered `assignment.required_columns`
/// and nothing wider. Pairing them makes it impossible for a resolver to
/// publish a narrowed plan without also naming the schema its narrowing was
/// derived from.
pub struct ResolvedFollowerSource {
    /// Role-local leaf exposing exactly the signed closure schema.
    pub plan: Arc<dyn ExecutionPlan>,
    /// Complete authenticated schema the closure was projected out of.
    pub full_schema: SchemaRef,
}

impl std::fmt::Debug for ResolvedFollowerSource {
    /// Renders only the two schemas' shapes, never catalog or storage internals.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResolvedFollowerSource")
            .field("plan_schema", &self.plan.schema())
            .field("full_schema", &self.full_schema)
            .finish()
    }
}

/// Projects one authenticated full schema by a signed ordered closure.
///
/// This is the single derivation of a follower's leaf schema. Both the resolver
/// (before its own source IO) and [`PhysicalPlanFollower::decode`] (after every
/// scan id resolves) call it, so the plan a follower publishes and the schema
/// decode requires of it can never be derived two different ways.
///
/// # Errors
///
/// Returns a redacted message when a signed name is absent from the
/// authenticated schema or names it ambiguously. None is repaired: silently deduplicating or
/// reordering a signed assignment would read something other than what the
/// leader signed.
pub(super) fn signed_closure_schema(
    full_schema: &arrow::datatypes::Schema,
    assignment: &FollowerScanAssignment,
) -> Result<SchemaRef, String> {
    super::exec::select_schema_by_name(full_schema, &assignment.required_columns)
        .map(|(schema, _)| schema)
        .map_err(|_| {
            "assignment closure does not resolve against the authenticated schema".to_owned()
        })
}

/// Parses one placeholder's read requirements against its signed closure,
/// returning them with the schema the follower's leaf exposes: the closure
/// when the payload carries none, else the outputs' schema.
///
/// This is the single derivation of what a Scribe leaf evaluates. The
/// resolver calls it before tail IO and [`PhysicalPlanFollower::decode`]
/// after every scan id resolves. Expressions are parsed only against the
/// closure derived from the authenticated schema, never a schema the request
/// supplies, and every column any filter or output references, however
/// deeply nested, must name the closure field at its ordinal, so a filter or
/// output reaching anything else is refused before any source opens, even
/// one an empty source would never evaluate.
///
/// # Errors
///
/// Returns a redacted message when an expression references a column outside
/// the closure, the filter's type cannot be derived or is not Boolean, an
/// output does not plan over the closure, or output names and expressions
/// are not index-aligned.
pub(super) fn signed_requirements(
    closure: &SchemaRef,
    payload: &RemoteScanPayload,
    context: &TaskContext,
) -> Result<(Option<ReadRequirements>, SchemaRef), String> {
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
    let refused = || "scan requirements do not plan over the signed closure".to_owned();
    let parse = |expr| {
        let expr = datafusion_proto::physical_plan::from_proto::parse_physical_expr(
            expr,
            context,
            closure,
            &OraclePhysicalExtensionCodec::encoder(),
        )
        .map_err(|_| refused())?;
        let closed = datafusion::physical_expr::utils::collect_columns(&expr)
            .iter()
            .all(|column| {
                closure
                    .fields()
                    .get(column.index())
                    .is_some_and(|field| field.name() == column.name())
            });
        if closed { Ok(expr) } else { Err(refused()) }
    };
    let filter = payload.filter.as_ref().map(parse).transpose()?;
    if filter
        .as_ref()
        .map(|filter| filter.data_type(closure))
        .transpose()
        .map_err(|_| refused())?
        .is_some_and(|data_type| data_type != arrow::datatypes::DataType::Boolean)
    {
        return Err(refused());
    }
    let outputs = match &payload.outputs {
        None if filter.is_none() => return Ok((None, Arc::clone(closure))),
        None => {
            ProjectionExprs::from_indices(&(0..closure.fields().len()).collect::<Vec<_>>(), closure)
        }
        Some(outputs) if outputs.exprs.len() == outputs.names.len() => ProjectionExprs::new(
            outputs
                .exprs
                .iter()
                .zip(&outputs.names)
                .map(|(expr, name)| Ok(ProjectionExpr::new(parse(expr)?, name.clone())))
                .collect::<Result<Vec<_>, String>>()?,
        ),
        Some(_) => return Err(refused()),
    };
    let schema = Arc::new(outputs.project_schema(closure).map_err(|_| refused())?);
    Ok((Some(ReadRequirements { filter, outputs }), schema))
}

/// Async boundary that constructs one authenticated role-local scan provider.
#[async_trait]
pub trait FollowerSourceResolver: Send + Sync {
    /// Resolves exactly one validated assignment for the signed target role
    /// and the authenticated query it belongs to.
    ///
    /// `payload` is this assignment's signed placeholder: its exact filter
    /// and ordered outputs over the closure, which [`signed_requirements`]
    /// parses.
    ///
    /// The returned plan must expose exactly the schema
    /// [`signed_requirements`] derives, and the
    /// returned `full_schema` must be the authenticated schema that closure was
    /// projected out of; `decode` revalidates both. Cancellation may discard a
    /// locally acquired provider; no provider is published to decode until this
    /// future returns successfully. Callers may retry only by restarting the
    /// complete authenticated follower request.
    ///
    /// # Errors
    /// Returns a redacted [`FollowerResolutionError`] when catalog, storage, or
    /// Scribe snapshot IO fails, classed by its known cause.
    async fn resolve(
        &self,
        target_role: ClusterRole,
        query_id: uuid::Uuid,
        assignment: &FollowerScanAssignment,
        payload: &RemoteScanPayload,
        session: &SessionState,
    ) -> Result<ResolvedFollowerSource, FollowerResolutionError>;
}

#[async_trait]
impl<T> FollowerSourceResolver for Arc<T>
where
    T: FollowerSourceResolver + ?Sized,
{
    /// Delegates to the one injected process resolver allocation.
    ///
    /// Adds no state, retry, or cancellation behavior of its own: dropping
    /// this future drops the inner resolution under that resolver's contract.
    ///
    /// # Errors
    /// Returns the inner resolver's [`FollowerResolutionError`] unchanged.
    async fn resolve(
        &self,
        target_role: ClusterRole,
        query_id: uuid::Uuid,
        assignment: &FollowerScanAssignment,
        payload: &RemoteScanPayload,
        session: &SessionState,
    ) -> Result<ResolvedFollowerSource, FollowerResolutionError> {
        self.as_ref()
            .resolve(target_role, query_id, assignment, payload, session)
            .await
    }
}

/// Creates one request-local session and task context under `execution`.
///
/// Every follower session — leader-local Oracle, remote Oracle peer, or Scribe
/// hot-tail peer — runs under the execution its own admission issued, never a
/// value the requesting peer supplied, so it opens the dispatched files with
/// the same shape and Parquet read options the leader's session uses.
fn request_session(
    execution: &crate::resources::OracleExecution,
) -> (SessionState, Arc<TaskContext>) {
    crate::oracle::session::OracleSessionTemplate::shared()
        .grant_session(execution, datafusion::prelude::SessionConfig::new())
}

/// Refuses a follower fragment that was assigned nothing to scan.
///
/// Each assigned Scribe cut is one openable scan target; a fragment with none should never have been
/// dispatched.
///
/// # Errors
///
/// Returns [`PhysicalPlanFollowerError::Preflight`] when the assignments carry
/// no scannable work at all, which is a contract failure rather than an empty
/// result.
fn require_scannable_work(
    assignments: &[FollowerScanAssignment],
) -> Result<(), PhysicalPlanFollowerError> {
    if !assignments
        .iter()
        .any(|assignment| assignment.scribe_provider_cut.is_some())
    {
        return Err(PhysicalPlanFollowerError::Preflight(
            "dispatched fragment carries no scannable work".to_owned(),
        ));
    }
    Ok(())
}

/// Validated IO-free request projection passed into provider resolution.
#[derive(Debug)]
struct PreflightRequest {
    /// Assignments keyed by exact encoded scan identity.
    assignments: HashMap<String, FollowerScanAssignment>,
    /// Each scan's encoded placeholder, keyed by its scan identity.
    payloads: HashMap<String, RemoteScanPayload>,
}

/// Checked peer-context and local-incarnation facts used by IO-free preflight.
#[derive(Debug, Clone)]
pub struct AuthenticatedFollowerContext<'a> {
    /// Tenant recovered only from checked context claims.
    pub tenant_id: DataTenantId,
    /// Exact table binding recovered from checked context claims.
    pub table_binding: &'a TenantTableBinding,
    /// Exact grant this receiver holds for the query on its leader's stream.
    pub reservation_id: &'a ReservationId,
    /// Leader incarnation recovered from checked context claims.
    pub leader_fence: OracleRoleFence,
    /// Role incarnation owned by this receiving process.
    pub local_fence: OracleRoleFence,
    /// Query recovered from checked context claims; a Scribe follower reads
    /// only captures retained for it.
    pub query_id: uuid::Uuid,
}

/// Builds the leaf for an assignment that names no files at all.
///
/// A signed closure can legitimately select nothing once the leader has pruned
/// it, and that is a correct empty result rather than an error: the follower
/// still returns a plan at the closure schema so the union above it sees the
/// same columns every other fragment produces. A Scribe follower uses it for a
/// sibling Scribe's placeholder, which this node must not read.
///
/// # Errors
/// Returns a scrubbed message when the empty in-memory source cannot be built.
fn empty_assignment_leaf(
    required_schema: &SchemaRef,
    full_schema: SchemaRef,
) -> Result<ResolvedFollowerSource, FollowerResolutionError> {
    let batch = arrow::record_batch::RecordBatch::new_empty(Arc::clone(required_schema));
    MemorySourceConfig::try_new_exec(&[vec![batch]], Arc::clone(required_schema), None)
        .map(|plan| ResolvedFollowerSource {
            plan: plan as Arc<dyn ExecutionPlan>,
            full_schema,
        })
        .map_err(|_| {
            FollowerResolutionError::Fault("authenticated empty provider failed".to_owned())
        })
}

/// Authenticated Scribe resolver backed by the unchanged pod-local live-tail service.
#[async_trait]
trait LiveTailSource: Send + Sync + std::fmt::Debug {
    /// Returns the exact stream incarnation served by this source.
    fn stream(&self) -> StreamIdentity;

    /// Opens one partition range of the retained capture the request names.
    ///
    /// It never takes a fresh capture: a capture that is gone fails the read.
    /// Cancellation before the open returns exposes no producer.
    ///
    /// # Errors
    /// Returns a redacted [`FollowerResolutionError`] when Scribe rejects or
    /// cannot open the read.
    async fn open(
        &self,
        request: FetchLiveTailRequest,
    ) -> Result<LiveTailBatches, FollowerResolutionError>;
}

#[async_trait]
impl LiveTailSource for FetchLiveTailService {
    /// Returns the unchanged service's local stream identity.
    fn stream(&self) -> StreamIdentity {
        FetchLiveTailService::stream(self)
    }

    /// Delegates exactly once to the Scribe retained-capture open.
    ///
    /// # Errors
    /// Returns [`FollowerResolutionError::SourceLoss`] when the request names
    /// another stream incarnation and [`FollowerResolutionError::Fault`] for
    /// every other open failure.
    async fn open(
        &self,
        request: FetchLiveTailRequest,
    ) -> Result<LiveTailBatches, FollowerResolutionError> {
        self.open_capture(&request)
            .map_err(|error| live_open_error(&error))
    }
}

/// Classes one Scribe live-read open failure for the fragment's dispatch.
///
/// A request for another stream incarnation means the assigned source is gone;
/// every other open failure is a fault. The Scribe detail is redacted.
fn live_open_error(error: &ScribeError) -> FollowerResolutionError {
    match error {
        ScribeError::StreamMismatch { .. } => {
            FollowerResolutionError::SourceLoss("Scribe stream incarnation changed".to_owned())
        }
        _ => FollowerResolutionError::Fault("Scribe live-tail snapshot failed".to_owned()),
    }
}

/// Role-local resolver that snapshots the authenticated Scribe stream exactly once.
///
/// It turns the opened live read into one `DataFusion` leaf: the memtable cut
/// as an in-memory source and the unserved staged runs through Oracle's own
/// hot-Parquet scan, the memtable split across the session's target
/// partitions and the staged runs by `DataFusion`'s Parquet scan, both filtered by
/// the signed closure.
pub struct ScribeTailResolver<T = FetchLiveTailService> {
    /// Existing Scribe snapshot service; this owner calls it once per assignment.
    tail: Arc<T>,
    /// Closed source for the authenticated role-local table schema.
    schema_source: ScribeSchemaSource,
    /// The pod's Oracle partition sizing, the one the leader sized the query
    /// with; memtable batches are dealt by it.
    partitioning: crate::resources::partitioning::OraclePartitioning,
    /// Shared, pool-governed cross-query decode buffer depot plumbed into
    /// staged Vortex scans.
    decode_depot: Option<crate::resources::DecodeBufferDepot>,
}

/// Closed Scribe schema source separating production catalog IO from unit fixtures.
enum ScribeSchemaSource {
    /// Shared tenant-qualified production catalog, and the last schema it
    /// returned for each tenant's table.
    ///
    /// A cached schema is used only while its fingerprint equals the one the
    /// signed assignment carries, so a schema change reloads from the
    /// catalog. Without it every hot query paid a registration read and an
    /// Iceberg metadata load just to rebuild an unchanged schema.
    // ponytail: one entry per tenant table ever queried, never evicted; bound
    // it if registrations churn.
    Catalog {
        /// Shared tenant-qualified production catalog.
        catalog: Arc<BifrostCatalog>,
        /// Last catalog schema of each tenant's table.
        schemas: std::sync::RwLock<HashMap<(DataTenantId, TableRef), SchemaRef>>,
    },
    /// Focused unit-test schema with no external catalog.
    #[cfg(test)]
    Fixed(arrow::datatypes::SchemaRef),
}

impl<T> std::fmt::Debug for ScribeTailResolver<T> {
    /// Redacts the injected tail and catalog dependencies.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ScribeTailResolver").finish()
    }
}

impl ScribeTailResolver<FetchLiveTailService> {
    /// Creates a Scribe resolver from the local tail capability, shared
    /// catalog, and the pod's Oracle partition sizing.
    #[must_use]
    pub fn new(
        tail: Arc<FetchLiveTailService>,
        catalog: Arc<BifrostCatalog>,
        partitioning: crate::resources::partitioning::OraclePartitioning,
    ) -> Self {
        Self {
            tail,
            schema_source: ScribeSchemaSource::Catalog {
                catalog,
                schemas: std::sync::RwLock::default(),
            },
            partitioning,
            decode_depot: None,
        }
    }

    /// Attaches the pod's shared, pool-governed cross-query
    /// [`crate::resources::DecodeBufferDepot`] for staged Vortex scans.
    #[must_use]
    pub fn with_decode_depot(mut self, decode_depot: crate::resources::DecodeBufferDepot) -> Self {
        self.decode_depot = Some(decode_depot);
        self
    }
}

#[cfg(test)]
impl<T> ScribeTailResolver<T> {
    /// Creates one catalog-free resolver for focused role-local provider tests.
    pub(crate) fn with_schema(tail: Arc<T>, schema: SchemaRef) -> Self {
        Self {
            tail,
            schema_source: ScribeSchemaSource::Fixed(schema),
            partitioning: crate::resources::partitioning::OraclePartitioning::new(
                4,
                crate::resources::partitioning::ORACLE_PARTITION_SCAN_BYTES,
            ),
            decode_depot: None,
        }
    }
}

impl<T> ScribeTailResolver<T> {
    /// Builds the Scribe follower's leaf over one opened live read.
    ///
    /// Memtable batches arrive retained, not evaluated: each is filtered and
    /// evaluated to `output_schema`, the schema [`signed_requirements`]
    /// derives (the requirements' outputs when `requirements` is present,
    /// else the signed closure), only when its partition's stream pulls it.
    /// They are dealt round-robin across the partitions their bytes earn, at
    /// most the session's target partitions (see
    /// [`crate::resources::partitioning::OraclePartitioning::scan_partitions`]), of one
    /// memtable source. Each batch carries the statistics the live read
    /// projected onto its outputs, inexact when its filter may drop a row, so
    /// the query's pushed predicate drops batches it cannot match, and the
    /// kept batches are dealt again over the partitions their own bytes earn.
    /// The staged runs are read by [`staged_scan`] at `required_schema`, the
    /// closure, with the same filter and outputs pushed into their Parquet
    /// scan, so every leaf exposes `output_schema` and each run decodes only
    /// the leaves its own layout needs. They get the row-group and page
    /// pruning every Oracle hot read gets, with no footer caching because a
    /// staged run is rewritable; the scan's files hold the staged lease until
    /// the plan drops. A read with neither
    /// rows nor runs is an in-memory source of empty partitions at
    /// `output_schema`.
    ///
    /// # Errors
    /// Returns [`FollowerResolutionError::Fault`] when a staged run's size
    /// cannot be read or its
    /// path is not UTF-8, or a plan node cannot be built.
    async fn live_leaf(
        &self,
        read: LiveTailBatches,
        required_schema: &SchemaRef,
        requirements: Option<&ReadRequirements>,
        output_schema: &SchemaRef,
        assignment: &FollowerScanAssignment,
        session: &SessionState,
    ) -> Result<Arc<dyn ExecutionPlan>, FollowerResolutionError> {
        let fault = |detail: &str| FollowerResolutionError::Fault(detail.to_owned());
        let (rows, charges, runs, lease) = read.into_parts();
        let mut leaves: Vec<Arc<dyn ExecutionPlan>> = Vec::with_capacity(2);
        if !rows.is_empty() || runs.is_empty() {
            // Retained, not evaluated: each batch is filtered, projected,
            // and cast to the closure only when its partition's stream pulls
            // it. Dealt over the partitions the recorded bytes earn; pushdown
            // re-deals whatever the query's predicate keeps.
            let retained = rows
                .into_iter()
                .map(|batch| {
                    let statistics = Arc::clone(batch.statistics());
                    (
                        super::memtable_source::MemtableRows::Captured(batch),
                        statistics,
                    )
                })
                .collect();
            let source = super::memtable_source::MemtableSource::try_new(
                retained,
                Arc::new(charges),
                self.partitioning,
                session.config().target_partitions(),
                Arc::clone(output_schema),
            )
            .map_err(|_| fault("Scribe memtable source construction failed"))?;
            leaves.push(Arc::new(DataSourceExec::new(Arc::new(source))));
        }
        if !runs.is_empty() {
            let mut files = Vec::with_capacity(runs.len());
            for run in runs {
                let size = tokio::fs::metadata(&run)
                    .await
                    .map_err(|_| fault("Scribe staged run is unreadable"))?
                    .len();
                let location = run
                    .into_os_string()
                    .into_string()
                    .map_err(|_| fault("Scribe staged run path is not UTF-8"))?;
                files.push(super::exec::HotFileSource {
                    size_bytes: usize::try_from(size)
                        .map_err(|_| fault("Scribe staged run size does not fit"))?,
                    row_count: None,
                    location,
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                });
            }
            let staged = staged_scan(
                files,
                lease,
                self.decode_depot.clone(),
                assignment.binding.tenant_id,
                required_schema,
                requirements,
                session.config().options(),
            )
            .map_err(|_| fault("Scribe staged scan construction failed"))?;
            leaves.push(staged);
        }
        match leaves.len() {
            1 => Ok(leaves.remove(0)),
            _ => datafusion::physical_plan::union::UnionExec::try_new(leaves)
                .map_err(|_| fault("Scribe live source union failed")),
        }
    }
}

/// Builds a Scribe follower's staged leaf: the shared hot Vortex scan of
/// `files` at the signed closure `required_schema`, evaluated to the
/// requirements' outputs when `requirements` is present.
///
/// The files are read through [`super::vortex_scan::vortex_source`] as
/// [`super::exec::HotObjects::Staged`], so they share the published files'
/// per-file planning and seal tenant proof yet are never cached, and each
/// file holds `lease` until the plan drops. The requirements' filter and
/// outputs are placed above the scan as `DataFusion`'s own operators and
/// pushed into it, so each staged file decodes only the leaves its own
/// layout needs.
///
/// # Errors
///
/// Returns the `DataFusion` error raised when the scan or an operator above
/// it cannot be built.
pub(super) fn staged_scan(
    files: Vec<super::exec::HotFileSource>,
    lease: Option<Arc<crate::scribe::hot_source::StagedSourceLease>>,
    decode_depot: Option<crate::resources::DecodeBufferDepot>,
    tenant: DataTenantId,
    required_schema: &SchemaRef,
    requirements: Option<&ReadRequirements>,
    options: &Arc<datafusion::config::ConfigOptions>,
) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
    // Allow intra-file partitioning when a single staged run exceeds the
    // per-partition scan byte threshold; otherwise keep one partition per run.
    let runs = files.len();
    let single_large_run = runs == 1
        && u64::try_from(files[0].size_bytes).unwrap_or(0)
            > crate::resources::partitioning::ORACLE_PARTITION_SCAN_BYTES;
    let max_partitions = if single_large_run { None } else { Some(runs) };
    let effective_partitions = max_partitions
        .map_or(options.execution.target_partitions, |cap| {
            cap.min(options.execution.target_partitions)
        })
        .max(1);
    let scan_concurrency = Some(super::exec::vortex_scan_concurrency(
        &files,
        effective_partitions,
        options.optimizer.repartition_file_min_size,
    ));
    let objects = super::exec::HotObjects::Staged {
        lease: lease.map(|lease| lease as Arc<dyn std::any::Any + Send + Sync>),
        decode_depot,
    };
    let mut staged = super::exec::hot_file_scan(
        super::vortex_scan::vortex_source_with_options(
            &objects,
            tenant,
            required_schema,
            false,
            scan_concurrency,
        ),
        files,
        &objects,
        required_schema,
        None,
        options,
        max_partitions,
    )?;
    if let Some(requirements) = requirements {
        if let Some(filter) = &requirements.filter {
            staged = Arc::new(datafusion::physical_plan::filter::FilterExec::try_new(
                Arc::clone(filter),
                staged,
            )?);
        }
        staged = Arc::new(
            datafusion::physical_plan::projection::ProjectionExec::try_new(
                requirements.outputs.iter().cloned(),
                staged,
            )?,
        );
    }
    // The order an Oracle session runs them in: the filter first, so the
    // projection then merges into the scan the filter left.
    let staged = FilterPushdown::new().optimize(staged, options)?;
    datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
        .optimize(staged, options)
}

/// One follower fragment execution: its output stream and its scan evidence.
///
/// The two are returned together because the scan metric sets must be captured
/// from the physical plan before execution consumes it, yet can only be read
/// for a total after the stream has drained. Pairing them makes it impossible
/// for a caller to take the stream and silently lose the evidence.
pub struct FollowerExecution {
    /// Ordered record batches this fragment produces.
    stream: SendableRecordBatchStream,
    /// Scan metric sets pinned before execution began.
    scan_stats: FollowerScanEvidence,
}

impl FollowerExecution {
    /// Splits this execution into its output stream and deferred scan evidence.
    ///
    /// The caller drains the stream, then finalizes the evidence; the split
    /// exists because those two steps happen in different scopes.
    #[must_use]
    pub fn split(self) -> (SendableRecordBatchStream, FollowerScanEvidence) {
        (self.stream, self.scan_stats)
    }
}

/// Scan metric sets pinned from one follower plan, read after its stream drains.
///
/// `DataFusion` populates scan metrics during execution, so this owner exists to
/// make the ordering explicit: it is created before execution and consumed only
/// once the stream is finished.
pub struct FollowerScanEvidence(super::exec::OracleQueryScanStats);

impl FollowerScanEvidence {
    /// Reads the pinned metric sets into the wire-shaped follower totals.
    ///
    /// Call this only after the paired stream has drained. Finalizing earlier
    /// reports a partial scan, and reports no bytes at all for sources whose
    /// counters are written on their final poll.
    #[must_use]
    pub fn finalize(mut self) -> wyrd_spec::vala::api::WorkerScanStats {
        self.0.finalize();
        wyrd_spec::vala::api::WorkerScanStats {
            bytes_scanned: self.0.physical_bytes_scanned,
            files_scanned: self.0.files_scanned,
            partitions_scanned: self.0.partitions_scanned,
            row_groups_scanned: self.0.pruning.row_groups_scanned,
            row_groups_pruned: self.0.pruning.row_groups_pruned,
            row_groups_pruned_bloom: self.0.pruning.row_groups_pruned_bloom,
            rows_pruned_page_index: self.0.pruning.rows_pruned_page_index,
        }
    }
}

impl<T> ScribeTailResolver<T> {
    /// Resolves and authenticates the full table schema against the signed
    /// assignment fingerprint, refreshing the resolver's schema cache on miss.
    ///
    /// # Errors
    ///
    /// Returns a redacted resolution error when the binding is invalid, catalog
    /// lookup fails, or the resolved schema fingerprint differs from the
    /// authenticated assignment.
    async fn resolve_authenticated_schema(
        &self,
        assignment: &FollowerScanAssignment,
    ) -> Result<SchemaRef, FollowerResolutionError> {
        let full_schema = match &self.schema_source {
            ScribeSchemaSource::Catalog { catalog, schemas } => {
                let key = (
                    assignment.binding.tenant_id,
                    assignment_table(&assignment.binding)?,
                );
                let cached = schemas
                    .read()
                    .ok()
                    .and_then(|schemas| schemas.get(&key).cloned())
                    .filter(|schema| {
                        super::assignment_schema_fingerprint(schema.as_ref())
                            == assignment.schema_fingerprint
                    });
                if let Some(schema) = cached {
                    schema
                } else {
                    let schema = catalog
                        .assignment_schema(&key.1, key.0)
                        .await
                        .map_err(|_| "authenticated Scribe schema resolution failed".to_owned())?;
                    if let Ok(mut schemas) = schemas.write() {
                        schemas.insert(key, Arc::clone(&schema));
                    }
                    schema
                }
            }
            #[cfg(test)]
            ScribeSchemaSource::Fixed(schema) => Arc::clone(schema),
        };
        // Both checks run before the live-tail snapshot, not only in `decode`
        // after it: a mismatched assignment must never reach the tail source.
        if super::assignment_schema_fingerprint(full_schema.as_ref())
            != assignment.schema_fingerprint
        {
            return Err(FollowerResolutionError::Fault(
                "resolved provider schema fingerprint differs from assignment".to_owned(),
            ));
        }
        Ok(full_schema)
    }
}

#[async_trait]
impl<T> FollowerSourceResolver for ScribeTailResolver<T>
where
    T: LiveTailSource,
{
    /// Fetches one ordered active-plus-unretired-immutable cohort and builds its provider.
    ///
    /// The single bounded snapshot is observed as one `remote`-locality
    /// live-tail page so a distributed query, whose leader never drains a local
    /// fence, still reports the live-tail page families an operator reads.
    ///
    /// The table schema comes from the resolver's cache when its fingerprint
    /// equals the assignment's, and from the catalog otherwise, which then
    /// refreshes the cache.
    ///
    /// Cancellation before the single snapshot returns exposes no batches or
    /// provider. Cancellation during provider construction drops the complete
    /// local cohort. A retry begins again from the authenticated assignment.
    ///
    /// # Errors
    /// Returns a redacted resolution error for role/binding/range conversion, a
    /// schema fingerprint that differs from the assignment, a closure that does
    /// not resolve against the authenticated schema, live-tail snapshot, or
    /// leaf construction failure (see [`Self::live_leaf`]).
    async fn resolve(
        &self,
        target_role: ClusterRole,
        query_id: uuid::Uuid,
        assignment: &FollowerScanAssignment,
        payload: &RemoteScanPayload,
        session: &SessionState,
    ) -> Result<ResolvedFollowerSource, FollowerResolutionError> {
        if target_role != ClusterRole::Scribe {
            return Err(FollowerResolutionError::Fault(
                "Scribe resolver received a non-Scribe assignment".to_owned(),
            ));
        }
        let cut = assignment
            .scribe_provider_cut
            .as_ref()
            .ok_or_else(|| "Scribe assignment is missing its provider cut".to_owned())?;
        let stream = self.tail.stream();
        if u64::try_from(stream.writer_epoch.as_i64()).ok() != Some(cut.writer_epoch) {
            return Err(FollowerResolutionError::SourceLoss(
                "Scribe writer epoch differs from the authenticated cut".to_owned(),
            ));
        }
        let binding = crate::catalog::TenantTableBinding::resolve((
            assignment.binding.tenant_id,
            assignment_table(&assignment.binding)?,
        ))
        .map_err(|_| "Scribe tenant/table binding is invalid".to_owned())?;
        let full_schema = self.resolve_authenticated_schema(assignment).await?;
        let required_schema = signed_closure_schema(full_schema.as_ref(), assignment)?;
        let (requirements, output_schema) =
            signed_requirements(&required_schema, payload, &session.task_ctx())?;
        let table_name = format!(
            "{}.{}",
            assignment.binding.namespace, assignment.binding.table
        );
        let local_scan_id = super::scribe_follower_scan_id(
            &table_name,
            wyrd_spec::vala::api::NodeId::new(stream.node_id.as_uuid()),
            cut.writer_epoch,
        );
        if assignment.scan_id != local_scan_id {
            return empty_assignment_leaf(&output_schema, full_schema);
        }
        let start_partition = TimePartition::from_wire(cut.start_partition);
        let end_partition = TimePartition::from_wire(cut.end_partition);
        // The signed filter also prunes captured batches by their bounds.
        let pruning = requirements
            .as_ref()
            .and_then(|requirements| requirements.filter.clone())
            .and_then(|predicate| {
                crate::scan_sizing::BatchPruning::try_new(&required_schema, predicate)
            });
        let read = self
            .tail
            .open(FetchLiveTailRequest {
                binding,
                target_stream: stream,
                query_id,
                capture_id: cut.capture_id,
                start_partition,
                end_partition,
                // The signed closure's fields, in order. Scribe projects the
                // memtable to exactly these fields, resolved by field id, so
                // the wide columns are never materialized; the requirements
                // are planned over the same closure and evaluated on each
                // generation's own layout.
                required_fields: required_schema.fields().clone(),
                pruning,
                requirements: requirements.clone(),
                memory: Arc::clone(&session.runtime_env().memory_pool),
            })
            .await?;
        let plan = self
            .live_leaf(
                read,
                &required_schema,
                requirements.as_ref(),
                &output_schema,
                assignment,
                session,
            )
            .await?;
        Ok(ResolvedFollowerSource { plan, full_schema })
    }
}

/// Parses one exact domain table binding into the catalog's closed namespace type.
///
/// A wire binding may carry its namespace with or without the `bifrost.` root, so
/// the name is normalized through the shared canonicalizer rather than parsed
/// as-is — one spelling of it names nothing the closed namespace set contains.
///
/// # Errors
/// Returns an error when the namespace/table pair is not a canonical Wyrd FQN.
fn assignment_table(binding: &TenantTableBinding) -> Result<TableRef, String> {
    TableRef::parse_fqn(&crate::namespaces::canonical_table_name(
        &binding.namespace,
        &binding.table,
    ))
    .ok_or_else(|| "assignment table binding is not canonical".to_owned())
}

/// Concrete owner of preflight, provider resolution, and `DataFusion` decode.
pub struct PhysicalPlanFollower<R> {
    /// Authenticated role-local provider constructor.
    resolver: R,
    /// Maximum accepted protobuf size.
    maximum_plan_bytes: usize,
    /// Observable lifecycle-boundary effects used to prove fail-closed ordering.
    effects: FollowerEffects,
}

impl<R> std::fmt::Debug for PhysicalPlanFollower<R>
where
    R: std::fmt::Debug,
{
    /// Renders the resolver and follower policy.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PhysicalPlanFollower")
            .field("resolver", &self.resolver)
            .field("maximum_plan_bytes", &self.maximum_plan_bytes)
            .field("effects", &self.effects)
            .finish()
    }
}

/// Observable counts for the follower's effect-bearing lifecycle boundaries.
#[derive(Debug, Default)]
struct FollowerEffects {
    /// Common-plan placeholder visits performed before and after source resolution.
    preflight: AtomicUsize,
    /// Provider resolution attempts begun after successful preflight.
    resolver: AtomicUsize,
    /// Native physical decode attempts begun after complete resolution.
    decode: AtomicUsize,
    /// Physical execution attempts begun after successful decode.
    execution: AtomicUsize,
    /// Output streams successfully constructed for the caller.
    output: AtomicUsize,
}

impl<R> PhysicalPlanFollower<R>
where
    R: FollowerSourceResolver,
{
    /// Creates a follower with the production private plan bound.
    #[must_use]
    pub fn new(resolver: R) -> Self {
        Self {
            resolver,
            maximum_plan_bytes: DEFAULT_MAX_PHYSICAL_PLAN_BYTES,
            effects: FollowerEffects {
                preflight: AtomicUsize::new(0),
                resolver: AtomicUsize::new(0),
                decode: AtomicUsize::new(0),
                execution: AtomicUsize::new(0),
                output: AtomicUsize::new(0),
            },
        }
    }

    /// Preflights, resolves, then synchronously decodes one authenticated plan.
    ///
    /// No resolver call occurs until the complete wire shape, role constraints,
    /// extension set, and assignment set validate. Cancellation while resolving
    /// drops already-built providers and does not begin `DataFusion` decode.
    /// Cancellation during later resolution likewise drops all partial provider
    /// progress. Retry restarts preflight and every provider resolution.
    ///
    /// # Errors
    /// Returns [`PhysicalPlanFollowerError::Preflight`] when preflight fails,
    /// and other [`PhysicalPlanFollowerError`] variants for provider
    /// resolution or post-resolution native `DataFusion` decode failure.
    pub async fn decode(
        &self,
        request: &ExecuteFragmentRequest,
        authenticated: AuthenticatedFollowerContext<'_>,
        session: &SessionState,
        context: &TaskContext,
    ) -> Result<Arc<dyn ExecutionPlan>, PhysicalPlanFollowerError> {
        let PreflightRequest {
            assignments,
            payloads,
        } = self.preflight(request, &authenticated)?;
        let mut providers = HashMap::with_capacity(assignments.len());
        for (scan_id, assignment) in assignments {
            let payload = &payloads[&scan_id];
            self.effects.resolver.fetch_add(1, Ordering::SeqCst);
            let resolved = self
                .resolver
                .resolve(
                    request.target_fence.role,
                    authenticated.query_id,
                    &assignment,
                    payload,
                    session,
                )
                .await
                .map_err(PhysicalPlanFollowerError::Resolution)?;
            // Two distinct schemas, checked in order. The fingerprint identifies
            // the table's complete canonical schema, so it is checked against
            // `full_schema`; the leaf the plan will actually read from must then
            // expose exactly the closure derived from that same schema and the
            // signed names. Checking only the fingerprint would admit a leaf of
            // any width, and deriving the closure from the leaf's own schema
            // would make the check circular.
            let actual = super::assignment_schema_fingerprint(resolved.full_schema.as_ref());
            if actual != assignment.schema_fingerprint {
                return Err(PhysicalPlanFollowerError::Resolution(
                    FollowerResolutionError::Fault(
                        "resolved provider schema fingerprint differs from assignment".to_owned(),
                    ),
                ));
            }
            let (_, expected) = signed_closure_schema(resolved.full_schema.as_ref(), &assignment)
                .and_then(|closure| signed_requirements(&closure, payload, context))
                .map_err(|detail| PhysicalPlanFollowerError::Resolution(detail.into()))?;
            if resolved.plan.schema() != expected {
                return Err(PhysicalPlanFollowerError::Resolution(
                    FollowerResolutionError::Fault(
                        "resolved provider schema differs from the signed scan outputs".to_owned(),
                    ),
                ));
            }
            providers.insert(scan_id, resolved.plan);
        }
        // Re-read the immutable common plan after every source-resolution await.
        // This closes the same fail-closed boundary as the initial preflight:
        // source construction cannot make a missing or malformed placeholder
        // eligible for union/substitution or output.
        self.preflight(request, &authenticated)?;
        let codec = OraclePhysicalExtensionCodec::decoder(providers);
        self.effects.decode.fetch_add(1, Ordering::SeqCst);
        let plan = physical_plan_from_bytes_with_extension_codec(
            &request.physical_plan_bytes,
            context,
            &codec,
        )
        .map_err(|error| PhysicalPlanFollowerError::PostResolutionDecode(error.to_string()))?;
        codec
            .require_complete_consumption()
            .map_err(|error| PhysicalPlanFollowerError::PostResolutionDecode(error.to_string()))?;
        let plan = super::fused::fuse_vortex_plans(plan);
        Ok(plan)
    }

    /// Preflights, resolves, synchronously decodes, and creates one output stream.
    /// Cancellation before stream construction exposes no output. After this
    /// method returns, stream polling and partial output are owned by the caller;
    /// retry requires a fresh authenticated request and cannot resume that stream.
    ///
    /// # Errors
    /// Returns a lifecycle error before output when preflight, resolution, decode,
    /// provider consumption, or physical execution fails.
    pub async fn execute(
        &self,
        request: &ExecuteFragmentRequest,
        authenticated: AuthenticatedFollowerContext<'_>,
        execution: &crate::resources::OracleExecution,
    ) -> Result<FollowerExecution, PhysicalPlanFollowerError> {
        require_scannable_work(&request.assignments)?;
        let (session, context) = request_session(execution);
        let plan = self
            .decode(request, authenticated, &session, &context)
            .await?;
        self.effects.execution.fetch_add(1, Ordering::SeqCst);
        // Snapshot the scan metric sets before execution
        // consumes the plan. They return to the leader in this live
        // fragment's footer; published scans report through
        // `record_distributed_scan_metrics` instead.
        let scan_stats = super::exec::OracleQueryScanStats::from_plan(plan.as_ref());
        let stream = execute_stream(plan, context)
            .map_err(|error| PhysicalPlanFollowerError::Execution(error.to_string()))?;
        #[cfg(feature = "test-support")]
        let stream = if request.target_fence.role == ClusterRole::Scribe {
            crate::scribe::tail_rpc::observe_live_production_for_test(stream)
        } else {
            stream
        };
        self.effects.output.fetch_add(1, Ordering::SeqCst);
        Ok(FollowerExecution {
            stream,
            scan_stats: FollowerScanEvidence(scan_stats),
        })
    }

    /// Returns the directly observed resolver/decode/execution/output counts.
    #[cfg(test)]
    fn effect_counts(&self) -> (usize, usize, usize, usize) {
        (
            self.effects.resolver.load(Ordering::SeqCst),
            self.effects.decode.load(Ordering::SeqCst),
            self.effects.execution.load(Ordering::SeqCst),
            self.effects.output.load(Ordering::SeqCst),
        )
    }

    /// Returns the exact number of fail-closed common-plan placeholder visits.
    #[cfg(test)]
    fn preflight_count(&self) -> usize {
        self.effects.preflight.load(Ordering::SeqCst)
    }

    /// Validates one authenticated assignment beyond its identity and binding.
    ///
    /// Runs the checks that are about the assignment's *content* rather than
    /// its identity: the signed projection closure must be non-empty, the
    /// target must be a Scribe, and its provider cut must be present,
    /// internally valid, and pinned to `target_fence`.
    ///
    /// # Errors
    ///
    /// Returns [`PhysicalPlanFollowerError::Preflight`] naming the refused
    /// invariant. Every refusal happens before any provider resolution or
    /// object I/O.
    fn validate_assignment(
        assignment: &FollowerScanAssignment,
        target_role: ClusterRole,
        target_fence: wyrd_spec::vala::api::FencingToken,
    ) -> Result<(), PhysicalPlanFollowerError> {
        // The leader never signs an empty closure: a scan that reads no
        // column still reads the time column for its row counts.
        if assignment.required_columns.is_empty() {
            return Err(PhysicalPlanFollowerError::Preflight(
                "assignment projection closure is empty".to_owned(),
            ));
        }
        let Some(cut) = assignment
            .scribe_provider_cut
            .as_ref()
            .filter(|_| target_role == ClusterRole::Scribe)
        else {
            return Err(PhysicalPlanFollowerError::Preflight(
                "assignment is not a Scribe hot-provider cut".to_owned(),
            ));
        };
        if cut.writer_epoch != target_fence || !cut.is_valid() {
            return Err(PhysicalPlanFollowerError::Preflight(
                "invalid Scribe provider cut".to_owned(),
            ));
        }
        Ok(())
    }

    /// Performs the complete IO-free validation phase.
    ///
    /// Checks the request's wire shape and role fences against the
    /// authenticated context, decodes the plan to collect its extension
    /// placeholders, and validates every assignment's identity, binding, and
    /// content before any provider resolution or object I/O.
    ///
    /// # Errors
    /// Returns a preflight error for any malformed request, contradictory
    /// authenticated binding, unsupported plan node, or inconsistent scan set.
    fn preflight(
        &self,
        request: &ExecuteFragmentRequest,
        authenticated: &AuthenticatedFollowerContext<'_>,
    ) -> Result<PreflightRequest, PhysicalPlanFollowerError> {
        self.effects.preflight.fetch_add(1, Ordering::SeqCst);
        if request.physical_plan_bytes.is_empty()
            || request.physical_plan_bytes.len() > self.maximum_plan_bytes
            || request.plan_fingerprint.is_empty()
            || request.plan_fingerprint != physical_plan_fingerprint(&request.physical_plan_bytes)
            || request.leader_fence.role != ClusterRole::Oracle
            || request.leader_fence.fencing_token == 0
            || request.target_fence.fencing_token == 0
            || request.leader_fence != authenticated.leader_fence
            || request.target_fence != authenticated.local_fence
            || &request.reservation_id != authenticated.reservation_id
        {
            return Err(PhysicalPlanFollowerError::Preflight(
                "invalid request shape or role fence".to_owned(),
            ));
        }
        let root = PhysicalPlanNode::decode(request.physical_plan_bytes.as_slice())
            .map_err(|error| PhysicalPlanFollowerError::Preflight(error.to_string()))?;
        let mut payloads = HashMap::new();
        Self::collect_extensions(&root, &mut payloads)?;
        let mut assignments = HashMap::with_capacity(request.assignments.len());
        for assignment in &request.assignments {
            if assignment.scan_id.is_empty()
                || assignment.schema_fingerprint.is_empty()
                || assignment.binding.tenant_id == DataTenantId::SYSTEM_OWNER
                || assignment.binding.tenant_id != authenticated.tenant_id
                || assignment.binding.namespace.trim().is_empty()
                || assignment.binding.table.trim().is_empty()
                || &assignment.binding != authenticated.table_binding
                || assignments
                    .insert(assignment.scan_id.clone(), assignment.clone())
                    .is_some()
            {
                return Err(PhysicalPlanFollowerError::Preflight(
                    "invalid or duplicate assignment".to_owned(),
                ));
            }
            Self::validate_assignment(
                assignment,
                request.target_fence.role,
                request.target_fence.fencing_token,
            )?;
        }
        if payloads.len() != assignments.len()
            || payloads.iter().any(|(scan_id, payload)| {
                assignments.get(scan_id).is_none_or(|assignment| {
                    assignment.schema_fingerprint != payload.schema_fingerprint
                })
            })
        {
            return Err(PhysicalPlanFollowerError::Preflight(
                "encoded scan set differs from assignments".to_owned(),
            ));
        }
        Ok(PreflightRequest {
            assignments,
            payloads,
        })
    }

    /// Walks every child of follower-permitted native operators and leaf extensions.
    ///
    /// Each extension's payload is recorded in `payloads` by its scan identity.
    ///
    /// # Errors
    /// Returns a preflight error for missing inputs, unsupported operators,
    /// malformed extensions, or duplicate scan identities.
    fn collect_extensions(
        node: &PhysicalPlanNode,
        payloads: &mut HashMap<String, RemoteScanPayload>,
    ) -> Result<(), PhysicalPlanFollowerError> {
        let children: Vec<&PhysicalPlanNode> = match node.physical_plan_type.as_ref() {
            Some(PhysicalPlanType::Extension(extension)) => {
                let payload = OraclePhysicalExtensionCodec::preflight_extension(&extension.node)
                    .map_err(|error| PhysicalPlanFollowerError::Preflight(error.to_string()))?;
                if !extension.inputs.is_empty()
                    || payload.scan_id.is_empty()
                    || payload.schema_fingerprint.is_empty()
                    || payloads.insert(payload.scan_id.clone(), payload).is_some()
                {
                    return Err(PhysicalPlanFollowerError::Preflight(
                        "invalid or duplicate encoded scan".to_owned(),
                    ));
                }
                return Ok(());
            }
            Some(PhysicalPlanType::Projection(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::Filter(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::Aggregate(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::GlobalLimit(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::LocalLimit(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::Sort(value)) => value.input.iter().map(AsRef::as_ref).collect(),
            Some(PhysicalPlanType::SortPreservingMerge(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::CoalesceBatches(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::Merge(value)) => value.input.iter().map(AsRef::as_ref).collect(),
            Some(PhysicalPlanType::Repartition(value)) => {
                value.input.iter().map(AsRef::as_ref).collect()
            }
            Some(PhysicalPlanType::Union(value)) => value.inputs.iter().collect(),
            Some(
                PhysicalPlanType::HashJoin(_)
                | PhysicalPlanType::NestedLoopJoin(_)
                | PhysicalPlanType::CrossJoin(_),
            ) => {
                return Err(PhysicalPlanFollowerError::Preflight(
                    "joins are not supported by the distributed Oracle follower".to_owned(),
                ));
            }
            _ => {
                return Err(PhysicalPlanFollowerError::Preflight(
                    "unsupported follower physical operator".to_owned(),
                ));
            }
        };
        if children.is_empty() {
            return Err(PhysicalPlanFollowerError::Preflight(
                "native operator is missing its input".to_owned(),
            ));
        }
        for child in children {
            Self::collect_extensions(child, payloads)?;
        }
        Ok(())
    }
}

/// Runs the complete authenticated IO-free follower preflight without resolver IO.
///
/// This is the production security gate used before source-fragment decoding.
/// Provider resolution and native decode remain owned by [`PhysicalPlanFollower::decode`].
///
/// # Errors
/// Returns [`PhysicalPlanFollowerError::Preflight`] for any malformed or contradictory binding.
pub fn authenticated_preflight(
    request: &ExecuteFragmentRequest,
    authenticated: &AuthenticatedFollowerContext<'_>,
) -> Result<(), PhysicalPlanFollowerError> {
    /// Resolver that proves the public preflight entry point performs no IO.
    struct NoResolver;
    #[async_trait]
    impl FollowerSourceResolver for NoResolver {
        /// Rejects any accidental resolver call made by the IO-free gate.
        ///
        /// # Errors
        /// Always returns an invariant error because preflight must never call it.
        async fn resolve(
            &self,
            _target_role: ClusterRole,
            _query_id: uuid::Uuid,
            _assignment: &FollowerScanAssignment,
            _payload: &RemoteScanPayload,
            _session: &SessionState,
        ) -> Result<ResolvedFollowerSource, FollowerResolutionError> {
            Err(FollowerResolutionError::Fault(
                "preflight resolver must not run".to_owned(),
            ))
        }
    }
    PhysicalPlanFollower::new(NoResolver)
        .preflight(request, authenticated)
        .map(|_| ())
}

#[cfg(test)]
pub(crate) mod tests;
