//! The elected leader's partition-expiry pass.
//!
//! Each maintenance pass reads, in one operator statement, every active table
//! with a stored tenant rule, a tenant default retention, or a declared horizon
//! that applies without either,
//! including the system owner's private platform diagnostics binding.
//! For each, the table's declaration resolves the horizons that bound it and
//! `PostgreSQL` derives the cutoff from `statement_timestamp()`, so a skewed
//! process clock never moves it. The live snapshot's manifest list is pruned by its partition summaries before
//! any manifest is opened: a manifest whose earliest time partition ends after
//! the cutoff cannot hold an expired file. The surviving manifests name the
//! whole UTC time partitions that ended at or before the cutoff, and one
//! recorded attempt removes exactly those data files in a metadata-only
//! `overwrite` commit. Snapshot expiry and expired-file cleanup then reclaim
//! the objects through their existing protected path.
//!
//! The pass runs on the leader's maintenance timer only. It adds no work to
//! ingest, Scribe admission or group commit, or query, and waits on none of
//! them.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use iceberg::spec::{DataContentType, DataFile, ManifestContentType, ManifestFile, PartitionSpec};
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_sql::queries::forge_catalog_operator::{
    ExpirationCandidate, expiration_cutoff_for_operator, list_expiration_candidates_for_operator,
};
use vala_sql::queries::table_expiration;
use vala_sql::row_types::forge_tasks::{
    FORGE_TASK_PAYLOAD_VERSION, ForgeTaskEstimates, ForgeTaskPlan, ForgeTaskStrategy,
    ForgeTaskTableIdentity, NewForgeTask,
};
use wyrd_spec::vala::expiration::TenantRetention;

use super::error::ForgeError;
use super::leader::{ForgeSchedule, ForgeTableKey};
use super::lease::ForgeLease;
use super::planner::plan_hash;
use super::scribe_promotion::PROMOTION_BRANCH;
use super::{Forge, ForgeWorker};
use bifrost_storage::catalog::layout::TimePartition;
use bifrost_storage::catalog::{BIFROST_CATALOG_NAME, TableRef, TenantTableBinding};
use bifrost_storage::tables::{
    ExpirationDeclaration, PLATFORM_DIAGNOSTICS, PLATFORM_DIAGNOSTICS_EXPIRATION,
    QueryProfilesTable, expirable_builtins, table_expiration,
};

/// The `kind` parameter of a partition-expiry task plan.
pub(super) const PARTITION_EXPIRY_PARAMETER_KIND: &str = "partition_expiry";

/// The plan parameter carrying the planned cutoff, in UTC epoch milliseconds.
pub(super) const PARTITION_EXPIRY_CUTOFF_PARAMETER: &str = "cutoff_ms";

impl Forge {
    /// The expiration declaration Forge enforces for `tenant`'s binding of
    /// `table`.
    ///
    /// Every table answers its own declaration, except query history, whose
    /// deployment-owned horizon is the configured
    /// [`super::ForgeConfig::query_profile_horizon`], and the system owner's
    /// [`PLATFORM_DIAGNOSTICS`] binding, which answers
    /// [`PLATFORM_DIAGNOSTICS_EXPIRATION`] while every tenant's own spans keep
    /// their table's declaration.
    fn declaration(
        &self,
        tenant: wyrd_spec::DataTenantId,
        table: &TableRef,
    ) -> ExpirationDeclaration {
        if QueryProfilesTable::is(table) {
            ExpirationDeclaration::Deployment {
                horizon: self.core.config.query_profile_horizon,
            }
        } else if tenant == wyrd_spec::DataTenantId::SYSTEM_OWNER
            && (table.namespace, table.name.as_str()) == PLATFORM_DIAGNOSTICS
        {
            PLATFORM_DIAGNOSTICS_EXPIRATION
        } else {
            table_expiration(table.namespace, &table.name)
        }
    }

    /// Runs one partition-expiry pass over every table with an effective horizon.
    ///
    /// Discovery is durable: tables come from `vala.bifrost_tables` and
    /// `vala.table_expiration_policies`, not from the leader's volatile
    /// maintenance sets, so a new leader or a table that has been quiet since
    /// the last commit is still revisited. Every discovered table with a
    /// horizon joins this term's maintenance sets, whether or not it has
    /// expired files now, so snapshot expiry and cleanup keep reclaiming what
    /// an earlier term's removal replaced after a leader change. Per-table
    /// failures are logged and the pass continues; the next pass retries them.
    ///
    /// # Errors
    ///
    /// Returns the discovery-read failures that stop the whole pass.
    pub(super) async fn expire_partitions(
        &self,
        schedule: &ForgeSchedule,
        executor: &ForgeWorker,
        stop: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let declared = expirable_builtins()
            .filter(|(_, _, declaration)| !declaration.bounds(TenantRetention::default()).retains())
            .map(|(namespace, name, _)| format!("{}.{name}", namespace.as_str()))
            // ponytail: listing the diagnostics name returns every tenant's
            // spans binding; all but the system owner's resolve no horizon and
            // are skipped before any read. Filter by owner in the candidate
            // query if tenant counts make that list costly.
            .chain([TableRef::new(PLATFORM_DIAGNOSTICS.0, PLATFORM_DIAGNOSTICS.1).fqn()])
            .collect::<Vec<_>>();
        let candidates =
            list_expiration_candidates_for_operator(&self.core.operator_pool, &declared)
                .await
                .map_err(ForgeError::Sql)?;
        tracing::info!(
            candidate_tables = candidates.len(),
            "Forge partition expiry pass started"
        );
        for candidate in &candidates {
            if stop.is_cancelled() {
                return Ok(());
            }
            if let Err(error) = self
                .expire_table_partitions(schedule, executor, candidate, stop)
                .await
            {
                tracing::error!(error = %error, table = %candidate.fqn, "Forge partition expiry failed");
            }
        }
        Ok(())
    }

    /// Plans one table's expired files and removes them as a recorded attempt.
    ///
    /// The table joins this term's maintenance sets before any selection, so
    /// a quiet table whose files an earlier term removed is still reclaimed.
    ///
    /// # Errors
    ///
    /// Returns identity, cutoff-read, catalog, manifest, plan and attempt
    /// errors.
    async fn expire_table_partitions(
        &self,
        schedule: &ForgeSchedule,
        executor: &ForgeWorker,
        candidate: &ExpirationCandidate,
        stop: &CancellationToken,
    ) -> Result<(), ForgeError> {
        let table_ref =
            TableRef::parse_fqn(&candidate.fqn).ok_or_else(|| ForgeError::Invariant {
                detail: "registered table name is not a Bifrost table reference".to_owned(),
            })?;
        let bounds = self
            .declaration(candidate.data_tenant_id, &table_ref)
            .bounds(candidate.stored);
        if bounds.retains() {
            return Ok(());
        }
        let Some(cutoff) = expiration_cutoff_for_operator(&self.core.operator_pool, &bounds)
            .await
            .map_err(ForgeError::Sql)?
        else {
            return Ok(());
        };
        let key = ForgeTableKey {
            tenant: candidate.data_tenant_id,
            table: ForgeTaskTableIdentity::new(
                BIFROST_CATALOG_NAME,
                table_ref.namespace.as_str(),
                table_ref.name.as_str(),
            )
            .map_err(ForgeError::Sql)?,
        };
        let (_, table, settings) = self.load_member(&key).await?;
        schedule.refresh_membership(&key, &settings);
        let Some((base_snapshot_id, files)) = expired_files(&table, cutoff, None).await? else {
            return Ok(());
        };
        if files.is_empty() {
            return Ok(());
        }
        let task = partition_expiry_task(&key, base_snapshot_id, &files, cutoff)?;
        executor
            .execute_accepted(Uuid::now_v7(), &task, stop)
            .await?;
        Ok(())
    }

    /// Removes one claimed plan's still-expired files from the live snapshot.
    ///
    /// The table is reloaded under the attempt's claim, and the tenant's
    /// current policy and the table's declaration are read again, so a policy
    /// cleared or lengthened after planning narrows or cancels the removal:
    /// the cutoff applied is the earlier of the planned one and the one
    /// `PostgreSQL` derives now, and a table with no horizon now commits
    /// nothing. Only plan inputs still live in the head and still wholly
    /// before that cutoff are removed, in one `overwrite` commit that adds no
    /// file. Returns the number of files removed.
    ///
    /// The commit is fenced like every Forge catalog write: `lease` is renewed
    /// before the transaction is built and confirmed again with a full commit
    /// window immediately before the single submission, so an attempt that
    /// lost its claim while preparing submits nothing. A retry is safe because
    /// it selects again only the inputs still live.
    ///
    /// # Errors
    ///
    /// Returns policy and cutoff reads, catalog load, manifest and action
    /// errors; [`ForgeError::FenceLost`] when the claim is not confirmed
    /// before submission; [`ForgeError::Shutdown`] when `stop` is cancelled
    /// first; and [`ForgeError::Reconciliation`] when the submission times
    /// out or is cancelled with unknown acceptance.
    ///
    /// # Cancellation
    ///
    /// Cancellation is raced against the in-flight catalog commit and is
    /// never treated as proof that the commit was rejected.
    pub(super) async fn commit_partition_expiry(
        &self,
        binding: &TenantTableBinding,
        inputs: &[String],
        planned_cutoff: DateTime<Utc>,
        lease: &mut ForgeLease,
        stop: &CancellationToken,
    ) -> Result<usize, ForgeError> {
        let current_cutoff = {
            let mut conn = self
                .core
                .vala
                .tenant_conn(binding.tenant)
                .await
                .map_err(ForgeError::Sql)?;
            let stored = table_expiration::stored_retention(&mut conn, &binding.table_ref.fqn())
                .await
                .map_err(ForgeError::Sql)?;
            let bounds = self
                .declaration(binding.tenant, &binding.table_ref)
                .bounds(stored);
            table_expiration::cutoff(&mut conn, &bounds)
                .await
                .map_err(ForgeError::Sql)?
        };
        let Some(current_cutoff) = current_cutoff else {
            return Ok(0);
        };
        let cutoff = planned_cutoff.min(current_cutoff);
        let table = self.load_table(&binding.table_ident()).await?;
        let inputs = inputs.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let Some((_, files)) = expired_files(&table, cutoff, Some(&inputs)).await? else {
            return Ok(0);
        };
        if files.is_empty() {
            return Ok(0);
        }
        let removed = files.len();
        if !lease.renew().await? || !lease.commit_window_fits(self.core.config.commit_window()) {
            return Err(lease.fence_lost());
        }
        let transaction = Transaction::new(&table);
        let transaction = transaction
            .overwrite_files()
            .delete_files(files)
            .set_target_branch(PROMOTION_BRANCH.to_owned())
            .set_check_file_existence(true)
            .set_enable_delete_filter_manager(false)
            .apply(transaction)
            .map_err(ForgeError::Catalog)?;
        #[cfg(feature = "test-support")]
        if self
            .core
            .expiry_controls
            .pause_partition_expiry_submission(stop)
            .await
        {
            return Err(ForgeError::Shutdown);
        }
        lease.require_fence().await?;
        if !lease.commit_window_fits(self.core.config.commit_window()) {
            return Err(lease.fence_lost());
        }
        if stop.is_cancelled() {
            return Err(ForgeError::Shutdown);
        }
        let commit = transaction.commit_once(self.core.catalog.as_ref());
        tokio::pin!(commit);
        tokio::select! {
            response = tokio::time::timeout(
                self.core.config.iceberg_total_retry_timeout,
                &mut commit,
            ) => match response {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Err(ForgeError::Catalog(error)),
                Err(_) => return Err(ForgeError::Reconciliation {
                    detail: "partition expiry commit timed out with unknown acceptance".to_owned(),
                }),
            },
            () = stop.cancelled() => return Err(ForgeError::Reconciliation {
                detail: "partition expiry commit was cancelled with unknown acceptance".to_owned(),
            }),
        }
        #[cfg(feature = "test-support")]
        if self
            .core
            .expiry_controls
            .pause_partition_expiry_accepted(stop)
            .await
        {
            return Err(ForgeError::Reconciliation {
                detail: "partition expiry commit was accepted before cancellation".to_owned(),
            });
        }
        Ok(removed)
    }
}

/// Reads the live data files of `table`'s promotion head whose whole time
/// partition ended at or before `cutoff`, restricted to `only` when given.
///
/// Manifests are pruned by their partition summaries before any is opened,
/// so a table whose partitions are all newer opens none. Returns the head
/// snapshot id with the files, or `None` when the table has no head.
///
/// # Errors
///
/// Returns manifest-list and manifest read errors.
async fn expired_files(
    table: &Table,
    cutoff: DateTime<Utc>,
    only: Option<&BTreeSet<&str>>,
) -> Result<Option<(i64, Vec<DataFile>)>, ForgeError> {
    let metadata = table.metadata();
    let Some(snapshot) = metadata.snapshot_for_ref(PROMOTION_BRANCH) else {
        return Ok(None);
    };
    let manifests = table
        .manifest_list_reader(snapshot)
        .load()
        .await
        .map_err(ForgeError::Catalog)?;
    let mut files = Vec::new();
    for manifest_file in manifests.entries().iter().filter(|manifest| {
        manifest_may_expire(
            metadata
                .partition_spec_by_id(manifest.partition_spec_id)
                .map(AsRef::as_ref),
            manifest,
            cutoff,
        )
    }) {
        let manifest = manifest_file
            .load_manifest(table.file_io())
            .await
            .map_err(ForgeError::Catalog)?;
        for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
            let file = entry.data_file();
            let expired = file.content_type() == DataContentType::Data
                && only.is_none_or(|only| only.contains(file.file_path()))
                && metadata
                    .partition_spec_by_id(file.partition_spec_id())
                    .and_then(|spec| TimePartition::of_iceberg_partition(spec, file.partition()))
                    .is_some_and(|partition| partition.end_utc() <= cutoff);
            if expired {
                files.push(file.clone());
            }
        }
    }
    Ok(Some((snapshot.snapshot_id(), files)))
}

/// Reports whether one manifest-list entry may hold a data file whose time
/// partition ended at or before `cutoff`, without opening the manifest.
///
/// Only data manifests can. The manifest's earliest time partition is read
/// from its partition summary under its own `spec`; when that partition ends
/// after the cutoff, every partition the manifest holds does too. A manifest
/// whose spec or summary does not say is opened, so pruning never hides an
/// expired file. The lower bound, not the upper, decides: a manifest that
/// mixes old and new partitions must still be opened.
fn manifest_may_expire(
    spec: Option<&PartitionSpec>,
    manifest: &ManifestFile,
    cutoff: DateTime<Utc>,
) -> bool {
    manifest.content == ManifestContentType::Data
        && spec
            .zip(manifest.partitions.as_deref())
            .and_then(|(spec, summaries)| TimePartition::lower_bound_of_manifest(spec, summaries))
            .is_none_or(|earliest| earliest.end_utc() <= cutoff)
}

/// Builds the partition-expiry attempt for one table's selected files.
///
/// The sorted file paths are the plan's exact inputs and the planned cutoff
/// its only other parameter, so a recorded plan names what it may remove.
///
/// # Errors
///
/// Returns [`ForgeError::Invariant`] when the selection exceeds `u32` files or
/// the plan cannot be hashed.
fn partition_expiry_task(
    key: &ForgeTableKey,
    base_snapshot_id: i64,
    files: &[DataFile],
    cutoff: DateTime<Utc>,
) -> Result<NewForgeTask, ForgeError> {
    let count = u32::try_from(files.len()).map_err(|_| ForgeError::Invariant {
        detail: "partition expiry selection exceeds u32 files".to_owned(),
    })?;
    let bytes = files.iter().map(DataFile::file_size_in_bytes).sum::<u64>();
    let plan = ForgeTaskPlan {
        version: FORGE_TASK_PAYLOAD_VERSION,
        inputs: files
            .iter()
            .map(|file| file.file_path().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        parameters: serde_json::json!({
            "kind": PARTITION_EXPIRY_PARAMETER_KIND,
            PARTITION_EXPIRY_CUTOFF_PARAMETER: cutoff.timestamp_millis(),
        }),
    };
    let plan_hash = plan_hash(&plan)?;
    Ok(NewForgeTask {
        data_tenant_id: key.tenant,
        table_ref: key.table.clone(),
        strategy: ForgeTaskStrategy::PartitionExpiry,
        base_snapshot_id,
        plan,
        plan_hash,
        estimates: ForgeTaskEstimates {
            files: count,
            bytes: bytes.max(1),
        },
        ready_at: None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{DateTime, Utc};
    use iceberg::spec::{
        FieldSummary, ManifestContentType, ManifestFile, NestedField, PartitionSpec, PrimitiveType,
        Schema, Transform, Type,
    };

    use super::manifest_may_expire;

    /// A daily spec over a single `event_time` column.
    fn daily_spec() -> PartitionSpec {
        let schema = Schema::builder()
            .with_fields(vec![Arc::new(NestedField::required(
                1,
                "event_time",
                Type::Primitive(PrimitiveType::Timestamptz),
            ))])
            .build()
            .expect("schema");
        PartitionSpec::builder(schema)
            .with_spec_id(0)
            .add_partition_field("event_time", "event_time_day", Transform::Day)
            .expect("day field")
            .build()
            .expect("spec")
    }

    /// A data manifest whose day partitions span `lower..=upper` days since
    /// the epoch, or carries no summary when `days` is `None`.
    fn manifest(days: Option<(i32, i32)>) -> ManifestFile {
        let bound = |day: i32| Some(day.to_le_bytes().to_vec().into());
        ManifestFile {
            manifest_path: "m.avro".to_owned(),
            manifest_length: 1,
            partition_spec_id: 0,
            content: ManifestContentType::Data,
            sequence_number: 1,
            min_sequence_number: 1,
            added_snapshot_id: 1,
            added_files_count: Some(1),
            existing_files_count: Some(0),
            deleted_files_count: Some(0),
            added_rows_count: Some(1),
            existing_rows_count: Some(0),
            deleted_rows_count: Some(0),
            partitions: days.map(|(lower, upper)| {
                vec![FieldSummary {
                    contains_null: false,
                    contains_nan: None,
                    lower_bound: bound(lower),
                    upper_bound: bound(upper),
                }]
            }),
            key_metadata: None,
            first_row_id: None,
        }
    }

    /// Midnight UTC at the start of `day` days since the epoch.
    fn midnight(day: i32) -> DateTime<Utc> {
        DateTime::from_timestamp(i64::from(day) * 86_400, 0).expect("midnight")
    }

    /// A pass over a table whose partitions are all newer than the cutoff
    /// opens zero manifests; a manifest whose earliest day ended by the
    /// cutoff is opened even when it also holds newer days; a manifest that
    /// does not summarize its partitions is opened; a delete manifest is not.
    ///
    /// # Panics
    ///
    /// Panics when the prune keeps an all-new manifest or drops one that may
    /// hold an expired file.
    #[test]
    fn manifest_prune_opens_only_manifests_that_may_hold_expired_days() {
        let spec = daily_spec();
        let cutoff = midnight(100) + chrono::TimeDelta::hours(6);
        let all_new = [manifest(Some((100, 100))), manifest(Some((100, 140)))];
        assert_eq!(
            all_new
                .iter()
                .filter(|m| manifest_may_expire(Some(&spec), m, cutoff))
                .count(),
            0,
            "no manifest of an all-new table is opened"
        );
        assert!(manifest_may_expire(
            Some(&spec),
            &manifest(Some((99, 99))),
            cutoff
        ));
        assert!(
            manifest_may_expire(Some(&spec), &manifest(Some((90, 140))), cutoff),
            "a mixed manifest is opened on its lower bound"
        );
        assert!(manifest_may_expire(Some(&spec), &manifest(None), cutoff));
        assert!(manifest_may_expire(
            None,
            &manifest(Some((100, 100))),
            cutoff
        ));
        let mut deletes = manifest(Some((10, 10)));
        deletes.content = ManifestContentType::Deletes;
        assert!(!manifest_may_expire(Some(&spec), &deletes, cutoff));
    }
}
