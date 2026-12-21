//! Option A Iceberg commit and idempotency reconciliation for Bifrost bulk load.
//!
//! Uses zero new `PostgreSQL` tables: every bulk-load commit embeds
//! `wyrd.bulk_op_id`, `wyrd.bulk_table_version`, `wyrd.bulk_rows_loaded`,
//! `wyrd.bulk_files_written`, and `wyrd.bulk_bytes_written` in the Iceberg
//! snapshot summary. Admission replay, CAS conflict retry, and ambiguous
//! commit reconciliation all scan the table's live snapshot lineage for
//! `wyrd.bulk_op_id`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use iceberg::spec::DataFile;
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
use iceberg::{
    Catalog, Namespace, NamespaceIdent, TableCommit, TableCreation, TableIdent, TableRequirement,
};
use uuid::Uuid;
use vala_sql::queries::oracle_reader_authority::{BifrostTableMaintenanceAuthority, CutTableRef};
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::api::BulkLoadReceipt;
use wyrd_spec::vala::ids::TableVersion;

use crate::catalog::{BifrostCatalog, TableDefinition, TenantTableBinding};

use super::BulkIngestError;

/// Snapshot summary property recording the caller-supplied `bulk_op_id` UUID.
pub(crate) const PROP_BULK_OP_ID: &str = "wyrd.bulk_op_id";
/// Snapshot summary property recording the pinned `TableVersion`.
pub(crate) const PROP_BULK_TABLE_VERSION: &str = "wyrd.bulk_table_version";
/// Snapshot summary property recording total rows committed by the bulk load.
pub(crate) const PROP_BULK_ROWS_LOADED: &str = "wyrd.bulk_rows_loaded";
/// Snapshot summary property recording total data files written by the bulk load.
pub(crate) const PROP_BULK_FILES_WRITTEN: &str = "wyrd.bulk_files_written";
/// Snapshot summary property recording total encoded bytes written by the bulk load.
pub(crate) const PROP_BULK_BYTES_WRITTEN: &str = "wyrd.bulk_bytes_written";

/// Error message marker used by [`BifrostAtomicCommitCatalog`] to distinguish
/// a PostgreSQL-enforced publication-deadline expiry from an ambiguous error.
const BULK_PUBLICATION_EXPIRED_MARKER: &str = "bulk_publication_deadline_expired";

/// Bounded backoff schedule between definite CAS conflict retries.
const CAS_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(150),
    Duration::from_millis(400),
];

/// Outcome of [`commit_bulk_load`], distinguishing whether this invocation's
/// uploaded files were committed or must be cleaned up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    /// This invocation's files were committed (or reconciled after an
    /// ambiguous error); callers must NEVER delete these files.
    Committed(BulkLoadReceipt),
    /// A concurrent or prior invocation with the same `bulk_op_id` already
    /// committed while this invocation received a definite CAS conflict;
    /// callers should delete THIS invocation's uncommitted files and return
    /// the existing receipt.
    AlreadyCommittedByPeer(BulkLoadReceipt),
}

/// Parameters for one atomic Iceberg bulk-load commit.
pub(crate) struct BulkCommitParams<'a> {
    /// Iceberg catalog used to submit `commit_once` and refresh the table on
    /// conflict or reconciliation.
    pub(crate) iceberg_catalog: Arc<dyn Catalog>,
    /// Tenant-qualified binding for reloading the table.
    pub(crate) binding: &'a TenantTableBinding,
    /// Table snapshot loaded before writing.
    pub(crate) initial_table: Table,
    /// Immutable table UUID pinned at admission.
    pub(crate) pinned_table_uuid: Uuid,
    /// Table definition version pinned at admission.
    pub(crate) pinned_table_version: TableVersion,
    /// Caller-supplied idempotency key for this bulk load.
    pub(crate) bulk_op_id: Uuid,
    /// Sealed Iceberg data files produced by the bulk writer.
    pub(crate) data_files: Vec<DataFile>,
    /// Total rows written across `data_files`.
    pub(crate) rows_loaded: u64,
    /// Total encoded bytes written across `data_files`.
    pub(crate) bytes_written: u64,
    /// Maximum number of definite CAS conflict retries.
    pub(crate) max_retries: usize,
    /// Timeout applied to each individual `commit_once` call.
    pub(crate) commit_timeout: Duration,
    /// Optional monotonic local deadline matching the admitted PostgreSQL
    /// publication lifetime; stops retries early without renewing the deadline.
    pub(crate) monotonic_deadline: Option<tokio::time::Instant>,
}

/// [`Catalog`] adapter for bulk-load commits that atomically fences both
/// `pinned_table_version` (for `pinned_table_uuid`) and the last-loaded
/// `metadata_location` inside a single `PostgreSQL` transaction via
/// [`BifrostCatalog::publish_pinned_snapshot`].
///
/// Unlike `SqlCatalog::update_table` (which reloads the table inside
/// `update_table` and only CASes on the reloaded location), this adapter
/// applies the [`TableCommit`] directly to the exact [`Table`] inspected by
/// [`commit_bulk_load`] and executes a single atomic SQL CAS against
/// `iceberg_catalog.iceberg_table_versions` and `iceberg_catalog.iceberg_tables`.
pub(crate) struct BifrostAtomicCommitCatalog {
    /// Underlying Redux catalog owning `PostgreSQL` and `SqlCatalog`.
    catalog: Arc<BifrostCatalog>,
    /// Authenticated tenant owning the target table.
    tenant: DataTenantId,
    /// Tenant-qualified table binding.
    binding: TenantTableBinding,
    /// Immutable Iceberg table UUID pinned at admission.
    pinned_table_uuid: Uuid,
    /// Table definition version pinned at admission.
    pinned_table_version: TableVersion,
    /// PostgreSQL-derived publication deadline fixed once at admission (OC-2).
    publication_deadline: chrono::DateTime<chrono::Utc>,
    /// Exact table snapshot inspected before the current commit attempt.
    last_loaded: std::sync::Mutex<Table>,
}

impl std::fmt::Debug for BifrostAtomicCommitCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BifrostAtomicCommitCatalog")
            .field("tenant", &self.tenant)
            .field("table", &self.binding.table_ref.fqn())
            .field("pinned_table_uuid", &self.pinned_table_uuid)
            .field("pinned_table_version", &self.pinned_table_version)
            .finish_non_exhaustive()
    }
}

impl BifrostAtomicCommitCatalog {
    /// Creates an atomic commit catalog seeded with `initial_table` and fixed
    /// `publication_deadline`.
    #[must_use]
    pub(crate) fn new(
        catalog: Arc<BifrostCatalog>,
        tenant: DataTenantId,
        binding: TenantTableBinding,
        initial_table: Table,
        pinned_table_uuid: Uuid,
        pinned_table_version: TableVersion,
        publication_deadline: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        Self {
            catalog,
            tenant,
            binding,
            pinned_table_uuid,
            pinned_table_version,
            publication_deadline,
            last_loaded: std::sync::Mutex::new(initial_table),
        }
    }
}

#[async_trait]
impl Catalog for BifrostAtomicCommitCatalog {
    async fn list_namespaces(
        &self,
        _parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        Err(PinnedHeadCatalog::unsupported("list_namespaces"))
    }

    async fn create_namespace(
        &self,
        _namespace: &NamespaceIdent,
        _properties: HashMap<String, String>,
    ) -> iceberg::Result<Namespace> {
        Err(PinnedHeadCatalog::unsupported("create_namespace"))
    }

    async fn get_namespace(&self, _namespace: &NamespaceIdent) -> iceberg::Result<Namespace> {
        Err(PinnedHeadCatalog::unsupported("get_namespace"))
    }

    async fn namespace_exists(&self, _namespace: &NamespaceIdent) -> iceberg::Result<bool> {
        Err(PinnedHeadCatalog::unsupported("namespace_exists"))
    }

    async fn update_namespace(
        &self,
        _namespace: &NamespaceIdent,
        _properties: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        Err(PinnedHeadCatalog::unsupported("update_namespace"))
    }

    async fn drop_namespace(&self, _namespace: &NamespaceIdent) -> iceberg::Result<()> {
        Err(PinnedHeadCatalog::unsupported("drop_namespace"))
    }

    async fn list_tables(&self, _namespace: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        Err(PinnedHeadCatalog::unsupported("list_tables"))
    }

    async fn create_table(
        &self,
        _namespace: &NamespaceIdent,
        _creation: TableCreation,
    ) -> iceberg::Result<Table> {
        Err(PinnedHeadCatalog::unsupported("create_table"))
    }

    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        let loaded = self.catalog.iceberg_catalog().load_table(table).await?;
        if let Ok(mut guard) = self.last_loaded.lock() {
            *guard = loaded.clone();
        }
        Ok(loaded)
    }

    async fn drop_table(&self, _table: &TableIdent) -> iceberg::Result<()> {
        Err(PinnedHeadCatalog::unsupported("drop_table"))
    }

    async fn purge_table(&self, _table: &TableIdent) -> iceberg::Result<()> {
        Err(PinnedHeadCatalog::unsupported("purge_table"))
    }

    async fn table_exists(&self, _table: &TableIdent) -> iceberg::Result<bool> {
        Err(PinnedHeadCatalog::unsupported("table_exists"))
    }

    async fn rename_table(&self, _src: &TableIdent, _dest: &TableIdent) -> iceberg::Result<()> {
        Err(PinnedHeadCatalog::unsupported("rename_table"))
    }

    async fn register_table(
        &self,
        _table: &TableIdent,
        _metadata_location: String,
    ) -> iceberg::Result<Table> {
        Err(PinnedHeadCatalog::unsupported("register_table"))
    }

    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        let expected = self
            .last_loaded
            .lock()
            .map_err(|_| {
                iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    "BifrostAtomicCommitCatalog state lock poisoned",
                )
            })?
            .clone();
        let expected_location = expected.metadata_location_result()?.to_owned();
        let ident = commit.identifier().clone();
        let staged_table = commit.apply(expected)?;

        let outcome = self
            .catalog
            .publish_pinned_snapshot(
                self.tenant,
                &self.binding,
                (
                    self.pinned_table_uuid,
                    self.pinned_table_version,
                    Some(self.publication_deadline),
                ),
                &expected_location,
                &staged_table,
            )
            .await
            .map_err(|error| match error {
                crate::catalog::BifrostCatalogError::Iceberg(iceberg_err) => iceberg_err,
                other => iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    format!("atomic snapshot publication failed for {ident}: {other}"),
                )
                .with_retryable(true),
            })?;

        match outcome {
            vala_sql::queries::olap_catalog::PublishSnapshotOutcome::Published => {}
            vala_sql::queries::olap_catalog::PublishSnapshotOutcome::Conflict => {
                return Err(iceberg::Error::new(
                    iceberg::ErrorKind::CatalogCommitConflicts,
                    format!("atomic metadata/version CAS conflicted for {ident}"),
                )
                .with_retryable(true));
            }
            vala_sql::queries::olap_catalog::PublishSnapshotOutcome::Expired => {
                return Err(iceberg::Error::new(
                    iceberg::ErrorKind::PreconditionFailed,
                    format!("{BULK_PUBLICATION_EXPIRED_MARKER} for {ident}"),
                ));
            }
        }

        if let Ok(mut guard) = self.last_loaded.lock() {
            *guard = staged_table.clone();
        }
        Ok(staged_table)
    }
}

/// Thin [`Catalog`] wrapper that pins [`Catalog::load_table`] to an already
/// inspected [`Table`] snapshot while forwarding [`Catalog::update_table`] to
/// the real catalog.
///
/// `iceberg::transaction::Transaction::commit_once` calls `catalog.load_table`
/// inside `do_commit` and silently rebases pending actions onto any newer head
/// it observes. Passing `PinnedHeadCatalog` prevents silent rebasing so a
/// concurrent commit (same `bulk_op_id` or table edit) always surfaces as
/// [`iceberg::ErrorKind::CatalogCommitConflicts`] from the real catalog's
/// `RefSnapshotIdMatch` / CAS check, letting [`commit_bulk_load`] inspect the
/// refreshed lineage before deciding whether to return the peer's receipt,
/// reject a `table_version` change, or retry.
#[derive(Debug)]
struct PinnedHeadCatalog<'a> {
    /// Underlying catalog receiving the atomic `update_table` CAS request.
    inner: &'a dyn Catalog,
    /// Table snapshot already verified for `bulk_op_id` absence and
    /// `table_version` match.
    pinned: Table,
}

impl PinnedHeadCatalog<'_> {
    /// Constructs a uniform unsupported-operation error for unused catalog
    /// methods.
    fn unsupported(op: &str) -> iceberg::Error {
        iceberg::Error::new(
            iceberg::ErrorKind::FeatureUnsupported,
            format!("PinnedHeadCatalog does not support {op}"),
        )
    }
}

#[async_trait]
impl Catalog for PinnedHeadCatalog<'_> {
    async fn list_namespaces(
        &self,
        _parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        Err(Self::unsupported("list_namespaces"))
    }

    async fn create_namespace(
        &self,
        _namespace: &NamespaceIdent,
        _properties: HashMap<String, String>,
    ) -> iceberg::Result<Namespace> {
        Err(Self::unsupported("create_namespace"))
    }

    async fn get_namespace(&self, _namespace: &NamespaceIdent) -> iceberg::Result<Namespace> {
        Err(Self::unsupported("get_namespace"))
    }

    async fn namespace_exists(&self, _namespace: &NamespaceIdent) -> iceberg::Result<bool> {
        Err(Self::unsupported("namespace_exists"))
    }

    async fn update_namespace(
        &self,
        _namespace: &NamespaceIdent,
        _properties: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        Err(Self::unsupported("update_namespace"))
    }

    async fn drop_namespace(&self, _namespace: &NamespaceIdent) -> iceberg::Result<()> {
        Err(Self::unsupported("drop_namespace"))
    }

    async fn list_tables(&self, _namespace: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        Err(Self::unsupported("list_tables"))
    }

    async fn create_table(
        &self,
        _namespace: &NamespaceIdent,
        _creation: TableCreation,
    ) -> iceberg::Result<Table> {
        Err(Self::unsupported("create_table"))
    }

    async fn load_table(&self, _table: &TableIdent) -> iceberg::Result<Table> {
        Ok(self.pinned.clone())
    }

    async fn drop_table(&self, _table: &TableIdent) -> iceberg::Result<()> {
        Err(Self::unsupported("drop_table"))
    }

    async fn purge_table(&self, _table: &TableIdent) -> iceberg::Result<()> {
        Err(Self::unsupported("purge_table"))
    }

    async fn table_exists(&self, _table: &TableIdent) -> iceberg::Result<bool> {
        Err(Self::unsupported("table_exists"))
    }

    async fn rename_table(&self, _src: &TableIdent, _dest: &TableIdent) -> iceberg::Result<()> {
        Err(Self::unsupported("rename_table"))
    }

    async fn register_table(
        &self,
        _table: &TableIdent,
        _metadata_location: String,
    ) -> iceberg::Result<Table> {
        Err(Self::unsupported("register_table"))
    }

    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        self.inner.update_table(commit).await
    }
}

/// Builds the Iceberg snapshot summary properties recorded on a bulk-load
/// commit.
#[must_use]
pub(crate) fn bulk_snapshot_properties(
    bulk_op_id: Uuid,
    table_version: TableVersion,
    rows_loaded: u64,
    files_written: u64,
    bytes_written: u64,
) -> HashMap<String, String> {
    HashMap::from([
        (PROP_BULK_OP_ID.to_owned(), bulk_op_id.to_string()),
        (
            PROP_BULK_TABLE_VERSION.to_owned(),
            table_version.get().to_string(),
        ),
        (PROP_BULK_ROWS_LOADED.to_owned(), rows_loaded.to_string()),
        (
            PROP_BULK_FILES_WRITTEN.to_owned(),
            files_written.to_string(),
        ),
        (
            PROP_BULK_BYTES_WRITTEN.to_owned(),
            bytes_written.to_string(),
        ),
    ])
}

/// Scans `table`'s live snapshot lineage (from current snapshot back through
/// `parent_snapshot_id`) for a committed snapshot carrying `wyrd.bulk_op_id ==
/// bulk_op_id` and reconstructs its [`BulkLoadReceipt`].
///
/// Returns `None` when no live snapshot in the table's current lineage matches
/// `bulk_op_id` or when a matching snapshot is missing any required summary
/// property.
#[must_use]
pub(crate) fn find_committed_bulk_op(table: &Table, bulk_op_id: Uuid) -> Option<BulkLoadReceipt> {
    let target_id = bulk_op_id.to_string();
    let metadata = table.metadata();
    let mut cursor = metadata
        .current_snapshot()
        .map(|snapshot| snapshot.snapshot_id());
    while let Some(snapshot_id) = cursor {
        let snapshot = metadata.snapshot_by_id(snapshot_id)?;
        let props = &snapshot.summary().additional_properties;
        if props.get(PROP_BULK_OP_ID).map(String::as_str) == Some(target_id.as_str()) {
            let table_version = props
                .get(PROP_BULK_TABLE_VERSION)?
                .parse::<i64>()
                .ok()
                .and_then(|v| TableVersion::new(v).ok())?;
            let rows_loaded = props.get(PROP_BULK_ROWS_LOADED)?.parse::<u64>().ok()?;
            let files_written = props.get(PROP_BULK_FILES_WRITTEN)?.parse::<u64>().ok()?;
            let bytes_written = props.get(PROP_BULK_BYTES_WRITTEN)?.parse::<u64>().ok()?;
            return Some(BulkLoadReceipt {
                bulk_op_id,
                snapshot_id,
                table_version,
                rows_loaded,
                files_written,
                bytes_written,
            });
        }
        cursor = snapshot.parent_snapshot_id();
    }
    None
}

/// Commits `data_files` as one atomic Iceberg `fast_append` snapshot with
/// definite CAS conflict retries and ambiguous-commit reconciliation.
///
/// # Errors
///
/// Returns:
/// - [`BulkIngestError::TableVersionConflict`] when a concurrent table edit
///   advanced `table_version` or replaced the table identity before commit.
/// - [`BulkIngestError::CapacityExceeded`] when definite CAS conflicts exhaust
///   `max_retries` (caller should clean up uncommitted files).
/// - [`BulkIngestError::CommitIndeterminate`] when a commit attempt ends with
///   an ambiguous error and reconciliation cannot prove whether it committed
///   (caller must leave objects intact).
/// - [`BulkIngestError::Internal`] when transaction construction fails.
pub(crate) async fn commit_bulk_load(
    params: BulkCommitParams<'_>,
) -> Result<CommitOutcome, BulkIngestError> {
    let files_written = u64::try_from(params.data_files.len()).unwrap_or(u64::MAX);
    let props = bulk_snapshot_properties(
        params.bulk_op_id,
        params.pinned_table_version,
        params.rows_loaded,
        files_written,
        params.bytes_written,
    );
    let iceberg_catalog = params.iceberg_catalog;
    let ident = params.binding.table_ident();
    let fqn = params.binding.table_ref.fqn();

    let mut current_table = params.initial_table;
    let mut attempt = 0usize;

    loop {
        ensure_publication_lifetime(params.monotonic_deadline, &fqn)?;
        let tx = fenced_append_transaction(
            &current_table,
            &params.data_files,
            params.pinned_table_uuid,
            &props,
            &fqn,
        )?;

        let pinned_catalog = PinnedHeadCatalog {
            inner: iceberg_catalog.as_ref(),
            pinned: current_table.clone(),
        };
        let commit_result =
            tokio::time::timeout(params.commit_timeout, tx.commit_once(&pinned_catalog)).await;

        match commit_result {
            Ok(Ok(committed_table)) => {
                let snapshot_id = committed_table
                    .metadata()
                    .current_snapshot_id()
                    .ok_or_else(|| BulkIngestError::Internal {
                        detail: format!("committed bulk-load table {fqn} has no current snapshot"),
                    })?;
                return Ok(CommitOutcome::Committed(BulkLoadReceipt {
                    bulk_op_id: params.bulk_op_id,
                    snapshot_id,
                    table_version: params.pinned_table_version,
                    rows_loaded: params.rows_loaded,
                    files_written,
                    bytes_written: params.bytes_written,
                }));
            }
            Ok(Err(error))
                if error.kind() == iceberg::ErrorKind::PreconditionFailed
                    && error.message().contains(BULK_PUBLICATION_EXPIRED_MARKER) =>
            {
                return Err(BulkIngestError::Timeout {
                    detail: format!(
                        "bulk load publication deadline expired at catalog commit on {fqn}"
                    ),
                });
            }
            Ok(Err(error)) if error.kind() == iceberg::ErrorKind::CatalogCommitConflicts => {
                // Definite CAS conflict: our commit did NOT land. Refresh the
                // table, check for peer replay, verify immutable identity and
                // table_version, and retry without rewriting files.
                let refreshed =
                    reload_after_conflict(iceberg_catalog.as_ref(), &ident, &fqn, &error).await?;

                if let Some(existing) = find_committed_bulk_op(&refreshed, params.bulk_op_id) {
                    return Ok(CommitOutcome::AlreadyCommittedByPeer(existing));
                }

                // The refreshed definition is held through the retry backoff.
                let _refreshed_def = match refreshed_definition(
                    &refreshed,
                    (params.pinned_table_uuid, params.pinned_table_version),
                    &fqn,
                )? {
                    Ok(definition) => definition,
                    Err(table_version) => {
                        return Err(BulkIngestError::TableVersionConflict {
                            table: fqn,
                            table_version,
                        });
                    }
                };

                let backoff = conflict_backoff(attempt, params.max_retries, &fqn, &error)?;
                attempt += 1;
                tokio::time::sleep(backoff).await;
                current_table = refreshed;
            }
            ambiguous => {
                let reason = match ambiguous {
                    Ok(Err(error)) => format!("ambiguous Iceberg catalog error: {error}"),
                    Err(_) => format!(
                        "Iceberg commit_once timed out after {:?}",
                        params.commit_timeout
                    ),
                    Ok(Ok(_)) => unreachable!("handled above"),
                };
                return reconcile_ambiguous_commit(
                    iceberg_catalog.as_ref(),
                    &ident,
                    params.bulk_op_id,
                    reason,
                )
                .await;
            }
        }
    }
}

/// Reloads the table after a definite CAS conflict `error` so the commit can
/// check for a peer replay and retry against the current head.
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] when the reload fails.
async fn reload_after_conflict(
    iceberg_catalog: &dyn Catalog,
    ident: &TableIdent,
    fqn: &str,
    error: &iceberg::Error,
) -> Result<Table, BulkIngestError> {
    iceberg_catalog
        .load_table(ident)
        .await
        .map_err(|load_err| BulkIngestError::Internal {
            detail: format!("reload table {fqn} after CAS conflict ({error}): {load_err}"),
        })
}

/// Returns the backoff before retry `attempt` after a definite CAS conflict
/// `error`.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] once `attempt` has reached
/// `max_retries`.
fn conflict_backoff(
    attempt: usize,
    max_retries: usize,
    fqn: &str,
    error: &iceberg::Error,
) -> Result<Duration, BulkIngestError> {
    if attempt >= max_retries {
        return Err(BulkIngestError::CapacityExceeded {
            detail: format!(
                "Iceberg commit conflicted {} times on {fqn}: {error}",
                attempt + 1
            ),
        });
    }
    Ok(CAS_RETRY_BACKOFFS
        .get(attempt)
        .copied()
        .unwrap_or(Duration::from_millis(400)))
}

/// Refuses another commit attempt once the load's monotonic publication
/// `deadline` has passed; a load without a deadline always proceeds.
///
/// # Errors
///
/// Returns [`BulkIngestError::Timeout`] when `deadline` has passed.
fn ensure_publication_lifetime(
    deadline: Option<tokio::time::Instant>,
    fqn: &str,
) -> Result<(), BulkIngestError> {
    if let Some(deadline) = deadline
        && tokio::time::Instant::now() >= deadline
    {
        return Err(BulkIngestError::Timeout {
            detail: format!("bulk load publication lifetime expired before commit on {fqn}"),
        });
    }
    Ok(())
}

/// Resolves an ambiguous commit attempt: refreshes the table once and reports
/// the load committed when its `bulk_op_id` snapshot actually landed.
///
/// # Errors
///
/// Returns [`BulkIngestError::CommitIndeterminate`] with `reason` when the
/// refresh fails or the snapshot is absent.
async fn reconcile_ambiguous_commit(
    iceberg_catalog: &dyn Catalog,
    ident: &TableIdent,
    bulk_op_id: Uuid,
    reason: String,
) -> Result<CommitOutcome, BulkIngestError> {
    if let Ok(refreshed) = iceberg_catalog.load_table(ident).await
        && let Some(existing) = find_committed_bulk_op(&refreshed, bulk_op_id)
    {
        return Ok(CommitOutcome::Committed(existing));
    }
    Err(BulkIngestError::CommitIndeterminate {
        bulk_op_id,
        detail: reason,
    })
}

/// Builds one `fast_append` transaction of `data_files` with `props` over
/// `table`, fenced on the `pinned_table_uuid` identity and the current
/// definition IDs at the Iceberg catalog commit boundary, so concurrent
/// schema/spec/sort-order edits always fail with `CatalogCommitConflicts`
/// even when the snapshot ID is unchanged.
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] when the append action or the fence
/// requirements cannot be applied.
fn fenced_append_transaction(
    table: &Table,
    data_files: &[DataFile],
    pinned_table_uuid: Uuid,
    props: &HashMap<String, String>,
    fqn: &str,
) -> Result<Transaction, BulkIngestError> {
    let tx = Transaction::new(table);
    let action = tx
        .fast_append()
        .with_check_duplicate(true)
        .add_data_files(data_files.to_vec())
        .set_snapshot_properties(props.clone());
    let tx = action
        .apply(tx)
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("build Iceberg fast_append transaction for {fqn}: {error}"),
        })?;
    let meta = table.metadata();
    let fence = tx
        .apply_updates()
        .requirement(TableRequirement::UuidMatch {
            uuid: pinned_table_uuid,
        })
        .requirement(TableRequirement::CurrentSchemaIdMatch {
            current_schema_id: meta.current_schema_id(),
        })
        .requirement(TableRequirement::LastAssignedFieldIdMatch {
            last_assigned_field_id: meta.last_column_id(),
        })
        .requirement(TableRequirement::DefaultSpecIdMatch {
            default_spec_id: meta.default_partition_spec_id(),
        })
        .requirement(TableRequirement::LastAssignedPartitionIdMatch {
            last_assigned_partition_id: meta.last_partition_id(),
        })
        .requirement(TableRequirement::DefaultSortOrderIdMatch {
            default_sort_order_id: meta.default_sort_order_id(),
        });
    fence.apply(tx).map_err(|error| BulkIngestError::Internal {
        detail: format!("attach Iceberg definition fence requirements for {fqn}: {error}"),
    })
}

/// Checks a table refreshed after a definite CAS conflict against the
/// `pinned` table UUID and version: returns `Ok(definition)` with the
/// refreshed definition when a retry may proceed, or `Err(table_version)`
/// with the version to report as a conflict when the table UUID was replaced
/// (the pinned version) or its definition version advanced (the refreshed
/// version).
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] when the refreshed table definition
/// cannot be rebuilt.
fn refreshed_definition(
    refreshed: &Table,
    pinned: (Uuid, TableVersion),
    fqn: &str,
) -> Result<Result<TableDefinition, TableVersion>, BulkIngestError> {
    let (pinned_table_uuid, pinned_table_version) = pinned;
    if refreshed.metadata().uuid() != pinned_table_uuid {
        return Ok(Err(pinned_table_version));
    }
    let refreshed_def =
        TableDefinition::of_metadata(fqn, refreshed.metadata()).map_err(|def_err| {
            BulkIngestError::Internal {
                detail: format!("rebuild table definition for {fqn}: {def_err}"),
            }
        })?;
    if refreshed_def.table_version != pinned_table_version {
        return Ok(Err(refreshed_def.table_version));
    }
    Ok(Ok(refreshed_def))
}

/// Emits `NOTIFY bifrost_cut` on a tenant `PostgreSQL` connection so Oracle's
/// `CutCache` invalidates immediately after a bulk-load snapshot commits.
///
/// Because the Iceberg snapshot is already durable, a notification failure is
/// logged as a warning and never turns a committed bulk load into an error.
pub(crate) async fn announce_bulk_cut_change(
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
) {
    let result: Result<(), vala_sql::SqlError> = async {
        let mut conn = catalog.postgres().tenant_conn(tenant).await?;
        let mut authority = BifrostTableMaintenanceAuthority::new(&mut conn);
        authority
            .announce_cut_change(CutTableRef {
                namespace_name: &binding.logical_namespace,
                table_name: &binding.table_name,
            })
            .await?;
        conn.commit().await?;
        Ok(())
    }
    .await;

    if let Err(error) = result {
        tracing::warn!(
            tenant = %tenant,
            table = %binding.table_ref.fqn(),
            error = %error,
            "failed to announce bifrost_cut after committed bulk load"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use iceberg::TableIdent;
    use iceberg::io::{FileIOBuilder, LocalFsStorageFactory};
    use iceberg::spec::{
        FormatVersion, NestedField, Operation, PrimitiveType, Schema, Snapshot, Summary,
        TableMetadataBuilder, Type,
    };
    use iceberg::table::Table;

    use super::*;

    /// Builds a minimal in-memory Iceberg `Table` carrying a chain of snapshots
    /// with the given `(snapshot_id, parent_id, additional_properties)` entries.
    fn table_with_snapshots(snapshots: Vec<(i64, Option<i64>, HashMap<String, String>)>) -> Table {
        let schema = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                NestedField::required(1, "id", Type::Primitive(PrimitiveType::Long)).into(),
            ])
            .build()
            .expect("schema builds");
        let mut builder = TableMetadataBuilder::new(
            schema,
            iceberg::spec::UnboundPartitionSpec::builder().build(),
            iceberg::spec::SortOrder::unsorted_order(),
            "memory://warehouse/bulk_test".to_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("metadata builder initializes");

        let mut last_id = None;
        for (idx, (snapshot_id, parent_id, props)) in snapshots.into_iter().enumerate() {
            let snapshot = Snapshot::builder()
                .with_snapshot_id(snapshot_id)
                .with_parent_snapshot_id(parent_id)
                .with_sequence_number(i64::try_from(idx + 1).expect("seq fits i64"))
                .with_timestamp_ms(1_700_000_000_000 + i64::try_from(idx).expect("idx fits i64"))
                .with_manifest_list(format!(
                    "memory://warehouse/bulk_test/snap-{snapshot_id}.avro"
                ))
                .with_summary(Summary {
                    operation: Operation::Append,
                    additional_properties: props,
                })
                .with_schema_id(0)
                .build();
            builder = builder.add_snapshot(snapshot).expect("snapshot adds");
            last_id = Some(snapshot_id);
        }
        if let Some(current) = last_id {
            builder = builder
                .set_ref(
                    iceberg::spec::MAIN_BRANCH,
                    iceberg::spec::SnapshotReference::new(
                        current,
                        iceberg::spec::SnapshotRetention::branch(None, None, None),
                    ),
                )
                .expect("main branch ref sets");
        }
        let metadata = builder.build().expect("metadata builds").metadata;
        Table::builder()
            .file_io(FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "tbl"]).expect("ident builds"))
            .runtime(iceberg::Runtime::current())
            .build()
            .expect("table builds")
    }

    /// `find_committed_bulk_op` finds a matching `wyrd.bulk_op_id` anywhere in
    /// the current snapshot lineage and returns its exact `BulkLoadReceipt`,
    /// while ignoring non-matching and orphaned snapshots.
    #[tokio::test]
    async fn find_committed_bulk_op_scans_current_lineage_only() {
        let op_first = Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0001);
        let op_orphan = Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0002);
        let op_missing = Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0003);
        let version = TableVersion::new(3).expect("valid version");

        let table = table_with_snapshots(vec![
            (
                10,
                None,
                bulk_snapshot_properties(op_first, version, 100_000, 2, 4_096_000),
            ),
            // Orphaned snapshot not on current main lineage (parent = None, not linked by 20)
            (
                15,
                None,
                bulk_snapshot_properties(op_orphan, version, 50, 1, 1024),
            ),
            (20, Some(10), HashMap::new()),
        ]);

        let found = find_committed_bulk_op(&table, op_first).expect("should find op_first");
        assert_eq!(
            found,
            BulkLoadReceipt {
                bulk_op_id: op_first,
                snapshot_id: 10,
                table_version: version,
                rows_loaded: 100_000,
                files_written: 2,
                bytes_written: 4_096_000,
            }
        );
        assert!(
            find_committed_bulk_op(&table, op_orphan).is_none(),
            "orphaned snapshot outside current lineage must not match"
        );
        assert!(find_committed_bulk_op(&table, op_missing).is_none());
    }

    /// Fault mode injected into [`FaultInjectingCatalog`] on `update_table` and
    /// subsequent reconciliation `load_table` calls.
    #[derive(Debug, Clone, Copy)]
    enum FaultMode {
        /// Apply and persist the commit to the catalog, then return an
        /// ambiguous `Unexpected` error simulating a lost acknowledgement.
        CommitThenReturnAmbiguous,
        /// Return an ambiguous error without committing AND fail the subsequent
        /// reconciliation `load_table`.
        FailCommitAndReconcileLoad,
        /// Simulate a concurrent definition edit (`alter_table`) that bumps
        /// `wyrd.table.version` and moves `metadata_location` while preserving
        /// the current snapshot ID.
        ConcurrentDefinitionEdit,
    }

    /// In-memory Iceberg [`Catalog`] wrapper with deterministic fault injection
    /// for testing `commit_bulk_load` reconciliation and version fencing.
    #[derive(Debug)]
    struct FaultInjectingCatalog {
        /// Live table state updated atomically on commit.
        table: std::sync::Mutex<Table>,
        /// Optional pinned metadata location fenced atomically inside
        /// `update_table` (mirroring `vala.bifrost_publish_table_snapshot`).
        expected_location: Option<String>,
        /// Fault behavior applied on `update_table` / reconciliation loads.
        mode: FaultMode,
        /// Number of `update_table` invocations observed.
        update_calls: std::sync::atomic::AtomicUsize,
        /// Whether `update_table` has already fired its fault.
        fault_fired: std::sync::atomic::AtomicBool,
    }

    impl FaultInjectingCatalog {
        /// Constructs a fault-injecting catalog seeded with `table` and `mode`.
        fn new(table: Table, mode: FaultMode) -> Self {
            Self {
                table: std::sync::Mutex::new(table),
                expected_location: None,
                mode,
                update_calls: std::sync::atomic::AtomicUsize::new(0),
                fault_fired: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// Constructs a fault-injecting catalog that atomically checks
        /// `expected_location` inside `update_table`.
        fn with_expected_location(
            table: Table,
            expected_location: String,
            mode: FaultMode,
        ) -> Self {
            Self {
                table: std::sync::Mutex::new(table),
                expected_location: Some(expected_location),
                mode,
                update_calls: std::sync::atomic::AtomicUsize::new(0),
                fault_fired: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// Returns a snapshot of the catalog's current live table.
        fn current_table(&self) -> Table {
            self.table.lock().expect("catalog lock").clone()
        }

        /// Returns how many times `update_table` was invoked.
        fn update_call_count(&self) -> usize {
            self.update_calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Catalog for FaultInjectingCatalog {
        async fn list_namespaces(
            &self,
            _parent: Option<&NamespaceIdent>,
        ) -> iceberg::Result<Vec<NamespaceIdent>> {
            Err(PinnedHeadCatalog::unsupported("list_namespaces"))
        }

        async fn create_namespace(
            &self,
            _namespace: &NamespaceIdent,
            _properties: HashMap<String, String>,
        ) -> iceberg::Result<Namespace> {
            Err(PinnedHeadCatalog::unsupported("create_namespace"))
        }

        async fn get_namespace(&self, _namespace: &NamespaceIdent) -> iceberg::Result<Namespace> {
            Err(PinnedHeadCatalog::unsupported("get_namespace"))
        }

        async fn namespace_exists(&self, _namespace: &NamespaceIdent) -> iceberg::Result<bool> {
            Err(PinnedHeadCatalog::unsupported("namespace_exists"))
        }

        async fn update_namespace(
            &self,
            _namespace: &NamespaceIdent,
            _properties: HashMap<String, String>,
        ) -> iceberg::Result<()> {
            Err(PinnedHeadCatalog::unsupported("update_namespace"))
        }

        async fn drop_namespace(&self, _namespace: &NamespaceIdent) -> iceberg::Result<()> {
            Err(PinnedHeadCatalog::unsupported("drop_namespace"))
        }

        async fn list_tables(
            &self,
            _namespace: &NamespaceIdent,
        ) -> iceberg::Result<Vec<TableIdent>> {
            Err(PinnedHeadCatalog::unsupported("list_tables"))
        }

        async fn create_table(
            &self,
            _namespace: &NamespaceIdent,
            _creation: TableCreation,
        ) -> iceberg::Result<Table> {
            Err(PinnedHeadCatalog::unsupported("create_table"))
        }

        async fn load_table(&self, _table: &TableIdent) -> iceberg::Result<Table> {
            if matches!(self.mode, FaultMode::FailCommitAndReconcileLoad)
                && self.fault_fired.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    "simulated reconciliation load_table failure",
                ));
            }
            Ok(self.current_table())
        }

        async fn drop_table(&self, _table: &TableIdent) -> iceberg::Result<()> {
            Err(PinnedHeadCatalog::unsupported("drop_table"))
        }

        async fn purge_table(&self, _table: &TableIdent) -> iceberg::Result<()> {
            Err(PinnedHeadCatalog::unsupported("purge_table"))
        }

        async fn table_exists(&self, _table: &TableIdent) -> iceberg::Result<bool> {
            Err(PinnedHeadCatalog::unsupported("table_exists"))
        }

        async fn rename_table(&self, _src: &TableIdent, _dest: &TableIdent) -> iceberg::Result<()> {
            Err(PinnedHeadCatalog::unsupported("rename_table"))
        }

        async fn register_table(
            &self,
            _table: &TableIdent,
            _metadata_location: String,
        ) -> iceberg::Result<Table> {
            Err(PinnedHeadCatalog::unsupported("register_table"))
        }

        async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
            self.update_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.mode {
                FaultMode::CommitThenReturnAmbiguous => {
                    let current = self.current_table();
                    let staged = commit.apply(current)?;
                    *self.table.lock().expect("catalog lock") = staged;
                    self.fault_fired
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(iceberg::Error::new(
                        iceberg::ErrorKind::Unexpected,
                        "simulated lost response after snapshot commit",
                    )
                    .with_retryable(true))
                }
                FaultMode::FailCommitAndReconcileLoad => {
                    self.fault_fired
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(iceberg::Error::new(
                        iceberg::ErrorKind::Unexpected,
                        "simulated ambiguous transport error during commit",
                    )
                    .with_retryable(true))
                }
                FaultMode::ConcurrentDefinitionEdit => {
                    let mut guard = self.table.lock().expect("catalog lock");
                    if let Some(expected) = &self.expected_location
                        && guard.metadata_location() != Some(expected.as_str())
                    {
                        return Err(iceberg::Error::new(
                            iceberg::ErrorKind::CatalogCommitConflicts,
                            "atomic metadata_location CAS conflicted",
                        )
                        .with_retryable(true));
                    }
                    let staged = commit.apply(guard.clone())?;
                    *guard = staged.clone();
                    Ok(staged)
                }
            }
        }
    }

    /// Builds a local-filesystem-backed Iceberg `Table`, tenant binding, and
    /// one synthetic `DataFile` ready for `commit_bulk_load` fault tests.
    fn local_bulk_commit_fixture(
        dir: &tempfile::TempDir,
    ) -> (Table, TenantTableBinding, DataFile, TableVersion) {
        let table_dir = dir.path().join("tbl");
        std::fs::create_dir_all(table_dir.join("metadata")).expect("create metadata dir");
        let table_location = format!("file://{}", table_dir.display());
        let initial_metadata_location = format!(
            "{table_location}/metadata/00000-{}.metadata.json",
            Uuid::now_v7()
        );

        let schema = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                NestedField::required(
                    1,
                    wyrd_spec::vala::WYRD_INGESTED_AT,
                    Type::Primitive(PrimitiveType::Timestamptz),
                )
                .into(),
                NestedField::required(2, "id", Type::Primitive(PrimitiveType::Long)).into(),
            ])
            .build()
            .expect("schema builds");
        let partition_spec = iceberg::spec::UnboundPartitionSpec::builder()
            .add_partition_field(1, "wyrd_ingested_at_day", iceberg::spec::Transform::Day)
            .expect("partition field")
            .build();
        let props = HashMap::from([
            (
                crate::catalog::layout::TABLE_VERSION_PROPERTY.to_owned(),
                "1".to_owned(),
            ),
            (
                crate::catalog::layout::BLOOM_COLUMNS_PROPERTY.to_owned(),
                "[]".to_owned(),
            ),
        ]);
        let metadata = TableMetadataBuilder::new(
            schema,
            partition_spec,
            iceberg::spec::SortOrder::unsorted_order(),
            table_location.clone(),
            FormatVersion::V2,
            props,
        )
        .expect("metadata builder")
        .build()
        .expect("metadata builds")
        .metadata;

        let tenant = DataTenantId::new(Uuid::now_v7()).expect("valid tenant");
        let table_ref = crate::catalog::TableRef::new(
            crate::namespaces::BifrostNamespace::Datasets,
            "bulk_fault_test",
        );
        let binding = TenantTableBinding::resolve((tenant, table_ref)).expect("binding resolves");

        let table = Table::builder()
            .file_io(FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build())
            .metadata(metadata)
            .metadata_location(initial_metadata_location)
            .identifier(binding.table_ident())
            .runtime(iceberg::Runtime::current())
            .build()
            .expect("table builds");

        let mut df_builder = iceberg::spec::DataFileBuilder::default();
        df_builder
            .content(iceberg::spec::DataContentType::Data)
            .file_path(format!("{table_location}/data/bulk/1/00000-test.vortex"))
            .file_format(iceberg::spec::DataFileFormat::Parquet)
            .partition(iceberg::spec::Struct::from_iter([Some(
                iceberg::spec::Literal::int(20_000),
            )]))
            .record_count(42)
            .file_size_in_bytes(4096)
            .partition_spec_id(0);
        let data_file = df_builder.build().expect("data file builds");

        (table, binding, data_file, TableVersion::INITIAL)
    }

    /// Landed-but-unacknowledged commit: `update_table` persists the snapshot
    /// and then returns an ambiguous error; `commit_bulk_load` reconciles via
    /// `find_committed_bulk_op`, returns `CommitOutcome::Committed(receipt)`
    /// with exact metrics and snapshot_id, and does not duplicate the commit.
    #[tokio::test]
    async fn commit_reconciles_landed_but_unacknowledged_error_without_duplicating() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (table, binding, data_file, version) = local_bulk_commit_fixture(&dir);
        let bulk_op_id = Uuid::now_v7();
        let catalog = Arc::new(FaultInjectingCatalog::new(
            table.clone(),
            FaultMode::CommitThenReturnAmbiguous,
        ));

        let outcome = commit_bulk_load(BulkCommitParams {
            iceberg_catalog: Arc::clone(&catalog) as Arc<dyn Catalog>,
            binding: &binding,
            initial_table: table.clone(),
            pinned_table_uuid: table.metadata().uuid(),
            pinned_table_version: version,
            bulk_op_id,
            data_files: vec![data_file],
            rows_loaded: 42,
            bytes_written: 4096,
            max_retries: 3,
            commit_timeout: Duration::from_secs(5),
            monotonic_deadline: None,
        })
        .await
        .expect("reconciliation must recover committed receipt");

        let live = catalog.current_table();
        let expected_snapshot_id = live
            .metadata()
            .current_snapshot_id()
            .expect("snapshot landed in catalog");
        assert_eq!(
            outcome,
            CommitOutcome::Committed(BulkLoadReceipt {
                bulk_op_id,
                snapshot_id: expected_snapshot_id,
                table_version: version,
                rows_loaded: 42,
                files_written: 1,
                bytes_written: 4096,
            })
        );
        assert_eq!(
            catalog.update_call_count(),
            1,
            "must not re-attempt update_table after reconciling landed snapshot"
        );
        assert_eq!(live.metadata().snapshots().count(), 1);
    }

    /// Unresolved/indeterminate commit: when `update_table` returns an
    /// ambiguous error and the reconciliation `load_table` also fails,
    /// `commit_bulk_load` returns `BulkIngestError::CommitIndeterminate`.
    #[tokio::test]
    async fn commit_returns_indeterminate_when_update_and_reconciliation_load_both_fail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (table, binding, data_file, version) = local_bulk_commit_fixture(&dir);
        let bulk_op_id = Uuid::now_v7();
        let catalog = Arc::new(FaultInjectingCatalog::new(
            table.clone(),
            FaultMode::FailCommitAndReconcileLoad,
        ));

        let err = commit_bulk_load(BulkCommitParams {
            iceberg_catalog: Arc::clone(&catalog) as Arc<dyn Catalog>,
            binding: &binding,
            initial_table: table.clone(),
            pinned_table_uuid: table.metadata().uuid(),
            pinned_table_version: version,
            bulk_op_id,
            data_files: vec![data_file],
            rows_loaded: 42,
            bytes_written: 4096,
            max_retries: 3,
            commit_timeout: Duration::from_secs(5),
            monotonic_deadline: None,
        })
        .await
        .expect_err("unresolvable ambiguous error must return CommitIndeterminate");

        assert!(
            matches!(err, BulkIngestError::CommitIndeterminate { bulk_op_id: id, .. } if id == bulk_op_id),
            "expected CommitIndeterminate for {bulk_op_id}, got {err:?}"
        );
    }

    /// Concurrent definition-only edit (`alter_table`) preserving the snapshot
    /// ID while bumping `wyrd.table.version` and moving `metadata_location`
    /// must be fenced at the catalog boundary and fail with
    /// `TableVersionConflict` without committing stale-policy files.
    #[tokio::test]
    async fn commit_rejects_concurrent_definition_edit_preserving_snapshot_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (initial_table, binding, data_file, version) = local_bulk_commit_fixture(&dir);

        // Advance the live catalog table's definition version to 2 (property-
        // only edit preserving snapshot_id = None, schema_id = 0, spec_id = 0,
        // sort_order_id = 0) to simulate an in-flight `alter_table`.
        let bumped_metadata = initial_table
            .metadata()
            .clone()
            .into_builder(initial_table.metadata_location().map(str::to_owned))
            .set_properties(HashMap::from([(
                crate::catalog::layout::TABLE_VERSION_PROPERTY.to_owned(),
                "2".to_owned(),
            )]))
            .expect("bump table version property")
            .build()
            .expect("bumped metadata builds")
            .metadata;
        let bumped_location = format!(
            "{}/metadata/00001-{}.metadata.json",
            initial_table.metadata().location(),
            Uuid::now_v7()
        );
        let altered_live_table = Table::builder()
            .file_io(initial_table.file_io().clone())
            .metadata(bumped_metadata)
            .metadata_location(bumped_location)
            .identifier(initial_table.identifier().clone())
            .runtime(iceberg::Runtime::current())
            .build()
            .expect("altered table builds");

        let catalog = Arc::new(FaultInjectingCatalog::with_expected_location(
            altered_live_table,
            initial_table
                .metadata_location()
                .expect("initial metadata location")
                .to_owned(),
            FaultMode::ConcurrentDefinitionEdit,
        ));

        let err = commit_bulk_load(BulkCommitParams {
            iceberg_catalog: Arc::clone(&catalog) as Arc<dyn Catalog>,
            binding: &binding,
            initial_table: initial_table.clone(),
            pinned_table_uuid: initial_table.metadata().uuid(),
            pinned_table_version: version,
            bulk_op_id: Uuid::now_v7(),
            data_files: vec![data_file],
            rows_loaded: 42,
            bytes_written: 4096,
            max_retries: 3,
            commit_timeout: Duration::from_secs(5),
            monotonic_deadline: None,
        })
        .await
        .expect_err("concurrent definition edit must fail with TableVersionConflict");

        assert!(
            matches!(
                err,
                BulkIngestError::TableVersionConflict { table_version, .. }
                    if table_version == TableVersion::new(2).expect("valid version")
            ),
            "expected TableVersionConflict(2), got {err:?}"
        );
        assert_eq!(
            catalog.update_call_count(),
            1,
            "atomic catalog CAS must reject stale metadata inside update_table"
        );
        assert_eq!(catalog.current_table().metadata().snapshots().count(), 0);
    }
}
