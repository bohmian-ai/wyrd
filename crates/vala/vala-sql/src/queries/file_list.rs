//! Tenant-scoped reads of the sealed `vala.file_list` manifest.

use std::collections::BTreeSet;

use uuid::Uuid;
use wyrd_sql::TenantConn;

use crate::SqlError;
use crate::row_types::file_list::HotFileRow;

/// Owner for ordered hot-file manifest reads.
pub struct HotFileCatalog {
    /// Logical namespace whose sealed files this reader projects.
    namespace: String,
    /// Logical table name whose sealed files this reader projects.
    table_name: String,
}

/// Cut-aware scan membership for one table.
pub struct HotFileCut {
    /// Rows that remain unresolved and must be scanned as hot Parquet.
    pub hot_files: Vec<HotFileRow>,
    /// Uncommitted rows already represented by the pinned snapshot's paths or
    /// Forge operation, and therefore left out of `hot_files`.
    pub represented: usize,
    /// Whether a legacy prepared row lacked safe publication evidence.
    pub ambiguous_publication: bool,
}

/// One hot object that is eligible for unchanged Iceberg promotion.
///
/// The projection is deliberately narrow: promotion appends the writer's own
/// `DataFile` unchanged, so it needs the durable identity, the canonical object
/// path, the checksum it revalidates against, and the writer's promotion
/// evidence — and nothing that would tempt a promoter to re-derive geometry.
/// The durable partition columns ride along so the promoter can refuse
/// evidence whose partition tuple contradicts the row's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotableHotFileRow {
    /// Durable file-list identity carried into the promoted-file-set digest.
    pub id: Uuid,
    /// Canonical object-store path of the already-published hot object.
    pub file_path: String,
    /// Lowercase object checksum the promoter revalidates before appending.
    pub file_checksum: String,
    /// Encoded object size, carried so planning can report promoted volume.
    pub file_size: i64,
    /// The writer's `ScribePublishedHotFileV1` evidence for this exact object.
    pub promotion_record: serde_json::Value,
    /// Durable partition granularity token: `hour` or `day`.
    pub partition_granularity: String,
    /// Durable exact UTC start boundary of the partition.
    pub partition_start: chrono::DateTime<chrono::Utc>,
    /// Durable canonical encoding of the spec id and dimension values.
    pub partition_dimensions: Vec<u8>,
}

/// Durable settlement state of one exact planned hot object.
///
/// Returned only by [`HotFileCatalog::planned_settlement`], whose caller asks
/// about identities it planned rather than about the current promotable set.
/// `committed_snapshot_id` and `forge_publication_operation_id` are the two
/// halves of the catalog-to-SQL settlement window: both present means the
/// group provably landed in that snapshot under that operation.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PlannedHotFileRow {
    /// Durable file-list identity this state describes.
    pub id: Uuid,
    /// Canonical object-store path of the planned hot object.
    pub file_path: String,
    /// Snapshot that settled this row, when a promotion already committed it.
    pub committed_snapshot_id: Option<i64>,
    /// Forge publication operation that settled this row, when one did.
    pub forge_publication_operation_id: Option<Uuid>,
    /// Whether the row has left the hot scan set.
    pub compacted: bool,
}

/// Classifies one row against the pinned publication cut.
fn is_unresolved_hot(
    row: &HotFileRow,
    pinned_paths: &BTreeSet<String>,
    pinned_operation: Option<Uuid>,
) -> (bool, bool) {
    let represented_by_path = pinned_paths.contains(&row.file_path);
    let represented_by_operation = row.compacted
        && pinned_operation.is_some()
        && row.forge_publication_operation_id == pinned_operation;
    let ambiguous = row.compacted
        && row.committed_snapshot_id.is_none()
        && row.forge_publication_operation_id.is_none()
        && !represented_by_path;
    (
        row.committed_snapshot_id.is_none() && !represented_by_path && !represented_by_operation,
        ambiguous,
    )
}

impl HotFileCut {
    /// Subtracts one pinned snapshot from a table's unresolved hot candidates.
    ///
    /// `rows` are the acquisition's candidates — every `file_list` row with no
    /// committed snapshot, in durable file-list order. A candidate stays hot
    /// unless the pinned snapshot already contains its path or, for a
    /// compacted row, records its Forge publication operation. Compacted
    /// transition rows stay candidates because their operation may be newer
    /// than the independently pinned snapshot. A compacted row with neither
    /// settlement fact nor a represented path is ambiguous publication.
    #[must_use]
    pub fn reconcile(
        rows: Vec<HotFileRow>,
        pinned_paths: &BTreeSet<String>,
        pinned_operation: Option<Uuid>,
    ) -> Self {
        let read = rows.len();
        let mut hot_files = Vec::new();
        let mut ambiguous_publication = false;
        for row in rows {
            let (unresolved, ambiguous) = is_unresolved_hot(&row, pinned_paths, pinned_operation);
            ambiguous_publication |= ambiguous;
            if unresolved {
                hot_files.push(row);
            }
        }
        Self {
            represented: read - hot_files.len(),
            hot_files,
            ambiguous_publication,
        }
    }
}

impl HotFileCatalog {
    /// Creates a manifest reader for one logical table identity.
    #[must_use]
    pub fn new(namespace: &str, table_name: &str) -> Self {
        Self {
            namespace: namespace.to_owned(),
            table_name: table_name.to_owned(),
        }
    }

    /// Reads the exact hot rows this table owes an unchanged Iceberg promotion.
    ///
    /// Eligibility is the never-published state: not yet compacted, no
    /// committed snapshot, and no Forge publication operation. Ordering is the
    /// durable production order (`created_at`, then the writer's file ordinal,
    /// then identity), so two schedulers observing the same manifest derive the
    /// same ordered group and therefore the same promoted-file-set digest.
    ///
    /// The read fails closed rather than dropping a row: a hot object with no
    /// durable checksum cannot be revalidated before it is appended unchanged,
    /// so its presence invalidates the whole group instead of silently
    /// shrinking it.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::Query`] when the RLS-bound read fails and
    /// [`SqlError::InvariantViolation`] when an eligible row carries no
    /// durable object checksum.
    pub async fn list_promotable(
        &self,
        conn: &mut TenantConn<'_>,
    ) -> Result<Vec<PromotableHotFileRow>, SqlError> {
        type Row = (
            Uuid,
            String,
            Option<String>,
            i64,
            serde_json::Value,
            String,
            chrono::DateTime<chrono::Utc>,
            Vec<u8>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            r"
            SELECT id, file_path, file_checksum, file_size, promotion_record,
                   partition_granularity, partition_start, partition_dimensions
              FROM vala.file_list
             WHERE data_tenant_id = wyrd.current_tenant()
               AND namespace = $1
               AND table_name = $2
               AND NOT compacted
               AND committed_snapshot_id IS NULL
               AND forge_publication_operation_id IS NULL
             ORDER BY created_at, file_ordinal, id
            ",
        )
        .bind(&self.namespace)
        .bind(&self.table_name)
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
        rows.into_iter()
            .map(
                |(
                    id,
                    file_path,
                    file_checksum,
                    file_size,
                    promotion_record,
                    partition_granularity,
                    partition_start,
                    partition_dimensions,
                )| {
                    let file_checksum =
                        file_checksum.ok_or_else(|| SqlError::InvariantViolation {
                            detail: format!(
                                "promotable hot object {file_path} carries no durable checksum"
                            ),
                        })?;
                    Ok(PromotableHotFileRow {
                        id,
                        file_path,
                        file_checksum,
                        file_size,
                        promotion_record,
                        partition_granularity,
                        partition_start,
                        partition_dimensions,
                    })
                },
            )
            .collect()
    }

    /// Reads the durable settlement state of an exact set of planned hot rows.
    ///
    /// Promotion planning records the precise `file_list` identities one task
    /// will promote. Between planning and execution another task can commit the
    /// same group, which settles those rows and removes them from the
    /// promotable projection. A worker therefore needs the state of *its own*
    /// planned identities rather than whatever is promotable now: a row that is
    /// settled is evidence the group already landed, while a row that vanished
    /// without settlement is evidence of loss. Rows absent from the result no
    /// longer exist and are the caller's signal for the latter.
    ///
    /// The projection is intentionally the settlement triple plus identity; it
    /// carries no evidence a caller could mistake for a promotable group.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::Query`] when the RLS-bound read fails.
    pub async fn planned_settlement(
        &self,
        conn: &mut TenantConn<'_>,
        file_ids: &[Uuid],
    ) -> Result<Vec<PlannedHotFileRow>, SqlError> {
        // raw-query grep allowlist: this tenant-scoped file-list read post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote it to a macro. It remains bound to `TenantConn` and `wyrd.current_tenant()` and introduces no tenant-boundary exception.
        sqlx::query_as::<_, PlannedHotFileRow>(
            r"
            SELECT id, file_path, committed_snapshot_id, forge_publication_operation_id, compacted
              FROM vala.file_list
             WHERE data_tenant_id = wyrd.current_tenant()
               AND namespace = $1
               AND table_name = $2
               AND id = ANY($3)
             ORDER BY created_at, file_ordinal, id
            ",
        )
        .bind(&self.namespace)
        .bind(&self.table_name)
        .bind(file_ids)
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)
    }

    /// Records that one committed promotion snapshot now represents these rows.
    ///
    /// The update is the SQL half of the catalog-to-SQL window: Oracle stops
    /// scanning a row as hot only once it carries both the committed snapshot
    /// and the Forge publication operation that placed it there. Replaying the
    /// same settlement matches the already-settled rows and reports the same
    /// count, so a takeover that repeats a settled promotion neither
    /// double-writes nor reports a gap. Rows already settled by a *different*
    /// operation are not matched and are therefore excluded from the count.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::Query`] when the RLS-bound update fails and
    /// [`SqlError::InvariantViolation`] when the affected-row count exceeds the
    /// durable identifier domain.
    pub async fn settle_promoted(
        &self,
        conn: &mut TenantConn<'_>,
        file_ids: &[Uuid],
        committed_snapshot_id: i64,
        operation_id: Uuid,
    ) -> Result<u64, SqlError> {
        let (affected, newly_settled): (i64, Option<bool>) = sqlx::query_as(
            r"
            WITH prior AS (
                SELECT id, (committed_snapshot_id IS NULL) AS was_unsettled
                  FROM vala.file_list
                 WHERE data_tenant_id = wyrd.current_tenant()
                   AND namespace = $1
                   AND table_name = $2
                   AND id = ANY($3)
                   AND (
                         (committed_snapshot_id IS NULL AND forge_publication_operation_id IS NULL)
                      OR (committed_snapshot_id = $4 AND forge_publication_operation_id = $5)
                   )
                   FOR UPDATE
            ),
            updated AS (
                UPDATE vala.file_list f
                   SET compacted = true,
                       committed_snapshot_id = $4,
                       forge_publication_operation_id = $5
                  FROM prior
                 WHERE f.id = prior.id
                   AND f.data_tenant_id = wyrd.current_tenant()
                 RETURNING prior.was_unsettled
            )
            SELECT count(*)::bigint, bool_or(was_unsettled)
              FROM updated
            ",
        )
        .bind(&self.namespace)
        .bind(&self.table_name)
        .bind(file_ids)
        .bind(committed_snapshot_id)
        .bind(operation_id)
        .fetch_one(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
        if newly_settled == Some(true) {
            sqlx::query(
                "UPDATE vala.bifrost_tables SET updated_at = statement_timestamp()
                  WHERE data_tenant_id = wyrd.current_tenant() AND fqn = $1 || '.' || $2",
            )
            .bind(&self.namespace)
            .bind(&self.table_name)
            .execute(&mut **conn.transaction())
            .await
            .map_err(SqlError::from)?;
        }
        u64::try_from(affected).map_err(|_| SqlError::InvariantViolation {
            detail: format!("negative settled row count: {affected}"),
        })
    }
}

// Additional Forge lifecycle reads share the same tenant-bound connection.

// raw-query grep allowlist: this tenant-scoped file-list query post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote it to a macro. It remains bound to `TenantConn` and `wyrd.current_tenant()` and introduces no tenant-boundary exception.

/// Lists file paths whose staging lifecycle is not terminal for one physical table.
///
/// The optional `path` narrows the same nonterminal predicate for focused
/// reference proofs; it never broadens tenant or table scope.
///
/// # Errors
///
/// Returns [`SqlError::Query`] when `PostgreSQL` cannot execute the tenant-scoped
/// read.
pub async fn list_nonterminal_file_paths(
    conn: &mut TenantConn<'_>,
    namespace: &str,
    table_name: &str,
    path: Option<&str>,
) -> Result<Vec<String>, SqlError> {
    sqlx::query_scalar(
        r"
        SELECT file_path
          FROM vala.file_list
         WHERE data_tenant_id = wyrd.current_tenant()
           AND namespace = $1
           AND table_name = $2
           AND (NOT compacted OR committed_snapshot_id IS NULL)
           AND ($3::text IS NULL OR file_path = $3)
         ORDER BY file_path
        ",
    )
    .bind(namespace)
    .bind(table_name)
    .bind(path)
    .fetch_all(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Lists exact path/size inputs awaiting Forge planning for one demanded table.
///
/// The table-scoped read is not roster discovery: callers already hold one
/// durable planning demand and use this result only to construct its exact plan.
///
/// # Errors
/// Returns SQL errors or an invariant violation for a negative persisted size.
pub async fn list_nonterminal_files(
    conn: &mut TenantConn<'_>,
    namespace: &str,
    table_name: &str,
) -> Result<Vec<(String, u64)>, SqlError> {
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT file_path,file_size FROM vala.file_list WHERE data_tenant_id=wyrd.current_tenant() AND namespace=$1 AND table_name=$2 AND (NOT compacted OR committed_snapshot_id IS NULL) ORDER BY file_path")
        .bind(namespace).bind(table_name).fetch_all(&mut **conn.transaction()).await.map_err(SqlError::from)?;
    rows.into_iter()
        .map(|(path, size)| {
            u64::try_from(size).map(|value| (path, value)).map_err(|_| {
                SqlError::InvariantViolation {
                    detail: "Forge staging file size is negative".to_owned(),
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds one valid manifest row for cut-membership policy tests.
    ///
    /// # Panics
    ///
    /// Panics if the fixed fixture partition start is not a representable
    /// timestamp.
    fn row(compacted: bool, committed: Option<i64>, operation: Option<Uuid>) -> HotFileRow {
        HotFileRow {
            id: Uuid::now_v7(),
            data_tenant_id: Uuid::now_v7(),
            namespace: "bifrost.bifrost".to_owned(),
            table_name: "events".to_owned(),
            file_path: "events/a.parquet".to_owned(),
            file_ordinal: 0,
            file_checksum: None,
            file_size: 1,
            row_count: 1,
            min_event_time: None,
            max_event_time: None,
            partition_granularity: "hour".to_owned(),
            partition_start: chrono::DateTime::from_timestamp_micros(1_787_493_600_000_000)
                .expect("fixture partition start"),
            compacted,
            committed_snapshot_id: committed,
            forge_publication_operation_id: operation,
            node_id: Uuid::now_v7(),
            writer_epoch: 1,
            wal_lsn_min: 1,
            wal_lsn_max: 2,
            created_at: chrono::Utc::now(),
        }
    }

    /// Covers hot, path, operation, committed, reset, unrelated, and ambiguous states.
    ///
    /// # Panics
    ///
    /// Panics when any row state classifies differently from its expected
    /// `(unresolved, ambiguous)` pair.
    #[test]
    fn hot_cut_excludes_only_snapshot_represented_rows() {
        let pinned = Uuid::from_u128(7);
        let unrelated = Uuid::from_u128(8);
        let empty = BTreeSet::new();
        assert_eq!(
            is_unresolved_hot(&row(false, None, None), &empty, Some(pinned)),
            (true, false)
        );
        assert_eq!(
            is_unresolved_hot(&row(true, None, Some(unrelated)), &empty, Some(pinned)),
            (true, false)
        );
        assert_eq!(
            is_unresolved_hot(&row(true, None, Some(pinned)), &empty, Some(pinned)),
            (false, false)
        );
        assert_eq!(
            is_unresolved_hot(&row(true, Some(9), Some(pinned)), &empty, Some(pinned)),
            (false, false)
        );
        assert_eq!(
            is_unresolved_hot(&row(true, None, None), &empty, Some(pinned)),
            (true, true)
        );
        let mut path = BTreeSet::new();
        path.insert("events/a.parquet".to_owned());
        assert_eq!(
            is_unresolved_hot(&row(true, None, None), &path, Some(pinned)),
            (false, false)
        );
    }
}

#[cfg(test)]
mod pg_tests {
    //! Database proofs for promotion demand and settlement.

    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_sql::TenantConn;

    use super::HotFileCatalog;

    /// Promotion demand is exactly the hot rows that carry complete evidence and
    /// have never been published, in deterministic promotion order, and the
    /// settlement that follows a committed snapshot is idempotent.
    ///
    /// A row missing its object checksum cannot be promoted unchanged — the
    /// promoter would have no durable value to revalidate the object against —
    /// so the read fails closed rather than returning a partial group.
    ///
    /// # Panics
    ///
    /// Panics when the `PostgreSQL` fixture, inserts, reads, or settlement fail.
    #[tokio::test]
    async fn promotable_hot_files_are_exact_and_settlement_is_idempotent() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id();
        let start = chrono::DateTime::from_timestamp_micros(1_787_493_600_000_000)
            .expect("fixture partition start is representable");
        let mut ids = Vec::new();
        for (ordinal, checksum, compacted, snapshot, operation) in [
            (0_i16, "a".repeat(64), false, None, None),
            (1, "b".repeat(64), false, None, None),
            (2, "c".repeat(64), true, Some(41_i64), Some(Uuid::now_v7())),
            (3, "d".repeat(64), false, Some(42), None),
            (4, "e".repeat(64), false, None, Some(Uuid::now_v7())),
        ] {
            let id = Uuid::now_v7();
            ids.push(id);
            sqlx::query(
                r#"
                INSERT INTO vala.file_list (
                    id, data_tenant_id, namespace, table_name, file_path, file_ordinal,
                    file_checksum, file_size, row_count, min_event_time, max_event_time,
                    partition_granularity, partition_start, compacted, committed_snapshot_id,
                    forge_publication_operation_id, node_id, writer_epoch, wal_lsn_min,
                    wal_lsn_max, promotion_record
                ) VALUES (
                    $1, $2, 'bifrost.bifrost', 'events', $3, $4,
                    $5, 16, 4, $6, $6,
                    'hour', $6, $7, $8,
                    $9, $10, 1, $4, $4,
                    '{"version": 1}'::jsonb
                )
                "#,
            )
            .bind(id)
            .bind(tenant.as_uuid())
            .bind(format!("events/{ordinal}.parquet"))
            .bind(i64::from(ordinal))
            .bind(&checksum)
            .bind(start)
            .bind(compacted)
            .bind(snapshot)
            .bind(operation)
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await
            .expect("insert manifest row");
        }

        let catalog = HotFileCatalog::new("bifrost.bifrost", "events");
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        let promotable = catalog
            .list_promotable(&mut conn)
            .await
            .expect("promotion demand reads");
        assert_eq!(
            promotable.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids[..2].to_vec(),
            "only never-published rows with complete evidence are promotable"
        );
        assert_eq!(promotable[0].file_path, "events/0.parquet");
        assert_eq!(promotable[0].file_checksum, "a".repeat(64));
        assert_eq!(
            promotable[0].promotion_record,
            serde_json::json!({"version": 1})
        );

        let operation = Uuid::now_v7();
        let settled = catalog
            .settle_promoted(&mut conn, &ids[..2], 77, operation)
            .await
            .expect("first settlement applies");
        assert_eq!(settled, 2, "both promoted rows settle exactly once");
        let replayed = catalog
            .settle_promoted(&mut conn, &ids[..2], 77, operation)
            .await
            .expect("replayed settlement is accepted");
        assert_eq!(replayed, 2, "replaying the same settlement is idempotent");
        assert!(
            catalog
                .list_promotable(&mut conn)
                .await
                .expect("post-settlement demand reads")
                .is_empty(),
            "settled rows leave no promotion demand"
        );
        // The promotion read claims its rows for the caller, so the settlement
        // transaction still holds them here. Committing before the fail-closed
        // setup below is what the production promoter does too, and without it
        // the out-of-band update would wait on this very transaction.
        conn.commit().await.expect("settlement commits");

        sqlx::query("UPDATE vala.file_list SET file_checksum = NULL WHERE id = $1")
            .bind(ids[0])
            .execute(&pool)
            .await
            .expect("clear the durable checksum");
        sqlx::query(
            "UPDATE vala.file_list SET compacted = false, committed_snapshot_id = NULL, forge_publication_operation_id = NULL WHERE id = $1",
        )
        .bind(ids[0])
        .execute(&pool)
        .await
        .expect("restore promotion eligibility");
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("second tenant connection");
        assert!(
            matches!(
                catalog.list_promotable(&mut conn).await,
                Err(crate::SqlError::InvariantViolation { .. })
            ),
            "a hot row without its durable checksum fails the read closed"
        );
    }
}
