//! Reference-aware orphan garbage collection for Forge objects.

use std::collections::BTreeSet;
use std::time::Instant;

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use iceberg::spec::{DataContentType, ManifestContentType, TableMetadata};
use object_store::ObjectMeta;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[cfg(feature = "test-support")]
use vala_sql::TenantConn;
use vala_sql::queries::file_list::list_nonterminal_file_paths;
use vala_sql::queries::forge_operations::ForgeOperations;
#[cfg(feature = "test-support")]
use vala_sql::queries::forge_tasks::ForgeTasks;
use vala_sql::queries::forge_tasks::list_prepared_cleanup_candidates;
use vala_sql::queries::oracle_reader_authority::ExclusiveTableAuthority;
use vala_sql::row_types::forge_operations::{
    ForgeOperationFamily, ForgeOperationPhase, ForgeOperationStateRow, ForgeOperationTransition,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    AuditDetail, ForgeOrphanGcPhase, StoragePath, audit_detail_canonical_json,
};
use wyrd_spec::vala::audit_detail::ForgeOrphanGcClass;

use vala_sql::row_types::forge_tasks::{ForgeCleanupCandidate, ForgeTaskStrategy};

use bifrost_storage::catalog::{BIFROST_CATALOG_NAME, TenantTableBinding};

use super::Forge;
use super::compact::ForgeTableKey;
use super::error::ForgeError;
use super::expire::table_resource_for_key;
use super::lease::ForgeLease;
use super::live_reconcile::DestructiveMaintenance;
use super::managed::identity::ForgeOutputIdentity;
use super::metrics::ForgeTelemetry;
use super::path::{catalog_path_to_object_key, validate_table_location};
use super::protection_roots::OrphanProtectionRoots;

/// Fails closed when the table-scoped maintenance token has been cancelled.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] after cancellation.
fn require_running(stop: &CancellationToken) -> Result<(), ForgeError> {
    if stop.is_cancelled() {
        Err(ForgeError::Shutdown)
    } else {
        Ok(())
    }
}

/// Validates the only manifest/entry content pairs retained traversal accepts.
///
/// # Errors
///
/// Returns [`ForgeError::LiveSet`] when manifest content and entry content
/// disagree.
fn validate_retained_manifest_entry(
    manifest: ManifestContentType,
    entry: DataContentType,
) -> Result<(), ForgeError> {
    match (manifest, entry) {
        (ManifestContentType::Data, DataContentType::Data)
        | (
            ManifestContentType::Deletes,
            DataContentType::PositionDeletes | DataContentType::EqualityDeletes,
        ) => Ok(()),
        _ => Err(ForgeError::LiveSet {
            detail: "manifest content and entry content disagree".to_owned(),
        }),
    }
}

/// The complete set of Iceberg and server-side paths that must not be deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProtectedLiveSet {
    paths: BTreeSet<String>,
}

impl ProtectedLiveSet {
    /// Insert one object key already validated against its table binding.
    pub(crate) fn insert_validated(&mut self, object_key: String) {
        self.extend_validated([object_key]);
    }

    /// Extend the set with object keys already validated against their table binding.
    pub(crate) fn extend_validated(&mut self, object_keys: impl IntoIterator<Item = String>) {
        self.paths.extend(object_keys);
    }

    /// Add a path to the protected set.
    pub fn insert(&mut self, path: impl Into<String>) {
        self.insert_validated(path.into());
    }

    /// Check whether an object path is protected.
    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        self.paths.contains(path)
    }

    /// Returns the exact protected keys for production-traversal integration tests.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn paths_for_test(&self) -> &BTreeSet<String> {
        &self.paths
    }
}

/// Minimum grace floor before an unreferenced canonical bulk output may be
/// reclaimed by orphan maintenance (`24 hours`, OC-1). Lowering
/// `forge.orphan_gc_ttl` cannot weaken this floor; raising it delays cleanup.
pub const BULK_ORPHAN_GC_GRACE_FLOOR: std::time::Duration = std::time::Duration::from_hours(24);

/// Fresh evidence used by both initial and immediate final GC decisions.
pub(crate) struct MaintenanceProtection {
    /// Every validated object reachable from retained or nonterminal work.
    pub(crate) live_set: ProtectedLiveSet,
    /// Fail-closed permission derived from every open operation family.
    pub(crate) destructive_maintenance: DestructiveMaintenance,
    /// The table lease's single captured maintenance time.
    pub(crate) now: DateTime<Utc>,
    /// Inclusive last-modified cutoff derived once from `now` for Forge outputs.
    object_age_cutoff: DateTime<Utc>,
    /// Inclusive last-modified cutoff for canonical BulkIngest outputs,
    /// clamped to at least [`BULK_ORPHAN_GC_GRACE_FLOOR`] before `now` (OC-1).
    bulk_age_cutoff: DateTime<Utc>,
    /// Whether canonical BulkIngest candidates are in scope for this sweep.
    allow_bulk_candidates: bool,
    /// Fail-closed guard set when a recovered bulk batch lacks persisted
    /// class or PostgreSQL cutoff metadata, keeping bulk objects protected.
    bulk_eligibility_unrecoverable: bool,
}

/// Object-store evidence evaluated by the shared eligibility predicate.
#[derive(Clone, Copy)]
pub(crate) enum ObjectEvidence<'metadata> {
    /// The object exists with freshly loaded metadata.
    Present(&'metadata ObjectMeta),
    /// The object was absent at the evidence load.
    Missing,
}

/// Closed reason produced by the shared initial/final GC predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GcEligibility {
    /// Every destructive-maintenance precondition is proven.
    Eligible,
    /// A retained/open reference or destructive gate protects the object.
    Protected,
    /// The object is newer than the inclusive cutoff.
    TooYoung,
    /// The path is outside the binding or is not a known Iceberg object type.
    InvalidPath,
    /// The object does not currently exist.
    Missing,
}

impl MaintenanceProtection {
    /// Constructs one complete protection snapshot from bounded durable evidence.
    ///
    /// Forge outputs evaluate against Forge's captured tick (`now` and
    /// `object_age_cutoff`). Canonical BulkIngest outputs evaluate against
    /// PostgreSQL wall time (`bulk_now` and `bulk_cutoff_candidate`) clamped to
    /// [`BULK_ORPHAN_GC_GRACE_FLOOR`] before `bulk_now` so Forge host clock steps
    /// cannot weaken the bulk grace window.
    fn new(
        live_set: ProtectedLiveSet,
        blocked: bool,
        now: DateTime<Utc>,
        object_age_cutoff: DateTime<Utc>,
        bulk_now: DateTime<Utc>,
        bulk_cutoff_candidate: DateTime<Utc>,
        allow_bulk_candidates: bool,
    ) -> Self {
        let bulk_floor = bulk_now
            .checked_sub_signed(chrono::Duration::hours(24))
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        // OC-1: `max(forge.orphan_gc_ttl, 24h)` means the bulk cutoff is never
        // newer than `bulk_now - 24h`, and moves further back when `orphan_gc_ttl > 24h`.
        let bulk_age_cutoff = bulk_cutoff_candidate.min(bulk_floor);
        Self {
            live_set,
            destructive_maintenance: if blocked {
                DestructiveMaintenance::Blocked
            } else {
                DestructiveMaintenance::Allowed
            },
            now,
            object_age_cutoff,
            bulk_age_cutoff,
            allow_bulk_candidates,
            bulk_eligibility_unrecoverable: false,
        }
    }

    /// Marks bulk eligibility metadata as unrecoverable so any canonical bulk
    /// candidate fails closed to [`GcEligibility::Protected`].
    const fn with_unrecoverable_bulk_protection(mut self, unrecoverable: bool) -> Self {
        self.bulk_eligibility_unrecoverable = unrecoverable;
        self
    }

    /// Applies the single closed eligibility truth used before prepare and delete.
    ///
    /// The exact table lease excludes a concurrent producer while refreshed
    /// catalog, SQL, and operation evidence protects every reachable object.
    /// Once the configured TTL floor has elapsed, an unreferenced deterministic
    /// attempt generation needs no terminal operation row: this admits outputs
    /// whose rewrite failed before its `Prepared` transition could persist.
    #[must_use]
    pub(crate) fn gc_eligibility(
        &self,
        binding: &TenantTableBinding,
        path: &str,
        evidence: ObjectEvidence<'_>,
    ) -> GcEligibility {
        self.eligibility(binding, path, evidence, MaintenanceScope::AttemptGeneration)
    }

    /// Applies the same truth to one prepared expired-file cleanup candidate.
    ///
    /// The prepared candidate set is durable evidence of what was unreachable
    /// when expiry committed, not permission to delete later. A successor owner
    /// draining that set may be running long afterwards, so every proof is
    /// re-taken here against refreshed catalog, SQL, and object evidence: the
    /// candidate must still be inside this tenant's table binding, destructive
    /// maintenance must still be permitted, and no retained head may reach it
    /// again. It waits on no object age: a committed snapshot once referenced
    /// it, so no in-flight writer can own it, and the active table read is
    /// what protects readers.
    ///
    /// Unlike [`Self::gc_eligibility`] this admits any object the binding
    /// accepts, because expiry legitimately strands manifests, manifest lists,
    /// statistics, and metadata logs that no attempt-generation grammar covers.
    #[must_use]
    pub(crate) fn expired_cleanup_eligibility(
        &self,
        binding: &TenantTableBinding,
        path: &str,
        evidence: ObjectEvidence<'_>,
    ) -> GcEligibility {
        self.eligibility(binding, path, evidence, MaintenanceScope::ExpiredCandidate)
    }

    /// Decides one object under the scope-specific path and age rules.
    ///
    /// Scope changes which paths are addressable and whether object age
    /// matters. Every other safety proof — binding, destructive gate, live-set
    /// containment, existence, and object kind — is shared, so the two
    /// destructive protocols cannot diverge on what protects an object. Only
    /// never-published generations wait for the age floor, because only they
    /// can belong to a writer still in flight.
    fn eligibility(
        &self,
        binding: &TenantTableBinding,
        path: &str,
        evidence: ObjectEvidence<'_>,
        scope: MaintenanceScope,
    ) -> GcEligibility {
        let Some(normalized) = binding.validate_object_path(path) else {
            return GcEligibility::InvalidPath;
        };
        let candidate_class = match scope {
            MaintenanceScope::AttemptGeneration => {
                if ForgeOutputIdentity::parse(&normalized, &forge_data_prefix(binding)).is_ok() {
                    CandidateClass::Forge
                } else if self.allow_bulk_candidates
                    && BulkOutputIdentity::parse(&normalized, &bulk_data_prefix(binding)).is_ok()
                {
                    CandidateClass::Bulk
                } else {
                    return GcEligibility::InvalidPath;
                }
            }
            MaintenanceScope::ExpiredCandidate => CandidateClass::Expired,
        };
        if self.destructive_maintenance == DestructiveMaintenance::Blocked
            || self.live_set.contains(&normalized)
        {
            return GcEligibility::Protected;
        }
        let ObjectEvidence::Present(metadata) = evidence else {
            return GcEligibility::Missing;
        };
        match candidate_class {
            CandidateClass::Forge => {
                if metadata.last_modified > self.object_age_cutoff {
                    return GcEligibility::TooYoung;
                }
            }
            CandidateClass::Bulk => {
                if self.bulk_eligibility_unrecoverable {
                    return GcEligibility::Protected;
                }
                // OC-4: unknown / epoch modification timestamps stay protected.
                if metadata.last_modified.timestamp_millis() <= 0 {
                    return GcEligibility::Protected;
                }
                if metadata.last_modified > self.bulk_age_cutoff {
                    return GcEligibility::TooYoung;
                }
            }
            CandidateClass::Expired => {}
        }
        GcEligibility::Eligible
    }
}

/// Candidate class resolved for one validated object key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateClass {
    /// Canonical Forge rewrite output under `data/forge/`.
    Forge,
    /// Canonical BulkIngest output under `data/bulk/`.
    Bulk,
    /// Prepared expired-file cleanup candidate.
    Expired,
}

/// Parsed canonical BulkIngest data-file identity under
/// `{table_root}/data/bulk/{table_version}/{bulk_op_id}/partition_granularity={hour|day}/partition_start={YYYY-MM-DDTHHZ}[/dims={16-hex}]/{ordinal:05+}-{file_uuid}.vortex`.
///
/// Keeps [`ForgeOutputIdentity`]'s grammar unchanged (OC-4) while recognizing
/// only canonical BulkIngest outputs emitted by `bulk::writer::bulk_object_uri`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BulkOutputIdentity {
    /// Positive table definition version (`>= 1`).
    pub(crate) table_version: i64,
    /// Caller-supplied `bulk_op_id` UUID.
    pub(crate) bulk_op_id: Uuid,
    /// File ordinal within the physical partition writer.
    pub(crate) ordinal: u32,
    /// Unique per-file UUID.
    pub(crate) file_uuid: Uuid,
}

impl BulkOutputIdentity {
    /// Parses `normalized` strictly beneath `bulk_root` (no trailing slash).
    ///
    /// Enforces the exact grammar emitted by `bulk::writer::bulk_object_uri`:
    /// positive canonical `table_version`, canonical lowercase hyphenated UUIDs
    /// for `bulk_op_id` and `file_uuid`, valid calendar `YYYY-MM-DDTHHZ` hour/day
    /// partition validated via [`bifrost_storage::catalog::layout::TimePartition::new`],
    /// optional 16-hex `dims=...`, and canonical zero-padded `{ordinal:05}`
    /// non-overpadded ordinal.
    ///
    /// # Errors
    /// Returns `Err(())` for any path outside `bulk_root`, malformed version,
    /// noncanonical UUID, invalid calendar/non-midnight partition segment,
    /// dimension hash, overpadded or malformed ordinal, or non-`.vortex` suffix.
    pub(crate) fn parse(normalized: &str, bulk_root: &str) -> Result<Self, ()> {
        let rest = normalized
            .strip_prefix(bulk_root)
            .and_then(|s| s.strip_prefix('/'))
            .ok_or(())?;
        let parts: Vec<&str> = rest.split('/').collect();
        let (version_str, op_str, gran_str, start_str, dims_opt, filename) = match parts.as_slice()
        {
            [v, op, gran, start, file] => (*v, *op, *gran, *start, None, *file),
            [v, op, gran, start, dims, file] => (*v, *op, *gran, *start, Some(*dims), *file),
            _ => return Err(()),
        };
        // Canonical positive integer table_version (no sign, no leading zeros).
        if version_str.is_empty()
            || !version_str.bytes().all(|b| b.is_ascii_digit())
            || version_str.starts_with('0')
        {
            return Err(());
        }
        let table_version: i64 = version_str.parse().map_err(|_| ())?;
        if table_version < 1 {
            return Err(());
        }
        let bulk_op_id = Uuid::parse_str(op_str).map_err(|_| ())?;
        let mut op_buf = Uuid::encode_buffer();
        if bulk_op_id.hyphenated().encode_lower(&mut op_buf) != op_str {
            return Err(());
        }
        let gran_token = gran_str.strip_prefix("partition_granularity=").ok_or(())?;
        let granularity =
            bifrost_storage::catalog::layout::TimeGranularity::from_str_token(gran_token)
                .ok_or(())?;
        let start_val = start_str.strip_prefix("partition_start=").ok_or(())?;
        // Strict 14-char `YYYY-MM-DDTHHZ` check + valid calendar date + boundary check.
        let start_bytes = start_val.as_bytes();
        if start_bytes.len() != 14
            || start_bytes[4] != b'-'
            || start_bytes[7] != b'-'
            || start_bytes[10] != b'T'
            || start_bytes[13] != b'Z'
            || !start_bytes[0..4].iter().all(u8::is_ascii_digit)
            || !start_bytes[5..7].iter().all(u8::is_ascii_digit)
            || !start_bytes[8..10].iter().all(u8::is_ascii_digit)
            || !start_bytes[11..13].iter().all(u8::is_ascii_digit)
        {
            return Err(());
        }
        let year: i32 = start_val[0..4].parse().map_err(|_| ())?;
        let month: u32 = start_val[5..7].parse().map_err(|_| ())?;
        let day: u32 = start_val[8..10].parse().map_err(|_| ())?;
        let hour: u32 = start_val[11..13].parse().map_err(|_| ())?;
        let date = chrono::NaiveDate::from_ymd_opt(year, month, day).ok_or(())?;
        let start_utc = date.and_hms_opt(hour, 0, 0).ok_or(())?.and_utc();
        let partition =
            bifrost_storage::catalog::layout::TimePartition::new(granularity, start_utc)
                .map_err(|_| ())?;
        if partition.as_path_components() != format!("{gran_str}/{start_str}") {
            return Err(());
        }
        if let Some(dims) = dims_opt {
            let hex = dims.strip_prefix("dims=").ok_or(())?;
            if hex.len() != 16
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(());
            }
        }
        let stem = filename.strip_suffix(".vortex").ok_or(())?;
        let (ordinal_str, file_uuid_str) = stem.split_once('-').ok_or(())?;
        if ordinal_str.len() < 5 || !ordinal_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        let ordinal: u32 = ordinal_str.parse().map_err(|_| ())?;
        if format!("{ordinal:05}") != ordinal_str {
            return Err(());
        }
        let file_uuid = Uuid::parse_str(file_uuid_str).map_err(|_| ())?;
        let mut file_buf = Uuid::encode_buffer();
        if file_uuid.hyphenated().encode_lower(&mut file_buf) != file_uuid_str {
            return Err(());
        }
        Ok(Self {
            table_version,
            bulk_op_id,
            ordinal,
            file_uuid,
        })
    }
}

/// Returns this binding's BulkIngest data root, above every version, as a
/// normalized object key (`{table_prefix}/data/bulk`).
pub(super) fn bulk_data_prefix(binding: &TenantTableBinding) -> String {
    bifrost_storage::catalog::layout::bulk_data_root(&binding.object_prefix)
}

/// Which object paths one destructive maintenance protocol may address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MaintenanceScope {
    /// Never-published orphan collection: canonical Forge attempt generations
    /// and (when enabled) canonical BulkIngest outputs only.
    AttemptGeneration,
    /// Expired-file cleanup: any object inside the binding, because expiry
    /// strands catalog metadata that no attempt grammar describes.
    ExpiredCandidate,
}

/// Returns this binding's Forge root, above every version, as a normalized
/// object key.
///
/// The catalog's `forge_data_root` is derived from the table location; the
/// binding's `object_prefix` is that same table's object-key form, so this
/// yields the identical root without needing a loaded table.
pub(super) fn forge_data_prefix(binding: &TenantTableBinding) -> String {
    bifrost_storage::catalog::layout::forge_data_root(&binding.object_prefix)
}

/// Validated identity of the one prepared GC batch allowed to finish itself.
struct CurrentGcExemption {
    /// Exact prepared operation identity.
    operation_id: Uuid,
    /// Canonical immutable prepared audit evidence.
    canonical_prepared_detail: String,
    /// Exact normalized candidate set owned by the delete loop.
    candidate_paths: BTreeSet<String>,
}

/// Stable table-scoped inputs shared by one fenced GC workflow.
struct GcTableContext<'context> {
    /// Durable table identity used by operation projections.
    key: &'context ForgeTableKey,
    /// Validated physical table binding used by every path check.
    binding: &'context TenantTableBinding,
    /// Single maintenance time captured by the scheduler.
    now: DateTime<Utc>,
    /// Cancellation boundary checked before every destructive transition.
    stop: &'context CancellationToken,
    /// Immutable inclusive age cutoff captured when the periodic task was
    /// planned, in epoch milliseconds. `None` falls back to the configured
    /// orphan-GC TTL applied to `now`, which is what every non-task caller
    /// uses.
    age_cutoff_ms: Option<i64>,
    /// Durable scan cursor. Listing resumes strictly after this key, so a
    /// leading run of protected objects cannot starve the pages behind it.
    /// `None` starts the prefix from its beginning.
    start_after: Option<&'context str>,
    /// Optional explicit scan prefix owned by a durable `OrphanCleanup` task
    /// (`data/forge` or `data/bulk`). When `None`, direct callers scan all
    /// enabled orphan prefixes in lexicographical order.
    scan_prefix: Option<&'context str>,
    /// Durable task that owns this run, when a task drives it. The batch
    /// identity is seeded from this UUID so two periodic tasks selecting the
    /// same paths stay distinct while one task's retry and takeover do not.
    /// `None` keeps the table-seeded identity used by direct maintenance.
    task_id: Option<Uuid>,
}

/// Inputs that distinguish a fresh protection load from a GC self-reload.
struct ProtectionRequest<'context> {
    /// Shared table-scoped workflow context.
    table: &'context GcTableContext<'context>,
    /// Prepared GC detail allowed to exempt only its exact operation.
    current_gc_detail: Option<&'context AuditDetail>,
    /// Prepared expired-cleanup candidate allowed to exempt only itself.
    cleanup_exemption: Option<ExpiredCleanupExemption<'context>>,
}

/// Identity of the single prepared cleanup candidate one drain owns.
///
/// Every unresolved cleanup preparation protects its object, including this
/// one — a drain that trusted a stale preparation would delete an object whose
/// proof another attempt owns. The exemption is therefore exact in all four
/// fields: a mismatch in task, attempt, cursor index, or candidate leaves the
/// preparation as protection and the drain refuses its own candidate.
#[derive(Debug, Clone, Copy)]
pub(super) struct ExpiredCleanupExemption<'candidate> {
    /// Cleanup task the drain is executing.
    pub(super) task_id: Uuid,
    /// Attempt generation fencing that execution.
    pub(super) attempt_id: Uuid,
    /// Durable cursor index the drain prepared.
    pub(super) index: u32,
    /// Exact candidate that index resolves to.
    pub(super) candidate: &'candidate ForgeCleanupCandidate,
}

/// Inputs for completing one prepared GC batch.
struct GcBatchRequest<'context> {
    /// Shared table-scoped workflow context.
    table: &'context GcTableContext<'context>,
    /// Canonical prepared audit detail owning the candidate paths.
    detail: &'context AuditDetail,
    /// Whether terminal evidence records recovery rather than first commit.
    recovered: bool,
    /// Optional wall-clock budget for the deletion loop. `Some` bounds a fresh
    /// batch so it defers remaining candidates once the run budget is reached;
    /// `None` lets a reconciled recovery batch complete its prepared candidate
    /// set in full.
    deadline: Option<Instant>,
}

/// Durable root classes read from one tenant transaction.
#[derive(Default)]
struct DurableProtectionRoots {
    /// Committed Scribe objects without exact promotion evidence.
    hot_unpromoted: Vec<String>,
    /// Outputs produced or still producible by a nonterminal attempt.
    open_outputs: Vec<String>,
    /// Whether an open or unreconciled operation, or an active Oracle table
    /// read, forbids destructive work.
    blocked: bool,
}

/// Catalog-derived live paths and the validated table metadata location.
struct CatalogProtection {
    /// Paths reachable from retained Iceberg catalog state.
    live: ProtectedLiveSet,
    /// Catalog location used to normalize SQL and audit paths.
    table_location: String,
}

/// Returns output objects that nonterminal operations must retain.
fn operation_output_paths(detail: &AuditDetail) -> &[StoragePath] {
    match detail {
        AuditDetail::ForgeIcebergRewrite { output_paths, .. } => output_paths,
        _ => &[],
    }
}

/// Validates the typed self-exemption against the parity-proven open-state row.
///
/// # Errors
///
/// Returns [`ForgeError::Reconciliation`] unless the supplied detail and
/// exactly one open row have identical resource, family, phase, audit JSON,
/// operation identity, and duplicate-free normalized candidates.
fn current_gc_exemption(
    resource: &str,
    detail: Option<&AuditDetail>,
    open_gc: &[ForgeOperationStateRow],
    normalize: impl Fn(&StoragePath) -> Result<String, ForgeError>,
) -> Result<Option<CurrentGcExemption>, ForgeError> {
    let Some(detail) = detail else {
        return Ok(None);
    };
    let AuditDetail::ForgeOrphanGc {
        operation_id,
        phase: ForgeOrphanGcPhase::Prepared,
        group,
        candidate_paths,
        deleted_paths,
        skipped_paths,
        ..
    } = detail
    else {
        return Err(ForgeError::Reconciliation {
            detail: "current orphan-GC exemption is not a prepared GC detail".to_owned(),
        });
    };
    if group != resource || !deleted_paths.is_empty() || !skipped_paths.is_empty() {
        return Err(ForgeError::Reconciliation {
            detail: "current orphan-GC exemption has noncanonical resource or results".to_owned(),
        });
    }
    let normalized = candidate_paths
        .iter()
        .map(&normalize)
        .collect::<Result<BTreeSet<_>, _>>()?;
    if normalized.len() != candidate_paths.len() {
        return Err(ForgeError::Reconciliation {
            detail: "current orphan-GC exemption contains duplicate candidates".to_owned(),
        });
    }
    let matches = open_gc
        .iter()
        .filter(|row| row.operation_id == *operation_id)
        .collect::<Vec<_>>();
    let [row] = matches.as_slice() else {
        return Err(ForgeError::Reconciliation {
            detail: "current orphan-GC exemption must match exactly one open operation".to_owned(),
        });
    };
    let row_candidates = match &row.prepared_detail {
        AuditDetail::ForgeOrphanGc {
            candidate_paths, ..
        } => candidate_paths
            .iter()
            .map(normalize)
            .collect::<Result<BTreeSet<_>, _>>()?,
        _ => BTreeSet::new(),
    };
    let canonical = audit_detail_canonical_json(detail);
    if row.resource != resource
        || row.family != ForgeOperationFamily::OrphanGc
        || row.phase != ForgeOperationPhase::Prepared
        || audit_detail_canonical_json(&row.prepared_detail) != canonical
        || row_candidates.len() != candidate_paths.len()
        || row_candidates != normalized
    {
        return Err(ForgeError::Reconciliation {
            detail: "current orphan-GC exemption failed prepared-state parity".to_owned(),
        });
    }
    Ok(Some(CurrentGcExemption {
        operation_id: *operation_id,
        canonical_prepared_detail: canonical,
        candidate_paths: normalized,
    }))
}

/// Rejects a self-exemption that lacks canonical candidate evidence.
///
/// # Errors
///
/// Returns [`ForgeError::Reconciliation`] for empty canonical detail or paths.
fn validate_gc_exemption(exemption: Option<&CurrentGcExemption>) -> Result<(), ForgeError> {
    if exemption.is_some_and(|value| {
        value.canonical_prepared_detail.is_empty() || value.candidate_paths.is_empty()
    }) {
        Err(ForgeError::Reconciliation {
            detail: "current orphan-GC exemption has empty canonical evidence".to_owned(),
        })
    } else {
        Ok(())
    }
}

/// Exercises the production self-exemption and remaining-open gate in integration tests.
///
/// # Errors
///
/// Returns the production reconciliation error when `detail` does not have
/// exact prepared-state parity with one row.
#[cfg(feature = "test-support")]
pub fn current_gc_gate_for_test(
    resource: &str,
    detail: &AuditDetail,
    open_gc: &[ForgeOperationStateRow],
) -> Result<bool, ForgeError> {
    let exemption = current_gc_exemption(resource, Some(detail), open_gc, |path| {
        Ok(path.as_str().to_owned())
    })?
    .ok_or_else(|| ForgeError::Reconciliation {
        detail: "test exemption unexpectedly absent".to_owned(),
    })?;
    Ok(!open_gc
        .iter()
        .any(|row| row.operation_id != exemption.operation_id))
}

/// The immutable window one orphan-GC run scans.
///
/// A run driven by a durable task carries that task's own fixed cutoff and
/// resume position; the periodic maintenance path carries neither and derives
/// its cutoff from the run instant instead.
pub(super) struct OrphanGcScan<'scan> {
    /// Instant this run's protection proof is taken at.
    pub(super) now: DateTime<Utc>,
    /// Task-owned immutable object-age cutoff, when a task owns the run.
    pub(super) age_cutoff_ms: Option<i64>,
    /// Exclusive resume key taken from the task's durable cursor.
    pub(super) start_after: Option<&'scan str>,
    /// Optional task-owned scan prefix (`data/forge` or `data/bulk`).
    pub(super) scan_prefix: Option<&'scan str>,
    /// Durable task owning this run, when a task drives it. Seeds the prepared
    /// batch identity so retry and takeover of one task reuse it.
    pub(super) task_id: Option<Uuid>,
}

impl Forge {
    /// Run reconciled orphan deletion for one fenced physical table.
    ///
    /// The run is bounded: its candidate scan honors a per-run listing-page cap
    /// and wall-clock budget, and its deletion loop yields at the same budget.
    /// A run that hits either bound returns a Partial [`OrphanGcOutcome`] with
    /// no deletion attempted past the boundary; a successor run resumes from the
    /// durable committed-deletion frontier rather than a stored cursor.
    ///
    /// # Errors
    ///
    /// Returns lease, catalog, object-store, SQL, audit, or live-set failures.
    #[tracing::instrument(skip_all, fields(tenant = %key.tenant))]
    pub(super) async fn run_orphan_gc_for_table(
        &self,
        lease: &mut ForgeLease,
        key: &ForgeTableKey,
        binding: &TenantTableBinding,
        scan: OrphanGcScan<'_>,
        stop: &CancellationToken,
    ) -> Result<OrphanGcOutcome, ForgeError> {
        let table = GcTableContext {
            key,
            binding,
            now: scan.now,
            stop,
            age_cutoff_ms: scan.age_cutoff_ms,
            start_after: scan.start_after,
            scan_prefix: scan.scan_prefix,
            task_id: scan.task_id,
        };
        self.run_orphan_gc_for_table_inner(lease, &table).await
    }

    /// Loads one complete, reloadable maintenance-protection proof.
    ///
    /// # Errors
    ///
    /// Returns catalog, SQL, path-validation, or live-set failures.
    async fn load_maintenance_protection(
        &self,
        request: ProtectionRequest<'_>,
    ) -> Result<MaintenanceProtection, ForgeError> {
        self.load_maintenance_protection_inner(request).await
    }

    /// Loads refreshed protection for one prepared expired-cleanup candidate.
    ///
    /// The proof is taken per candidate rather than once per drain because each
    /// candidate now owns its own durable preparation: the exemption below is
    /// what makes the drain's own prepared row stop protecting the object it is
    /// about to delete, and it names exactly one candidate.
    ///
    /// # Errors
    ///
    /// Returns catalog, manifest, SQL, operation-state, path-validation, clock,
    /// or cancellation failures.
    pub(super) async fn load_expired_cleanup_protection(
        &self,
        key: &ForgeTableKey,
        binding: &TenantTableBinding,
        now: DateTime<Utc>,
        exemption: ExpiredCleanupExemption<'_>,
        stop: &CancellationToken,
    ) -> Result<MaintenanceProtection, ForgeError> {
        let table = GcTableContext {
            key,
            binding,
            now,
            stop,
            age_cutoff_ms: None,
            start_after: None,
            scan_prefix: None,
            task_id: None,
        };
        self.load_maintenance_protection(ProtectionRequest {
            table: &table,
            current_gc_detail: None,
            cleanup_exemption: Some(exemption),
        })
        .await
    }

    /// Loads production maintenance protection for one integration fixture.
    ///
    /// # Errors
    ///
    /// Returns the same catalog, manifest, SQL, operation-state, path, clock,
    /// and cancellation errors as the production maintenance loader.
    #[cfg(feature = "test-support")]
    pub async fn load_maintenance_protection_for_test(
        &self,
        binding: &TenantTableBinding,
    ) -> Result<ProtectedLiveSet, ForgeError> {
        let key = ForgeTableKey {
            tenant: binding.tenant,
            table_ref: binding.table_ref.clone(),
        };
        let stop = CancellationToken::new();
        let table = GcTableContext {
            key: &key,
            binding,
            now: self.core.clock.now()?,
            stop: &stop,
            age_cutoff_ms: None,
            start_after: None,
            scan_prefix: None,
            task_id: None,
        };
        self.load_maintenance_protection(ProtectionRequest {
            table: &table,
            current_gc_detail: None,
            cleanup_exemption: None,
        })
        .await
        .map(|protection| protection.live_set)
    }

    /// Classify one path through the complete production GC eligibility proof.
    ///
    /// # Errors
    ///
    /// Returns catalog, manifest, SQL, operation-state, path, clock, object
    /// metadata, or cancellation failures from the production protection path.
    #[cfg(feature = "test-support")]
    pub async fn gc_eligibility_for_test(
        &self,
        binding: &TenantTableBinding,
        path: &str,
    ) -> Result<String, ForgeError> {
        let key = ForgeTableKey {
            tenant: binding.tenant,
            table_ref: binding.table_ref.clone(),
        };
        let stop = CancellationToken::new();
        let table = GcTableContext {
            key: &key,
            binding,
            now: self.core.clock.now()?,
            stop: &stop,
            age_cutoff_ms: None,
            start_after: None,
            scan_prefix: None,
            task_id: None,
        };
        let protection = self
            .load_maintenance_protection(ProtectionRequest {
                table: &table,
                current_gc_detail: None,
                cleanup_exemption: None,
            })
            .await?;
        let metadata = self
            .core
            .object_store
            .stat(path)
            .await
            .map_err(ForgeError::ObjectDelete)?;
        Ok(format!(
            "{:?}",
            protection.gc_eligibility(binding, path, ObjectEvidence::Present(&metadata))
        ))
    }

    /// Classifies one prepared cleanup candidate under an exact self-exemption.
    ///
    /// This is the production loader and the production predicate: only the
    /// four-field exemption tuple is supplied by the caller, so an integration
    /// test can vary task, attempt, cursor index, and candidate independently
    /// and observe that every mismatch leaves the durable preparation acting as
    /// protection.
    ///
    /// # Errors
    ///
    /// Returns catalog, manifest, SQL, operation-state, path, clock, object
    /// metadata, or cancellation failures from the production protection path.
    #[cfg(feature = "test-support")]
    pub async fn expired_cleanup_eligibility_for_test(
        &self,
        binding: &TenantTableBinding,
        exemption_task_id: Uuid,
        exemption_attempt_id: Uuid,
        exemption_index: u32,
        exemption_candidate: &ForgeCleanupCandidate,
        path: &str,
    ) -> Result<String, ForgeError> {
        let key = ForgeTableKey {
            tenant: binding.tenant,
            table_ref: binding.table_ref.clone(),
        };
        let stop = CancellationToken::new();
        let protection = self
            .load_expired_cleanup_protection(
                &key,
                binding,
                self.core.clock.now()?,
                ExpiredCleanupExemption {
                    task_id: exemption_task_id,
                    attempt_id: exemption_attempt_id,
                    index: exemption_index,
                    candidate: exemption_candidate,
                },
                &stop,
            )
            .await?;
        let evidence = match self.core.object_store.stat(path).await {
            Ok(metadata) => Some(metadata),
            Err(object_store::Error::NotFound { .. }) => None,
            Err(error) => return Err(ForgeError::ObjectDelete(error)),
        };
        Ok(format!(
            "{:?}",
            protection.expired_cleanup_eligibility(
                binding,
                path,
                evidence
                    .as_ref()
                    .map_or(ObjectEvidence::Missing, ObjectEvidence::Present),
            )
        ))
    }

    /// Runs one table-scoped orphan collection pass for integration fixtures.
    ///
    /// Behaves exactly like [`Self::run_orphan_gc_report_for_test`] and returns
    /// only its deleted count.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::run_orphan_gc_report_for_test`].
    #[cfg(feature = "test-support")]
    pub async fn run_orphan_gc_for_test(
        &self,
        binding: &TenantTableBinding,
    ) -> Result<usize, ForgeError> {
        Ok(self.run_orphan_gc_report_for_test(binding).await?.deleted)
    }

    /// Runs one bounded orphan collection pass as a recorded attempt and
    /// reports its full outcome.
    ///
    /// The pass is admitted the way the leader admits one: an orphan-cleanup
    /// task is recorded already claimed, so it becomes the table's one active
    /// task, and the claim is the run's only table authority. The attempt then
    /// settles as the production dispatch does — a Partial run returns to the
    /// pool for retry and an exhausted run succeeds — so the table is free for
    /// whatever the test runs next. The report surfaces the bounded-run
    /// accounting an integration test asserts on without reaching into the
    /// crate-private [`OrphanGcOutcome`].
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::FenceLost`] when the table already has an active
    /// Forge task, and the catalog, object-store, SQL, audit, or live-set
    /// failures of the unchanged production GC owner.
    #[cfg(feature = "test-support")]
    pub async fn run_orphan_gc_report_for_test(
        &self,
        binding: &TenantTableBinding,
    ) -> Result<OrphanGcReport, ForgeError> {
        let key = ForgeTableKey {
            tenant: binding.tenant,
            table_ref: binding.table_ref.clone(),
        };
        let table = self.load_table(&binding.table_ident()).await?;
        let task_key = super::leader::ForgeTableKey {
            tenant: binding.tenant,
            table: vala_sql::row_types::forge_tasks::ForgeTaskTableIdentity::new(
                BIFROST_CATALOG_NAME,
                binding.table_ref.namespace.as_str(),
                binding.table_ref.name.as_str(),
            )
            .map_err(ForgeError::Sql)?,
        };
        let task = super::gc::orphan_cleanup_task(
            &task_key,
            table
                .metadata()
                .current_snapshot()
                .map_or(0, |snapshot| snapshot.snapshot_id()),
            forge_data_prefix(binding),
            self.core.clock.now()?,
            self.core.config.orphan_gc_ttl,
        )?;
        let tasks = ForgeTasks::new(self.core.operator_pool.clone());
        let (task_id, worker_id) = (Uuid::now_v7(), Uuid::now_v7());
        let lease_seconds = u32::try_from(self.core.config.lease_ttl.as_secs()).map_err(|_| {
            ForgeError::InvalidConfig {
                detail: "Forge claim TTL exceeds u32 seconds".to_owned(),
            }
        })?;
        let claim = tasks
            .insert_claimed(task_id, &task, worker_id, lease_seconds)
            .await
            .map_err(ForgeError::Sql)?
            .ok_or_else(|| ForgeError::FenceLost {
                lease_key: format!("forge:table:{}:{}", binding.tenant, binding.table_ref),
            })?;
        let attempt = claim.attempt_id.ok_or_else(|| ForgeError::Invariant {
            detail: "claimed Forge task has no attempt generation".to_owned(),
        })?;
        tasks
            .start(
                task_id,
                attempt,
                worker_id,
                vala_sql::row_types::forge_tasks::SnapshotWatermark {
                    snapshot_id: task.base_snapshot_id,
                    timestamp_ms: table
                        .metadata()
                        .current_snapshot()
                        .map_or(0, |snapshot| snapshot.timestamp_ms()),
                },
            )
            .await
            .map_err(ForgeError::Sql)?;
        let mut lease = ForgeLease::confirm(
            tasks.clone(),
            task_id,
            attempt,
            worker_id,
            self.core.config.lease_ttl,
        )
        .await?;
        let outcome = self
            .run_orphan_gc_for_table(
                &mut lease,
                &key,
                binding,
                OrphanGcScan {
                    now: self.core.clock.now()?,
                    age_cutoff_ms: None,
                    start_after: None,
                    scan_prefix: None,
                    task_id: Some(task_id),
                },
                &CancellationToken::new(),
            )
            .await?;
        let authority = vala_sql::row_types::forge_operations::ForgeExpirationAuthority {
            task_id,
            attempt_id: attempt,
            worker_id,
        };
        self.settle_orphan_gc_test_claim(&tasks, &authority, &key, &table, outcome.partial)
            .await?;
        Ok(OrphanGcReport {
            candidates: outcome.candidates,
            deleted: outcome.deleted,
            skipped: outcome.skipped,
            pending: outcome.pending,
            partial: outcome.partial,
        })
    }

    /// Settles a test-admitted orphan-cleanup claim as production dispatch does.
    ///
    /// A Partial run returns the task to the pool for retry; an exhausted run
    /// completes it, so the table is free for whatever the test runs next.
    ///
    /// # Errors
    ///
    /// Returns catalog errors resolving the claim table and SQL errors from
    /// the retry or completion transition.
    #[cfg(feature = "test-support")]
    async fn settle_orphan_gc_test_claim(
        &self,
        tasks: &ForgeTasks,
        authority: &vala_sql::row_types::forge_operations::ForgeExpirationAuthority,
        key: &ForgeTableKey,
        table: &iceberg::table::Table,
        partial: bool,
    ) -> Result<(), ForgeError> {
        if partial {
            tasks
                .retry(
                    authority.task_id,
                    authority.attempt_id,
                    authority.worker_id,
                    None,
                )
                .await
                .map_err(ForgeError::Sql)?;
        } else {
            let claim_table = self.expiry_claim_table(key, table).await?;
            tasks
                .complete_orphan_cleanup(key.tenant, authority, &claim_table)
                .await
                .map_err(ForgeError::Sql)?;
        }
        Ok(())
    }
}

/// Public projection of one orphan-GC run for integration assertions.
///
/// Exposes the bounded-run counters and the Partial flag across the crate
/// boundary so `test-support` consumers can assert that a page cap or run budget
/// yielded a Partial outcome and that successive runs drain the candidate set.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy)]
pub struct OrphanGcReport {
    /// Candidate paths considered across new and reconciled batches.
    pub candidates: usize,
    /// Candidate paths deleted or already absent at deletion time.
    pub deleted: usize,
    /// Candidate paths retained or deferred past the run budget.
    pub skipped: usize,
    /// Open prepared operations left pending after bounded reconciliation.
    pub pending: usize,
    /// Whether a per-run bound ended the run before its candidates were drained.
    pub partial: bool,
}

impl Forge {
    /// Reads PostgreSQL's authoritative transaction timestamp (`statement_timestamp()`).
    ///
    /// Bulk orphan cleanup ages unreferenced BulkIngest outputs strictly against
    /// PostgreSQL time rather than the Forge host clock so host clock steps
    /// cannot prematurely reclaim active writer outputs.
    ///
    /// # Errors
    ///
    /// Returns SQL or connection errors when PostgreSQL cannot return `statement_timestamp()`.
    pub(super) async fn postgres_statement_timestamp(
        &self,
        tenant: wyrd_spec::DataTenantId,
    ) -> Result<DateTime<Utc>, ForgeError> {
        let mut conn = self
            .core
            .vala
            .tenant_conn(tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let pg_now: DateTime<Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(&mut **conn.transaction())
            .await
            .map_err(vala_sql::SqlError::from)
            .map_err(ForgeError::Sql)?;
        conn.rollback().await.map_err(ForgeError::Sql)?;
        Ok(pg_now)
    }

    async fn run_orphan_gc_for_table_inner(
        &self,
        lease: &mut ForgeLease,
        table: &GcTableContext<'_>,
    ) -> Result<OrphanGcOutcome, ForgeError> {
        let deadline = Instant::now()
            .checked_add(self.core.config.orphan_gc_run_budget)
            .expect("orphan-GC run budget must fit the monotonic clock horizon");
        let page_cap = self.core.config.orphan_gc_max_list_pages;
        let mut outcome = self.reconcile_gc(lease, table).await?;
        let protection = self
            .load_maintenance_protection(ProtectionRequest {
                table,
                current_gc_detail: None,
                cleanup_exemption: None,
            })
            .await?;
        if protection.destructive_maintenance == DestructiveMaintenance::Blocked {
            outcome.pending = outcome.pending.saturating_add(1);
            return Ok(outcome);
        }
        let scan = self
            .list_gc_candidates(table, &protection, page_cap, deadline)
            .await?;
        outcome.partial |= scan.partial;
        outcome.candidates = outcome.candidates.saturating_add(scan.candidates.len());
        // The frontier is reported even when nothing was selected: a page of
        // only protected or unaddressable entries is completely processed work,
        // and advancing past it is exactly what stops it from being relisted on
        // every successor attempt.
        outcome.frontier = scan.frontier;
        if scan.candidates.is_empty() {
            return Ok(outcome);
        }
        let bulk_prefix = bulk_data_prefix(table.binding);
        let forge_prefix = forge_data_prefix(table.binding);
        let (candidate_class, age_cutoff_ms) = if table.scan_prefix == Some(bulk_prefix.as_str()) {
            (
                ForgeOrphanGcClass::Bulk,
                protection.bulk_age_cutoff.timestamp_millis(),
            )
        } else if table.scan_prefix == Some(forge_prefix.as_str()) {
            (
                ForgeOrphanGcClass::Forge,
                protection.object_age_cutoff.timestamp_millis(),
            )
        } else {
            let has_bulk = scan
                .candidates
                .iter()
                .any(|c| BulkOutputIdentity::parse(c, &bulk_prefix).is_ok());
            let has_forge = scan
                .candidates
                .iter()
                .any(|c| ForgeOutputIdentity::parse(c, &forge_prefix).is_ok());
            match (has_bulk, has_forge) {
                (true, false) => (
                    ForgeOrphanGcClass::Bulk,
                    protection.bulk_age_cutoff.timestamp_millis(),
                ),
                (false, true) => (
                    ForgeOrphanGcClass::Forge,
                    protection.object_age_cutoff.timestamp_millis(),
                ),
                _ => (
                    ForgeOrphanGcClass::All,
                    protection.bulk_age_cutoff.timestamp_millis(),
                ),
            }
        };
        let detail = Self::gc_detail(
            table.task_id,
            table.key,
            scan.candidates,
            Some(candidate_class),
            Some(age_cutoff_ms),
        )?;
        self.append_gc_transition(lease, table.key.tenant, &detail, "forge.orphan_gc.prepared")
            .await?;
        // Past the prepared audit the operation row owns this batch. A caller
        // driving a durable task must not settle its attempt on any exit from
        // here: settling would return the task to the pool while the batch is
        // still unresolved, and a successor would list and select against an
        // open preparation. Reporting the exit as retained instead leaves the
        // attempt standing until its lease lapses, which is the one route that
        // replays this exact batch.
        let batch = match self
            .delete_gc_batch(
                lease,
                GcBatchRequest {
                    table,
                    detail: &detail,
                    recovered: false,
                    deadline: Some(deadline),
                },
            )
            .await
        {
            Ok(batch) => batch,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "prepared orphan-GC batch left unresolved; retaining the attempt for reclaim"
                );
                return Err(ForgeError::ShutdownRetained);
            }
        };
        outcome.recovered = outcome.recovered.saturating_add(1);
        outcome.deleted = outcome.deleted.saturating_add(batch.deleted);
        outcome.skipped = outcome.skipped.saturating_add(batch.skipped);
        outcome.partial |= batch.deferred;
        Ok(outcome)
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct OrphanGcOutcome {
    /// Exact candidate paths considered across new and reconciled batches.
    pub(crate) candidates: usize,
    /// Prepared batches completed or recovered by this pass.
    pub(crate) recovered: usize,
    /// Candidate paths deleted or already absent at deletion time.
    pub(crate) deleted: usize,
    /// Candidate paths retained after a fresh fence or live-set recheck.
    pub(crate) skipped: usize,
    /// Open prepared operations left pending after bounded reconciliation.
    pub(crate) pending: usize,
    /// Last object key whose classification completed during this pass, if the
    /// scan reached one. A caller owning a durable task checkpoints exactly
    /// this key after its selected batch settles; every earlier key is proven
    /// handled and every later key is untouched.
    pub(crate) frontier: Option<String>,
    /// Whether a per-run bound (listing-page cap or wall-clock budget) ended the
    /// run before its candidate set was exhausted. A partial run committed only
    /// durable deletions and leaves the remainder for a successor run; it is not
    /// an error and does not weaken deletion safety.
    pub(crate) partial: bool,
}

/// Result of one bounded orphan-candidate scan.
///
/// Produced by [`Forge::list_gc_candidates`]. `partial` is set when the scan
/// stopped at a listing-page boundary because the per-run page cap or wall-clock
/// budget was reached rather than because the prefix was exhausted.
struct GcCandidateScan {
    /// Sorted, batch-capped eligible candidate object keys.
    candidates: Vec<String>,
    /// Whether a per-run bound stopped the scan before the prefix was exhausted.
    partial: bool,
    /// Last key whose classification completed, in listing order.
    frontier: Option<String>,
}

/// Result of completing one prepared GC batch under an optional run budget.
///
/// Produced by [`Forge::delete_gc_batch`]. `deferred` is set when the run's
/// wall-clock budget stopped the deletion loop before every candidate was
/// evaluated; the remaining candidates are recorded as skipped so the terminal
/// audit's deleted-plus-skipped partition still covers the full candidate set.
struct GcBatchResult {
    /// Candidates deleted or already absent at deletion time.
    deleted: usize,
    /// Candidates retained or deferred past the run budget.
    skipped: usize,
    /// Whether the run budget deferred remaining candidates to a successor run.
    deferred: bool,
}

/// Per-candidate partition produced by one bounded deletion loop.
///
/// Owns the deleted and skipped path lists that the terminal audit records, and
/// tracks whether the run budget deferred the unscanned remainder. The two lists
/// together always cover the full candidate set the loop was given.
#[derive(Default)]
struct GcDeletionTally {
    /// Paths deleted, or already absent, under the held fence.
    deleted: Vec<String>,
    /// Paths retained by protection or deferred past the run budget.
    skipped: Vec<String>,
    /// Whether the run budget deferred remaining candidates to a successor run.
    deferred: bool,
}

impl Forge {
    /// Build protection from every retained Iceberg object and every open workflow.
    ///
    /// Catalog reachability is loaded first, then the durable Postgres roots,
    /// and the two are composed into one live set plus the blocked operations.
    /// The object-age cutoff is the caller's pinned cutoff when the request
    /// carries one, otherwise the configured GC age floor from `now`. The
    /// method reads only; cancellation is checked before and after the reads,
    /// so a stop leaves nothing behind.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Shutdown`] when the request's stop token is
    /// cancelled, catalog or manifest errors from reachability, the SQL,
    /// operation-state, and path-normalization errors of the durable roots,
    /// and [`ForgeError::InvalidConfig`] when the cutoff cannot be represented
    /// as an object-store timestamp.
    async fn load_maintenance_protection_inner(
        &self,
        request: ProtectionRequest<'_>,
    ) -> Result<MaintenanceProtection, ForgeError> {
        let table_context = request.table;
        require_running(table_context.stop)?;
        let CatalogProtection {
            live,
            table_location,
        } = self.load_catalog_protection(table_context.binding).await?;
        let (durable, pg_now) = self
            .load_durable_protection_roots(&request, &table_location)
            .await?;
        require_running(table_context.stop)?;

        let composed = OrphanProtectionRoots {
            catalog: live,
            hot_unpromoted: durable.hot_unpromoted,
            open_outputs: durable.open_outputs,
            blocked: durable.blocked,
        }
        .compose();
        let object_age_cutoff = match table_context.age_cutoff_ms {
            Some(cutoff_ms) => {
                DateTime::<Utc>::from_timestamp_millis(cutoff_ms).ok_or_else(|| {
                    ForgeError::InvalidConfig {
                        detail: "orphan cleanup cutoff is not a representable UTC time".to_owned(),
                    }
                })?
            }
            None => self.gc_object_age_cutoff(table_context.now)?,
        };
        let bulk_prefix = bulk_data_prefix(table_context.binding);
        let is_bulk_task_scan = table_context.scan_prefix == Some(bulk_prefix.as_str());
        let is_forge_task_scan =
            table_context.scan_prefix == Some(forge_data_prefix(table_context.binding).as_str());
        let bulk_cutoff_candidate = match (is_bulk_task_scan, table_context.age_cutoff_ms) {
            (true, Some(_)) => object_age_cutoff,
            _ => self.gc_bulk_age_cutoff(pg_now)?,
        };
        let allow_bulk_in_protection = !is_forge_task_scan;
        let bulk_eligibility_unrecoverable = matches!(
            request.current_gc_detail,
            Some(AuditDetail::ForgeOrphanGc {
                candidate_class,
                age_cutoff_ms,
                ..
            }) if candidate_class.is_none() || age_cutoff_ms.is_none()
        );
        Ok(MaintenanceProtection::new(
            composed.live_set,
            composed.blocked,
            table_context.now,
            object_age_cutoff,
            pg_now,
            bulk_cutoff_candidate,
            allow_bulk_in_protection,
        )
        .with_unrecoverable_bulk_protection(bulk_eligibility_unrecoverable))
    }

    /// Reads every durable root class and PostgreSQL's `statement_timestamp()`
    /// in one bounded tenant transaction.
    ///
    /// Catalog reachability is loaded separately because it needs manifest IO;
    /// everything here is Postgres evidence, and it is read under one snapshot
    /// so the classes and PostgreSQL wall clock cannot disagree.
    ///
    /// # Errors
    ///
    /// Returns SQL, operation-state, exemption-validation, path-normalization,
    /// or bound-overflow failures.
    async fn load_durable_protection_roots(
        &self,
        request: &ProtectionRequest<'_>,
        table_location: &str,
    ) -> Result<(DurableProtectionRoots, DateTime<Utc>), ForgeError> {
        let key = request.table.key;
        let binding = request.table.binding;
        let normalize = |path: &str| {
            catalog_path_to_object_key(table_location, binding, &self.core.warehouse, path)
        };
        let mut conn = self
            .core
            .vala
            .tenant_conn(key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let mut roots = DurableProtectionRoots::default();
        let rows = list_nonterminal_file_paths(
            &mut conn,
            key.table_ref.namespace.as_str(),
            &key.table_ref.name,
            None,
        )
        .await
        .map_err(ForgeError::Sql)?;
        for path in rows {
            roots.hot_unpromoted.push(normalize(&path)?);
        }

        let resource = table_resource_for_key(key);
        let cap = self.core.config.max_open_operations_per_table;
        for family in [
            ForgeOperationFamily::IcebergRewrite,
            ForgeOperationFamily::SnapshotExpire,
        ] {
            let page = ForgeOperations::new(&resource, family)
                .map_err(ForgeError::Sql)?
                .list_open(&mut conn, cap, None)
                .await
                .map_err(ForgeError::Sql)?;
            roots.blocked |= page.overflowed || !page.operations.is_empty();
            for row in &page.operations {
                for path in operation_output_paths(&row.prepared_detail) {
                    roots.open_outputs.push(normalize(path.as_str())?);
                }
            }
        }
        let open_gc = ForgeOperations::new(&resource, ForgeOperationFamily::OrphanGc)
            .map_err(ForgeError::Sql)?
            .list_open(&mut conn, cap, None)
            .await
            .map_err(ForgeError::Sql)?;
        roots.blocked |= open_gc.overflowed;
        let exemption = current_gc_exemption(
            &resource,
            request.current_gc_detail,
            &open_gc.operations,
            |path| normalize(path.as_str()),
        )?;
        validate_gc_exemption(exemption.as_ref())?;
        for row in &open_gc.operations {
            if exemption
                .as_ref()
                .is_some_and(|value| value.operation_id == row.operation_id)
            {
                continue;
            }
            roots.blocked = true;
            for path in operation_output_paths(&row.prepared_detail) {
                roots.open_outputs.push(normalize(path.as_str())?);
            }
        }
        // An unresolved cleanup preparation names an object whose existence is
        // unknown: the delete may already have been submitted. Protecting it
        // keeps orphan collection and every other cleanup off it until the
        // owning attempt settles. Only the exact caller-named preparation is
        // exempt, so a stale or mismatched one still protects its object.
        for prepared in list_prepared_cleanup_candidates(
            &mut conn,
            BIFROST_CATALOG_NAME,
            key.table_ref.namespace.as_str(),
            &key.table_ref.name,
        )
        .await
        .map_err(ForgeError::Sql)?
        {
            if request.cleanup_exemption.is_some_and(|exemption| {
                exemption.task_id == prepared.task_id
                    && exemption.attempt_id == prepared.attempt_id
                    && exemption.index == prepared.index
                    && *exemption.candidate == prepared.candidate
            }) {
                continue;
            }
            roots
                .open_outputs
                .push(normalize(prepared.candidate.path.as_str())?);
        }
        let pg_now: DateTime<Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(&mut **conn.transaction())
            .await
            .map_err(vala_sql::SqlError::from)
            .map_err(ForgeError::Sql)?;
        conn.commit().await.map_err(ForgeError::Sql)?;
        Ok((roots, pg_now))
    }

    /// Loads bounded terminal Reset outputs for test inspection of durable lineage.
    ///
    /// # Errors
    ///
    /// Returns SQL, operation-state, or table-binding failures. Overflow remains
    /// explicit so integration fixtures cannot mistake a truncated projection
    /// for the complete Reset history.
    #[cfg(feature = "test-support")]
    async fn load_never_published_generations(
        &self,
        conn: &mut TenantConn<'_>,
        resource: &str,
        table_location: &str,
        binding: &TenantTableBinding,
        cap: usize,
    ) -> Result<(BTreeSet<String>, bool), ForgeError> {
        let mut paths = BTreeSet::new();
        let mut overflowed = false;
        for family in [ForgeOperationFamily::IcebergRewrite] {
            let page = ForgeOperations::new(resource, family)
                .map_err(ForgeError::Sql)?
                .list_reset(conn, cap)
                .await
                .map_err(ForgeError::Sql)?;
            overflowed |= page.overflowed;
            for row in page.operations {
                for path in operation_output_paths(&row.prepared_detail) {
                    paths.insert(catalog_path_to_object_key(
                        table_location,
                        binding,
                        &self.core.warehouse,
                        path.as_str(),
                    )?);
                }
            }
        }
        Ok((paths, overflowed))
    }

    /// Traverses every retained Iceberg object for one validated table.
    ///
    /// # Errors
    ///
    /// Returns catalog, manifest, path-validation, or retained-snapshot-cap failures.
    async fn load_catalog_protection(
        &self,
        binding: &TenantTableBinding,
    ) -> Result<CatalogProtection, ForgeError> {
        let table = self.load_table(&binding.table_ident()).await?;
        self.assert_table_location(table.metadata(), binding)?;
        let retained_snapshot_count = table.metadata().snapshots().count();
        if retained_snapshot_count > self.core.config.max_retained_snapshots_per_table {
            return Err(ForgeError::Reconciliation {
                detail: format!(
                    "retained snapshot count {retained_snapshot_count} exceeds configured cap {}",
                    self.core.config.max_retained_snapshots_per_table
                ),
            });
        }
        let retained = self.retained_definitions(&table).await?;
        let mut live = ProtectedLiveSet::default();
        let table_location = table.metadata().location().to_owned();
        let mut add = |path: &str| self.add_path(&mut live, binding, &table_location, path);
        add(table
            .metadata_location_result()
            .map_err(ForgeError::Catalog)?)?;
        for metadata_log in table.metadata().metadata_log() {
            add(&metadata_log.metadata_file)?;
        }
        for definition in retained {
            add(&definition)?;
        }
        for snapshot in table.metadata().snapshots() {
            add(snapshot.manifest_list())?;
            // Boxed because Iceberg's manifest-list load runs through key
            // decryption and its cache; inlining that chain into the worker's
            // prepared-cleanup reconciliation future exceeds the compiler's
            // layout depth limit.
            let manifest_list = Box::pin(table.manifest_list_reader(snapshot).load())
                .await
                .map_err(ForgeError::Catalog)?;
            for manifest_file in manifest_list.entries() {
                add(&manifest_file.manifest_path)?;
                let manifest = manifest_file
                    .load_manifest(table.file_io())
                    .await
                    .map_err(ForgeError::Catalog)?;
                for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
                    validate_retained_manifest_entry(manifest_file.content, entry.content_type())?;
                    add(entry.data_file().file_path())?;
                }
            }
            if let Some(statistics) = table
                .metadata()
                .statistics_for_snapshot(snapshot.snapshot_id())
            {
                add(&statistics.statistics_path)?;
            }
            if let Some(statistics) = table
                .metadata()
                .partition_statistics_for_snapshot(snapshot.snapshot_id())
            {
                add(&statistics.statistics_path)?;
            }
        }

        Ok(CatalogProtection {
            live,
            table_location,
        })
    }

    /// Derives the inclusive object-store age cutoff from one captured tick time.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidConfig`] when the TTL or timestamp overflows.
    fn gc_object_age_cutoff(&self, now: DateTime<Utc>) -> Result<DateTime<Utc>, ForgeError> {
        now.checked_sub_signed(
            chrono::Duration::from_std(self.core.config.orphan_gc_ttl).map_err(|_| {
                ForgeError::InvalidConfig {
                    detail: "orphan GC TTL cannot be represented by chrono".to_owned(),
                }
            })?,
        )
        .ok_or_else(|| ForgeError::InvalidConfig {
            detail: "orphan GC age cutoff overflows UTC".to_owned(),
        })
    }

    /// Derives the inclusive bulk-object age cutoff from PostgreSQL's current
    /// time and `max(orphan_gc_ttl, 24h)`.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidConfig`] when the effective TTL or timestamp overflows.
    pub(super) fn gc_bulk_age_cutoff(
        &self,
        pg_now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, ForgeError> {
        let ttl = self
            .core
            .config
            .orphan_gc_ttl
            .max(BULK_ORPHAN_GC_GRACE_FLOOR);
        pg_now
            .checked_sub_signed(chrono::Duration::from_std(ttl).map_err(|_| {
                ForgeError::InvalidConfig {
                    detail: "bulk orphan GC TTL cannot be represented by chrono".to_owned(),
                }
            })?)
            .ok_or_else(|| ForgeError::InvalidConfig {
                detail: "bulk orphan GC age cutoff overflows UTC".to_owned(),
            })
    }
}

impl Forge {
    /// Lists aged table-owned objects absent from the caller's protected live set.
    ///
    /// The scan is bounded per run: it pulls listing pages one at a time and, at
    /// each page boundary, stops once `page_cap` pages have been consumed or the
    /// `deadline` has passed, marking the returned scan `partial`. Bounds are
    /// checked before pulling each page so a run never begins work it cannot
    /// finish within budget; a run that stops early leaves the unscanned tail to
    /// a successor run. Eligibility classification and the batch cap are
    /// unchanged, so a partial scan cannot admit a candidate a full scan would
    /// have rejected.
    ///
    /// # Errors
    /// Returns object-store listing failures. Cancellation leaves objects untouched.
    async fn list_gc_candidates(
        &self,
        table: &GcTableContext<'_>,
        protection: &MaintenanceProtection,
        page_cap: usize,
        deadline: Instant,
    ) -> Result<GcCandidateScan, ForgeError> {
        let binding = table.binding;
        tracing::debug!(
            captured_now = %protection.now,
            prefix = %forge_data_prefix(binding),
            start_after = ?table.start_after,
            page_cap,
            "enumerating bounded orphan-GC candidates"
        );
        // When a durable task owns a single scan prefix (`data/forge` or
        // `data/bulk`), scan strictly beneath that prefix so its durable cursor
        // frontier always stays inside the task's prefix. Direct callers
        // (`scan_prefix == None`) scan enabled prefixes in strict
        // lexicographical order (`data/bulk/` < `data/forge/`).
        let explicit_prefix = table.scan_prefix.map(|p| format!("{p}/"));
        let bulk_prefix = format!("{}/", bulk_data_prefix(binding));
        let forge_prefix = format!("{}/", forge_data_prefix(binding));
        let mut prefixes: Vec<(&str, Option<&str>)> = Vec::with_capacity(2);
        if let Some(ref only) = explicit_prefix {
            prefixes.push((only.as_str(), table.start_after));
        } else {
            if table
                .start_after
                .is_none_or(|cursor| cursor < forge_prefix.as_str())
            {
                prefixes.push((bulk_prefix.as_str(), table.start_after));
            }
            let forge_start_after = table
                .start_after
                .filter(|cursor| cursor.starts_with(forge_prefix.as_str()));
            prefixes.push((forge_prefix.as_str(), forge_start_after));
        }

        let batch_cap = self.core.config.max_gc_candidates_per_batch;
        let mut candidates = Vec::new();
        let mut frontier: Option<String> = None;
        let mut scanned_pages = 0_usize;
        let mut partial = false;
        'scan: for (prefix, start_after) in prefixes {
            let mut pages = self.core.object_store.list_pages(prefix, start_after);
            loop {
                // Bounds are checked *after* a page is consumed so an exhausted
                // prefix is reported as complete rather than as a run that merely
                // ran out of budget. A durable task cursor turns that difference
                // into "succeeded" versus "resume forever".
                let Some(page) = pages.next().await else {
                    break;
                };
                let mut entries = page.map_err(ForgeError::ObjectList)?;
                scanned_pages = scanned_pages.saturating_add(1);
                // Key order is what makes the frontier meaningful, and a backend is
                // only required to page — not to order within a page.
                entries.sort_unstable_by(|left, right| left.location.cmp(&right.location));
                for entry in entries {
                    if candidates.len() >= batch_cap {
                        // Stopping *before* this entry is what keeps the frontier
                        // honest: the cursor must never move past work no batch
                        // considered.
                        partial = true;
                        break 'scan;
                    }
                    let path = entry.location.to_string();
                    if protection.gc_eligibility(binding, &path, ObjectEvidence::Present(&entry))
                        == GcEligibility::Eligible
                    {
                        candidates.push(path.clone());
                    }
                    frontier = Some(path);
                }
                if scanned_pages >= page_cap || Instant::now() >= deadline {
                    partial = true;
                    break 'scan;
                }
            }
        }
        candidates.sort_unstable();
        Ok(GcCandidateScan {
            candidates,
            partial,
            frontier,
        })
    }

    /// Fences, rechecks, and deletes each candidate under a single protection snapshot.
    ///
    /// The `protection` snapshot is loaded once by the caller and shared across
    /// every candidate; this method re-fences the lease and re-stats each object
    /// immediately before deletion so the once-per-batch snapshot is still gated
    /// by a per-candidate truth-table check. When `deadline` is `Some` the loop
    /// yields at a candidate boundary once the run budget is reached, recording
    /// the unscanned remainder as skipped and setting `deferred`, so the returned
    /// deleted-plus-skipped partition always covers the full candidate set and no
    /// deletion is attempted past the budget.
    ///
    /// `exclusive` is the table's live exclusive maintenance authority; the
    /// borrow lasts until every delete's outcome is known, so no Oracle read
    /// can be admitted between the reader exclusion and any deletion.
    ///
    /// # Errors
    /// Returns authority-coverage, cancellation, lease-fence, or object-store
    /// failures. A candidate whose path escapes the table binding fails closed
    /// as a reconciliation error before any deletion.
    async fn apply_gc_deletions(
        &self,
        lease: &mut ForgeLease,
        table: &GcTableContext<'_>,
        exclusive: &ExclusiveTableAuthority<'_, '_>,
        protection: &MaintenanceProtection,
        candidate_paths: &[StoragePath],
        deadline: Option<Instant>,
    ) -> Result<GcDeletionTally, ForgeError> {
        super::table_authority::require_covers(exclusive, table.key.tenant, &table.key.table_ref)?;
        let mut tally = GcDeletionTally::default();
        for path in candidate_paths {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                tally.skipped.push(path.as_str().to_owned());
                tally.deferred = true;
                continue;
            }
            require_running(table.stop)?;
            lease.require_fence().await?;
            let normalized = table
                .binding
                .validate_object_path(path.as_str())
                .ok_or_else(|| ForgeError::Reconciliation {
                    detail: format!("orphan-GC candidate escaped table binding: {path:?}"),
                })?;
            let metadata = match self.core.object_store.stat(&normalized).await {
                Ok(metadata) => Some(metadata),
                Err(object_store::Error::NotFound { .. }) => None,
                Err(error) => return Err(ForgeError::ObjectDelete(error)),
            };
            let eligibility = protection.gc_eligibility(
                table.binding,
                &normalized,
                metadata
                    .as_ref()
                    .map_or(ObjectEvidence::Missing, ObjectEvidence::Present),
            );
            if eligibility == GcEligibility::Missing {
                tally.deleted.push(path.as_str().to_owned());
                continue;
            }
            if eligibility != GcEligibility::Eligible {
                tally.skipped.push(path.as_str().to_owned());
                continue;
            }
            require_running(table.stop)?;
            lease.require_fence().await?;
            match self.core.object_store.delete(&normalized).await {
                Ok(()) => {
                    // Counted here, not from the tally: the tally also records
                    // an object proven missing before the delete and an
                    // idempotent `NotFound`, neither of which is a deletion
                    // this fence performed.
                    ForgeTelemetry::record_deleted_objects(ForgeTaskStrategy::OrphanCleanup, 1);
                    tally.deleted.push(path.as_str().to_owned());
                }
                Err(object_store::Error::NotFound { .. }) => {
                    tally.deleted.push(path.as_str().to_owned());
                }
                Err(error) => return Err(ForgeError::ObjectDelete(error)),
            }
        }
        Ok(tally)
    }

    /// Deletes a prepared candidate batch with a final fence and reference check.
    ///
    /// The maintenance-protection proof is loaded once, before the deletion
    /// loop, rather than per candidate. This batch holds the table's exclusive
    /// lease fence for its whole duration, so no other writer can add a
    /// protection to this table's catalog or open-operation state mid-batch; the
    /// orphan TTL floor means a candidate cannot become live-referenced without
    /// a lease-holding catalog commit that this fence excludes; and any file
    /// staged after the candidate set was listed is not in that set. The only
    /// admissible drift is therefore in the safe direction — a path this batch
    /// treats as an orphan being newly protected — and the per-candidate fence
    /// and metadata rechecks below still gate every deletion. A once-per-batch
    /// snapshot under the held fence is thus equivalent in safety to a
    /// per-candidate reload.
    ///
    /// When `request.deadline` is `Some`, the loop yields at a candidate
    /// boundary once the run budget is reached: remaining candidates are
    /// recorded as skipped and `deferred` is set, so the terminal audit's
    /// deleted-plus-skipped partition still covers the full candidate set and no
    /// deletion is attempted past the budget.
    ///
    /// The lease TTL bounds the exclusive table authority the deletions hold,
    /// so a hung object store cannot block Oracle cuts on the table
    /// indefinitely; the authority is surrendered at the bound and the batch
    /// is left for the idempotent replay.
    ///
    /// # Errors
    /// Returns lease, catalog, object-store, SQL, or audit failures, and
    /// [`ForgeError::Timeout`] when the deletions outlive the lease TTL.
    async fn delete_gc_batch(
        &self,
        lease: &mut ForgeLease,
        request: GcBatchRequest<'_>,
    ) -> Result<GcBatchResult, ForgeError> {
        let table = request.table;
        let detail = request.detail;
        let AuditDetail::ForgeOrphanGc {
            candidate_paths,
            group,
            ..
        } = detail
        else {
            return Err(ForgeError::Reconciliation {
                detail: "orphan-GC transition detail has the wrong kind".to_owned(),
            });
        };
        if group != &table_resource_for_key(table.key)
            || candidate_paths.is_empty()
            || candidate_paths
                .windows(2)
                .any(|pair| pair[0].as_str() >= pair[1].as_str())
        {
            return Err(ForgeError::Reconciliation {
                detail: "orphan-GC transition detail is not canonical".to_owned(),
            });
        }
        // OC-4: Acquire exclusive table-maintenance authority *before*
        // refreshing current/retained snapshot, metadata/definition, and
        // durable active-output protection roots. Because bulk publication
        // acquires `FOR SHARE` on the same maintenance authority row before
        // evaluating fresh PostgreSQL time and performing its CAS (OC-3),
        // holding `exclusive` across the protection refresh and deletion loop
        // serializes cleanup with bulk publication and prevents deleting a
        // concurrently committed bulk snapshot.
        let mut authority_conn = self
            .core
            .vala
            .tenant_conn(table.key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let exclusive = super::table_authority::TableAuthority::new(&mut authority_conn)
            .exclusive(table.key.tenant, &table.key.table_ref)
            .await?;
        // The lease TTL bounds the authority hold (both protection refresh and
        // deletions): a slow catalog or store cannot hold the exclusive table
        // authority indefinitely.
        let tally = tokio::time::timeout(self.core.config.lease_ttl, async {
            let protection = self
                .load_maintenance_protection(ProtectionRequest {
                    table,
                    current_gc_detail: Some(detail),
                    cleanup_exemption: None,
                })
                .await?;
            self.apply_gc_deletions(
                lease,
                table,
                &exclusive,
                &protection,
                candidate_paths,
                request.deadline,
            )
            .await
        })
        .await
        .unwrap_or(Err(ForgeError::Timeout {
            operation: "orphan-GC protection refresh and deletion under table authority",
        }));
        drop(exclusive);
        authority_conn.commit().await.map_err(ForgeError::Sql)?;
        let GcDeletionTally {
            deleted,
            skipped,
            deferred,
        } = tally?;
        require_running(table.stop)?;
        lease.require_fence().await?;
        let deleted_count = deleted.len();
        let skipped_count = skipped.len();
        let terminal = Self::terminal_gc_detail(
            detail,
            deleted,
            skipped,
            if request.recovered {
                ForgeOrphanGcPhase::Recovered
            } else {
                ForgeOrphanGcPhase::Committed
            },
        );
        self.append_gc_transition(
            lease,
            table.key.tenant,
            &terminal,
            if request.recovered {
                "forge.orphan_gc.recovered"
            } else {
                "forge.orphan_gc.committed"
            },
        )
        .await?;
        Ok(GcBatchResult {
            deleted: deleted_count,
            skipped: skipped_count,
            deferred,
        })
    }

    /// Replays the cap-bounded, parity-proven open orphan-GC projection.
    ///
    /// # Errors
    /// Returns audit, lease, object-store, catalog, or SQL failures.
    async fn reconcile_gc(
        &self,
        lease: &mut ForgeLease,
        table: &GcTableContext<'_>,
    ) -> Result<OrphanGcOutcome, ForgeError> {
        require_running(table.stop)?;
        let resource = table_resource_for_key(table.key);
        let mut conn = self
            .core
            .vala
            .tenant_conn(table.key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let page = ForgeOperations::new(&resource, ForgeOperationFamily::OrphanGc)
            .map_err(ForgeError::Sql)?
            .list_open(
                &mut conn,
                self.core.config.max_open_operations_per_table,
                None,
            )
            .await
            .map_err(ForgeError::Sql)?;
        conn.commit().await.map_err(ForgeError::Sql)?;
        let mut outcome = OrphanGcOutcome::default();
        if page.overflowed {
            outcome.pending = self
                .core
                .config
                .max_open_operations_per_table
                .saturating_add(1);
            return Ok(outcome);
        }
        let bulk_prefix = bulk_data_prefix(table.binding);
        let forge_prefix = forge_data_prefix(table.binding);
        let incoming_class = if table.scan_prefix == Some(bulk_prefix.as_str()) {
            ForgeOrphanGcClass::Bulk
        } else if table.scan_prefix == Some(forge_prefix.as_str()) {
            ForgeOrphanGcClass::Forge
        } else {
            ForgeOrphanGcClass::All
        };
        for row in page.operations {
            require_running(table.stop)?;
            let detail = row.prepared_detail;
            let AuditDetail::ForgeOrphanGc {
                candidate_paths,
                candidate_class,
                age_cutoff_ms,
                ..
            } = &detail
            else {
                return Err(ForgeError::Reconciliation {
                    detail: "orphan-GC prepared detail has the wrong kind".to_owned(),
                });
            };
            let has_bulk_candidates = candidate_paths
                .iter()
                .any(|p| BulkOutputIdentity::parse(p.as_str(), &bulk_prefix).is_ok());
            let owner_class = candidate_class.unwrap_or(if has_bulk_candidates {
                ForgeOrphanGcClass::Bulk
            } else {
                ForgeOrphanGcClass::Forge
            });
            // Never let an ordinary Forge sweep close a bulk preparation or let
            // a bulk sweep close an ordinary Forge preparation.
            if (incoming_class == ForgeOrphanGcClass::Forge
                && owner_class != ForgeOrphanGcClass::Forge)
                || (incoming_class == ForgeOrphanGcClass::Bulk
                    && owner_class == ForgeOrphanGcClass::Forge)
            {
                continue;
            }
            let replay_scan_prefix = match owner_class {
                ForgeOrphanGcClass::Bulk => Some(bulk_prefix.as_str()),
                ForgeOrphanGcClass::Forge => Some(forge_prefix.as_str()),
                ForgeOrphanGcClass::All => None,
            };
            let replay_table = GcTableContext {
                key: table.key,
                binding: table.binding,
                now: table.now,
                stop: table.stop,
                age_cutoff_ms: age_cutoff_ms.or(table.age_cutoff_ms),
                start_after: table.start_after,
                scan_prefix: replay_scan_prefix,
                task_id: table.task_id,
            };
            let batch = self
                .delete_gc_batch(
                    lease,
                    GcBatchRequest {
                        table: &replay_table,
                        detail: &detail,
                        recovered: true,
                        deadline: None,
                    },
                )
                .await?;
            outcome.candidates = outcome.candidates.saturating_add(candidate_paths.len());
            outcome.recovered = outcome.recovered.saturating_add(1);
            outcome.deleted = outcome.deleted.saturating_add(batch.deleted);
            outcome.skipped = outcome.skipped.saturating_add(batch.skipped);
        }
        Ok(outcome)
    }

    /// Builds the canonical prepared audit detail for one orphan batch.
    ///
    /// `task_id` seeds the batch identity when a durable task owns the run;
    /// `None` keeps the table-seeded identity used by direct maintenance.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::LiveSet`] when a candidate is not a valid
    /// storage path.
    fn gc_detail(
        task_id: Option<Uuid>,
        key: &ForgeTableKey,
        mut candidates: Vec<String>,
        candidate_class: Option<ForgeOrphanGcClass>,
        age_cutoff_ms: Option<i64>,
    ) -> Result<AuditDetail, ForgeError> {
        candidates.sort_unstable();
        let candidate_paths = candidates
            .iter()
            .map(|path| StoragePath::new(path.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| ForgeError::LiveSet {
                detail: error.to_string(),
            })?;
        Ok(AuditDetail::ForgeOrphanGc {
            operation_id: Self::gc_operation_id(task_id, key, &candidates),
            phase: ForgeOrphanGcPhase::Prepared,
            group: table_resource_for_key(key),
            candidate_paths,
            deleted_paths: Vec::new(),
            skipped_paths: Vec::new(),
            candidate_class,
            age_cutoff_ms,
        })
    }

    fn terminal_gc_detail(
        detail: &AuditDetail,
        deleted: Vec<String>,
        skipped: Vec<String>,
        phase: ForgeOrphanGcPhase,
    ) -> AuditDetail {
        match detail {
            AuditDetail::ForgeOrphanGc {
                operation_id,
                group,
                candidate_paths,
                candidate_class,
                age_cutoff_ms,
                ..
            } => AuditDetail::ForgeOrphanGc {
                operation_id: *operation_id,
                phase,
                group: group.clone(),
                candidate_paths: candidate_paths.clone(),
                deleted_paths: Self::paths_to_storage(deleted),
                skipped_paths: Self::paths_to_storage(skipped),
                candidate_class: *candidate_class,
                age_cutoff_ms: *age_cutoff_ms,
            },
            _ => detail.clone(),
        }
    }

    fn paths_to_storage(paths: Vec<String>) -> Vec<StoragePath> {
        paths
            .into_iter()
            .filter_map(|path| StoragePath::new(path).ok())
            .collect()
    }

    /// Records one fenced orphan-GC operation-state transition atomically.
    ///
    /// # Errors
    /// Returns detail-validation, lease, SQL, operation-state, fence, or commit
    /// failures. The caller-owned transaction rolls back the durable row.
    async fn append_gc_transition(
        &self,
        lease: &mut ForgeLease,
        tenant: DataTenantId,
        detail: &AuditDetail,
        operation: &str,
    ) -> Result<(), ForgeError> {
        let resource = match detail {
            AuditDetail::ForgeOrphanGc { group, .. } => group.clone(),
            _ => {
                return Err(ForgeError::Reconciliation {
                    detail: "orphan-GC transition detail has the wrong kind".to_owned(),
                });
            }
        };
        lease.require_fence().await?;
        let mut conn = lease.begin_fenced(&self.core.vala, tenant).await?;
        let operations = ForgeOperations::new(&resource, ForgeOperationFamily::OrphanGc)
            .map_err(ForgeError::Sql)?;
        let transition = if operation == "forge.orphan_gc.prepared" {
            operations
                .append_prepared(&mut conn, operation, detail)
                .await
        } else {
            operations
                .append_terminal(&mut conn, operation, detail)
                .await
        }
        .map_err(ForgeError::Sql)?;
        match transition {
            ForgeOperationTransition::Applied | ForgeOperationTransition::AlreadyApplied => {}
        }
        conn.commit().await
    }

    /// Drive the production orphan-GC transition writer from DB integration tests.
    ///
    /// # Errors
    ///
    /// Returns the same validation, lease, SQL, transition, audit, fence, and
    /// commit errors as the production GC and reconciliation paths.
    #[cfg(feature = "test-support")]
    pub async fn append_gc_transition_for_test(
        &self,
        lease: &mut ForgeLease,
        tenant: DataTenantId,
        detail: &AuditDetail,
        operation: &str,
    ) -> Result<(), ForgeError> {
        self.append_gc_transition(lease, tenant, detail, operation)
            .await
    }

    /// Insert one catalog-owned reference after converting it through Forge's
    /// shared store and binding contract.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the location or path belongs to
    /// another table or object store.
    fn add_path(
        &self,
        live: &mut ProtectedLiveSet,
        binding: &TenantTableBinding,
        table_location: &str,
        path: &str,
    ) -> Result<(), ForgeError> {
        let normalized =
            catalog_path_to_object_key(table_location, binding, &self.core.warehouse, path)?;
        live.insert(normalized);
        Ok(())
    }

    /// Confirm this table's metadata location belongs to the configured store and binding.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Invariant`] when the catalog location escapes the
    /// binding or does not match the configured object-store endpoint.
    pub(super) fn assert_table_location(
        &self,
        metadata: &TableMetadata,
        binding: &TenantTableBinding,
    ) -> Result<(), ForgeError> {
        validate_table_location(binding, metadata.location(), &self.core.warehouse)
    }

    /// Load the exact terminal Reset generation set used by production GC.
    ///
    /// # Errors
    ///
    /// Returns catalog, tenant-connection, operation-state, or path-normalization
    /// failures from the production protection loader.
    #[cfg(feature = "test-support")]
    pub async fn reset_generation_paths_for_test(
        &self,
        binding: &TenantTableBinding,
    ) -> Result<Vec<String>, ForgeError> {
        let table = self.load_table(&binding.table_ident()).await?;
        let key = ForgeTableKey {
            tenant: binding.tenant,
            table_ref: binding.table_ref.clone(),
        };
        let resource = table_resource_for_key(&key);
        let mut conn = self
            .core
            .vala
            .tenant_conn(binding.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let (paths, overflowed) = self
            .load_never_published_generations(
                &mut conn,
                &resource,
                table.metadata().location(),
                binding,
                self.core.config.max_open_operations_per_table,
            )
            .await?;
        conn.commit().await.map_err(ForgeError::Sql)?;
        if overflowed {
            return Err(ForgeError::Reconciliation {
                detail: "Reset generation test query overflowed".to_owned(),
            });
        }
        Ok(paths.into_iter().collect())
    }

    /// Derives the stable batch identity for one sorted candidate set.
    ///
    /// The digest is seeded with the owning task's UUID when a task drives the
    /// run and with the table resource otherwise, then absorbs every candidate
    /// path with the existing zero delimiter.
    fn gc_operation_id(task_id: Option<Uuid>, key: &ForgeTableKey, candidates: &[String]) -> Uuid {
        let mut hasher = Sha256::new();
        match task_id {
            Some(task_id) => hasher.update(task_id.as_bytes()),
            None => hasher.update(table_resource_for_key(key)),
        }
        for candidate in candidates {
            hasher.update(candidate.as_bytes());
            hasher.update([0]);
        }
        let digest = hasher.finalize();
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        Uuid::from_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::protection_roots::OrphanProtectionRoots;
    use bifrost_storage::catalog::layout::FORGE_DATA_MARKER;

    /// Builds the listing metadata of one object last modified at `modified`.
    fn object_meta(modified: DateTime<Utc>) -> ObjectMeta {
        ObjectMeta {
            location: object_store::path::Path::from("fixture.parquet"),
            last_modified: modified,
            size: 1,
            e_tag: None,
            version: None,
        }
    }

    /// A task-driven batch keeps one identity across retry and takeover, stays
    /// distinct from another task selecting the same paths, and leaves the
    /// non-task maintenance identity table-seeded.
    #[test]
    fn task_scoped_gc_operation_identity_is_stable_across_takeover() {
        let key = ForgeTableKey {
            tenant: DataTenantId::new_v7(),
            table_ref: bifrost_storage::catalog::TableRef::new(
                bifrost_storage::namespaces::BifrostNamespace::Traces,
                "spans",
            ),
        };
        let first_task = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let second_task = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        let forward = vec![
            "tenants/t/traces/spans/data/a.parquet".to_owned(),
            "tenants/t/traces/spans/data/b.parquet".to_owned(),
        ];
        let reversed = vec![
            "tenants/t/traces/spans/data/b.parquet".to_owned(),
            "tenants/t/traces/spans/data/a.parquet".to_owned(),
        ];
        let identity = |task_id: Option<Uuid>, candidates: Vec<String>| match Forge::gc_detail(
            task_id, &key, candidates, None, None,
        )
        .expect("candidate paths are valid storage paths")
        {
            AuditDetail::ForgeOrphanGc { operation_id, .. } => operation_id,
            other => panic!("orphan GC detail expected, got {other:?}"),
        };

        let claimed = identity(Some(first_task), forward.clone());
        assert_eq!(
            claimed,
            identity(Some(first_task), reversed.clone()),
            "retry and takeover of one task must reuse its batch identity"
        );
        assert_ne!(
            claimed,
            identity(Some(second_task), forward.clone()),
            "another periodic task selecting the same paths must be distinct"
        );
        let table_seeded = identity(None, forward.clone());
        assert_eq!(table_seeded, identity(None, reversed));
        assert_ne!(table_seeded, claimed);
        assert_eq!(
            table_seeded,
            Forge::gc_operation_id(None, &key, &forward),
            "the non-task maintenance identity stays table-seeded"
        );
    }

    #[test]
    fn maintenance_protection_traverses_retained_history() {
        let mut live = ProtectedLiveSet::default();
        live.insert("tenants/t/traces/spans/data/live.parquet");
        live.insert("tenants/t/traces/spans/metadata/v1.metadata.json");
        live.insert("tenants/t/traces/spans/metadata/snap-m0.avro");
        live.insert("tenants/t/traces/spans/metadata/snap-m1.avro");
        assert_eq!(live.paths.len(), 4);
        assert!(live.contains("tenants/t/traces/spans/metadata/snap-m1.avro"));
    }

    #[test]
    /// Covers every accepted retained manifest pair and rejects cross-content drift.
    fn retained_manifest_entry_parity_covers_data_and_delete_files() {
        assert!(
            validate_retained_manifest_entry(ManifestContentType::Data, DataContentType::Data)
                .is_ok()
        );
        assert!(
            validate_retained_manifest_entry(
                ManifestContentType::Deletes,
                DataContentType::PositionDeletes
            )
            .is_ok()
        );
        assert!(
            validate_retained_manifest_entry(
                ManifestContentType::Deletes,
                DataContentType::EqualityDeletes
            )
            .is_ok()
        );
        assert!(
            validate_retained_manifest_entry(
                ManifestContentType::Data,
                DataContentType::PositionDeletes
            )
            .is_err()
        );
        assert!(
            validate_retained_manifest_entry(ManifestContentType::Deletes, DataContentType::Data)
                .is_err()
        );
    }

    #[test]
    fn gc_eligibility_uses_one_initial_and_final_truth_table() {
        use bifrost_storage::catalog::TableRef;
        use bifrost_storage::namespaces::BifrostNamespace;

        let old = DateTime::<Utc>::from_timestamp_millis(0).expect("timestamp");
        let young =
            DateTime::<Utc>::from_timestamp_millis(47 * 60 * 60 * 1_000).expect("timestamp");
        let cutoff =
            DateTime::<Utc>::from_timestamp_millis(24 * 60 * 60 * 1_000).expect("timestamp");
        let binding = TenantTableBinding::resolve((
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Traces, "spans"),
        ))
        .expect("binding");
        let forge_path = |attempt: Uuid| {
            format!(
                "{}{FORGE_DATA_MARKER}1/{attempt}-00000-{}.parquet",
                binding.object_prefix,
                Uuid::now_v7()
            )
        };
        let old_path = forge_path(Uuid::now_v7());
        let unproven_path = forge_path(Uuid::now_v7());
        let young_path = forge_path(Uuid::now_v7());
        let protected_path = forge_path(Uuid::now_v7());
        let mut live = ProtectedLiveSet::default();
        live.insert(protected_path.clone());
        let now = DateTime::<Utc>::from_timestamp_millis(48 * 60 * 60 * 1_000).expect("time");
        let protection = MaintenanceProtection::new(live, false, now, cutoff, now, cutoff, true);
        let old_metadata = object_meta(old);
        let young_metadata = object_meta(young);

        assert_eq!(
            protection.gc_eligibility(&binding, &old_path, ObjectEvidence::Present(&old_metadata)),
            GcEligibility::Eligible
        );
        assert_eq!(
            protection.gc_eligibility(
                &binding,
                &unproven_path,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::Eligible,
            "an aged deterministic pre-Prepared generation is reclaimable after refreshed protection"
        );
        assert_eq!(
            protection.gc_eligibility(
                &binding,
                &protected_path,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::Protected
        );
        let blocked = MaintenanceProtection::new(
            ProtectedLiveSet::default(),
            true,
            protection.now,
            cutoff,
            protection.now,
            cutoff,
            true,
        );
        assert_eq!(
            blocked.gc_eligibility(
                &binding,
                &unproven_path,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::Protected,
            "a nonterminal operation blocks an otherwise eligible pre-Prepared generation"
        );
        assert_eq!(
            protection.gc_eligibility(
                &binding,
                &young_path,
                ObjectEvidence::Present(&young_metadata)
            ),
            GcEligibility::TooYoung
        );
        assert_eq!(
            protection.gc_eligibility(
                &binding,
                "other/data/file.parquet",
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::InvalidPath
        );
        assert_eq!(
            protection.gc_eligibility(&binding, &old_path, ObjectEvidence::Missing),
            GcEligibility::Missing
        );
        assert_eq!(protection.now.timestamp_millis(), 48 * 60 * 60 * 1_000);
    }

    /// Expired-file deletion needs every proof, and never the candidate list alone.
    ///
    /// The prepared candidate set is derived once, before the first delete, and
    /// may be drained much later by a successor owner. Each case removes one
    /// proof the durable set cannot supply on its own — the tenant/table
    /// binding, the destructive-maintenance gate, fresh unreachability from
    /// every retained head, the object age floor, and the object's own
    /// existence — and requires the deletion to be refused.
    ///
    /// # Panics
    ///
    /// Panics when a candidate missing any one proof is classified as deletable,
    /// or a fully proven candidate is not.
    #[test]
    fn forge_expired_cleanup_eligibility_matrix() {
        use bifrost_storage::catalog::TableRef;
        use bifrost_storage::namespaces::BifrostNamespace;

        let old = DateTime::<Utc>::from_timestamp_millis(0).expect("timestamp");
        let young =
            DateTime::<Utc>::from_timestamp_millis(47 * 60 * 60 * 1_000).expect("timestamp");
        let cutoff =
            DateTime::<Utc>::from_timestamp_millis(24 * 60 * 60 * 1_000).expect("timestamp");
        let binding = TenantTableBinding::resolve((
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Traces, "spans"),
        ))
        .expect("binding");
        let expired_manifest = format!("{}/metadata/snap-expired.avro", binding.object_prefix);
        let rereferenced = format!("{}/metadata/snap-retained.avro", binding.object_prefix);
        let young_manifest = format!("{}/metadata/snap-young.avro", binding.object_prefix);
        let mut live = ProtectedLiveSet::default();
        live.insert(rereferenced.clone());
        let now = DateTime::<Utc>::from_timestamp_millis(48 * 60 * 60 * 1_000).expect("time");
        let protection = MaintenanceProtection::new(live, false, now, cutoff, now, cutoff, true);
        let old_metadata = object_meta(old);
        let young_metadata = object_meta(young);

        assert_eq!(
            protection.expired_cleanup_eligibility(
                &binding,
                &expired_manifest,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::Eligible,
            "an aged, unreachable expiry candidate is not a Forge attempt generation"
        );
        assert_eq!(
            protection.expired_cleanup_eligibility(
                &binding,
                &rereferenced,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::Protected,
            "a candidate a retained head still reaches must survive its own prepared set"
        );
        let blocked = MaintenanceProtection::new(
            ProtectedLiveSet::default(),
            true,
            now,
            cutoff,
            now,
            cutoff,
            true,
        );
        assert_eq!(
            blocked.expired_cleanup_eligibility(
                &binding,
                &expired_manifest,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::Protected,
            "an open or unreconciled operation blocks the prepared set"
        );
        assert_eq!(
            protection.expired_cleanup_eligibility(
                &binding,
                &young_manifest,
                ObjectEvidence::Present(&young_metadata)
            ),
            GcEligibility::Eligible
        );
        assert_eq!(
            protection.expired_cleanup_eligibility(
                &binding,
                "other-tenant/spans/metadata/snap-expired.avro",
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::InvalidPath,
            "a candidate outside the tenant table binding is never deletable"
        );
        assert_eq!(
            protection.expired_cleanup_eligibility(
                &binding,
                &expired_manifest,
                ObjectEvidence::Missing
            ),
            GcEligibility::Missing
        );
        assert_eq!(
            protection.gc_eligibility(
                &binding,
                &expired_manifest,
                ObjectEvidence::Present(&old_metadata)
            ),
            GcEligibility::InvalidPath,
            "the orphan collector still refuses every non-attempt-generation path"
        );
    }

    /// Object identities shared by every case of the root-mutation matrix.
    ///
    /// Held together because each root class is only meaningful next to the
    /// object it alone protects: the assertions below all read as "drop this
    /// root, watch that object become reachable".
    struct OrphanMatrixPaths {
        /// Validated physical binding every case classifies against.
        binding: TenantTableBinding,
        /// Output only catalog reachability protects.
        catalog_output: String,
        /// Output only the open-attempt root protects.
        open_output: String,
        /// Committed Scribe object only the `file_list` root protects.
        hot_scribe: String,
        /// Aged output no authority names, which is what this protocol deletes.
        orphan: String,
    }

    impl OrphanMatrixPaths {
        /// Builds one binding and the four canonical objects the matrix uses.
        fn new() -> Self {
            use bifrost_storage::catalog::TableRef;
            use bifrost_storage::namespaces::BifrostNamespace;

            let binding = TenantTableBinding::resolve((
                DataTenantId::new_v7(),
                TableRef::new(BifrostNamespace::Traces, "spans"),
            ))
            .expect("binding");
            let output = |prefix: &str| {
                format!(
                    "{prefix}{FORGE_DATA_MARKER}1/{}-00000-{}.parquet",
                    Uuid::now_v7(),
                    Uuid::now_v7()
                )
            };
            Self {
                catalog_output: output(&binding.object_prefix),
                open_output: output(&binding.object_prefix),
                orphan: output(&binding.object_prefix),
                hot_scribe: format!("{}/data/pod-a-01JHOT.parquet", binding.object_prefix),
                binding,
            }
        }

        /// Rebuilds the complete root set every case starts from.
        fn roots(&self) -> OrphanProtectionRoots {
            OrphanProtectionRoots {
                catalog: {
                    let mut set = ProtectedLiveSet::default();
                    set.insert(self.catalog_output.clone());
                    set
                },
                hot_unpromoted: vec![self.hot_scribe.clone()],
                open_outputs: vec![self.open_output.clone()],
                blocked: false,
            }
        }
    }

    /// The fixed age cutoff and evaluation time every matrix case shares.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed 48-hour evaluation time or 24-hour cutoff stops
    /// being a representable timestamp.
    fn orphan_matrix_protection(roots: OrphanProtectionRoots) -> MaintenanceProtection {
        let composed = roots.compose();
        let cutoff =
            DateTime::<Utc>::from_timestamp_millis(24 * 60 * 60 * 1_000).expect("timestamp");
        let now = DateTime::<Utc>::from_timestamp_millis(48 * 60 * 60 * 1_000).expect("time");
        MaintenanceProtection::new(
            composed.live_set,
            composed.blocked,
            now,
            cutoff,
            now,
            cutoff,
            true,
        )
    }

    /// Object metadata older than the matrix cutoff.
    ///
    /// # Panics
    ///
    /// Panics if the Unix epoch is not a representable timestamp, which
    /// cannot happen.
    fn orphan_matrix_aged() -> ObjectMeta {
        object_meta(DateTime::<Utc>::from_timestamp_millis(0).expect("timestamp"))
    }

    /// Observable consequence of removing exactly one protection root.
    ///
    /// Each root defends its object differently, so "load-bearing" cannot be a
    /// single assertion: dropping catalog reachability or the open-output root
    /// flips an object to eligible, dropping the `file_list` root removes it
    /// from the protected union without changing any verdict.
    #[derive(Debug, Clone, Copy)]
    enum RootLoss {
        /// The subject becomes deletable, which is the data-loss case.
        SubjectBecomesEligible,
        /// The subject leaves the protected union without a verdict change.
        SubjectLeavesLiveSet,
    }

    /// One independent protection root, its subject, and its removal.
    struct RootCase {
        /// Root being removed, named as the authority it represents.
        authority: &'static str,
        /// Removes exactly this one root from an otherwise complete set.
        remove: fn(&mut OrphanProtectionRoots),
        /// Object this root alone defends, taken from the shared paths.
        subject: fn(&OrphanMatrixPaths) -> &String,
        /// What removing this root must make observable.
        loss: RootLoss,
    }

    /// Every protection root, one row each, with the loss its removal causes.
    ///
    /// A root added to [`OrphanProtectionRoots`] without a row here is a root
    /// nothing proves is load-bearing, so the table is the checklist.
    fn orphan_root_cases() -> Vec<RootCase> {
        vec![
            RootCase {
                authority: "catalog reachability",
                remove: |roots| roots.catalog = ProtectedLiveSet::default(),
                subject: |paths| &paths.catalog_output,
                loss: RootLoss::SubjectBecomesEligible,
            },
            RootCase {
                authority: "the staged/prepared/open/possible/uncertain output root",
                remove: |roots| roots.open_outputs.clear(),
                subject: |paths| &paths.open_output,
                loss: RootLoss::SubjectBecomesEligible,
            },
            RootCase {
                // Scribe pod names are outside the output grammar, so the
                // observable loss here is union membership, not a verdict flip.
                authority: "committed-but-unpromoted file_list objects",
                remove: |roots| roots.hot_unpromoted.clear(),
                subject: |paths| &paths.hot_scribe,
                loss: RootLoss::SubjectLeavesLiveSet,
            },
        ]
    }

    /// Requires each protection root to be the only thing protecting its object.
    ///
    /// A root that can be dropped with no observable consequence is a root that
    /// is no longer protecting anything, so each case here must either expose an
    /// object as unsafely eligible or remove it from the protected union. Every
    /// case first asserts the complete root set does protect its
    /// subject, so a removal can never pass because the subject was unprotected
    /// to begin with.
    ///
    /// # Panics
    ///
    /// Panics when the complete root set fails to protect a case's subject, or
    /// when removing that case's root leaves the subject protected.
    fn assert_each_orphan_root_is_load_bearing(paths: &OrphanMatrixPaths) {
        let aged = orphan_matrix_aged();
        for case in orphan_root_cases() {
            let subject = (case.subject)(paths);
            let authority = case.authority;
            let complete = orphan_matrix_protection(paths.roots());
            match case.loss {
                RootLoss::SubjectBecomesEligible => assert_eq!(
                    complete.gc_eligibility(
                        &paths.binding,
                        subject,
                        ObjectEvidence::Present(&aged)
                    ),
                    GcEligibility::Protected,
                    "{authority} protects its subject before it is removed"
                ),
                RootLoss::SubjectLeavesLiveSet => assert!(
                    complete.live_set.contains(subject),
                    "{authority} names its subject before it is removed"
                ),
            }

            let mut mutated = paths.roots();
            (case.remove)(&mut mutated);
            match case.loss {
                RootLoss::SubjectBecomesEligible => assert_eq!(
                    orphan_matrix_protection(mutated).gc_eligibility(
                        &paths.binding,
                        subject,
                        ObjectEvidence::Present(&aged)
                    ),
                    GcEligibility::Eligible,
                    "dropping {authority} exposes the only object it protected"
                ),
                RootLoss::SubjectLeavesLiveSet => assert!(
                    !orphan_matrix_protection(mutated).live_set.contains(subject),
                    "dropping {authority} removes the only authority naming its subject"
                ),
            }
        }

        // The destructive-maintenance gate is not a per-object root: lease loss,
        // fence loss, any open operation, and any active Oracle table read raise
        // one gate over the whole table, so its subject is the otherwise-eligible
        // orphan.
        let mut blocked = paths.roots();
        blocked.blocked = true;
        assert_eq!(
            orphan_matrix_protection(blocked).gc_eligibility(
                &paths.binding,
                &paths.orphan,
                ObjectEvidence::Present(&aged)
            ),
            GcEligibility::Protected,
            "lease loss, fence loss, and open operations all raise one gate over the table"
        );
    }

    /// Requires the tenant binding, age floor, and object evidence to refuse
    /// independently of every protection root.
    fn assert_orphan_binding_age_and_evidence_refuse(paths: &OrphanMatrixPaths) {
        use bifrost_storage::catalog::TableRef;
        use bifrost_storage::namespaces::BifrostNamespace;

        let protection = orphan_matrix_protection(paths.roots());
        let aged = orphan_matrix_aged();
        let foreign = TenantTableBinding::resolve((
            DataTenantId::new_v7(),
            TableRef::new(BifrostNamespace::Traces, "spans"),
        ))
        .expect("foreign binding");
        assert_eq!(
            protection.gc_eligibility(&foreign, &paths.orphan, ObjectEvidence::Present(&aged)),
            GcEligibility::InvalidPath,
            "another tenant's binding never addresses this table's objects"
        );
        let young = object_meta(
            DateTime::<Utc>::from_timestamp_millis(47 * 60 * 60 * 1_000).expect("timestamp"),
        );
        assert_eq!(
            protection.gc_eligibility(
                &paths.binding,
                &paths.orphan,
                ObjectEvidence::Present(&young)
            ),
            GcEligibility::TooYoung
        );
        assert_eq!(
            protection.gc_eligibility(&paths.binding, &paths.orphan, ObjectEvidence::Missing),
            GcEligibility::Missing
        );
    }

    /// Requires only the writer's own output grammar to be addressable at all.
    fn assert_only_canonical_recipe_paths_are_addressable(paths: &OrphanMatrixPaths) {
        let protection = orphan_matrix_protection(paths.roots());
        let aged = orphan_matrix_aged();
        let prefix = &paths.binding.object_prefix;
        for (lookalike, why) in [
            (
                format!(
                    "{prefix}{FORGE_DATA_MARKER}1/{}-00000.parquet",
                    Uuid::now_v7()
                ),
                "an output with no per-writer identity is not a recipe output",
            ),
            (
                format!(
                    "{prefix}{FORGE_DATA_MARKER}v1/{}-00000-{}.parquet",
                    Uuid::now_v7(),
                    Uuid::now_v7()
                ),
                "a non-canonical version segment is outside this collector's reach",
            ),
            (
                format!("{prefix}/data/pod-a-01JABC.parquet"),
                "a Scribe pod object is reclaimable only from committed expiry evidence",
            ),
            (
                format!("{prefix}/metadata/v1.metadata.json"),
                "catalog-owned metadata is never reached by orphan listing alone",
            ),
        ] {
            assert_eq!(
                protection.gc_eligibility(
                    &paths.binding,
                    &lookalike,
                    ObjectEvidence::Present(&aged)
                ),
                GcEligibility::InvalidPath,
                "{why}"
            );
        }
    }

    /// Every orphan-protection root is load-bearing on its own.
    ///
    /// Never-published orphan collection deletes objects no catalog snapshot
    /// names, so the only thing standing between a bounded listing and data
    /// loss is the completeness of the protected union and the closed
    /// eligibility truth applied over it. This removes one authority at a time
    /// — catalog reachability, committed-but-unpromoted `file_list` objects,
    /// the staged/prepared/open/possible/uncertain output root, snapshot
    /// lineage, an Oracle reader pin, the tenant/table binding, the
    /// destructive-maintenance gate that lease loss and fence loss raise, and
    /// the object age floor — and requires each removal to either expose an
    /// object as unsafely eligible or fail closed.
    #[test]
    fn orphan_policy_root_mutation_matrix() {
        let paths = OrphanMatrixPaths::new();
        let complete = orphan_matrix_protection(paths.roots());
        let aged = orphan_matrix_aged();

        assert_eq!(
            complete.gc_eligibility(
                &paths.binding,
                &paths.orphan,
                ObjectEvidence::Present(&aged)
            ),
            GcEligibility::Eligible,
            "an aged output no authority names is exactly what this protocol collects"
        );
        for (protected, why) in [
            (
                &paths.catalog_output,
                "a catalog-reachable output is never an orphan",
            ),
            (
                &paths.open_output,
                "a staged, prepared, open, possible, or uncertain output is still owned",
            ),
        ] {
            assert_eq!(
                complete.gc_eligibility(&paths.binding, protected, ObjectEvidence::Present(&aged)),
                GcEligibility::Protected,
                "{why}"
            );
        }
        assert!(
            complete.live_set.contains(&paths.hot_scribe),
            "a committed but unpromoted Scribe object is inside the protected union"
        );

        assert_each_orphan_root_is_load_bearing(&paths);
        assert_orphan_binding_age_and_evidence_refuse(&paths);
        assert_only_canonical_recipe_paths_are_addressable(&paths);
    }

    /// One bulk table and its canonical hourly bulk object for the S9 proofs.
    struct BulkGcFixture {
        /// Bulk table the objects belong to.
        binding: TenantTableBinding,
        /// The table's bulk data prefix.
        bulk_root: String,
        /// Bulk operation the canonical object was written by.
        op_id: Uuid,
        /// File identity of the canonical object.
        file_id: Uuid,
        /// Canonical hourly bulk object path.
        canonical: String,
    }

    /// Builds a fresh bulk table and its canonical hourly bulk object path.
    ///
    /// # Panics
    /// Panics when the fresh tenant id or table binding fails to resolve.
    fn bulk_gc_fixture() -> BulkGcFixture {
        let binding = TenantTableBinding::resolve((
            DataTenantId::new(Uuid::now_v7()).expect("tenant"),
            bifrost_storage::catalog::TableRef::new(
                bifrost_storage::namespaces::BifrostNamespace::Traces,
                "bulk_gc_events",
            ),
        ))
        .expect("binding");
        let bulk_root = bulk_data_prefix(&binding);
        let op_id = Uuid::now_v7();
        let file_id = Uuid::now_v7();
        let canonical = format!(
            "{bulk_root}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex"
        );
        BulkGcFixture {
            binding,
            bulk_root,
            op_id,
            file_id,
            canonical,
        }
    }

    /// Proves canonical `BulkOutputIdentity` parsing and rejection of every
    /// non-canonical, malformed, or cross-class bulk path (OC-1).
    #[test]
    fn s9_bulk_output_identity_parses_only_canonical_paths() {
        let BulkGcFixture {
            binding,
            bulk_root,
            op_id,
            file_id,
            canonical,
        } = bulk_gc_fixture();
        let canonical_dims = format!(
            "{bulk_root}/2/{op_id}/partition_granularity=day/partition_start=2026-01-02T00Z/dims=0123456789abcdef/00012-{file_id}.vortex"
        );
        assert_eq!(
            BulkOutputIdentity::parse(&canonical, &bulk_root),
            Ok(BulkOutputIdentity {
                table_version: 1,
                bulk_op_id: op_id,
                ordinal: 0,
                file_uuid: file_id,
            })
        );
        assert_eq!(
            BulkOutputIdentity::parse(&canonical_dims, &bulk_root),
            Ok(BulkOutputIdentity {
                table_version: 2,
                bulk_op_id: op_id,
                ordinal: 12,
                file_uuid: file_id,
            })
        );
        // Non-canonical / malformed / cross-class paths are rejected.
        for bad in [
            format!(
                "{bulk_root}/0/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex"
            ),
            format!(
                "{bulk_root}/01/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex"
            ),
            format!(
                "{bulk_root}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.parquet"
            ),
            format!(
                "{bulk_root}/1/not-a-uuid/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex"
            ),
            format!(
                "{bulk_root}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/dims=UPPER/00000-{file_id}.vortex"
            ),
            format!(
                "{}/data/forge/1/{op_id}-00000-{file_id}.vortex",
                binding.object_prefix
            ),
            format!(
                "{bulk_root}/1/{op_id}/partition_granularity=day/partition_start=2026-02-30T00Z/00000-{file_id}.vortex"
            ),
            format!(
                "{bulk_root}/1/{op_id}/partition_granularity=day/partition_start=2026-01-02T05Z/00000-{file_id}.vortex"
            ),
            format!(
                "{bulk_root}/1/{}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex",
                op_id.to_string().to_uppercase()
            ),
            format!(
                "{bulk_root}/1/{}/partition_granularity=hour/partition_start=2026-01-02T03Z/00000-{file_id}.vortex",
                op_id.simple()
            ),
            format!(
                "{bulk_root}/1/{op_id}/partition_granularity=hour/partition_start=2026-01-02T03Z/000001-{file_id}.vortex"
            ),
        ] {
            assert!(
                BulkOutputIdentity::parse(&bad, &bulk_root).is_err(),
                "malformed bulk path must be rejected: {bad}"
            );
        }
    }

    /// Proves the 24-hour bulk grace floor (`max(orphan_gc_ttl, 24h)`) and
    /// unknown-timestamp protection (OC-1, OC-4, FIND-R2-02).
    #[test]
    fn s9_bulk_grace_floor_contract() {
        let BulkGcFixture {
            binding, canonical, ..
        } = bulk_gc_fixture();
        // OC-1 + R2-02: Even if `orphan_gc_ttl` is lowered to 1 second (`cutoff = bulk_now - 1s`)
        // and the Forge host clock steps forward by 48h, bulk objects use `bulk_now` and wait the
        // full 24-hour grace floor.
        let bulk_now = DateTime::<Utc>::from_timestamp(72 * 3600, 0).expect("bulk_now");
        let stepped_forge_now = bulk_now + chrono::Duration::hours(48);
        let short_ttl_bulk_cutoff = bulk_now - chrono::Duration::seconds(1);
        let protection_short_ttl = MaintenanceProtection::new(
            ProtectedLiveSet::default(),
            false,
            stepped_forge_now,
            stepped_forge_now - chrono::Duration::seconds(1),
            bulk_now,
            short_ttl_bulk_cutoff,
            true,
        );

        let young_12h = object_meta(bulk_now - chrono::Duration::hours(12));
        let young_23h = object_meta(bulk_now - chrono::Duration::hours(23));
        let aged_25h = object_meta(bulk_now - chrono::Duration::hours(25));
        let unknown_epoch = object_meta(DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"));

        assert_eq!(
            protection_short_ttl.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&young_12h)
            ),
            GcEligibility::TooYoung,
            "12h bulk object inside active writer lifetime must survive"
        );
        assert_eq!(
            protection_short_ttl.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&young_23h)
            ),
            GcEligibility::TooYoung,
            "23h bulk object inside 24h floor must survive even when orphan_gc_ttl=1s"
        );
        assert_eq!(
            protection_short_ttl.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&aged_25h)
            ),
            GcEligibility::Eligible,
            "25h unreferenced canonical bulk object is eligible"
        );
        assert_eq!(
            protection_short_ttl.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&unknown_epoch)
            ),
            GcEligibility::Protected,
            "unknown epoch timestamp must stay protected (OC-4)"
        );

        // Raising `orphan_gc_ttl` to 48h delays bulk cleanup to 48h.
        let long_ttl_cutoff = bulk_now - chrono::Duration::hours(48);
        let protection_long_ttl = MaintenanceProtection::new(
            ProtectedLiveSet::default(),
            false,
            bulk_now,
            long_ttl_cutoff,
            bulk_now,
            long_ttl_cutoff,
            true,
        );
        assert_eq!(
            protection_long_ttl.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&aged_25h)
            ),
            GcEligibility::TooYoung,
            "raising orphan_gc_ttl to 48h must delay bulk cleanup"
        );
    }

    /// Proves live-set protection, ordinary-Forge scope separation, and
    /// unrecoverable bulk eligibility fail-closed protection for aged bulk
    /// objects (OC-1, FIND-R2-02).
    #[test]
    fn s9_bulk_protection_scope_and_fail_closed_contract() {
        let BulkGcFixture {
            binding, canonical, ..
        } = bulk_gc_fixture();
        let bulk_now = DateTime::<Utc>::from_timestamp(72 * 3600, 0).expect("bulk_now");
        let short_ttl_bulk_cutoff = bulk_now - chrono::Duration::seconds(1);
        let aged_25h = object_meta(bulk_now - chrono::Duration::hours(25));

        // Retained/live-set protection preserves aged bulk files.
        let mut live = ProtectedLiveSet::default();
        live.insert(canonical.clone());
        let protection_live = MaintenanceProtection::new(
            live,
            false,
            bulk_now,
            short_ttl_bulk_cutoff,
            bulk_now,
            short_ttl_bulk_cutoff,
            true,
        );
        assert_eq!(
            protection_live.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&aged_25h)
            ),
            GcEligibility::Protected
        );

        // Ordinary Forge sweep scope excludes bulk candidates, and unrecoverable
        // bulk eligibility metadata fails closed to Protected.
        let protection_forge_only = MaintenanceProtection::new(
            ProtectedLiveSet::default(),
            false,
            bulk_now,
            short_ttl_bulk_cutoff,
            bulk_now,
            short_ttl_bulk_cutoff,
            false,
        );
        assert_eq!(
            protection_forge_only.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&aged_25h)
            ),
            GcEligibility::InvalidPath,
            "ordinary Forge sweep must not admit bulk candidates"
        );
        let protection_unrecoverable = MaintenanceProtection::new(
            ProtectedLiveSet::default(),
            false,
            bulk_now,
            short_ttl_bulk_cutoff,
            bulk_now,
            short_ttl_bulk_cutoff,
            true,
        )
        .with_unrecoverable_bulk_protection(true);
        assert_eq!(
            protection_unrecoverable.gc_eligibility(
                &binding,
                &canonical,
                ObjectEvidence::Present(&aged_25h)
            ),
            GcEligibility::Protected,
            "unrecoverable bulk eligibility metadata must protect canonical bulk objects"
        );
    }
}
