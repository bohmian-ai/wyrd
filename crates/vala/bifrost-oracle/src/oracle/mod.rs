//! Local Oracle query owner and deterministic planning primitives.
//!
//! The module keeps query-floor validation, admission classification, and
//! source reconciliation in the Redux crate so later serving adapters cannot
//! bypass the engine's invariants.  IO-backed execution is intentionally
//! composed around these small owners.
#![deny(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    clippy::too_many_arguments
)]

use datafusion::prelude::SessionConfig;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arrow::datatypes::{Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};
#[cfg(test)]
use datafusion::catalog::{CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider};
use datafusion::common::ScalarValue;
#[cfg(test)]
use datafusion::common::TableReference;
use datafusion::datasource::TableProvider;
use datafusion::error::DataFusionError;
use datafusion::execution::context::SessionContext;
use datafusion::physical_plan::{ExecutionPlan, SendableRecordBatchStream, execute_stream};
use datafusion::sql::parser::{DFParser, Statement as DfStatement};
use datafusion::sql::resolve::resolve_table_references;
use datafusion::sql::sqlparser::ast::Statement as SqlStatement;
use futures_util::{Stream, StreamExt};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use vala_sql::ValaPostgres;
use wyrd_runtime::audit::AuditStage;
use wyrd_runtime::resources::Workload;
use wyrd_runtime::{DelegationStep, Permission, PermissionScope, Principal};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{
    AuditDetail, AuditEvent, AuditOutcome, AuthMethod, BifrostQueryRequest, BifrostSecurityPhase,
    BifrostSecurityViolationKind, NodeId, QueryAuditDigest, QueryBatchFrame, QueryClass,
    QueryExecutionMode, QueryId, QueryParam, QuerySchemaFrame, QuerySource, QueryStreamFrame,
    QueryTerminalFrame, QueryTerminalOutcome, SourceCompletion, SourceCompletionOutcome,
};

use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::catalog::{
    BifrostCatalog, BifrostCatalogError, PinnedSealedTable, TableRef, TableUid, TenantTableBinding,
};
use crate::cluster::{ClusterRegistry, ClusterSnapshot, RegisteredRole};
use crate::resources::OracleResources;
use crate::schema::SchemaFingerprint;
use crate::scribe::tail_rpc::TailReadError;

mod admission;
pub mod analytical;
pub mod analytical_supervisor;
pub mod analytical_transport;
pub(crate) mod bindings;
pub mod codec;
pub mod dispatcher;
#[cfg(test)]
mod distinct_riders_tests;
pub(crate) mod exec;
#[cfg(feature = "test-support")]
pub use bifrost_execution::fused;
#[cfg(not(feature = "test-support"))]
pub(crate) use bifrost_execution::fused;

/// Test-only observation of the column closure each Iceberg physical scan is
/// built with.
///
/// Re-exported here because [`exec`] is crate-private while the Oracle journeys
/// that need this evidence live outside the crate. Present only under
/// `test-support`.
#[cfg(feature = "test-support")]
pub use exec::iceberg_projection_probe;
#[cfg(feature = "test-support")]
pub use exec::{remote_partition_attempts_for_test, reset_remote_partition_attempts_for_test};
pub mod follower;
mod live;
mod memtable_source;
#[cfg(test)]
mod nested_pushdown;
#[cfg(test)]
mod ordered_limit_tests;
mod sizing;
#[cfg(feature = "test-support")]
pub use live::live_source_batches_for_test;
mod participant_cut;
pub mod peer;
pub mod planner;
#[cfg(test)]
mod preparation_cancel_tests;
mod profile;
pub use profile::{QueryProfileRecorder, register_process_rss_sampler};
#[cfg(any(test, feature = "test-support"))]
pub use profile::{
    ScopedWorkDiagnosticsGuard, ScopedWorkDiagnosticsOffGuard, enable_work_diagnostics_for_test,
    lock_work_diagnostics_off_for_test,
};

/// Walks a Vortex layout subtree looking for the first `Dict` layout node.
///
/// # Errors
///
/// Returns an error string if child layout traversal fails.
#[cfg(any(test, feature = "test-support"))]
fn find_vortex_dict_layout(
    layout: &vortex::layout::LayoutRef,
) -> Result<Option<vortex::layout::LayoutRef>, String> {
    if layout.is::<vortex::layout::layouts::dict::Dict>() {
        return Ok(Some(layout.clone()));
    }
    for child in layout.children().map_err(|e| e.to_string())? {
        if let Some(found) = find_vortex_dict_layout(&child)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Collects every `Flat` data leaf under a Vortex layout subtree, descending
/// only into the data child of `Zoned` layouts.
///
/// # Errors
///
/// Returns an error string if child layout traversal fails.
#[cfg(any(test, feature = "test-support"))]
fn collect_vortex_flat_leaves(
    layout: &vortex::layout::LayoutRef,
    flats: &mut Vec<vortex::layout::LayoutRef>,
) -> Result<(), String> {
    if layout.is::<vortex::layout::layouts::flat::Flat>() {
        flats.push(layout.clone());
        return Ok(());
    }
    let children = layout.children().map_err(|e| e.to_string())?;
    if layout.is::<vortex::layout::layouts::zoned::Zoned>() {
        if let Some(data_child) = children.first() {
            collect_vortex_flat_leaves(data_child, flats)?;
        }
        return Ok(());
    }
    for child in children {
        collect_vortex_flat_leaves(&child, flats)?;
    }
    Ok(())
}

/// Decodes one flat leaf of a front-coded UTF-8 dictionary values child and
/// appends its optional UTF-8 strings in code order to `values`.
///
/// # Errors
///
/// Returns an error string if segment reading, decompression, array
/// deserialization, front-coded UTF-8 decoding, validity masking, or UTF-8
/// validation fails.
#[cfg(any(test, feature = "test-support"))]
async fn decode_vortex_dict_flat_leaf(
    opened: &vortex::file::VortexFile,
    node: &vortex::layout::LayoutRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    values: &mut Vec<Option<String>>,
) -> Result<(), String> {
    use vortex::array::arrays::VarBinView;
    use vortex::array::serde::SerializedArray;
    use vortex::layout::layouts::dict::decode_front_coded_utf8_default;
    use vortex::layout::layouts::flat::{Flat, unwrap_flat_segment};

    let flat = node.as_::<Flat>();
    let raw_segment = opened
        .segment_source()
        .request(flat.segment_id())
        .await
        .map_err(|e| format!("read dict values segment: {e}"))?;
    let layer1_segment = if let Some(raw_len) = flat.zstd_uncompressed_len() {
        unwrap_flat_segment(raw_segment, raw_len, opened.session())
            .map_err(|e| format!("unwrap zstd dict values segment: {e}"))?
    } else {
        raw_segment
    };
    let parts = if let Some(array_tree) = flat.array_tree().cloned() {
        SerializedArray::from_flatbuffer_and_segment(array_tree, layer1_segment)
            .map_err(|e| format!("parse flatbuffer dict values: {e}"))?
    } else {
        SerializedArray::try_from(layer1_segment)
            .map_err(|e| format!("parse serialized dict values: {e}"))?
    };
    let leaf = parts
        .decode(
            flat.dtype(),
            usize::try_from(flat.row_count()).map_err(|e| e.to_string())?,
            flat.array_ctx(),
            opened.session(),
        )
        .map_err(|e| format!("decode dict values leaf: {e}"))?;
    let decoded = decode_front_coded_utf8_default(leaf, exec_ctx)
        .map_err(|e| format!("decode front-coded dict values: {e}"))?;
    let vbv = decoded
        .as_opt::<VarBinView>()
        .ok_or_else(|| "decoded dict values must be VarBinView".to_owned())?;
    let mask = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), exec_ctx))
        .map_err(|e| format!("execute dict values validity mask: {e}"))?;
    for i in 0..vbv.len() {
        if mask.value(i) {
            let s = std::str::from_utf8(vbv.bytes_at(i).as_slice())
                .map_err(|e| format!("invalid UTF-8 dict entry: {e}"))?
                .to_owned();
            values.push(Some(s));
        } else {
            values.push(None);
        }
    }
    Ok(())
}

/// Inspects a persisted Vortex file buffer's column named `col_name` and
/// returns its decoded dictionary values in exact code order (`code 0, 1, ...`)
/// when the column is persisted as a sorted front-coded `DictLayout` with
/// logical `U32` codes.
///
/// # Errors
///
/// Returns a descriptive error string if the Vortex file cannot be opened,
/// `col_name` is missing from the root struct dtype, the column is not a sorted
/// front-coded `U32`-code `DictLayout`, or decoding its dictionary values fails.
#[cfg(any(test, feature = "test-support"))]
pub async fn inspect_persisted_vortex_dict_values(
    file_bytes: &[u8],
    col_name: &str,
) -> Result<Vec<Option<String>>, String> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::buffer::ByteBuffer;
    use vortex::dtype::{DType, PType};
    use vortex::file::OpenOptionsSessionExt as _;
    use vortex::layout::layouts::dict::Dict;

    let opened = vortex_scan::oracle_vortex_session()
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(file_bytes.to_vec()))
        .map_err(|e| format!("open persisted Vortex file: {e}"))?;
    let DType::Struct(struct_fields, _) = opened.dtype() else {
        return Err(format!(
            "expected root Struct dtype, got {:?}",
            opened.dtype()
        ));
    };
    let col_idx = struct_fields
        .names()
        .iter()
        .position(|name| name.as_ref() == col_name)
        .ok_or_else(|| format!("column {col_name:?} not found in persisted Vortex schema"))?;
    let root_children = opened
        .footer()
        .layout()
        .children()
        .map_err(|e| format!("read root layout children: {e}"))?;
    let dict_layout = find_vortex_dict_layout(&root_children[col_idx])?
        .ok_or_else(|| format!("column {col_name:?} was not persisted as a DictLayout"))?;
    let dict = dict_layout.as_::<Dict>();
    if !dict.is_sorted() || !dict.is_front_coded() {
        return Err(format!(
            "column {col_name:?} DictLayout must be sorted and front-coded (sorted={}, front_coded={})",
            dict.is_sorted(),
            dict.is_front_coded()
        ));
    }
    let dict_children = dict_layout
        .children()
        .map_err(|e| format!("read DictLayout children: {e}"))?;
    let codes_dtype = dict_children[1].dtype();
    if !matches!(codes_dtype, DType::Primitive(PType::U32, _)) {
        return Err(format!(
            "column {col_name:?} DictLayout codes must be logical U32, got {codes_dtype:?}"
        ));
    }

    let mut flats = Vec::new();
    collect_vortex_flat_leaves(&dict_children[0], &mut flats)?;
    if flats.is_empty() {
        return Err(format!(
            "column {col_name:?} DictLayout has zero persisted values leaves"
        ));
    }
    let mut exec_ctx = opened.session().create_execution_ctx();
    let mut values = Vec::new();
    for node in flats {
        decode_vortex_dict_flat_leaf(&opened, &node, &mut exec_ctx, &mut values).await?;
    }
    Ok(values)
}
mod query_stream;
mod running;

/// One stable aggregate-visible degraded partition entry.
#[derive(Debug, Clone)]
pub(super) struct DegradedPartition {
    /// Selected participant ordinal; `u32::MAX` denotes a non-partition live-tail loss.
    pub(super) ordinal: u32,
    /// Closed stable reason label.
    pub(super) reason: &'static str,
    /// Exact source tiers affected by the partition-local condition.
    pub(super) sources: Vec<QuerySource>,
}

/// Query-scoped ordered degradation accumulated by distributed partitions.
pub(super) type DegradedSourceAccumulator = Arc<std::sync::Mutex<Vec<DegradedPartition>>>;

/// Return the process-local query lifecycle observer used by test journeys.
#[cfg(feature = "test-support")]
#[must_use]
pub fn query_lifecycle_observer_for_test() -> std::sync::Arc<query_stream::QueryLifecycleObserver> {
    query_stream::query_lifecycle_observer_for_test()
}
pub(crate) mod session;
mod tail_discovery;
pub mod telemetry;
#[cfg(test)]
mod two_pass_topk_tests;
pub mod verification;
#[cfg(feature = "test-support")]
pub use bifrost_execution::vortex_engine;
#[cfg(not(feature = "test-support"))]
pub(crate) use bifrost_execution::vortex_engine;
#[cfg(feature = "test-support")]
pub use bifrost_execution::vortex_scan;
#[cfg(not(feature = "test-support"))]
pub(crate) use bifrost_execution::vortex_scan;
pub use vortex_scan::{
    ADAPTIVE_FRAME_ROWS, ADAPTIVE_GRANULE_ROWS, AdaptiveGranuleMode, AdaptiveGranuleSnapshot,
    AdaptiveLaneReport, CrossPartGatherResult, CrossPartGatherStats, CrossPartPositionalGatherer,
    GatherPartColumn, LiveScanBatchStream, LiveScanRangeOpener, PositionalGatherError,
    PreparedDecodeLane, ScanLifecycleCounters,
};

use telemetry::{
    OracleAdmissionOutcome, OracleAdmissionReason, OracleCancellationReason, query_class_label,
};

use admission::AdmittedQueryGuard;
pub use admission::OracleAdmission;
#[cfg(feature = "test-support")]
pub use admission::{QueryResourceProbe, QueryResourceSnapshot};
use exec::{HotFileSource, OracleQueryScanStats, OracleTableInputs, OracleTableProvider};
pub use participant_cut::{
    OracleQueryAttemptCut, OracleQueryAttemptCutError, OracleQueryAttemptRoster,
    OracleQueryParticipant,
};
pub use planner::{OraclePlanner, ParsedQuery};
pub use query_stream::OracleQueryStream;
pub use query_stream::QueryStreamLifecycle;
pub use query_stream::wire_batch::ORACLE_WIRE_BATCH_BYTES;
pub use query_stream::{
    ORACLE_IPC_FRAMING_SCRATCH_BYTES, QueryIpcDecodeError, QueryIpcDecoder, QueryIpcEncoder,
};
use query_stream::{QueryStreamInput, RunningQueryTerminalOwner};
pub use running::{RunningQueryEntry, RunningQueryRegistry, RunningQuerySettlement};

pub use tail_discovery::{DiscoveredTail, DiscoveredTailRoute, TailStreamDiscovery};

/// Default maximum SQL request size accepted by the synchronous query floor.
pub const DEFAULT_MAX_SQL_BYTES: usize = 64 * 1024;
/// Authenticated caller context used by the engine before a server adapter
/// adds transport-specific metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthorizedQueryContext {
    /// Authenticated principal identity.
    pub principal: Principal,
    /// Tenant selected by authentication and authorization.
    pub data_tenant_id: DataTenantId,
    /// `UUIDv7` correlator retained by the mandatory audit event.
    pub request_id: RequestId,
    /// Distributed trace identifier, when one was verified at the request boundary.
    pub trace_id: Option<String>,
    /// Verified authentication method retained by the mandatory audit event.
    pub auth_method: AuthMethod,
    /// Typed operation permission admitted before the query entered Oracle.
    ///
    /// Coarse route admission only. The authoritative object decision is taken
    /// inside Oracle against the *resolved* table set, because parsed SQL names
    /// are not an authorization boundary. This field therefore travels as the
    /// typed [`Permission`] rather than as an object-free `resource:action`
    /// string, and the scoped decision reaches distributed peers through the
    /// permission digest built from the resolved tables.
    pub permission: Permission,
    /// Verified initiator-first delegation chain, empty when the caller
    /// presented no `act` claim.
    ///
    /// Attribution only — Oracle authorizes against [`Self::principal`] and
    /// never consults this. It rides on the context so that both local and
    /// forwarded execution build the same audit detail: the signed forwarding
    /// envelope serializes this whole struct, so a remote leader receives the
    /// same ordered chain the ingress node verified. Omitted from the wire and
    /// defaulted on read when empty, so a nondelegated query keeps its
    /// original encoding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegation_chain: Vec<DelegationStep>,
    /// The subject a server-owned read serves, when [`Self::principal`]
    /// performs it for someone else: a Verifier's tokenless input read runs as
    /// the tenant SYSTEM principal for its run's subject.
    ///
    /// Attribution only, like [`Self::delegation_chain`]: the read decision
    /// records this subject with the principal as actor, while Oracle still
    /// authorizes against [`Self::principal`] alone. Omitted from the wire
    /// when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_subject: Option<ServedSubject>,
    /// The tenant SYSTEM principal when Wyrd performs this read for
    /// [`Self::principal`], such as a queued Verifier reading its run's trace.
    ///
    /// Attribution only, like [`Self::delegation_chain`]: the read decision
    /// records it as actor in place of the chain's actor, while Oracle still
    /// authorizes against [`Self::principal`] alone. Omitted from the wire
    /// when absent, so forwarded peers record the same actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_by: Option<wyrd_spec::auth::PrincipalId>,
    /// The Service population every scan is restricted to, when the
    /// read is Service-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub population: Option<Box<wyrd_spec::analytics::ResolvedPopulation>>,
    /// Whether Wyrd wrote this read's statement to discover verification
    /// executions for [`Self::principal`]; see [`Self::discovering`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discovery: bool,
}

/// The subject a server-owned read is performed for; see
/// [`AuthorizedQueryContext::served_subject`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServedSubject {
    /// The subject's principal id, recorded as `sub_principal_id`.
    pub id: wyrd_spec::auth::PrincipalId,
    /// The subject's kind, recorded as `sub_principal_kind`.
    pub kind: wyrd_spec::auth::PrincipalKindTag,
}

/// Classifies only parent-contract-eligible live-tail loss as degraded.
#[cfg(test)]
fn follower_source_loss_degrades(
    error: &dispatcher::DispatchError,
    sources: &[QuerySource],
) -> bool {
    matches!(error, dispatcher::DispatchError::EligibleSourceLoss { .. })
        && sources == [QuerySource::LiveTail]
}

impl AuthorizedQueryContext {
    /// Creates a query context after proving that authorization selected the
    /// same tenant carried by the authenticated principal.
    ///
    /// # Errors
    ///
    /// Returns the tenant invariant error when the independently supplied
    /// tenant does not match the authenticated principal.
    pub fn try_new(
        principal: Principal,
        data_tenant_id: DataTenantId,
        request_id: RequestId,
        trace_id: Option<String>,
        auth_method: AuthMethod,
        permission: Permission,
    ) -> Result<Self, BifrostError> {
        if principal.tenant_id != data_tenant_id {
            return Err(BifrostError::QueryTenantInvariant);
        }
        Ok(Self {
            principal,
            data_tenant_id,
            request_id,
            trace_id,
            auth_method,
            permission,
            delegation_chain: Vec::new(),
            served_subject: None,
            executed_by: None,
            population: None,
            discovery: false,
        })
    }

    /// Marks this read's statement as one Wyrd wrote to discover verification
    /// executions, never one a caller supplied.
    ///
    /// Where the public verification sources are answered from the private
    /// tables, such a statement may name `executions`, whose current published
    /// versions it then sees, and needs only `executions:read` for every
    /// verification source, as on any other store. That permission still
    /// limits each row to the parents it reaches. Elsewhere this changes
    /// nothing.
    #[must_use]
    pub const fn discovering(mut self, discovery: bool) -> Self {
        self.discovery = discovery;
        self
    }

    /// Whether this read sees the private verification tables as they are
    /// stored, which SYSTEM's own statements alone do.
    pub(crate) fn reads_private_tables(&self) -> bool {
        self.principal.kind == wyrd_runtime::PrincipalKind::System && !self.discovery
    }

    /// Attaches the verified initiator-first delegation chain to this context.
    ///
    /// Kept separate from [`Self::try_new`] because delegation is attribution,
    /// not authorization: a context is complete and valid without it, and an
    /// internal or scheduled caller correctly carries none. Callers at an
    /// authenticated boundary pass the verifier's chain here so it reaches the
    /// read-decision audit detail.
    #[must_use]
    pub fn with_delegation_chain(mut self, delegation_chain: Vec<DelegationStep>) -> Self {
        self.delegation_chain = delegation_chain;
        self
    }

    /// Records that this context's principal reads for `subject`.
    ///
    /// Attribution only; see [`Self::served_subject`].
    #[must_use]
    pub const fn serving(mut self, subject: ServedSubject) -> Self {
        self.served_subject = Some(subject);
        self
    }

    /// Records `actor`, when present, as the SYSTEM executor of this read.
    ///
    /// Attribution only; see [`Self::executed_by`].
    #[must_use]
    pub const fn executed_by(mut self, actor: Option<wyrd_spec::auth::PrincipalId>) -> Self {
        self.executed_by = actor;
        self
    }

    /// Restricts every scan of this read to `population`, when present.
    #[must_use]
    pub fn scoped_to(
        mut self,
        population: Option<wyrd_spec::analytics::ResolvedPopulation>,
    ) -> Self {
        self.population = population.map(Box::new);
        self
    }
}

/// Options for a lowered, already-parsed logical query.
#[derive(Debug, Clone, Copy)]
pub struct QueryOptions {
    /// Maximum execution duration.
    pub deadline: Instant,
}

/// Oracle memory and spill resources shared with Scribe's parent governor.
#[derive(Debug, Clone)]
pub struct OracleMemoryResources {
    /// Narrow Oracle capability issued by the one production composition.
    pub resources: OracleResources,
}

/// Point-in-time readiness inputs used by role-separated lifecycle journeys.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleReadinessSnapshot {
    /// Whether Oracle startup readiness completed and remains uncancelled.
    pub startup_reconciled: bool,
    /// Number of live Oracle memberships in the local immutable cluster snapshot.
    pub live_oracles: usize,
    /// Immutable local slot-unit total available to query admission.
    pub total_slot_units: usize,
}

/// Read-only aggregate owned by local Oracle admission and peer reservations.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OracleRuntimeInspection {
    /// Queries currently holding local class and tenant grants.
    pub active_queries: u64,
    /// Waiters currently queued for a local grant.
    pub queued_queries: u64,
    /// Aggregate governed bytes the shared Oracle memory root currently holds.
    ///
    /// Actual `DataFusion` reservation, not an admission quantum: an admitted
    /// query that never grew a consumer contributes nothing here.
    pub reserved_memory_bytes: u64,
    /// Peer running reservations held by this Oracle.
    pub peer_running: u64,
    /// Analytical graph grants held open by a leader's admit stream.
    pub held_grants: u64,
}

/// Namespace of the Oracle's production metric emitters.
///
/// It emits through the recorder installed by the server and never installs an
/// exporter or subscriber; per-query counters live on [`QueryTelemetryGuard`].
#[derive(Debug)]
struct OracleTelemetry;

impl OracleTelemetry {
    /// Registers every Oracle series at zero, so a scrape sees each closed
    /// label set before the first query.
    fn register() {
        for query_class in [QueryClass::Interactive, QueryClass::Analytical] {
            let class = query_class_label(query_class);
            metrics::gauge!("oracle_queries_active", "class" => query_class_label(query_class))
                .set(0.0);
            metrics::gauge!("oracle_queries_queued", "class" => query_class_label(query_class))
                .set(0.0);
            for family in [
                "oracle_query_rows_total",
                "oracle_query_bytes_scanned_total",
                "oracle_query_bytes_returned_total",
                "oracle_query_files_scanned_total",
                "oracle_query_partitions_scanned_total",
                "oracle_query_row_groups_scanned_total",
                "oracle_query_row_groups_pruned_total",
                "oracle_query_row_groups_pruned_bloom_total",
                "oracle_query_rows_pruned_page_index_total",
            ] {
                metrics::counter!(family, "class" => class).increment(0);
            }
            for (outcome, reason) in OracleAdmissionReason::DECISIONS {
                metrics::counter!(
                    "oracle_admission_total",
                    "class" => class,
                    "outcome" => outcome.as_str(),
                    "reason" => reason.as_str()
                )
                .increment(0);
            }
        }
        for reason in OracleCancellationReason::ALL {
            metrics::counter!("oracle_query_cancellations_total", "reason" => reason.as_str())
                .increment(0);
        }
        telemetry::register_analytical_series();
    }

    /// Starts production accounting for one classified logical query.
    ///
    /// Nothing on the telemetry owner is read: a query's counters live on the
    /// returned guard, so this is an associated constructor rather than a
    /// method that pretends to consult shared state. The query is not yet
    /// admitted, so it does not count as active work until
    /// [`QueryTelemetryGuard::admitted`] runs. The returned guard owns the
    /// `bifrost.oracle.stream` span, which the response stream polls inside
    /// and which closes only after terminal cleanup drops the guard. At
    /// finish the span also records the executed plan's final
    /// `rows_scanned` and `bytes_scanned` when its scans reported them, as
    /// integers in the query's trace.
    #[must_use]
    fn start_query(query_class: QueryClass) -> QueryTelemetryGuard {
        let span = tracing::info_span!(
            "bifrost.oracle.stream",
            query_class = query_class_label(query_class),
            outcome = tracing::field::Empty,
            rows_scanned = tracing::field::Empty,
            bytes_scanned = tracing::field::Empty,
            prepared_tiles_consumed = tracing::field::Empty,
            generic_decode_spans = tracing::field::Empty,
            code_domain_rows = tracing::field::Empty,
            deferred_materializations = tracing::field::Empty,
            full_string_fallback_rows = tracing::field::Empty,
            fused_distinct_rider_rows = tracing::field::Empty,
            two_pass_admitted_keys = tracing::field::Empty,
            two_pass_eliminated_rows = tracing::field::Empty,
            two_pass_declined = tracing::field::Empty,
            topk_payload_rows_gathered = tracing::field::Empty,
            unordered_limit_locked_groups = tracing::field::Empty
        );
        let source_span = tracing::info_span!(
            parent: &span,
            "bifrost.oracle.source",
            outcome = tracing::field::Empty
        );
        QueryTelemetryGuard {
            query_class,
            started_at: Instant::now(),
            span,
            source_span: Some(source_span),
            admitted: false,
            first_batch_recorded: false,
            stream_started: false,
            finalization: QueryTelemetryFinalization::Open,
            emitted_rows: 0,
            emitted_bytes: 0,
            scan_stats: OracleQueryScanStats::default(),
            explicit_cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Records one admission decision with the closed D65 label domains.
    fn record_admission(
        query_class: QueryClass,
        outcome: OracleAdmissionOutcome,
        reason: OracleAdmissionReason,
    ) {
        metrics::counter!(
            "oracle_admission_total",
            "class" => query_class_label(query_class),
            "outcome" => outcome.as_str(),
            "reason" => reason.as_str()
        )
        .increment(1);
        // A refusal is the one admission outcome an operator has to explain,
        // and the counter alone cannot say which of a node's queries lost. The
        // event is emitted here, at the single place every reason converges,
        // so no refusal branch can be added later without becoming visible.
        if matches!(outcome, OracleAdmissionOutcome::Rejected) {
            tracing::debug!(
                target: "wyrd::oracle::admission",
                class = query_class_label(query_class),
                reason = reason.as_str(),
                "oracle admission refused"
            );
        }
    }

    /// Records one query cancellation without identity-bearing labels.
    fn record_cancellation(reason: OracleCancellationReason) {
        metrics::counter!("oracle_query_cancellations_total", "reason" => reason.as_str())
            .increment(1);
    }

    /// Starts a bounded admission-waiter gauge and duration observation.
    #[must_use]
    fn start_admission_waiter(query_class: QueryClass) -> AdmissionWaitTelemetryGuard {
        metrics::gauge!("oracle_queries_queued", "class" => query_class_label(query_class))
            .increment(1.0);
        AdmissionWaitTelemetryGuard {
            query_class,
            started_at: Instant::now(),
            finished: false,
        }
    }
}

/// Closed state machine for one query's terminal metric emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryTelemetryFinalization {
    /// No terminal outcome has been emitted yet.
    Open,
    /// Terminal accounting is in progress or has completed.
    Closed,
}

/// Query-lifetime accounting that emits one terminal outcome on every drop.
struct QueryTelemetryGuard {
    /// Immutable admission class label.
    query_class: QueryClass,
    /// Query start used by duration and first-batch histograms.
    started_at: Instant,
    /// Query operation span covering admission, stream polling, and terminal
    /// cleanup; it records the one terminal outcome.
    span: tracing::Span,
    /// Child span measuring source work up to the first physical batch, or to
    /// the terminal result when no batch is produced.
    source_span: Option<tracing::Span>,
    /// Whether admission succeeded, so this query counts as active work.
    admitted: bool,
    /// Whether the first yielded batch was already observed.
    first_batch_recorded: bool,
    /// Whether a public stream was successfully constructed.
    stream_started: bool,
    /// Explicit terminal-accounting state preventing duplicate emission.
    finalization: QueryTelemetryFinalization,
    /// Number of rows carried by client-visible batch frames.
    emitted_rows: u64,
    /// Number of bytes in client-visible Arrow IPC schema and batch payloads.
    emitted_bytes: u64,
    /// Physical and logical scan evidence retained until terminal emission.
    scan_stats: OracleQueryScanStats,
    /// Shared marker set only by an explicit stream-owner cancellation.
    explicit_cancelled: Arc<AtomicBool>,
}

impl QueryTelemetryGuard {
    /// Counts this query as admitted active work exactly once.
    ///
    /// Called after admission succeeds, so a query still waiting in the
    /// admission queue appears only on `oracle_queries_queued`. `Drop`
    /// releases the active gauge only for a query that reached this point.
    fn admitted(&mut self) {
        if self.admitted {
            return;
        }
        self.admitted = true;
        metrics::gauge!(
            "oracle_queries_active",
            "class" => query_class_label(self.query_class)
        )
        .increment(1.0);
    }

    /// Returns the query operation span the response stream polls inside.
    #[must_use]
    fn span(&self) -> &tracing::Span {
        &self.span
    }

    /// Marks that stream construction completed and stream outcomes now apply.
    fn start_stream(&mut self) {
        self.stream_started = true;
    }

    /// Records time to the first actual batch exactly once.
    fn first_batch(&mut self) {
        if self.first_batch_recorded {
            return;
        }
        self.first_batch_recorded = true;
        self.finish_source_span("success");
        metrics::histogram!(
            "oracle_query_time_to_first_batch_seconds",
            "class" => query_class_label(self.query_class)
        )
        .record(self.started_at.elapsed().as_secs_f64());
    }

    /// Closes the source-to-first-batch span exactly once.
    fn finish_source_span(&mut self, outcome: &'static str) {
        if let Some(span) = self.source_span.take() {
            span.record("outcome", outcome);
        }
    }

    /// Returns the explicit-cancellation marker shared with the stream owner.
    #[must_use]
    fn cancellation_marker(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.explicit_cancelled)
    }

    /// Accounts one client-visible Arrow IPC payload.
    fn record_payload(&mut self, rows: u64, bytes: usize) {
        self.emitted_rows = self.emitted_rows.saturating_add(rows);
        self.emitted_bytes = self
            .emitted_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    /// Retains the final physical-plan scan evidence for terminal emission.
    fn record_scan_stats(&mut self, scan_stats: OracleQueryScanStats) {
        self.scan_stats = scan_stats;
    }

    /// Emits the final query and stream outcome exactly once, with the
    /// executed plan's scan rows and bytes on the query span when known,
    /// and, for a successful query, records them into the benchmark scan
    /// histograms under the request's classification: only answered
    /// queries' scans are read, so other outcomes open no scan series.
    fn finish(&mut self, outcome: &'static str) {
        if self.finalization == QueryTelemetryFinalization::Closed {
            return;
        }
        self.finalization = QueryTelemetryFinalization::Closed;
        self.finish_source_span(outcome);
        self.span.record("outcome", outcome);
        self.scan_stats.finalize();
        if outcome == "success" {
            wyrd_benchmark::record_scan(
                &self.span,
                outcome,
                self.scan_stats.physical_rows_scanned,
                self.scan_stats.physical_bytes_scanned,
            );
        }
        metrics::counter!(
            "oracle_query_files_scanned_total",
            "class" => query_class_label(self.query_class)
        )
        .increment(self.scan_stats.files_scanned);
        metrics::counter!(
            "oracle_query_partitions_scanned_total",
            "class" => query_class_label(self.query_class)
        )
        .increment(self.scan_stats.partitions_scanned);
        metrics::counter!(
            "oracle_query_row_groups_scanned_total",
            "class" => query_class_label(self.query_class)
        )
        .increment(self.scan_stats.pruning.row_groups_scanned);
        metrics::counter!(
            "oracle_query_row_groups_pruned_total",
            "class" => query_class_label(self.query_class)
        )
        .increment(self.scan_stats.pruning.row_groups_pruned);
        metrics::counter!(
            "oracle_query_row_groups_pruned_bloom_total",
            "class" => query_class_label(self.query_class)
        )
        .increment(self.scan_stats.pruning.row_groups_pruned_bloom);
        metrics::counter!(
            "oracle_query_rows_pruned_page_index_total",
            "class" => query_class_label(self.query_class)
        )
        .increment(self.scan_stats.pruning.rows_pruned_page_index);
        if let Some(bytes) = self.scan_stats.physical_bytes_scanned {
            self.span
                .record("bytes_scanned", i64::try_from(bytes).unwrap_or(i64::MAX));
            metrics::counter!(
                "oracle_query_bytes_scanned_total",
                "class" => query_class_label(self.query_class)
            )
            .increment(bytes);
        }
        if let Some(rows) = self.scan_stats.physical_rows_scanned {
            self.span
                .record("rows_scanned", i64::try_from(rows).unwrap_or(i64::MAX));
            metrics::counter!(
                "oracle_query_rows_scanned_total",
                "class" => query_class_label(self.query_class)
            )
            .increment(rows);
        }
        metrics::histogram!(
            "oracle_query_duration_seconds",
            "class" => query_class_label(self.query_class),
            "outcome" => outcome
        )
        .record(self.started_at.elapsed().as_secs_f64());
        if self.stream_started {
            metrics::counter!("oracle_query_rows_total", "class" => query_class_label(self.query_class))
            .increment(self.emitted_rows);
            metrics::counter!("oracle_query_bytes_returned_total", "class" => query_class_label(self.query_class))
            .increment(self.emitted_bytes);
        }
    }
}

impl Drop for QueryTelemetryGuard {
    /// Records cancellation or a pre-stream failure and closes in-flight state.
    fn drop(&mut self) {
        if self.finalization == QueryTelemetryFinalization::Open {
            let outcome = if self.explicit_cancelled.load(Ordering::Acquire) {
                OracleTelemetry::record_cancellation(OracleCancellationReason::Shutdown);
                "cancelled"
            } else if self.stream_started {
                OracleTelemetry::record_cancellation(OracleCancellationReason::ClientDrop);
                "client_drop"
            } else {
                "failed"
            };
            self.finish(outcome);
        }
        if self.admitted {
            metrics::gauge!("oracle_queries_active", "class" => query_class_label(self.query_class))
                .decrement(1.0);
        }
    }
}

/// Admission-wait gauge guard with one canonical duration outcome.
struct AdmissionWaitTelemetryGuard {
    /// Immutable query class.
    query_class: QueryClass,
    /// Admission-wait start.
    started_at: Instant,
    /// Whether an explicit outcome was emitted.
    finished: bool,
}

impl AdmissionWaitTelemetryGuard {
    /// Records this waiter's queue duration exactly once.
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        metrics::histogram!("oracle_admission_queue_duration_seconds", "class" => query_class_label(self.query_class))
            .record(self.started_at.elapsed().as_secs_f64());
    }
}

impl Drop for AdmissionWaitTelemetryGuard {
    /// Closes the waiter gauge and records unexpected exits as failures.
    fn drop(&mut self) {
        if !self.finished {
            self.finish();
        }
        metrics::gauge!("oracle_queries_queued", "class" => query_class_label(self.query_class))
            .decrement(1.0);
    }
}

/// Narrow, non-blocking audit collaborator owned by the serving composition root.
///
/// Both methods only stage the event and return: the process audit stage
/// writes it in the background. Rows are never held for that write.
pub trait OracleAudit: Send + Sync {
    /// Stages the immutable read-decision detail after admission.
    fn stage_read_decision(
        &self,
        context: &AuthorizedQueryContext,
        decision: BifrostQueryReadDecision,
    );

    /// Stages a tenant or peer security event.
    fn stage_security_violation(
        &self,
        context: VerifiedSecurityContext,
        violation: BifrostSecurityViolation,
    );
}

impl<T: AuditStage> OracleAudit for T {
    /// Stages the immutable read decision for the query tenant.
    fn stage_read_decision(
        &self,
        context: &AuthorizedQueryContext,
        decision: BifrostQueryReadDecision,
    ) {
        let event = query_audit_event(
            context,
            "bifrost.query.read_decision",
            AuditOutcome::Allowed,
            decision.into_detail(),
        );
        self.stage(context.data_tenant_id, event);
    }

    /// Stages a verified security violation for the query tenant.
    fn stage_security_violation(
        &self,
        context: VerifiedSecurityContext,
        violation: BifrostSecurityViolation,
    ) {
        let event = query_audit_event(
            &context.query,
            "bifrost.query.security_violation",
            AuditOutcome::Denied,
            AuditDetail::BifrostSecurityViolation {
                violation: violation.violation,
                phase: violation.phase,
                query_digest: context.query_digest.clone(),
                delegation_chain: wyrd_runtime::audit_delegation_chain(
                    &context.query.delegation_chain,
                ),
            },
        );
        self.stage(context.query.data_tenant_id, event);
    }
}

/// Builds the scrubbed event shared by read decisions and security violations.
///
/// The event names the credential the principal authenticated with, when it
/// has one, exactly as HTTP audit does. A read served for another subject
/// records that subject with the principal as actor; any other read records
/// the principal's verified delegation pair, with its SYSTEM executor as
/// actor when Wyrd performs the read.
fn query_audit_event(
    context: &AuthorizedQueryContext,
    operation: &str,
    outcome: AuditOutcome,
    detail: AuditDetail,
) -> AuditEvent {
    AuditEvent::new(
        context.request_id.clone(),
        context.trace_id.clone(),
        operation.to_owned(),
        "bifrost.query".to_owned(),
        None,
        query_attribution(context),
        context
            .served_subject
            .map_or_else(|| context.principal.kind.tag(), |served| served.kind),
        context.permission.to_string(),
        outcome,
    )
    .with_credential_id(context.principal.credential_id)
    .with_detail(detail)
}

/// The subject and actor one query ran as: a served subject on behalf of
/// the authenticated principal, otherwise the verified delegation chain,
/// with the SYSTEM executor as actor when Wyrd performs the work.
fn query_attribution(context: &AuthorizedQueryContext) -> wyrd_spec::auth::Attribution {
    context.served_subject.map_or_else(
        || {
            let verified =
                wyrd_runtime::delegated_attribution(&context.principal, &context.delegation_chain);
            context
                .executed_by
                .map_or(verified, |actor| verified.executed_by(actor))
        },
        |served| wyrd_spec::auth::Attribution::new(served.id, context.principal.id),
    )
}

/// Locked T1 projection of one immutable local Oracle read decision.
#[derive(Debug, Clone, PartialEq)]
pub struct BifrostQueryReadDecision {
    /// Exact validated T1 detail staged on the tenant audit history.
    detail: AuditDetail,
}

impl BifrostQueryReadDecision {
    /// Validates and retains the exact T1 read-decision projection.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the projection
    /// violates the locked binding, topology, retry, slot, or deadline bounds.
    pub fn try_new(detail: AuditDetail) -> Result<Self, BifrostError> {
        if !matches!(detail, AuditDetail::BifrostQueryReadDecision { .. }) {
            return Err(BifrostError::QueryExecutionFailed);
        }
        detail
            .validate()
            .map_err(|_| BifrostError::QueryExecutionFailed)?;
        Ok(Self { detail })
    }

    /// Consumes the decision into the exact T1 audit detail.
    #[must_use]
    pub fn into_detail(self) -> AuditDetail {
        self.detail
    }
}

/// Trusted, authenticated context used to append a security violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSecurityContext {
    /// Authenticated query context whose tenant binding was already checked.
    pub query: AuthorizedQueryContext,
    /// Trusted normalized query digest, when the failure is query-associated.
    pub query_digest: Option<QueryAuditDigest>,
}

/// Locked T1 projection of one tenant or peer security violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BifrostSecurityViolation {
    /// Closed violation class.
    pub violation: BifrostSecurityViolationKind,
    /// Verified boundary where the violation occurred.
    pub phase: BifrostSecurityPhase,
}

/// Audit writer that accepts every decision without persisting it.
///
/// Peer transport and fencing proofs assert on routing, reservation, and frame
/// behavior, not on audit history. Binding this writer keeps the worker's
/// real non-blocking audit call on the path while removing the Postgres
/// dependency those proofs do not need. Any test that asserts audit content
/// must use a writer that actually records.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default, Clone, Copy)]
pub struct AcceptingOracleAudit;

#[cfg(any(test, feature = "test-support"))]
impl OracleAudit for AcceptingOracleAudit {
    /// Discards the read decision.
    fn stage_read_decision(
        &self,
        _context: &AuthorizedQueryContext,
        _decision: BifrostQueryReadDecision,
    ) {
    }

    /// Discards the security violation.
    fn stage_security_violation(
        &self,
        _context: VerifiedSecurityContext,
        _violation: BifrostSecurityViolation,
    ) {
    }
}

/// Inputs required to retain one local Oracle owner.
pub struct OracleBuildConfig {
    /// One process-wide shutdown token shared by every Bifrost lifecycle owner.
    pub shutdown: CancellationToken,
    /// Redux Iceberg/catalog owner.
    pub catalog: Arc<BifrostCatalog>,
    /// Tenant-scoped SQL owner.
    pub vala: ValaPostgres,
    /// Immutable membership registry.
    pub cluster: Arc<ClusterRegistry>,
    /// Fenced local Oracle role.
    pub local_role: RegisteredRole,
    /// Parent memory and spill resources.
    pub memory: OracleMemoryResources,
    /// Read/security audit collaborator.
    pub audit: Arc<dyn OracleAudit>,
    /// Query-history recorder for every requested execution profile.
    pub profiles: QueryProfileRecorder,
    /// Reservation owner this node's Analytical graphs charge against.
    ///
    /// One registry per node, shared with the peer worker that holds each
    /// leader's admit stream, so a graph lease can only ever be activated from
    /// a grant this same node is still holding.
    pub reservations: Arc<dispatcher::ReservationRegistry>,
    /// Server-owned east-west stage authority for the Analytical path.
    ///
    /// Absent on a deployment whose Oracle role cannot serve stage operations.
    /// The Analytical owners are only composed when it is present, so
    /// a node without it has no follower ingress to mount and no leader handle
    /// to execute through.
    pub stage_authority: Option<Arc<dyn peer::OracleStageAuthority>>,
    /// Immutable mTLS peer identity every east-west Oracle channel dials with.
    ///
    /// Absent unless the node runs in explicit peer mode. The Analytical owners
    /// are composed only when it is present, because a coordinator that cannot
    /// present the peer client certificate cannot reach a follower at all.
    pub peer_tls: Option<crate::cluster::BifrostPeerTls>,
    /// Query-scoped live Scribe discovery owner.
    pub tail_discovery: Option<Arc<dyn TailStreamDiscovery>>,
    /// Optional node-aware local/tonic directory used for immutable sealed leaves.
    pub peer_transports: Option<Arc<dispatcher::OraclePeerTransportDirectory>>,
    /// Engine limits and lifecycle values.
    pub config: OracleConfig,
}

/// Total query deadline when a caller supplies no `deadline_ms`.
///
/// It covers planning, queueing, and execution for both query classes.
pub const DEFAULT_QUERY_DEADLINE: Duration = Duration::from_hours(2);

/// Longest total query deadline a caller may request.
///
/// Forge's snapshot retention is never shorter than this, so a query always
/// finishes before the snapshot it read can expire.
pub const MAX_QUERY_DEADLINE: Duration = Duration::from_hours(6);

/// Local Oracle limits and bounded lifecycle settings.
#[derive(Debug, Clone, Copy)]
pub struct OracleConfig {
    /// Maximum SQL bytes accepted before metadata access.
    pub max_sql_bytes: usize,
    /// Total query deadline applied when the caller supplies none.
    pub default_deadline: Duration,
    /// Longest total query deadline; a larger request is clamped to it.
    pub max_deadline: Duration,
    /// Fixed pod-local per-tenant Interactive slot-unit cap.
    pub tenant_interactive_slots: u32,
    /// Fixed pod-local per-tenant Analytical slot-unit cap; zero disables the class.
    pub tenant_analytical_slots: u32,
    /// Maximum remote workers selected per query; leader is additional.
    pub max_workers_per_query: usize,
    /// Maximum sealed files represented by one micro-fragment.
    pub fragment_max_files: usize,
    /// Hard byte ceiling for one complete worker attempt.
    pub attempt_max_bytes: usize,
    /// In-memory attempt threshold before permission-restricted spill.
    pub attempt_memory_bytes: usize,
    /// Protected Interactive slot units; also the local Interactive floor.
    pub interactive_slots: u32,
    /// Maximum Analytical slot units; zero is a valid disabled class.
    pub analytical_slots: u32,
    /// Maximum queued waiters across both classes.
    pub queue_capacity: u32,
    /// Longest queue wait for either class; the total deadline may end it sooner.
    pub max_queue_wait: Duration,
    /// Parquet bytes each distributed Analytical scan task reads; `None`
    /// keeps `datafusion-distributed`'s default.
    pub file_scan_bytes_per_task: Option<usize>,
}

impl Default for OracleConfig {
    fn default() -> Self {
        Self {
            max_sql_bytes: DEFAULT_MAX_SQL_BYTES,
            default_deadline: DEFAULT_QUERY_DEADLINE,
            max_deadline: MAX_QUERY_DEADLINE,
            tenant_interactive_slots: 12,
            tenant_analytical_slots: 4,
            max_workers_per_query: 2,
            fragment_max_files: 16,
            attempt_max_bytes: 64 * 1024 * 1024,
            attempt_memory_bytes: 8 * 1024 * 1024,
            interactive_slots: 8,
            analytical_slots: 4,
            queue_capacity: admission::DEFAULT_QUEUE_CAPACITY,
            max_queue_wait: admission::DEFAULT_MAX_QUEUE_WAIT,
            file_scan_bytes_per_task: None,
        }
    }
}

/// Internal execution outcome that preserves the sole whole-query replan signal.
#[derive(Debug, thiserror::Error)]
enum OracleExecutionError {
    /// A stable public failure that must cross the transport boundary unchanged.
    #[error(transparent)]
    Public(#[from] BifrostError),
}

/// One physical root retained with the exact config it was built from.
///
/// The config travels with the root because execution must reuse it verbatim:
/// it carries the planning-time partition, batch, and spill choices the root
/// was optimized for, plus the `OnceLock` extension identity every planned leaf
/// resolves its post-admission bindings through.
struct RetainedPhysicalPlan {
    /// Exact `SessionConfig` the root was planned with.
    config: SessionConfig,
    /// The single physical root this query executes.
    root: Arc<dyn ExecutionPlan>,
    /// Whether the request is `EXPLAIN ANALYZE`: the root is executed and
    /// returned annotated with its metrics instead of its rows.
    analyze: bool,
    /// Whether live-stream listing failed for a table before planning.
    live_listing_lost: bool,
}

/// Source of per-table live-listing scopes passed into live-route discovery.
#[derive(Clone, Copy)]
enum LiveListingScopes<'a> {
    /// Live scopes derived from the current attempt's optimized logical plan.
    Planned(&'a sizing::OracleScans),
    /// Precomputed `(table_fqn, scope)` pairs borrowed directly from a cached
    /// physical plan template without cloning.
    Cached(&'a [(String, crate::scan_sizing::ScanScope)]),
}

/// Every pinned table's discovered live routes, taken before physical planning.
#[derive(Debug, Default)]
struct LiveDiscovery {
    /// Reported routes keyed by canonical table name; empty tables are absent.
    tables: std::collections::HashMap<String, live::LiveTableRoutes>,
    /// Whether listing failed for any pinned table.
    listing_lost: bool,
    /// Pinned tables whose cut a captured Scribe proved stale: it reported a
    /// publication revision above the cut's for its node.
    stale: Vec<TableRef>,
}

/// Everything the one retained root needs to execute exactly once.
struct RetainedExecutionInput<'a> {
    /// The single physical root and the config it was planned with.
    retained: RetainedPhysicalPlan,
    /// Class derived from the retained root and admitted under.
    query_class: QueryClass,
    /// Authenticated request context.
    context: &'a AuthorizedQueryContext,
    /// Admitted owner whose envelope an Analytical root moves onto its graph.
    admitted: &'a mut AdmittedQueryGuard,
    /// Signed, role-fenced participant cut this root executes under.
    participant_cut: &'a OracleQueryAttemptCut,
    /// Absolute execution deadline.
    deadline: Instant,
    /// Immutable Analytical attempt identity, present only for an Analytical root.
    analytical: Option<&'a analytical::AnalyticalAttemptContext>,
    /// The public running-query owner, moved onto the graph if Analytical.
    running_query: &'a mut Option<RunningQueryTerminalOwner>,
    /// The attempt's profile, which the root's operator metrics fold into.
    profile: &'a Arc<profile::QueryProfile>,
}

/// One executed cut's output together with the class it executed under.
struct CutExecution {
    /// Output schema of the executed root.
    schema: SchemaRef,
    /// Undrained result stream of the executed root.
    batches: SendableRecordBatchStream,
    /// Scan telemetry derived from the executed root.
    scan_stats: OracleQueryScanStats,
    /// Shared accumulator recording ordered degradation reasons.
    degraded_sources: DegradedSourceAccumulator,
    /// Class, and therefore path, this cut irreversibly ran on.
    query_class: QueryClass,
}

/// Pinned tables selected during one attempt's planning phase.
///
/// Pinned once per query and carried straight into the physical build, so the
/// catalog is read once rather than once to size the query and again to run it.
/// Every table here stays readable for the query's deadline because Forge
/// retains a replaced snapshot for at least the maximum query deadline.
pub struct PlannedSqlCut {
    /// The request's validated statement, planned afresh by every build.
    statement: Arc<DfStatement>,
    /// Exact immutable table cuts.
    cuts: Vec<PinnedSealedTable>,
    /// Fraction of pinned sealed bytes in the local hot tier.
    local_ratio: f64,
    /// This attempt's execution profile, shared with the returned stream.
    profile: Arc<profile::QueryProfile>,
    /// Precomputed permission digest scoped to `cuts`, reused across audit,
    /// live dispatch, and analytical attempt contexts.
    permission_digest: QueryAuditDigest,
}

/// Borrowed inputs for staging the read decision and binding its sources.
#[derive(Clone, Copy)]
struct CutAuditInput<'a> {
    /// Authenticated request context.
    context: &'a AuthorizedQueryContext,
    /// Original validated query request.
    request: &'a BifrostQueryRequest,
    /// Pinned tables being authorized.
    cuts: &'a [PinnedSealedTable],
    /// Precomputed permission digest scoped to `cuts`.
    permission_digest: &'a QueryAuditDigest,
    /// Server-derived query class.
    query_class: QueryClass,
    /// Oracle participants frozen for the attempt, leader included.
    oracle_count: usize,
    /// Absolute query deadline.
    deadline: Instant,
    /// Admitted query owner supplying cancellation and durable query identity.
    admitted: &'a AdmittedQueryGuard,
}

/// Immutable inputs shared by one complete SQL execution attempt.
struct SqlAttemptInput<'a> {
    /// Authenticated request context.
    context: &'a AuthorizedQueryContext,
    /// Original validated query request.
    request: &'a BifrostQueryRequest,
    /// Absolute whole-query deadline.
    deadline: Instant,
    /// Class-neutral membership frozen before any class existed.
    ///
    /// It is finalized into the signed participant cut only after the physical
    /// root has been built and its class derived, so no topology or source
    /// refresh can occur between the class and the cut it is signed into.
    roster: OracleQueryAttemptRoster,
    /// Catalog snapshot already pinned in this process for this attempt.
    prepared: PlannedSqlCut,
}

/// Inputs for the pre-admission half of one attempt.
struct ClassifyInput<'a> {
    /// Authenticated request context.
    context: &'a AuthorizedQueryContext,
    /// Original validated query request.
    request: &'a BifrostQueryRequest,
    /// Absolute whole-query deadline.
    deadline: Instant,
    /// Class-neutral membership frozen before any class existed.
    roster: OracleQueryAttemptRoster,
    /// Catalog snapshot already pinned in this process for this attempt.
    prepared: PlannedSqlCut,
    /// Telemetry slot opened once the class is known.
    query_telemetry: &'a mut Option<QueryTelemetryGuard>,
}

/// The one cut, root, and class every later step of an attempt reads.
struct ClassifiedAttempt {
    /// The single immutable source cut this attempt pinned.
    planned: PlannedSqlCut,
    /// The one physical root and the exact config it was built with.
    retained: RetainedPhysicalPlan,
    /// Class derived from that root alone.
    query_class: QueryClass,
    /// The participant cut signed with that class and the frozen roster.
    participant_cut: participant_cut::OracleQueryAttemptCut,
    /// Analytical attempt identity, present only for an Analytical root.
    attempt: Option<analytical::AnalyticalAttemptContext>,
}

/// Retained local query engine owner.
pub struct Oracle {
    /// Planner and floor configuration.
    planner: OraclePlanner,
    /// Admission state and local guards.
    admission: Arc<OracleAdmission>,
    /// Immutable membership registry retained for planning and worker selection.
    cluster: Arc<ClusterRegistry>,
    /// Reservation owner this node's Analytical graphs charge against; the
    /// engine ends its held grants at shutdown and reads it for
    /// test-tier inspection.
    reservations: Arc<dispatcher::ReservationRegistry>,
    /// One process-local lifecycle registry shared with private controls.
    running_queries: Arc<RunningQueryRegistry>,
    /// Tenant-qualified catalog and SQL owners retained for query execution.
    catalog: Arc<BifrostCatalog>,
    /// Tenant SQL handle retained for the Oracle lifecycle boundary.
    vala: ValaPostgres,
    /// This node's Oracle resource capability: query start admits through
    /// its process workloads, and test-tier inspection reads its grant;
    /// admission holds its own clone.
    resources: OracleResources,
    /// Query-scoped live Scribe discovery owner.
    tail_discovery: Option<Arc<dyn TailStreamDiscovery>>,
    /// Test-tier one-shot refusal armed immediately before the distributed build.
    ///
    /// Selection has two distinct pre-selection refusals that both fall back to
    /// Interactive — the closed support predicate and the pinned distributed
    /// planner — and only an injected planner refusal can tell them apart from
    /// outside the process. The flag is consumed by the attempt that observes
    /// it, so a statement the predicate already refused leaves it armed, which
    /// is itself the proof that validation ran first.
    #[cfg(feature = "test-support")]
    fail_next_analytical_plan: std::sync::atomic::AtomicBool,
    /// Mandatory immutable read/security audit collaborator.
    audit: Arc<dyn OracleAudit>,
    /// Query-history recorder every requested profile finishes through.
    profiles: QueryProfileRecorder,
    /// One-shot loss of the next profile recording, as an outbox loss
    /// would lose it.
    #[cfg(feature = "test-support")]
    lose_next_profile_recording: Arc<std::sync::atomic::AtomicBool>,
    /// Optional distributed fragment owner assembled from server capabilities.
    fragment_dispatcher: Option<Arc<dispatcher::FragmentDispatcher>>,
    /// Distributed Analytical execution owners.
    ///
    /// Present only when the server supplied both a stage authority and peer
    /// mTLS. Without it, a query the planner classified Analytical still runs
    /// on the leader and terminates with the Interactive execution path.
    analytical: Option<Arc<analytical::AnalyticalExecutionHandle>>,
    /// Lifecycle cancellation token.
    shutdown: CancellationToken,
    /// Whether local startup readiness completed.
    ready: Arc<AtomicBool>,
    /// One-shot startup result consumed by the server activation boundary.
    startup_result: Mutex<Option<StartupResultReceiver>>,
    /// Cancellation-bound local admission lifecycle task.
    maintenance: Mutex<Option<JoinHandle<()>>>,
    /// Request-keyed test pause between catalog pinning and roster publication.
    #[cfg(feature = "test-support")]
    preparation_pause: Mutex<Option<Arc<OraclePreparationPause>>>,
}

/// One-shot observation of accepted ingress authority before roster publication.
/// The pause owns synchronization only; it cannot select or change a deadline.
#[cfg(feature = "test-support")]
pub struct OraclePreparationPause {
    /// Exact request eligible to consume this pause.
    request_id: RequestId,
    /// Accepted deadline once the selected Oracle reaches the post-pin seam.
    deadline_ms: std::sync::atomic::AtomicI64,
    /// Sticky release signal, including teardown before a query reaches the seam.
    release: CancellationToken,
}

#[cfg(feature = "test-support")]
impl OraclePreparationPause {
    /// Arm one request identity without supplying query authority.
    #[must_use]
    pub fn new(request_id: RequestId) -> Self {
        Self {
            request_id,
            deadline_ms: std::sync::atomic::AtomicI64::new(0),
            release: CancellationToken::new(),
        }
    }

    /// Return the accepted deadline only after this request has reached pinning.
    #[must_use]
    pub fn observed_deadline_ms(&self) -> Option<i64> {
        let deadline = self.deadline_ms.load(Ordering::Acquire);
        (deadline != 0).then_some(deadline)
    }

    /// Release the selected query or disarm an unused pause during teardown.
    pub fn release(&self) {
        self.release.cancel();
    }

    /// Hold only the matching request's first post-pin boundary until release.
    /// Cancelling the wait retains its single-use observation until teardown.
    async fn hold(&self, request_id: &RequestId, deadline_ms: i64) {
        if self.request_id == *request_id
            && !self.release.is_cancelled()
            && self
                .deadline_ms
                .compare_exchange(0, deadline_ms, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.release.cancelled().await;
        }
    }
}

/// One-shot startup result consumed exactly once by activation.
type StartupResultReceiver = tokio::sync::oneshot::Receiver<Result<(), BifrostError>>;

impl std::fmt::Debug for Oracle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Oracle")
            .field("ready", &self.ready.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

/// Validates the synchronous Oracle construction limits before owners start.
///
/// # Errors
///
/// Returns [`BifrostError::Internal`] when fragment, SQL, or tenant
/// limits cannot safely admit work.
fn validate_oracle_config(config: OracleConfig) -> Result<(), BifrostError> {
    if config.max_workers_per_query > 63
        || config.fragment_max_files == 0
        || config.attempt_max_bytes == 0
        || config.attempt_memory_bytes == 0
        || config.attempt_memory_bytes > config.attempt_max_bytes
    {
        return Err(BifrostError::Internal {
            detail: "Oracle fragment configuration is invalid".to_owned(),
        });
    }
    if config.max_sql_bytes == 0 {
        return Err(BifrostError::Internal {
            detail: "Oracle SQL byte limit must be positive".to_owned(),
        });
    }
    validate_oracle_tenant_slots(config)
}

/// Validates the fixed pod-local per-tenant slot caps against their classes.
///
/// Every query holds one slot unit, so each cap is a per-tenant query count.
/// The Interactive cap must admit at least one query and may borrow up to the
/// whole local total, which is the Interactive class maximum. The Analytical cap
/// is zero exactly when the class is disabled, and otherwise lies between one
/// and the class maximum.
///
/// # Errors
///
/// Returns [`BifrostError::Internal`] when either cap cannot admit work in its
/// class or exceeds that class's local maximum.
fn validate_oracle_tenant_slots(config: OracleConfig) -> Result<(), BifrostError> {
    let total_slot_units = config
        .interactive_slots
        .saturating_add(config.analytical_slots);
    if config.tenant_interactive_slots == 0 || config.tenant_interactive_slots > total_slot_units {
        return Err(BifrostError::Internal {
            detail: "Oracle interactive tenant slot limit must admit work within its class"
                .to_owned(),
        });
    }
    let analytical_valid = if config.analytical_slots == 0 {
        config.tenant_analytical_slots == 0
    } else {
        (1..=config.analytical_slots).contains(&config.tenant_analytical_slots)
    };
    if !analytical_valid {
        return Err(BifrostError::Internal {
            detail:
                "Oracle analytical tenant slot limit must be zero or admit one analytical query"
                    .to_owned(),
        });
    }
    Ok(())
}

/// Everything one node needs to compose its Analytical execution handle.
///
/// Grouped rather than passed positionally because every field is either an
/// identity this node signs with or a resource owner the handle must share with
/// the rest of Oracle; naming them at the call site is what keeps the
/// composition auditable.
struct AnalyticalCompositionInputs {
    /// Signing and verifying authority for every stage ticket this node uses.
    authority: Arc<dyn peer::OracleStageAuthority>,
    /// This node's Oracle identity.
    node_id: NodeId,
    /// This node's Oracle fencing token.
    fence: u64,
    /// Reservation owner this node's Analytical graphs charge against.
    reservations: Arc<dispatcher::ReservationRegistry>,
    /// Directory this leader reserves each graph participant's envelope through.
    peer_transports: Option<Arc<dispatcher::OraclePeerTransportDirectory>>,
    /// Immutable peer identity every east-west channel is dialed through.
    peer_tls: crate::cluster::BifrostPeerTls,
    /// The node's warehouse store every stage scan on this node reads through.
    objects: Arc<BifrostIcebergStorage>,
    /// Parquet bytes each distributed scan task reads; `None` keeps upstream's.
    file_scan_bytes_per_task: Option<usize>,
    /// The process workload manager this node's stage work runs on.
    workloads: wyrd_runtime::resources::WorkloadManager,
}

/// Builds one node's Analytical execution handle from its composed owners.
///
/// The egress resolver, the follower ingress, and the leader handle all need
/// the same identity, authority, and resource owners, so they are composed in
/// one place rather than threaded through `Oracle::new`. Nothing here starts
/// work: the returned handle is unreachable from routing until a caller leases
/// an attempt through it.
fn compose_analytical_handle(
    inputs: AnalyticalCompositionInputs,
) -> Arc<analytical::AnalyticalExecutionHandle> {
    let AnalyticalCompositionInputs {
        authority,
        node_id,
        fence,
        reservations,
        peer_transports,
        peer_tls,
        objects,
        file_scan_bytes_per_task,
        workloads,
    } = inputs;
    let supervisor = Arc::new(analytical::AnalyticalSupervisor::new());
    let egress = Arc::new(analytical::AnalyticalStageEgress::new(
        node_id,
        fence,
        ANALYTICAL_STAGE_TICKET_TTL,
        peer_tls.clone(),
    ));
    let worker =
        analytical::AnalyticalStageIngress::new(analytical::AnalyticalStageIngressConfig {
            node_id,
            oracle_fence: fence,
            authority: Arc::clone(&authority),
            supervisor: Arc::clone(&supervisor),
            reservations,
            egress,
            objects,
            workloads,
        });
    Arc::new(analytical::AnalyticalExecutionHandle::new(
        analytical::AnalyticalExecutionOwners {
            worker: Arc::clone(&worker),
            supervisor,
            peer_transports,
        },
        analytical::AnalyticalExecutionConfig {
            node_id,
            oracle_fence: fence,
            ticket_ttl: ANALYTICAL_STAGE_TICKET_TTL,
            peer_tls,
            file_scan_bytes_per_task,
        },
    ))
}

/// Lifetime of every Analytical stage context this node sends.
///
/// Long enough to cover one coordinator-to-follower dispatch on a loaded
/// cluster. Context expiry is checked in addition to the query deadline, never
/// instead of it.
const ANALYTICAL_STAGE_TICKET_TTL: chrono::Duration = chrono::Duration::seconds(30);

include!("oracle_impl.rs");
include!("plan_and_helpers.rs");

#[cfg(test)]
mod tests;

/// The one seam through which Gate reaches an Oracle it does not own.
///
/// Gate owns authentication, admission closure, and the closed request-metric
/// taxonomy for a public SQL query; it does not own role selection. A
/// server-tier implementation may execute locally, forward to a fenced peer, or
/// refuse. Gate treats every outcome identically: it hands the authorized
/// request across and accounts for whatever comes back.
///
/// Typed logical plans are deliberately absent. They are local-only, never
/// forwarded, and carry no Gate request metrics, so routing them through this
/// seam would invent behavior.
#[async_trait::async_trait]
pub trait OracleQueryDispatch: Send + Sync + 'static {
    /// Executes one already-authenticated public SQL request.
    ///
    /// The implementation owns role selection and every retry or fencing
    /// decision it needs; Gate observes only the returned stream or error.
    ///
    /// # Errors
    ///
    /// Returns the stable Bifrost validation, catalog, role, transport,
    /// security, admission, timeout, or execution failure.
    /// [`BifrostError::OracleRoleUnavailable`] means no Oracle was reachable,
    /// whether local or remote.
    async fn dispatch_sql(
        &self,
        context: AuthorizedQueryContext,
        request: wyrd_spec::vala::api::BifrostQueryRequest,
    ) -> Result<OracleQueryStream, BifrostError>;
}
