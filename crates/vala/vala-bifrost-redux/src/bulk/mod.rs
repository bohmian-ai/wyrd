//! Atomic parallel bulk load capability for Bifrost.
//!
//! [`BulkIngest`] owns the synchronous single-pass bulk-load pipeline:
//! incremental Arrow IPC decoding with TCP backpressure, Gate-equivalent RBAC
//! and reserved-table authorization with non-blocking audit staging,
//! single-writer-per-partition `BifrostVortexWriter` streaming directly to
//! object storage, atomic Iceberg `fast_append` commits with `wyrd.bulk_op_id`
//! idempotency reconciliation, and immediate `NOTIFY bifrost_cut` invalidation.

pub(crate) mod cluster_sort;
pub mod commit;
pub mod ipc;
pub(crate) mod sealer;
pub mod writer;

use std::fmt::Display;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use datafusion::execution::memory_pool::MemoryPool;
use futures_util::Stream;
use thiserror::Error;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::BulkLoadReceipt;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::TableVersion;

use crate::catalog::{BifrostCatalog, TableDefinition, TableRef, TenantTableBinding};
use crate::gate::{AuthContext, GateAudit, IngestError, authorize_write_with_audit};

use self::commit::{
    BifrostAtomicCommitCatalog, BulkCommitParams, CommitOutcome, announce_bulk_cut_change,
    commit_bulk_load, find_committed_bulk_op,
};
use self::ipc::stream_ipc_to_channel;
use self::writer::{
    BulkWriteOutput, BulkWriterParams, cleanup_uncommitted_objects, resolve_target_file_size_bytes,
    roll_target_bytes, run_bulk_writer, validate_bulk_table_policy,
};

/// Default process-wide concurrent bulk-load permit count.
pub const DEFAULT_MAX_CONCURRENT_LOADS: usize = 4;
/// Default idle-read timeout waiting for the next Arrow IPC stream chunk.
pub const DEFAULT_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Default hard cap on one buffered Arrow IPC wire message (`64 MiB`).
pub const DEFAULT_MAX_WIRE_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Default hard cap on one decoded Arrow IPC `RecordBatch` (`128 MiB`).
pub const DEFAULT_MAX_DECODED_FRAME_BYTES: usize = 128 * 1024 * 1024;
/// Default bounded async-to-sync batch channel capacity.
pub const DEFAULT_CHANNEL_CAPACITY: usize = 8;
/// Default cap on simultaneously open physical partition writers per load.
pub const DEFAULT_MAX_OPEN_PARTITIONS: usize = 64;
/// Default maximum definite CAS conflict retries per bulk load.
pub const DEFAULT_COMMIT_MAX_RETRIES: usize = 3;
/// Default timeout for each individual Iceberg `commit_once` attempt.
pub const DEFAULT_COMMIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Fixed maximum publication lifetime for one admitted bulk load (`12 hours`,
/// OC-1). Must stay strictly shorter than the bulk orphan cleanup grace floor
/// (`24 hours`).
pub const DEFAULT_BULK_PUBLICATION_LIFETIME: Duration = Duration::from_hours(12);

/// Bounds and timeouts governing [`BulkIngest`].
#[derive(Debug, Clone)]
pub struct BulkIngestConfig {
    /// Maximum number of concurrent bulk loads admitted in this process.
    pub max_concurrent_loads: usize,
    /// Per-chunk idle-read timeout waiting for the next stream chunk.
    pub idle_read_timeout: Duration,
    /// Hard cap on wire bytes buffered for a single IPC message.
    pub max_wire_message_bytes: usize,
    /// Hard cap on decoded memory bytes for a single `RecordBatch`.
    pub max_decoded_frame_bytes: usize,
    /// Bounded async-to-sync channel depth carrying `(RecordBatch, MemoryReservation)`.
    pub channel_capacity: usize,
    /// Maximum number of simultaneously open physical partition writers per load.
    pub max_open_partitions: usize,
    /// Maximum number of definite CAS conflict retries without rewriting files.
    pub commit_max_retries: usize,
    /// Timeout applied to each individual Iceberg `commit_once` call.
    pub commit_timeout: Duration,
    /// Optional explicit effective CPU budget from
    /// [`crate::resources::BifrostRuntimeResources`] scaling bulk Vortex
    /// sealers and background spill workers. When `None`, resolves from
    /// `WYRD_BIFROST_EFFECTIVE_CPU` (clamped to detected host parallelism) or
    /// host parallelism.
    pub effective_cpu: Option<usize>,
}

impl Default for BulkIngestConfig {
    fn default() -> Self {
        Self {
            max_concurrent_loads: DEFAULT_MAX_CONCURRENT_LOADS,
            idle_read_timeout: DEFAULT_IDLE_READ_TIMEOUT,
            max_wire_message_bytes: DEFAULT_MAX_WIRE_MESSAGE_BYTES,
            max_decoded_frame_bytes: DEFAULT_MAX_DECODED_FRAME_BYTES,
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
            max_open_partitions: DEFAULT_MAX_OPEN_PARTITIONS,
            commit_max_retries: DEFAULT_COMMIT_MAX_RETRIES,
            commit_timeout: DEFAULT_COMMIT_TIMEOUT,
            effective_cpu: None,
        }
    }
}

/// Resolves the effective CPU budget for [`BulkIngest`] from an explicit
/// override, `WYRD_BIFROST_EFFECTIVE_CPU` (never exceeding detected host
/// parallelism, matching [`crate::resources::BifrostRuntimeResources`]), or
/// detected host parallelism.
#[must_use]
fn resolve_bulk_effective_cpu(explicit: Option<usize>) -> usize {
    let observed = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let configured = explicit.or_else(|| {
        std::env::var("WYRD_BIFROST_EFFECTIVE_CPU")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
    });
    match configured {
        Some(limit) => limit.min(observed).max(1),
        None => observed.max(1),
    }
}

/// Authenticated metadata for one synchronous bulk-load invocation.
#[derive(Debug, Clone)]
pub struct BulkLoadRequest {
    /// Verified caller identity; tenant ownership is bound strictly from `auth.tenant`.
    pub auth: AuthContext,
    /// Destination logical Bifrost table.
    pub table: TableRef,
    /// Caller-supplied idempotency key embedded in object paths and snapshot summary.
    pub bulk_op_id: Uuid,
    /// Optional expected table definition version; rejected with HTTP 409 when stale.
    pub expected_table_version: Option<TableVersion>,
}

/// Typed failures raised by [`BulkIngest`].
#[derive(Debug, Error)]
pub enum BulkIngestError {
    /// The caller lacks `bifrost:record:write` on the target table.
    #[error("principal lacks bifrost_record:write: {detail}")]
    RbacDenied {
        /// Human-readable denial detail.
        detail: String,
    },
    /// The target table is a reserved or system table.
    #[error("write to reserved built-in table denied: {table}")]
    ReservedBuiltinWriteDenied {
        /// Canonical `<namespace>.<name>` of the refused table.
        table: String,
    },
    /// The target table does not exist for the authenticated tenant.
    #[error("bifrost table not found: {table}")]
    TableNotFound {
        /// Canonical `<namespace>.<name>` of the missing table.
        table: String,
    },
    /// The table definition version changed before or during the bulk load.
    #[error("table version conflict for table {table}: current version is {table_version}")]
    TableVersionConflict {
        /// Canonical `<namespace>.<name>` of the target table.
        table: String,
        /// Current committed table version.
        table_version: TableVersion,
    },
    /// The Arrow IPC stream is malformed, truncated, empty, or contains invalid data.
    #[error("invalid bulk load stream: {detail}")]
    InvalidStream {
        /// Human-readable stream or validation detail.
        detail: String,
    },
    /// The caller supplied a reserved `wyrd_*` or server-managed column.
    #[error("reserved system column supplied in bulk load: {column}")]
    ReservedColumn {
        /// Reserved column name supplied by the caller.
        column: String,
    },
    /// A batch schema does not match the registered table schema.
    #[error("schema mismatch for table {table}")]
    SchemaMismatch {
        /// Canonical `<namespace>.<name>` of the target table.
        table: String,
    },
    /// A wire message or decoded IPC batch exceeded its configured byte cap.
    #[error("bulk load payload too large ({bytes} > {limit} bytes)")]
    PayloadTooLarge {
        /// Measured byte count.
        bytes: usize,
        /// Configured byte cap.
        limit: usize,
    },
    /// The target table declares a physical policy unsupported by bulk load.
    #[error("bulk load unsupported policy for table {table}: {detail}")]
    UnsupportedPolicy {
        /// Canonical `<namespace>.<name>` of the target table.
        table: String,
        /// Human-readable explanation of the unsupported policy.
        detail: String,
    },
    /// A schema-valid batch violated a catalogued table contract (e.g. Variant).
    #[error("bulk load contract violation: {0}")]
    ContractViolation(BifrostError),
    /// The stream timed out waiting for the next Arrow IPC chunk.
    #[error("bulk load stream timed out: {detail}")]
    Timeout {
        /// Human-readable timeout detail.
        detail: String,
    },
    /// Concurrency permits, open partition cap, memory pool, or CAS retries
    /// were exhausted.
    #[error("bulk load capacity exceeded: {detail}")]
    CapacityExceeded {
        /// Human-readable capacity detail.
        detail: String,
    },
    /// The Iceberg commit ended with an ambiguous outcome and could not be
    /// proven committed or uncommitted; objects were left intact.
    #[error("bulk load commit outcome indeterminate for operation {bulk_op_id}: {detail}")]
    CommitIndeterminate {
        /// Caller-supplied `bulk_op_id`.
        bulk_op_id: Uuid,
        /// Human-readable failure detail.
        detail: String,
    },
    /// The server is shutting down and refused or aborted this bulk load.
    #[error("bulk load refused: server is shutting down")]
    ShuttingDown,
    /// Unexpected internal error during bulk load.
    #[error("bulk load internal error: {detail}")]
    Internal {
        /// Human-readable internal detail.
        detail: String,
    },
}

impl BulkIngestError {
    /// Projects this error onto the public [`BifrostError`] catalog.
    #[must_use]
    pub fn into_public(self) -> BifrostError {
        match self {
            Self::RbacDenied { detail } => BifrostError::IngestAuthentication { message: detail },
            Self::ReservedBuiltinWriteDenied { table } => {
                BifrostError::ReservedBuiltinWriteDenied { table }
            }
            Self::TableNotFound { table } => BifrostError::TableNotFound { table },
            Self::TableVersionConflict {
                table,
                table_version,
            } => BifrostError::TableVersionConflict {
                table,
                table_version,
            },
            Self::InvalidStream { detail } => BifrostError::BulkLoadInvalidStream { detail },
            Self::ReservedColumn { column } => BifrostError::ReservedColumn { column },
            Self::SchemaMismatch { table } => BifrostError::FingerprintMismatch { table },
            Self::PayloadTooLarge { bytes, limit } => {
                BifrostError::PayloadTooLarge { bytes, limit }
            }
            Self::UnsupportedPolicy { table, detail } => {
                BifrostError::BulkLoadUnsupportedPolicy { table, detail }
            }
            Self::ContractViolation(error) => error,
            Self::Timeout { detail } => BifrostError::BulkLoadTimeout { detail },
            Self::CapacityExceeded { detail } => BifrostError::BulkLoadCapacityExceeded { detail },
            Self::CommitIndeterminate { bulk_op_id, detail } => {
                BifrostError::BulkLoadCommitIndeterminate {
                    bulk_op_id: bulk_op_id.to_string(),
                    detail,
                }
            }
            Self::ShuttingDown => BifrostError::WriterUnavailable {
                table: "bulk-load".to_owned(),
            },
            Self::Internal { detail } => BifrostError::Internal { detail },
        }
    }

    /// Projects this error onto the top-level [`WyrdError`] catalog, preserving
    /// `WYRD_AUTH_403_PERMISSION_DENIED_RBAC` for RBAC denials just like Gate.
    #[must_use]
    pub fn into_wyrd_error(self) -> WyrdError {
        match self {
            Self::RbacDenied { detail } => WyrdError::PermissionDeniedRbac {
                message: detail,
                details: serde_json::Value::Null,
            },
            other => other.into_public().into(),
        }
    }

    /// Maps a Gate [`IngestError`] from shared authorization checks into
    /// [`BulkIngestError`].
    fn from_ingest(error: IngestError) -> Self {
        match error {
            IngestError::RbacDenied { detail } => Self::RbacDenied { detail },
            IngestError::ReservedBuiltinWriteDenied { table } => {
                Self::ReservedBuiltinWriteDenied { table }
            }
            IngestError::TableNotFound { table } => Self::TableNotFound { table },
            IngestError::Internal(detail) => Self::Internal { detail },
            other => Self::Internal {
                detail: other.to_string(),
            },
        }
    }
}

/// RAII guard tracking one active in-flight bulk load for graceful shutdown.
struct ActiveLoadGuard {
    /// Process-wide count of active bulk loads.
    active: Arc<AtomicUsize>,
    /// Notified when `active` transitions to zero.
    drained: Arc<Notify>,
}

impl ActiveLoadGuard {
    /// Increments `active` and returns a guard that decrements it on drop.
    fn acquire(active: Arc<AtomicUsize>, drained: Arc<Notify>) -> Self {
        active.fetch_add(1, Ordering::AcqRel);
        Self { active, drained }
    }
}

impl Drop for ActiveLoadGuard {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.drained.notify_waiters();
        }
    }
}

/// RAII guard that cancels the writer task, waits for it to exit, deletes all
/// tracked uncommitted objects, and only then releases the concurrency permit
/// and active-load counter if the `ingest_stream` future is dropped early (for
/// example on HTTP client disconnect).
struct DisconnectCleanupGuard {
    /// Per-request cancellation token shared with the writer task.
    cancel: CancellationToken,
    /// Blocking writer task handle awaited before draining keys on disconnect.
    writer_handle: Option<tokio::task::JoinHandle<Result<BulkWriteOutput, BulkIngestError>>>,
    /// Concurrency permit retained until the writer exits and cleanup finishes.
    permit: Option<OwnedSemaphorePermit>,
    /// Active-load counter guard retained until the writer exits and cleanup
    /// finishes so `shutdown()` cannot observe zero active loads prematurely.
    active_guard: Option<ActiveLoadGuard>,
    /// Shared list of uploaded object keys for this invocation.
    uploaded_keys: Arc<Mutex<Vec<String>>>,
    /// Object store used to delete uncommitted keys.
    objects: Arc<dyn object_store::ObjectStore>,
    /// Runtime handle for spawning async cleanup on drop.
    runtime: tokio::runtime::Handle,
    /// Disarmed once the writer has exited and the load reaches a terminal
    /// state that owns cleanup or committed the objects.
    armed: bool,
}

impl DisconnectCleanupGuard {
    /// Awaits the blocking writer task in place so a cancellation/drop mid-await
    /// still transfers the `JoinHandle` to the disconnect cleanup task.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::Internal`] if the blocking writer panicked or
    /// was already awaited, or propagates the writer's [`BulkIngestError`].
    async fn await_writer(&mut self) -> Result<BulkWriteOutput, BulkIngestError> {
        let Some(handle) = self.writer_handle.as_mut() else {
            return Err(BulkIngestError::Internal {
                detail: "bulk load writer handle was already awaited".to_owned(),
            });
        };
        let joined = handle.await;
        self.writer_handle = None;
        joined.map_err(|error| BulkIngestError::Internal {
            detail: format!("bulk load writer task panicked: {error}"),
        })?
    }

    /// Disarms the drop guard so it will not cancel or delete objects.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DisconnectCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.cancel.cancel();
        let writer_handle = self.writer_handle.take();
        let permit = self.permit.take();
        let active_guard = self.active_guard.take();
        let uploaded_keys = Arc::clone(&self.uploaded_keys);
        let objects = Arc::clone(&self.objects);
        self.runtime.spawn(async move {
            // Wait for the blocking writer to exit completely before draining
            // `uploaded_keys` so a finishing upload cannot register a key after
            // cleanup runs.
            if let Some(handle) = writer_handle {
                let _ = handle.await;
            }
            let keys = take_uploaded_keys(&uploaded_keys);
            if !keys.is_empty() {
                cleanup_uncommitted_objects(objects, keys).await;
            }
            // Release concurrency permit and active-load counter only after
            // the blocking writer has exited and uncommitted objects are removed.
            drop(permit);
            drop(active_guard);
        });
    }
}

/// Test-only hook wrapping the Iceberg [`iceberg::Catalog`] passed to
/// `commit_bulk_load` for deterministic fault injection.
#[cfg(feature = "test-support")]
pub type BulkCommitFaultHook =
    Arc<dyn Fn(Arc<dyn iceberg::Catalog>) -> Arc<dyn iceberg::Catalog> + Send + Sync>;

/// Process-wide Bifrost bulk-load capability.
///
/// Shares the process [`BifrostCatalog`], [`MemoryPool`], and [`GateAudit`]
/// sink, enforces a process-wide concurrency semaphore, and supports graceful
/// shutdown draining or aborting in-flight loads.
#[derive(Clone)]
pub struct BulkIngest {
    /// Iceberg catalog, `PostgreSQL` pool, and object storage authority.
    catalog: Arc<BifrostCatalog>,
    /// Shared `DataFusion` memory pool governing IPC buffers, batches, and sinks.
    memory_pool: Arc<dyn MemoryPool>,
    /// Non-blocking write-decision audit sink shared with Gate.
    audit: Arc<dyn GateAudit>,
    /// Immutable bounds and timeouts.
    config: BulkIngestConfig,
    /// Effective CPU budget governing concurrent Vortex sealers and background
    /// spill workers.
    effective_cpu: usize,
    /// Process-wide concurrency permit semaphore.
    permits: Arc<Semaphore>,
    /// Process-wide shutdown cancellation token.
    shutdown: CancellationToken,
    /// Count of currently active in-flight bulk loads.
    active_loads: Arc<AtomicUsize>,
    /// Notification fired whenever `active_loads` reaches zero.
    drained: Arc<Notify>,
    /// Optional test-only hook wrapping the commit catalog.
    #[cfg(feature = "test-support")]
    commit_fault_hook: Arc<Mutex<Option<BulkCommitFaultHook>>>,
    /// Optional test-only override for [`DEFAULT_BULK_PUBLICATION_LIFETIME`]
    /// so tests can prove expiry without sleeping 12 hours.
    #[cfg(feature = "test-support")]
    publication_lifetime_override: Arc<Mutex<Option<Duration>>>,
}

impl BulkIngest {
    /// Constructs a new [`BulkIngest`] capability over `catalog`,
    /// `memory_pool`, and `audit`.
    #[must_use]
    pub fn new(
        catalog: Arc<BifrostCatalog>,
        memory_pool: Arc<dyn MemoryPool>,
        audit: Arc<dyn GateAudit>,
        config: BulkIngestConfig,
    ) -> Self {
        let permits = Arc::new(Semaphore::new(config.max_concurrent_loads.max(1)));
        let effective_cpu = resolve_bulk_effective_cpu(config.effective_cpu);
        Self {
            catalog,
            memory_pool,
            audit,
            config,
            effective_cpu,
            permits,
            shutdown: CancellationToken::new(),
            active_loads: Arc::new(AtomicUsize::new(0)),
            drained: Arc::new(Notify::new()),
            #[cfg(feature = "test-support")]
            commit_fault_hook: Arc::new(Mutex::new(None)),
            #[cfg(feature = "test-support")]
            publication_lifetime_override: Arc::new(Mutex::new(None)),
        }
    }

    /// Binds this [`BulkIngest`] capability's CPU concurrency budget to the
    /// checked [`crate::resources::BifrostRuntimeResources`] resource plan.
    #[must_use]
    pub fn with_runtime_resources(
        mut self,
        resources: &crate::resources::BifrostRuntimeResources,
    ) -> Self {
        self.effective_cpu = resources.plan().effective_cpu.max(1);
        self
    }

    /// Overrides this [`BulkIngest`] capability's effective CPU budget.
    #[must_use]
    pub fn with_effective_cpu(mut self, effective_cpu: usize) -> Self {
        self.effective_cpu = effective_cpu.max(1);
        self
    }

    /// Overrides the admitted bulk publication lifetime in tests so expiry
    /// enforcement can be exercised without sleeping 12 hours.
    #[cfg(feature = "test-support")]
    pub fn set_publication_lifetime_for_test(&self, lifetime: Option<Duration>) {
        if let Ok(mut guard) = self.publication_lifetime_override.lock() {
            *guard = lifetime;
        }
    }

    /// Installs or clears a test-only commit catalog wrapper hook for
    /// deterministic fault injection during [`Self::ingest_stream`].
    #[cfg(feature = "test-support")]
    pub fn set_commit_fault_for_test(&self, hook: Option<BulkCommitFaultHook>) {
        if let Ok(mut guard) = self.commit_fault_hook.lock() {
            *guard = hook;
        }
    }

    /// Borrows this capability's immutable configuration.
    #[must_use]
    pub const fn config(&self) -> &BulkIngestConfig {
        &self.config
    }

    /// Returns the number of bulk loads currently in flight.
    #[must_use]
    pub fn active_loads(&self) -> usize {
        self.active_loads.load(Ordering::Acquire)
    }

    /// Stops admitting new bulk loads and cancels all in-flight loads.
    pub fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Initiates shutdown and waits up to `deadline` for all in-flight bulk
    /// loads to finish draining or aborting cleanly.
    ///
    /// Returns `true` if all in-flight loads finished within `deadline`, or
    /// `false` if the deadline expired while loads were still unwinding.
    pub async fn shutdown(&self, deadline: Duration) -> bool {
        self.begin_shutdown();
        if self.active_loads.load(Ordering::Acquire) == 0 {
            return true;
        }
        let wait = async {
            loop {
                let notified = self.drained.notified();
                if self.active_loads.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(deadline, wait).await.is_ok()
    }

    /// Executes one synchronous streaming bulk load from an async Arrow IPC
    /// byte stream to an atomic Iceberg snapshot commit.
    ///
    /// # Errors
    ///
    /// Returns a typed [`BulkIngestError`] covering authorization, reserved
    /// tables, missing tables, stale `expected_table_version`, unsupported
    /// table policies, malformed/oversized/timed-out IPC streams, capacity
    /// limits, shutdown, or indeterminate commit outcomes.
    #[tracing::instrument(
        skip(self, body, request),
        fields(
            tenant = %request.auth.tenant,
            table = %request.table.fqn(),
            bulk_op_id = %request.bulk_op_id,
        )
    )]
    pub async fn ingest_stream<S, E>(
        &self,
        request: BulkLoadRequest,
        body: S,
    ) -> Result<BulkLoadReceipt, BulkIngestError>
    where
        S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
        E: Display + Send + 'static,
    {
        if self.shutdown.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }

        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            BulkIngestError::CapacityExceeded {
                detail: format!(
                    "process-wide bulk load concurrency limit ({}) reached",
                    self.config.max_concurrent_loads
                ),
            }
        })?;
        let active_guard =
            ActiveLoadGuard::acquire(Arc::clone(&self.active_loads), Arc::clone(&self.drained));

        let tenant = request.auth.tenant;
        let table_fqn = request.table.fqn();

        // Reuse Gate's exact RBAC + reserved/system-table + nonblocking audit path.
        authorize_write_with_audit(
            self.audit.as_ref(),
            &request.auth,
            &request.table,
            || async {
                self.catalog
                    .table_uid(&request.table, tenant)
                    .await
                    .map_err(|error| match error {
                        crate::catalog::BifrostCatalogError::TableNotFound(_) => {
                            IngestError::TableNotFound {
                                table: table_fqn.clone(),
                            }
                        }
                        other => IngestError::Internal(format!(
                            "resolve table UID for bulk load on {table_fqn}: {other}"
                        )),
                    })
            },
        )
        .await
        .map_err(BulkIngestError::from_ingest)?;

        let binding =
            TenantTableBinding::resolve((tenant, request.table.clone())).map_err(|error| {
                BulkIngestError::Internal {
                    detail: format!("resolve tenant binding for {table_fqn}: {error}"),
                }
            })?;

        let iceberg_catalog = self.catalog.iceberg_catalog();
        let table = iceberg_catalog
            .load_table(&binding.table_ident())
            .await
            .map_err(|error| {
                if error.kind() == iceberg::ErrorKind::TableNotFound {
                    BulkIngestError::TableNotFound {
                        table: table_fqn.clone(),
                    }
                } else {
                    BulkIngestError::Internal {
                        detail: format!("load Iceberg table {table_fqn}: {error}"),
                    }
                }
            })?;

        // Admission replay check: if this `bulk_op_id` already committed,
        // ensure Oracle's CutCache has observed the committed snapshot and
        // return the existing receipt immediately without reading or writing.
        if let Some(existing) = find_committed_bulk_op(&table, request.bulk_op_id) {
            announce_bulk_cut_change(&self.catalog, tenant, &binding).await;
            return Ok(existing);
        }

        let definition = Arc::new(
            TableDefinition::of_metadata(&table_fqn, table.metadata()).map_err(|error| {
                BulkIngestError::Internal {
                    detail: format!("rebuild table definition for {table_fqn}: {error}"),
                }
            })?,
        );

        if let Some(expected) = request.expected_table_version
            && expected != definition.table_version
        {
            return Err(BulkIngestError::TableVersionConflict {
                table: table_fqn,
                table_version: definition.table_version,
            });
        }

        validate_bulk_table_policy(&table_fqn, &definition)?;

        let target_file_size = resolve_target_file_size_bytes(
            table.metadata(),
            self.catalog.default_target_file_size_bytes(),
        );
        let roll_target = roll_target_bytes(target_file_size);

        // Anchor `wyrd_ingested_at` and derive the fixed 12-hour publication
        // deadline once from control-plane PostgreSQL (OC-1, OC-2).
        let publication_lifetime = {
            #[cfg(feature = "test-support")]
            {
                self.publication_lifetime_override
                    .lock()
                    .ok()
                    .and_then(|guard| *guard)
                    .unwrap_or(DEFAULT_BULK_PUBLICATION_LIFETIME)
            }
            #[cfg(not(feature = "test-support"))]
            {
                DEFAULT_BULK_PUBLICATION_LIFETIME
            }
        };
        let (receipt_micros, publication_deadline) = {
            let mut conn = self
                .catalog
                .postgres()
                .tenant_conn(tenant)
                .await
                .map_err(|error| BulkIngestError::Internal {
                    detail: format!("acquire tenant PostgreSQL connection: {error}"),
                })?;
            let (admitted_at, deadline) = vala_sql::queries::olap_catalog::bulk_admission_window(
                &mut conn,
                publication_lifetime,
            )
            .await
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("read PostgreSQL bulk_admission_window: {error}"),
            })?;
            conn.commit()
                .await
                .map_err(|error| BulkIngestError::Internal {
                    detail: format!("commit bulk_admission_window transaction: {error}"),
                })?;
            (admitted_at.timestamp_micros(), deadline)
        };
        let monotonic_deadline = tokio::time::Instant::now() + publication_lifetime;

        let pinned_table_uuid = table.metadata().uuid();
        let pinned_table_version = definition.table_version;
        let table_location = table.metadata().location().to_owned();
        let warehouse_prefix = crate::catalog::warehouse_uri(self.catalog.storage().backend());
        let objects = Arc::clone(self.catalog.storage().objects());
        let runtime = tokio::runtime::Handle::current();

        let (tx, rx) = mpsc::channel(self.config.channel_capacity.max(1));
        let load_cancel = self.shutdown.child_token();
        let lifetime_expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lifetime_timer_handle = {
            let cancel = load_cancel.clone();
            let expired = Arc::clone(&lifetime_expired);
            tokio::spawn(async move {
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = tokio::time::sleep_until(monotonic_deadline) => {
                        expired.store(true, Ordering::SeqCst);
                        cancel.cancel();
                    }
                }
            })
        };
        let uploaded_keys = Arc::new(Mutex::new(Vec::<String>::new()));

        let writer_params = BulkWriterParams {
            tenant,
            table_fqn: table_fqn.clone(),
            table_location,
            warehouse_prefix,
            definition: Arc::clone(&definition),
            bulk_op_id: request.bulk_op_id,
            attribution: request.auth.attribution(),
            workload: request.auth.workload().cloned(),
            request_id: request.auth.request_id.clone(),
            receipt_micros,
            roll_target_bytes: roll_target,
            max_open_partitions: self.config.max_open_partitions.max(1),
            objects: Arc::clone(&objects),
            runtime: runtime.clone(),
            memory_pool: Arc::clone(&self.memory_pool),
            uploaded_keys: Arc::clone(&uploaded_keys),
            cancel: load_cancel.clone(),
            effective_cpu: self.effective_cpu,
        };

        let writer_handle = tokio::task::spawn_blocking(move || run_bulk_writer(rx, writer_params));

        let mut disconnect_guard = DisconnectCleanupGuard {
            cancel: load_cancel.clone(),
            writer_handle: Some(writer_handle),
            permit: Some(permit),
            active_guard: Some(active_guard),
            uploaded_keys: Arc::clone(&uploaded_keys),
            objects: Arc::clone(&objects),
            runtime: runtime.clone(),
            armed: true,
        };

        let ipc_result = stream_ipc_to_channel(
            body,
            tx,
            Arc::clone(&self.memory_pool),
            &self.config,
            self.effective_cpu,
            load_cancel.clone(),
        )
        .await;

        if ipc_result.is_err() {
            load_cancel.cancel();
        }

        let writer_result = disconnect_guard.await_writer().await;
        lifetime_timer_handle.abort();

        let write_output = match (ipc_result, writer_result) {
            (Ok(_), Ok(output)) => output,
            (Err(ipc_err), Ok(_)) => {
                disconnect_guard.disarm();
                let keys = take_uploaded_keys(&uploaded_keys);
                cleanup_uncommitted_objects(objects, keys).await;
                return Err(if lifetime_expired.load(Ordering::SeqCst) {
                    BulkIngestError::Timeout {
                        detail: format!(
                            "bulk load exceeded its {publication_lifetime:?} publication lifetime"
                        ),
                    }
                } else {
                    ipc_err
                });
            }
            (Ok(_), Err(writer_err)) => {
                disconnect_guard.disarm();
                let keys = take_uploaded_keys(&uploaded_keys);
                cleanup_uncommitted_objects(objects, keys).await;
                return Err(if lifetime_expired.load(Ordering::SeqCst) {
                    BulkIngestError::Timeout {
                        detail: format!(
                            "bulk load exceeded its {publication_lifetime:?} publication lifetime"
                        ),
                    }
                } else {
                    writer_err
                });
            }
            (Err(ipc_err), Err(writer_err)) => {
                disconnect_guard.disarm();
                let keys = take_uploaded_keys(&uploaded_keys);
                cleanup_uncommitted_objects(objects, keys).await;
                if lifetime_expired.load(Ordering::SeqCst) {
                    return Err(BulkIngestError::Timeout {
                        detail: format!(
                            "bulk load exceeded its {publication_lifetime:?} publication lifetime"
                        ),
                    });
                }
                // Prefer a specific writer error (e.g. ReservedColumn,
                // SchemaMismatch) over a synthetic ShuttingDown caused by the
                // writer closing the channel.
                return Err(if matches!(ipc_err, BulkIngestError::ShuttingDown) {
                    writer_err
                } else {
                    ipc_err
                });
            }
        };

        // Disarm the disconnect guard before entering Iceberg commit so an
        // in-flight commit is never paired with blind object deletion on drop.
        disconnect_guard.disarm();

        let commit_catalog: Arc<dyn iceberg::Catalog> = Arc::new(BifrostAtomicCommitCatalog::new(
            Arc::clone(&self.catalog),
            tenant,
            binding.clone(),
            table.clone(),
            pinned_table_uuid,
            pinned_table_version,
            publication_deadline,
        ));
        #[cfg(feature = "test-support")]
        let commit_catalog = {
            let hook = self
                .commit_fault_hook
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            match hook {
                Some(wrap) => wrap(commit_catalog),
                None => commit_catalog,
            }
        };

        let commit_result = commit_bulk_load(BulkCommitParams {
            iceberg_catalog: commit_catalog,
            binding: &binding,
            initial_table: table,
            pinned_table_uuid,
            pinned_table_version,
            bulk_op_id: request.bulk_op_id,
            data_files: write_output.data_files,
            rows_loaded: write_output.rows_loaded,
            bytes_written: write_output.bytes_written,
            max_retries: self.config.commit_max_retries,
            commit_timeout: self.config.commit_timeout,
            monotonic_deadline: Some(monotonic_deadline),
        })
        .await;

        let (receipt, should_announce) =
            finalize_commit_outcome(commit_result, &uploaded_keys, objects).await?;
        if should_announce {
            announce_bulk_cut_change(&self.catalog, tenant, &binding).await;
        }
        Ok(receipt)
    }
}

/// Applies the post-commit object-retention and cleanup contract:
/// - `Committed`: preserves committed objects and returns `(receipt, true)` so
///   the caller emits `NOTIFY bifrost_cut`.
/// - `AlreadyCommittedByPeer`: deletes this invocation's uncommitted objects
///   and returns `(receipt, false)`.
/// - `Err(CommitIndeterminate)`: preserves objects intact for later
///   reconciliation and propagates the error.
/// - Any other confirmed-uncommitted error: deletes this invocation's objects
///   and propagates the error.
///
/// # Errors
///
/// Propagates `Err(error)` from `commit_result`.
async fn finalize_commit_outcome(
    commit_result: Result<CommitOutcome, BulkIngestError>,
    uploaded_keys: &Arc<Mutex<Vec<String>>>,
    objects: Arc<dyn object_store::ObjectStore>,
) -> Result<(BulkLoadReceipt, bool), BulkIngestError> {
    match commit_result {
        Ok(CommitOutcome::Committed(receipt)) => Ok((receipt, true)),
        Ok(CommitOutcome::AlreadyCommittedByPeer(receipt)) => {
            let keys = take_uploaded_keys(uploaded_keys);
            cleanup_uncommitted_objects(objects, keys).await;
            Ok((receipt, false))
        }
        Err(error @ BulkIngestError::CommitIndeterminate { .. }) => {
            // Leave uploaded objects intact for subsequent reconciliation.
            Err(error)
        }
        Err(error) => {
            // Confirmed-uncommitted failure (e.g. TableVersionConflict,
            // CAS retry exhaustion): delete this invocation's objects.
            let keys = take_uploaded_keys(uploaded_keys);
            cleanup_uncommitted_objects(objects, keys).await;
            Err(error)
        }
    }
}

/// Drains and returns all object keys tracked in `uploaded_keys`.
fn take_uploaded_keys(uploaded_keys: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    uploaded_keys
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;

    use super::*;

    /// Dropping `DisconnectCleanupGuard` while a blocking writer is still
    /// unwinding must wait for the writer to exit, delete keys registered
    /// during unwind, and only then release the semaphore permit and
    /// `active_loads` guard.
    #[tokio::test]
    async fn disconnect_guard_waits_for_writer_then_deletes_late_keys_and_releases_guards() {
        let objects: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
        let late_key = "data/bulk/1/late-upload.vortex".to_owned();
        objects
            .put(
                &ObjectPath::from(late_key.as_str()),
                Bytes::from_static(b"data").into(),
            )
            .await
            .expect("seed late object");

        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.clone().try_acquire_owned().expect("acquire permit");
        let active_loads = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(Notify::new());
        let active_guard =
            ActiveLoadGuard::acquire(Arc::clone(&active_loads), Arc::clone(&drained));

        let cancel = CancellationToken::new();
        let uploaded_keys = Arc::new(Mutex::new(Vec::<String>::new()));
        let release_writer = Arc::new(std::sync::Barrier::new(2));

        let writer_cancel = cancel.clone();
        let writer_keys = Arc::clone(&uploaded_keys);
        let writer_barrier = Arc::clone(&release_writer);
        let writer_late_key = late_key.clone();
        let writer_handle = tokio::task::spawn_blocking(move || {
            // Wait until cancellation is signalled, then hold at barrier so
            // the test can verify guards remain held while writer is running.
            while !writer_cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(2));
            }
            writer_barrier.wait();
            writer_keys.lock().expect("keys lock").push(writer_late_key);
            Err(BulkIngestError::ShuttingDown)
        });

        let guard = DisconnectCleanupGuard {
            cancel: cancel.clone(),
            writer_handle: Some(writer_handle),
            permit: Some(permit),
            active_guard: Some(active_guard),
            uploaded_keys: Arc::clone(&uploaded_keys),
            objects: Arc::clone(&objects),
            runtime: tokio::runtime::Handle::current(),
            armed: true,
        };

        // Simulate client disconnect by dropping the guard.
        drop(guard);
        assert!(cancel.is_cancelled());

        // While the blocking writer is still running, both the concurrency
        // permit and active_loads guard must remain held and the object must
        // not have been drained prematurely.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(active_loads.load(Ordering::Acquire), 1);
        assert!(permits.clone().try_acquire_owned().is_err());

        // Release the blocking writer so it registers `late_key` and exits.
        release_writer.wait();

        // Wait boundedly for the spawned cleanup task to finish deleting
        // `late_key` and releasing the permit + active_loads guard.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while active_loads.load(Ordering::Acquire) != 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(active_loads.load(Ordering::Acquire), 0);
        assert!(
            permits.clone().try_acquire_owned().is_ok(),
            "concurrency permit must be released after writer exits and cleanup completes"
        );
        assert!(
            objects
                .head(&ObjectPath::from(late_key.as_str()))
                .await
                .is_err(),
            "late-registered key must be deleted after blocking writer exits"
        );
    }

    /// `finalize_commit_outcome` preserves uploaded objects on
    /// `CommitIndeterminate` and `Committed`, and deletes them on
    /// `AlreadyCommittedByPeer` and confirmed-uncommitted errors like
    /// `TableVersionConflict`.
    #[tokio::test]
    async fn finalize_commit_outcome_preserves_objects_on_indeterminate_and_deletes_on_conflict() {
        let objects: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());

        // 1. CommitIndeterminate must leave objects intact.
        let indeterminate_key = "data/bulk/1/indeterminate.vortex".to_owned();
        objects
            .put(
                &ObjectPath::from(indeterminate_key.as_str()),
                Bytes::from_static(b"keep-me").into(),
            )
            .await
            .expect("put indeterminate object");
        let keys = Arc::new(Mutex::new(vec![indeterminate_key.clone()]));
        let op_id = Uuid::now_v7();
        let err = finalize_commit_outcome(
            Err(BulkIngestError::CommitIndeterminate {
                bulk_op_id: op_id,
                detail: "ambiguous commit".to_owned(),
            }),
            &keys,
            Arc::clone(&objects),
        )
        .await
        .expect_err("indeterminate must return Err");
        assert!(matches!(err, BulkIngestError::CommitIndeterminate { .. }));
        assert!(
            objects
                .head(&ObjectPath::from(indeterminate_key.as_str()))
                .await
                .is_ok(),
            "CommitIndeterminate must NOT delete uploaded objects"
        );

        // 2. Confirmed-uncommitted TableVersionConflict must delete objects.
        let conflict_key = "data/bulk/1/conflict.vortex".to_owned();
        objects
            .put(
                &ObjectPath::from(conflict_key.as_str()),
                Bytes::from_static(b"delete-me").into(),
            )
            .await
            .expect("put conflict object");
        let keys = Arc::new(Mutex::new(vec![conflict_key.clone()]));
        let err = finalize_commit_outcome(
            Err(BulkIngestError::TableVersionConflict {
                table: "bifrost.datasets.events".to_owned(),
                table_version: TableVersion::new(2).expect("valid version"),
            }),
            &keys,
            Arc::clone(&objects),
        )
        .await
        .expect_err("version conflict must return Err");
        assert!(matches!(err, BulkIngestError::TableVersionConflict { .. }));
        assert!(
            objects
                .head(&ObjectPath::from(conflict_key.as_str()))
                .await
                .is_err(),
            "confirmed TableVersionConflict must delete uncommitted objects"
        );
    }
}
