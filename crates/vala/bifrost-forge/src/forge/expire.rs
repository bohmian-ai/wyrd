//! Iceberg snapshot expiry for the Forge maintenance loop.

use super::compact::ForgeConfig;
use super::live_reconcile::DestructiveMaintenance;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use iceberg::table::Table;
use iceberg::transaction::{
    ApplyTransactionAction, CleanupTraversalLimits, ExpiredFileSet, Transaction,
    expired_files_between,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_sql::queries::forge_operations::ForgeOperations;
use vala_sql::queries::forge_tasks::ForgeTasks;
use vala_sql::queries::oracle_reader_authority::ExclusiveTableAuthority;
use vala_sql::row_types::forge_operations::{
    ForgeClaimTable, ForgeExpirationAuthority, ForgeExpirationPreparation,
    ForgeExpirationResetRequest, ForgeExpirationSettlement, ForgeExpirationSettlementRequest,
    ForgeOperationFamily, ForgeOperationStateRow, ForgeSnapshotExpirationClaim,
};
use vala_sql::row_types::forge_tasks::{
    ForgeCleanupCandidate, ForgeCleanupCategory, ForgeCleanupPath, ForgeTaskEvidence,
    ForgeTaskTableIdentity, SnapshotWatermark,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{AuditDetail, ForgeSnapshotExpirePhase, StoragePath};

use bifrost_storage::catalog::{BIFROST_CATALOG_NAME, TenantTableBinding};
#[cfg(test)]
use bifrost_storage::namespaces::BifrostNamespace;

use super::Forge;
use super::compact::ForgeTableKey;
use super::error::ForgeError;
use super::expiry_policy::{SnapshotExpiryDecision, SnapshotExpiryPolicy, SnapshotProtectionRoots};
use super::lease::ForgeLease;
use super::metrics::ForgeTelemetry;

/// The minimum information needed to select snapshots without relying on
/// Iceberg's numeric snapshot identifiers for ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotSummary {
    /// Snapshot identifier.
    pub id: i64,
    /// Parent in the snapshot ancestry.
    pub parent_id: Option<i64>,
    /// Creation time in Unix milliseconds.
    pub timestamp_ms: i64,
}

/// Bounded snapshot-expiry reconciliation evidence for one table pass.
#[derive(Debug, Default)]
pub(crate) struct ExpiryReconciliationOutcome {
    /// Prepared operations completed or proven externally complete.
    pub(crate) recovered: usize,
    /// Young prepared operations retained inside the uncertainty bound.
    pub(crate) pending: usize,
    /// Prepared selections no longer safe to replay.
    pub(crate) unresolved: usize,
    /// Fail-closed destructive-maintenance disposition.
    pub(crate) destructive_maintenance: DestructiveMaintenance,
    /// The terminal transition this pass decided and left uncommitted.
    ///
    /// `Some` means the pass proved its selection's fate and ended; the
    /// caller commits it with [`Forge::commit_expiry_terminal`] once nothing
    /// renews the task claim any more. `None` means the pass decided nothing
    /// terminal and the task stays this attempt's.
    pub(crate) terminal: Option<ExpiryTerminal>,
}

/// The terminal transition one snapshot-expiration pass decided.
///
/// A pass ends at this decision and writes no terminal task state itself. The
/// attempt's settlement seam commits it after the claim heartbeat stops, so
/// the task claim, which is the table's only authority, is released in exactly
/// one place and never while it is still being renewed.
#[derive(Debug)]
pub(crate) enum ExpiryTerminal {
    /// The selection's commit was proven: settle operation and task together.
    Settle(Box<ExpirySettlement>),
    /// The selection provably never committed: release it for replanning.
    Reset(Box<ExpiryReset>),
}

impl ExpiryTerminal {
    /// Returns the task evidence this terminal transition stores.
    ///
    /// A settlement carries its exact cleanup candidates; a reset stores no
    /// evidence, so it reports the empty pre-commit evidence.
    pub(crate) fn evidence(&self) -> ForgeTaskEvidence {
        match self {
            Self::Settle(settlement) => settlement.evidence.clone(),
            Self::Reset(_) => prepared_expiry_evidence(),
        }
    }
}

/// One proven expiration settlement, derived and ready to commit.
///
/// Every read the settlement needs — the committed table, its evidence, and
/// the cleanup candidates — happened when the pass decided it, so committing
/// is the single atomic SQL transition and nothing else.
#[derive(Debug)]
pub(crate) struct ExpirySettlement {
    /// Tenant whose transaction settles the operation.
    tenant: DataTenantId,
    /// Current mutation authority, which need not be the preparing worker.
    authority: ForgeExpirationAuthority,
    /// Registered table the resolved claims are bound to.
    table: ForgeClaimTable,
    /// Whether this attempt proved the commit or recovered a predecessor's.
    settlement: ForgeExpirationSettlement,
    /// Final task evidence, including the exact cleanup candidates.
    evidence: ForgeTaskEvidence,
    /// Prepared detail whose selected snapshots the expiry counter reports.
    prepared: AuditDetail,
    /// Terminal detail recorded as the operation's lineage.
    terminal: AuditDetail,
}

/// One unproven expiration selection, ready to release.
#[derive(Debug)]
pub(crate) struct ExpiryReset {
    /// Tenant whose transaction releases the operation.
    tenant: DataTenantId,
    /// Current mutation authority releasing the selection.
    authority: ForgeExpirationAuthority,
    /// Registered table whose claims are released.
    table: ForgeClaimTable,
    /// Immutable Prepared detail the released operation was opened with.
    detail: AuditDetail,
    /// Why the selection is provably uncommitted, for the release log.
    cause: String,
}

/// The claimed Forge task one snapshot-expiration pass acts under.
///
/// Preparation, reset, and settlement are all authorized by the exact task,
/// attempt, and current owner of the live claim, so the pass
/// carries that identity from the worker's claim down to the three
/// [`ForgeOperations`] transactions instead of re-deriving it from durable
/// state it does not own.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExpiryTaskAuthority {
    /// Stable task identity carrying this expiration.
    pub(crate) task: Uuid,
    /// Attempt generation, preserved across reconciliation takeover.
    pub(crate) attempt: Uuid,
    /// Worker acting on the task right now.
    pub(crate) worker: Uuid,
}

/// Selects every retained snapshot that is neither current nor a ref head.
///
/// There is no age or depth retention: a replaced snapshot is eligible as soon
/// as nothing else roots it. Roots outside Iceberg — open attempts, rewrite
/// lineage, existing claims — are removed by the expiry policy, and active
/// Oracle readers refuse the whole operation at preparation.
#[must_use]
pub fn select_expirable_snapshots(
    snapshots: &[SnapshotSummary],
    current_snapshot_id: Option<i64>,
    ref_heads: &[i64],
) -> Vec<i64> {
    let mut selected = snapshots
        .iter()
        .map(|snapshot| snapshot.id)
        .filter(|id| Some(*id) != current_snapshot_id && !ref_heads.contains(id))
        .collect::<Vec<_>>();
    selected.sort_unstable();
    selected
}

impl Forge {
    /// Reconcile and expire snapshots while retaining the shared table fence.
    ///
    /// # Errors
    ///
    /// Returns lease, catalog, SQL, audit, or reconciliation failures.
    ///
    /// # Cancellation
    ///
    /// Cancellation stops before the next effect. If it races the catalog
    /// commit, the Prepared operation remains open and reconciliation is required.
    pub(super) async fn run_snapshot_expiry_for_table(
        &self,
        lease: &mut ForgeLease,
        key: &ForgeTableKey,
        binding: &TenantTableBinding,
        authority: &ExpiryTaskAuthority,
        now: DateTime<Utc>,
        stop: &CancellationToken,
    ) -> Result<ExpiryReconciliationOutcome, ForgeError> {
        self.run_snapshot_expiry_for_table_inner(lease, key, binding, authority, now, stop)
            .await
    }

    /// Runs one table-scoped snapshot-expiry pass for integration fixtures.
    ///
    /// The fixture supplies the claimed task authority the production worker
    /// would supply, so the same three [`ForgeOperations`] transactions bracket
    /// the same pinned Iceberg call. The fixture runs no heartbeat, so it
    /// commits the pass's decided terminal as soon as the pass returns, and
    /// returns the settled task evidence when that terminal was a settlement.
    ///
    /// # Errors
    ///
    /// Returns lease, catalog, SQL, audit, or reconciliation failures from the
    /// unchanged production expiry owner.
    #[cfg(feature = "test-support")]
    pub async fn run_snapshot_expiry_for_test(
        &self,
        binding: &TenantTableBinding,
        task_id: Uuid,
        attempt_id: Uuid,
        worker_id: Uuid,
    ) -> Result<Option<ForgeTaskEvidence>, ForgeError> {
        let key = ForgeTableKey {
            tenant: binding.tenant,
            table_ref: binding.table_ref.clone(),
        };
        let mut lease = ForgeLease::confirm(
            ForgeTasks::new(self.core.operator_pool.clone()),
            task_id,
            attempt_id,
            worker_id,
            self.core.config.lease_ttl,
        )
        .await?;
        let outcome = self
            .run_snapshot_expiry_for_table(
                &mut lease,
                &key,
                binding,
                &ExpiryTaskAuthority {
                    task: task_id,
                    attempt: attempt_id,
                    worker: worker_id,
                },
                self.core.clock.now()?,
                &CancellationToken::new(),
            )
            .await?;
        let Some(terminal) = outcome.terminal else {
            return Ok(None);
        };
        let settled = matches!(terminal, ExpiryTerminal::Settle(_)).then(|| terminal.evidence());
        self.commit_expiry_terminal(terminal).await?;
        Ok(settled)
    }
}

impl Forge {
    /// Reconcile this task's prepared expiry, then expire eligible snapshots.
    ///
    /// Current and reference heads, plus their retained ancestry, are protected by
    /// [`select_expirable_snapshots`]. Recovery of an accepted Prepared operation
    /// ends the pass so a successor never submits a second expiry effect from the
    /// same metadata load. New selections reload metadata before commit.
    ///
    /// The preparation transaction commits before the second catalog read, so
    /// its uncertain-effect evidence is durable before Iceberg is touched. The
    /// table's exclusive maintenance authority is the one SQL lock deliberately
    /// held across that IO: it is taken before preparation and surrendered
    /// only once the commit's outcome is known, which is what makes the reader
    /// check and the destructive commit inseparable.
    ///
    /// # Errors
    /// Returns [`ForgeError::Shutdown`] when `stop` is cancelled at a stage
    /// boundary, [`ForgeError::FenceLost`] when the table lease fence is gone,
    /// an SQL conflict when an Oracle query still holds the table's read
    /// authority, policy and metadata errors from snapshot selection, and the
    /// catalog, SQL, or object-store error of any reconciliation, preparation,
    /// commit, or settlement derivation. Drift and a definite optimistic-commit
    /// rejection are not errors: they decide a reset and return a blocked
    /// outcome. A proven commit decides a settlement; neither is committed
    /// here, the caller commits [`ExpiryReconciliationOutcome::terminal`].
    ///
    /// # Cancellation and partial progress
    /// Cancellation is observed only at stage boundaries before preparation
    /// and before the corroborating read; nothing durable has happened at
    /// either point. Once preparation commits, the operation, task, and claims
    /// stay `Prepared` on every exit that does not prove the commit's outcome
    /// (a dropped future, a retryable catalog error, or any later failure), so
    /// the next pass reconciles that one operation instead of submitting a
    /// second expiry. Dropping the future while the exclusive authority is
    /// held rolls its transaction back and releases the table to readers.
    async fn run_snapshot_expiry_for_table_inner(
        &self,
        lease: &mut ForgeLease,
        key: &ForgeTableKey,
        binding: &TenantTableBinding,
        authority: &ExpiryTaskAuthority,
        now: DateTime<Utc>,
        stop: &CancellationToken,
    ) -> Result<ExpiryReconciliationOutcome, ForgeError> {
        require_running(stop)?;
        let mut outcome = self
            .reconcile_expiry(lease, key, binding, authority, now, stop)
            .await?;
        if outcome.recovered > 0 {
            return Ok(outcome);
        }
        if outcome.destructive_maintenance == DestructiveMaintenance::Blocked {
            return Ok(outcome);
        }
        require_running(stop)?;
        lease.require_fence().await?;
        let table = self.load_table(&binding.table_ident()).await?;
        let roots = self
            .snapshot_protection_roots(key, &table, outcome.destructive_maintenance)
            .await?;
        let (summaries, ref_heads) = snapshot_summaries(&table)?;
        let decision = SnapshotExpiryPolicy {
            snapshots: &summaries,
            current_snapshot_id: table.metadata().current_snapshot_id(),
            ref_heads: &ref_heads,
            roots: &roots,
            traversal_limit: self.core.config.max_retained_snapshots_per_table,
        }
        .decide()?;
        let SnapshotExpiryDecision::Expire { snapshot_ids } = decision else {
            return Ok(outcome);
        };
        let detail = expiry_detail(&table, key, snapshot_ids, ref_heads)?;
        let claim_table = self.expiry_claim_table(key, &table).await?;
        require_running(stop)?;
        lease.require_fence().await?;
        // The exclusive table authority is held from reader exclusion through
        // the Iceberg commit's known outcome, so no Oracle cut can pin the
        // pre-expiry pointer between the reader check and the commit. It is
        // surrendered before reset or settlement, which take the same row on
        // their own connection.
        let mut authority_conn = self
            .core
            .vala
            .tenant_conn(key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let exclusive = super::table_authority::TableAuthority::new(&mut authority_conn)
            .exclusive(key.tenant, &key.table_ref)
            .await?;
        self.prepare_expiration(key, authority, &exclusive, &claim_table, &detail)
            .await?;
        require_running(stop)?;
        // The one corroborating read. Every pinned field must still be exactly
        // what preparation recorded; anything else is definite pre-call drift
        // that releases the claims without making a single Iceberg mutation.
        let reloaded = self.load_table(&binding.table_ident()).await?;
        let effect = match corroborate_expiry(&reloaded, &claim_table, &detail) {
            Err(drift) => Err(drift),
            Ok(()) => Ok(self
                .complete_expiry(lease, key, &exclusive, reloaded, &detail, stop)
                .await),
        };
        drop(exclusive);
        authority_conn.commit().await.map_err(ForgeError::Sql)?;
        let expired_files = match effect {
            Err(drift) => {
                outcome.terminal = Some(reset_expiration(
                    key,
                    authority,
                    claim_table,
                    detail,
                    &drift,
                ));
                outcome.unresolved = outcome.unresolved.saturating_add(1);
                outcome.destructive_maintenance = DestructiveMaintenance::Blocked;
                return Ok(outcome);
            }
            Ok(Ok(files)) => files,
            // A definite optimistic-commit rejection proves the mutation was
            // never applied, so it releases the claims exactly like drift.
            // A retryable catalog error is not that proof: the pinned Iceberg
            // transaction exhausted its own budget without ever learning
            // whether the commit landed, so it falls through to the uncertain
            // path below. Every other failure leaves acceptance unproven and
            // therefore leaves task, operation, and claims Prepared for
            // reconciliation.
            Ok(Err(ForgeError::Catalog(error))) if !error.retryable() => {
                let rejection = ForgeError::Catalog(error);
                outcome.terminal = Some(reset_expiration(
                    key,
                    authority,
                    claim_table,
                    detail,
                    &rejection,
                ));
                outcome.unresolved = outcome.unresolved.saturating_add(1);
                outcome.destructive_maintenance = DestructiveMaintenance::Blocked;
                return Ok(outcome);
            }
            Ok(Err(error)) => return Err(error),
        };
        outcome.terminal = Some(
            self.settle_expiration(
                binding,
                &expiration_authority(authority),
                claim_table,
                detail,
                &expired_files,
                ForgeExpirationSettlement::Committed,
            )
            .await?,
        );
        outcome.recovered = outcome.recovered.saturating_add(1);
        Ok(outcome)
    }
}

impl Forge {
    /// Gathers every non-catalog authority that protects a snapshot.
    ///
    /// The roots are read together, under the fence this pass already
    /// holds, because a decision made from two of them is not a smaller
    /// decision — it is an unsafe one. Watermarks are returned unvalidated;
    /// corroborating them against Iceberg belongs to the policy, which is the
    /// owner that also knows the ancestry they must be reachable from. On the
    /// leader, a compaction it selected but no worker has started yet joins
    /// the attempt watermarks.
    ///
    /// # Errors
    ///
    /// Returns SQL or identity failures from the durable watermark reads, and
    /// [`ForgeError::SnapshotExpiry`] when either bounded query overflowed,
    /// which means the protected set is not provably complete, or when the
    /// leader's selected compaction holds no retained snapshot.
    async fn snapshot_protection_roots(
        &self,
        key: &ForgeTableKey,
        table: &Table,
        destructive_maintenance: DestructiveMaintenance,
    ) -> Result<SnapshotProtectionRoots, ForgeError> {
        let identity = ForgeTaskTableIdentity::new(
            bifrost_storage::catalog::BIFROST_CATALOG_NAME,
            key.table_ref.namespace.as_str(),
            key.table_ref.name.as_str(),
        )
        .map_err(ForgeError::Sql)?;
        let cap = u32::try_from(self.core.config.max_open_operations_per_table).map_err(|_| {
            ForgeError::InvalidConfig {
                detail: "Forge active-watermark cap exceeds u32".to_owned(),
            }
        })?;
        let mut conn = self
            .core
            .vala
            .tenant_conn(key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let (mut attempt_watermarks, attempts_overflowed) =
            ForgeTasks::new(self.core.operator_pool.clone())
                .watermarks(&mut conn, &identity, cap)
                .await
                .map_err(ForgeError::Sql)?;
        attempt_watermarks.extend(self.leader_compaction_watermark(key.tenant, identity, table)?);
        // Snapshots another prepared expiration already claimed are removed
        // from this pass in the same transaction the other roots are read in.
        // Preparation re-checks the claim index under the table lock; this read
        // only keeps a pass from planning work that is already owned.
        let claimed_snapshot_ids = super::table_authority::TableAuthority::new(&mut conn)
            .claimed_snapshot_ids(key.tenant, &key.table_ref)
            .await?;
        // Oracle readers record nothing; a snapshot replaced within the
        // retention window may still be read and is kept. The observation
        // commits with the other roots.
        let current = table.metadata().current_snapshot_id();
        let replaced = table
            .metadata()
            .snapshots()
            .map(|snapshot| snapshot.snapshot_id())
            .filter(|id| Some(*id) != current)
            .collect::<Vec<_>>();
        let retained_snapshot_ids = super::table_authority::TableAuthority::new(&mut conn)
            .retained_supersessions(
                key.tenant,
                &key.table_ref,
                &replaced,
                self.core.config.snapshot_retention,
            )
            .await?;
        conn.commit().await.map_err(ForgeError::Sql)?;
        if attempts_overflowed {
            return Err(ForgeError::SnapshotExpiry {
                detail: "active Forge protection set exceeded its bounded query".to_owned(),
            });
        }
        Ok(SnapshotProtectionRoots {
            attempt_watermarks,
            lineage_snapshot_id: head_lineage_snapshot_id(table),
            claimed_snapshot_ids,
            retained_snapshot_ids,
            destructive_maintenance,
        })
    }

    /// Returns the snapshot a compaction the leader selected still holds.
    ///
    /// A pulled compaction writes its durable watermark only when a worker
    /// starts it, so until then the leader's in-memory track is the one
    /// record of the snapshot it was selected against. Without this root the
    /// leader's own clamp would decide only that expiry is due, and the
    /// effect would still expire the selected snapshot. The timestamp comes
    /// from the table the policy decides over, so a held snapshot the table no
    /// longer retains cannot silently protect nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::SnapshotExpiry`] when the leader holds a
    /// compaction without an observed snapshot, or one whose snapshot the
    /// table no longer retains: neither leaves a provable protection.
    fn leader_compaction_watermark(
        &self,
        tenant: DataTenantId,
        table: ForgeTaskTableIdentity,
        iceberg_table: &Table,
    ) -> Result<Option<SnapshotWatermark>, ForgeError> {
        // ponytail: only the leader's memory holds a pulled-not-started
        // watermark, so an expiry a non-leader worker runs sees the durable
        // roots alone; route such effects through the leader if they ever
        // run outside its maintenance pass.
        let Some(term) = self.leadership.held() else {
            return Ok(None);
        };
        let key = super::leader::ForgeTableKey { tenant, table };
        let Some(held) = term.schedule().processing_watermark(&key) else {
            return Ok(None);
        };
        let snapshot = held
            .and_then(|snapshot_id| iceberg_table.metadata().snapshot_by_id(snapshot_id))
            .ok_or_else(|| ForgeError::SnapshotExpiry {
                detail: "a selected compaction holds no retained snapshot".to_owned(),
            })?;
        Ok(Some(SnapshotWatermark {
            snapshot_id: snapshot.snapshot_id(),
            timestamp_ms: snapshot.timestamp_ms(),
        }))
    }
}

/// Reads the base snapshot the branch head's rewrite lineage still references.
///
/// A head that is not a Forge rewrite snapshot protects no lineage, and a head
/// whose properties do not parse as a complete rewrite identity is not lineage
/// this owner wrote. Both are `None` rather than an error: neither is a reason
/// to refuse expiry, only a reason not to protect an extra snapshot.
fn head_lineage_snapshot_id(table: &Table) -> Option<i64> {
    let properties = table
        .metadata()
        .current_snapshot()?
        .summary()
        .additional_properties
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    super::publication::RewriteSnapshotProperties::validate(&properties)
        .ok()
        .map(|rewrite| rewrite.base_snapshot_id)
}

/// Validates that every watermark names a retained snapshot on an approved
/// head's ancestry, with the timestamp Iceberg records for it.
///
/// Snapshot identifiers are used only for ancestry lookup, so non-monotonic
/// Iceberg IDs remain valid.
///
/// # Errors
///
/// Returns snapshot-expiry failure when a watermark is absent from retained
/// ancestry, a ref head is itself unretained, the ancestry graph cycles or
/// exceeds its bound, or a watermark's persisted timestamp does not match
/// Iceberg metadata. A parent an earlier expiration removed is not a failure:
/// it truncates the retained walk.
pub(super) fn validate_watermarks(
    snapshots: &[SnapshotSummary],
    current_snapshot_id: Option<i64>,
    ref_heads: &[i64],
    watermarks: &[SnapshotWatermark],
    traversal_limit: usize,
) -> Result<(), ForgeError> {
    let by_id = snapshots
        .iter()
        .map(|snapshot| (snapshot.id, *snapshot))
        .collect::<HashMap<_, _>>();
    let mut heads = ref_heads.iter().copied().collect::<HashSet<_>>();
    if let Some(current) = current_snapshot_id {
        heads.insert(current);
    }
    let table_is_empty = snapshots.is_empty() && heads.is_empty();
    if table_is_empty {
        return watermarks.iter().try_for_each(|watermark| {
            if watermark.snapshot_id == 0 && watermark.timestamp_ms == 0 {
                Ok(())
            } else {
                Err(ForgeError::SnapshotExpiry {
                    detail: "non-sentinel watermark protects an empty Iceberg table".to_owned(),
                })
            }
        });
    }
    if watermarks
        .iter()
        .any(|watermark| watermark.snapshot_id == 0 || watermark.timestamp_ms == 0)
    {
        return Err(ForgeError::SnapshotExpiry {
            detail: "sentinel watermark is invalid for a non-empty Iceberg table".to_owned(),
        });
    }
    let mut reachable = HashSet::new();
    for head in heads {
        if !by_id.contains_key(&head) {
            return Err(ForgeError::SnapshotExpiry {
                detail: format!("Iceberg snapshot ancestry is missing head snapshot {head}"),
            });
        }
        let mut path = HashSet::new();
        let mut cursor = Some(head);
        while let Some(id) = cursor {
            if !path.insert(id) {
                return Err(ForgeError::SnapshotExpiry {
                    detail: format!("Iceberg snapshot ancestry contains a cycle at {id}"),
                });
            }
            // A parent an earlier expiration already removed is where the
            // retained ancestry ends, not a malformed graph: Iceberg leaves the
            // surviving snapshot's `parent_snapshot_id` pointing at the deleted
            // one. Every snapshot a watermark protects lies on the chain between
            // it and a head, which expiration never removed while the watermark
            // was held, so the truncated walk still reaches all of them, and a
            // watermark below the truncation is caught by the detached-from-heads
            // refusal below.
            let Some(snapshot) = by_id.get(&id) else {
                break;
            };
            if reachable.len() >= traversal_limit && !reachable.contains(&id) {
                return Err(ForgeError::SnapshotExpiry {
                    detail: "Iceberg snapshot ancestry exceeded its traversal bound".to_owned(),
                });
            }
            reachable.insert(id);
            cursor = snapshot.parent_id;
        }
    }
    watermarks.iter().try_for_each(|watermark| {
        let snapshot =
            by_id
                .get(&watermark.snapshot_id)
                .ok_or_else(|| ForgeError::SnapshotExpiry {
                    detail: format!(
                        "active Forge watermark snapshot {} is not retained",
                        watermark.snapshot_id
                    ),
                })?;
        if !reachable.contains(&watermark.snapshot_id) {
            return Err(ForgeError::SnapshotExpiry {
                detail: format!(
                    "active Forge watermark snapshot {} is detached from approved heads",
                    watermark.snapshot_id
                ),
            });
        }
        if snapshot.timestamp_ms != watermark.timestamp_ms {
            return Err(ForgeError::SnapshotExpiry {
                detail: format!(
                    "active Forge watermark {} timestamp does not match Iceberg ancestry",
                    watermark.snapshot_id
                ),
            });
        }
        Ok(())
    })
}

/// Rejects entry into a new expiry effect after operation authority is cancelled.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] when the shared claim/lease/shutdown token is cancelled.
fn require_running(stop: &CancellationToken) -> Result<(), ForgeError> {
    if stop.is_cancelled() {
        Err(ForgeError::Shutdown)
    } else {
        Ok(())
    }
}

/// Extract snapshot timestamps, parent links, and every metadata reference head.
///
/// # Errors
///
/// Returns snapshot-expiry failure when metadata serialization fails or any
/// named reference does not carry a resolvable snapshot head.
fn snapshot_summaries(table: &Table) -> Result<(Vec<SnapshotSummary>, Vec<i64>), ForgeError> {
    let summaries = table
        .metadata()
        .snapshots()
        .map(|snapshot| SnapshotSummary {
            id: snapshot.snapshot_id(),
            parent_id: snapshot.parent_snapshot_id(),
            timestamp_ms: snapshot.timestamp_ms(),
        })
        .collect::<Vec<_>>();
    let metadata =
        serde_json::to_value(table.metadata()).map_err(|error| ForgeError::SnapshotExpiry {
            detail: format!("serialize Iceberg references: {error}"),
        })?;
    let ref_heads = metadata
        .get("refs")
        .and_then(serde_json::Value::as_object)
        .map(|refs| {
            refs.values()
                .map(|value| {
                    value
                        .get("snapshot-id")
                        .or_else(|| value.get("snapshot_id"))
                        .and_then(serde_json::Value::as_i64)
                        .ok_or_else(|| ForgeError::SnapshotExpiry {
                            detail: "Iceberg metadata reference has no resolvable snapshot head"
                                .to_owned(),
                        })
                })
                .collect::<Result<Vec<_>, ForgeError>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok((summaries, ref_heads))
}

/// Build canonical audit detail for a snapshot-expiry selection.
///
/// Both id lists are sorted so the derived operation id is stable for the
/// same selection regardless of discovery order.
///
/// # Errors
/// Returns [`ForgeError::Catalog`] when the table has no metadata location and
/// [`ForgeError::SnapshotExpiry`] when that location is not a valid storage
/// path.
fn expiry_detail(
    table: &Table,
    key: &ForgeTableKey,
    mut selected_snapshot_ids: Vec<i64>,
    mut retained_ref_heads: Vec<i64>,
) -> Result<AuditDetail, ForgeError> {
    selected_snapshot_ids.sort_unstable();
    retained_ref_heads.sort_unstable();
    let base_metadata_location = table
        .metadata_location_result()
        .map_err(ForgeError::Catalog)
        .and_then(|location| {
            StoragePath::new(location.to_owned()).map_err(|error| ForgeError::SnapshotExpiry {
                detail: error.to_string(),
            })
        })?;
    Ok(AuditDetail::ForgeSnapshotExpire {
        operation_id: expiry_operation_id(key, &base_metadata_location, &selected_snapshot_ids),
        phase: ForgeSnapshotExpirePhase::Prepared,
        group: table_resource_for_key(key),
        base_metadata_location,
        current_snapshot_id: table.metadata().current_snapshot_id(),
        retained_ref_heads,
        selected_snapshot_ids,
    })
}

/// Validates and borrows the canonical selection encoded by expiry audit detail.
///
/// # Errors
///
/// Returns [`ForgeError::SnapshotExpiry`] when `detail` is not snapshot-expiry
/// evidence for `key`, or when its selected snapshot identifiers are not a
/// non-empty strictly increasing sequence.
fn expiry_selection<'detail>(
    detail: &'detail AuditDetail,
    key: &ForgeTableKey,
) -> Result<&'detail [i64], ForgeError> {
    let AuditDetail::ForgeSnapshotExpire {
        operation_id: _,
        selected_snapshot_ids,
        group,
        ..
    } = detail
    else {
        return Err(ForgeError::SnapshotExpiry {
            detail: "expiry audit detail has the wrong kind".to_owned(),
        });
    };
    if group != &table_resource_for_key(key)
        || selected_snapshot_ids.is_empty()
        || selected_snapshot_ids
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
    {
        return Err(ForgeError::SnapshotExpiry {
            detail: "expiry audit detail is not canonical".to_owned(),
        });
    }
    Ok(selected_snapshot_ids)
}

/// Commit an expiry selection after rechecking metadata and the lease fence.
impl Forge {
    /// Submits the canonical expiry transaction while preserving uncertain acceptance.
    ///
    /// `exclusive` is the table's live exclusive maintenance authority. The
    /// borrow keeps every Oracle cut acquisition on this table waiting until
    /// the caller surrenders it after this commit's outcome is known, so a
    /// reader either committed before the authority was taken — and no
    /// authority exists — or observes the post-expiry pointer.
    ///
    /// # Errors
    ///
    /// Returns validation, authority-coverage, lease, catalog, traversal, or
    /// reconciliation failures.
    /// Timeout or cancellation after submission returns reconciliation-required
    /// and deliberately leaves the caller's Prepared operation open.
    ///
    /// # Cancellation
    ///
    /// Cancellation is raced against the in-flight catalog commit. The future's
    /// cancellation is never treated as proof that the remote commit was rejected.
    async fn complete_expiry(
        &self,
        lease: &mut ForgeLease,
        key: &ForgeTableKey,
        exclusive: &ExclusiveTableAuthority<'_, '_>,
        table: Table,
        detail: &AuditDetail,
        stop: &CancellationToken,
    ) -> Result<ExpiredFileSet, ForgeError> {
        super::table_authority::require_covers(exclusive, key.tenant, &key.table_ref)?;
        let selected_snapshot_ids = expiry_selection(detail, key)?;
        if !lease.renew().await? {
            return Err(lease.fence_lost());
        }
        if !lease.commit_window_fits(self.core.config.commit_window()) {
            return Err(lease.fence_lost());
        }
        let tx = Transaction::new(&table);
        let action = tx
            .expire_snapshots()
            .explicit_ids_only(true)
            .expire_snapshot_ids(selected_snapshot_ids.iter().copied());
        let transaction = ApplyTransactionAction::apply(action, tx).map_err(ForgeError::Catalog)?;
        lease.require_fence().await?;
        if !lease.commit_window_fits(self.core.config.commit_window()) {
            return Err(lease.fence_lost());
        }
        require_running(stop)?;
        let commit = transaction.commit_once(self.core.catalog.as_ref());
        tokio::pin!(commit);
        let committed = tokio::select! {
            response = tokio::time::timeout(
                self.core.config.iceberg_total_retry_timeout,
                &mut commit,
            ) => match response {
                Ok(Ok(table)) => table,
                Ok(Err(error)) => return Err(ForgeError::Catalog(error)),
                Err(_) => return Err(ForgeError::Reconciliation {
                    detail: "Iceberg snapshot expiry commit timed out with unknown acceptance"
                        .to_owned(),
                }),
            },
            () = stop.cancelled() => return Err(ForgeError::Reconciliation {
                detail: "Iceberg snapshot expiry commit was cancelled with unknown acceptance"
                    .to_owned(),
            }),
        };
        #[cfg(feature = "test-support")]
        if self.core.expiry_controls.pause_expiry_accepted(stop).await {
            return Err(ForgeError::Reconciliation {
                detail: "Iceberg snapshot expiry commit was accepted before cancellation"
                    .to_owned(),
            });
        }
        let expired_files = derive_expired_files(
            &table,
            &committed,
            cleanup_traversal_items(&self.core.config)?,
            self.core.config.max_maintenance_bytes_per_tick,
            self.core.config.max_gc_candidates_per_batch,
        )
        .await?;
        lease.require_fence().await?;
        Ok(expired_files)
    }
}

/// Derives a complete bounded cleanup set after a successful expiry commit.
///
/// # Errors
///
/// Returns catalog failures or fails closed when traversal exhausts a bound.
async fn derive_expired_files(
    before: &Table,
    after: &Table,
    max_items: usize,
    max_bytes: u64,
    max_candidates: usize,
) -> Result<ExpiredFileSet, ForgeError> {
    let files = expired_files_between(
        before.file_io(),
        before.metadata(),
        after.metadata(),
        CleanupTraversalLimits {
            max_items,
            max_bytes,
        },
    )
    .await
    .map_err(ForgeError::Catalog)?;
    validate_expired_files(&files, max_candidates)?;
    Ok(files)
}

/// Validates that a completed traversal remains within the deletion cap.
///
/// # Errors
///
/// Returns snapshot-expiry failure when traversal was incomplete or its exact
/// candidate set exceeds the configured deletion bound.
fn validate_expired_files(files: &ExpiredFileSet, max_candidates: usize) -> Result<(), ForgeError> {
    if files.limit_exhausted {
        return Err(ForgeError::SnapshotExpiry {
            detail: "expired-file traversal exceeded its configured bound".to_owned(),
        });
    }
    let candidate_count = files.data_files.len()
        + files.delete_files.len()
        + files.manifests.len()
        + files.manifest_lists.len()
        + files.statistics.len()
        + files.metadata_logs.len();
    if candidate_count > max_candidates {
        return Err(ForgeError::SnapshotExpiry {
            detail: "expired-file candidate set exceeded its configured bound".to_owned(),
        });
    }
    Ok(())
}

/// Derives a bounded metadata traversal ceiling from retained-history limits.
///
/// # Errors
///
/// Returns invalid configuration when the multiplication overflows.
fn cleanup_traversal_items(config: &ForgeConfig) -> Result<usize, ForgeError> {
    config
        .max_gc_candidates_per_batch
        .checked_mul(config.max_retained_snapshots_per_table)
        .ok_or_else(|| ForgeError::InvalidConfig {
            detail: "expired-file traversal item bound overflowed".to_owned(),
        })
}

/// Reconstructs exact cleanup evidence for an expiry already visible in metadata.
///
/// # Errors
///
/// Returns catalog, traversal-bound, candidate-bound, or configuration failures.
pub(super) async fn derive_recovered_files(
    table: &Table,
    base_metadata_location: &str,
    config: &ForgeConfig,
) -> Result<ExpiredFileSet, ForgeError> {
    let before = iceberg::spec::TableMetadata::read_from(table.file_io(), base_metadata_location)
        .await
        .map_err(ForgeError::Catalog)?;
    let files = expired_files_between(
        table.file_io(),
        &before,
        table.metadata(),
        CleanupTraversalLimits {
            max_items: cleanup_traversal_items(config)?,
            max_bytes: config.max_maintenance_bytes_per_tick,
        },
    )
    .await
    .map_err(ForgeError::Catalog)?;
    validate_expired_files(&files, config.max_gc_candidates_per_batch)?;
    Ok(files)
}

/// Check that every selected snapshot is still eligible under current metadata.
///
/// Recomputes the expirable set from the reloaded table and reports whether
/// the earlier selection is a subset of it, so a concurrent ref or snapshot
/// change that protects a selected id aborts the expiry instead of dropping a
/// now-referenced snapshot.
///
/// # Errors
///
/// Returns the [`ForgeError`] from summarizing the table's snapshots when its
/// metadata cannot be read into snapshot summaries and ref heads.
fn selected_ids_are_eligible(table: &Table, selected: &[i64]) -> Result<bool, ForgeError> {
    let (summaries, ref_heads) = snapshot_summaries(table)?;
    let expected = select_expirable_snapshots(
        &summaries,
        table.metadata().current_snapshot_id(),
        &ref_heads,
    )
    .into_iter()
    .collect::<HashSet<_>>();
    Ok(selected.iter().all(|id| expected.contains(id)))
}

/// Recover this task's prepared expiry operation when its outcome is knowable.
impl Forge {
    /// Reads this task's surviving claims and the operation they name.
    ///
    /// Returns `None` when the task holds no claims, meaning nothing was
    /// prepared and there is nothing to reconcile. The claim rows are returned
    /// unvalidated: only the operation lookup key is read from them here, and
    /// nothing in a row's payload — least of all its table identity — may be
    /// trusted before
    /// [`ForgeOperations::require_claim_identity`] has proven the whole set
    /// reproduces the stored preparation.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the claim index, tenant connection, or
    /// operation read fails, and [`ForgeError::Reconciliation`] when the claims
    /// name an absent operation.
    async fn claimed_expiry_operation(
        &self,
        operations: &ForgeOperations<'_>,
        key: &ForgeTableKey,
        authority: &ExpiryTaskAuthority,
    ) -> Result<Option<(Vec<ForgeSnapshotExpirationClaim>, ForgeOperationStateRow)>, ForgeError>
    {
        let claims = operations
            .claims_for_task(&self.core.operator_pool, key.tenant, authority.task)
            .await
            .map_err(ForgeError::Sql)?;
        let Some(first) = claims.first() else {
            return Ok(None);
        };
        let operation_id = first.operation_id;
        let mut conn = self
            .core
            .vala
            .tenant_conn(key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let state = operations
            .operation(&mut conn, operation_id)
            .await
            .map_err(ForgeError::Sql)?;
        conn.commit().await.map_err(ForgeError::Sql)?;
        let state = state.ok_or_else(|| ForgeError::Reconciliation {
            detail: format!("expiry claims reference missing operation {operation_id}"),
        })?;
        Ok(Some((claims, state)))
    }

    /// Settles or retains the one operation this task's claims still name.
    ///
    /// The claim index is the lookup: an attempt that crashed after preparation
    /// left exactly one operation's rows behind under its own `task_id`, so
    /// reconciliation reads that operation by primary key instead of scanning
    /// open operations and matching derived candidates. A selection already
    /// absent from Iceberg is settled `Recovered`. A selection still present is
    /// retried only after the uncertainty bound has elapsed, and only under
    /// the table's exclusive maintenance authority; while a reader holds the
    /// table the operation stays Prepared and the pass reports it pending.
    ///
    /// # Errors
    ///
    /// Returns SQL, lease, catalog, traversal, or settlement failures. Anything
    /// that cannot prove acceptance leaves the operation, task, and claims
    /// Prepared and blocks destructive maintenance for this pass.
    ///
    /// # Panics
    ///
    /// Panics only if the stored detail stops being snapshot-expiry evidence
    /// between [`expiry_selection`] validating it and the recovered branch
    /// destructuring it, which the shared borrow makes unreachable.
    async fn reconcile_expiry(
        &self,
        lease: &mut ForgeLease,
        key: &ForgeTableKey,
        binding: &TenantTableBinding,
        authority: &ExpiryTaskAuthority,
        now: DateTime<Utc>,
        stop: &CancellationToken,
    ) -> Result<ExpiryReconciliationOutcome, ForgeError> {
        let mut outcome = ExpiryReconciliationOutcome::default();
        let resource = table_resource_for_key(key);
        let operations = ForgeOperations::new(&resource, ForgeOperationFamily::SnapshotExpire)
            .map_err(ForgeError::Sql)?;
        let Some((claims, state)) = self
            .claimed_expiry_operation(&operations, key, authority)
            .await?
        else {
            return Ok(outcome);
        };
        let detail = state.prepared_detail;
        let AuditDetail::ForgeSnapshotExpire {
            selected_snapshot_ids,
            ..
        } = &detail
        else {
            return Err(ForgeError::Reconciliation {
                detail: "claimed expiry operation carries non-expiry detail".to_owned(),
            });
        };
        require_running(stop)?;
        lease.require_fence().await?;
        let table = self.load_table(&binding.table_ident()).await?;
        let claim_table = self.expiry_claim_table(key, &table).await?;
        operations
            .require_claim_identity(
                &claims,
                authority.task,
                authority.attempt,
                &claim_table,
                &detail,
            )
            .map_err(ForgeError::Sql)?;
        let all_absent = selected_snapshot_ids
            .iter()
            .all(|id| table.metadata().snapshot_by_id(*id).is_none());
        let settlement = if all_absent {
            ForgeExpirationSettlement::Recovered
        } else if now
            .signed_duration_since(state.prepared_at)
            .to_std()
            .unwrap_or_default()
            < self.core.config.uncertainty_bound
        {
            outcome.pending = 1;
            outcome.destructive_maintenance = DestructiveMaintenance::Blocked;
            return Ok(outcome);
        } else if selected_ids_are_eligible(&table, selected_snapshot_ids)? {
            ForgeExpirationSettlement::Committed
        } else {
            outcome.unresolved = 1;
            outcome.destructive_maintenance = DestructiveMaintenance::Blocked;
            return Ok(outcome);
        };
        let expired_files = match settlement {
            ForgeExpirationSettlement::Recovered => {
                let AuditDetail::ForgeSnapshotExpire {
                    base_metadata_location,
                    ..
                } = &detail
                else {
                    unreachable!("detail kind was matched above")
                };
                derive_recovered_files(&table, base_metadata_location.as_str(), &self.core.config)
                    .await?
            }
            ForgeExpirationSettlement::Committed => {
                self.retry_committed_expiry(lease, key, table, &detail, stop)
                    .await?
            }
        };
        outcome.terminal = Some(
            self.settle_expiration(
                binding,
                &expiration_authority(authority),
                claim_table,
                detail,
                &expired_files,
                settlement,
            )
            .await?,
        );
        outcome.recovered = 1;
        Ok(outcome)
    }

    /// Retries one reconciled expiration commit under exclusive table authority.
    ///
    /// A retried commit is destructive exactly like the first one, so it holds
    /// the same exclusive maintenance authority through its known outcome. The
    /// authority's connection commits only after that outcome, releasing the
    /// row before settlement takes it again.
    ///
    /// # Errors
    ///
    /// Returns SQL failures acquiring or committing the authority, and every
    /// failure [`Self::complete_expiry`] reports for the commit itself.
    async fn retry_committed_expiry(
        &self,
        lease: &mut ForgeLease,
        key: &ForgeTableKey,
        table: Table,
        detail: &AuditDetail,
        stop: &CancellationToken,
    ) -> Result<ExpiredFileSet, ForgeError> {
        let mut authority_conn = self
            .core
            .vala
            .tenant_conn(key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let exclusive = super::table_authority::TableAuthority::new(&mut authority_conn)
            .exclusive(key.tenant, &key.table_ref)
            .await?;
        let files = self
            .complete_expiry(lease, key, &exclusive, table, detail, stop)
            .await;
        drop(exclusive);
        authority_conn.commit().await.map_err(ForgeError::Sql)?;
        files
    }

    /// Counts the exact snapshots one settled expiration durably removed.
    ///
    /// Called only after committed or recovered settlement commits, and driven
    /// by the audited selection rather than a catalog re-read, so the count is
    /// exactly what the durable record says was expired.
    fn record_expired_snapshots(detail: &AuditDetail) {
        if let AuditDetail::ForgeSnapshotExpire {
            selected_snapshot_ids,
            ..
        } = detail
        {
            ForgeTelemetry::record_snapshots_expired(selected_snapshot_ids.len() as u64);
        }
    }
}

impl Forge {
    /// Resolves the durable claim-table identity one expiration binds to.
    ///
    /// The registered `table_uid` is the identity the maintenance-authority row
    /// and the claim rows are keyed by, and the Iceberg table UUID is the
    /// corroboration field that proves the second catalog read reached the same
    /// physical table. Both are read once, at preparation, and never re-derived.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] or [`ForgeError::Invariant`] when the table
    /// has no registration row or its stored UID is malformed.
    pub(super) async fn expiry_claim_table(
        &self,
        key: &ForgeTableKey,
        table: &Table,
    ) -> Result<ForgeClaimTable, ForgeError> {
        let mut conn = self
            .core
            .vala
            .tenant_conn(key.tenant)
            .await
            .map_err(ForgeError::Sql)?;
        let identity = super::table_authority::TableAuthority::new(&mut conn)
            .identity(key.tenant, &key.table_ref)
            .await?;
        conn.commit().await.map_err(ForgeError::Sql)?;
        Ok(ForgeClaimTable {
            table_uid: identity.table_uid,
            catalog_name: identity.catalog_name,
            namespace_name: identity.namespace_name,
            table_name: identity.table_name,
            table_uuid: table.metadata().uuid(),
        })
    }

    /// Opens the atomic preparation transaction that closes before Iceberg.
    ///
    /// `exclusive` is the caller's live table authority, which it keeps
    /// holding through the Iceberg commit this preparation precedes.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the fence, task identity, table
    /// identity, authority coverage, or operation phase refuses the
    /// preparation, and [`ForgeError::SnapshotExpiry`] when the detail is not
    /// canonical expiry evidence.
    async fn prepare_expiration(
        &self,
        key: &ForgeTableKey,
        authority: &ExpiryTaskAuthority,
        exclusive: &ExclusiveTableAuthority<'_, '_>,
        table: &ForgeClaimTable,
        detail: &AuditDetail,
    ) -> Result<(), ForgeError> {
        let resource = expiry_resource(detail)?;
        ForgeOperations::new(resource, ForgeOperationFamily::SnapshotExpire)
            .map_err(ForgeError::Sql)?
            .prepare_snapshot_expiration(
                &self.core.operator_pool,
                key.tenant,
                exclusive,
                &ForgeExpirationPreparation {
                    authority: &expiration_authority(authority),
                    table,
                    evidence: &prepared_expiry_evidence(),
                    operation: "forge.snapshot_expire.prepared",
                    detail,
                },
            )
            .await
            .map_err(ForgeError::Sql)?;
        Ok(())
    }

    /// Derives one proven expiration's settlement without committing it.
    ///
    /// Cleanup candidates are derived here and handed to separate cleanup
    /// through task evidence; this owner performs no delete of its own. The
    /// returned terminal is committed by [`Self::commit_expiry_terminal`], so
    /// this pass leaves operation, task, and claims Prepared.
    ///
    /// Tenant and table identity come from `binding`, and the caller projects
    /// its claimed task into `authority`, so the settlement carries exactly
    /// the terms the settling transaction verifies and nothing that would have
    /// to agree with them.
    ///
    /// # Errors
    ///
    /// Returns path-binding, evidence, object-store, or [`ForgeError::Sql`]
    /// failures. Every failure leaves operation, task, and claims Prepared for
    /// exact replay.
    async fn settle_expiration(
        &self,
        binding: &TenantTableBinding,
        authority: &ForgeExpirationAuthority,
        table: ForgeClaimTable,
        detail: AuditDetail,
        expired_files: &ExpiredFileSet,
        settlement: ForgeExpirationSettlement,
    ) -> Result<ExpiryTerminal, ForgeError> {
        let committed = self.load_table(&binding.table_ident()).await?;
        let identity = ForgeTaskTableIdentity::new(
            BIFROST_CATALOG_NAME,
            binding.table_ref.namespace.as_str(),
            binding.table_ref.name.as_str(),
        )
        .map_err(ForgeError::Sql)?;
        let retained = self.retained_definitions(&committed).await?;
        let mut evidence = self.committed_evidence(binding, &committed).await?;
        evidence.cleanup_candidates = expiry_cleanup_candidates(
            committed.metadata().location(),
            expired_files,
            &retained,
            binding,
            &self.core.warehouse,
            &identity,
        )?;
        evidence.validate(false).map_err(ForgeError::Sql)?;
        let phase = match settlement {
            ForgeExpirationSettlement::Committed => ForgeSnapshotExpirePhase::Committed,
            ForgeExpirationSettlement::Recovered => ForgeSnapshotExpirePhase::Recovered,
        };
        let terminal = terminal_expiry_detail(&detail, phase);
        Ok(ExpiryTerminal::Settle(Box::new(ExpirySettlement {
            tenant: binding.tenant,
            authority: authority.clone(),
            table,
            settlement,
            evidence,
            prepared: detail,
            terminal,
        })))
    }

    /// Commits one decided expiration terminal in its single SQL transaction.
    ///
    /// A settlement resolves the operation, deletes every claim, moves the
    /// task to `Succeeded` with its cleanup evidence, and advances planning
    /// demand; a reset deletes the claims and cancels the task. Either
    /// transition releases the task claim, so the caller commits it only once
    /// nothing renews that claim any more.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Sql`] when the authority, task, table, operation
    /// phase, or claim set no longer matches the decided selection, and
    /// [`ForgeError::SnapshotExpiry`] for non-canonical detail.
    ///
    /// # Cancellation
    ///
    /// Cancellation drops the uncommitted transaction; the operation stays
    /// Prepared with its claims intact for exact replay.
    pub(crate) async fn commit_expiry_terminal(
        &self,
        terminal: ExpiryTerminal,
    ) -> Result<(), ForgeError> {
        match terminal {
            ExpiryTerminal::Settle(settlement) => {
                let operation = match settlement.settlement {
                    ForgeExpirationSettlement::Committed => "forge.snapshot_expire.committed",
                    ForgeExpirationSettlement::Recovered => "forge.snapshot_expire.recovered",
                };
                ForgeOperations::new(
                    expiry_resource(&settlement.terminal)?,
                    ForgeOperationFamily::SnapshotExpire,
                )
                .map_err(ForgeError::Sql)?
                .settle_snapshot_expiration(
                    &self.core.operator_pool,
                    settlement.tenant,
                    &ForgeExpirationSettlementRequest {
                        authority: &settlement.authority,
                        table: &settlement.table,
                        settlement: settlement.settlement,
                        evidence: &settlement.evidence,
                        operation,
                        detail: &settlement.terminal,
                    },
                )
                .await
                .map_err(ForgeError::Sql)?;
                Self::record_expired_snapshots(&settlement.prepared);
            }
            ExpiryTerminal::Reset(reset) => {
                ForgeOperations::new(
                    expiry_resource(&reset.detail)?,
                    ForgeOperationFamily::SnapshotExpire,
                )
                .map_err(ForgeError::Sql)?
                .reset_snapshot_expiration(
                    &self.core.operator_pool,
                    reset.tenant,
                    &ForgeExpirationResetRequest {
                        authority: &reset.authority,
                        table: &reset.table,
                        detail: &reset.detail,
                    },
                )
                .await
                .map_err(ForgeError::Sql)?;
                tracing::warn!(
                    task_id = %reset.authority.task_id,
                    cause = %reset.cause,
                    "Forge released a prepared snapshot expiration without expiring anything"
                );
            }
        }
        Ok(())
    }
}

/// Decides the release of an unproven selection without committing it.
///
/// The selection never reached Iceberg, so a successor can replan it against
/// fresh reader protection once [`Forge::commit_expiry_terminal`] commits the
/// reset.
fn reset_expiration(
    key: &ForgeTableKey,
    authority: &ExpiryTaskAuthority,
    table: ForgeClaimTable,
    detail: AuditDetail,
    cause: &ForgeError,
) -> ExpiryTerminal {
    ExpiryTerminal::Reset(Box::new(ExpiryReset {
        tenant: key.tenant,
        authority: expiration_authority(authority),
        table,
        detail,
        cause: cause.to_string(),
    }))
}

/// Projects the pass's claimed task into mutation authority.
fn expiration_authority(authority: &ExpiryTaskAuthority) -> ForgeExpirationAuthority {
    ForgeExpirationAuthority {
        task_id: authority.task,
        attempt_id: authority.attempt,
        worker_id: authority.worker,
    }
}

/// The empty pre-commit evidence a prepared expiration records on its task.
fn prepared_expiry_evidence() -> ForgeTaskEvidence {
    ForgeTaskEvidence {
        version: 1,
        committed_snapshot_id: None,
        committed_metadata_location: None,
        committed_metadata_digest: None,
        cleanup_candidates: Vec::new(),
        deleted_candidate_count: 0,
        prepared_candidate_index: None,
    }
}

/// Returns the operation resource named by snapshot-expiry evidence.
///
/// # Errors
///
/// Returns [`ForgeError::SnapshotExpiry`] when `detail` is not snapshot-expiry
/// evidence and therefore names no operation resource.
fn expiry_resource(detail: &AuditDetail) -> Result<&str, ForgeError> {
    let AuditDetail::ForgeSnapshotExpire { group, .. } = detail else {
        return Err(ForgeError::SnapshotExpiry {
            detail: "snapshot-expiry transition detail has the wrong kind".to_owned(),
        });
    };
    Ok(group)
}

/// Proves the corroborating catalog read matches every pinned field.
///
/// # Errors
///
/// Returns [`ForgeError::SnapshotExpiry`] naming the first field that drifted.
/// Any error here is definite pre-call drift: no Iceberg mutation has run.
fn corroborate_expiry(
    table: &Table,
    claim_table: &ForgeClaimTable,
    detail: &AuditDetail,
) -> Result<(), ForgeError> {
    let AuditDetail::ForgeSnapshotExpire {
        base_metadata_location,
        current_snapshot_id,
        retained_ref_heads,
        selected_snapshot_ids,
        ..
    } = detail
    else {
        return Err(ForgeError::SnapshotExpiry {
            detail: "expiry audit detail has the wrong kind".to_owned(),
        });
    };
    let drift = |field: &str| ForgeError::SnapshotExpiry {
        detail: format!("prepared snapshot expiration no longer corroborates on {field}"),
    };
    if table.metadata().uuid() != claim_table.table_uuid {
        return Err(drift("table uuid"));
    }
    let location = table
        .metadata_location_result()
        .map_err(ForgeError::Catalog)?;
    if location != base_metadata_location.as_str() {
        return Err(drift("metadata location"));
    }
    if table.metadata().current_snapshot_id() != *current_snapshot_id {
        return Err(drift("current snapshot"));
    }
    let (_, mut ref_heads) = snapshot_summaries(table)?;
    ref_heads.sort_unstable();
    if &ref_heads != retained_ref_heads {
        return Err(drift("retained ref heads"));
    }
    if !selected_ids_are_eligible(table, selected_snapshot_ids)? {
        return Err(drift("selected snapshots"));
    }
    Ok(())
}

/// Copy an expiry detail while replacing its lifecycle phase.
fn terminal_expiry_detail(detail: &AuditDetail, phase: ForgeSnapshotExpirePhase) -> AuditDetail {
    match detail {
        AuditDetail::ForgeSnapshotExpire {
            operation_id,
            group,
            base_metadata_location,
            current_snapshot_id,
            retained_ref_heads,
            selected_snapshot_ids,
            ..
        } => AuditDetail::ForgeSnapshotExpire {
            operation_id: *operation_id,
            phase,
            group: group.clone(),
            base_metadata_location: base_metadata_location.clone(),
            current_snapshot_id: *current_snapshot_id,
            retained_ref_heads: retained_ref_heads.clone(),
            selected_snapshot_ids: selected_snapshot_ids.clone(),
        },
        _ => detail.clone(),
    }
}

/// Converts expired fork categories into sorted, table-bound cleanup evidence.
///
/// This is the complete handoff to separate cleanup: settlement stores these
/// exact names in task evidence and the expiration owner deletes nothing. An
/// expired metadata-log entry that a retained table version still names is
/// never a candidate.
///
/// # Errors
///
/// Returns path-binding or SQL validation failures for any unsafe candidate.
fn expiry_cleanup_candidates(
    table_location: &str,
    expired: &ExpiredFileSet,
    retained_definitions: &[String],
    binding: &TenantTableBinding,
    warehouse: &str,
    identity: &ForgeTaskTableIdentity,
) -> Result<Vec<ForgeCleanupCandidate>, ForgeError> {
    let categories = [
        (ForgeCleanupCategory::Data, &expired.data_files),
        (ForgeCleanupCategory::Data, &expired.delete_files),
        (ForgeCleanupCategory::Data, &expired.statistics),
        (ForgeCleanupCategory::Manifest, &expired.manifests),
        (ForgeCleanupCategory::Manifest, &expired.manifest_lists),
        (ForgeCleanupCategory::Metadata, &expired.metadata_logs),
    ];
    let mut candidates = categories
        .into_iter()
        .flat_map(|(category, paths)| paths.iter().map(move |path| (category, path)))
        .filter(|(_, path)| !retained_definitions.contains(*path))
        .map(|(category, path)| {
            let key =
                super::path::catalog_path_to_object_key(table_location, binding, warehouse, path)?;
            Ok(ForgeCleanupCandidate {
                category,
                table: identity.clone(),
                path: ForgeCleanupPath::new(key).map_err(ForgeError::Sql)?,
            })
        })
        .collect::<Result<Vec<_>, ForgeError>>()?;
    candidates.sort();
    candidates.dedup();
    Ok(candidates)
}

/// Return the stable audit resource URI for a Forge table.
pub(crate) fn table_resource_for_key(key: &ForgeTableKey) -> String {
    format!(
        "bifrost://{}/{}/{}",
        key.tenant, key.table_ref.namespace, key.table_ref.name
    )
}

/// Derive a stable operation ID from the table, the base metadata location the
/// selection was made against, and the sorted snapshot IDs.
fn expiry_operation_id(
    key: &ForgeTableKey,
    base_metadata_location: &StoragePath,
    selected: &[i64],
) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(table_resource_for_key(key));
    hasher.update(base_metadata_location.as_str());
    for id in selected {
        hasher.update(id.to_be_bytes());
    }
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bifrost_storage::catalog::TableRef;
    use wyrd_spec::DataTenantId;

    /// Selection skips the current snapshot and every retained reference head.
    ///
    /// Only a snapshot no live pointer names is eligible; the current head and a
    /// branch or tag head must survive expiry.
    ///
    /// # Panics
    ///
    /// Panics when the selection differs from the one unprotected snapshot.
    #[test]
    fn snapshot_selection_never_includes_current_or_retained_head() {
        let snapshots = vec![
            SnapshotSummary {
                id: 10,
                parent_id: None,
                timestamp_ms: 1,
            },
            SnapshotSummary {
                id: 20,
                parent_id: Some(10),
                timestamp_ms: 2,
            },
            SnapshotSummary {
                id: 30,
                parent_id: Some(20),
                timestamp_ms: 3,
            },
        ];
        let selected = select_expirable_snapshots(&snapshots, Some(30), &[20]);
        assert_eq!(selected, vec![10]);
    }

    /// Every replaced snapshot is eligible regardless of age or ancestry depth.
    ///
    /// # Panics
    ///
    /// Panics when any replaced snapshot is withheld from the selection.
    #[test]
    fn snapshot_selection_has_no_age_or_depth_retention() {
        let snapshots = vec![
            SnapshotSummary {
                id: 100,
                parent_id: None,
                timestamp_ms: i64::MAX - 2,
            },
            SnapshotSummary {
                id: 2,
                parent_id: Some(100),
                timestamp_ms: i64::MAX - 1,
            },
            SnapshotSummary {
                id: 50,
                parent_id: Some(2),
                timestamp_ms: i64::MAX,
            },
        ];
        let selected = select_expirable_snapshots(&snapshots, Some(50), &[]);
        assert_eq!(selected, vec![2, 100]);
    }

    /// A watermark validates by ancestry even when IDs move backward.
    ///
    /// # Panics
    ///
    /// Panics when a watermark reachable from the head is rejected because its
    /// snapshot id is larger than the head's.
    #[test]
    fn watermark_validation_uses_ancestry_not_snapshot_ids() {
        let snapshots = vec![
            SnapshotSummary {
                id: 900,
                parent_id: None,
                timestamp_ms: 10,
            },
            SnapshotSummary {
                id: 2,
                parent_id: Some(900),
                timestamp_ms: 20,
            },
        ];
        let watermarks = vec![SnapshotWatermark {
            snapshot_id: 900,
            timestamp_ms: 10,
        }];
        validate_watermarks(&snapshots, Some(2), &[], &watermarks, 2)
            .expect("valid non-monotonic watermark");
    }

    /// A persisted timestamp mismatch fails closed before expiry selection.
    #[test]
    fn watermark_timestamp_mismatch_fails_closed() {
        let snapshots = vec![SnapshotSummary {
            id: 7,
            parent_id: None,
            timestamp_ms: 20,
        }];
        let error = validate_watermarks(
            &snapshots,
            Some(7),
            &[],
            &[SnapshotWatermark {
                snapshot_id: 7,
                timestamp_ms: 19,
            }],
            1,
        )
        .expect_err("mismatched watermark must fail");
        assert!(error.to_string().contains("does not match"));
    }

    /// Stable expiry identities bind an exact base and ordered selection.
    ///
    /// # Panics
    ///
    /// Panics when the fixture path is invalid, the same selection derives two
    /// ids, or a different selection derives the same id.
    #[test]
    fn maintenance_operation_id_is_stable_for_sorted_targets() {
        let key = ForgeTableKey {
            tenant: DataTenantId::new_v7(),
            table_ref: TableRef::new(BifrostNamespace::Traces, "spans"),
        };
        let base = StoragePath::new("s3://bucket/t/metadata/00001.metadata.json".to_owned())
            .expect("test metadata location");
        let left = expiry_operation_id(&key, &base, &[3, 8]);
        let right = expiry_operation_id(&key, &base, &[3, 8]);
        assert_eq!(left, right);
        assert_ne!(left, expiry_operation_id(&key, &base, &[3]));
    }

    /// A timestamp-correct sibling cannot authorize expiry from another branch.
    #[test]
    fn detached_sibling_watermark_fails_closed() {
        let snapshots = vec![
            SnapshotSummary {
                id: 1,
                parent_id: None,
                timestamp_ms: 10,
            },
            SnapshotSummary {
                id: 2,
                parent_id: Some(1),
                timestamp_ms: 20,
            },
            SnapshotSummary {
                id: 3,
                parent_id: Some(1),
                timestamp_ms: 30,
            },
        ];
        let error = validate_watermarks(
            &snapshots,
            Some(2),
            &[],
            &[SnapshotWatermark {
                snapshot_id: 3,
                timestamp_ms: 30,
            }],
            3,
        )
        .expect_err("detached sibling must fail");
        assert!(error.to_string().contains("detached"));
    }

    /// A retained head whose parent an earlier expiration removed still validates.
    ///
    /// Iceberg does not rewrite `parent_snapshot_id` when a snapshot expires, so
    /// every table that has ever expired presents this shape. Truncating the
    /// walk there is what makes the retained ancestry describable at all; a head
    /// that is not retained is a different claim and still fails closed.
    ///
    /// # Panics
    ///
    /// Panics when a head with an expired parent is rejected, or an unretained
    /// head is accepted or refused for another reason.
    #[test]
    fn expired_parent_truncates_ancestry_and_missing_head_fails_closed() {
        let snapshots = vec![SnapshotSummary {
            id: 2,
            parent_id: Some(1),
            timestamp_ms: 20,
        }];
        validate_watermarks(&snapshots, Some(2), &[], &[], 2)
            .expect("an already-expired parent ends the retained ancestry");

        let error = validate_watermarks(&snapshots, Some(3), &[], &[], 3)
            .expect_err("an unretained head must fail");
        assert!(error.to_string().contains("missing head snapshot 3"));
    }

    /// Cyclic ancestry is rejected even when the watermark timestamp is exact.
    #[test]
    fn cycle_fails_closed() {
        let snapshots = vec![
            SnapshotSummary {
                id: 1,
                parent_id: Some(2),
                timestamp_ms: 10,
            },
            SnapshotSummary {
                id: 2,
                parent_id: Some(1),
                timestamp_ms: 20,
            },
        ];
        let error = validate_watermarks(
            &snapshots,
            Some(2),
            &[],
            &[SnapshotWatermark {
                snapshot_id: 1,
                timestamp_ms: 10,
            }],
            2,
        )
        .expect_err("cycle must fail");
        assert!(error.to_string().contains("cycle"));
    }

    /// Sentinel watermarks are reserved for tables without snapshots or references.
    #[test]
    fn sentinel_on_non_empty_table_fails_closed() {
        let snapshots = vec![SnapshotSummary {
            id: 1,
            parent_id: None,
            timestamp_ms: 10,
        }];
        let error = validate_watermarks(
            &snapshots,
            Some(1),
            &[],
            &[SnapshotWatermark {
                snapshot_id: 0,
                timestamp_ms: 0,
            }],
            1,
        )
        .expect_err("sentinel must fail for a non-empty table");
        assert!(error.to_string().contains("sentinel"));
    }

    /// Traversal stops at the configured retained-history ceiling.
    ///
    /// # Panics
    ///
    /// Panics when ancestry deeper than the bound validates or fails for another
    /// reason.
    #[test]
    fn ancestry_traversal_overflow_fails_closed() {
        let snapshots = vec![
            SnapshotSummary {
                id: 1,
                parent_id: None,
                timestamp_ms: 10,
            },
            SnapshotSummary {
                id: 2,
                parent_id: Some(1),
                timestamp_ms: 20,
            },
        ];
        let error = validate_watermarks(&snapshots, Some(2), &[], &[], 1)
            .expect_err("ancestry beyond the bound must fail");
        assert!(error.to_string().contains("traversal bound"));
    }

    /// An expired metadata-log entry that a retained table version names
    /// stays out of cleanup, while an unrooted one is still handed over.
    ///
    /// # Panics
    ///
    /// Panics when the rooted definition becomes a candidate or the unrooted
    /// entry does not.
    #[test]
    fn retained_definitions_are_never_expiry_candidates() {
        let binding = TenantTableBinding::resolve((
            DataTenantId::new_v7(),
            TableRef::new(
                bifrost_storage::namespaces::BifrostNamespace::Traces,
                "spans",
            ),
        ))
        .expect("test binding resolves");
        let location = format!("s3://tables/{}", binding.object_prefix);
        let rooted = format!("{location}/metadata/00000-a.metadata.json");
        let unrooted = format!("{location}/metadata/00001-b.metadata.json");
        let expired = ExpiredFileSet {
            metadata_logs: [rooted.clone(), unrooted].into_iter().collect(),
            ..ExpiredFileSet::default()
        };
        let identity = ForgeTaskTableIdentity::new(
            BIFROST_CATALOG_NAME,
            binding.table_ref.namespace.as_str(),
            binding.table_ref.name.as_str(),
        )
        .expect("table identity");

        let candidates = expiry_cleanup_candidates(
            &location,
            &expired,
            &[rooted],
            &binding,
            "s3://tables",
            &identity,
        )
        .expect("candidates");

        let paths: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [format!(
                "{}/metadata/00001-b.metadata.json",
                binding.object_prefix
            )]
        );
    }
}
