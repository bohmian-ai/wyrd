//! Local Oracle query owner and deterministic planning primitives.
//!
//! The module keeps query-floor validation, admission classification, and
//! source reconciliation in the Redux crate so later serving adapters cannot
//! bypass the engine's invariants.  IO-backed execution is intentionally
//! composed around these small owners.
use bindings::OracleExecutionLock;
use datafusion::prelude::SessionConfig;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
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
pub(crate) mod fused;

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
#[cfg(test)]
mod dictionary_group_tests;
mod participant_cut;
pub mod peer;
pub mod planner;
#[cfg(test)]
mod prepared_scalar_tests;
mod profile;
#[cfg(any(test, feature = "test-support"))]
pub use profile::{
    ScopedWorkDiagnosticsGuard, ScopedWorkDiagnosticsOffGuard, enable_work_diagnostics_for_test,
    lock_work_diagnostics_off_for_test,
};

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
    use vortex::array::arrays::VarBinView;
    use vortex::array::serde::SerializedArray;
    use vortex::buffer::ByteBuffer;
    use vortex::dtype::{DType, PType};
    use vortex::file::OpenOptionsSessionExt as _;
    use vortex::layout::LayoutRef;
    use vortex::layout::layouts::dict::{Dict, decode_front_coded_utf8_default};
    use vortex::layout::layouts::flat::{Flat, unwrap_flat_segment};
    use vortex::layout::layouts::zoned::Zoned;

    fn find_dict(layout: &LayoutRef) -> Result<Option<LayoutRef>, String> {
        if layout.is::<Dict>() {
            return Ok(Some(layout.clone()));
        }
        for child in layout.children().map_err(|e| e.to_string())? {
            if let Some(found) = find_dict(&child)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    fn collect_flats(layout: &LayoutRef, flats: &mut Vec<LayoutRef>) -> Result<(), String> {
        if layout.is::<Flat>() {
            flats.push(layout.clone());
            return Ok(());
        }
        let children = layout.children().map_err(|e| e.to_string())?;
        if layout.is::<Zoned>() {
            if let Some(data_child) = children.first() {
                collect_flats(data_child, flats)?;
            }
            return Ok(());
        }
        for child in children {
            collect_flats(&child, flats)?;
        }
        Ok(())
    }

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
    let dict_layout = find_dict(&root_children[col_idx])?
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
    collect_flats(&dict_children[0], &mut flats)?;
    if flats.is_empty() {
        return Err(format!(
            "column {col_name:?} DictLayout has zero persisted values leaves"
        ));
    }
    let mut exec_ctx = opened.session().create_execution_ctx();
    let mut values = Vec::new();
    for node in flats {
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
        let decoded = decode_front_coded_utf8_default(leaf, &mut exec_ctx)
            .map_err(|e| format!("decode front-coded dict values: {e}"))?;
        let vbv = decoded
            .as_opt::<VarBinView>()
            .ok_or_else(|| "decoded dict values must be VarBinView".to_owned())?;
        let mask = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut exec_ctx))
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
    }
    Ok(values)
}
mod query_stream;
mod running;
pub(crate) mod spill;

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
pub(crate) mod vortex_engine;
pub(crate) mod vortex_scan;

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
        })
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
        context.served_subject.map_or_else(
            || {
                let verified = wyrd_runtime::delegated_attribution(
                    &context.principal,
                    &context.delegation_chain,
                );
                context
                    .executed_by
                    .map_or(verified, |actor| verified.executed_by(actor))
            },
            |served| wyrd_spec::auth::Attribution::new(served.id, context.principal.id),
        ),
        context
            .served_subject
            .map_or_else(|| context.principal.kind.tag(), |served| served.kind),
        context.permission.to_string(),
        outcome,
    )
    .with_credential_id(context.principal.credential_id)
    .with_detail(detail)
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
    pub peer_tls: Option<dispatcher::BifrostPeerTls>,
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
    peer_tls: dispatcher::BifrostPeerTls,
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

impl Oracle {
    /// Install or clear the request-keyed post-pin pause, releasing any old hold.
    ///
    /// # Errors
    /// Returns an internal error when the test synchronization lock is poisoned.
    #[cfg(feature = "test-support")]
    pub fn bind_preparation_pause_for_test(
        &self,
        pause: Option<Arc<OraclePreparationPause>>,
    ) -> Result<(), BifrostError> {
        let mut current = self
            .preparation_pause
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle preparation pause lock is poisoned".to_owned(),
            })?;
        if let Some(previous) = current.take() {
            previous.release();
        }
        *current = pause;
        Ok(())
    }

    /// Reports whether the injected process shutdown token reached the engine.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn process_shutdown_observed_for_test(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    /// Injects a private Scribe discovery outage for test-tier journeys.
    #[cfg(feature = "test-support")]
    pub fn set_tail_discovery_unavailable_for_test(&self, unavailable: bool) {
        if let Some(discovery) = &self.tail_discovery {
            discovery.set_unavailable_for_test(unavailable);
        }
    }

    /// Arms one refusal of the pinned distributed physical build.
    ///
    /// The refusal is checked immediately before the second
    /// `create_physical_plan` call and returns the same mapped planning error
    /// that call would have returned. It neither replaces nor wraps the pinned
    /// planner, so an armed flag that is still armed afterwards proves the
    /// pinned planner was never reached.
    #[cfg(feature = "test-support")]
    pub fn fail_next_analytical_plan_for_test(&self) {
        self.fail_next_analytical_plan
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Consumes an armed one-shot distributed-planning refusal, if any.
    ///
    /// Compiled only with `test-support`; production planning has no refusal.
    #[cfg(feature = "test-support")]
    fn take_analytical_plan_failure(&self) -> bool {
        self.fail_next_analytical_plan
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Constructs a retained Oracle owner from explicit dependency handles.
    ///
    /// # Errors
    /// Returns [`BifrostError::Internal`] when the configured SQL floor is zero.
    pub fn new(config: OracleBuildConfig) -> Result<Self, BifrostError> {
        validate_oracle_config(config.config)?;
        let planner = OraclePlanner::new(config.config)
            .with_metadata_resources(config.memory.resources.metadata());
        OracleTelemetry::register();
        telemetry::install_query_span_propagation();
        let cluster = Arc::clone(&config.cluster);
        let running_queries = Arc::new(RunningQueryRegistry::new());
        let admission = Arc::new(OracleAdmission::with_config(
            config.local_role,
            !cluster.snapshot().live_oracles().is_empty(),
            admission::OracleAdmissionConfig::from(&config.config),
            config.memory.resources.clone(),
        )?);
        admission.refresh(&cluster.snapshot());
        let shutdown = config.shutdown;
        let ready = Arc::new(AtomicBool::new(false));
        let (maintenance, startup_result) =
            OracleAdmission::start_maintenance(shutdown.clone(), Arc::clone(&ready))?;
        let fragment_dispatcher = config.peer_transports.as_ref().map(|transports| {
            Arc::new(dispatcher::FragmentDispatcher::new(Arc::clone(transports)))
        });
        // Both owners are required together: the authority proves a stage
        // operation, and the peer identity is the only way to deliver one.
        let analytical =
            config
                .stage_authority
                .zip(config.peer_tls)
                .map(|(authority, peer_tls)| {
                    compose_analytical_handle(AnalyticalCompositionInputs {
                        authority,
                        peer_tls,
                        node_id: admission.local_role.key.node_id,
                        fence: admission.local_role.fencing_token,
                        reservations: Arc::clone(&config.reservations),
                        peer_transports: config.peer_transports.as_ref().map(Arc::clone),
                        objects: Arc::clone(config.catalog.objects()),
                        file_scan_bytes_per_task: config.config.file_scan_bytes_per_task,
                        workloads: config.memory.resources.workloads().clone(),
                    })
                });
        Ok(Self {
            planner,
            admission,
            cluster,
            reservations: Arc::clone(&config.reservations),
            running_queries,
            catalog: config.catalog,
            vala: config.vala,
            resources: config.memory.resources,
            tail_discovery: config.tail_discovery,
            #[cfg(feature = "test-support")]
            #[cfg(feature = "test-support")]
            fail_next_analytical_plan: std::sync::atomic::AtomicBool::new(false),
            audit: config.audit,
            fragment_dispatcher,
            analytical,
            shutdown,
            ready,
            startup_result: Mutex::new(Some(startup_result)),
            maintenance: Mutex::new(Some(maintenance)),
            #[cfg(feature = "test-support")]
            preparation_pause: Mutex::new(None),
        })
    }

    /// Borrows the one process-local registry used by execution and lifecycle controls.
    #[must_use]
    pub fn running_queries(&self) -> &Arc<RunningQueryRegistry> {
        &self.running_queries
    }

    /// Returns the production distributed fragment dispatcher when configured.
    #[must_use]
    pub fn fragment_dispatcher(&self) -> Option<Arc<dispatcher::FragmentDispatcher>> {
        self.fragment_dispatcher.as_ref().map(Arc::clone)
    }

    /// Returns this node's Analytical follower ingress, when composed.
    ///
    /// The server mounts the upstream worker service behind
    /// [`AnalyticalStageAuthLayer`] over this owner. It is `None` on a
    /// deployment that supplied no stage authority, in which case no worker
    /// service is mounted at all and the node cannot serve stage operations.
    ///
    /// [`AnalyticalStageAuthLayer`]: analytical_transport::AnalyticalStageAuthLayer
    #[must_use]
    pub fn analytical_worker(&self) -> Option<Arc<analytical::AnalyticalStageIngress>> {
        self.analytical
            .as_ref()
            .map(|handle| Arc::clone(handle.worker()))
    }

    /// Returns this node's Analytical execution handle, when composed.
    ///
    /// Nothing in the query path calls this. It exists so test-support can
    /// drive the distributed path that production routing never selects.
    #[must_use]
    #[cfg(feature = "test-support")]
    pub fn analytical_execution(&self) -> Option<&Arc<analytical::AnalyticalExecutionHandle>> {
        self.analytical.as_ref()
    }

    /// Starts a query through the retained owner.
    ///
    /// # Errors
    ///
    /// Returns stable query, catalog, admission, visibility, audit, timeout, or
    /// execution errors before any public frame is returned.
    pub async fn query_sql(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<OracleQueryStream, BifrostError> {
        let deadline_ms = self.capture_query_deadline(&request)?;
        self.query_sql_with_deadline(context, request, deadline_ms)
            .await
    }

    /// Execute a trusted server-internal query carrying verified ingress time.
    /// Authentication and request/fence validation belong to the calling server.
    ///
    /// # Errors
    /// Returns the same preparation and execution failures as [`Self::query_sql`].
    pub async fn query_sql_with_deadline(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        absolute_deadline_ms: i64,
    ) -> Result<OracleQueryStream, BifrostError> {
        let (request, parsed) = self
            .parse_query(&context, request, absolute_deadline_ms)
            .await?;
        self.query_parsed_with_deadline(context, request, parsed, absolute_deadline_ms)
            .await
    }

    /// Validates and parses one request on a process CPU lane, off the
    /// calling async worker, inside its already-captured deadline.
    ///
    /// An ingress that selects this Oracle in its own process parses here and
    /// hands the result to [`Self::query_parsed_with_deadline`], so the
    /// request is parsed once.
    ///
    /// # Errors
    /// Returns invalid SQL for floor violations and a query timeout when the
    /// deadline passes first; see [`OraclePlanner::parse_query`].
    pub async fn parse_query(
        &self,
        context: &AuthorizedQueryContext,
        request: BifrostQueryRequest,
        absolute_deadline_ms: i64,
    ) -> Result<(BifrostQueryRequest, ParsedQuery), BifrostError> {
        let deadline = DateTime::from_timestamp_millis(absolute_deadline_ms)
            .ok_or(BifrostError::QueryTimeout)
            .and_then(instant_deadline)?;
        self.planner
            .parse_query(
                self.resources.workloads(),
                context.data_tenant_id,
                request,
                deadline,
            )
            .await
    }

    /// Executes a trusted server-internal query from the one parse of its
    /// request, under the verified ingress deadline.
    ///
    /// `parsed` must be the parse of `request`; the caller that parsed it
    /// keeps the two together.
    ///
    /// # Errors
    /// Returns the same preparation and execution failures as [`Self::query_sql`].
    pub async fn query_parsed_with_deadline(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        parsed: ParsedQuery,
        absolute_deadline_ms: i64,
    ) -> Result<OracleQueryStream, BifrostError> {
        let (roster, planned) = self
            .prepare_query_attempt(&context, parsed, absolute_deadline_ms)
            .await?;
        self.run_sql_query(context, request, roster, planned).await
    }

    /// Capture a direct-entry query budget once before any preparation IO.
    ///
    /// # Errors
    /// Returns query timeout if the configured duration cannot form an instant.
    fn capture_query_deadline(&self, request: &BifrostQueryRequest) -> Result<i64, BifrostError> {
        let duration = self.planner.request_deadline(request.deadline_ms);
        let duration =
            chrono::Duration::from_std(duration).map_err(|_| BifrostError::QueryTimeout)?;
        Utc::now()
            .checked_add_signed(duration)
            .map(|deadline| deadline.timestamp_millis())
            .ok_or(BifrostError::QueryTimeout)
    }

    /// Borrows this node's own root-derived Oracle resource capability.
    ///
    /// A physical baseline has to state the grant its query will actually run
    /// under before it runs, and the grant is derived from the live process
    /// resource plan rather than from a constant. Acquiring one envelope from
    /// this capability and reading its grant is the only way to observe the
    /// same arithmetic admission will apply.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub const fn role_resources(&self) -> &OracleResources {
        &self.resources
    }

    /// Returns this node's process-owned Oracle spill directory.
    ///
    /// Terminal-cleanup and qualified-spill evidence needs to assert that an
    /// attempt's temporary files landed inside the node's own disposable child
    /// and nowhere else, which is only checkable against this root. `None`
    /// when this node was composed without a scratch root and cannot spill.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn analytical_spill_root(&self) -> Option<&std::path::Path> {
        self.resources.spill_path()
    }

    /// Leases one Analytical attempt without executing anything.
    ///
    /// Runs production's own preparation, single build, classification, and
    /// admission, then leases the session the distributed plan would execute
    /// through. Nothing runs, so a caller receives an attempt at rest — which is
    /// what makes the fencing and spill orderings observable without racing an
    /// executing graph.
    ///
    /// # Errors
    ///
    /// Returns the same stable query, catalog, visibility, and admission errors
    /// as [`Self::query_sql`], plus [`BifrostError::OracleRoleUnavailable`]
    /// when the statement does not classify as Analytical on this node.
    #[cfg(feature = "test-support")]
    pub async fn lease_analytical_attempt(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<
        (
            datafusion::prelude::SessionContext,
            analytical::AnalyticalAttemptOwnership,
        ),
        BifrostError,
    > {
        let deadline_ms = self.capture_query_deadline(&request)?;
        let (request, parsed) = self.parse_query(&context, request, deadline_ms).await?;
        let (roster, prepared) = self
            .prepare_query_attempt(&context, parsed, deadline_ms)
            .await?;
        let deadline = instant_deadline(roster.deadline())?;
        let ClassifiedAttempt {
            planned,
            retained,
            query_class,
            participant_cut,
            attempt,
        } = self
            .classify_one_build(ClassifyInput {
                context: &context,
                request: &request,
                deadline,
                roster,
                prepared,
                query_telemetry: &mut None,
            })
            .await?;
        let (Some(handle), Some(attempt)) = (self.analytical.as_ref(), attempt) else {
            return Err(BifrostError::OracleRoleUnavailable);
        };
        let (mut admitted, running_query) = self
            .admit_built_attempt(
                &context,
                &planned,
                &participant_cut,
                (query_class, retained.config.target_partitions()),
                deadline,
            )
            .await?;
        let (session, ownership) = handle.lease_session(analytical::AnalyticalLeaseInputs {
            attempt: &attempt,
            cut: &participant_cut,
            context: &context,
            admitted: &mut admitted,
            config: retained.config,
            deadline: tokio::time::Instant::from_std(deadline),
        })?;
        if handle
            .retain_running_query(ownership.key().graph(), running_query)
            .is_err()
            || ownership.retain_admission(admitted).is_err()
        {
            tracing::error!(
                public_query_id = %attempt.public_query_id,
                "Oracle analytical graph refused this query's owners"
            );
        }
        Ok((session, ownership))
    }

    /// Reports this node's graph-lease activations and the leases it still holds.
    ///
    /// Integration-only observable. A distributed plan must charge one envelope
    /// per follower no matter how many stage messages address it, and must
    /// return to zero live leases on every terminal path; neither is visible
    /// from outside the process any other way.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn graph_lease_counts(&self) -> (u64, usize) {
        (
            self.reservations.graph_leases_activated_total(),
            self.analytical
                .as_ref()
                .and_then(|handle| handle.worker().live().ok())
                .map_or(0, |live| live.graphs),
        )
    }

    /// Freezes the class-neutral leader roster and immutable cut for one attempt.
    ///
    /// Returns the pinned plan alongside the roster so a local leader executes
    /// the catalog snapshot it already paid for instead of pinning twice. No
    /// class exists yet: the roster is finalized into a signed participant cut
    /// only once the physical root has been built.
    ///
    /// # Errors
    ///
    /// Returns the same stable validation, readiness, catalog, membership, and
    /// deadline errors as [`Self::query_sql`].
    async fn prepare_query_attempt(
        &self,
        context: &AuthorizedQueryContext,
        ParsedQuery {
            statement, tables, ..
        }: ParsedQuery,
        absolute_deadline_ms: i64,
    ) -> Result<(OracleQueryAttemptRoster, PlannedSqlCut), BifrostError> {
        if !self.is_ready() {
            return Err(BifrostError::OracleRoleUnavailable);
        }
        let wall_deadline = DateTime::from_timestamp_millis(absolute_deadline_ms)
            .ok_or(BifrostError::QueryTimeout)?;
        let duration = wall_deadline
            .signed_duration_since(Utc::now())
            .to_std()
            .map_err(|_| BifrostError::QueryTimeout)?;
        if duration.is_zero() {
            return Err(BifrostError::QueryTimeout);
        }
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or(BifrostError::QueryTimeout)?;
        let attempt_id = QueryId::new(
            uuid::Uuid::parse_str(context.request_id.as_str())
                .map_err(|_| BifrostError::QueryExecutionFailed)?,
        );
        let snapshot = self.cluster.snapshot();
        let profile = profile::QueryProfile::new_if_enabled_with_trace(context.trace_id.as_deref())
            .unwrap_or_else(profile::QueryProfile::disabled_shared);
        let planned = self
            .planner
            .pin_cut(
                context,
                (statement, &tables),
                deadline,
                &self.catalog,
                profile,
            )
            .await?;
        #[cfg(feature = "test-support")]
        let held = self
            .hold_preparation_pause(context, deadline, wall_deadline)
            .await;
        #[cfg(not(feature = "test-support"))]
        let held = Ok(());
        let roster = held.and_then(|()| {
            self.freeze_pinned_attempt(&snapshot, attempt_id, deadline, wall_deadline)
        })?;
        Ok((roster, planned))
    }

    /// Holds a pinned attempt at the test-support post-pin preparation pause.
    ///
    /// The pause is keyed by request identity and bounded by the attempt's
    /// own deadline, so a held query observes the same timeout it would
    /// without the pause. Production builds compile no pause.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when the deadline passes while
    /// held and [`BifrostError::Internal`] for a poisoned pause lock.
    #[cfg(feature = "test-support")]
    async fn hold_preparation_pause(
        &self,
        context: &AuthorizedQueryContext,
        deadline: Instant,
        wall_deadline: DateTime<Utc>,
    ) -> Result<(), BifrostError> {
        let pause = self
            .preparation_pause
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle preparation pause lock is poisoned".to_owned(),
            })?
            .clone();
        if let Some(pause) = pause {
            tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                pause.hold(&context.request_id, wall_deadline.timestamp_millis()),
            )
            .await
            .map_err(|_| BifrostError::QueryTimeout)?;
        }
        Ok(())
    }

    /// Re-checks the deadline, then freezes the class-neutral roster for an
    /// already pinned attempt.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when either deadline has passed
    /// and the roster freeze's own refusal.
    fn freeze_pinned_attempt(
        &self,
        snapshot: &ClusterSnapshot,
        attempt_id: QueryId,
        deadline: Instant,
        wall_deadline: DateTime<Utc>,
    ) -> Result<OracleQueryAttemptRoster, BifrostError> {
        if Instant::now() >= deadline || Utc::now() >= wall_deadline {
            return Err(BifrostError::QueryTimeout);
        }
        self.freeze_roster(snapshot, attempt_id, wall_deadline)
    }

    /// Freezes one attempt roster led by this Oracle from a membership snapshot.
    ///
    /// The snapshot's own age is accepted, since it is the one this node is
    /// already routing with.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::OracleRoleUnavailable`] for any freeze refusal:
    /// stale or conflicting membership, an absent leader, or an elapsed deadline.
    fn freeze_roster(
        &self,
        snapshot: &ClusterSnapshot,
        attempt_id: QueryId,
        wall_deadline: DateTime<Utc>,
    ) -> Result<OracleQueryAttemptRoster, BifrostError> {
        let now = Utc::now();
        let observed_age = now
            .signed_duration_since(snapshot.observed_at())
            .to_std()
            .unwrap_or_default();
        OracleQueryAttemptRoster::freeze(
            snapshot,
            attempt_id,
            self.admission.local_role.key.node_id,
            wall_deadline,
            now,
            observed_age.saturating_add(Duration::from_secs(1)),
        )
        .map_err(|_| BifrostError::OracleRoleUnavailable)
    }

    /// Runs one SQL query's single terminal attempt.
    ///
    /// Every public raw-SQL entry point converges here: the participant cut and
    /// class are already fixed, and this owner runs the sole attempt the query
    /// is allowed. A stale source, a planning failure, or an execution failure
    /// is terminal; nothing repins, rebuilds, or falls back, and the caller may
    /// only submit a new logical query. Gate attaches its own request lifecycle
    /// to the returned stream afterwards rather than through this path.
    ///
    /// # Errors
    /// Returns the same stable query, catalog, admission, visibility, audit,
    /// timeout, or execution errors as [`Self::query_sql`].
    #[tracing::instrument(
        name = "bifrost.oracle.query",
        skip_all,
        fields(
            request_id = %context.request_id,
            query_class = tracing::field::Empty,
            request_node_id = %self.admission.local_role.key.node_id.as_uuid(),
            leader_node_id = %self.admission.local_role.key.node_id.as_uuid(),
            search_role = "oracle"
        )
    )]
    async fn run_sql_query(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        roster: OracleQueryAttemptRoster,
        prepared: PlannedSqlCut,
    ) -> Result<OracleQueryStream, BifrostError> {
        if !self.is_ready() {
            return Err(BifrostError::OracleRoleUnavailable);
        }
        if roster.leader().node_id != self.admission.local_role.key.node_id
            || roster.leader().fencing_token != self.admission.local_role.fencing_token
            || roster.attempt_id().as_uuid().to_string() != context.request_id.as_str()
        {
            return Err(BifrostError::QueryPeerSecurity);
        }
        let deadline = instant_deadline(roster.deadline())?;
        let mut query_telemetry = None;
        self.run_sql_attempt(
            SqlAttemptInput {
                context: &context,
                request: &request,
                deadline,
                roster,
                prepared,
            },
            &mut query_telemetry,
        )
        .await
    }

    /// Derives one candidate's immutable Analytical identity from the attempt.
    ///
    /// Every field is already fixed by the time a candidate exists: the public
    /// identity is this request's own attempt id, and the two digests are the
    /// same aggregate snapshot and permission digests the read decision was
    /// audited under, so a graph registered later cannot describe a different
    /// query than the one that was authorized. The private graph identity is
    /// allocated separately on purpose — a leaked public identity into the
    /// distributed graph, or the reverse, is what the stage authority's
    /// identity isolation exists to refuse.
    ///
    /// Holding a candidate selects nothing. It is discarded unchanged by every
    /// pre-selection refusal.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when a digest input is
    /// outside the bounded audit digest contract.
    fn candidate_attempt_context(
        _context: &AuthorizedQueryContext,
        attempt_id: QueryId,
        planned: &PlannedSqlCut,
    ) -> Result<analytical::AnalyticalAttemptContext, BifrostError> {
        Ok(analytical::AnalyticalAttemptContext {
            public_query_id: analytical::PublicQueryId::from_uuid(attempt_id.as_uuid()),
            datafusion_query_id: analytical::DataFusionQueryId::from_uuid(uuid::Uuid::now_v7()),
            snapshot_digest: aggregate_audit_digest(
                planned.cuts.iter().map(|cut| cut.snapshot_digest.as_str()),
            )?
            .as_str()
            .to_owned(),
            permission_digest: planned.permission_digest.as_str().to_owned(),
        })
    }

    /// Acquires every owner one built plan needs before it may execute.
    ///
    /// Admission, the retained physical projections, and the running-query
    /// registration are acquired together because a failure in any of them must
    /// release the ones already taken. The class is the root-derived one; no
    /// provisional class is ever admitted. The partitions are the ones the
    /// retained root was planned with, so the grant's sessions run its shape.
    ///
    /// # Errors
    ///
    /// Returns the stable admission, projection, or running-query conflict
    /// error, having already released any owner acquired earlier in the
    /// sequence.
    async fn admit_built_attempt(
        &self,
        context: &AuthorizedQueryContext,
        planned: &PlannedSqlCut,
        participant_cut: &OracleQueryAttemptCut,
        (query_class, target_partitions): (QueryClass, usize),
        deadline: Instant,
    ) -> Result<(AdmittedQueryGuard, RunningQueryTerminalOwner), BifrostError> {
        let admission = planned.profile.admission.timer();
        let mut admitted = self
            .admit_sql_query(
                context,
                query_class,
                target_partitions,
                deadline,
                participant_cut.attempt_id(),
            )
            .await?;
        admission.done();
        // Projected before any later transfer, never after: a selected
        // Analytical attempt moves this query's envelope out of the guard and
        // into the graph that owns it, and every physical projection is an
        // exact child split of that same envelope. Deriving them afterwards
        // would ask the guard for resources it no longer holds.
        if let Err(error) = admitted.retain_physical_projections(&planned.cuts) {
            return release_error(deadline, admitted, error, "projection rejection");
        }
        match self.register_running_query(context, query_class, &admitted, participant_cut) {
            Ok(running_query) => Ok((admitted, running_query)),
            Err(error) => release_error(deadline, admitted, error, "running-query rejection"),
        }
    }

    /// Pins one cut, builds one physical root, and derives this attempt's class.
    ///
    /// This is the whole pre-admission half of an attempt, kept together because
    /// no step between them may observe a class that does not yet exist: the
    /// cut is frozen class-neutral, the root is built on the minimum-grant
    /// planning shape, the class is derived from that exact root, and only then
    /// is the participant cut signed with it.
    ///
    /// # Errors
    ///
    /// Returns the stable catalog, planning, or roster error. Every one of them
    /// is terminal. A selection whose cut a captured Scribe proved stale is
    /// not an error: its captures are released, the cut is repinned from
    /// Postgres, and the root rebuilt under the same deadline, all before
    /// admission, so no row of a discarded selection is ever produced. Each
    /// retry is counted on the query's one profile as `selection_retries`.
    async fn classify_one_build(
        &self,
        input: ClassifyInput<'_>,
    ) -> Result<ClassifiedAttempt, BifrostError> {
        let ClassifyInput {
            context,
            request,
            deadline,
            mut roster,
            prepared: mut planned,
            query_telemetry,
        } = input;
        let retained = loop {
            if let Some(retained) = self
                .build_physical_root(context, request, &planned, &mut roster, deadline)
                .await?
            {
                break retained;
            }
            let tables = planned
                .cuts
                .iter()
                .map(|cut| cut.binding.table_ref.clone())
                .collect::<Vec<_>>();
            planned.profile.selection_retries.add(1);
            planned = self
                .planner
                .pin_cut(
                    context,
                    (planned.statement, &tables),
                    deadline,
                    &self.catalog,
                    Arc::clone(&planned.profile),
                )
                .await?;
        };
        let query_class = exec::query_class_for_root(retained.root.as_ref());
        tracing::Span::current().record("query_class", query_class_label(query_class));
        let participant_cut = roster
            .finalize(query_class)
            .map_err(|_| BifrostError::OracleRoleUnavailable)?;
        // Started once across a possible stale retry.
        query_telemetry.get_or_insert_with(|| OracleTelemetry::start_query(query_class));
        let attempt = (query_class == QueryClass::Analytical)
            .then(|| {
                Self::candidate_attempt_context(context, participant_cut.attempt_id(), &planned)
            })
            .transpose()?;
        Ok(ClassifiedAttempt {
            planned,
            retained,
            query_class,
            participant_cut,
            attempt,
        })
    }

    /// Stages the read decision, then binds the pinned sources to the retained plan.
    ///
    /// No leaf can execute before its sources are bound, and none is bound
    /// before the decision that authorizes reading them is staged.
    ///
    /// # Errors
    ///
    /// Returns the stable audit or binding-validation error. Every one of them
    /// settles the sole attempt.
    fn audit_and_bind(
        &self,
        audit: CutAuditInput<'_>,
        retained: &RetainedPhysicalPlan,
        cut_deadline: DateTime<Utc>,
        profile: &profile::QueryProfile,
    ) -> Result<Arc<OracleExecutionLock>, BifrostError> {
        let live = self.live_dispatch(
            audit.context,
            audit.query_class,
            audit.admitted,
            audit.permission_digest,
            audit.deadline,
        );
        audit_and_bind_with(
            self.audit.as_ref(),
            audit,
            retained,
            cut_deadline,
            live,
            profile,
        )
    }

    /// Runs one complete SQL attempt from one build to a settled query stream.
    ///
    /// The order here is the whole contract: the immutable cut is pinned or
    /// reused, one physical root is built through the pinned planner, the class
    /// is read from that root, the frozen roster is finalized and signed with
    /// it, the envelope is admitted, the cut is audited and its live tails
    /// drained, the bindings are published once, and the retained root is
    /// executed exactly once. This is the sole attempt the query is allowed:
    /// any failure it reaches is terminal, and every owner it took is released
    /// before return.
    ///
    /// # Errors
    ///
    /// Returns the stable planning, membership, admission, audit, visibility,
    /// timeout, or execution error that terminated the attempt.
    async fn run_sql_attempt(
        &self,
        input: SqlAttemptInput<'_>,
        query_telemetry: &mut Option<QueryTelemetryGuard>,
    ) -> Result<OracleQueryStream, BifrostError> {
        let SqlAttemptInput {
            context,
            request,
            deadline,
            roster,
            prepared,
        } = input;
        let ClassifiedAttempt {
            planned,
            retained,
            query_class,
            participant_cut,
            attempt,
        } = self
            .classify_one_build(ClassifyInput {
                context,
                request,
                deadline,
                roster,
                prepared,
                query_telemetry,
            })
            .await?;
        let (mut admitted, running_query) = self
            .admit_built_attempt(
                context,
                &planned,
                &participant_cut,
                (query_class, retained.config.target_partitions()),
                deadline,
            )
            .await?;
        if let Some(telemetry) = query_telemetry.as_mut() {
            telemetry.admitted();
        }
        let bound = match self.audit_and_bind(
            CutAuditInput {
                context,
                request,
                cuts: &planned.cuts,
                permission_digest: &planned.permission_digest,
                query_class,
                oracle_count: participant_cut.oracles().len(),
                deadline,
                admitted: &admitted,
            },
            &retained,
            participant_cut.deadline(),
            &planned.profile,
        ) {
            Ok(bound) => bound,
            Err(error) => return release_error(deadline, admitted, error, "source rejection"),
        };
        // Retained here only until execution: an Analytical query moves this
        // owner onto its graph, and what is left is what the stream still owes.
        let mut running_query = Some(running_query);
        let mut execution = match self
            .execute_retained_root(RetainedExecutionInput {
                retained,
                query_class,
                context,
                admitted: &mut admitted,
                participant_cut: &participant_cut,
                deadline,
                analytical: attempt.as_ref(),
                running_query: &mut running_query,
                profile: &planned.profile,
            })
            .await
        {
            Ok(execution) => execution,
            Err(error) => {
                return release_error(deadline, admitted, error, "execution rejection");
            }
        };
        // The terminal reads the one accumulator listing and live leaves record on.
        if let Some(bindings) = bound.get() {
            execution.degraded_sources = Arc::clone(bindings.degraded());
        }
        let settlement = AttemptSettlement::new(deadline, &participant_cut);
        let output = AttemptOutput::new(execution, admitted, running_query);
        let profile = planned
            .profile
            .is_enabled()
            .then(|| Arc::clone(&planned.profile));
        settle_attempt_output(output, settlement, query_telemetry, profile).await
    }

    /// Executes the one retained root, graphless or on the Analytical graph.
    ///
    /// An Interactive root runs on a session built from the admitted runtime and
    /// the retained planning config. An Analytical root transfers the admitted
    /// envelope once into the graph supervisor, publishes participants
    /// immediately before dispatch, and executes through the existing stage
    /// lifecycle. Neither path rebuilds the root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when process pressure keeps the
    /// query paused past its deadline,
    /// [`BifrostError::OracleRoleUnavailable`] when an Analytical root
    /// has no handle or attempt identity, and otherwise the stable admission,
    /// supervisor, reservation, runtime, or `DataFusion` execution error; every
    /// one of them is terminal.
    async fn execute_retained_root(
        &self,
        input: RetainedExecutionInput<'_>,
    ) -> Result<CutExecution, BifrostError> {
        execute_retained_root_with(
            &self.resources,
            self.analytical.as_deref(),
            &self.audit,
            input,
        )
        .await
    }

    /// Binds the admitted query's live Scribe dispatch capability.
    ///
    /// Every live fragment is signed with this one context: the admitted query
    /// identity, this leader's role fence, the tenant, the permission digest
    /// scoped to the pinned tables, and the admission-owned deadline and
    /// cancellation. Absent when this node composed no peer dispatcher, in
    /// which case discovery planned no live leaf either.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when the admitted query
    /// no longer holds its envelope, and [`BifrostError::QueryExecutionFailed`]
    /// when the permission digest cannot be derived.
    fn live_dispatch(
        &self,
        context: &AuthorizedQueryContext,
        query_class: QueryClass,
        admitted: &AdmittedQueryGuard,
        permission_digest: &QueryAuditDigest,
        deadline: Instant,
    ) -> Option<live::LiveDispatch> {
        let dispatcher = self.fragment_dispatcher.as_ref()?;
        Some(live::LiveDispatch::new(
            Arc::clone(dispatcher),
            dispatcher::DispatchContext {
                query_id: admitted.query_id,
                leader_node_id: admitted.leader.node_id,
                leader_fence: admitted.leader.fencing_token,
                tenant_id: context.data_tenant_id.as_uuid(),
                query_class,
                permission_digest: permission_digest.as_str().to_owned(),
                cancellation: admitted.cancellation.clone(),
                deadline: tokio::time::Instant::from_std(deadline),
            },
        ))
    }

    /// Inserts one admitted query against the ingress-captured membership cut.
    ///
    /// # Errors
    /// Returns a stable role or conflict error when the immutable cut cannot be retained,
    /// and [`BifrostError::QueryTimeout`] when the cut's deadline has already passed.
    fn register_running_query(
        &self,
        context: &AuthorizedQueryContext,
        query_class: QueryClass,
        admitted: &AdmittedQueryGuard,
        participant_cut: &OracleQueryAttemptCut,
    ) -> Result<RunningQueryTerminalOwner, BifrostError> {
        let now = Utc::now();
        if admitted.query_id != participant_cut.attempt_id()
            || admitted.leader.node_id != participant_cut.leader().node_id
            || admitted.leader.fencing_token != participant_cut.leader().fencing_token
        {
            return Err(BifrostError::QueryPeerSecurity);
        }
        if participant_cut.deadline() <= now {
            return Err(BifrostError::QueryTimeout);
        }
        let entry = RunningQueryEntry::with_cancellation(
            context.data_tenant_id,
            context.request_id.clone(),
            query_class,
            now,
            participant_cut.clone(),
            admitted.cancellation.clone(),
        );
        if !self.running_queries.insert(entry) {
            return Err(BifrostError::RunningQueryConflict);
        }
        Ok(RunningQueryTerminalOwner::new(
            Arc::clone(&self.running_queries),
            context.data_tenant_id,
            context.request_id.clone(),
        ))
    }

    /// Acquire the local admission owner for one SQL attempt.
    ///
    /// # Errors
    /// Returns the stable admission, timeout, cancellation, or SQL error from
    /// the retained Oracle admission owner.
    async fn admit_sql_query(
        &self,
        context: &AuthorizedQueryContext,
        query_class: QueryClass,
        target_partitions: usize,
        deadline: Instant,
        attempt_id: QueryId,
    ) -> Result<AdmittedQueryGuard, BifrostError> {
        let admitted = self
            .admission
            .admit_for_attempt(
                admission::PreparedAdmission {
                    tenant: context.data_tenant_id,
                    query_class,
                    target_partitions,
                    deadline,
                    cancellation: self.shutdown.child_token(),
                },
                attempt_id,
            )
            .await?;
        Ok(admitted)
    }

    /// Returns whether startup readiness completed and queries may enter admission.
    ///
    /// A composed Analytical half is a third input, not a parallel readiness
    /// state: a node retaining a graph it could not settle still holds that
    /// graph's supervisor guard, reservation residue, and charged envelope, so
    /// it must stop advertising itself even while startup is reconciled and
    /// admission has capacity. An Oracle composed without Analytical remains
    /// governed by the first two predicates alone.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.startup_reconciled()
            && self.admission.is_available()
            && self
                .analytical
                .as_ref()
                .is_none_or(|analytical| analytical.is_healthy())
    }

    /// Publishes a membership snapshot to future local admissions.
    pub fn refresh_membership(&self, snapshot: &ClusterSnapshot) {
        self.admission.refresh(snapshot);
    }

    /// Captures local admission and held peer grants without external IO.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn runtime_inspection(&self) -> OracleRuntimeInspection {
        OracleRuntimeInspection {
            held_grants: self.reservations.held_grants() as u64,
            ..self.admission.runtime_inspection()
        }
    }

    /// Captures every local readiness input without performing network or SQL IO.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn readiness_snapshot(&self) -> OracleReadinessSnapshot {
        OracleReadinessSnapshot {
            startup_reconciled: self.startup_reconciled(),
            live_oracles: self.cluster.snapshot().live_oracles().len(),
            total_slot_units: self.reservations.total_slot_units(),
        }
    }

    /// Reports whether local startup readiness completed before membership activation.
    ///
    /// Server boot uses this dependency-local phase to avoid waiting on
    /// [`Self::is_ready`], which intentionally also requires the later durable
    /// membership activation and immutable snapshot publication.
    #[must_use]
    pub fn startup_reconciled(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.shutdown.is_cancelled()
    }

    /// Awaits the exact startup result before role activation.
    ///
    /// # Errors
    /// Returns the startup task's own failure, a duplicate-wait invariant, or
    /// task loss. Every one of those leaves this Oracle unready.
    pub async fn await_startup(&self) -> Result<(), BifrostError> {
        let receiver = self
            .startup_result
            .lock()
            .map_err(|_| BifrostError::Internal {
                detail: "Oracle startup result lock is poisoned".to_owned(),
            })?
            .take()
            .ok_or_else(|| BifrostError::Internal {
                detail: "Oracle startup result was already consumed".to_owned(),
            })?;
        receiver.await.map_err(|_| BifrostError::Internal {
            detail: "Oracle startup task ended without a result".to_owned(),
        })??;
        Ok(())
    }

    /// Borrows the tenant SQL root retained by the Oracle composition boundary.
    #[must_use]
    pub fn tenant_sql(&self) -> &ValaPostgres {
        &self.vala
    }

    /// Cancels lifecycle maintenance and drains owned cleanup until `deadline`.
    ///
    /// The lifecycle task is aborted at expiry. Dropping this future can leave
    /// local cleanup to guard drop, but
    /// [`Self::begin_shutdown`] has already synchronously rejected new work.
    pub async fn shutdown(&self, deadline: Instant) -> admission::OracleShutdownReport {
        self.begin_shutdown();
        // Before the capacity report, not after. A follower graph holds this
        // node's peer running permit through its lease, and a coordinator that
        // is itself shutting down will never send the message that would
        // release it — so a node that skipped this reports peer capacity still
        // charged for work that can no longer run.
        if let Some(analytical) = self.analytical.as_ref()
            && let Err(error) = analytical.worker().shutdown().await
        {
            tracing::warn!(
                %error,
                "Oracle analytical follower ownership did not release during shutdown"
            );
        }
        // Held grants keep capacity for leaders whose streams may still be
        // open, but no graph can run here any more, so they end now rather
        // than when each leader's stream happens to close.
        let closed = self.reservations.close_all();
        if closed != 0 {
            tracing::debug!(closed, "Oracle shutdown ended held peer grants");
        }
        let report = self.admission.shutdown(deadline).await;
        if report.active_queries != 0 || report.queued_queries != 0 || report.peer_running != 0 {
            tracing::warn!(
                active_queries = report.active_queries,
                queued_queries = report.queued_queries,
                reserved_memory_bytes = report.reserved_memory_bytes,
                peer_running = report.peer_running,
                "Oracle shutdown reached deadline with residual local admission state"
            );
        }
        let maintenance = self
            .maintenance
            .lock()
            .ok()
            .and_then(|mut handle| handle.take());
        if let Some(mut maintenance) = maintenance {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            if tokio::time::timeout(remaining, &mut maintenance)
                .await
                .is_err()
            {
                maintenance.abort();
            }
        }
        report
    }

    /// Cancels Oracle lifecycle work without awaiting cleanup progress.
    ///
    /// This no-await operation is safe at an exhausted process deadline. It
    /// starts no external cleanup and leaves local guard cleanup authoritative.
    pub fn begin_shutdown(&self) {
        self.admission.close();
        self.shutdown.cancel();
    }

    /// Registers every pinned cut as a provider on one planning session.
    ///
    /// Every provider is planning-only: it captures the frozen source identity,
    /// schema, and tenant context, and nothing post-admission. The rows a Fused
    /// query returns arrive later through the execution bindings, so a provider
    /// built here is safe to plan against before the query is admitted.
    ///
    /// Providers start without live routes; the caller sets them once
    /// discovery has listed each table with the logical plan's scope, and
    /// before the physical plan reads them. Returns every registered provider
    /// for that purpose.
    ///
    /// # Errors
    ///
    /// Returns a mapped `DataFusion` error when local hot sources cannot be
    /// resolved or a provider cannot be constructed, and the stable
    /// registration error when a binding cannot be installed.
    async fn build_cut_providers(
        &self,
        context: &AuthorizedQueryContext,
        cuts: &[PinnedSealedTable],
        default_catalog: &str,
        default_schema: &str,
    ) -> Result<(Vec<Arc<OracleTableProvider>>, session::QueryCatalogList), BifrostError> {
        let mut registered = Vec::with_capacity(cuts.len());
        let mut entries: Vec<(String, String, String, Arc<dyn TableProvider>)> =
            Vec::with_capacity(cuts.len());
        for cut in cuts {
            let table_name = cut.binding.table_ref.fqn();
            let schema_name = cut
                .binding
                .logical_namespace
                .strip_prefix("bifrost.")
                .filter(|name| !name.is_empty())
                .ok_or(BifrostError::QueryExecutionFailed)?;
            let hot_files = self.local_hot_sources(cut)?;
            tracing::debug!(
                target: "wyrd::oracle::planning",
                table = %cut.binding.table_ref.fqn(),
                iceberg_files = cut.iceberg_files.len(),
                hot_files = cut.hot_files.len(),
                "oracle cut provider registration"
            );
            let provider = Arc::new(
                OracleTableProvider::try_new(OracleTableInputs {
                    table: cut.iceberg_table.clone(),
                    cached_snapshot: Some(Arc::clone(&cut.cached_snapshot)),
                    objects: Arc::clone(self.catalog.objects()),
                    hot_files,
                    context: context.clone(),
                    table_name: table_name.clone(),
                    live: None,
                })
                .await
                .map_err(|error| map_datafusion_error(&error))?,
            );
            entries.push((
                schema_name.to_owned(),
                cut.binding.table_name.clone(),
                table_name,
                Arc::clone(&provider) as Arc<dyn TableProvider>,
            ));
            registered.push(provider);
        }
        let catalogs =
            session::QueryCatalogList::from_tables(default_catalog, default_schema, entries);
        Ok((registered, catalogs))
    }

    /// Resolves leader-local hot file locations for one pinned cut.
    ///
    /// # Errors
    ///
    /// Returns metadata mismatch for process-size overflow or an invalid bound path.
    fn local_hot_sources(
        &self,
        cut: &PinnedSealedTable,
    ) -> Result<Vec<HotFileSource>, BifrostError> {
        cut.hot_files
            .iter()
            .map(|file| {
                let size_bytes = usize::try_from(file.file_size).map_err(|_| {
                    BifrostError::MetadataMismatch {
                        detail: "hot file size exceeds process bounds".to_owned(),
                    }
                })?;
                Ok(HotFileSource {
                    location: self
                        .catalog
                        .object_location(&cut.binding, &file.file_path)
                        .map_err(BifrostCatalogError::into_public)?,
                    size_bytes,
                    row_count: u64::try_from(file.row_count).ok(),
                    event_time:
                        crate::catalog::event_time::EventTimeStatistics::from_catalog_timestamps(
                            file.min_event_time,
                            file.max_event_time,
                        ),
                })
            })
            .collect()
    }

    /// Builds the one physical root this query will execute.
    ///
    /// Providers are registered on a planning-only session, the statement is
    /// lowered to its optimized logical plan, and only then are live Scribe
    /// streams listed, each with the scope (projected columns and filters)
    /// the plan reads from its table. The bytes the plan's scans read —
    /// published row groups its filters keep, hot files, and the listed live
    /// bytes — then narrow the pod's CPU- and locality-derived partitions
    /// (see [`crate::scan_sizing::OraclePartitioning::scan_partitions`]), so a small scan
    /// runs as one stream and a large one keeps every core. The physical root
    /// is shaped once with that count, and the grant carries the same count,
    /// so a later grant sizes only its memory ceiling. When this node composed
    /// the Analytical owners the build runs through the pinned distributed
    /// planner, which is what lets the root come back as a `DistributedExec`;
    /// the class is then read from that root alone. That planner's settings are
    /// installed before the one logical optimizer pass, because they decide
    /// how subqueries are lowered for the physical build; its worker set is
    /// bound after live discovery, which may refreeze the roster.
    ///
    /// Nothing here admits, reserves, publishes, or reads a row. The planning
    /// session is dropped as soon as the root and its config are retained.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryAdmissionRejected`] when this pod's CPU
    /// shape cannot be read, [`BifrostError::QueryTimeout`] when the deadline
    /// passes during planning, the stable listing errors of
    /// [`Self::discover_live_routes`], or the mapped planning failure, which
    /// is terminal for this query. `Ok(None)` reports a selection whose cut a
    /// captured Scribe proved stale by reporting a higher publication revision
    /// for its node: the stale cuts are evicted from the node's cut cache, the
    /// captures are released, and the caller repins from Postgres.
    async fn build_physical_root(
        &self,
        context: &AuthorizedQueryContext,
        request: &BifrostQueryRequest,
        planned: &PlannedSqlCut,
        roster: &mut OracleQueryAttemptRoster,
        deadline: Instant,
    ) -> Result<Option<RetainedPhysicalPlan>, BifrostError> {
        let cuts = planned.cuts.as_slice();
        let cap = self.admission.session_partitions(planned.local_ratio)?;
        let explanation = Explanation::of(&planned.statement);
        let template_eligible = |roster: &OracleQueryAttemptRoster| {
            (self.analytical.is_none() || roster.oracles().len() <= 1)
                && explanation.is_none()
                && cuts.iter().all(|cut| cut.hot_files.is_empty())
        };
        let build_physical_key_parts = || {
            (
                planner::CacheableQueryParam::from_slice(&request.params),
                cuts.iter()
                    .map(|cut| {
                        (
                            cut.table_uid,
                            cut.iceberg_table.metadata().current_schema_id(),
                            cut.iceberg_table.metadata().current_snapshot_id(),
                        )
                    })
                    .collect::<Vec<_>>(),
                planner::VerificationRowScope::for_query(context, cuts),
            )
        };
        let physical_key_parts = template_eligible(roster).then(build_physical_key_parts);
        let mut probed_live = None;
        if let Some((ref params, ref snapshots, ref verification_scope)) = physical_key_parts
            && let Some(cached) =
                self.planner
                    .get_physical_plan_ref(&planner::PhysicalPlanCacheKeyRef {
                        tenant_id: context.data_tenant_id,
                        sql: &request.sql,
                        params,
                        snapshots,
                        verification_scope,
                        partition_cap: cap,
                    })
        {
            // Every statement selects its own sources: a template hit still
            // captures each frozen Scribe, so rows acknowledged since the
            // template was built are never skipped.
            let live = if self.tail_discovery.is_none() {
                LiveDiscovery::default()
            } else {
                let listing = planned.profile.scribe_listing.timer();
                let live = self
                    .discover_live_routes(
                        roster,
                        cuts,
                        LiveListingScopes::Cached(&cached.template.listing_scopes),
                        deadline,
                    )
                    .await?;
                listing.done();
                live
            };
            if !live.stale.is_empty() {
                for table in &live.stale {
                    self.catalog.evict_cut(context.data_tenant_id, table);
                }
                tracing::debug!(
                    tables = live.stale.len(),
                    "Oracle discards a selection whose cut predates a Scribe's publication"
                );
                return Ok(None);
            }
            // Re-evaluate template eligibility against the final frozen roster:
            // live discovery may have refrozen membership and introduced new
            // Oracle workers, which must take the cold Analytical path rather
            // than restoring an old single-Oracle local template.
            let still_eligible = template_eligible(roster);
            let no_live_routes = live.tables.values().all(|routes| routes.routes.is_empty());
            if still_eligible && no_live_routes {
                if cached.template.touches_gateway_payload
                    && !context
                        .principal
                        .effective_permissions
                        .contains(&Permission::gateway_payload_read())
                {
                    tracing::warn!(
                        request_id = %context.request_id,
                        "Oracle refused a cached query reaching gateway payload columns without payload-read authority"
                    );
                    return Err(BifrostError::QueryForbidden);
                }
                if let Ok(root) = restore_cached_physical_plan(
                    &cached.template,
                    self.catalog.objects(),
                    context.data_tenant_id,
                ) {
                    metrics::counter!("oracle_query_row_groups_sized_total")
                        .increment(cached.template.sized_row_groups);
                    #[cfg(feature = "test-support")]
                    record_physical_build(&roster.fingerprint());
                    #[cfg(feature = "test-support")]
                    PHYSICAL_TEMPLATE_RESTORES.fetch_add(1, Ordering::SeqCst);
                    let shape = crate::resources::OracleSessionShape::new(cap);
                    let mut config = shape
                        .session_config()
                        .with_extension(Arc::new(OracleExecutionLock::new()));
                    if let Some(cache) = self.catalog.objects().storage().decoded_onpair_cache() {
                        config = config.with_extension(Arc::clone(cache));
                    }
                    if let Some(cache) = self.catalog.objects().storage().immutable_file_cache() {
                        config = config.with_extension(Arc::clone(cache));
                    }
                    config.options_mut().execution.target_partitions =
                        cached.template.target_partitions;
                    return Ok(Some(RetainedPhysicalPlan {
                        config,
                        root,
                        analyze: false,
                        live_listing_lost: live.listing_lost,
                    }));
                }
            }
            // Live routes appeared or restore failed: evict the persisted-only
            // entry so subsequent queries during active ingest do not repeat
            // this probe; carry the discovery and deadline into fresh planning.
            if still_eligible || !no_live_routes {
                self.planner
                    .invalidate_physical_plan_ref(&planner::PhysicalPlanCacheKeyRef {
                        tenant_id: context.data_tenant_id,
                        sql: &request.sql,
                        params,
                        snapshots,
                        verification_scope,
                        partition_cap: cap,
                    });
            }
            probed_live = Some((cached.template.listing_scopes.clone(), live));
        }
        let shape = crate::resources::OracleSessionShape::new(cap);
        // Installed empty before any planning happens. The lock owns no runtime
        // and no memory; it is the one place a planned leaf's concrete source,
        // grant, and drained batches arrive once, after admission.
        let mut config = shape
            .session_config()
            .with_extension(Arc::new(OracleExecutionLock::new()));
        if let Some(cache) = self.catalog.objects().storage().decoded_onpair_cache() {
            config = config.with_extension(Arc::clone(cache));
        }
        if let Some(cache) = self.catalog.objects().storage().immutable_file_cache() {
            config = config.with_extension(Arc::clone(cache));
        }
        let default_catalog = config.options().catalog.default_catalog.clone();
        let default_schema = config.options().catalog.default_schema.clone();
        let providers = planned.profile.provider_setup.timer();
        let (registered, catalogs) = self
            .build_cut_providers(context, cuts, &default_catalog, &default_schema)
            .await?;
        let state = session::OracleSessionTemplate::shared()
            .session_with_catalog(config, Arc::new(catalogs));
        // One session plans the query from its logical plan to its physical
        // root, so the logical optimizer runs once, under the settings of the
        // planner that builds the root.
        let planning = SessionContext::new_with_state(match self.analytical.as_ref() {
            Some(handle) => handle.planning_state(state)?,
            None => state,
        });
        providers.done();
        let logical_planning = planned.profile.physical_planning.timer();
        let (logical, logical_cacheable) = Self::before_deadline(
            deadline,
            Self::plan_logical_cached(
                &planning,
                context,
                &planned.statement,
                &request.params,
                Some(LogicalPlanCacheContext {
                    planner: &self.planner,
                    sql: &request.sql,
                    cuts,
                    registered: &registered,
                    is_distributed: self.analytical.is_some(),
                }),
            ),
        )
        .await?
        .map_err(|OracleExecutionError::Public(error)| error)?;
        logical_planning.done();
        let scans = sizing::OracleScans::collect(&logical);
        let live = if let Some((probed_scopes, live)) = probed_live
            && scans.snapshot_listing_scopes(cuts) == probed_scopes
        {
            live
        } else {
            let listing = planned.profile.scribe_listing.timer();
            let live = self
                .discover_live_routes(roster, cuts, LiveListingScopes::Planned(&scans), deadline)
                .await?;
            listing.done();
            live
        };
        if !live.stale.is_empty() {
            for table in &live.stale {
                self.catalog.evict_cut(context.data_tenant_id, table);
            }
            tracing::debug!(
                tables = live.stale.len(),
                "Oracle discards a selection whose cut predates a Scribe's publication"
            );
            return Ok(None);
        }
        for provider in &registered {
            if let Some(routes) = live.tables.get(provider.table()) {
                provider.set_live(routes.clone());
            }
        }
        let sizing = planned.profile.scan_sizing.timer();
        let scanned = Self::before_deadline(deadline, scans.scan_size(&planning.state()))
            .await?
            .map_err(|error| map_datafusion_error(&error))?;
        // Read beside `oracle_query_row_groups_scanned_total`: sizing that
        // keeps far more row groups than the scan reads has lost its pruning.
        metrics::counter!("oracle_query_row_groups_sized_total").increment(scanned.row_groups);
        let target_partitions = self
            .admission
            .partitioning()
            .scan_partitions(scanned.bytes, cap);
        planning
            .state_ref()
            .write()
            .config_mut()
            .options_mut()
            .execution
            .target_partitions = target_partitions;
        sizing.done();
        tracing::debug!(
            target: "wyrd::oracle::planning",
            scanned_bytes = scanned.bytes,
            sized_row_groups = scanned.row_groups,
            target_partitions,
            cap,
            "Oracle sized the query's partitions from its scanned bytes"
        );
        #[cfg(feature = "test-support")]
        record_physical_build(&roster.fingerprint());
        if let Some(handle) = self.analytical.as_ref() {
            handle.bind_planning_workers(&planning, roster.oracles())?;
        }
        #[cfg(feature = "test-support")]
        if self.take_analytical_plan_failure() {
            return Err(BifrostError::QueryExecutionFailed);
        }
        let physical_planning = planned.profile.physical_planning.timer();
        // Planning reads manifests and Parquet footers, so it runs under the
        // query deadline like every other read.
        let mut root = Self::before_deadline(deadline, Self::plan_physical(&planning, &logical))
            .await?
            .map_err(|error| map_query_planning_error(&error))?;
        physical_planning.done();
        root = fused::fuse_vortex_plans(root);
        if template_eligible(roster)
            && logical_cacheable
            && !scans.had_cold_sizing()
            && live.tables.values().all(|routes| routes.routes.is_empty())
            && let Some(template) = prepare_cached_physical_plan(
                &root,
                scans.snapshot_listing_scopes(cuts),
                target_partitions,
                scanned.row_groups,
                plan_reaches_gateway_payload(&logical),
            )
            && let Ok(restored) = restore_cached_physical_plan(
                &template,
                self.catalog.objects(),
                context.data_tenant_id,
            )
        {
            // Never execute `template.plan`: run the freshly restored instance
            // so cached templates never retain mutable operator state or
            // per-query memory reservations.
            let (params, snapshots, verification_scope) =
                physical_key_parts.unwrap_or_else(build_physical_key_parts);
            let phys_key = planner::PhysicalPlanCacheKey {
                tenant_id: context.data_tenant_id,
                sql: request.sql.clone(),
                params,
                snapshots,
                verification_scope,
                partition_cap: cap,
            };
            self.planner.put_physical_plan(phys_key, template);
            root = restored;
        }
        Ok(Some(RetainedPhysicalPlan {
            config: planning.copied_config(),
            root: match explanation {
                Some(Explanation::Plan) => Explanation::plan_root(&logical, root.as_ref()),
                _ => root,
            },
            analyze: explanation == Some(Explanation::Analyze),
            live_listing_lost: live.listing_lost,
        }))
    }

    /// Runs one planning step under the query deadline.
    ///
    /// A plain `fn` rather than an `async fn`: an `async fn` would hold `step`
    /// as an argument and again inside the `Timeout` it is moved into, so the
    /// caller's future would store the step twice.
    ///
    /// # Errors
    ///
    /// The returned future yields [`BifrostError::QueryTimeout`] when the
    /// deadline passes first.
    fn before_deadline<T>(
        deadline: Instant,
        step: impl std::future::Future<Output = T>,
    ) -> impl std::future::Future<Output = Result<T, BifrostError>> {
        futures_util::FutureExt::map(
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), step),
            |outcome| outcome.map_err(|_| BifrostError::QueryTimeout),
        )
    }

    /// Lists every pinned table's reported Scribe streams before physical
    /// planning, each table under the scope `scans` reads from it, so every
    /// route carries the live bytes the query will scan.
    ///
    /// Discovery lists exactly the attempt's frozen Scribe roster; its routes
    /// name exact Scribe incarnations and writer epochs and retain no rows. A
    /// stale-epoch answer means the roster itself is stale, so the attempt
    /// restarts once before any row: the roster is refrozen from a refreshed
    /// membership snapshot and every table is listed again against it, never
    /// mixing nodes from two cuts. A Scribe that is unavailable, or still stale
    /// on the refrozen roster, is known live-source loss: that table's live
    /// sources are omitted and the query is `Degraded`. Every other listing
    /// failure reveals a credential, tenant, binding, or state fault and fails
    /// the query. A node without discovery or a peer dispatcher plans no live
    /// source at all.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTimeout`] when the deadline has elapsed,
    /// [`BifrostError::QueryVisibilityUnavailable`] when a pinned table has no
    /// wire binding, [`BifrostError::OracleRoleUnavailable`] when the roster
    /// cannot be refrozen, [`BifrostError::QueryPeerSecurity`] when listing is
    /// refused for credential, tenant, or binding reasons, and
    /// [`BifrostError::QueryExecutionFailed`] for any other listing fault.
    async fn discover_live_routes(
        &self,
        roster: &mut OracleQueryAttemptRoster,
        cuts: &[PinnedSealedTable],
        scopes: LiveListingScopes<'_>,
        deadline: Instant,
    ) -> Result<LiveDiscovery, BifrostError> {
        let (Some(discovery), Some(_)) = (
            self.tail_discovery.as_ref(),
            self.fragment_dispatcher.as_ref(),
        ) else {
            return Ok(LiveDiscovery::default());
        };
        if let Some(discovered) = self
            .list_live_routes(discovery, roster, (cuts, scopes), deadline, false)
            .await?
        {
            return Ok(discovered);
        }
        tracing::info!("Oracle restarts live discovery once on a refrozen Scribe roster");
        *roster = self.refreeze_roster(roster).await?;
        self.list_live_routes(discovery, roster, (cuts, scopes), deadline, true)
            .await?
            .ok_or(BifrostError::QueryExecutionFailed)
    }

    /// Lists every pinned table once against one frozen roster, each under
    /// its scope in `scopes`.
    ///
    /// Returns `Ok(None)` when a Scribe answered with a stale identity and
    /// `stale_is_loss` is false, which asks the caller to refreeze and restart;
    /// with `stale_is_loss` a stale answer is recorded as listing loss instead.
    ///
    /// # Errors
    ///
    /// Returns the same stable errors as [`Self::discover_live_routes`], except
    /// roster refreeze failure.
    async fn list_live_routes(
        &self,
        discovery: &Arc<dyn TailStreamDiscovery>,
        roster: &OracleQueryAttemptRoster,
        (cuts, scopes): (&[PinnedSealedTable], LiveListingScopes<'_>),
        deadline: Instant,
        stale_is_loss: bool,
    ) -> Result<Option<LiveDiscovery>, BifrostError> {
        let mut discovered = LiveDiscovery::default();
        for cut in cuts {
            let binding = tail_discovery::wire_binding(cut)?;
            let default_scope;
            let owned_scope;
            let scope: &crate::scan_sizing::ScanScope = match scopes {
                LiveListingScopes::Planned(scans) => {
                    owned_scope = scans.listing_scope(&cut.binding.table_ref.fqn());
                    &owned_scope
                }
                LiveListingScopes::Cached(cached_scopes) => {
                    let table_fqn = cut.binding.table_ref.fqn();
                    if let Some((_, scope)) =
                        cached_scopes.iter().find(|(fqn, _)| fqn == &table_fqn)
                    {
                        scope
                    } else {
                        default_scope = crate::scan_sizing::ScanScope::default();
                        &default_scope
                    }
                }
            };
            let discovered_tail = match discovery
                .discover(
                    &binding,
                    scope,
                    roster.scribes(),
                    roster.attempt_id().as_uuid(),
                    deadline,
                )
                .await
            {
                Ok(discovered_tail) => discovered_tail,
                Err(_) if Instant::now() >= deadline => {
                    return Err(BifrostError::QueryTimeout);
                }
                Err(TailReadError::StaleIdentity) if !stale_is_loss => return Ok(None),
                Err(error @ (TailReadError::Unavailable { .. } | TailReadError::StaleIdentity)) => {
                    tracing::warn!(
                        table = %binding.table,
                        ?error,
                        "Oracle omits live sources for a table whose streams could not be listed"
                    );
                    discovered.listing_lost = true;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        table = %binding.table,
                        ?error,
                        "Oracle fails a query whose live stream listing was refused"
                    );
                    return Err(match error {
                        TailReadError::DeadlineElapsed => BifrostError::QueryTimeout,
                        TailReadError::Authorization { .. } | TailReadError::Binding => {
                            BifrostError::QueryPeerSecurity
                        }
                        _ => BifrostError::QueryExecutionFailed,
                    });
                }
            };
            if discovered_tail.revisions.iter().any(|(node_id, revision)| {
                *revision > cut.publication_revisions.get(node_id).copied().unwrap_or(0)
            }) {
                discovered.stale.push(cut.binding.table_ref.clone());
            }
            let routes = discovered_tail.routes;
            if routes.is_empty() {
                continue;
            }
            let mut captures = Vec::<(OracleQueryParticipant, uuid::Uuid)>::new();
            for route in &routes {
                if !captures.iter().any(|(_, id)| *id == route.capture_id)
                    && let Some(scribe) = roster
                        .scribes()
                        .iter()
                        .find(|scribe| scribe.node_id == route.stream.node_id)
                {
                    captures.push((scribe.clone(), route.capture_id));
                }
            }
            // Owned before any fallible step, so an error below releases them.
            let captures = Arc::new(live::LiveCaptures::new(
                Arc::clone(discovery),
                binding.clone(),
                roster.attempt_id().as_uuid(),
                captures,
                deadline,
            ));
            let routes = routes
                .into_iter()
                .map(|route| {
                    let endpoint = roster
                        .scribes()
                        .iter()
                        .find(|scribe| scribe.node_id == route.stream.node_id)
                        .map(|scribe| scribe.endpoint.clone())
                        .ok_or(BifrostError::QueryExecutionFailed)?;
                    Ok(live::LiveScribeRoute {
                        node_id: route.stream.node_id,
                        writer_epoch: route.stream.writer_epoch,
                        endpoint,
                        time_partition: route.time_partition,
                        bytes: route.bytes,
                        capture_id: route.capture_id,
                    })
                })
                .collect::<Result<Vec<_>, BifrostError>>()?;
            discovered.tables.insert(
                cut.binding.table_ref.fqn(),
                live::LiveTableRoutes {
                    binding,
                    routes,
                    captures,
                },
            );
        }
        Ok(Some(discovered))
    }

    /// Freezes a replacement roster for the same attempt from fresh membership.
    ///
    /// The attempt identity, leader, and deadline are kept; only membership is
    /// reread, so the replacement names the Scribe incarnations serving now.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::OracleRoleUnavailable`] when membership cannot be
    /// refreshed or the refreshed snapshot cannot freeze a roster for this
    /// leader before the deadline.
    async fn refreeze_roster(
        &self,
        roster: &OracleQueryAttemptRoster,
    ) -> Result<OracleQueryAttemptRoster, BifrostError> {
        self.cluster
            .refresh_snapshot()
            .await
            .map_err(|_| BifrostError::OracleRoleUnavailable)?;
        self.freeze_roster(
            &self.cluster.snapshot(),
            roster.attempt_id(),
            roster.deadline(),
        )
    }

    /// Lowers one validated statement to its authorized, optimized logical plan.
    ///
    /// The statement is cloned, never consumed, so a stale-selection rebuild
    /// lowers the same unbound statement against its fresh providers and
    /// parameter bindings.
    ///
    /// `params[i]` replaces placeholder `$(i + 1)` as a literal in the logical
    /// plan before optimization, so a bound value is data and never SQL text,
    /// and the optimizer's type coercion widens it to the compared column.
    /// A placeholder without a value is a planning refusal.
    ///
    /// # Errors
    ///
    /// Returns a repairable invalid-query refusal carrying the planner's
    /// message for typed SQL, schema, or unsupported-feature errors, however
    /// `DataFusion` wraps or collects them. Other planning failures retain
    /// their stable public mapping without exposing dependency diagnostics.
    ///
    /// The optimized plan passes the payload-column gate before it is
    /// returned, so a projection or filter reaching `bifrost.gateway.calls`
    /// payload content without payload-read authority never becomes
    /// executable. Before optimization, [`restrict_verification_rows`]
    /// limits every managed verification scan to the reader's visible rows.
    #[cfg(test)]
    async fn plan_logical(
        session: &SessionContext,
        context: &AuthorizedQueryContext,
        statement: &DfStatement,
        params: &[QueryParam],
    ) -> Result<datafusion::logical_expr::LogicalPlan, OracleExecutionError> {
        Self::plan_logical_cached(session, context, statement, params, None)
            .await
            .map(|(plan, _)| plan)
    }

    /// Lowers `statement` to an optimized, authorized `LogicalPlan`, reusing a
    /// cached post-optimization or pre-bind template from `OraclePlanner` when
    /// `cache_ctx` is provided and rebinding every `TableScan::source` to the
    /// current cut's providers.
    ///
    /// Returns `(plan, cacheable)`, where `cacheable` is `true` only when the
    /// pre-optimization plan contained no volatile or stable scalar functions
    /// (such as `now()` or `random()`) whose results depend on execution time
    /// or call site.
    ///
    /// # Errors
    ///
    /// Returns [`OracleExecutionError`] when SQL lowering, parameter binding,
    /// or logical optimization fails (mapped via `map_sql_planning_error`),
    /// when managed-table row restrictions cannot be applied, or when
    /// `authorize_payload_columns` rejects an unauthorized payload column.
    async fn plan_logical_cached(
        session: &SessionContext,
        context: &AuthorizedQueryContext,
        statement: &DfStatement,
        params: &[QueryParam],
        cache_ctx: Option<LogicalPlanCacheContext<'_>>,
    ) -> Result<(datafusion::logical_expr::LogicalPlan, bool), OracleExecutionError> {
        let opt_key = cache_ctx
            .as_ref()
            .map(|ctx| planner::OptimizedLogicalPlanCacheKey {
                tenant_id: context.data_tenant_id,
                sql: ctx.sql.to_owned(),
                params: planner::CacheableQueryParam::from_slice(params),
                tables: ctx
                    .cuts
                    .iter()
                    .map(|cut| {
                        (
                            cut.table_uid,
                            cut.iceberg_table.metadata().current_schema_id(),
                        )
                    })
                    .collect(),
                verification_scope: planner::VerificationRowScope::for_query(context, ctx.cuts),
                is_distributed: ctx.is_distributed,
            });
        if let (Some(ctx), Some(key)) = (&cache_ctx, &opt_key)
            && let Some(template) = ctx.planner.get_optimized_logical_plan(key)
            && let Some(rebound) =
                rebind_logical_plan_sources(template.plan.clone(), ctx.registered)
        {
            authorize_payload_columns(context, &rebound)?;
            return Ok((rebound, true));
        }

        let plan = if let Some(LogicalPlanCacheContext {
            planner,
            sql,
            cuts,
            registered,
            ..
        }) = &cache_ctx
        {
            let key: planner::LogicalPlanCacheKey = (
                (*sql).to_owned(),
                cuts.iter()
                    .map(|cut| {
                        (
                            cut.table_uid,
                            cut.iceberg_table.metadata().current_schema_id(),
                        )
                    })
                    .collect(),
            );
            if let Some(template) = planner.get_logical_plan(&key)
                && let Some(rebound) =
                    rebind_logical_plan_sources(template.plan.clone(), registered)
            {
                rebound
            } else {
                let built = session
                    .state()
                    .statement_to_plan(explained_select(statement).clone())
                    .await
                    .map_err(|error| map_sql_planning_error(&error))?;
                if let Some(template) = strip_logical_plan_sources(built.clone()) {
                    planner.put_logical_plan(key, template);
                }
                built
            }
        } else {
            session
                .state()
                .statement_to_plan(explained_select(statement).clone())
                .await
                .map_err(|error| map_sql_planning_error(&error))?
        };
        // Check volatility before logical optimization folds `now()` /
        // `current_timestamp()` into timestamp literals.
        let cacheable = logical_plan_is_cacheable(&plan);
        let plan = restrict_verification_rows(context, plan)?;
        let frame = session
            .execute_logical_plan(plan)
            .await
            .and_then(|frame| frame.with_param_values(bind_values(params)))
            .map_err(|error| map_sql_planning_error(&error))?;
        let plan = frame
            .into_optimized_plan()
            .map_err(|error| map_sql_planning_error(&error))?;
        authorize_payload_columns(context, &plan)?;
        if cacheable
            && let (Some(ctx), Some(key)) = (&cache_ctx, opt_key)
            && let Some(stripped) = strip_logical_plan_sources(plan.clone())
        {
            ctx.planner.put_optimized_logical_plan(key, stripped);
        }
        Ok((plan, cacheable))
    }

    /// Builds the physical root of `logical`, a plan [`Self::plan_logical_cached`]
    /// already optimized and authorized, through `session`'s registered
    /// query planner.
    ///
    /// `SessionState::create_physical_plan` would optimize the plan again; the
    /// planner is called directly so the logical optimizer runs once per query
    /// and the plan the payload gate inspected is the plan that executes. The
    /// physical optimizer still runs inside the planner.
    ///
    /// # Errors
    ///
    /// Returns the planner's `DataFusion` error unchanged.
    async fn plan_physical(
        session: &SessionContext,
        logical: &datafusion::logical_expr::LogicalPlan,
    ) -> datafusion::error::Result<Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
        let state = session.state();
        state
            .query_planner()
            .create_physical_plan(logical, &state)
            .await
    }
}

/// Borrowed inputs for looking up and rebinding a cached pre-bind or
/// post-optimization `LogicalPlan` template.
struct LogicalPlanCacheContext<'a> {
    /// Planner owning the bounded logical-plan template caches.
    planner: &'a OraclePlanner,
    /// Validated SQL text used as part of the cache key.
    sql: &'a str,
    /// Pinned table cuts supplying `(TableUid, current_schema_id)` keys.
    cuts: &'a [PinnedSealedTable],
    /// Current cut's `OracleTableProvider`s to rebind into `TableScan::source`.
    registered: &'a [Arc<OracleTableProvider>],
    /// Whether distributed planner settings were active for this session.
    is_distributed: bool,
}

/// Returns whether `plan` (including subqueries) contains only immutable
/// scalar functions, making its post-optimization form safe to cache across
/// executions.
///
/// `Stable` functions such as `now()` / `current_timestamp()` and `Volatile`
/// functions such as `random()` / `uuid()` depend on the execution timestamp
/// or call site and must never be frozen into a cached plan.
fn logical_plan_is_cacheable(plan: &datafusion::logical_expr::LogicalPlan) -> bool {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::logical_expr::{Expr, Volatility};

    let mut cacheable = true;
    let _ = plan.apply_with_subqueries(|node| {
        let _ = node.apply_expressions(|expr| {
            let _ = expr.apply(|sub| {
                if let Expr::ScalarFunction(func) = sub
                    && func.func.signature().volatility != Volatility::Immutable
                {
                    cacheable = false;
                    return Ok(TreeNodeRecursion::Stop);
                }
                Ok(TreeNodeRecursion::Continue)
            });
            Ok(if cacheable {
                TreeNodeRecursion::Continue
            } else {
                TreeNodeRecursion::Stop
            })
        });
        Ok(if cacheable {
            TreeNodeRecursion::Continue
        } else {
            TreeNodeRecursion::Stop
        })
    });
    cacheable
}

/// Returns whether any `TableScan` in `plan` (including subqueries) reads or
/// filters a sensitive `bifrost.gateway.calls` payload column.
fn plan_reaches_gateway_payload(plan: &datafusion::logical_expr::LogicalPlan) -> bool {
    use crate::tables::{CallsTable, DomainTable};
    use datafusion::common::tree_node::TreeNodeRecursion;
    use datafusion::logical_expr::LogicalPlan;

    let calls = format!("bifrost.{}.{}", CallsTable::NAMESPACE, CallsTable::NAME);
    let payload = CallsTable::SENSITIVE_PAYLOAD_COLUMNS;
    let mut reached = false;
    let _ = plan.apply_with_subqueries(|node| {
        if let LogicalPlan::TableScan(scan) = node
            && scan.table_name.to_string() == calls
        {
            reached = scan
                .projected_schema
                .fields()
                .iter()
                .any(|field| payload.contains(&field.name().as_str()))
                || scan.filters.iter().any(|filter| {
                    filter
                        .column_refs()
                        .iter()
                        .any(|column| payload.contains(&column.name.as_str()))
                });
        }
        Ok(if reached {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    });
    reached
}

/// Returns whether `expr` contains any
/// [`datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr`].
fn physical_expr_has_dynamic_filter(
    expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) -> bool {
    use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
    use datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr;

    let mut found = false;
    let _ = expr.apply(|node| {
        if (node.as_ref() as &dyn std::any::Any).is::<DynamicFilterPhysicalExpr>() {
            found = true;
            return Ok(TreeNodeRecursion::Stop);
        }
        Ok(TreeNodeRecursion::Continue)
    });
    found
}

/// Extracts pre-execution `(pruned_stats, pruned_bloom)` counts recorded on a
/// `VortexSource` before `DataSourceExec` runs.
fn extract_pre_pruned_metrics(
    metrics: &datafusion::physical_plan::metrics::ExecutionPlanMetricsSet,
) -> (usize, usize) {
    use datafusion::physical_plan::metrics::MetricValue;

    let mut pruned_stats = 0_usize;
    let mut pruned_bloom = 0_usize;
    for metric in metrics.clone_inner().iter() {
        if let MetricValue::PruningMetrics {
            name,
            pruning_metrics,
        } = metric.value()
        {
            if name == "row_groups_pruned_statistics" {
                pruned_stats = pruned_stats.saturating_add(pruning_metrics.pruned());
            } else if name == "row_groups_pruned_bloom_filter" {
                pruned_bloom = pruned_bloom.saturating_add(pruning_metrics.pruned());
            }
        }
    }
    (pruned_stats, pruned_bloom)
}

/// Restores pre-execution pruning metrics onto a freshly decoded `VortexSource`.
fn restore_pre_pruned_metrics(
    source: &dyn datafusion::datasource::physical_plan::FileSource,
    pruned_stats: usize,
    pruned_bloom: usize,
) {
    use datafusion::physical_plan::metrics::{MetricBuilder, MetricValue, PruningMetrics};

    if pruned_stats > 0 || pruned_bloom > 0 {
        let stats_pm = PruningMetrics::new();
        if pruned_stats > 0 {
            stats_pm.add_pruned(pruned_stats);
        }
        if pruned_bloom > 0 {
            stats_pm.add_matched(pruned_bloom);
        }
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "row_groups_pruned_statistics".into(),
            pruning_metrics: stats_pm,
        });
    }
    if pruned_bloom > 0 {
        let bloom_pm = PruningMetrics::new();
        bloom_pm.add_pruned(pruned_bloom);
        MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
            name: "row_groups_pruned_bloom_filter".into(),
            pruning_metrics: bloom_pm,
        });
    }
}

/// Walks `plan` in post-order (matching `TreeNode::transform_up`), validating
/// that no node prevents safe reset-and-reuse and encoding every `VortexSource`
/// leaf for fresh per-execution decoding.
fn collect_cacheable_vortex_leaves(
    plan: &Arc<dyn ExecutionPlan>,
    leaves: &mut Vec<planner::CachedVortexLeaf>,
) -> bool {
    for child in plan.children() {
        if !collect_cacheable_vortex_leaves(child, leaves) {
            return false;
        }
    }
    let any = plan.as_ref() as &dyn std::any::Any;
    if any.is::<live::LiveScribeExec>()
        || any.is::<datafusion_distributed::DistributedExec>()
        || any.is::<datafusion_distributed::DistributedLeafExec>()
        || any.is::<datafusion::physical_plan::recursive_query::RecursiveQueryExec>()
    {
        return false;
    }
    if let Some(filter) = any.downcast_ref::<datafusion::physical_plan::filter::FilterExec>()
        && physical_expr_has_dynamic_filter(filter.predicate())
    {
        return false;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedScalarAggregateExec>() {
        let source = agg.vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(agg.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDictGroupExec>() {
        let source = agg.vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(agg.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDistinctRidersExec>() {
        let source = agg.vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(agg.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedTwoPassTopKExec>() {
        let source = agg.vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(agg.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedUnorderedLimitExec>() {
        let source = agg.vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(agg.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(topk) = any.downcast_ref::<fused::VortexTopKScanExec>() {
        let source = topk.phase1_vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(topk.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(agg) = any.downcast_ref::<vortex_engine::VortexAggregateExec>() {
        let source = agg.vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(agg.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(topk) = any.downcast_ref::<vortex_engine::VortexTopKScanExec>() {
        let source = topk.phase1_vortex_source();
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(topk.file_scan_config().file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
        return true;
    }
    if let Some(exec) = any.downcast_ref::<datafusion::datasource::source::DataSourceExec>()
        && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
        )
        && let Some(source) = (config.file_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<vortex_datafusion::VortexSource>()
    {
        if source
            .predicate()
            .is_some_and(physical_expr_has_dynamic_filter)
        {
            return false;
        }
        let Some(cache_writes) = vortex_scan::source_cache_writes(source) else {
            return false;
        };
        let (pruned_stats, pruned_bloom) =
            extract_pre_pruned_metrics(config.file_source().metrics());
        leaves.push(planner::CachedVortexLeaf {
            cache_writes,
            pruned_stats,
            pruned_bloom,
        });
    }
    true
}

/// Builds a snapshot-pinned [`planner::PhysicalPlanTemplate`] from `root` when
/// every node in `root` can be safely reset and reused across executions.
fn prepare_cached_physical_plan(
    root: &Arc<dyn ExecutionPlan>,
    listing_scopes: Vec<(String, crate::scan_sizing::ScanScope)>,
    target_partitions: usize,
    sized_row_groups: u64,
    touches_gateway_payload: bool,
) -> Option<planner::PhysicalPlanTemplate> {
    let mut vortex_leaves = Vec::new();
    if !collect_cacheable_vortex_leaves(root, &mut vortex_leaves) {
        return None;
    }
    Some(planner::PhysicalPlanTemplate {
        plan: Arc::clone(root),
        vortex_leaves,
        listing_scopes,
        target_partitions,
        sized_row_groups,
        touches_gateway_payload,
    })
}

/// Restores a fresh, isolated [`ExecutionPlan`] from `template` for one
/// execution under `tenant`.
///
/// Every `VortexSource` leaf (plain `DataSourceExec`, fused
/// `VortexAggregateExec`, or fused `VortexTopKScanExec`) is cloned in-memory
/// with fresh metric registries and bound to `storage` + `tenant`, avoiding
/// protobuf round-tripping and redundant plan fusion; every other operator is
/// reset via [`ExecutionPlan::reset_state`].
///
/// # Errors
///
/// Returns any `DataFusion` reset error so the caller can fall back to fresh
/// physical planning.
fn restore_cached_physical_plan(
    template: &planner::PhysicalPlanTemplate,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
    use datafusion::common::tree_node::{Transformed, TreeNode as _};

    let mut leaf_index = 0_usize;
    let restored = Arc::clone(&template.plan)
        .transform_up(|node| {
            let any = node.as_ref() as &dyn std::any::Any;
            if let Some(agg) = any.downcast_ref::<fused::FusedScalarAggregateExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    agg.vortex_source(),
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                return Ok(Transformed::yes(agg.rebind_vortex_source(bound)));
            }
            if let Some(agg) = any.downcast_ref::<fused::FusedDictGroupExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    agg.vortex_source(),
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                return Ok(Transformed::yes(agg.rebind_vortex_source(bound)));
            }
            if let Some(agg) = any.downcast_ref::<fused::FusedDistinctRidersExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    agg.vortex_source(),
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                return Ok(Transformed::yes(agg.rebind_vortex_source(bound)));
            }
            if let Some(agg) = any.downcast_ref::<fused::FusedTwoPassTopKExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    agg.vortex_source(),
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                return Ok(Transformed::yes(agg.rebind_vortex_source(bound)));
            }
            if let Some(agg) = any.downcast_ref::<fused::FusedUnorderedLimitExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    agg.vortex_source(),
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                return Ok(Transformed::yes(agg.rebind_vortex_source(bound)));
            }
            if let Some(topk) = any.downcast_ref::<fused::VortexTopKScanExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let rebound = topk.rebind_vortex_sources(|src| {
                    let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                        src,
                        storage,
                        tenant,
                        leaf.cache_writes,
                    );
                    restore_pre_pruned_metrics(
                        bound.as_ref(),
                        leaf.pruned_stats,
                        leaf.pruned_bloom,
                    );
                    bound
                });
                return Ok(Transformed::yes(rebound));
            }
            if let Some(agg) = any.downcast_ref::<vortex_engine::VortexAggregateExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    agg.vortex_source(),
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                return Ok(Transformed::yes(agg.rebind_vortex_source(bound)));
            }
            if let Some(topk) = any.downcast_ref::<vortex_engine::VortexTopKScanExec>() {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let rebound = topk.rebind_vortex_sources(|src| {
                    let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                        src,
                        storage,
                        tenant,
                        leaf.cache_writes,
                    );
                    restore_pre_pruned_metrics(
                        bound.as_ref(),
                        leaf.pruned_stats,
                        leaf.pruned_bloom,
                    );
                    bound
                });
                return Ok(Transformed::yes(rebound));
            }
            if let Some(exec) = any.downcast_ref::<datafusion::datasource::source::DataSourceExec>()
                && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
                )
                && let Some(vortex) = (config.file_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<vortex_datafusion::VortexSource>()
            {
                let leaf = template.vortex_leaves.get(leaf_index).ok_or_else(|| {
                    DataFusionError::Internal(
                        "cached physical plan vortex leaf count mismatch".to_owned(),
                    )
                })?;
                leaf_index += 1;
                let bound = vortex_scan::bind_warehouse_vortex_source_fresh(
                    vortex,
                    storage,
                    tenant,
                    leaf.cache_writes,
                );
                restore_pre_pruned_metrics(bound.as_ref(), leaf.pruned_stats, leaf.pruned_bloom);
                let mut rebound_config = config.clone();
                rebound_config.file_source =
                    bound as Arc<dyn datafusion::datasource::physical_plan::FileSource>;
                return Ok(Transformed::yes(
                    datafusion::datasource::source::DataSourceExec::from_data_source(
                        rebound_config,
                    ),
                ));
            }
            let reset = Arc::clone(&node).reset_state()?;
            Ok(Transformed::yes(reset))
        })?
        .data;
    if leaf_index != template.vortex_leaves.len() {
        return Err(DataFusionError::Internal(
            "cached physical plan left unconsumed Vortex leaves".to_owned(),
        ));
    }
    Ok(restored)
}

/// Strips every `TableScan::source` from `plan`, replacing it with DataFusion's
/// schema-only [`LogicalTableSource`](datafusion::logical_expr::LogicalTableSource)
/// so caching the template never retains cut-scoped providers, live captures,
/// or Scribe leases.
fn strip_logical_plan_sources(
    plan: datafusion::logical_expr::LogicalPlan,
) -> Option<datafusion::logical_expr::LogicalPlan> {
    use datafusion::common::tree_node::Transformed;
    use datafusion::logical_expr::{LogicalPlan, LogicalTableSource};

    plan.transform_up_with_subqueries(|node| match node {
        LogicalPlan::TableScan(mut scan) => {
            let schema = scan.source.schema();
            scan.source = Arc::new(LogicalTableSource::new(schema));
            Ok(Transformed::yes(LogicalPlan::TableScan(scan)))
        }
        other => Ok(Transformed::no(other)),
    })
    .ok()
    .map(|transformed| transformed.data)
}

/// Rebinds every `TableScan::source` in a cached pre-bind `LogicalPlan` to
/// the current cut's `OracleTableProvider`s.
///
/// Returns `None` if any `TableScan` cannot be matched to `registered`, so the
/// caller falls back to fresh `statement_to_plan`.
fn rebind_logical_plan_sources(
    plan: datafusion::logical_expr::LogicalPlan,
    registered: &[Arc<OracleTableProvider>],
) -> Option<datafusion::logical_expr::LogicalPlan> {
    use datafusion::common::tree_node::Transformed;
    use datafusion::datasource::provider_as_source;
    use datafusion::logical_expr::LogicalPlan;

    let mut matched_all = true;
    let transformed = plan
        .transform_up_with_subqueries(|node| match node {
            LogicalPlan::TableScan(mut scan) => {
                let target = scan.table_name.to_string();
                if let Some(provider) = registered
                    .iter()
                    .find(|provider| provider.table() == target)
                {
                    scan.source =
                        provider_as_source(Arc::clone(provider) as Arc<dyn TableProvider>);
                    Ok(Transformed::yes(LogicalPlan::TableScan(scan)))
                } else {
                    matched_all = false;
                    Ok(Transformed::no(LogicalPlan::TableScan(scan)))
                }
            }
            other => Ok(Transformed::no(other)),
        })
        .ok()?;
    matched_all.then_some(transformed.data)
}

/// Converts the request's typed bind values to DataFusion scalars, in order.
fn bind_values(params: &[QueryParam]) -> Vec<ScalarValue> {
    params
        .iter()
        .map(|param| match param {
            QueryParam::Null => ScalarValue::Null,
            QueryParam::Bool(value) => ScalarValue::Boolean(Some(*value)),
            QueryParam::Int(value) => ScalarValue::Int64(Some(*value)),
            QueryParam::Float(value) => ScalarValue::Float64(Some(*value)),
            QueryParam::String(value) => ScalarValue::Utf8(Some(value.clone())),
        })
        .collect()
}

/// Test-support observation of the one shared physical-build convergence point.
///
/// Process-local because every entry point that can build a root — production
/// classification and the attempt lease alike — runs inside the pod
/// under observation. A journey differences the total across one serialized
/// request, so it needs no per-query key and retains no event list.
#[cfg(feature = "test-support")]
static PHYSICAL_BUILDS: PhysicalBuildObservation = PhysicalBuildObservation {
    total: AtomicU64::new(0),
    latest_cut_fingerprint: std::sync::Mutex::new(String::new()),
};

/// Counted builds and the membership digest the most recent one ran against.
#[cfg(feature = "test-support")]
struct PhysicalBuildObservation {
    /// Physical roots this process has begun building since start.
    total: AtomicU64,
    /// Canonical roster digest the most recent build entered with.
    latest_cut_fingerprint: std::sync::Mutex<String>,
}

/// Records one entry into the shared physical builder.
///
/// Called from [`Oracle::build_physical_root`] alone, before anything in that
/// build can fail, so an attempt that never reaches a root is still counted:
/// the observable fact is that a build was entered, which is what makes a
/// second ordinal, repin, or replan visible without one existing.
#[cfg(feature = "test-support")]
fn record_physical_build(cut_fingerprint: &str) {
    PHYSICAL_BUILDS.total.fetch_add(1, Ordering::Relaxed);
    let mut latest = PHYSICAL_BUILDS
        .latest_cut_fingerprint
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    latest.clear();
    latest.push_str(cut_fingerprint);
}

/// Returns this process's physical-build total and latest membership digest.
#[cfg(feature = "test-support")]
#[must_use]
pub fn physical_build_observation_for_test() -> (u64, String) {
    let total = PHYSICAL_BUILDS.total.load(Ordering::Relaxed);
    let latest = PHYSICAL_BUILDS
        .latest_cut_fingerprint
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (total, latest)
}

/// Physical-template restores served by this process, for journeys that must
/// prove a statement took the warm template path rather than replanning.
#[cfg(feature = "test-support")]
static PHYSICAL_TEMPLATE_RESTORES: AtomicU64 = AtomicU64::new(0);

/// Resets and returns this process's physical-template restore count.
#[cfg(feature = "test-support")]
pub fn reset_physical_template_restores_for_test() -> u64 {
    PHYSICAL_TEMPLATE_RESTORES.swap(0, Ordering::SeqCst)
}

/// Computes the fingerprint a follower scan assignment must carry for a schema.
///
/// Every input is an Iceberg provider schema, which is Iceberg's one Arrow
/// form, so the fingerprint is taken exactly as spelled.
///
/// Every component that builds or validates a `FollowerScanAssignment` must use
/// this function; the follower compares its own result against the assignment's
/// value after resolving the provider, so an independently derived fingerprint
/// is rejected on any spelling difference.
#[must_use]
pub fn assignment_schema_fingerprint(schema: &Schema) -> String {
    hex::encode(SchemaFingerprint::from_arrow_schema(schema).as_ref())
}

/// Registers one table beneath its explicit Wyrd catalog/schema hierarchy.
///
/// `DataFusion` does not synthesize catalog providers when a three-part table
/// reference is registered. Oracle therefore creates the tenant-free logical
/// hierarchy (`bifrost.<domain>.<table>`) explicitly while the provider itself
/// remains bound to the authenticated tenant's physical cut.
///
/// # Errors
///
/// Returns a stable planning failure when the logical namespace is malformed
/// or `DataFusion` rejects a duplicate/incompatible schema or table.
#[cfg(test)]
fn register_session_table(
    session: &SessionContext,
    binding: &TenantTableBinding,
    provider: Arc<dyn TableProvider>,
) -> Result<(), BifrostError> {
    let schema_name = binding
        .logical_namespace
        .strip_prefix("bifrost.")
        .filter(|name| !name.is_empty())
        .ok_or(BifrostError::QueryExecutionFailed)?;
    let catalog = session.catalog("bifrost").unwrap_or_else(|| {
        let catalog: Arc<dyn CatalogProvider> = Arc::new(MemoryCatalogProvider::new());
        session.register_catalog("bifrost", Arc::clone(&catalog));
        catalog
    });
    let schema = if let Some(schema) = catalog.schema(schema_name) {
        schema
    } else {
        let schema = Arc::new(MemorySchemaProvider::new());
        catalog
            .register_schema(schema_name, schema.clone())
            .map_err(|error| map_datafusion_error(&error))?;
        schema
    };
    let alias = Arc::clone(&provider);
    schema
        .register_table(binding.table_name.clone(), provider)
        .map_err(|error| map_datafusion_error(&error))?;
    // DataFusion treats a quoted dotted identifier (`"bifrost.traces.spans"`)
    // as one table in its default `datafusion.public` catalog. Keep this
    // private alias alongside the canonical `bifrost.traces.spans` hierarchy so
    // both public SQL spellings resolve to the same authenticated provider.
    session
        .register_table(TableReference::bare(binding.table_ref.fqn()), alias)
        .map_err(|error| map_datafusion_error(&error))?;
    Ok(())
}

/// Stream of terminal-aware logical query frames.
pub type OracleFrameStream = dyn Stream<Item = Result<QueryStreamFrame, BifrostError>> + Send;

/// Returns a terminal failed frame for a late execution error.
///
/// This entry is for failures that never reached Analytical selection, so the
/// terminal names [`QueryClass::Interactive`]: REQ-002 makes selection
/// irreversible, and a caller must never read a path the server did not run.
#[must_use]
pub fn failed_terminal(error: BifrostError, row_count: u64) -> QueryTerminalFrame {
    failed_terminal_on_path(error, row_count, QueryClass::Interactive)
}

/// Returns a contract-valid failed terminal naming every source tier.
///
/// `query_class` is the path the stream had already selected, so a failure
/// after Analytical selection reports `Analytical` rather than silently
/// presenting itself as an Interactive failure. A failed terminal carries no
/// live-loss warning: the failure, not a degraded source, is the result.
fn failed_terminal_on_path(
    error: BifrostError,
    row_count: u64,
    query_class: QueryClass,
) -> QueryTerminalFrame {
    let source_completion = [
        QuerySource::Iceberg,
        QuerySource::HotSealed,
        QuerySource::LiveTail,
    ]
    .map(|source| SourceCompletion {
        source,
        outcome: SourceCompletionOutcome::Complete,
    })
    .to_vec();
    QueryTerminalFrame {
        outcome: QueryTerminalOutcome::Failed,
        query_class,
        row_count,
        warnings: Vec::new(),
        source_completion,
        error: Some(Box::new(WyrdError::from(error).problem())),
        // A failed stream never finished its Arrow IPC stream, so there is no
        // end-of-stream delta to report.
        arrow_ipc_eos: Vec::new(),
    }
}

/// Parses one exact SQL query and returns it with its distinct canonical table
/// references.
///
/// The returned statement is the only parse of the request inside the
/// executing Oracle: planning lowers it rather than parsing the SQL again.
///
/// # Errors
///
/// Returns invalid SQL for parse failures, non-query statements, unknown
/// namespaces, unsafe names, or a statement that references no Bifrost table.
fn parse_select(sql: &str) -> Result<(DfStatement, Vec<TableRef>), BifrostError> {
    let statements = DFParser::parse_sql(sql).map_err(|error| BifrostError::QueryInvalidSql {
        detail: format!("parse error: {error}"),
    })?;
    if statements.len() != 1 {
        return Err(BifrostError::QueryInvalidSql {
            detail: format!(
                "exactly one SELECT statement is required; found {}",
                statements.len()
            ),
        });
    }
    let statement = statements
        .into_iter()
        .next()
        .ok_or_else(|| BifrostError::QueryInvalidSql {
            detail: "exactly one SELECT statement is required".to_owned(),
        })?;
    if let DfStatement::Explain(explain) = &statement {
        let options = &explain.options;
        if options.verbose
            || options.format.is_some()
            || options.analyze_level.is_some()
            || options.analyze_categories.is_some()
            || options.show_statistics.is_some()
        {
            return Err(BifrostError::QueryInvalidSql {
                detail: "EXPLAIN accepts only the optional ANALYZE keyword".to_owned(),
            });
        }
    }
    let select = explained_select(&statement);
    if !matches!(select, DfStatement::Statement(inner) if matches!(**inner, SqlStatement::Query(_)))
    {
        return Err(BifrostError::QueryInvalidSql {
            detail: "only a single SELECT statement, or one EXPLAIN [ANALYZE] of it, is supported"
                .to_owned(),
        });
    }
    let (relations, _) =
        resolve_table_references(select, true).map_err(|error| BifrostError::QueryInvalidSql {
            detail: format!("table reference error: {error}"),
        })?;
    if relations.is_empty() {
        return Err(BifrostError::QueryInvalidSql {
            detail: "query must reference at least one Bifrost table".to_owned(),
        });
    }
    relations
        .into_iter()
        .map(|reference| {
            let name = reference.to_string();
            TableRef::parse_fqn(&name).ok_or_else(|| BifrostError::QueryInvalidSql {
                detail: "query contains an invalid Bifrost table reference".to_owned(),
            })
        })
        .collect::<Result<_, _>>()
        .map(|tables| (statement, tables))
}

/// How a validated statement explains its SELECT.
///
/// Plain explanation returns the optimized logical plan and the physical root
/// the SELECT would run, without executing it. Analysis executes that root
/// through the SELECT's own selected path and returns it with its metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Explanation {
    /// `EXPLAIN SELECT ...`.
    Plan,
    /// `EXPLAIN ANALYZE SELECT ...`.
    Analyze,
}

impl Explanation {
    /// Builds the root a plain explanation executes in place of `root`: one
    /// row each for the optimized logical plan and the physical root the
    /// SELECT selected, in `DataFusion`'s `plan_type`/`plan` shape. It reads
    /// no data.
    fn plan_root(
        logical: &datafusion::logical_expr::LogicalPlan,
        root: &dyn ExecutionPlan,
    ) -> Arc<dyn ExecutionPlan> {
        use datafusion::common::display::{PlanType, StringifiedPlan, ToStringifiedPlan as _};
        let physical = redact_locators(
            &datafusion::physical_plan::displayable(root)
                .indent(false)
                .to_string(),
        );
        Arc::new(datafusion::physical_plan::explain::ExplainExec::new(
            datafusion::logical_expr::LogicalPlan::explain_schema(),
            vec![
                logical.to_stringified(PlanType::FinalLogicalPlan),
                StringifiedPlan::new(PlanType::FinalPhysicalPlan, physical),
            ],
            false,
        ))
    }

    /// Executes the root that answers the request: `root` itself, or, for
    /// analysis, `root` run to completion and returned as its plan annotated
    /// with the operator metrics it recorded, object locators redacted.
    ///
    /// Analysis wraps the root only after classification and admission, so the
    /// analyzed SELECT runs on exactly the class and session it selected.
    ///
    /// # Errors
    ///
    /// Returns the `DataFusion` error the root fails to start with.
    fn execute(
        root: &Arc<dyn ExecutionPlan>,
        analyze: bool,
        task: Arc<datafusion::execution::TaskContext>,
    ) -> datafusion::error::Result<SendableRecordBatchStream> {
        if !analyze {
            return execute_stream(Arc::clone(root), task);
        }
        let analyzed = execute_stream(
            Arc::new(
                datafusion::physical_plan::analyze::AnalyzeExec::builder(
                    false,
                    false,
                    Arc::clone(root),
                    datafusion::logical_expr::LogicalPlan::explain_schema(),
                )
                .build(),
            ),
            task,
        )?;
        let schema = analyzed.schema();
        Ok(Box::pin(
            datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(
                schema,
                analyzed.map(|batch| batch.and_then(Self::redact_batch)),
            ),
        ))
    }

    /// Returns the output schema of [`Self::execute`] for `root`.
    fn schema(root: &Arc<dyn ExecutionPlan>, analyze: bool) -> SchemaRef {
        if analyze {
            datafusion::logical_expr::LogicalPlan::explain_schema()
        } else {
            root.schema()
        }
    }

    /// Redacts the `plan` column of one `plan_type`/`plan` batch.
    ///
    /// # Errors
    ///
    /// Returns an internal error when the batch is not that shape.
    fn redact_batch(
        batch: datafusion::arrow::record_batch::RecordBatch,
    ) -> datafusion::error::Result<datafusion::arrow::record_batch::RecordBatch> {
        use datafusion::arrow::array::{Array as _, ArrayRef, StringArray};
        let plans = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| datafusion::error::DataFusionError::Internal("plan text".to_owned()))?;
        let redacted: ArrayRef = Arc::new(
            (0..plans.len())
                .map(|row| (!plans.is_null(row)).then(|| redact_locators(plans.value(row))))
                .collect::<StringArray>(),
        );
        Ok(datafusion::arrow::record_batch::RecordBatch::try_new(
            batch.schema(),
            vec![Arc::clone(batch.column(0)), redacted],
        )?)
    }

    /// Returns the explanation `statement` requests, or `None` for a SELECT.
    fn of(statement: &DfStatement) -> Option<Self> {
        match statement {
            DfStatement::Explain(explain) if explain.options.analyze => Some(Self::Analyze),
            DfStatement::Explain(_) => Some(Self::Plan),
            _ => None,
        }
    }
}

/// Replaces every `file_groups={N groups: [...]}` listing in plan text with
/// `file_groups={N groups}`.
///
/// The listing names tenant object keys, which are storage layout rather than
/// query structure; the group count is what a reader needs. An unterminated
/// listing drops the rest of the text rather than reveal it.
fn redact_locators(plan: &str) -> String {
    const LISTING: &str = "file_groups={";
    let mut redacted = String::with_capacity(plan.len());
    let mut rest = plan;
    while let Some(start) = rest.find(LISTING) {
        let body = start + LISTING.len();
        redacted.push_str(&rest[..body]);
        let tail = &rest[body..];
        let mut depth = 1_usize;
        let end = tail.char_indices().find_map(|(index, character)| {
            match character {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(index)
        });
        let Some(end) = end else {
            redacted.push('}');
            return redacted;
        };
        redacted.push_str(tail[..end].split(':').next().unwrap_or_default().trim());
        redacted.push('}');
        rest = &tail[end + 1..];
    }
    redacted.push_str(rest);
    redacted
}

/// Returns the SELECT a validated statement reads: itself, or the one it explains.
fn explained_select(statement: &DfStatement) -> &DfStatement {
    match statement {
        DfStatement::Explain(explain) => &explain.statement,
        select => select,
    }
}

/// Computes a stable scrubbed digest from whitespace-normalized SQL or plan text.
fn query_digest(value: &str) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "sha256:{}",
        hex::encode(Sha256::digest(normalized.as_bytes()))
    )
}

/// Converts one normalized value into the bounded T1 audit digest type.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when the locked audit scalar
/// rejects the digest.
fn audit_digest(value: &str) -> Result<QueryAuditDigest, BifrostError> {
    QueryAuditDigest::new(query_digest(value)).map_err(|_| BifrostError::QueryExecutionFailed)
}

/// Produces one digest from an ordered list without exposing its source values.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when the locked audit scalar
/// rejects the digest.
fn aggregate_audit_digest<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> Result<QueryAuditDigest, BifrostError> {
    let joined = values.into_iter().collect::<Vec<_>>().join("\n");
    audit_digest(&joined)
}

/// Builds the exact locked read-decision detail for one SQL visibility cut.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when a digest or T1 bounded
/// invariant is invalid, and timeout when no positive settled deadline remains.
fn read_decision(
    context: &AuthorizedQueryContext,
    sql: &str,
    cuts: &[PinnedSealedTable],
    precomputed_permission_digest: Option<&QueryAuditDigest>,
    query_class: QueryClass,
    oracle_count: usize,
    deadline: Instant,
) -> Result<BifrostQueryReadDecision, BifrostError> {
    let (execution, selected_node_count, worker_count) =
        execution_topology(query_class, oracle_count)?;
    let mut binding_digests = cuts
        .iter()
        .map(|cut| audit_digest(&cut.binding.table_ref.fqn()))
        .collect::<Result<Vec<_>, _>>()?;
    binding_digests.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    binding_digests.dedup_by(|left, right| left.as_str() == right.as_str());
    let deadline_ms = u64::try_from(
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(BifrostError::QueryTimeout)?
            .as_millis()
            .max(1),
    )
    .map_err(|_| BifrostError::QueryExecutionFailed)?;
    let query_digest = audit_digest(sql)?;
    let permission_digest = match precomputed_permission_digest {
        Some(digest) => digest.clone(),
        None => scoped_permission_digest(&context.permission, &resolved_table_scopes(cuts))?,
    };
    BifrostQueryReadDecision::try_new(AuditDetail::BifrostQueryReadDecision {
        query_digest: query_digest.clone(),
        query_class,
        binding_digests,
        snapshot_digest: aggregate_audit_digest(
            cuts.iter().map(|cut| cut.snapshot_digest.as_str()),
        )?,
        manifest_digest: aggregate_audit_digest(
            cuts.iter().map(|cut| cut.hot_manifest_digest.as_str()),
        )?,
        projection_digest: query_digest,
        permission_digest,
        execution,
        selected_node_count,
        worker_count,
        // Every query holds one local slot unit.
        slot_units: 1,
        // One attempt per logical query: the audit contract still carries the
        // ordinal, and Oracle now only ever writes its first value.
        retry_ordinal: 0,
        deadline_ms,
        delegation_chain: wyrd_runtime::audit_delegation_chain(&context.delegation_chain),
    })
}

/// Projects a query class onto the audited execution topology.
///
/// Interactive runs on the leader alone. Analytical runs as one graph across
/// every Oracle frozen in the attempt's participant cut, so the selected nodes
/// are that cut, leader included, and the workers are the followers.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when an Analytical cut is
/// empty or larger than the audit contract's node field can carry.
fn execution_topology(
    query_class: QueryClass,
    oracle_count: usize,
) -> Result<(QueryExecutionMode, u8, u8), BifrostError> {
    match query_class {
        QueryClass::Interactive => Ok((QueryExecutionMode::Local, 1, 0)),
        QueryClass::Analytical => {
            let nodes = u8::try_from(oracle_count)
                .ok()
                .filter(|nodes| *nodes > 0)
                .ok_or(BifrostError::QueryExecutionFailed)?;
            Ok((QueryExecutionMode::Distributed, nodes, nodes - 1))
        }
    }
}

/// Projects one catalog-resolved table binding into its RBAC object scope.
///
/// The scope is built from the *catalog identity*, never from SQL text: the
/// flattened internal namespace `bifrost.<schema>` is split back into the logical
/// catalog and schema a grant names, and the object identity is the registered
/// [`TableUid`] the catalog resolved. An alias, a view
/// expansion, or a second spelling of the same table therefore cannot present a
/// different object to the checker.
///
/// An acquired identity and the sealed cut it materializes into carry the same
/// binding and UID, so both authorization stages name the same object.
pub(super) fn resolved_table_scope(
    binding: &TenantTableBinding,
    table_uid: &TableUid,
) -> PermissionScope {
    binding.table_ref.permission_scope(table_uid)
}

/// Refuses the whole query unless every resolved table is individually granted.
///
/// This runs on the complete acquired scan set — direct tables, join inputs,
/// and view expansions alike — which is the earliest point at which every
/// requested table has a tenant-bound canonical binding and its registered
/// UID. It therefore precedes every metadata, manifest, and data object read,
/// provider registration, physical planning, admission, read-audit
/// acceptance, and peer dispatch. One uncovered table denies the query
/// outright: there is no partial plan and no silently narrowed result.
///
/// A managed `bifrost.verification` table is covered instead by execution
/// read at any scope: [`restrict_verification_rows`] then keeps only the rows
/// whose trusted parent that read reaches, so a table grant without it reads
/// no row and execution read alone reads no other table.
///
/// # Errors
///
/// Returns [`BifrostError::QueryForbidden`] for the first resolved table the
/// principal's effective permissions do not cover.
pub(super) fn authorize_resolved_tables(
    context: &AuthorizedQueryContext,
    resolved: &[(TenantTableBinding, TableUid)],
) -> Result<(), BifrostError> {
    let parent_reader = context.principal.effective_permissions.covers_operation(
        &wyrd_runtime::Resource::Executions,
        &wyrd_runtime::Action::Read,
    );
    for (binding, table_uid) in resolved {
        if parent_reader
            && binding.table_ref.namespace == crate::namespaces::BifrostNamespace::Verification
        {
            continue;
        }
        let required = Permission {
            resource: wyrd_runtime::Resource::BifrostQuery,
            action: wyrd_runtime::Action::Read,
            scope: resolved_table_scope(binding, table_uid),
        };
        if !context.principal.effective_permissions.contains(&required) {
            tracing::warn!(
                request_id = %context.request_id,
                table = %binding.table_ref,
                "Oracle refused a query over a table this principal is not granted"
            );
            return Err(BifrostError::QueryForbidden);
        }
    }
    Ok(())
}

/// Limits every scan of a managed `bifrost.verification` table to the rows
/// whose trusted parent the principal's execution read reaches; Card read at
/// a scope compiles to execution read at the same scope.
///
/// Scribe stamps each verification row's `subject_kind`, `subject_name` and
/// `subject_card_uid` from the Card registry when the row is accepted, never
/// from row labels: the subject Card, the Verifier of subjectless direct
/// work, or the Repository of pull-request work. A row without all three has
/// no provable parent and is read by nobody. Otherwise tenant-wide execution
/// read keeps every row, a family grant every version's rows, an exact grant
/// only its UID's, and no execution read none; a table grant alone never adds
/// rows.
///
/// For a restricted reader each scan, including scans inside views, joins
/// and subqueries, becomes a filter on the visible parents under a
/// projection that replaces every column of a row outside them with null,
/// each masked column keeping its own field, extension type included.
/// The optimizer may push or reorder user predicates below that filter, but
/// every user expression still reads the masked columns, so no predicate,
/// projection or aggregate can evaluate, or fail on, a hidden row's values.
/// The plan stays native, so peers execute the same masking.
///
/// # Errors
///
/// Returns the mapped planning error when the plan cannot be rewritten.
pub(super) fn restrict_verification_rows(
    context: &AuthorizedQueryContext,
    plan: datafusion::logical_expr::LogicalPlan,
) -> Result<datafusion::logical_expr::LogicalPlan, BifrostError> {
    use crate::tables::DomainTable;
    use datafusion::common::Column;
    use datafusion::common::tree_node::Transformed;
    use datafusion::logical_expr::{Cast, Expr, LogicalPlanBuilder, lit, when};
    use wyrd_spec::vala::managed_columns::{SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME};

    let objects = context.principal.effective_permissions.card_objects(
        &wyrd_runtime::Resource::Executions,
        &wyrd_runtime::Action::Read,
    );
    let managed = format!("bifrost.{}.", crate::tables::ResultsTable::NAMESPACE);
    plan.transform_up_with_subqueries(|node| {
        let datafusion::logical_expr::LogicalPlan::TableScan(scan) = &node else {
            return Ok(Transformed::no(node));
        };
        if !scan.table_name.to_string().starts_with(&managed) {
            return Ok(Transformed::no(node));
        }
        let table = scan.table_name.clone();
        let column = |name: &str| Expr::Column(Column::new(Some(table.clone()), name));
        let known = [SUBJECT_KIND, SUBJECT_NAME, SUBJECT_CARD_UID]
            .map(|name| column(name).is_not_null())
            .into_iter()
            .reduce(Expr::and)
            .unwrap_or_else(|| lit(false));
        let Some(objects) = &objects else {
            return LogicalPlanBuilder::from(node)
                .filter(known)?
                .build()
                .map(Transformed::yes);
        };
        let visible = objects
            .iter()
            .map(|scope| {
                let family = column(SUBJECT_KIND)
                    .eq(lit(scope.kind().wire_name()))
                    .and(column(SUBJECT_NAME).eq(lit(scope.name().as_str())));
                match scope {
                    wyrd_runtime::CardPermissionScope::Family { .. } => family,
                    wyrd_runtime::CardPermissionScope::Version { uid, .. } => {
                        family.and(column(SUBJECT_CARD_UID).eq(lit(uid.as_str())))
                    }
                }
            })
            .reduce(Expr::or)
            .map_or_else(|| lit(false), |visible| known.and(visible));
        let masked = scan
            .projected_schema
            .fields()
            .iter()
            .map(|field| {
                // A CASE drops its column's field metadata. The cast to the
                // column's own field restores it on the expression itself, so
                // an extension-typed column such as a Variant still resolves
                // its functions once the optimizer and the physical planner
                // discard the alias; the alias keeps it on the output schema.
                when(visible.clone(), column(field.name()))
                    .end()
                    .map(|expr| {
                        let masked = Arc::new(field.as_ref().clone().with_nullable(true));
                        Expr::Cast(Cast::new_from_field(Box::new(expr), masked))
                            .alias_qualified_with_metadata(
                                Some(table.clone()),
                                field.name(),
                                Some(field.metadata().into()),
                            )
                    })
            })
            .collect::<datafusion::common::Result<Vec<_>>>()?;
        LogicalPlanBuilder::from(node)
            .filter(visible.clone())?
            .project(masked)?
            .build()
            .map(Transformed::yes)
    })
    .map(|transformed| transformed.data)
    .map_err(|error| map_datafusion_error(&error))
}

/// Refuses a plan reaching `bifrost.gateway.calls` payload content without the
/// tenant-wide payload-read permission.
///
/// Runs on an optimized logical plan, including subqueries, after ordinary
/// table authorization. A scan reaches payload content when its pushed-down
/// projection or any pushed-down filter names a payload column; `SELECT *`
/// therefore reaches it. Metadata-only reads need nothing beyond the scoped
/// table read, and other tables' sensitive columns are unaffected. Denial
/// rejects the whole query, so no row is returned.
///
/// # Errors
///
/// Returns [`BifrostError::QueryForbidden`] when a payload column is reached
/// without [`Permission::gateway_payload_read`], and the mapped planning error
/// when the plan cannot be traversed.
pub(super) fn authorize_payload_columns(
    context: &AuthorizedQueryContext,
    plan: &datafusion::logical_expr::LogicalPlan,
) -> Result<(), BifrostError> {
    use crate::tables::{CallsTable, DomainTable};
    use datafusion::common::tree_node::TreeNodeRecursion;
    use datafusion::logical_expr::LogicalPlan;

    if context
        .principal
        .effective_permissions
        .contains(&Permission::gateway_payload_read())
    {
        return Ok(());
    }
    let calls = format!("bifrost.{}.{}", CallsTable::NAMESPACE, CallsTable::NAME);
    let payload = CallsTable::SENSITIVE_PAYLOAD_COLUMNS;
    let mut reached = false;
    plan.apply_with_subqueries(|node| {
        if let LogicalPlan::TableScan(scan) = node
            && scan.table_name.to_string() == calls
        {
            reached = scan
                .projected_schema
                .fields()
                .iter()
                .any(|field| payload.contains(&field.name().as_str()))
                || scan.filters.iter().any(|filter| {
                    filter
                        .column_refs()
                        .iter()
                        .any(|column| payload.contains(&column.name.as_str()))
                });
        }
        Ok(if reached {
            TreeNodeRecursion::Stop
        } else {
            TreeNodeRecursion::Continue
        })
    })
    .map_err(|error| map_datafusion_error(&error))?;
    if reached {
        tracing::warn!(
            request_id = %context.request_id,
            "Oracle refused a query reaching gateway payload columns without payload-read authority"
        );
        return Err(BifrostError::QueryForbidden);
    }
    Ok(())
}

/// Returns `true` when `value` contains only plain ASCII non-whitespace,
/// non-control characters that serialize verbatim inside a JSON string without
/// escaping or whitespace-splitting changes.
fn is_plain_json_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| matches!(byte, b'!'..=b'~') && byte != b'"' && byte != b'\\')
}

/// Digests the coordinator's scoped decision and the exact tables it approved.
///
/// The digest binds the object axis, not just the operation: a peer that
/// received this attempt can only reproduce the value from the same permission
/// *and* the same ordered authorized table identities, so a worker cannot widen
/// the approved table set without failing the existing digest comparison.
///
/// # Errors
///
/// Returns [`BifrostError::QueryExecutionFailed`] when the decision cannot be
/// canonicalized or the digest falls outside the bounded audit contract.
pub(super) fn scoped_permission_digest(
    permission: &Permission,
    scopes: &[PermissionScope],
) -> Result<QueryAuditDigest, BifrostError> {
    // Fast path for the canonical single-table (or unscoped)
    // `bifrost_query:read` decision: streams the exact whitespace-normalized
    // JSON bytes directly into SHA-256 without `serde_json` or intermediate
    // heap strings, producing a digest byte-identical to the general path
    // below.
    if *permission == Permission::bifrost_query_read() {
        const BIFROST_QUERY_READ_JSON: &[u8] =
            br#"{"resource":"bifrost_query","action":"read","scope":"all"}"#;
        match scopes {
            [] => {
                let digest = format!(
                    "sha256:{}",
                    hex::encode(Sha256::digest(BIFROST_QUERY_READ_JSON))
                );
                return QueryAuditDigest::new(digest)
                    .map_err(|_| BifrostError::QueryExecutionFailed);
            }
            [PermissionScope::Bifrost(wyrd_runtime::BifrostPermissionScope::Table(table))]
                if is_plain_json_token(&table.catalog) && is_plain_json_token(&table.schema) =>
            {
                let mut hasher = Sha256::new();
                hasher.update(BIFROST_QUERY_READ_JSON);
                hasher.update(br#" {"bifrost":{"table":{"catalog":""#);
                hasher.update(table.catalog.as_bytes());
                hasher.update(br#"","schema":""#);
                hasher.update(table.schema.as_bytes());
                hasher.update(br#"","table_uid":""#);
                let mut uuid_buf = [0_u8; uuid::fmt::Hyphenated::LENGTH];
                let uuid_str = table.table_uid.hyphenated().encode_lower(&mut uuid_buf);
                hasher.update(uuid_str.as_bytes());
                hasher.update(br#""}}}"#);
                let digest = format!("sha256:{}", hex::encode(hasher.finalize()));
                return QueryAuditDigest::new(digest)
                    .map_err(|_| BifrostError::QueryExecutionFailed);
            }
            _ => {}
        }
    }
    let mut rendered = scopes
        .iter()
        .map(|scope| serde_json::to_string(scope).map_err(|_| BifrostError::QueryExecutionFailed))
        .collect::<Result<Vec<_>, _>>()?;
    rendered.sort_unstable();
    let permission =
        serde_json::to_string(permission).map_err(|_| BifrostError::QueryExecutionFailed)?;
    audit_digest(&format!("{permission}\n{}", rendered.join("\n")))
}

/// Projects every pinned table in one cut into its RBAC object identity.
pub(super) fn resolved_table_scopes(cuts: &[PinnedSealedTable]) -> Vec<PermissionScope> {
    cuts.iter()
        .map(|cut| resolved_table_scope(&cut.binding, &cut.table_uid))
        .collect()
}

/// Everything one executed attempt produced, before its first batch is settled.
///
/// These six values are produced together by a successful attempt and consumed
/// together by settlement, which must be able to release the admitted owner and
/// the running-query terminal on any failure path.
struct AttemptOutput {
    /// Output schema of the leader plan.
    schema: SchemaRef,
    /// Undrained leader output stream.
    batches: SendableRecordBatchStream,
    /// Scan telemetry derived from the planned leader.
    scan_stats: OracleQueryScanStats,
    /// Shared accumulator recording ordered degradation reasons.
    degraded_sources: DegradedSourceAccumulator,
    /// Admitted query owner released on every failure path.
    admitted: AdmittedQueryGuard,
    /// Running-query terminal owner transferred into the returned stream.
    running_query: Option<RunningQueryTerminalOwner>,
    /// Execution path this attempt irreversibly selected before it opened.
    query_class: QueryClass,
}

impl AttemptOutput {
    /// Joins one executed cut with the two owners settlement must be able to release.
    ///
    /// The cut supplies the stream and the path it was executed on; the guard
    /// and the terminal owner are what any failure below must hand back. They
    /// are only ever produced together, so they are joined here rather than
    /// threaded through the caller field by field.
    fn new(
        execution: CutExecution,
        admitted: AdmittedQueryGuard,
        running_query: Option<RunningQueryTerminalOwner>,
    ) -> Self {
        let CutExecution {
            schema,
            batches,
            scan_stats,
            degraded_sources,
            query_class,
        } = execution;
        Self {
            schema,
            batches,
            scan_stats,
            degraded_sources,
            admitted,
            running_query,
            query_class,
        }
    }
}

/// Request-scoped facts settlement needs that do not come from execution.
struct AttemptSettlement {
    /// Absolute whole-query deadline.
    deadline: Instant,
    /// The pinned cut's deadline as a nonnegative Unix epoch millisecond.
    deadline_ms: i64,
}

impl AttemptSettlement {
    /// Derives the terminal settlement values from the attempt's own inputs.
    ///
    /// Every field is fixed once the participant cut is signed: the cut's
    /// deadline is clamped to a nonnegative epoch millisecond because a cut
    /// signed at or before the epoch is not representable on the wire.
    fn new(deadline: Instant, participant_cut: &participant_cut::OracleQueryAttemptCut) -> Self {
        Self {
            deadline,
            deadline_ms: participant_cut.deadline().timestamp_millis().max(0),
        }
    }
}

/// Awaits the first batch and converts one executed attempt into a query stream.
///
/// The first batch is the decision point for the whole attempt. A typed stale
/// object error means a data file the pinned cut referenced was already deleted
/// when the scan reached it; there is no second attempt to move to, so the
/// attempt is cancelled and the query fails. Any other first-batch failure, a
/// missing telemetry guard, or a schema-frame failure breaks to one tail that
/// cancels the attempt and request, drops the batches (releasing the graph
/// inline), and releases the admitted owner before returning. Children still
/// being torn down return their bytes through the shared memory root.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when the first batch does not arrive
/// before the deadline, [`BifrostError::QueryExecutionFailed`] for a stale first
/// batch or a missing telemetry guard, and the mapped first-batch failure
/// otherwise. A returned stream holds `profile` until its terminal, so the
/// profile is emitted only after every descendant settles.
async fn settle_attempt_output(
    output: AttemptOutput,
    settle: AttemptSettlement,
    query_telemetry: &mut Option<QueryTelemetryGuard>,
    profile: Option<Arc<profile::QueryProfile>>,
) -> Result<OracleQueryStream, BifrostError> {
    let AttemptOutput {
        schema,
        mut batches,
        scan_stats,
        degraded_sources,
        admitted,
        running_query,
        query_class,
    } = output;
    let AttemptSettlement {
        deadline,
        deadline_ms,
    } = settle;
    // A cancel before the first batch ends the wait, exactly as a cancel of
    // an open stream ends its next read; the distributed children are then
    // cancelled like any other first-batch failure. It is marked
    // on the query's telemetry as `request_cancel` marks an open stream, so
    // an owner cancelled before its stream opens is recorded as cancelled.
    let (error, phase) = 'failed: {
        let cancellation = admitted.cancellation.clone();
        let next =
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), batches.next());
        let Ok(first) = (tokio::select! {
            first = next => first,
            () = cancellation.cancelled() => {
                if let Some(telemetry) = query_telemetry.as_ref() {
                    telemetry.cancellation_marker().store(true, Ordering::Release);
                }
                break 'failed (BifrostError::QueryExecutionFailed, "first-batch cancellation");
            }
        }) else {
            break 'failed (BifrostError::QueryTimeout, "first-batch timeout");
        };
        if first
            .as_ref()
            .is_some_and(|result| result.as_ref().is_err_and(is_stale_iceberg_object_error))
        {
            admitted.cancellation.cancel();
            drop(batches);
            return release_error(
                deadline,
                admitted,
                BifrostError::QueryExecutionFailed,
                "stale first batch",
            );
        }
        if let Some(error) = map_first_batch_failure(first.as_ref()) {
            break 'failed (error, "first-batch rejection");
        }
        let Some(query_telemetry) = query_telemetry.take() else {
            let error = BifrostError::QueryExecutionFailed;
            break 'failed (error, "missing telemetry");
        };
        let (ipc, schema_frame) = match QueryIpcEncoder::new(&schema) {
            Ok(opened) => opened,
            Err(error) => {
                break 'failed (error, "schema preparation");
            }
        };
        return Ok(OracleQueryStream::new(QueryStreamInput {
            query_class,
            schema_frame,
            ipc,
            batches,
            first,
            admitted,
            deadline,
            deadline_ms,
            degraded_sources,
            query_telemetry,
            scan_stats,
            // Gate attaches its own lifecycle to the returned stream through
            // `with_gate_lifecycle`; nothing on the attempt path owns one.
            gate_lifecycle: None,
            running_query,
            profile,
        }));
    };
    // Every failure before the stream opens cancels the attempt and drops the
    // batches, which releases the graph inline; children still being torn
    // down return their bytes through the shared memory root as they free
    // them. Admission is released before the error reaches the caller.
    admitted.cancellation.cancel();
    admitted.request_cancellation.cancel();
    drop(batches);
    #[cfg(feature = "test-support")]
    analytical::analytical_cleanup_pause_for_test().hold().await;
    release_error(deadline, admitted, error, phase)
}

/// Detail of a physical-planning refusal, which names no dependency internals.
const PHYSICAL_PLANNING_REFUSAL: &str =
    "Inspect bifrost.describe_table and submit a supported SELECT query.";

/// Returns the caller-fault cause of a planning failure, if it has one.
///
/// Walks the wrappers `DataFusion` adds around a typed refusal — context,
/// diagnostic, shared, and the collection the SQL planner gathers when several
/// expressions fail (it reports the first) — down to a SQL, plan, schema, or
/// unsupported-feature error. Any other leaf, including resource exhaustion,
/// is not the caller's SQL and yields `None`.
fn caller_planning_fault(error: &DataFusionError) -> Option<&DataFusionError> {
    let mut cause = error;
    loop {
        cause = match cause {
            DataFusionError::Context(_, source) | DataFusionError::Diagnostic(_, source) => source,
            DataFusionError::Shared(source) => source,
            DataFusionError::Collection(errors) => errors.first()?,
            DataFusionError::SQL(..)
            | DataFusionError::Plan(_)
            | DataFusionError::SchemaError(..)
            | DataFusionError::NotImplemented(_) => return Some(cause),
            _ => return None,
        };
    }
}

/// Maps a failure lowering the caller's SQL to its logical plan.
///
/// A caller-fault cause becomes [`BifrostError::QueryInvalidSql`] carrying the
/// planner's own message, such as `No field named r.valeu. Did you mean
/// 'r.value'?`, so the caller can repair the statement. The message can name
/// only what the session registered, and the session registers only the
/// tables authorization already admitted for this caller, so it reveals no
/// table or column the caller cannot see. Every other failure keeps the
/// general mapping and exposes nothing.
fn map_sql_planning_error(error: &DataFusionError) -> BifrostError {
    tracing::debug!(%error, "Oracle SQL planning refused");
    if datafusion_resources_exhausted(error) {
        return map_datafusion_error(error);
    }
    caller_planning_fault(error).map_or_else(
        || map_datafusion_error(error),
        |cause| BifrostError::QueryInvalidSql {
            detail: cause.strip_backtrace(),
        },
    )
}

/// Maps a failure building the physical plan from an accepted logical plan.
///
/// A caller-fault cause is still a repairable invalid query, but its message
/// may describe Oracle's own operators, so only a fixed repair action is
/// exposed; the complete chain is traced at debug level for operators.
/// Resource refusals and every other failure keep the general mapping.
fn map_query_planning_error(error: &DataFusionError) -> BifrostError {
    tracing::debug!(%error, "Oracle query planning refused");
    if datafusion_resources_exhausted(error) || caller_planning_fault(error).is_none() {
        return map_datafusion_error(error);
    }
    BifrostError::QueryInvalidSql {
        detail: PHYSICAL_PLANNING_REFUSAL.to_owned(),
    }
}

/// Maps a `DataFusion` failure into the stable public catalog.
///
/// Both the pre-stream path and a failure after framing began use this one
/// mapping, so a query reports the same catalog error whichever row fails.
/// A typed resource refusal anywhere in the chain is execution-memory
/// exhaustion, never admission or queue overload; otherwise the catalog error
/// [`QueryCatalogError::find`] reconstructs is returned unchanged, and a
/// failure with no catalog identity is a generic execution failure.
fn map_datafusion_error(error: &datafusion::error::DataFusionError) -> BifrostError {
    tracing::error!(error = %error, "Oracle DataFusion operation failed");
    if datafusion_resources_exhausted(error) {
        return BifrostError::QueryResourcesExhausted;
    }
    QueryCatalogError::find(error).unwrap_or(BifrostError::QueryExecutionFailed)
}

/// A catalogued [`BifrostError`] raised inside query execution.
///
/// Distributed execution forwards an external error between peers as its
/// `Display` text only, so this envelope renders the error's tagged serde
/// form. Every execution site that fails with a catalogued error raises it
/// through [`Self::external`], and [`Self::find`] reads it back on the
/// coordinator, so a worker failure keeps the same code and details as a
/// local one. Locally the typed error also stays reachable as `source`.
#[derive(Debug)]
pub(crate) struct QueryCatalogError(BifrostError);

impl QueryCatalogError {
    /// Wraps `error` as the external `DataFusion` error execution raises.
    pub(crate) fn external(error: BifrostError) -> DataFusionError {
        DataFusionError::External(Box::new(Self(error)))
    }

    /// Returns the catalogued error `error` carries, if any.
    ///
    /// Walks the source chain: a local chain holds the typed error, while a
    /// worker's failure arrives with its innermost error reduced to text,
    /// which is this envelope's tagged serde form whether the worker raised
    /// it as a `DataFusion` or a Parquet external error. Any other leaf text,
    /// malformed or not, carries no catalog identity.
    pub(crate) fn find(error: &(dyn Error + 'static)) -> Option<BifrostError> {
        let mut source = Some(error);
        while let Some(current) = source {
            if let Some(found) = current.downcast_ref::<BifrostError>() {
                return Some(found.clone());
            }
            source = current.source();
            if source.is_none() {
                return serde_json::from_str::<BifrostError>(&current.to_string()).ok();
            }
        }
        None
    }
}

impl Display for QueryCatalogError {
    /// Writes the error's tagged serde form, the text peers forward.
    ///
    /// # Errors
    ///
    /// Returns [`fmt::Error`] when the formatter fails or the error does not
    /// serialize, which its plain string and integer fields never cause.
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let tagged = serde_json::to_string(&self.0).map_err(|_| fmt::Error)?;
        formatter.write_str(&tagged)
    }
}

impl Error for QueryCatalogError {
    /// Exposes the typed error so a local caller can downcast it directly.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// Reports whether any typed `DataFusion` source in an execution error chain is
/// a resource-capacity refusal, including contextual wrappers added by plans.
pub(super) fn datafusion_resources_exhausted(error: &datafusion::error::DataFusionError) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if current
            .downcast_ref::<datafusion::error::DataFusionError>()
            .is_some_and(|error| {
                matches!(
                    error,
                    datafusion::error::DataFusionError::ResourcesExhausted(_)
                )
            })
        {
            return true;
        }
        source = current.source();
    }
    false
}

/// Projects a failed first lookahead before any schema frame can be emitted.
fn map_first_batch_failure(
    first: Option<&Result<RecordBatch, datafusion::error::DataFusionError>>,
) -> Option<BifrostError> {
    first
        .as_ref()
        .and_then(|result| result.as_ref().err())
        .map(map_datafusion_error)
}

/// Derives the identity-bound common-plan placeholder for one pinned Scribe stream.
fn scribe_follower_scan_id(table: &str, node_id: NodeId, writer_epoch: u64) -> String {
    format!(
        "oracle:{table}:scribe:{}:{writer_epoch}:live",
        node_id.as_uuid()
    )
}

/// Detects the sole typed Iceberg object-loss race eligible for a pre-byte replan.
pub fn is_stale_iceberg_object_error(error: &datafusion::error::DataFusionError) -> bool {
    exec::is_stale_iceberg_object_error(error)
}

/// Reports whether an execution error carries the footer tenant proof's refusal.
///
/// Re-exported for the private peer service, which classifies follower stream
/// errors outside this crate and must preserve the tenant-invariant outcome
/// instead of reporting a generic worker failure.
#[must_use]
pub fn is_tenant_invariant_error(error: &datafusion::error::DataFusionError) -> bool {
    exec::is_tenant_invariant_error(error)
}

/// Release an admitted query after an attempt-local terminal error.
///
/// # Errors
///
/// Always returns the caller-supplied original error after the cleanup attempt.
fn release_error<T>(
    _deadline: Instant,
    admitted: AdmittedQueryGuard,
    original: BifrostError,
    phase: &'static str,
) -> Result<T, BifrostError> {
    tracing::error!(phase, error = ?original, "Oracle query released after failure");
    admitted.release();
    Err(original)
}

/// Awaits the actual first physical batch while retaining admission ownership.
///
/// A ready batch returns with the unchanged owner for stream transfer. If the
/// absolute query deadline wins, the one-shot cleanup consumes the owner.
/// Production delegates that cleanup to [`release_error`] so it remains bounded
/// by the same absolute deadline and preserves the query-timeout error.
///
/// # Errors
///
/// Returns the cleanup operation's preserved error after the deadline wins.
#[cfg(test)]
async fn await_first_batch_or_release<F, T, O, C, R>(
    deadline: Instant,
    first_batch: F,
    owner: O,
    cleanup: C,
) -> Result<(T, O), BifrostError>
where
    F: std::future::Future<Output = T>,
    C: FnOnce(O) -> R,
    R: std::future::Future<Output = Result<(T, O), BifrostError>>,
{
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), first_batch).await {
        Ok(first) => Ok((first, owner)),
        Err(_) => cleanup(owner).await,
    }
}

/// Converts one attempt's wall-clock deadline into the monotonic instant every
/// later step of that attempt is bounded by.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when the deadline has already passed
/// or the remaining budget cannot form an instant.
fn instant_deadline(deadline: DateTime<Utc>) -> Result<Instant, BifrostError> {
    let remaining = deadline
        .signed_duration_since(Utc::now())
        .to_std()
        .map_err(|_| BifrostError::QueryTimeout)?;
    Instant::now()
        .checked_add(remaining)
        .ok_or(BifrostError::QueryTimeout)
}
/// Stages the read decision, binds the attempt cancellation token and execution
/// memory pool onto every embedded Vortex scan leaf, and publishes the query's
/// [`bindings::OracleExecutionBindings`] into `retained.config`.
///
/// Shared by [`Oracle::audit_and_bind`] and DB-free unit tests so both exercise
/// the exact production leader audit-and-bind sequence without requiring a live
/// catalog database.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when the deadline has expired, or
/// [`BifrostError::QueryExecutionFailed`] when the audit decision is invalid or
/// the execution lock is missing or already published.
fn audit_and_bind_with(
    audit_sink: &dyn OracleAudit,
    audit: CutAuditInput<'_>,
    retained: &RetainedPhysicalPlan,
    cut_deadline: DateTime<Utc>,
    live: Option<live::LiveDispatch>,
    profile: &profile::QueryProfile,
) -> Result<Arc<OracleExecutionLock>, BifrostError> {
    let _audit_bind = profile.audit_bind.timer();
    let decision = read_decision(
        audit.context,
        &audit.request.sql,
        audit.cuts,
        Some(audit.permission_digest),
        audit.query_class,
        audit.oracle_count,
        audit.deadline,
    )
    .inspect_err(|error| tracing::error!(error = %error, "Oracle read decision is invalid"))?;
    audit_sink.stage_read_decision(audit.context, decision);
    let admitted = audit.admitted;
    vortex_scan::bind_plan_attempt_context(
        retained.root.as_ref(),
        Some(admitted.cancellation.clone()),
        admitted
            .execution()
            .map(|exec| Arc::clone(exec.memory_pool())),
    );
    let lock = retained
        .config
        .get_extension::<OracleExecutionLock>()
        .ok_or(BifrostError::QueryExecutionFailed)?;
    let value = bindings::OracleExecutionBindings::new(bindings::OracleExecutionBindingInputs {
        grant: bindings::OracleExecutionGrant {
            query_class: audit.query_class,
            cancellation: admitted.cancellation.clone(),
            deadline: cut_deadline,
        },
        live,
        degraded: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    if retained.live_listing_lost {
        live::record_live_tail_unavailable(value.degraded());
    }
    lock.set(value)
        .map_err(|_| BifrostError::QueryExecutionFailed)?;
    Ok(lock)
}

/// Executes one retained root, graphless or on the Analytical graph, against
/// explicit resource, Analytical handle, and audit owners.
///
/// Shared by [`Oracle::execute_retained_root`] and the crate-level
/// retained-root dispatch tests so tests exercise the exact Interactive and
/// Analytical admission, leasing, publication, dispatch, and metric-fold path
/// without needing a live catalog database.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTimeout`] when process pressure keeps the
/// query paused past its deadline,
/// [`BifrostError::OracleRoleUnavailable`] when an Analytical root has no
/// handle or attempt identity, and otherwise the stable admission, supervisor,
/// reservation, runtime, or `DataFusion` execution error.
async fn execute_retained_root_with(
    resources: &OracleResources,
    analytical: Option<&analytical::AnalyticalExecutionHandle>,
    audit: &Arc<dyn OracleAudit>,
    input: RetainedExecutionInput<'_>,
) -> Result<CutExecution, BifrostError> {
    let RetainedExecutionInput {
        retained,
        query_class,
        context,
        admitted,
        participant_cut,
        deadline,
        analytical: analytical_attempt,
        running_query,
        profile,
    } = input;
    let RetainedPhysicalPlan {
        config,
        root,
        analyze,
        ..
    } = retained;
    // Process pressure pauses the query before it executes; it then
    // runs as Bifrost work of its tenant on the shared CPU lanes.
    let workloads = resources.workloads();
    let operation = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        workloads.admit(Workload::Bifrost, Some(context.data_tenant_id), None),
    )
    .await
    .map_err(|_| BifrostError::QueryTimeout)?;
    let lanes = workloads.lanes().clone();
    let (handle, attempt) = match query_class {
        // Only a node that composed the handle plans a distributed root, so
        // an Analytical class without one is a broken invariant, never a
        // reason to run the root locally under the wrong class.
        QueryClass::Analytical => analytical
            .zip(analytical_attempt)
            .ok_or(BifrostError::OracleRoleUnavailable)?,
        QueryClass::Interactive => {
            admitted.retain_root(&root, profile);
            let task = admitted.execution_task(config)?;
            let scan_stats = OracleQueryScanStats::from_plan(root.as_ref());
            let schema = Explanation::schema(&root, analyze);
            let batches =
                execute_dispatched_plan(lanes, operation, &root, analyze, task, |batches| {
                    audit_tenant_refusal_with(audit, context, batches)
                })
                .await?;
            return Ok(CutExecution {
                schema,
                batches,
                scan_stats,
                degraded_sources: Arc::new(std::sync::Mutex::new(Vec::new())),
                query_class: QueryClass::Interactive,
            });
        }
    };
    let (leader, ownership) = handle.lease_session(analytical::AnalyticalLeaseInputs {
        attempt,
        cut: participant_cut,
        context,
        admitted,
        config,
        deadline: tokio::time::Instant::from_std(deadline),
    })?;
    let graph = ownership.key().graph();
    admitted.analytical = Some(ownership);
    // Execution moves the public entry onto the graph: from here the graph
    // is what "running" describes, and only its joined cleanup may retire
    // it. A refusal leaves the owner on the stream, which still fails it.
    if let Some(owner) = running_query.take()
        && let Err(returned) = handle.retain_running_query(graph, owner)
    {
        *running_query = Some(*returned);
    }
    // Published only after activation and immediately before dispatch, so
    // no follower is charged for a graph that never opened.
    if let Some(ownership) = admitted.analytical.as_mut() {
        ownership.publish_participants().await?;
    }
    let mut scan_stats = OracleQueryScanStats::from_plan(root.as_ref());
    let schema = Explanation::schema(&root, analyze);
    let batches = execute_dispatched_plan(
        lanes,
        operation,
        &root,
        analyze,
        leader.task_ctx(),
        |batches| audit_tenant_refusal_with(audit, context, batches),
    )
    .await?;
    if let Some(ownership) = admitted.analytical.as_ref() {
        ownership.retain_metric_fold(analytical::AnalyticalGraphMetricFold::new(
            root,
            scan_stats.open_distributed_scan(),
            Arc::clone(profile),
        ))?;
    }
    Ok(CutExecution {
        schema,
        batches,
        scan_stats,
        degraded_sources: Arc::new(std::sync::Mutex::new(Vec::new())),
        query_class: QueryClass::Analytical,
    })
}

/// Audits the first footer-tenant refusal `batches` fails with, once.
///
/// Every tier proves each opened file's footer tenant inside the shared scan,
/// on this leader or on a follower; the refusal reaches the leader as a stream
/// error. Auditing where the authenticated `context` lives ensures one query
/// stages at most one `tenant_file` security event while passing the stream
/// error through unchanged.
fn audit_tenant_refusal_with(
    audit: &Arc<dyn OracleAudit>,
    context: &AuthorizedQueryContext,
    batches: SendableRecordBatchStream,
) -> SendableRecordBatchStream {
    let schema = batches.schema();
    let audit = Arc::clone(audit);
    let mut context = Some(context.clone());
    let stream = batches.inspect(move |item| {
        let Err(error) = item else {
            return;
        };
        if QueryCatalogError::find(error) != Some(BifrostError::QueryTenantInvariant) {
            return;
        }
        let Some(query) = context.take() else {
            return;
        };
        metrics::counter!(
            "bifrost_oracle_security_events_total",
            "event_class" => "tenant_file"
        )
        .increment(1);
        audit.stage_security_violation(
            VerifiedSecurityContext {
                query,
                query_digest: None,
            },
            BifrostSecurityViolation {
                violation: BifrostSecurityViolationKind::TenantFile,
                phase: BifrostSecurityPhase::Source,
            },
        );
    });
    Box::pin(datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(schema, stream))
}

/// Returns `true` when `plan` is a single-partition metadata-only or
/// single-batch scalar aggregate/empty plan that can bypass `laned_batches`'s
/// per-batch lane hop wrapper after starting on a CPU lane.
fn is_single_batch_plan(plan: &dyn ExecutionPlan) -> bool {
    use datafusion::physical_plan::ExecutionPlanProperties as _;

    if plan.output_partitioning().partition_count() > 1 {
        return false;
    }
    let any = plan as &dyn std::any::Any;
    if any.is::<datafusion::physical_plan::empty::EmptyExec>()
        || any.is::<datafusion::physical_plan::placeholder_row::PlaceholderRowExec>()
    {
        return true;
    }
    if let Some(proj) = any.downcast_ref::<datafusion::physical_plan::projection::ProjectionExec>()
    {
        return is_single_batch_plan(proj.input().as_ref());
    }
    if let Some(coalesce) =
        any.downcast_ref::<datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec>()
    {
        return is_single_batch_plan(coalesce.input().as_ref());
    }
    if let Some(limit) = any.downcast_ref::<datafusion::physical_plan::limit::GlobalLimitExec>() {
        return limit.fetch() == Some(0) || is_single_batch_plan(limit.input().as_ref());
    }
    if let Some(agg) = any.downcast_ref::<datafusion::physical_plan::aggregates::AggregateExec>() {
        return agg.group_expr().is_empty();
    }
    if any.is::<fused::FusedScalarAggregateExec>()
        || any.is::<fused::FusedTwoPassTopKExec>()
        || any.is::<fused::FusedUnorderedLimitExec>()
    {
        return true;
    }
    if let Some(agg) = any.downcast_ref::<fused::FusedDistinctRidersExec>() {
        return agg.is_scalar_aggregate();
    }
    if let Some(agg) = any.downcast_ref::<vortex_engine::VortexAggregateExec>() {
        return agg.is_scalar_aggregate();
    }
    if let Some(dist) = any.downcast_ref::<datafusion_distributed::DistributedExec>() {
        return dist
            .children()
            .first()
            .is_some_and(|child| is_single_batch_plan(child.as_ref()));
    }
    false
}

/// Pass-through stream wrapper that keeps `operation` live until the stream
/// drops without re-acquiring a CPU lane on each `poll_next`.
struct OperationBoundStream {
    /// Underlying single-batch result stream.
    inner: SendableRecordBatchStream,
    /// Admitted Bifrost operation held until the stream drops.
    _operation: wyrd_runtime::resources::Operation,
}

impl futures_util::Stream for OperationBoundStream {
    type Item = datafusion::error::Result<arrow::record_batch::RecordBatch>;

    /// Polls the wrapped single-batch stream directly without re-entering CPU lanes.
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl datafusion::execution::RecordBatchStream for OperationBoundStream {
    /// Returns the underlying stream schema.
    fn schema(&self) -> arrow::datatypes::SchemaRef {
        self.inner.schema()
    }
}

/// Start a query's execution with `start` on the process CPU `lanes` as
/// `operation`'s work, then poll its stream as [`laned_batches`] does, so
/// the entry execution, and any work it spawns, runs laned like every batch.
///
/// # Errors
/// Returns `start`'s error when the query cannot start.
#[cfg(test)]
async fn laned_execution(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    start: impl FnOnce() -> Result<SendableRecordBatchStream, BifrostError>,
) -> Result<SendableRecordBatchStream, BifrostError> {
    laned_execution_with_bypass(lanes, operation, false, start).await
}

/// Executes `root` through Oracle's CPU-lane dispatch boundary, bypassing the
/// per-batch [`laned_batches`] wrapper only when `!analyze` and
/// [`is_single_batch_plan`] proves the physical root is a single-partition
/// metadata or scalar-aggregate plan.
///
/// Shared by both `QueryClass::Interactive` and `QueryClass::Analytical` in
/// [`Oracle::execute_retained_root`].
///
/// # Errors
///
/// Returns the mapped DataFusion execution error when starting `root` fails.
async fn execute_dispatched_plan(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    root: &Arc<dyn ExecutionPlan>,
    analyze: bool,
    task: Arc<datafusion::execution::TaskContext>,
    wrap: impl FnOnce(SendableRecordBatchStream) -> SendableRecordBatchStream,
) -> Result<SendableRecordBatchStream, BifrostError> {
    let bypass_laned_batches = !analyze && is_single_batch_plan(root.as_ref());
    laned_execution_with_bypass(lanes, operation, bypass_laned_batches, || {
        let batches = Explanation::execute(root, analyze, task)
            .map_err(|error| map_datafusion_error(&error))?;
        Ok(wrap(batches))
    })
    .await
}

/// Like `laned_execution`, optionally bypassing the per-batch
/// [`laned_batches`] unfold wrapper for single-batch / metadata-only plans
/// while still starting on a CPU lane and keeping `operation` live until drop.
///
/// # Errors
/// Returns `start`'s error when the query cannot start.
async fn laned_execution_with_bypass(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    bypass_laned_batches: bool,
    start: impl FnOnce() -> Result<SendableRecordBatchStream, BifrostError>,
) -> Result<SendableRecordBatchStream, BifrostError> {
    let batches = lanes
        .laned(operation.context(), async move { start() })
        .await?;
    if bypass_laned_batches {
        Ok(Box::pin(OperationBoundStream {
            inner: batches,
            _operation: operation,
        }))
    } else {
        Ok(laned_batches(lanes, operation, batches))
    }
}

/// `batches` with every poll on the process CPU `lanes` as `operation`'s
/// work, holding no lane between batches; the stream keeps `operation` live
/// until it drops, so the query counts as Bifrost demand while it runs.
fn laned_batches(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    batches: SendableRecordBatchStream,
) -> SendableRecordBatchStream {
    let schema = batches.schema();
    let context = operation.context();
    let stream =
        futures_util::stream::unfold((batches, operation), move |(mut batches, operation)| {
            let lanes = lanes.clone();
            async move {
                let next = lanes.laned(context, batches.next()).await?;
                Some((next, (batches, operation)))
            }
        });
    Box::pin(datafusion::physical_plan::stream::RecordBatchStreamAdapter::new(schema, stream))
}

#[cfg(test)]
mod tests {
    use super::participant_cut::tests::lease;
    use super::*;
    use wyrd_runtime::{BifrostPermissionScope, BifrostTableScope};

    /// Every batch of a laned query stream is produced on a lane as the
    /// query's work, and the stream keeps the query's operation live.
    ///
    /// # Panics
    /// Panics when a batch is produced unlaned or as other work, or a lane
    /// stays held after the stream ends.
    #[tokio::test]
    async fn laned_batches_poll_each_batch_on_a_lane() {
        use datafusion::arrow::array::{ArrayRef, Int64Array};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::arrow::record_batch::RecordBatch;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
        use wyrd_runtime::resources::{ProcessResources, WorkContext, Workload};

        let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = process.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let context = operation.context();
        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
        let batch_schema = Arc::clone(&schema);
        let produced = futures_util::stream::iter(0..3).map(move |n| {
            assert_eq!(WorkContext::current(), Some(context), "batch {n} ran laned");
            let column: ArrayRef = Arc::new(Int64Array::from(vec![n]));
            Ok(RecordBatch::try_new(Arc::clone(&batch_schema), vec![column]).expect("batch"))
        });
        let batches = laned_batches(
            workloads.lanes().clone(),
            operation,
            Box::pin(RecordBatchStreamAdapter::new(schema, produced)),
        );
        let collected: Vec<_> = batches.collect().await;
        assert_eq!(collected.len(), 3);
        assert_eq!(
            workloads.lanes().free(),
            1,
            "no lane is held after the stream"
        );
    }

    /// A query's entry execution runs on a lane as the query's work, before
    /// its first batch is polled, and holds no lane once it has started.
    ///
    /// # Panics
    /// Panics when the query starts unlaned or as other work, or a lane
    /// stays held after the start.
    #[tokio::test]
    async fn laned_execution_starts_the_query_on_a_lane() {
        use datafusion::arrow::datatypes::Schema;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
        use wyrd_runtime::resources::{ProcessResources, WorkContext, Workload};

        let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let workloads = process.workloads();
        let operation = workloads.begin(Workload::Bifrost, None, None);
        let context = operation.context();
        let lanes = workloads.lanes().clone();
        let started = laned_execution(lanes.clone(), operation, || {
            assert_eq!(
                WorkContext::current(),
                Some(context),
                "the query starts laned"
            );
            assert_eq!(lanes.free(), 0, "the start holds the only lane");
            let schema = Arc::new(Schema::empty());
            Ok(Box::pin(RecordBatchStreamAdapter::new(
                schema,
                futures_util::stream::empty(),
            )) as SendableRecordBatchStream)
        })
        .await;
        assert!(started.is_ok(), "the query starts");
        assert_eq!(
            workloads.lanes().free(),
            1,
            "no lane is held after the start"
        );
    }

    /// Proves [`execute_dispatched_plan`] (shared by Interactive and Analytical
    /// dispatch) bypasses per-batch lane wrapping only for eligible single-batch
    /// plans with `analyze == false`, while `EXPLAIN ANALYZE`, grouped
    /// aggregates, and general streaming plans stay laned per batch.
    ///
    /// # Panics
    ///
    /// Panics when an eligible single-batch plan polls on a CPU lane, when
    /// `analyze == true` or a streaming plan bypasses per-batch lane wrapping,
    /// or when CPU lanes remain held after execution.
    #[tokio::test]
    async fn s10_single_batch_dispatch_bypasses_per_batch_lane_wrapping_while_multi_batch_stays_laned()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use datafusion::arrow::array::{ArrayRef, Int64Array};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::arrow::record_batch::RecordBatch;
        use datafusion::execution::TaskContext;
        use datafusion::physical_expr::expressions::lit;
        use datafusion::physical_plan::aggregates::{
            AggregateExec, AggregateMode, PhysicalGroupBy,
        };
        use datafusion::physical_plan::empty::EmptyExec;
        use datafusion::physical_plan::filter::FilterExec;
        use datafusion::physical_plan::placeholder_row::PlaceholderRowExec;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
        use datafusion::physical_plan::{DisplayAs, DisplayFormatType, PlanProperties};
        use wyrd_runtime::resources::{ProcessResources, WorkContext, Workload};

        /// Minimal 1-partition `ExecutionPlan` that records whether `execute`
        /// and `poll_next` ran inside the query's CPU-lane `WorkContext`.
        #[derive(Debug)]
        struct LaneProbeExec {
            /// Output schema of the emitted batch.
            schema: Arc<Schema>,
            /// Partitioning and equivalence properties.
            props: Arc<PlanProperties>,
            /// Expected lane `WorkContext` of the enclosing query operation.
            expected_context: WorkContext,
            /// Count of `execute` calls observed inside `expected_context`.
            start_laned: Arc<AtomicUsize>,
            /// Count of stream batch polls observed inside `expected_context`.
            poll_laned: Arc<AtomicUsize>,
            /// Count of stream batch polls observed outside `expected_context`.
            poll_unlaned: Arc<AtomicUsize>,
        }

        impl DisplayAs for LaneProbeExec {
            /// Formats the test probe node name.
            fn fmt_as(
                &self,
                _t: DisplayFormatType,
                f: &mut std::fmt::Formatter<'_>,
            ) -> std::fmt::Result {
                write!(f, "LaneProbeExec")
            }
        }

        impl ExecutionPlan for LaneProbeExec {
            /// Returns the plan node name.
            fn name(&self) -> &'static str {
                "LaneProbeExec"
            }
            /// Returns cached plan properties.
            fn properties(&self) -> &Arc<PlanProperties> {
                &self.props
            }
            /// Visits no child expressions.
            fn apply_expressions(
                &self,
                _f: &mut dyn FnMut(
                    &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                ) -> datafusion::error::Result<
                    datafusion::common::tree_node::TreeNodeRecursion,
                >,
            ) -> datafusion::error::Result<datafusion::common::tree_node::TreeNodeRecursion>
            {
                Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
            }
            /// Returns no child plans.
            fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
                Vec::new()
            }
            /// Returns self unchanged because this leaf has no children.
            fn with_new_children(
                self: Arc<Self>,
                _children: Vec<Arc<dyn ExecutionPlan>>,
            ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
                Ok(self)
            }
            /// Records `execute` lane context and returns a one-batch probe stream.
            fn execute(
                &self,
                _partition: usize,
                _context: Arc<TaskContext>,
            ) -> datafusion::error::Result<SendableRecordBatchStream> {
                if WorkContext::current() == Some(self.expected_context) {
                    self.start_laned.fetch_add(1, Ordering::SeqCst);
                }
                let schema = Arc::clone(&self.schema);
                let expected = self.expected_context;
                let poll_laned = Arc::clone(&self.poll_laned);
                let poll_unlaned = Arc::clone(&self.poll_unlaned);
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(vec![10, 20])) as ArrayRef],
                )?;
                let s = futures_util::stream::once(async move {
                    if WorkContext::current() == Some(expected) {
                        poll_laned.fetch_add(1, Ordering::SeqCst);
                    } else {
                        poll_unlaned.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(batch)
                });
                Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
            }
        }

        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
        let empty = EmptyExec::new(Arc::clone(&schema));
        let props = empty.properties().clone();
        let count_expr = Arc::new(
            datafusion::physical_expr::aggregate::AggregateExprBuilder::new(
                datafusion::functions_aggregate::count::count_udaf(),
                vec![lit(1)],
            )
            .schema(Arc::clone(&schema))
            .alias("cnt")
            .build()
            .expect("count aggregate expr"),
        );

        let run_case = |plan: Arc<dyn ExecutionPlan>,
                        analyze: bool,
                        lanes: wyrd_runtime::resources::CpuLanes,
                        operation: wyrd_runtime::resources::Operation,
                        expected_ctx: WorkContext,
                        outer_poll_laned: Arc<AtomicUsize>,
                        outer_poll_unlaned: Arc<AtomicUsize>| async move {
            let stream = execute_dispatched_plan(
                lanes,
                operation,
                &plan,
                analyze,
                Arc::new(TaskContext::default()),
                move |mut b| {
                    let schema = b.schema();
                    let observed = futures_util::stream::poll_fn(move |cx| {
                        let poll = b.as_mut().poll_next(cx);
                        if matches!(poll, std::task::Poll::Ready(Some(_))) {
                            if WorkContext::current() == Some(expected_ctx) {
                                outer_poll_laned.fetch_add(1, Ordering::SeqCst);
                            } else {
                                outer_poll_unlaned.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        poll
                    });
                    Box::pin(RecordBatchStreamAdapter::new(schema, observed))
                },
            )
            .await
            .expect("dispatch succeeds");
            stream
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .expect("batches succeed")
        };

        // 1. Eligible scalar AggregateExec (`analyze = false`): starts laned,
        //    bypasses per-batch lane wrapping on poll_next.
        let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
        let op1 = process.workloads().begin(Workload::Bifrost, None, None);
        let ctx1 = op1.context();
        let start1 = Arc::new(AtomicUsize::new(0));
        let poll_laned1 = Arc::new(AtomicUsize::new(0));
        let poll_unlaned1 = Arc::new(AtomicUsize::new(0));
        let probe1: Arc<dyn ExecutionPlan> = Arc::new(LaneProbeExec {
            schema: Arc::clone(&schema),
            props: props.clone(),
            expected_context: ctx1,
            start_laned: Arc::clone(&start1),
            poll_laned: Arc::clone(&poll_laned1),
            poll_unlaned: Arc::clone(&poll_unlaned1),
        });
        let scalar_agg: Arc<dyn ExecutionPlan> = Arc::new(
            AggregateExec::try_new(
                AggregateMode::Single,
                PhysicalGroupBy::default(),
                vec![Arc::clone(&count_expr)],
                vec![None],
                probe1,
                Arc::clone(&schema),
            )
            .expect("scalar agg"),
        );
        let outer_laned1 = Arc::new(AtomicUsize::new(0));
        let outer_unlaned1 = Arc::new(AtomicUsize::new(0));
        let out1 = run_case(
            scalar_agg,
            false,
            process.workloads().lanes().clone(),
            op1,
            ctx1,
            Arc::clone(&outer_laned1),
            Arc::clone(&outer_unlaned1),
        )
        .await;
        assert_eq!(out1.len(), 1);
        assert_eq!(start1.load(Ordering::SeqCst), 1, "start ran on a CPU lane");
        assert_eq!(
            outer_laned1.load(Ordering::SeqCst),
            0,
            "eligible scalar aggregate must bypass per-batch lane wrapping"
        );
        assert_eq!(outer_unlaned1.load(Ordering::SeqCst), 1);
        assert_eq!(poll_laned1.load(Ordering::SeqCst), 0);
        assert_eq!(poll_unlaned1.load(Ordering::SeqCst), 1);
        assert_eq!(process.workloads().lanes().free(), 1);

        // 2. Same scalar AggregateExec with `analyze = true` (`EXPLAIN ANALYZE`):
        //    must NOT bypass per-batch lane wrapping.
        let op2 = process.workloads().begin(Workload::Bifrost, None, None);
        let ctx2 = op2.context();
        let start2 = Arc::new(AtomicUsize::new(0));
        let poll_laned2 = Arc::new(AtomicUsize::new(0));
        let poll_unlaned2 = Arc::new(AtomicUsize::new(0));
        let outer_laned2 = Arc::new(AtomicUsize::new(0));
        let outer_unlaned2 = Arc::new(AtomicUsize::new(0));
        let probe2: Arc<dyn ExecutionPlan> = Arc::new(LaneProbeExec {
            schema: Arc::clone(&schema),
            props: props.clone(),
            expected_context: ctx2,
            start_laned: Arc::clone(&start2),
            poll_laned: Arc::clone(&poll_laned2),
            poll_unlaned: Arc::clone(&poll_unlaned2),
        });
        let scalar_agg_analyze: Arc<dyn ExecutionPlan> = Arc::new(
            AggregateExec::try_new(
                AggregateMode::Single,
                PhysicalGroupBy::default(),
                vec![count_expr],
                vec![None],
                probe2,
                Arc::clone(&schema),
            )
            .expect("scalar agg"),
        );
        let out2 = run_case(
            scalar_agg_analyze,
            true,
            process.workloads().lanes().clone(),
            op2,
            ctx2,
            Arc::clone(&outer_laned2),
            Arc::clone(&outer_unlaned2),
        )
        .await;
        assert!(!out2.is_empty());
        assert!(
            outer_laned2.load(Ordering::SeqCst) >= 1,
            "EXPLAIN ANALYZE must stay laned per batch"
        );
        assert_eq!(outer_unlaned2.load(Ordering::SeqCst), 0);

        // 3. General streaming plan (`FilterExec`, `analyze = false`):
        //    must NOT bypass per-batch lane wrapping.
        let op3 = process.workloads().begin(Workload::Bifrost, None, None);
        let ctx3 = op3.context();
        let start3 = Arc::new(AtomicUsize::new(0));
        let poll_laned3 = Arc::new(AtomicUsize::new(0));
        let poll_unlaned3 = Arc::new(AtomicUsize::new(0));
        let outer_laned3 = Arc::new(AtomicUsize::new(0));
        let outer_unlaned3 = Arc::new(AtomicUsize::new(0));
        let probe3: Arc<dyn ExecutionPlan> = Arc::new(LaneProbeExec {
            schema: Arc::clone(&schema),
            props,
            expected_context: ctx3,
            start_laned: Arc::clone(&start3),
            poll_laned: Arc::clone(&poll_laned3),
            poll_unlaned: Arc::clone(&poll_unlaned3),
        });
        let filter_plan: Arc<dyn ExecutionPlan> =
            Arc::new(FilterExec::try_new(lit(true), probe3).expect("filter plan"));
        let out3 = run_case(
            filter_plan,
            false,
            process.workloads().lanes().clone(),
            op3,
            ctx3,
            Arc::clone(&outer_laned3),
            Arc::clone(&outer_unlaned3),
        )
        .await;
        assert_eq!(out3.len(), 1);
        assert_eq!(out3[0].num_rows(), 2);
        assert_eq!(
            outer_laned3.load(Ordering::SeqCst),
            1,
            "streaming FilterExec must stay laned per batch"
        );
        assert_eq!(outer_unlaned3.load(Ordering::SeqCst), 0);
        assert_eq!(poll_laned3.load(Ordering::SeqCst), 1);
        assert_eq!(poll_unlaned3.load(Ordering::SeqCst), 0);

        // Metadata-only PlaceholderRowExec is also eligible.
        let placeholder: Arc<dyn ExecutionPlan> =
            Arc::new(PlaceholderRowExec::new(Arc::clone(&schema)));
        assert!(is_single_batch_plan(placeholder.as_ref()));
    }

    /// Drives the retained-root execution entry point with `DistributedExec`
    /// roots and proves eligible single-batch Analytical plans bypass per-batch
    /// lane wrapping while multibatch, `EXPLAIN ANALYZE`, error, and
    /// cancellation controls preserve lane, graph, and security-audit cleanup.
    ///
    /// # Panics
    ///
    /// Panics when a `DistributedExec` root does not classify as Analytical,
    /// when the eligible single-batch root fails to bypass per-batch lane
    /// wrapping while CPU lanes are held, when multibatch or `analyze`
    /// bypasses lanes, or when error/cancellation leaves lanes, graphs, or
    /// audits unsettled.
    #[tokio::test]
    async fn r3_analytical_retained_root_selects_bypass() {
        use datafusion::arrow::array::{ArrayRef, Int64Array};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::arrow::record_batch::RecordBatch;
        use datafusion::execution::TaskContext;
        use datafusion::physical_expr::expressions::lit;
        use datafusion::physical_plan::aggregates::{
            AggregateExec, AggregateMode, PhysicalGroupBy,
        };
        use datafusion::physical_plan::empty::EmptyExec;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
        use datafusion::physical_plan::{DisplayAs, DisplayFormatType, PlanProperties};
        use datafusion_distributed::DistributedExec;

        /// Stage authority stub for leader-only retained-root tests.
        struct LeaderOnlyStageAuthority;

        #[async_trait::async_trait]
        impl peer::OracleStageAuthority for LeaderOnlyStageAuthority {
            /// Refuses follower stage calls because this unit test runs only
            /// the leader's local head stage.
            ///
            /// # Errors
            ///
            /// Always returns [`peer::PeerSecurityError::Claims`].
            async fn authorize_stage(
                &self,
                _context: &wyrd_spec::vala::api::PeerContext,
                _binding: &peer::StageBinding,
                _body: &[u8],
                _now: DateTime<Utc>,
            ) -> Result<peer::AuthorizedStage, peer::PeerSecurityError> {
                Err(peer::PeerSecurityError::Claims)
            }
        }

        /// Audit recorder verifying tenant-file refusals on `DistributedExec`.
        #[derive(Default)]
        struct RecordingOracleAudit {
            /// Security violations staged by the leader stream wrapper.
            violations: Mutex<Vec<BifrostSecurityViolation>>,
        }

        impl OracleAudit for RecordingOracleAudit {
            /// Ignores read decisions in this execution-boundary test.
            fn stage_read_decision(
                &self,
                _context: &AuthorizedQueryContext,
                _decision: BifrostQueryReadDecision,
            ) {
            }

            /// Records staged security violations for assertion.
            fn stage_security_violation(
                &self,
                _context: VerifiedSecurityContext,
                violation: BifrostSecurityViolation,
            ) {
                self.violations
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(violation);
            }
        }

        /// Deterministic 1-partition plan yielding configured batch items or
        /// awaiting cancellation.
        #[derive(Debug)]
        struct ControlledExec {
            /// Output schema of yielded batches.
            schema: Arc<Schema>,
            /// Partitioning and execution properties.
            props: Arc<PlanProperties>,
            /// Fixed outcome mode for this test instance.
            mode: ControlledMode,
            /// Signals once `execute` has started on a CPU lane.
            started: Arc<tokio::sync::Notify>,
            /// Signals once the first batch has been handed off to the downstream
            /// consumer stream without requiring the full stream to drain.
            first_ready: Arc<tokio::sync::Notify>,
            /// Signals once all batches have been yielded to the caller stream.
            produced: Arc<tokio::sync::Notify>,
        }

        /// Behavior variant for [`ControlledExec`].
        #[derive(Debug, Clone)]
        enum ControlledMode {
            /// Emits the given number of 1-row batches.
            Batches(usize),
            /// Fails with a tenant-invariant external error.
            TenantError,
            /// Blocks until dropped/cancelled.
            Pending,
        }

        impl DisplayAs for ControlledExec {
            /// Formats the test execution node name.
            fn fmt_as(
                &self,
                _t: DisplayFormatType,
                f: &mut std::fmt::Formatter<'_>,
            ) -> std::fmt::Result {
                write!(f, "ControlledExec")
            }
        }

        impl ExecutionPlan for ControlledExec {
            /// Returns the plan node name.
            fn name(&self) -> &'static str {
                "ControlledExec"
            }
            /// Returns cached plan properties.
            fn properties(&self) -> &Arc<PlanProperties> {
                &self.props
            }
            /// Visits no child expressions.
            fn apply_expressions(
                &self,
                _f: &mut dyn FnMut(
                    &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                ) -> datafusion::error::Result<
                    datafusion::common::tree_node::TreeNodeRecursion,
                >,
            ) -> datafusion::error::Result<datafusion::common::tree_node::TreeNodeRecursion>
            {
                Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
            }
            /// Returns no child plans.
            fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
                Vec::new()
            }
            /// Returns self unchanged because this leaf has no children.
            fn with_new_children(
                self: Arc<Self>,
                _children: Vec<Arc<dyn ExecutionPlan>>,
            ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
                Ok(self)
            }
            /// Produces the configured batch stream and notifies synchronization
            /// latches.
            fn execute(
                &self,
                _partition: usize,
                _context: Arc<TaskContext>,
            ) -> datafusion::error::Result<SendableRecordBatchStream> {
                self.started.notify_one();
                let schema = Arc::clone(&self.schema);
                let first_ready = Arc::clone(&self.first_ready);
                let produced = Arc::clone(&self.produced);
                match self.mode {
                    ControlledMode::Batches(count) => {
                        let stream_schema = Arc::clone(&schema);
                        let s = async_stream::stream! {
                            for idx in 0..count {
                                let value = i64::try_from(idx + 1).expect("batch index fits i64");
                                let batch = RecordBatch::try_new(
                                    Arc::clone(&stream_schema),
                                    vec![Arc::new(Int64Array::from(vec![value])) as ArrayRef],
                                )?;
                                yield Ok(batch);
                                if idx == 0 {
                                    first_ready.notify_one();
                                }
                            }
                            produced.notify_one();
                        };
                        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
                    }
                    ControlledMode::TenantError => {
                        let s = futures_util::stream::once(async move {
                            produced.notify_one();
                            Err(QueryCatalogError::external(
                                BifrostError::QueryTenantInvariant,
                            ))
                        });
                        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
                    }
                    ControlledMode::Pending => {
                        let stream_schema = Arc::clone(&schema);
                        let s = async_stream::stream! {
                            std::future::pending::<()>().await;
                            let batch = RecordBatch::try_new(
                                Arc::clone(&stream_schema),
                                vec![Arc::new(Int64Array::from(vec![0])) as ArrayRef],
                            )?;
                            yield Ok(batch);
                        };
                        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
                    }
                }
            }
        }

        /// Holds every CPU lane in `lanes` until the returned leases drop.
        ///
        /// # Panics
        ///
        /// Panics if any CPU lane remains free after acquiring `total_lanes` leases.
        async fn hold_all_lanes(
            lanes: &wyrd_runtime::resources::CpuLanes,
            workloads: &wyrd_runtime::resources::WorkloadManager,
            total_lanes: usize,
        ) -> Vec<(
            wyrd_runtime::resources::LaneLease,
            wyrd_runtime::resources::Operation,
        )> {
            let mut held = Vec::with_capacity(total_lanes);
            for _ in 0..total_lanes {
                let op = workloads.begin(Workload::Bifrost, None, None);
                let lease = lanes.acquire(op.context()).await;
                held.push((lease, op));
            }
            assert_eq!(lanes.free(), 0, "all CPU lanes must be held");
            held
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let resources = crate::resources::OracleResources::for_test();
        let lanes = resources.workloads().lanes().clone();
        let total_lanes = lanes.free();
        assert!(total_lanes >= 1);

        let local_role = lease(1, ClusterRole::Oracle, 1);
        let registered_role = RegisteredRole {
            key: local_role.key,
            fencing_token: local_role.fencing_token,
            capabilities: local_role.capabilities.clone(),
        };
        let node_id = local_role.key.node_id;
        let snapshot = ClusterSnapshot::observed(vec![local_role], Utc::now());
        let admission = Arc::new(
            OracleAdmission::with_config(
                registered_role,
                true,
                admission::OracleAdmissionConfig::from(&OracleConfig::default()),
                resources.clone(),
            )
            .expect("admission"),
        );
        admission.refresh(&snapshot);
        let reservations = Arc::new(dispatcher::ReservationRegistry::new(4, 16));
        let handle = compose_analytical_handle(AnalyticalCompositionInputs {
            authority: Arc::new(LeaderOnlyStageAuthority),
            node_id,
            fence: 1,
            reservations,
            peer_transports: None,
            peer_tls: dispatcher::BifrostPeerTls::unreachable_for_test(),
            objects: exec::tests::warehouse_objects(dir.path()),
            file_scan_bytes_per_task: None,
            workloads: resources.workloads().clone(),
        });
        let recorder = Arc::new(RecordingOracleAudit::default());
        let audit: Arc<dyn OracleAudit> = Arc::clone(&recorder) as Arc<dyn OracleAudit>;
        let running_queries = Arc::new(RunningQueryRegistry::new());
        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
        let props = EmptyExec::new(Arc::clone(&schema)).properties().clone();
        let count_expr = Arc::new(
            datafusion::physical_expr::aggregate::AggregateExprBuilder::new(
                datafusion::functions_aggregate::count::count_udaf(),
                vec![lit(1)],
            )
            .schema(Arc::clone(&schema))
            .alias("cnt")
            .build()
            .expect("count aggregate expr"),
        );

        let start_analytical = |root: Arc<dyn ExecutionPlan>, analyze: bool| {
            let resources = resources.clone();
            let handle = Arc::clone(&handle);
            let audit = Arc::clone(&audit);
            let admission = Arc::clone(&admission);
            let snapshot = snapshot.clone();
            let running_queries = Arc::clone(&running_queries);
            async move {
                let context = payload_context(&[]);
                let query_class = exec::query_class_for_root(root.as_ref());
                assert_eq!(query_class, QueryClass::Analytical);
                let attempt_id = QueryId::new(uuid::Uuid::now_v7());
                let wall_deadline = Utc::now() + chrono::Duration::seconds(30);
                let deadline = Instant::now() + Duration::from_secs(30);
                let participant_cut = OracleQueryAttemptCut::try_from_snapshot(
                    &snapshot,
                    attempt_id,
                    node_id,
                    QueryClass::Analytical,
                    wall_deadline,
                    Utc::now(),
                    Duration::from_secs(30),
                )
                .expect("cut");
                let mut admitted = admission
                    .admit_for_attempt(
                        admission::PreparedAdmission {
                            tenant: context.data_tenant_id,
                            query_class: QueryClass::Analytical,
                            target_partitions: 1,
                            deadline,
                            cancellation: CancellationToken::new(),
                        },
                        attempt_id,
                    )
                    .await
                    .expect("admit");
                let entry = RunningQueryEntry::with_cancellation(
                    context.data_tenant_id,
                    context.request_id.clone(),
                    QueryClass::Analytical,
                    Utc::now(),
                    participant_cut.clone(),
                    admitted.cancellation.clone(),
                );
                assert!(running_queries.insert(entry));
                let mut running_query = Some(RunningQueryTerminalOwner::new(
                    Arc::clone(&running_queries),
                    context.data_tenant_id,
                    context.request_id.clone(),
                ));
                let analytical_attempt = analytical::AnalyticalAttemptContext {
                    public_query_id: analytical::PublicQueryId::from_uuid(attempt_id.as_uuid()),
                    datafusion_query_id: analytical::DataFusionQueryId::from_uuid(
                        uuid::Uuid::now_v7(),
                    ),
                    snapshot_digest: "r3-snapshot".to_owned(),
                    permission_digest: "r3-perms".to_owned(),
                };
                let config = crate::resources::OracleSessionShape::for_test()
                    .session_config()
                    .with_extension(Arc::new(OracleExecutionLock::new()));
                let profile = profile::QueryProfile::disabled_shared();
                let execution = execute_retained_root_with(
                    &resources,
                    Some(handle.as_ref()),
                    &audit,
                    RetainedExecutionInput {
                        retained: RetainedPhysicalPlan {
                            config,
                            root,
                            analyze,
                            live_listing_lost: false,
                        },
                        query_class,
                        context: &context,
                        admitted: &mut admitted,
                        participant_cut: &participant_cut,
                        deadline,
                        analytical: Some(&analytical_attempt),
                        running_query: &mut running_query,
                        profile: &profile,
                    },
                )
                .await
                .expect("execute_retained_root_with succeeds");
                assert!(running_query.is_none(), "analytical graph retains owner");
                (execution, admitted)
            }
        };

        // 1. Eligible single-batch DistributedExec (`analyze = false`):
        //    must bypass `laned_batches` and return its exact batch + EOS even
        //    while all CPU lanes are held.
        let started1 = Arc::new(tokio::sync::Notify::new());
        let first_ready1 = Arc::new(tokio::sync::Notify::new());
        let produced1 = Arc::new(tokio::sync::Notify::new());
        let probe1: Arc<dyn ExecutionPlan> = Arc::new(ControlledExec {
            schema: Arc::clone(&schema),
            props: Arc::clone(&props),
            mode: ControlledMode::Batches(1),
            started: Arc::clone(&started1),
            first_ready: Arc::clone(&first_ready1),
            produced: Arc::clone(&produced1),
        });
        let scalar_agg: Arc<dyn ExecutionPlan> = Arc::new(
            AggregateExec::try_new(
                AggregateMode::Single,
                PhysicalGroupBy::default(),
                vec![Arc::clone(&count_expr)],
                vec![None],
                probe1,
                Arc::clone(&schema),
            )
            .expect("scalar agg"),
        );
        let dist_single: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(scalar_agg));
        let (mut exec1, admitted1) = start_analytical(dist_single, false).await;
        assert_eq!(exec1.query_class, QueryClass::Analytical);
        assert_eq!(lanes.free(), total_lanes);
        produced1.notified().await;
        tokio::task::yield_now().await;
        let held1 = hold_all_lanes(&lanes, resources.workloads(), total_lanes).await;
        let first_frame =
            tokio::time::timeout(Duration::from_millis(150), exec1.batches.next())
                .await
                .expect("eligible single-batch DistributedExec must bypass per-batch lane wrapping while CPU lanes are held");
        let batch1 = first_frame
            .expect("single-batch stream yields row batch")
            .expect("single-batch stream succeeds");
        assert_eq!(batch1.num_rows(), 1);
        let cnt = batch1
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt column")
            .value(0);
        assert_eq!(cnt, 1);
        let eos1 = tokio::time::timeout(Duration::from_millis(150), exec1.batches.next())
            .await
            .expect("bypassed DistributedExec EOS must not block on held lanes");
        assert!(eos1.is_none());
        drop(held1);
        assert_eq!(lanes.free(), total_lanes);
        drop(exec1);
        drop(admitted1);
        assert_eq!(handle.worker().live().expect("live").graphs, 0);

        // 2. Multibatch DistributedExec (`analyze = false`): must stay laned
        //    and deliver two distinct output batches followed by EOS without
        //    coalescing them into one frame.
        let started2 = Arc::new(tokio::sync::Notify::new());
        let first_ready2 = Arc::new(tokio::sync::Notify::new());
        let produced2 = Arc::new(tokio::sync::Notify::new());
        let probe2: Arc<dyn ExecutionPlan> = Arc::new(ControlledExec {
            schema: Arc::clone(&schema),
            props: Arc::clone(&props),
            mode: ControlledMode::Batches(2),
            started: Arc::clone(&started2),
            first_ready: Arc::clone(&first_ready2),
            produced: Arc::clone(&produced2),
        });
        let dist_multi: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(probe2));
        let (mut exec2, admitted2) = start_analytical(dist_multi, false).await;
        assert_eq!(exec2.query_class, QueryClass::Analytical);
        first_ready2.notified().await;
        tokio::task::yield_now().await;
        let held2 = hold_all_lanes(&lanes, resources.workloads(), total_lanes).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exec2.batches.next())
                .await
                .is_err(),
            "multibatch DistributedExec must stay laned per batch"
        );
        drop(held2);
        let mut distinct_batches = Vec::new();
        while let Some(item) = exec2.batches.next().await {
            let batch = item.expect("multibatch succeeds");
            let col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("int64");
            distinct_batches.push(col.iter().flatten().collect::<Vec<_>>());
        }
        assert_eq!(
            distinct_batches,
            vec![vec![1], vec![2]],
            "multibatch DistributedExec must yield two distinct output batches before EOS"
        );
        assert!(
            exec2.batches.next().await.is_none(),
            "multibatch DistributedExec must stay at EOS after yielding both batches"
        );
        drop(exec2);
        drop(admitted2);
        assert_eq!(lanes.free(), total_lanes);
        assert_eq!(handle.worker().live().expect("live").graphs, 0);

        // 3. `EXPLAIN ANALYZE` on single-batch DistributedExec: must stay laned.
        let started3 = Arc::new(tokio::sync::Notify::new());
        let first_ready3 = Arc::new(tokio::sync::Notify::new());
        let produced3 = Arc::new(tokio::sync::Notify::new());
        let probe3: Arc<dyn ExecutionPlan> = Arc::new(ControlledExec {
            schema: Arc::clone(&schema),
            props: Arc::clone(&props),
            mode: ControlledMode::Batches(1),
            started: Arc::clone(&started3),
            first_ready: Arc::clone(&first_ready3),
            produced: Arc::clone(&produced3),
        });
        let scalar_agg3: Arc<dyn ExecutionPlan> = Arc::new(
            AggregateExec::try_new(
                AggregateMode::Single,
                PhysicalGroupBy::default(),
                vec![count_expr],
                vec![None],
                probe3,
                Arc::clone(&schema),
            )
            .expect("scalar agg"),
        );
        let dist_analyze: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(scalar_agg3));
        let (mut exec3, admitted3) = start_analytical(dist_analyze, true).await;
        let held3 = hold_all_lanes(&lanes, resources.workloads(), total_lanes).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exec3.batches.next())
                .await
                .is_err(),
            "EXPLAIN ANALYZE DistributedExec must stay laned per batch"
        );
        drop(held3);
        let analyze_batches: Vec<_> = exec3.batches.collect().await;
        assert!(!analyze_batches.is_empty());
        drop(admitted3);
        assert_eq!(lanes.free(), total_lanes);

        // 4. Error control: tenant refusal inside DistributedExec audits once
        //    and settles all resources cleanly.
        let started4 = Arc::new(tokio::sync::Notify::new());
        let first_ready4 = Arc::new(tokio::sync::Notify::new());
        let produced4 = Arc::new(tokio::sync::Notify::new());
        let err_probe: Arc<dyn ExecutionPlan> = Arc::new(ControlledExec {
            schema: Arc::clone(&schema),
            props: Arc::clone(&props),
            mode: ControlledMode::TenantError,
            started: Arc::clone(&started4),
            first_ready: Arc::clone(&first_ready4),
            produced: Arc::clone(&produced4),
        });
        let dist_err: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(err_probe));
        let (mut exec4, admitted4) = start_analytical(dist_err, false).await;
        let err = exec4
            .batches
            .next()
            .await
            .expect("error stream yields item")
            .expect_err("tenant refusal surfaces");
        assert_eq!(
            QueryCatalogError::find(&err),
            Some(BifrostError::QueryTenantInvariant)
        );
        assert_eq!(
            recorder
                .violations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "tenant refusal must audit once"
        );
        drop(exec4);
        drop(admitted4);
        assert_eq!(lanes.free(), total_lanes);
        assert_eq!(handle.worker().live().expect("live").graphs, 0);

        // 5. Cancellation control: cancelling and dropping a pending
        //    DistributedExec stream releases lanes and graph ownership cleanly.
        let started5 = Arc::new(tokio::sync::Notify::new());
        let first_ready5 = Arc::new(tokio::sync::Notify::new());
        let produced5 = Arc::new(tokio::sync::Notify::new());
        let pending_probe: Arc<dyn ExecutionPlan> = Arc::new(ControlledExec {
            schema,
            props,
            mode: ControlledMode::Pending,
            started: Arc::clone(&started5),
            first_ready: Arc::clone(&first_ready5),
            produced: Arc::clone(&produced5),
        });
        let dist_pending: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(pending_probe));
        let (exec5, admitted5) = start_analytical(dist_pending, false).await;
        started5.notified().await;
        admitted5.cancellation.cancel();
        drop(exec5);
        drop(admitted5);
        assert_eq!(lanes.free(), total_lanes);
        assert_eq!(handle.worker().live().expect("live").graphs, 0);
    }

    /// Interactive audits one local node; Analytical audits its whole frozen
    /// cut as distributed, and an unrepresentable cut fails closed.
    #[test]
    fn analytical_audit_topology_counts_the_frozen_cut() {
        assert_eq!(
            execution_topology(QueryClass::Interactive, 5).expect("interactive topology"),
            (QueryExecutionMode::Local, 1, 0)
        );
        assert_eq!(
            execution_topology(QueryClass::Analytical, 3).expect("analytical topology"),
            (QueryExecutionMode::Distributed, 3, 2)
        );
        assert!(execution_topology(QueryClass::Analytical, 0).is_err());
        assert!(execution_topology(QueryClass::Analytical, 256).is_err());
    }

    /// Omitted, zero, and negative budgets fall back to the default; a positive
    /// budget is honored up to the maximum and clamped above it.
    ///
    /// # Panics
    ///
    /// Panics when an omitted, zero, or negative budget does not resolve to the
    /// configured default, when a positive budget under the maximum is not
    /// honored exactly, or when one over the maximum is not clamped to it.
    #[test]
    fn request_deadline_projects_unusable_budgets_to_the_default() {
        let default = Duration::from_secs(30);
        let max = Duration::from_secs(60);
        let planner = OraclePlanner::new(OracleConfig {
            default_deadline: default,
            max_deadline: max,
            ..OracleConfig::default()
        });
        assert_eq!(planner.request_deadline(Some(60_001)), max);
        assert_eq!(planner.request_deadline(None), default);
        assert_eq!(planner.request_deadline(Some(0)), default);
        assert_eq!(planner.request_deadline(Some(-5)), default);
        assert_eq!(
            planner.request_deadline(Some(125)),
            Duration::from_millis(125)
        );
    }

    /// Builds a same-tenant query context holding exactly `permissions`.
    ///
    /// # Panics
    ///
    /// Panics when the fixture principal cannot form a context.
    pub(super) fn payload_context(permissions: &[Permission]) -> AuthorizedQueryContext {
        let tenant = DataTenantId::new_v7();
        let mut effective_permissions = wyrd_runtime::PermissionSet::default();
        for permission in permissions {
            effective_permissions.insert(permission.clone());
        }
        AuthorizedQueryContext::try_new(
            Principal::new(
                wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
                wyrd_runtime::PrincipalKind::User,
                tenant,
                effective_permissions,
            ),
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            Permission::bifrost_query_read(),
        )
        .expect("the fixture principal forms a query context")
    }

    /// A read served for another subject records that subject and its kind
    /// with the reading principal as actor; a read Wyrd executes records the
    /// principal with SYSTEM as actor; any other read records the principal's
    /// own direct pair. Every encoding survives the forwarding envelope.
    ///
    /// # Panics
    ///
    /// Panics when a decision records another pair or kind, or a context does
    /// not round-trip.
    #[test]
    fn served_reads_record_the_subject_with_the_reader_as_actor() {
        let direct = payload_context(&[]);
        let event = query_audit_event(
            &direct,
            "bifrost.query.read_decision",
            AuditOutcome::Allowed,
            AuditDetail::OracleAdmissionRecovery {
                expired_lease_count: 0,
                active_lease_count: 0,
                interactive_slots: 0,
                analytical_slots: 0,
                total_slots: 0,
            },
        );
        assert_eq!(event.sub_principal_id, direct.principal.id);
        assert_eq!(event.act_principal_id, direct.principal.id);

        let subject = ServedSubject {
            id: wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
            kind: wyrd_spec::auth::PrincipalKindTag::Service,
        };
        let served = payload_context(&[]).serving(subject);
        let event = query_audit_event(
            &served,
            "bifrost.query.read_decision",
            AuditOutcome::Allowed,
            AuditDetail::OracleAdmissionRecovery {
                expired_lease_count: 0,
                active_lease_count: 0,
                interactive_slots: 0,
                analytical_slots: 0,
                total_slots: 0,
            },
        );
        assert_eq!(event.sub_principal_id, subject.id);
        assert_eq!(event.act_principal_id, served.principal.id);
        assert_eq!(event.sub_principal_kind, subject.kind);

        let system = wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7());
        let executed = payload_context(&[]).executed_by(Some(system));
        let event = query_audit_event(
            &executed,
            "bifrost.query.read_decision",
            AuditOutcome::Allowed,
            AuditDetail::OracleAdmissionRecovery {
                expired_lease_count: 0,
                active_lease_count: 0,
                interactive_slots: 0,
                analytical_slots: 0,
                total_slots: 0,
            },
        );
        assert_eq!(event.sub_principal_id, executed.principal.id);
        assert_eq!(event.act_principal_id, system);

        for context in [direct, served, executed] {
            let wire = serde_json::to_value(&context).expect("context serializes");
            assert_eq!(
                wire.get("served_subject").is_some(),
                context.served_subject.is_some()
            );
            assert_eq!(
                wire.get("executed_by").is_some(),
                context.executed_by.is_some()
            );
            let back: AuthorizedQueryContext =
                serde_json::from_value(wire).expect("context deserializes");
            assert_eq!(back, context);
        }
    }

    /// A catalogued error keeps its code and fields locally and across peers.
    ///
    /// Locally the typed error is in the source chain. A peer forwards only
    /// the envelope's text, its tagged serde form, re-wrapped as a generic
    /// external error under the worker's context the way the coordinator
    /// receives it; a Variant and a non-Variant error must both map back to
    /// the sent error. Human wording, malformed, and unknown tagged text
    /// stays a generic failure.
    ///
    /// # Panics
    ///
    /// Panics when a catalogued error does not survive either path or other
    /// text is mistaken for one.
    #[test]
    fn catalog_errors_keep_their_identity_locally_and_remotely() {
        let variant = BifrostError::VariantTooDeep {
            field: "parse_json".to_owned(),
            row: 2,
            path: "/x/0".to_owned(),
            depth: 65,
            limit: 64,
        };
        for sent in [
            variant.clone(),
            BifrostError::QueryTenantInvariant,
            BifrostError::QueryForbidden,
        ] {
            let raised = QueryCatalogError::external(sent.clone());
            let local = DataFusionError::Context("late batch".to_owned(), Box::new(raised));
            assert_eq!(map_datafusion_error(&local), sent);
            let DataFusionError::Context(_, raised) = local else {
                unreachable!("the fixture is a context wrapper");
            };
            let DataFusionError::External(envelope) = *raised else {
                unreachable!("the envelope is an external error");
            };
            let received = DataFusionError::Context(
                "remote stage".to_owned(),
                Box::new(DataFusionError::Context(
                    "late batch".to_owned(),
                    Box::new(DataFusionError::External(envelope.to_string().into())),
                )),
            );
            assert_eq!(map_datafusion_error(&received), sent);
        }
        for unrelated in [
            variant.to_string(),
            BifrostError::QueryTenantInvariant.to_string(),
            "tenant invariant".to_owned(),
            r#"{"variant":"variant_too_deep","data":{"field":"x"}}"#.to_owned(),
            r#"{"variant":"not_a_catalog_error"}"#.to_owned(),
        ] {
            assert_eq!(
                map_datafusion_error(&DataFusionError::Context(
                    "remote stage".to_owned(),
                    Box::new(DataFusionError::External(unrelated.into())),
                )),
                BifrostError::QueryExecutionFailed
            );
        }
    }

    /// Registers empty `bifrost.gateway.calls` and `bifrost.logs.records` built-ins
    /// under their canonical names, the way Oracle names cut providers.
    ///
    /// # Panics
    ///
    /// Panics when a built-in definition or in-memory registration fails.
    fn payload_session() -> SessionContext {
        use datafusion::catalog::SchemaProvider;

        let session = SessionContext::new();
        let catalog = MemoryCatalogProvider::new();
        for (schema, name) in [("gateway", "calls"), ("logs", "records")] {
            let definition = crate::tables::builtin_table(schema, name).expect("built-in resolves");
            let table =
                datafusion::datasource::MemTable::try_new((definition.schema)(), vec![Vec::new()])
                    .expect("empty table builds");
            let provider = MemorySchemaProvider::new();
            provider
                .register_table(name.to_owned(), Arc::new(table))
                .expect("table registers");
            catalog
                .register_schema(schema, Arc::new(provider))
                .expect("schema registers");
        }
        session.register_catalog("bifrost", Arc::new(catalog));
        session
    }

    /// Parses one test query through the production validation parse.
    ///
    /// # Panics
    ///
    /// Panics when the query is not one valid Bifrost `SELECT`.
    pub(super) fn statement(sql: &str) -> DfStatement {
        parse_select(sql).expect("test query validates").0
    }

    /// A planned query runs the logical optimizer once: building its physical
    /// root from the optimized, authorized plan applies no further logical
    /// optimizer pass, and the root still reads the query's table.
    ///
    /// # Panics
    ///
    /// Panics when the statement cannot be planned, the physical build runs
    /// another logical optimizer pass, or the root reads no table.
    #[tokio::test]
    async fn physical_planning_reuses_the_optimized_logical_plan() {
        use datafusion::common::tree_node::Transformed;
        use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

        /// Counts each logical optimizer pass over a whole plan.
        #[derive(Debug, Default)]
        struct Passes(std::sync::atomic::AtomicUsize);
        impl OptimizerRule for Passes {
            fn name(&self) -> &'static str {
                "count_passes"
            }
            fn rewrite(
                &self,
                plan: datafusion::logical_expr::LogicalPlan,
                _config: &dyn OptimizerConfig,
            ) -> datafusion::error::Result<Transformed<datafusion::logical_expr::LogicalPlan>>
            {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Transformed::no(plan))
            }
        }

        let passes = Arc::new(Passes::default());
        let session = SessionContext::new_with_state(
            datafusion::execution::session_state::SessionStateBuilder::new_from_existing(
                payload_session().state(),
            )
            .with_optimizer_rule(Arc::clone(&passes) as _)
            .build(),
        );
        let metadata = payload_context(&[Permission::bifrost_query_read()]);
        let logical = Oracle::plan_logical(
            &session,
            &metadata,
            &statement("SELECT severity_text FROM bifrost.logs.records WHERE severity_number = $1"),
            &[QueryParam::Int(9)],
        )
        .await
        .expect("plans");
        let optimized = passes.0.load(std::sync::atomic::Ordering::Relaxed);
        assert!(optimized > 0, "the logical plan was optimized");

        let root = Oracle::plan_physical(&session, &logical)
            .await
            .expect("physical root");

        assert_eq!(
            passes.0.load(std::sync::atomic::Ordering::Relaxed),
            optimized
        );
        let shown = datafusion::physical_plan::displayable(root.as_ref())
            .indent(false)
            .to_string();
        assert!(shown.contains("DataSourceExec"), "{shown}");
    }

    /// One validated statement plans afresh for every request binding: its
    /// parameter values, payload authority, and session providers come from
    /// the planning call, never from an earlier plan of the same statement.
    ///
    /// # Panics
    ///
    /// Panics when a plan keeps an earlier binding, a payload-denied context
    /// plans, or a session without the table plans.
    #[tokio::test]
    async fn validated_statement_is_parsed_once_with_fresh_bindings() {
        let metadata = payload_context(&[Permission::bifrost_query_read()]);
        let payload = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::gateway_payload_read(),
        ]);
        let session = payload_session();
        let (parsed, tables) = parse_select(
            "WITH recent AS (SELECT call_id, request_payload FROM bifrost.gateway.calls) \
             SELECT call_id FROM recent WHERE call_id = $1 OR request_payload IS NOT NULL",
        )
        .expect("CTE query validates");
        assert_eq!(
            tables.iter().map(TableRef::fqn).collect::<Vec<_>>(),
            vec!["bifrost.gateway.calls".to_owned()]
        );
        for value in ["first", "second"] {
            let plan = Oracle::plan_logical(
                &session,
                &payload,
                &parsed,
                &[QueryParam::String(value.to_owned())],
            )
            .await
            .expect("payload authority plans the statement");
            let shown = plan.display_indent().to_string();
            assert!(shown.contains(value), "binding {value} missing: {shown}");
            assert!(
                !shown.contains(if value == "first" { "second" } else { "first" }),
                "an earlier binding survived: {shown}"
            );
        }
        assert!(matches!(
            Oracle::plan_logical(
                &session,
                &metadata,
                &parsed,
                &[QueryParam::String("first".to_owned())]
            )
            .await,
            Err(OracleExecutionError::Public(BifrostError::QueryForbidden))
        ));
        assert!(
            Oracle::plan_logical(
                &SessionContext::new(),
                &payload,
                &parsed,
                &[QueryParam::String("first".to_owned())]
            )
            .await
            .is_err(),
            "a session without the provider planned the statement"
        );
    }

    /// Exercises the production `plan_logical_cached` miss -> hit path with
    /// real `OracleTableProvider`s, verifying that:
    /// 1. Caching the stripped template retains no reference to the first cut's
    ///    provider or live routes once dropped.
    /// 2. A confirmed cache hit rebinds every `TableScan` (including inside a
    ///    subquery) to the current cut's provider.
    /// 3. Changed parameter bindings and caller authorization scopes are
    ///    applied fresh on the cache hit.
    #[tokio::test]
    async fn logical_plan_cache_hit_rebinds_source_authority_params_and_releases_old_provider() {
        use datafusion::common::tree_node::TreeNodeRecursion;
        use datafusion::datasource::source_as_provider;
        use datafusion::logical_expr::LogicalPlan;
        use std::collections::{BTreeSet, HashMap};

        let oracle_resources = crate::resources::OracleResources::for_test();
        let planner = OraclePlanner::new(OracleConfig::default())
            .with_metadata_resources(oracle_resources.metadata());
        let ctx_a = payload_context(&[Permission::bifrost_query_read()]);
        let tenant = ctx_a.data_tenant_id;
        let ctx_b = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::gateway_payload_read(),
        ]);
        let table_uid = TableUid::from_bytes([7; 16]);
        let table_name = "bifrost.traces.spans";
        let sql = "SELECT status_code FROM bifrost.traces.spans \
                   WHERE status_code = $1 \
                     AND duration_ms IN (SELECT duration_ms FROM bifrost.traces.spans)";
        let (parsed, _) = parse_select(sql).expect("subquery SQL validates");

        let make_cut = |table: iceberg::table::Table| -> PinnedSealedTable {
            let binding = TenantTableBinding::resolve((
                tenant,
                TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans"),
            ))
            .expect("binding");
            PinnedSealedTable {
                binding,
                table_uid,
                iceberg_table: table,
                snapshot_id: Some(1),
                snapshot_digest: "d1".to_owned(),
                iceberg_file_paths: Arc::new(BTreeSet::new()),
                iceberg_files: Arc::new(Vec::new()),
                cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
                hot_files: Vec::new(),
                hot_manifest_digest: "h1".to_owned(),
                estimated_bytes: 0,
                publication_revisions: HashMap::new(),
            }
        };

        let table_a = exec::tests::projection_fixture_table();
        let schema_id = table_a.metadata().current_schema_id();
        let cut_a = make_cut(table_a.clone());
        let provider_a = Arc::new(
            OracleTableProvider::try_new(exec::OracleTableInputs {
                table: table_a,
                cached_snapshot: None,
                objects: exec::tests::fixture_objects(),
                hot_files: Vec::new(),
                context: ctx_a.clone(),
                table_name: table_name.to_owned(),
                live: Some(exec::tests::one_live_route(tenant)),
            })
            .await
            .expect("provider A"),
        );
        let weak_provider_a = Arc::downgrade(&provider_a);

        // 1. Cache miss with provider A and param "trace-a".
        let session_a = SessionContext::new();
        register_session_table(&session_a, &cut_a.binding, Arc::clone(&provider_a) as _)
            .expect("register A");
        let (plan_a, cacheable_a) = Oracle::plan_logical_cached(
            &session_a,
            &ctx_a,
            &parsed,
            &[QueryParam::String("STATUS_CODE_OK".to_owned())],
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql,
                cuts: std::slice::from_ref(&cut_a),
                registered: std::slice::from_ref(&provider_a),
                is_distributed: false,
            }),
        )
        .await
        .expect("miss plans");
        assert!(cacheable_a, "immutable query is cacheable");
        assert!(
            plan_a
                .display_indent()
                .to_string()
                .contains("STATUS_CODE_OK")
        );

        // Confirm template is now cached, then drop everything from cut A.
        let cache_key: planner::LogicalPlanCacheKey =
            (sql.to_owned(), vec![(table_uid, schema_id)]);
        assert!(
            planner.get_logical_plan(&cache_key).is_some(),
            "template must be cached after miss"
        );
        drop(plan_a);
        drop(session_a);
        drop(provider_a);
        assert!(
            weak_provider_a.upgrade().is_none(),
            "cached template must not retain provider A or its Scribe live routes"
        );

        // 2. Confirmed cache hit with provider B, changed param "trace-b", and authority B.
        let table_b = exec::tests::projection_fixture_table();
        let cut_b = make_cut(table_b.clone());
        let provider_b = Arc::new(
            OracleTableProvider::try_new(exec::OracleTableInputs {
                table: table_b,
                cached_snapshot: None,
                objects: exec::tests::fixture_objects(),
                hot_files: Vec::new(),
                context: ctx_b.clone(),
                table_name: table_name.to_owned(),
                live: Some(exec::tests::one_live_route(ctx_b.data_tenant_id)),
            })
            .await
            .expect("provider B"),
        );
        let provider_b_dyn: Arc<dyn TableProvider> = Arc::clone(&provider_b) as _;
        // Deliberately use an empty session so only the cache-hit rebind path can supply provider B.
        let empty_session = SessionContext::new();
        let (plan_b, _) = Oracle::plan_logical_cached(
            &empty_session,
            &ctx_b,
            &parsed,
            &[QueryParam::String("STATUS_CODE_ERROR".to_owned())],
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql,
                cuts: std::slice::from_ref(&cut_b),
                registered: std::slice::from_ref(&provider_b),
                is_distributed: false,
            }),
        )
        .await
        .expect("cache hit must rebind provider B without session catalog lookup");
        let shown_b = plan_b.display_indent().to_string();
        assert!(
            shown_b.contains("STATUS_CODE_ERROR"),
            "new param missing: {shown_b}"
        );
        assert!(
            !shown_b.contains("STATUS_CODE_OK"),
            "old param leaked into cache hit: {shown_b}"
        );

        // Every TableScan (outer + subquery) must point to provider B.
        let mut scan_count = 0_usize;
        let _ = plan_b.apply_with_subqueries(|node| {
            if let LogicalPlan::TableScan(scan) = node {
                scan_count += 1;
                let bound = source_as_provider(&scan.source).expect("bound TableProvider");
                assert!(
                    Arc::ptr_eq(&bound, &provider_b_dyn),
                    "TableScan must be rebound to current cut provider B"
                );
            }
            Ok(TreeNodeRecursion::Continue)
        });
        assert!(
            scan_count >= 2,
            "expected outer + subquery TableScans to be rebound, saw {scan_count}"
        );
    }

    /// Post-optimization logical plan caching skips DataFusion's logical
    /// optimizer on repeated `(tenant, sql, params, schema_id)` hits, isolates
    /// tenants and parameters, and never caches volatile/stable functions such
    /// as `now()`.
    ///
    /// # Panics
    ///
    /// Panics if an optimized cache hit invokes the logical optimizer, leaks
    /// across tenants, or caches a `now()` query.
    #[tokio::test]
    async fn optimized_logical_cache_skips_optimizer_isolates_tenants_and_bypasses_volatile() {
        use datafusion::common::tree_node::Transformed;
        use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

        /// Test optimizer rule that counts how many logical optimization passes ran.
        #[derive(Debug)]
        struct CountOptimizerPasses(Arc<AtomicU64>);
        impl OptimizerRule for CountOptimizerPasses {
            fn name(&self) -> &'static str {
                "count_opt_cache_passes"
            }

            fn rewrite(
                &self,
                plan: datafusion::logical_expr::LogicalPlan,
                _config: &dyn OptimizerConfig,
            ) -> datafusion::error::Result<Transformed<datafusion::logical_expr::LogicalPlan>>
            {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(Transformed::no(plan))
            }
        }

        let oracle_resources = crate::resources::OracleResources::for_test();
        let planner = OraclePlanner::new(OracleConfig::default())
            .with_metadata_resources(oracle_resources.metadata());
        let ctx_a = payload_context(&[Permission::bifrost_query_read()]);
        let ctx_b = payload_context(&[Permission::bifrost_query_read()]);
        let tenant_a = ctx_a.data_tenant_id;
        let tenant_b = ctx_b.data_tenant_id;
        assert_ne!(tenant_a, tenant_b, "fixture contexts use distinct tenants");
        let table_uid_a = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());
        let table_uid_b = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());
        let table_ref = TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans");
        let table_name = "bifrost.traces.spans";

        let make_cut = |tenant: DataTenantId, table_uid: TableUid, table: iceberg::table::Table| {
            let binding =
                TenantTableBinding::resolve((tenant, table_ref.clone())).expect("binding");
            PinnedSealedTable {
                binding,
                table_uid,
                iceberg_table: table,
                snapshot_id: Some(1),
                snapshot_digest: "d1".to_owned(),
                iceberg_file_paths: Arc::new(std::collections::BTreeSet::new()),
                iceberg_files: Arc::new(Vec::new()),
                cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
                hot_files: Vec::new(),
                hot_manifest_digest: "h1".to_owned(),
                estimated_bytes: 0,
                publication_revisions: std::collections::HashMap::new(),
            }
        };

        let passes = Arc::new(AtomicU64::new(0));
        let make_session = |cut: &PinnedSealedTable, provider: Arc<OracleTableProvider>| {
            let state = datafusion::execution::SessionStateBuilder::new()
                .with_default_features()
                .with_optimizer_rule(Arc::new(CountOptimizerPasses(Arc::clone(&passes))))
                .build();
            let session = SessionContext::new_with_state(state);
            register_session_table(&session, &cut.binding, provider as _).expect("register");
            session
        };

        let sql = "SELECT status_code FROM bifrost.traces.spans WHERE status_code = $1";
        let (parsed, _) = parse_select(sql).expect("valid select");
        let params = [QueryParam::String("STATUS_CODE_OK".to_owned())];

        let table_a = exec::tests::projection_fixture_table();
        let cut_a = make_cut(tenant_a, table_uid_a, table_a.clone());
        let provider_a = Arc::new(
            OracleTableProvider::try_new(exec::OracleTableInputs {
                table: table_a,
                cached_snapshot: None,
                objects: exec::tests::fixture_objects(),
                hot_files: Vec::new(),
                context: ctx_a.clone(),
                table_name: table_name.to_owned(),
                live: None,
            })
            .await
            .expect("provider A"),
        );

        // 1. First query for tenant A: cache miss runs logical optimizer.
        let session_a1 = make_session(&cut_a, Arc::clone(&provider_a));
        let (_, cacheable) = Oracle::plan_logical_cached(
            &session_a1,
            &ctx_a,
            &parsed,
            &params,
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql,
                cuts: std::slice::from_ref(&cut_a),
                registered: std::slice::from_ref(&provider_a),
                is_distributed: false,
            }),
        )
        .await
        .expect("miss plans");
        assert!(cacheable);
        let after_first = passes.load(Ordering::Relaxed);
        assert!(after_first > 0, "miss must run the logical optimizer");

        // 2. Second identical query for tenant A: hits optimized cache, 0 optimizer passes.
        let session_a2 = make_session(&cut_a, Arc::clone(&provider_a));
        let (plan_hit, hit_cacheable) = Oracle::plan_logical_cached(
            &session_a2,
            &ctx_a,
            &parsed,
            &params,
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql,
                cuts: std::slice::from_ref(&cut_a),
                registered: std::slice::from_ref(&provider_a),
                is_distributed: false,
            }),
        )
        .await
        .expect("hit plans");
        assert!(hit_cacheable);
        assert_eq!(
            passes.load(Ordering::Relaxed),
            after_first,
            "optimized logical cache hit must skip the logical optimizer"
        );
        assert!(
            plan_hit
                .display_indent()
                .to_string()
                .contains("STATUS_CODE_OK")
        );

        // 3. Different tenant B with identical SQL & params MUST miss the optimized cache.
        let table_b = exec::tests::projection_fixture_table();
        let cut_b = make_cut(tenant_b, table_uid_b, table_b.clone());
        let provider_b = Arc::new(
            OracleTableProvider::try_new(exec::OracleTableInputs {
                table: table_b,
                cached_snapshot: None,
                objects: exec::tests::fixture_objects(),
                hot_files: Vec::new(),
                context: ctx_b.clone(),
                table_name: table_name.to_owned(),
                live: None,
            })
            .await
            .expect("provider B"),
        );
        let session_b = make_session(&cut_b, Arc::clone(&provider_b));
        Oracle::plan_logical_cached(
            &session_b,
            &ctx_b,
            &parsed,
            &params,
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql,
                cuts: std::slice::from_ref(&cut_b),
                registered: std::slice::from_ref(&provider_b),
                is_distributed: false,
            }),
        )
        .await
        .expect("tenant B plans");
        let after_tenant_b = passes.load(Ordering::Relaxed);
        assert!(
            after_tenant_b > after_first,
            "different tenant must never hit tenant A's optimized logical cache"
        );

        // 4. Stable/volatile SQL (`now()`) must NOT enter the optimized logical cache.
        let volatile_sql = "SELECT status_code, now() AS ts FROM bifrost.traces.spans";
        let (volatile_parsed, _) = parse_select(volatile_sql).expect("valid volatile select");
        let session_v1 = make_session(&cut_a, Arc::clone(&provider_a));
        let (_, v_cacheable) = Oracle::plan_logical_cached(
            &session_v1,
            &ctx_a,
            &volatile_parsed,
            &[],
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql: volatile_sql,
                cuts: std::slice::from_ref(&cut_a),
                registered: std::slice::from_ref(&provider_a),
                is_distributed: false,
            }),
        )
        .await
        .expect("volatile plans");
        assert!(
            !v_cacheable,
            "now() query must be flagged non-cacheable before optimization folds it"
        );
        let after_v1 = passes.load(Ordering::Relaxed);
        let session_v2 = make_session(&cut_a, Arc::clone(&provider_a));
        Oracle::plan_logical_cached(
            &session_v2,
            &ctx_a,
            &volatile_parsed,
            &[],
            Some(LogicalPlanCacheContext {
                planner: &planner,
                sql: volatile_sql,
                cuts: std::slice::from_ref(&cut_a),
                registered: std::slice::from_ref(&provider_a),
                is_distributed: false,
            }),
        )
        .await
        .expect("second volatile plans");
        assert!(
            passes.load(Ordering::Relaxed) > after_v1,
            "volatile/stable query must never be served from the optimized logical cache"
        );
    }

    /// Snapshot-pinned physical plan caching isolates tenants and snapshots,
    /// charges the shared Oracle memory ledger, rejects dynamic-filter plans,
    /// and restores isolated per-execution metrics.
    ///
    /// # Panics
    ///
    /// Panics if tenant/snapshot isolation, ledger accounting, dynamic-filter
    /// rejection, or metric isolation fails.
    #[test]
    fn physical_plan_cache_isolates_tenants_snapshots_and_rejects_dynamic_filters() {
        use datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr;
        use datafusion::physical_plan::empty::EmptyExec;
        use datafusion::physical_plan::filter::FilterExec;

        let oracle_resources = crate::resources::OracleResources::for_test();
        let used = || {
            oracle_resources
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let planner = OraclePlanner::new(OracleConfig::default())
            .with_metadata_resources(oracle_resources.metadata());

        let schema = Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
            "id",
            arrow::datatypes::DataType::Int64,
            false,
        )]));
        let empty: Arc<dyn ExecutionPlan> = Arc::new(EmptyExec::new(Arc::clone(&schema)));
        let objects = exec::tests::fixture_objects();

        // 1. Dynamic-filter FilterExec must be rejected from physical caching.
        let dynamic = Arc::new(DynamicFilterPhysicalExpr::new(
            vec![],
            datafusion::physical_expr::expressions::lit(true),
        ));
        let filtered: Arc<dyn ExecutionPlan> =
            Arc::new(FilterExec::try_new(dynamic, Arc::clone(&empty)).expect("filter"));
        assert!(
            prepare_cached_physical_plan(&filtered, Vec::new(), 1, 0, false).is_none(),
            "plan with DynamicFilterPhysicalExpr must not be cached"
        );

        // 2. Ordinary plan prepares, charges ledger, and isolates by tenant & snapshot.
        let template = prepare_cached_physical_plan(&empty, Vec::new(), 2, 4, false)
            .expect("ordinary plan is cacheable");
        let tenant_a = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant A");
        let tenant_b = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant B");
        let table_uid = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());

        let key_a_s1 = planner::PhysicalPlanCacheKey {
            tenant_id: tenant_a,
            sql: "SELECT id FROM bifrost.traces.spans".to_owned(),
            params: Vec::new(),
            snapshots: vec![(table_uid, 0, Some(100))],
            verification_scope: planner::VerificationRowScope::NotApplicable,
            partition_cap: 8,
        };
        let key_b_s1 = planner::PhysicalPlanCacheKey {
            tenant_id: tenant_b,
            ..key_a_s1.clone()
        };
        let key_a_s2 = planner::PhysicalPlanCacheKey {
            snapshots: vec![(table_uid, 0, Some(101))],
            ..key_a_s1.clone()
        };

        planner.put_physical_plan(key_a_s1.clone(), template);
        let after_put = used();
        assert!(after_put > idle, "physical cache entry must charge ledger");
        assert!(
            planner.get_physical_plan(&key_b_s1).is_none(),
            "different tenant must miss physical cache"
        );
        assert!(
            planner.get_physical_plan(&key_a_s2).is_none(),
            "new snapshot ID must miss physical cache"
        );
        let held = planner
            .get_physical_plan(&key_a_s1)
            .expect("same tenant + snapshot hits");
        let restored = restore_cached_physical_plan(&held.template, &objects, tenant_a)
            .expect("restored physical plan");
        assert_eq!(restored.schema(), schema);

        // Eviction retains charge until final borrower drops.
        planner.invalidate_physical_plan_for_test(&key_a_s1);
        assert_eq!(used(), after_put);
        drop(held);
        assert_eq!(used(), idle);
    }

    /// Executing restored instances of a cached `HashJoinExec` (`CollectLeft`)
    /// never executes or mutates the cached template itself, and both normal
    /// completion and early cancellation return query memory-pool reservations
    /// to baseline while the cache entry stays populated.
    ///
    /// # Panics
    ///
    /// Panics if the join returns unexpected rows, the cached template retains
    /// execution metrics, or memory reservations leak after completion or
    /// cancellation.
    #[tokio::test]
    async fn physical_plan_cache_never_executes_template_and_releases_join_reservations() {
        use arrow::array::Int64Array;
        use datafusion::common::JoinType;
        use datafusion::datasource::memory::MemorySourceConfig;
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::TaskContext;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool as _};
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_expr::expressions::Column as PhysColumn;
        use datafusion::physical_plan::joins::{HashJoinExec, PartitionMode};
        use futures_util::StreamExt as _;

        let oracle_resources = crate::resources::OracleResources::for_test();
        let planner = OraclePlanner::new(OracleConfig::default())
            .with_metadata_resources(oracle_resources.metadata());
        let objects = exec::tests::fixture_objects();
        let tenant = DataTenantId::new_v7();
        let table_uid = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());

        let schema = Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
            "id",
            arrow::datatypes::DataType::Int64,
            false,
        )]));
        let ids: Vec<i64> = (0..1_024).collect();
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(ids))])
                .expect("batch");
        let left: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(
            MemorySourceConfig::try_new(&[vec![batch.clone()]], Arc::clone(&schema), None)
                .expect("left source"),
        );
        let right: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(
            MemorySourceConfig::try_new(&[vec![batch]], Arc::clone(&schema), None)
                .expect("right source"),
        );
        let on: Vec<(
            Arc<dyn datafusion::physical_expr::PhysicalExpr>,
            Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        )> = vec![(
            Arc::new(PhysColumn::new("id", 0)),
            Arc::new(PhysColumn::new("id", 0)),
        )];
        let join: Arc<dyn ExecutionPlan> = Arc::new(
            HashJoinExec::try_new(
                left,
                right,
                on,
                None,
                &JoinType::Inner,
                None,
                PartitionMode::CollectLeft,
                datafusion::common::NullEquality::NullEqualsNothing,
                false,
            )
            .expect("hash join"),
        );

        let template = prepare_cached_physical_plan(&join, Vec::new(), 1, 0, false)
            .expect("hash join is cacheable");
        let initial_exec = restore_cached_physical_plan(&template, &objects, tenant)
            .expect("restore initial execution instance");
        let key = planner::PhysicalPlanCacheKey {
            tenant_id: tenant,
            sql:
                "SELECT l.id FROM bifrost.traces.spans l JOIN bifrost.traces.spans r ON l.id = r.id"
                    .to_owned(),
            params: Vec::new(),
            snapshots: vec![(table_uid, 0, Some(1))],
            verification_scope: planner::VerificationRowScope::NotApplicable,
            partition_cap: 1,
        };
        planner.put_physical_plan(key.clone(), template);

        let pool = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(
                    Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>
                )
                .build()
                .expect("runtime"),
        );
        let task_ctx = Arc::new(TaskContext::default().with_runtime(runtime));

        // 1. Initial miss executes the restored copy (not the cached template) to completion.
        let mut stream = initial_exec
            .execute(0, Arc::clone(&task_ctx))
            .expect("execute restored join");
        let mut total_rows = 0_usize;
        while let Some(batch) = stream.next().await {
            total_rows += batch.expect("join batch").num_rows();
        }
        drop(stream);
        drop(initial_exec);
        assert_eq!(total_rows, 1_024, "join must emit all matching rows");
        assert_eq!(
            pool.reserved(),
            0,
            "query memory pool reservations must return to 0 after completion while cache stays populated"
        );

        // The cached template itself was never executed and holds zero output rows.
        let cached = planner
            .get_physical_plan(&key)
            .expect("template remains cached");
        assert_eq!(
            cached
                .template
                .plan
                .metrics()
                .and_then(|m| m.output_rows())
                .unwrap_or(0),
            0,
            "cached physical template must remain clean and unexecuted"
        );

        // 2. Subsequent hit cancelled mid-stream also returns memory reservations to 0.
        let hit_exec = restore_cached_physical_plan(&cached.template, &objects, tenant)
            .expect("restore hit execution instance");
        let mut hit_stream = hit_exec
            .execute(0, Arc::clone(&task_ctx))
            .expect("execute hit join");
        let first = hit_stream.next().await;
        assert!(first.is_some(), "hit stream yields at least one batch");
        drop(hit_stream);
        drop(hit_exec);
        assert_eq!(
            pool.reserved(),
            0,
            "query memory pool reservations must return to 0 after cancellation while cache stays populated"
        );
        assert!(
            planner.get_physical_plan(&key).is_some(),
            "cache entry remains populated after completion and cancellation"
        );
    }

    /// A narrow projection over large Vortex files preserves its exact
    /// `cache_writes == true` admission decision across physical plan caching
    /// and restoration, rather than falling back to summing total file sizes;
    /// conversely, `cache_writes == false` is also preserved verbatim.
    ///
    /// # Panics
    ///
    /// Panics if the cached leaf or restored `VortexSource` alters the
    /// original `cache_writes` decision.
    #[test]
    fn physical_plan_cache_preserves_narrow_projection_cache_writes_on_hit() {
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::physical_plan::{FileScanConfig, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;

        let objects = exec::tests::fixture_objects();
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
            "id",
            arrow::datatypes::DataType::Int64,
            false,
        )]));

        let build_vortex_exec = |cache_writes: bool, file_size: u64| -> Arc<dyn ExecutionPlan> {
            let source = vortex_scan::vortex_source_with_options(
                &exec::HotObjects::Warehouse(Arc::clone(&objects)),
                tenant,
                &schema,
                cache_writes,
                Some(1),
            );
            let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                .with_file(PartitionedFile::new("warehouse/huge.vortex", file_size))
                .build();
            DataSourceExec::from_data_source(config)
        };

        // 1. Narrow projection over a 10 GiB file with cache_writes == true.
        let huge_file_bytes = 10_u64 * 1024 * 1024 * 1024;
        let narrow_exec = build_vortex_exec(true, huge_file_bytes);
        let template = prepare_cached_physical_plan(&narrow_exec, Vec::new(), 1, 0, false)
            .expect("vortex scan is cacheable");
        assert_eq!(template.vortex_leaves.len(), 1);
        assert!(
            template.vortex_leaves[0].cache_writes,
            "narrow projection must preserve cache_writes == true despite huge total file size"
        );
        let restored =
            restore_cached_physical_plan(&template, &objects, tenant).expect("restore vortex scan");
        let restored_exec = (restored.as_ref() as &dyn std::any::Any)
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec");
        let restored_config = (restored_exec.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig");
        let restored_vortex = (restored_config.file_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<vortex_datafusion::VortexSource>()
            .expect("VortexSource");
        assert_eq!(
            vortex_scan::source_cache_writes(restored_vortex),
            Some(true),
            "restored VortexSource must preserve cache_writes == true"
        );

        // 2. Wide scan over a small file with cache_writes == false also preserves false.
        let wide_exec = build_vortex_exec(false, 4096);
        let template_false = prepare_cached_physical_plan(&wide_exec, Vec::new(), 1, 0, false)
            .expect("vortex scan is cacheable");
        assert_eq!(template_false.vortex_leaves.len(), 1);
        assert!(
            !template_false.vortex_leaves[0].cache_writes,
            "cache_writes == false must be preserved verbatim"
        );
        let restored_false = restore_cached_physical_plan(&template_false, &objects, tenant)
            .expect("restore vortex scan");
        let restored_exec = (restored_false.as_ref() as &dyn std::any::Any)
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec");
        let restored_config = (restored_exec.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig");
        let restored_vortex = (restored_config.file_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<vortex_datafusion::VortexSource>()
            .expect("VortexSource");
        assert_eq!(
            vortex_scan::source_cache_writes(restored_vortex),
            Some(false),
            "restored VortexSource must preserve cache_writes == false"
        );
    }

    /// Bound values replace `$n` placeholders as literals, so SQL text inside a
    /// value stays data, and a placeholder without a value is refused at
    /// planning with the repairable invalid-query code.
    ///
    /// # Panics
    ///
    /// Panics when a bound query fails to plan, the bound text is not a plan
    /// literal, or an unbound placeholder plans.
    #[tokio::test]
    async fn bound_values_replace_placeholders_as_data() {
        let context = payload_context(&[Permission::bifrost_query_read()]);
        let session = payload_session();
        let sql = "SELECT call_id FROM bifrost.gateway.calls WHERE call_id = $1";
        let hostile = "x'; DROP TABLE t; --";
        let plan = match Oracle::plan_logical(
            &session,
            &context,
            &statement(sql),
            &[QueryParam::String(hostile.to_owned())],
        )
        .await
        {
            Ok(plan) => plan,
            Err(error) => panic!("bound query was refused: {error}"),
        };
        let shown = plan.display_indent().to_string();
        assert!(
            shown.contains(hostile),
            "bound text is not a literal: {shown}"
        );
        assert!(matches!(
            Oracle::plan_logical(&session, &context, &statement(sql), &[]).await,
            Err(OracleExecutionError::Public(
                BifrostError::QueryInvalidSql { .. }
            ))
        ));
    }

    /// Proves metadata reads need only scoped query authority while any SQL or
    /// typed plan reaching gateway payload columns also needs payload-read
    /// authority, and other tables' sensitive columns stay ungated.
    ///
    /// # Panics
    ///
    /// Panics when a metadata read is refused, a payload read plans without
    /// payload authority, or payload authority fails to admit it.
    #[tokio::test]
    async fn gateway_payload_columns_require_payload_read_authority() {
        let metadata = payload_context(&[Permission::bifrost_query_read()]);
        let payload = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::gateway_payload_read(),
        ]);
        let session = payload_session();
        for sql in [
            "SELECT call_id, outcome FROM bifrost.gateway.calls",
            "SELECT count(*) FROM bifrost.gateway.calls",
            "SELECT * FROM bifrost.logs.records",
        ] {
            if let Err(error) =
                Oracle::plan_logical(&session, &metadata, &statement(sql), &[]).await
            {
                panic!("metadata read {sql} was refused: {error}");
            }
        }
        for sql in [
            "SELECT request_payload FROM bifrost.gateway.calls",
            "SELECT * FROM bifrost.gateway.calls",
            "SELECT call_id FROM bifrost.gateway.calls WHERE response_payload IS NOT NULL",
            "SELECT count(*) FROM bifrost.logs.records WHERE EXISTS \
             (SELECT 1 FROM bifrost.gateway.calls WHERE request_payload IS NOT NULL)",
        ] {
            assert!(
                matches!(
                    Oracle::plan_logical(&session, &metadata, &statement(sql), &[]).await,
                    Err(OracleExecutionError::Public(BifrostError::QueryForbidden))
                ),
                "{sql} reached payload without authority"
            );
            if let Err(error) = Oracle::plan_logical(&session, &payload, &statement(sql), &[]).await
            {
                panic!("payload authority was refused for {sql}: {error}");
            }
        }

        let typed = |sql: &'static str| {
            let session = &session;
            async move {
                let plan = session
                    .sql(sql)
                    .await
                    .expect("typed plan lowers")
                    .into_unoptimized_plan();
                SessionContext::new()
                    .state()
                    .optimize(&plan)
                    .expect("typed plan optimizes")
            }
        };
        authorize_payload_columns(
            &metadata,
            &typed("SELECT call_id FROM bifrost.gateway.calls").await,
        )
        .expect("typed metadata projection is admitted");
        assert!(matches!(
            authorize_payload_columns(
                &metadata,
                &typed("SELECT response_payload FROM bifrost.gateway.calls").await
            ),
            Err(BifrostError::QueryForbidden)
        ));
    }

    /// Proves execution read at any scope admits the managed verification
    /// tables and no other table, while a table grant still admits only its
    /// own table.
    ///
    /// # Panics
    ///
    /// Panics when a table is admitted or refused against these grants.
    #[test]
    fn execution_read_admits_only_managed_verification_tables() {
        use crate::namespaces::BifrostNamespace;
        use wyrd_runtime::CardPermissionScope;
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::CardName;

        let tenant = DataTenantId::new_v7();
        let resolved = |namespace, name: &str| {
            let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, name)))
                .expect("tenant table binding");
            vec![(binding, TableUid::from_bytes([7; 16]))]
        };
        let context = |permissions: &[Permission]| {
            let mut context = payload_context(permissions);
            context.principal.tenant_id = tenant;
            context.data_tenant_id = tenant;
            context
        };
        let family = context(
            &[Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::family(
                    CardKind::Repository,
                    CardName::new("payments").expect("name"),
                ),
            ))],
        );
        let results = resolved(BifrostNamespace::Verification, "results");
        let logs = resolved(BifrostNamespace::Logs, "records");
        authorize_resolved_tables(&family, &results)
            .expect("execution read admits the verification table");
        assert!(matches!(
            authorize_resolved_tables(&family, &logs),
            Err(BifrostError::QueryForbidden)
        ));
        let table = context(&[Permission::bifrost_query_read()]);
        authorize_resolved_tables(&table, &logs).expect("the query grant admits its table");
        authorize_resolved_tables(&table, &results)
            .expect("the query grant admits the table, whose rows stay filtered");
        assert!(matches!(
            authorize_resolved_tables(&context(&[]), &results),
            Err(BifrostError::QueryForbidden)
        ));
    }

    /// A session whose `bifrost.verification.results` and `.evidence` hold
    /// one row under each of two Repository families, `payments` and
    /// `other`, plus one row with no trusted parent. Each row's `detail` is a
    /// Variant document naming its own head commit.
    ///
    /// # Panics
    ///
    /// Panics when the fixture tables cannot be built.
    /// Field metadata the fixture's `result_id` carries, standing in for the
    /// extension tag a Variant column needs to decode.
    const VARIANT_TAG: (&str, &str) = ("ARROW:extension:name", "arrow.parquet.variant");

    /// A restricted reader's masked columns keep their field metadata, so an
    /// extension-typed column such as a Variant still decodes.
    ///
    /// # Panics
    /// Panics when the plan fails or drops the column's metadata.
    #[tokio::test]
    async fn masked_verification_columns_keep_their_metadata() {
        use wyrd_runtime::CardPermissionScope;
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::CardName;

        let family = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::family(
                    CardKind::Repository,
                    CardName::new("payments").expect("name"),
                ),
            )),
        ]);
        let session = verification_session();
        let plan = Oracle::plan_logical(
            &session,
            &family,
            &statement("SELECT result_id FROM bifrost.verification.results"),
            &[],
        )
        .await
        .expect("plan builds");
        let field = plan.schema().field(0);
        assert_eq!(
            field.metadata().get(VARIANT_TAG.0).map(String::as_str),
            Some(VARIANT_TAG.1),
            "{field:?}"
        );
    }

    pub(super) fn verification_session() -> SessionContext {
        use datafusion::arrow::array::StringArray;
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::arrow::record_batch::RecordBatch;
        use datafusion::catalog::{
            CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider, SchemaProvider,
        };
        use wyrd_spec::vala::managed_columns::{SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME};

        let documents: datafusion::arrow::array::ArrayRef = Arc::new(StringArray::from(vec![
            r#"{"head":{"sha":"a1"}}"#,
            r#"{"head":{"sha":"a2"}}"#,
            r#"{"head":{"sha":"a3"}}"#,
        ]));
        let detail: datafusion::arrow::array::ArrayRef =
            parquet_variant_compute::json_to_variant(&documents)
                .expect("fixture documents encode")
                .into();
        let schema = Arc::new(Schema::new(vec![
            Field::new("result_id", DataType::Utf8, false).with_metadata(
                std::collections::HashMap::from([(
                    VARIANT_TAG.0.to_owned(),
                    VARIANT_TAG.1.to_owned(),
                )]),
            ),
            Field::new(SUBJECT_KIND, DataType::Utf8, true),
            Field::new(SUBJECT_NAME, DataType::Utf8, true),
            Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
            Field::new("detail", detail.data_type().clone(), true).with_metadata(
                wyrd_types::variant::variant_field("detail", true)
                    .metadata()
                    .clone(),
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["p1", "o1", "u1"])),
                Arc::new(StringArray::from(vec![
                    Some("Repository"),
                    Some("Repository"),
                    None,
                ])),
                Arc::new(StringArray::from(vec![
                    Some("payments"),
                    Some("other"),
                    None,
                ])),
                Arc::new(StringArray::from(vec![
                    Some("01927b4c-0000-7000-8000-000000000001"),
                    Some("01927b4c-0000-7000-8000-000000000002"),
                    None,
                ])),
                detail,
            ],
        )
        .expect("fixture batch builds");
        let provider = MemorySchemaProvider::new();
        for name in ["results", "evidence"] {
            let table = datafusion::datasource::MemTable::try_new(
                Arc::clone(&schema),
                vec![vec![batch.clone()]],
            )
            .expect("fixture table builds");
            provider
                .register_table(name.to_owned(), Arc::new(table))
                .expect("table registers");
        }
        let catalog = MemoryCatalogProvider::new();
        catalog
            .register_schema("verification", Arc::new(provider))
            .expect("schema registers");
        let session = SessionContext::new();
        session.register_catalog("bifrost", Arc::new(catalog));
        session
    }

    /// Proves managed verification rows are filtered by the reader's
    /// execution read before any user expression: a `payments` family reader
    /// sees and counts only payments rows through direct scans, predicates
    /// naming the other family, joins, subqueries and aggregation; an
    /// exact-version reader sees only its UID; a reader without execution read
    /// sees nothing even with the table grant; tenant-wide read sees every
    /// row with a known parent. A predicate that would fail on a hidden row's
    /// values never sees them, so it cannot reveal the row by failing.
    ///
    /// # Panics
    ///
    /// Panics when any query returns a row outside the reader's visibility.
    #[tokio::test]
    async fn verification_rows_are_filtered_by_the_readers_card_scope() {
        use datafusion::arrow::array::{Array, AsArray};
        use wyrd_runtime::CardPermissionScope;
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::{CardName, CardUid};

        let payments = || CardName::new("payments").expect("name");
        let family = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::family(CardKind::Repository, payments()),
            )),
        ]);
        let exact = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::executions_read_any().at(PermissionScope::Card(
                CardPermissionScope::version(
                    CardKind::Repository,
                    payments(),
                    CardUid::new("01927b4c-0000-7000-8000-000000000001").expect("uid"),
                ),
            )),
        ]);
        let table_only = payload_context(&[Permission::bifrost_query_read()]);
        let tenant_wide = payload_context(&[
            Permission::bifrost_query_read(),
            Permission::executions_read_any(),
        ]);
        let session = verification_session();
        let rows = |context: AuthorizedQueryContext, sql: &'static str| {
            let session = &session;
            async move {
                let plan = Oracle::plan_logical(session, &context, &statement(sql), &[])
                    .await
                    .unwrap_or_else(|error| panic!("{sql} plans: {error}"));
                let batches = session
                    .execute_logical_plan(plan)
                    .await
                    .expect("plan executes")
                    .collect()
                    .await
                    .expect("plan collects");
                let mut values = Vec::new();
                for batch in &batches {
                    let column = batch.column(0);
                    for index in 0..column.len() {
                        values.push(match column.as_string_opt::<i32>() {
                            Some(text) => text.value(index).to_owned(),
                            None => column
                                .as_primitive::<datafusion::arrow::datatypes::Int64Type>()
                                .value(index)
                                .to_string(),
                        });
                    }
                }
                values.sort();
                values
            }
        };

        for (sql, expected) in [
            (
                "SELECT result_id FROM bifrost.verification.results",
                vec!["p1"],
            ),
            (
                "SELECT result_id FROM bifrost.verification.results WHERE subject_name = 'other'",
                vec![],
            ),
            (
                "SELECT count(*) FROM bifrost.verification.results",
                vec!["1"],
            ),
            (
                "SELECT r.result_id FROM bifrost.verification.results r \
                 JOIN bifrost.verification.evidence e ON r.result_id = e.result_id",
                vec!["p1"],
            ),
            (
                "SELECT result_id FROM bifrost.verification.results WHERE result_id IN \
                 (SELECT result_id FROM bifrost.verification.evidence)",
                vec!["p1"],
            ),
            (
                "WITH all_rows AS (SELECT * FROM bifrost.verification.evidence) \
                 SELECT result_id FROM all_rows",
                vec!["p1"],
            ),
            (
                "SELECT result_id FROM bifrost.verification.results WHERE \
                 CAST(CASE WHEN subject_name = 'other' THEN 'hidden' ELSE '1' END AS BIGINT) = 1",
                vec!["p1"],
            ),
        ] {
            assert_eq!(rows(family.clone(), sql).await, expected, "{sql}");
        }
        // A Variant read by key plans and executes over the masked column,
        // directly, under a table alias and inside a joined subquery.
        for sql in [
            "SELECT detail -> 'head' ->> 'sha' FROM bifrost.verification.results",
            "SELECT r.detail -> 'head' ->> 'sha' FROM bifrost.verification.results r",
            "SELECT variant_get_text(detail -> 'head', 'sha') FROM bifrost.verification.results",
            "SELECT s.sha FROM bifrost.verification.results r LEFT JOIN \
             (SELECT e.result_id, e.detail -> 'head' ->> 'sha' AS sha \
             FROM bifrost.verification.evidence e) s ON s.result_id = r.result_id",
        ] {
            assert_eq!(rows(family.clone(), sql).await, vec!["a1"], "{sql}");
        }
        assert_eq!(
            rows(exact, "SELECT result_id FROM bifrost.verification.results").await,
            vec!["p1"]
        );
        assert_eq!(
            rows(
                table_only,
                "SELECT count(*) FROM bifrost.verification.results"
            )
            .await,
            vec!["0"]
        );
        assert_eq!(
            rows(
                tenant_wide,
                "SELECT result_id FROM bifrost.verification.results"
            )
            .await,
            vec!["o1", "p1"]
        );
    }

    /// Builds one Bifrost table scope for the supplied schema and UID.
    fn table_scope(schema: &str, uid: uuid::Uuid) -> PermissionScope {
        PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
            catalog: "bifrost".to_owned(),
            schema: schema.to_owned(),
            table_uid: uid,
        }))
    }

    /// Proves the peer-verified digest binds both axes of the coordinator's
    /// decision: the operation and the exact, order-independent approved table set.
    #[test]
    fn scoped_permission_digest_binds_the_authorized_table_set() {
        let permission = Permission::bifrost_query_read();
        let logs = table_scope("logs", uuid::Uuid::from_u128(1));
        let traces = table_scope("traces", uuid::Uuid::from_u128(2));

        let one = scoped_permission_digest(&permission, std::slice::from_ref(&logs))
            .expect("one-table digest");
        let widened = scoped_permission_digest(&permission, &[logs.clone(), traces])
            .expect("two-table digest");

        assert_ne!(
            one, widened,
            "adding a table to the approved set must change the digest a peer verifies"
        );

        // Order is not authority: the same set digests identically either way.
        let forward = scoped_permission_digest(
            &permission,
            &[
                table_scope("logs", uuid::Uuid::from_u128(1)),
                table_scope("traces", uuid::Uuid::from_u128(2)),
            ],
        )
        .expect("ordered digest");
        let reversed = scoped_permission_digest(
            &permission,
            &[
                table_scope("traces", uuid::Uuid::from_u128(2)),
                table_scope("logs", uuid::Uuid::from_u128(1)),
            ],
        )
        .expect("reordered digest");
        assert_eq!(forward, reversed);

        // The operation axis is bound too, not only the objects.
        let narrower = scoped_permission_digest(
            &Permission {
                resource: wyrd_runtime::Resource::BifrostQuery,
                action: wyrd_runtime::Action::Read,
                scope: logs.clone(),
            },
            std::slice::from_ref(&logs),
        )
        .expect("scoped-permission digest");
        assert_ne!(one, narrower);
    }

    use chrono::Utc;
    use std::sync::atomic::AtomicUsize;
    use wyrd_spec::vala::api::{ClusterCapabilities, ClusterRole};

    /// Analytical worker selection is bounded by configuration and stable per query.
    ///
    /// The cut is the only place fan-out is decided, so this pins three facts at
    /// once: the leader plus at most the leader's advertised
    /// `max_workers_per_query` remotes survive, the same query identity always
    /// selects the same remotes, and a zero bound leaves the leader alone for
    /// local execution. It also pins class eligibility — a replica that does not
    /// advertise Analytical is never selected, because rotating onto one would
    /// fail a query a capable replica could have served.
    ///
    /// # Panics
    ///
    /// Panics when a fixture snapshot does not freeze into a cut.
    #[test]
    fn analytical_worker_selection_is_bounded_and_stable() {
        let now = Utc::now();
        let deadline = now + chrono::Duration::seconds(5);
        let leader = NodeId::new(uuid::Uuid::from_u128(1));
        let snapshot = |max_workers: u32| {
            ClusterSnapshot::observed(
                (1..=5u64)
                    .map(|node| {
                        let mut role = lease(u128::from(node), ClusterRole::Oracle, node);
                        if let ClusterCapabilities::OracleV1(capabilities) = &mut role.capabilities
                        {
                            capabilities.supported_classes = vec![QueryClass::Analytical];
                            capabilities.max_workers_per_query = max_workers;
                        }
                        role
                    })
                    .collect(),
                now,
            )
        };
        let freeze = |query: u128, max_workers: u32| {
            OracleQueryAttemptCut::try_from_snapshot(
                &snapshot(max_workers),
                QueryId::new(uuid::Uuid::from_u128(query)),
                leader,
                QueryClass::Analytical,
                deadline,
                now,
                Duration::from_secs(15),
            )
            .expect("the five-Oracle fixture freezes one cut")
        };
        let selected = |cut: &OracleQueryAttemptCut| {
            cut.oracles()
                .iter()
                .map(|participant| participant.node_id)
                .collect::<Vec<_>>()
        };

        let bounded = freeze(7, 2);
        assert_eq!(
            bounded.oracles().len(),
            3,
            "the bound covers remotes only; the leader is always retained"
        );
        assert!(
            selected(&bounded).contains(&leader),
            "the leader must survive its own selection"
        );
        assert_eq!(
            selected(&bounded),
            selected(&freeze(7, 2)),
            "one query identity must select one remote set on every node"
        );
        assert!(
            selected(&bounded).windows(2).all(|pair| pair[0] < pair[1]),
            "selection must preserve the canonical node-identity order"
        );

        let local_only = freeze(7, 0);
        assert_eq!(
            selected(&local_only),
            vec![leader],
            "a zero bound means local execution only"
        );

        let rotated = (0..5u128)
            .map(|query| selected(&freeze(query, 1)))
            .collect::<std::collections::BTreeSet<_>>();
        assert!(
            rotated.len() > 1,
            "attempt identity must rotate the starting position across replicas"
        );
    }

    /// Bounded selection never lands on a replica that cannot admit Analytical.
    ///
    /// A remote only ever runs an Analytical fragment, so a rotation that landed
    /// on a replica whose local split disabled the class would fail a query a
    /// capable replica could have served.
    ///
    /// # Panics
    ///
    /// Panics when an incapable replica is selected.
    #[test]
    fn analytical_worker_selection_skips_class_incapable_replicas() {
        let now = Utc::now();
        let deadline = now + chrono::Duration::seconds(5);
        let leader = NodeId::new(uuid::Uuid::from_u128(1));
        // Only nodes 1 and 2 can admit Analytical work.
        let mixed = ClusterSnapshot::observed(
            (1..=5u64)
                .map(|node| {
                    let mut role = lease(u128::from(node), ClusterRole::Oracle, node);
                    if let ClusterCapabilities::OracleV1(capabilities) = &mut role.capabilities {
                        capabilities.supported_classes = if node <= 2 {
                            vec![QueryClass::Interactive, QueryClass::Analytical]
                        } else {
                            vec![QueryClass::Interactive]
                        };
                        capabilities.max_workers_per_query = 1;
                    }
                    role
                })
                .collect(),
            now,
        );
        for query in 0..8u128 {
            let cut = OracleQueryAttemptCut::try_from_snapshot(
                &mixed,
                QueryId::new(uuid::Uuid::from_u128(query)),
                leader,
                QueryClass::Analytical,
                deadline,
                now,
                Duration::from_secs(15),
            )
            .expect("the mixed-capability fixture freezes one cut");
            assert_eq!(
                cut.oracles()
                    .iter()
                    .map(|participant| participant.node_id)
                    .collect::<Vec<_>>(),
                vec![leader, NodeId::new(uuid::Uuid::from_u128(2))],
                "only the one Analytical-capable remote is ever selected"
            );
        }
    }

    /// Planning input errors are repairable 400s through every dependency
    /// wrapper: SQL planning carries the planner's own message, physical
    /// planning one fixed repair action, and neither carries wrapper text.
    ///
    /// # Panics
    ///
    /// Panics when a wrapped input error maps to anything but its invalid-SQL
    /// detail, an internal, collected, or bare plan error to anything but the
    /// opaque execution failure, or a wrapped exhaustion to anything but the
    /// resources-exhausted error.
    #[test]
    fn datafusion_query_rejections_are_safe_and_actionable() {
        /// One caller-fault case: how to build the planner error, and the
        /// detail the caller must receive for it.
        type Case = (fn() -> DataFusionError, &'static str);
        let wrappings: [fn(DataFusionError) -> DataFusionError; 4] = [
            std::convert::identity,
            |error| {
                DataFusionError::Context(
                    "private context".to_owned(),
                    Box::new(error.with_diagnostic(
                        datafusion::common::diagnostic::Diagnostic::new_error(
                            "private diagnostic",
                            None,
                        ),
                    )),
                )
            },
            |error| {
                DataFusionError::Collection(vec![
                    error,
                    DataFusionError::Plan("second failure".to_owned()),
                ])
            },
            |error| DataFusionError::Shared(Arc::new(error)),
        ];
        for wrap in wrappings {
            let cases: [Case; 3] = [
                (
                    || DataFusionError::Plan("unknown function".to_owned()),
                    "Error during planning: unknown function",
                ),
                (
                    || {
                        DataFusionError::SchemaError(
                            Box::new(datafusion::common::SchemaError::DuplicateUnqualifiedField {
                                name: "value".to_owned(),
                            }),
                            Box::new(None),
                        )
                    },
                    "Schema error: Schema contains duplicate unqualified field name value",
                ),
                (
                    || DataFusionError::NotImplemented("unsupported shape".to_owned()),
                    "This feature is not implemented: unsupported shape",
                ),
            ];
            for (error, message) in cases {
                let physical = wrap(error());
                assert_eq!(
                    map_sql_planning_error(&wrap(error())),
                    BifrostError::QueryInvalidSql {
                        detail: message.to_owned(),
                    }
                );
                assert_eq!(
                    map_query_planning_error(&physical),
                    BifrostError::QueryInvalidSql {
                        detail: PHYSICAL_PLANNING_REFUSAL.to_owned(),
                    }
                );
            }
        }
        for internal in [
            DataFusionError::Internal("private".to_owned()),
            DataFusionError::Collection(vec![DataFusionError::Execution("private".to_owned())]),
        ] {
            assert_eq!(
                map_sql_planning_error(&internal),
                BifrostError::QueryExecutionFailed
            );
            assert_eq!(
                map_query_planning_error(&internal),
                BifrostError::QueryExecutionFailed
            );
        }
        assert_eq!(
            map_datafusion_error(&DataFusionError::Plan("private".to_owned())),
            BifrostError::QueryExecutionFailed
        );
        let exhausted = DataFusionError::Context(
            "private".to_owned(),
            Box::new(DataFusionError::ResourcesExhausted("private".to_owned())),
        );
        assert_eq!(
            map_query_planning_error(&exhausted),
            BifrostError::QueryResourcesExhausted
        );
        assert_eq!(
            map_sql_planning_error(&exhausted),
            BifrostError::QueryResourcesExhausted
        );
    }

    /// Only eligible live-tail loss becomes degraded.
    #[test]
    fn eligible_source_loss_obeys_parent_terminal_matrix() {
        let eligible = dispatcher::DispatchError::EligibleSourceLoss {
            cause: dispatcher::EligibleSourceLossCause::ProviderResolution,
        };
        assert!(follower_source_loss_degrades(
            &eligible,
            &[QuerySource::LiveTail],
        ));
        assert!(!follower_source_loss_degrades(
            &eligible,
            &[QuerySource::Iceberg],
        ));
        assert!(!follower_source_loss_degrades(
            &eligible,
            &[QuerySource::HotSealed],
        ));
        for error in [
            dispatcher::DispatchError::Unavailable,
            dispatcher::DispatchError::Capacity,
            dispatcher::DispatchError::Terminal,
            dispatcher::DispatchError::StaleObject,
            dispatcher::DispatchError::FileNotFound,
        ] {
            assert!(!follower_source_loss_degrades(
                &error,
                &[QuerySource::LiveTail],
            ));
        }
    }

    /// Typed `DataFusion` resource exhaustion under a wrapper is classified
    /// structurally as admitted-query resource exhaustion, not admission.
    #[test]
    fn datafusion_resource_exhaustion_maps_to_query_resources_exhausted() {
        let exhausted = datafusion::error::DataFusionError::ResourcesExhausted(
            "message intentionally contains no capacity keyword".to_owned(),
        );
        let error = datafusion::error::DataFusionError::Context(
            "physical plan wrapper".to_owned(),
            Box::new(exhausted),
        );
        assert_eq!(
            map_datafusion_error(&error),
            BifrostError::QueryResourcesExhausted
        );
    }

    /// Stale replanning accepts only an exact typed storage not-found cause.
    #[test]
    fn stale_iceberg_replan_rejects_string_only_not_found_messages() {
        let typed_non_iceberg = datafusion::error::DataFusionError::External(Box::new(
            std::io::Error::from(std::io::ErrorKind::NotFound),
        ));
        assert!(!is_stale_iceberg_object_error(&typed_non_iceberg));

        let typed_iceberg =
            exec::iceberg_datafusion_error(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(is_stale_iceberg_object_error(&typed_iceberg));

        let text_only = datafusion::error::DataFusionError::Execution(
            "404 parquet object not found".to_owned(),
        );
        assert!(!is_stale_iceberg_object_error(&text_only));
    }

    /// Synthetic first-batch owner exposing cleanup and final-drop observations.
    struct FirstBatchOwner {
        /// Stable identity proving the ready path returns the same owner.
        id: usize,
        /// Number of one-shot cleanup operations that consumed this owner.
        cleanups: Arc<AtomicUsize>,
        /// Number of owners whose final destructor ran.
        drops: Arc<AtomicUsize>,
    }

    impl Drop for FirstBatchOwner {
        /// Records final owner destruction after cleanup or caller release.
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Consumes a synthetic owner and returns the preserved timeout error.
    ///
    /// # Errors
    ///
    /// Always returns [`BifrostError::QueryTimeout`] after consuming the owner.
    async fn release_first_batch_owner(
        owner: FirstBatchOwner,
    ) -> Result<(u8, FirstBatchOwner), BifrostError> {
        owner.cleanups.fetch_add(1, Ordering::SeqCst);
        drop(owner);
        Err(BifrostError::QueryTimeout)
    }

    /// A pending first batch consumes its owner through cleanup and preserves timeout.
    #[tokio::test]
    async fn first_batch_timeout_releases_owner_and_preserves_query_timeout() {
        let cleanups = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = FirstBatchOwner {
            id: 7,
            cleanups: Arc::clone(&cleanups),
            drops: Arc::clone(&drops),
        };
        let deadline = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("test deadline remains representable");
        let result = await_first_batch_or_release(
            deadline,
            std::future::pending::<u8>(),
            owner,
            release_first_batch_owner,
        )
        .await;
        assert!(matches!(result, Err(BifrostError::QueryTimeout)));
        assert_eq!(cleanups.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    /// A ready first batch transfers the same owner without invoking cleanup.
    #[tokio::test]
    async fn first_batch_ready_transfers_owner_without_cleanup() {
        let cleanups = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let owner = FirstBatchOwner {
            id: 11,
            cleanups: Arc::clone(&cleanups),
            drops: Arc::clone(&drops),
        };
        let (value, owner) = await_first_batch_or_release(
            Instant::now() + Duration::from_secs(1),
            std::future::ready(23_u8),
            owner,
            release_first_batch_owner,
        )
        .await
        .expect("ready batch preserves ownership");
        assert_eq!(value, 23);
        assert_eq!(owner.id, 11);
        assert_eq!(cleanups.load(Ordering::SeqCst), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(owner);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    /// Keeps stateful Oracle owners and bounded dispatch orchestration out of the façade.
    #[test]
    fn oracle_owner_workflows_remain_in_focused_modules() {
        let facade = include_str!("mod.rs");
        for forbidden in [
            ["struct ", "OraclePlanner"].concat(),
            ["struct ", "OracleAdmission"].concat(),
            ["struct ", "OracleQueryStream"].concat(),
            ["async fn ", "dispatch_fragment_attempts"].concat(),
        ] {
            assert!(
                !facade.contains(&forbidden),
                "stateful owner workflow returned to oracle/mod.rs: {forbidden}"
            );
        }
        for (owner, owner_name) in [
            (include_str!("planner.rs"), "OraclePlanner"),
            (include_str!("admission.rs"), "OracleAdmission"),
            (include_str!("query_stream.rs"), "OracleQueryStream"),
        ] {
            let declaration = ["struct ", owner_name].concat();
            assert!(owner.contains(&declaration), "missing owner: {declaration}");
        }
    }

    /// The synchronous floor rejects empty, multi-statement, and non-SELECT SQL.
    #[test]
    fn query_floor_rejects_non_selects() {
        let planner = OraclePlanner::new(OracleConfig::default());
        for sql in ["", "UPDATE x SET y = 1", "SELECT 1; SELECT 2"] {
            let request = BifrostQueryRequest {
                sql: sql.to_owned(),
                params: Vec::new(),
                deadline_ms: None,
            };
            assert!(
                planner
                    .check_floor(&request)
                    .and_then(|()| parse_select(&request.sql))
                    .is_err()
            );
        }
    }

    /// One plain or analyzed explanation of one SELECT is accepted with the
    /// SELECT's own tables, and every other explanation is invalid SQL.
    ///
    /// # Panics
    ///
    /// Panics when an explained SELECT is refused, its tables differ from the
    /// SELECT's, or an unsupported explanation is accepted or refused with
    /// another error.
    #[test]
    fn query_floor_accepts_one_explained_select() {
        let select = "WITH recent AS (SELECT * FROM bifrost.bifrost.spans) \
                      SELECT * FROM recent JOIN bifrost.bifrost.observations o ON true \
                      WHERE o.name = $1";
        let (_, expected) = parse_select(select).expect("SELECT validates");
        for (sql, mode) in [
            (format!("EXPLAIN {select}"), Some(Explanation::Plan)),
            (
                format!("explain analyze {select}"),
                Some(Explanation::Analyze),
            ),
            (select.to_owned(), None),
        ] {
            let (statement, tables) = parse_select(&sql).unwrap_or_else(|error| {
                panic!("{sql} must validate: {error}");
            });
            assert_eq!(tables, expected, "{sql} reads the SELECT's tables");
            assert_eq!(Explanation::of(&statement), mode, "{sql}");
        }
        for sql in [
            "EXPLAIN VERBOSE SELECT * FROM bifrost.bifrost.spans",
            "EXPLAIN ANALYZE VERBOSE SELECT * FROM bifrost.bifrost.spans",
            "EXPLAIN FORMAT TREE SELECT * FROM bifrost.bifrost.spans",
            "EXPLAIN EXPLAIN SELECT * FROM bifrost.bifrost.spans",
            "EXPLAIN UPDATE bifrost.bifrost.spans SET name = 'x'",
            "EXPLAIN DELETE FROM bifrost.bifrost.spans",
            "EXPLAIN CREATE TABLE bifrost.bifrost.t (n INT)",
            "EXPLAIN SELECT 1",
            "EXPLAIN SELECT * FROM bifrost.bifrost.spans; SELECT 1",
        ] {
            assert!(
                matches!(parse_select(sql), Err(BifrostError::QueryInvalidSql { .. })),
                "{sql} must be invalid SQL"
            );
        }
    }

    /// Plan text keeps each file listing's group count and drops its object keys.
    #[test]
    fn explained_plans_redact_object_locators() {
        let plan = "DataSourceExec: file_groups={2 groups: [[tenants/t/a.parquet], \
                    [tenants/t/b.parquet:0..10]]}, projection=[id]\n  \
                    DataSourceExec: file_groups={1 group: [[tenants/t/c.parquet]]}";
        assert_eq!(
            redact_locators(plan),
            "DataSourceExec: file_groups={2 groups}, projection=[id]\n  \
             DataSourceExec: file_groups={1 group}"
        );
        assert_eq!(
            redact_locators("x file_groups={1 group: [[tenants/t/c"),
            "x file_groups={}"
        );
        assert_eq!(
            redact_locators("ProjectionExec: expr=[id]"),
            "ProjectionExec: expr=[id]"
        );
    }

    /// The SQL parser accepts a complete query and extracts its canonical tables.
    ///
    /// # Panics
    ///
    /// Panics when the CTE-and-join query is refused or its extracted tables are
    /// not exactly `observations` and `spans` in sorted order, with the CTE alias
    /// excluded.
    #[test]
    fn query_floor_extracts_joined_and_cte_tables() {
        let (_, tables) = parse_select(
            "WITH recent AS (SELECT * FROM bifrost.bifrost.spans) \
             SELECT * FROM recent JOIN bifrost.bifrost.observations o ON true",
        )
        .expect("complete SELECT is accepted");
        assert_eq!(
            tables.iter().map(TableRef::fqn).collect::<Vec<_>>(),
            vec![
                "bifrost.bifrost.observations".to_owned(),
                "bifrost.bifrost.spans".to_owned(),
            ]
        );
    }

    /// Validates `sql` once on each of a run of small thread stacks.
    ///
    /// The parser grows its stack only at guarded functions, so whether an
    /// unguarded stretch overruns depends on how much stack is left when it
    /// starts. Stepping the stack size moves that offset across the parser's
    /// whole guard margin; each run parses, resolves the statement's tables and
    /// drops it on the small stack.
    ///
    /// # Panics
    ///
    /// Panics when a thread cannot start or its validation panics. A stack
    /// overrun ends the test process instead.
    fn validate_on_constrained_stacks(sql: &str) -> Vec<Result<Vec<String>, BifrostError>> {
        const KIB: usize = 1024;
        (192 * KIB..=448 * KIB)
            .step_by(4 * KIB)
            .map(|stack| {
                let sql = sql.to_owned();
                std::thread::Builder::new()
                    .stack_size(stack)
                    .spawn(move || {
                        parse_select(&sql)
                            .map(|(_, tables)| tables.iter().map(TableRef::fqn).collect())
                    })
                    .expect("parser thread starts")
                    .join()
                    .expect("validation returns instead of panicking")
            })
            .collect()
    }

    /// `depth` SELECTs, each reading the one inside it as a derived table.
    fn nested_derived_tables(depth: usize) -> String {
        (0..depth).fold(
            "SELECT n FROM bifrost.bifrost.spans".to_owned(),
            |inner, level| format!("SELECT n FROM ({inner}) AS t{level}"),
        )
    }

    /// The Verify discovery query that once overran the parser's stack
    /// validates on every constrained stack and reads its three tables.
    ///
    /// # Panics
    ///
    /// Panics when any stack size refuses the query or resolves other tables.
    #[test]
    fn nested_verify_discovery_query_validates_on_constrained_stacks() {
        for tables in validate_on_constrained_stacks(include_str!("verify_discovery_nested.sql")) {
            assert_eq!(
                tables.expect("the discovery query validates"),
                [
                    "bifrost.verification.execution_events",
                    "bifrost.verification.execution_inputs",
                    "bifrost.verification.results",
                ]
            );
        }
    }

    /// Derived tables and parenthesized joins nested below the parser's
    /// recursion limit validate on every constrained stack.
    ///
    /// # Panics
    ///
    /// Panics when any stack size refuses either query.
    #[test]
    fn nested_derived_tables_and_joins_validate_on_constrained_stacks() {
        let joins = (0..12).fold("bifrost.bifrost.spans s".to_owned(), |inner, level| {
            format!("({inner} JOIN bifrost.bifrost.observations o{level} ON true)")
        });
        for sql in [nested_derived_tables(12), format!("SELECT 1 FROM {joins}")] {
            for tables in validate_on_constrained_stacks(&sql) {
                tables.unwrap_or_else(|error| panic!("{sql} must validate: {error}"));
            }
        }
    }

    /// Nesting past the parser's recursion limit, and malformed SQL, are
    /// refused as invalid SQL on every constrained stack; neither ends the
    /// process.
    ///
    /// # Panics
    ///
    /// Panics when any stack size accepts either query or refuses it with
    /// another error.
    #[test]
    fn over_nested_and_malformed_sql_are_refused_on_constrained_stacks() {
        let malformed = format!("{} WHERE", nested_derived_tables(12));
        for sql in [nested_derived_tables(200), malformed] {
            for refusal in validate_on_constrained_stacks(&sql) {
                assert!(
                    matches!(refusal, Err(BifrostError::QueryInvalidSql { .. })),
                    "{sql} must be invalid SQL, got {refusal:?}"
                );
            }
        }
    }

    /// Late execution failure produces one closed failed terminal carrying
    /// the catalog error's exact problem.
    #[test]
    fn late_failure_terminal_is_closed_and_non_success() {
        let error = BifrostError::VariantNumericOutOfRange {
            field: "parse_json".to_owned(),
            row: 2,
            path: "/n".to_owned(),
            numeric_kind: "integer".to_owned(),
        };
        let terminal = failed_terminal(error.clone(), 17);
        assert_eq!(terminal.outcome, QueryTerminalOutcome::Failed);
        assert_eq!(terminal.row_count, 17);
        assert!(terminal.validate().is_ok());
        assert_eq!(
            terminal.error,
            Some(Box::new(WyrdError::from(error).problem()))
        );
    }

    /// A benchmark server records scan facts for an answered query only, so
    /// a failed one opens no scan series.
    ///
    /// # Panics
    ///
    /// Panics when the recorder does not install or a failed query records
    /// a scan.
    #[test]
    fn benchmark_scans_record_answered_queries_only() {
        wyrd_benchmark::install().expect("the only recorder");
        for outcome in ["failed", "success"] {
            let mut query = OracleTelemetry::start_query(QueryClass::Analytical);
            query.start_stream();
            query.finish(outcome);
        }
        let scans = wyrd_benchmark::snapshot().scans;
        assert_eq!(scans.len(), 1, "{scans:?}");
        assert_eq!((scans[0].outcome.as_str(), scans[0].count), ("success", 1));
    }

    /// The standard recorder observes the canonical failed stream labels.
    #[test]
    fn oracle_terminal_metric_records_closed_label_delta() {
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        metrics::with_local_recorder(&recorder, || {
            let mut query = OracleTelemetry::start_query(QueryClass::Analytical);
            query.start_stream();
            query.finish("failed");
        });
        let snapshot = recorder.snapshot();
        let observed = snapshot.histograms.iter().any(|(series, _)| {
            series.starts_with("oracle_query_duration_seconds{")
                && series.contains("outcome=\"failed\"")
        });
        assert!(
            observed,
            "canonical stream metric was not recorded: {snapshot:?}"
        );
    }

    /// Drives every locally observable Oracle capacity signal exactly once.
    ///
    /// Ordering is the point: the governed root is filled by real fallible
    /// growth so a later growth is refused by the pod rather than by a query's
    /// own ceiling, the filler is then released and the first query grows
    /// infallibly past its grant, and one Analytical cut records its bounded
    /// worker selection. Returns `memory_used` read from `recorder` immediately
    /// before and after that infallible growth.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot admit a query, when a growth the pod can
    /// still fund is refused, or when a growth beyond the root is admitted.
    fn drive_local_capacity_series(recorder: &wyrd_bench::BenchmarkRecorder) -> (f64, f64) {
        let memory_used = || {
            recorder
                .snapshot()
                .gauges
                .get("bifrost_oracle_local_bytes{kind=\"memory_used\"}")
                .copied()
                .unwrap_or_default()
        };
        let roles = crate::resources::BifrostRuntimeResources::composed_for_test(
            512 * 1024 * 1024,
            8 * 1024 * 1024 * 1024,
            [crate::resources::BifrostRole::Oracle],
        );
        let oracle = roles.oracle().expect("Oracle capability");
        let admitted = oracle
            .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                QueryClass::Interactive,
                8,
            ))
            .expect("one interactive query is admitted");

        let pool = Arc::clone(admitted.execution().memory_pool());
        let consumer = datafusion::execution::memory_pool::MemoryConsumer::new("metrics-governed")
            .register(&pool);
        consumer
            .try_grow(admitted.execution().granted_memory_bytes())
            .expect("the first query's full grant is fundable");

        // A second query fills the remaining governed root exactly, so the
        // third query's growth is refused by the pod root rather than by
        // its own ceiling. That is the counter an operator alerts on.
        let filler = oracle
            .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                QueryClass::Interactive,
                8,
            ))
            .expect("a second query is admitted beneath the slot ledger");
        let filler_pool = Arc::clone(filler.execution().memory_pool());
        let filler_consumer =
            datafusion::execution::memory_pool::MemoryConsumer::new("metrics-filler")
                .register(&filler_pool);
        filler_consumer
            .try_grow(filler.execution().granted_memory_bytes())
            .expect("the second query's full grant is still fundable");

        let refused = oracle
            .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                QueryClass::Interactive,
                8,
            ))
            .expect("a third query is admitted beneath the slot ledger");
        let refused_pool = Arc::clone(refused.execution().memory_pool());
        let refused_consumer =
            datafusion::execution::memory_pool::MemoryConsumer::new("metrics-refusal")
                .register(&refused_pool);
        assert!(
            refused_consumer.try_grow(1).is_err(),
            "growth beyond the governed root must be refused"
        );
        drop(refused_consumer);
        drop(refused);
        drop(filler_consumer);
        drop(filler);

        // The first query has already governed its whole grant, so the path
        // DataFusion does not let fail charges the excess as infallible bytes,
        // which `memory_used` still counts.
        let before_infallible = memory_used();
        consumer.grow(admitted.execution().granted_memory_bytes());
        let after_infallible = memory_used();

        // One real Analytical cut is what records the selected-worker count.
        let now = Utc::now();
        let leader = NodeId::new(uuid::Uuid::from_u128(1));
        let analytical = ClusterSnapshot::observed(
            (1..=3u64)
                .map(|node| {
                    let mut role =
                        participant_cut::tests::lease(u128::from(node), ClusterRole::Oracle, node);
                    if let ClusterCapabilities::OracleV1(capabilities) = &mut role.capabilities {
                        capabilities.max_workers_per_query = 2;
                    }
                    role
                })
                .collect(),
            now,
        );
        OracleQueryAttemptCut::try_from_snapshot(
            &analytical,
            QueryId::new(uuid::Uuid::from_u128(7)),
            leader,
            QueryClass::Analytical,
            now + chrono::Duration::seconds(5),
            now,
            Duration::from_secs(15),
        )
        .expect("the fixture freezes one analytical cut");

        drop(consumer);
        drop(admitted);
        (before_infallible, after_infallible)
    }

    /// Oracle capacity metrics describe this pod only, with closed labels.
    ///
    /// A real admitted query is what publishes them, so this drives one through
    /// the shared root and asserts exactly the four local memory and slot
    /// series the emitter owns appear — and that no series claims a
    /// cluster-wide quota or a delegated, leased, renewed, or overdrawn
    /// allocation.
    ///
    /// The three signals an operator diagnosing saturation actually needs are
    /// driven rather than assumed: a governed refusal, `memory_used` rising
    /// through the infallible path, and the selected-worker count of a real
    /// Analytical cut. A registered-but-never-exercised series would look
    /// identical to one that can no longer be produced.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot admit a query or a series is missing,
    /// unbounded, or forbidden.
    #[test]
    fn oracle_metrics_describe_only_local_capacity() {
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        let (before_infallible, after_infallible) =
            metrics::with_local_recorder(&recorder, || drive_local_capacity_series(&recorder));
        let snapshot = recorder.snapshot();
        let expected = std::collections::BTreeSet::from([
            "bifrost_oracle_local_bytes{kind=\"memory_limit\"}",
            "bifrost_oracle_local_bytes{kind=\"memory_used\"}",
            "bifrost_oracle_local_slot_units{kind=\"limit\"}",
            "bifrost_oracle_local_slot_units{kind=\"used\"}",
        ]);
        let exported: std::collections::BTreeSet<&str> = snapshot
            .gauges
            .keys()
            .map(String::as_str)
            .filter(|series| {
                series.starts_with("bifrost_oracle_local_bytes{")
                    || series.starts_with("bifrost_oracle_local_slot_units{")
            })
            .collect();
        assert_eq!(exported, expected, "exactly four local capacity series");
        assert!(
            snapshot.counters.keys().any(|series| {
                series.starts_with("bifrost_resource_acquisitions_total{")
                    && series.contains("role=\"oracle\"")
                    && series.contains("result=\"refused\"")
            }),
            "a governed memory refusal must be counted: {snapshot:?}"
        );
        assert!(
            after_infallible > before_infallible,
            "infallible growth must raise memory_used: {before_infallible} -> {after_infallible}"
        );
        let workers = snapshot
            .histograms
            .get("bifrost_oracle_selected_workers")
            .expect("an Analytical cut records its selected-worker count");
        assert_eq!(
            (workers.count, workers.max),
            (1, 2),
            "the cut selects exactly its two remote workers: {snapshot:?}"
        );
        // The released query returns every local unit it charged, so a stale
        // gauge would be indistinguishable from a leaked one.
        assert_eq!(
            snapshot
                .gauges
                .get("bifrost_oracle_local_slot_units{kind=\"used\"}"),
            Some(&0.0)
        );
        assert_eq!(
            snapshot
                .gauges
                .get("bifrost_oracle_local_bytes{kind=\"memory_used\"}"),
            Some(&0.0)
        );
        let families = snapshot
            .gauges
            .keys()
            .chain(snapshot.counters.keys())
            .chain(snapshot.histograms.keys());
        for series in families {
            for forbidden in ["delegated", "_lease", "renewal", "overdraft", "quota"] {
                assert!(
                    !series.contains(forbidden),
                    "series {series} names the removed {forbidden} model"
                );
            }
            // Bounded cardinality: the only labels this owner emits come from
            // closed domains, so no series may carry an identity value.
            for identity in ["tenant=", "query=", "node=", "table=", "path="] {
                assert!(
                    !series.contains(identity),
                    "series {series} carries the unbounded label {identity}"
                );
            }
        }
    }

    /// Oracle construction publishes every closed idle query, slot, and
    /// Analytical in-flight gauge series.
    ///
    /// The Analytical attempt and exchange gauges are registered at zero by the
    /// same owner, so a scrape taken before any distributed work exists still
    /// carries the series a terminal-cleanup alert compares against.
    #[test]
    fn oracle_telemetry_registers_closed_idle_gauges() {
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        OracleTelemetry::register();
        let expected = [
            "oracle_queries_active{class=\"interactive\"}",
            "oracle_queries_active{class=\"analytical\"}",
            "oracle_queries_queued{class=\"interactive\"}",
            "oracle_queries_queued{class=\"analytical\"}",
            "bifrost_oracle_analytical_attempts_active",
        ];
        let initial = recorder.snapshot();
        assert_eq!(initial.gauges.len(), expected.len());
        for series in expected {
            assert_eq!(initial.gauges.get(series), Some(&0.0), "{series}");
        }

        {
            for query_class in [QueryClass::Interactive, QueryClass::Analytical] {
                drop(OracleTelemetry::start_query(query_class));
            }
        }

        let snapshot = recorder.snapshot();
        assert_eq!(
            snapshot
                .gauges
                .keys()
                .filter(|series| {
                    series.starts_with("oracle_queries_active{")
                        || series.starts_with("oracle_queries_queued{")
                })
                .count(),
            4
        );
        for series in expected {
            assert_eq!(snapshot.gauges.get(series), Some(&0.0), "{series}");
        }
    }

    /// The active gauge counts admitted work only.
    ///
    /// A query that is classified but never admitted leaves
    /// `oracle_queries_active` untouched; an admitted query raises it once,
    /// however often admission is reported, and its drop returns it to zero.
    ///
    /// # Panics
    ///
    /// Panics when a pre-admission query is counted as active or an admitted
    /// query does not settle the gauge.
    #[test]
    fn oracle_active_gauge_counts_only_admitted_queries() {
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let active = "oracle_queries_active{class=\"interactive\"}";
        let waiting = OracleTelemetry::start_query(QueryClass::Interactive);
        assert_eq!(recorder.snapshot().gauges.get(active), None);
        drop(waiting);
        assert_eq!(recorder.snapshot().gauges.get(active), None);

        let mut admitted = OracleTelemetry::start_query(QueryClass::Interactive);
        admitted.admitted();
        admitted.admitted();
        assert_eq!(recorder.snapshot().gauges.get(active), Some(&1.0));
        drop(admitted);
        assert_eq!(recorder.snapshot().gauges.get(active), Some(&0.0));
    }

    /// Stream payload counters retain exact rows and Arrow IPC bytes for every
    /// closed lifecycle outcome, including cancellation and client drop.
    #[test]
    fn oracle_stream_payload_metrics_close_each_outcome() {
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        metrics::with_local_recorder(&recorder, || {
            for outcome in ["success", "failed"] {
                let mut query = OracleTelemetry::start_query(QueryClass::Analytical);
                query.start_stream();
                query.record_payload(0, 7);
                query.record_payload(3, 11);
                query.finish(outcome);
            }

            let mut cancelled = OracleTelemetry::start_query(QueryClass::Analytical);
            cancelled.start_stream();
            cancelled.record_payload(3, 18);
            cancelled
                .cancellation_marker()
                .store(true, Ordering::Release);
            drop(cancelled);

            let mut dropped = OracleTelemetry::start_query(QueryClass::Analytical);
            dropped.start_stream();
            dropped.record_payload(3, 18);
            drop(dropped);
        });

        let snapshot = recorder.snapshot();
        let rows = snapshot
            .counters
            .iter()
            .find(|(series, _)| series.as_str() == "oracle_query_rows_total{class=\"analytical\"}")
            .map(|(_, value)| *value)
            .unwrap_or_default();
        let bytes = snapshot
            .counters
            .iter()
            .find(|(series, _)| {
                series.as_str() == "oracle_query_bytes_returned_total{class=\"analytical\"}"
            })
            .map(|(_, value)| *value)
            .unwrap_or_default();
        assert_eq!(rows, 12);
        assert_eq!(bytes, 72);
    }

    /// Proves that `scoped_permission_digest`'s direct SHA-256 fast path
    /// produces byte-identical digests to the canonical `serde_json` +
    /// whitespace-normalized reference across empty, single-table, multi-table,
    /// schema, and alternate-permission inputs.
    ///
    /// # Panics
    ///
    /// Panics if any digest differs by even one byte from the `serde_json`
    /// reference implementation.
    #[test]
    fn scoped_permission_digest_matches_serde_json_reference() {
        let reference = |permission: &Permission, scopes: &[PermissionScope]| -> QueryAuditDigest {
            let mut rendered = scopes
                .iter()
                .map(|scope| serde_json::to_string(scope).expect("scope json"))
                .collect::<Vec<_>>();
            rendered.sort_unstable();
            let permission_json = serde_json::to_string(permission).expect("permission json");
            audit_digest(&format!("{permission_json}\n{}", rendered.join("\n")))
                .expect("reference digest")
        };

        let table_a = PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
            catalog: "bifrost".to_owned(),
            schema: "events".to_owned(),
            table_uid: uuid::Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0001),
        }));
        let table_b = PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
            catalog: "bifrost".to_owned(),
            schema: "gateway".to_owned(),
            table_uid: uuid::Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0002),
        }));
        let schema_scope = PermissionScope::Bifrost(BifrostPermissionScope::Schema(
            wyrd_runtime::BifrostSchemaScope {
                catalog: "bifrost".to_owned(),
                schema: "logs".to_owned(),
            },
        ));
        let escaped_table =
            PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
                catalog: "bi\"frost".to_owned(),
                schema: "with space".to_owned(),
                table_uid: uuid::Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0003),
            }));

        let read = Permission::bifrost_query_read();
        let payload = Permission::gateway_payload_read();
        let cases: Vec<(&Permission, Vec<PermissionScope>)> = vec![
            (&read, vec![]),
            (&read, vec![table_a.clone()]),
            (&read, vec![table_b.clone(), table_a.clone()]),
            (&read, vec![schema_scope]),
            (&read, vec![escaped_table]),
            (&payload, vec![table_a]),
        ];

        for (permission, scopes) in cases {
            let actual =
                scoped_permission_digest(permission, &scopes).expect("scoped permission digest");
            let expected = reference(permission, &scopes);
            assert_eq!(
                actual, expected,
                "digest mismatch for permission={permission:?} scopes={scopes:?}"
            );
        }
    }
}
