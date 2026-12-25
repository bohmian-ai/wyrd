//! The server's one owner of `bifrost.storage.objects`, the physical object
//! inventory.
//!
//! Facts are produced only by the shared storage boundary
//! (`wyrd_storage::RecordedObjectStore` and its completion and deletion
//! callers), which stages each confirmed effect as a [`StagedObject`]; this
//! module projects it as one [`ScribeWrite::Object`] row. It is the
//! completed-object authority: Card file listing, hydration, previews and
//! downloads read one Card's recorded objects through
//! [`ObjectInventory::card_objects`], never the Card's PostgreSQL manifest or
//! upload state, one completed verification File resolves through
//! [`ObjectInventory::file_object`], and standalone stored bytes sum through
//! [`ObjectInventory::stored_bytes`], under a SYSTEM principal granted only
//! this table, after the caller's domain
//! authorization; an absent row is retryable readiness, never proof of
//! deletion.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use arrow::array::ArrayRef;
use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::datatypes::{ArrowPrimitiveType, Decimal128Type, Int64Type, TimestampMicrosecondType};
use base64::Engine as _;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::storage::ObjectsTable;
pub use bifrost_oracle::tables::storage::{ObjectOrigin, ObjectState};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::registry::{RelativeArtifactPath, StoredArtifactEntry};
use wyrd_spec::storage::UploadId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam, QueryTerminalOutcome};
use wyrd_spec::vala::managed_columns::SUBJECT_CARD_UID;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_storage::tenant_path::{self, ValidatedPath};

use crate::state::RegistryState;
use crate::storage::lifetimes::{Effect, ORDER_BOUND};
use std::sync::Arc;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND, sql_quote_text};

/// Fully qualified name of the inventory table.
const OBJECTS: &str = "bifrost.storage.objects";

/// Stored bytes by origin at the cutoff `$1`: one CTE takes each physical
/// object's latest recorded state, a deletion winning a same-instant tie,
/// and one aggregate sums the completed ones.
const STORED_BYTES_SQL: &str = "WITH objects AS ( \
     SELECT backend, storage_path, \
     last_value(origin ORDER BY recorded_at, state) AS origin, \
     last_value(state ORDER BY recorded_at, state) AS state, \
     last_value(size_bytes ORDER BY recorded_at, state) AS size_bytes \
     FROM bifrost.storage.objects WHERE recorded_at <= $1 \
     GROUP BY backend, storage_path) \
     SELECT origin, sum(size_bytes) AS stored_bytes FROM objects \
     WHERE state = 'completed' GROUP BY origin";

/// Byte-microseconds by origin in `[$1, $2)`: identical replayed facts
/// collapse, `lead` gives each physical object's state its interval, and
/// each completed interval's overlap with the range is summed exactly.
///
/// Bound text placeholders only coerce where compared with a column, so the
/// bounds the arithmetic reads are typed as `recorded_at`'s microsecond UTC
/// timestamp, keeping every `BIGINT` difference in microseconds.
const STORAGE_TIME_SQL: &str = "WITH events AS ( \
     SELECT DISTINCT backend, storage_path, origin, recorded_at, state, size_bytes \
     FROM bifrost.storage.objects WHERE recorded_at < $2), \
     intervals AS ( \
     SELECT *, lead(recorded_at) OVER ( \
     PARTITION BY backend, storage_path ORDER BY recorded_at, state) AS next_at \
     FROM events) \
     SELECT origin, sum( \
     CAST(size_bytes AS DECIMAL(38, 0)) \
     * (CAST(least(coalesce(next_at, arrow_cast($2, 'Timestamp(Microsecond, Some(\"UTC\"))')), arrow_cast($2, 'Timestamp(Microsecond, Some(\"UTC\"))')) AS BIGINT) \
     - CAST(greatest(recorded_at, arrow_cast($1, 'Timestamp(Microsecond, Some(\"UTC\"))')) AS BIGINT))) AS byte_microseconds \
     FROM intervals \
     WHERE state = 'completed' AND coalesce(next_at, arrow_cast($2, 'Timestamp(Microsecond, Some(\"UTC\"))')) > arrow_cast($1, 'Timestamp(Microsecond, Some(\"UTC\"))') \
     GROUP BY origin";

/// Every distinct effect recorded in `[$1, $2)`, with its earliest arrival.
const EFFECTS_SQL: &str = "SELECT backend, storage_path, origin, state, size_bytes, recorded_at, \
     min(wyrd_ingested_at) AS arrived_at \
     FROM bifrost.storage.objects WHERE recorded_at >= $1 AND recorded_at < $2 \
     GROUP BY backend, storage_path, origin, state, size_bytes, recorded_at";

/// The earliest effect recorded in `[$2, $3)` that arrived at or after `$1`.
const LATE_EFFECT_SQL: &str = "SELECT min(recorded_at) AS recorded_at \
     FROM bifrost.storage.objects \
     WHERE wyrd_ingested_at >= $1 AND recorded_at >= $2 AND recorded_at < $3";

/// Every distinct effect recorded before `$1`, narrowed by `filter`, that
/// could be its object's state then: the object's latest, and any other within
/// [`ORDER_BOUND`] of it, which a second server's clock may have misplaced.
fn latest_effects_sql(filter: &str) -> String {
    format!(
        "SELECT backend, storage_path, origin, state, size_bytes, recorded_at, \
         min(wyrd_ingested_at) AS arrived_at \
         FROM (SELECT *, max(recorded_at) OVER ( \
         PARTITION BY backend, storage_path) AS latest_at \
         FROM {OBJECTS} WHERE recorded_at < $1{filter}) AS recorded \
         WHERE recorded_at >= latest_at - INTERVAL '{} seconds' \
         GROUP BY backend, storage_path, origin, state, size_bytes, recorded_at",
        ORDER_BOUND.num_seconds()
    )
}

/// Paths one [`ObjectInventory::latest_effects`] statement names.
const PATH_CHUNK: usize = 500;

/// One Card's recorded objects, as readers serve them.
#[derive(Debug, Default)]
pub struct CardObjects {
    /// Completed files by Card-relative path, one per stored object;
    /// envelopes are excluded, and nothing remains once deleted.
    pub files: BTreeMap<String, StoredArtifactEntry>,
    /// The recorded envelope's storage path and size, kept apart from files.
    pub envelope: Option<(String, i64)>,
    /// Whether a deletion was recorded, which dominates every completion.
    pub deleted: bool,
}

/// Records and reads `bifrost.storage.objects` for one server.
pub struct ObjectInventory<'s> {
    /// The server whose outbox and query plane the inventory uses.
    state: &'s RegistryState,
    /// The tenant SYSTEM principal reads run as, when the caller already
    /// holds it; `None` reads it from the tenant's registry per read.
    system: Option<PrincipalId>,
    /// The tenant SYSTEM read authority reads run under, when the caller
    /// already resolved it; `None` resolves it per read.
    authority: Option<SystemReadAuthority>,
}

impl<'s> ObjectInventory<'s> {
    /// The inventory of `state`.
    pub const fn new(state: &'s RegistryState) -> Self {
        Self {
            state,
            system: None,
            authority: None,
        }
    }

    /// Read as `system`, the tenant SYSTEM principal work Wyrd executes
    /// already carries, so a read adds no registry lookup; `None` keeps the
    /// per-read lookup.
    #[must_use]
    pub const fn executed_by(mut self, system: Option<PrincipalId>) -> Self {
        self.system = system;
        self
    }

    /// Read under `authority`, a tenant SYSTEM read authority the caller
    /// already resolved with a grant on this table, so a read adds no
    /// principal or table lookup.
    /// Each read runs under its own request identity, so reads may run
    /// concurrently with each other and with the caller's own.
    #[must_use]
    pub fn reading_with(mut self, authority: SystemReadAuthority) -> Self {
        self.authority = Some(authority);
        self
    }

    /// Longest an inventory read waits: half the request timeout, so the
    /// request ends inside its own deadline.
    fn budget(&self) -> Duration {
        self.state.settings.limits.timeout / 2
    }

    /// Read `card_uid`'s recorded objects in `tenant`, after the caller's
    /// Card authorization.
    ///
    /// A table the tenant never wrote reads as no rows; callers treat a
    /// missing expected object as retryable readiness.
    ///
    /// # Errors
    /// Returns the errors of [`Self::rows`], and
    /// `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when a stored row is malformed
    /// or not bound to `card_uid` in `tenant`.
    #[tracing::instrument(skip_all, fields(%tenant, %card_uid))]
    pub async fn card_objects(
        &self,
        tenant: DataTenantId,
        card_uid: &CardUid,
    ) -> Result<CardObjects, WyrdError> {
        let batches = self
            .rows(
                tenant,
                &format!("{SUBJECT_CARD_UID} = {}", sql_quote_text(card_uid.as_str())),
            )
            .await?;
        Self::fold(tenant, card_uid, &batches)
    }

    /// The completed verification File upload of `sha256` and `size_bytes`
    /// in `tenant`, after the caller's domain authorization; `None` when
    /// the inventory holds none.
    ///
    /// Only a `file_upload` record qualifies: a Card file or envelope of
    /// identical content never does, nor does a record of another size or
    /// one whose path a deletion names. The returned path is the recorded
    /// location, validated as this tenant's File object. A missing record
    /// does not prove the File was never uploaded.
    ///
    /// # Errors
    /// Returns the errors of [`Self::rows`], and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a matching record is
    /// malformed or its path is not this tenant's File object.
    #[tracing::instrument(skip_all, fields(%tenant, %sha256))]
    pub async fn file_object(
        &self,
        tenant: DataTenantId,
        sha256: &Sha256Hex,
        size_bytes: u64,
    ) -> Result<Option<ValidatedPath>, WyrdError> {
        let batches = self
            .rows(
                tenant,
                // A deletion row carries no digest, so every File deletion
                // is read to exclude its path.
                // ponytail: scans all File deletions; filter by path once
                // Files are deleted in volume.
                &format!(
                    "origin = {} AND (sha256 = {} OR state = {})",
                    sql_quote_text(ObjectOrigin::FileUpload.as_str()),
                    sql_quote_text(&sha256.to_string()),
                    sql_quote_text(ObjectState::Deleted.as_str())
                ),
            )
            .await?;
        Self::file_fold(tenant, Some(size_bytes), &batches)
    }

    /// The available File `upload_id` the server itself produced in
    /// `tenant`, which no upload session records; `None` when the inventory
    /// holds none.
    ///
    /// Only a `file_upload` record minted under `upload_id` qualifies, and
    /// never one whose path a deletion names. The returned path is the
    /// recorded location, validated as this tenant's File object. A missing
    /// record does not prove the File was never produced.
    ///
    /// # Errors
    /// Returns the errors of [`Self::file_object`].
    #[tracing::instrument(skip_all, fields(%tenant, %upload_id))]
    pub async fn produced_file(
        &self,
        tenant: DataTenantId,
        upload_id: &UploadId,
    ) -> Result<Option<ValidatedPath>, WyrdError> {
        let batches = self
            .rows(
                tenant,
                &format!(
                    "origin = {} AND (upload_id = {} OR state = {})",
                    sql_quote_text(ObjectOrigin::FileUpload.as_str()),
                    sql_quote_text(&upload_id.to_string()),
                    sql_quote_text(ObjectState::Deleted.as_str())
                ),
            )
            .await?;
        Self::file_fold(tenant, None, &batches)
    }

    /// Bytes of `tenant`'s objects stored at `cutoff`, by origin: each
    /// physical object's latest recorded state at or before `cutoff`, summed
    /// when it is completed. An origin with nothing stored is absent.
    ///
    /// One aggregate over the whole inventory history, since an object
    /// recorded in any period may still be stored. A replayed fact keeps its
    /// recorded instant, so it never overtakes a later deletion, and a
    /// deletion wins a completion recorded at the same instant. A tenant
    /// that never recorded an object holds none.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`], and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a sum is malformed
    /// or names an unknown origin.
    #[tracing::instrument(skip_all, fields(%tenant))]
    pub async fn stored_bytes(
        &self,
        tenant: DataTenantId,
        cutoff: DateTime<Utc>,
    ) -> Result<BTreeMap<ObjectOrigin, u64>, WyrdError> {
        let batches = self
            .query(tenant, STORED_BYTES_SQL.to_owned(), vec![instant(cutoff)])
            .await?;
        by_origin(&batches, "stored_bytes", |column, row| {
            column
                .as_primitive_opt::<Int64Type>()
                .and_then(|sums| u64::try_from(sums.value(row)).ok())
        })
    }

    /// Byte-microseconds `tenant`'s objects occupied in `[from, to)`, by
    /// origin: each completed state's size times the part of its interval,
    /// up to the same object's next recorded state or `to`, that overlaps
    /// the range. An origin that occupied nothing is absent.
    ///
    /// Identical replayed facts collapse to one, an object deleted inside the
    /// range counts until its deletion, and a replaced object counts each
    /// size for its own interval. No lower bound is placed on the inventory,
    /// since the state at `from` may have been recorded long before it.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`], and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a sum is malformed
    /// or names an unknown origin.
    #[tracing::instrument(skip_all, fields(%tenant))]
    pub async fn storage_time(
        &self,
        tenant: DataTenantId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<BTreeMap<ObjectOrigin, u128>, WyrdError> {
        let batches = self
            .query(
                tenant,
                STORAGE_TIME_SQL.to_owned(),
                vec![instant(from), instant(to)],
            )
            .await?;
        by_origin(&batches, "byte_microseconds", |column, row| {
            column
                .as_primitive_opt::<Decimal128Type>()
                .and_then(|sums| u128::try_from(sums.value(row)).ok())
        })
    }

    /// Every effect recorded on `tenant`'s objects in `[from, to)`, replays
    /// collapsed, in no particular order.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`], and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is malformed.
    pub(super) async fn effects(
        &self,
        tenant: DataTenantId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Effect>, WyrdError> {
        let params = vec![instant(from), instant(to)];
        effects(&self.query(tenant, EFFECTS_SQL.to_owned(), params).await?)
    }

    /// Every effect that could be an object's state at `cutoff`, for the
    /// objects at `paths` on any backend, or for every object `tenant` ever
    /// recorded when `paths` is `None`: its latest before `cutoff`, and any
    /// other close enough that their order must still be proven.
    ///
    /// # Errors
    /// Returns the errors of [`Self::effects`].
    pub(super) async fn latest_effects(
        &self,
        tenant: DataTenantId,
        cutoff: DateTime<Utc>,
        paths: Option<&[String]>,
    ) -> Result<Vec<Effect>, WyrdError> {
        let named = |chunk: &[String]| {
            let quoted: Vec<_> = chunk.iter().map(|path| sql_quote_text(path)).collect();
            format!(" AND storage_path IN ({})", quoted.join(", "))
        };
        let filters = match paths {
            Some(paths) => paths.chunks(PATH_CHUNK).map(named).collect(),
            None => vec![String::new()],
        };
        let mut latest = Vec::new();
        for filter in filters {
            let sql = latest_effects_sql(&filter);
            let batches = self.query(tenant, sql, vec![instant(cutoff)]).await?;
            latest.extend(effects(&batches)?);
        }
        Ok(latest)
    }

    /// The instant of the earliest effect in `[from, to)` that arrived at or
    /// after `arrived_from`; `None` when nothing arrived.
    ///
    /// # Errors
    /// Returns the errors of [`Self::effects`].
    pub(super) async fn earliest_late_effect(
        &self,
        tenant: DataTenantId,
        arrived_from: DateTime<Utc>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, WyrdError> {
        let params = vec![instant(arrived_from), instant(from), instant(to)];
        let batches = self
            .query(tenant, LATE_EFFECT_SQL.to_owned(), params)
            .await?;
        batches
            .iter()
            .filter(|batch| batch.num_rows() > 0)
            .find(|batch| {
                batch
                    .column_by_name("recorded_at")
                    .is_none_or(|column| !column.is_null(0))
            })
            .map(|batch| cell::<TimestampMicrosecondType>(batch, "recorded_at", 0))
            .transpose()?
            .map(at_micros)
            .transpose()
    }

    /// The plans Oracle selects for [`Self::stored_bytes`] and
    /// [`Self::storage_time`] over `tenant`'s inventory, explained through
    /// the same SYSTEM authority and query path as the aggregates: per
    /// aggregate, one `logical_plan` and one `physical_plan` row of
    /// `plan_type` and `plan` text.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn explain_storage(
        &self,
        tenant: DataTenantId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<[Vec<RecordBatch>; 2], WyrdError> {
        Ok([
            self.query(
                tenant,
                format!("EXPLAIN {STORED_BYTES_SQL}"),
                vec![instant(to)],
            )
            .await?,
            self.query(
                tenant,
                format!("EXPLAIN {STORAGE_TIME_SQL}"),
                vec![instant(from), instant(to)],
            )
            .await?,
        ])
    }

    /// Read every inventory row of `tenant` matching SQL `predicate`.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`].
    async fn rows(
        &self,
        tenant: DataTenantId,
        predicate: &str,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        self.query(
            tenant,
            format!(
                "SELECT storage_path, sha256, size_bytes, content_type, origin, relative_path, state \
                 FROM {OBJECTS} WHERE {predicate}"
            ),
            Vec::new(),
        )
        .await
    }

    /// Run `sql` with `params` over the inventory of `tenant`.
    ///
    /// The read runs under the authority [`Self::reading_with`] supplied,
    /// else under the SYSTEM principal [`Self::executed_by`] supplied or the
    /// tenant's registry names, granted only this table. A table the tenant never wrote reads as no rows.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the SYSTEM
    /// principal or read authority is unavailable, and the query's own error
    /// when it fails.
    pub(super) async fn query(
        &self,
        tenant: DataTenantId,
        sql: String,
        params: Vec<QueryParam>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let unavailable = |error: &dyn std::fmt::Display| {
            tracing::warn!(%error, "the object inventory cannot be read");
            WyrdError::from(BifrostError::QueryVisibilityUnavailable)
        };
        let read = if let Some(authority) = &self.authority {
            authority.for_statement()
        } else {
            let system = if self.system.is_some() {
                self.system
            } else {
                let mut conn = self.state.registry_tenant_conn(tenant).await?;
                let system = system_principal_id(&mut conn)
                    .await
                    .map_err(|error| unavailable(&error))?;
                conn.commit().await.map_err(|error| unavailable(&error))?;
                system.map(PrincipalId::new)
            };
            let table = [TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME)];
            SystemReadAuthority::resolve(
                &self.state.bifrost,
                &self.state.postgres,
                tenant,
                system,
                &table,
            )
            .await
            .map_err(|error| unavailable(&error))?
        };
        let query = AuthorizedQueryRunner::new(
            Arc::clone(&self.state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        let mut batches = Vec::new();
        let run = query.run_with(
            BifrostQueryRequest {
                params,
                sql,
                deadline_ms: Some(i64::try_from(self.budget().as_millis()).unwrap_or(i64::MAX)),
                profile: false,
                row_limit: None,
            },
            |batch| {
                batches.push(batch);
                Ok(())
            },
        );
        match run.await {
            Err(error) if error.code() == TABLE_NOT_FOUND => {}
            Err(error) => return Err(error),
            // A degraded cut may omit recorded rows, so a missing file or
            // deletion would read as truth.
            Ok(outcome) if outcome.terminal.outcome == QueryTerminalOutcome::Degraded => {
                return Err(unavailable(&"the inventory read was degraded"));
            }
            Ok(_) => {}
        }
        Ok(batches)
    }

    /// Select one available File object from matching rows: a completed
    /// row, of `size_bytes` when given, whose path no deletion names.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is
    /// malformed or its path is not `tenant`'s File object.
    fn file_fold(
        tenant: DataTenantId,
        size_bytes: Option<u64>,
        batches: &[RecordBatch],
    ) -> Result<Option<ValidatedPath>, WyrdError> {
        let invalid = |what: &str| {
            tracing::warn!(column = what, "a File inventory row is malformed");
            WyrdError::from(BifrostError::QueryVisibilityUnavailable)
        };
        let mut completed = Vec::new();
        let mut deleted = BTreeSet::new();
        for batch in batches {
            let text = |name: &str| {
                batch
                    .column_by_name(name)
                    .and_then(|column| column.as_string_opt::<i32>())
                    .ok_or_else(|| invalid(name))
            };
            let (paths, states) = (text("storage_path")?, text("state")?);
            let sizes = batch
                .column_by_name("size_bytes")
                .and_then(|column| column.as_primitive_opt::<Int64Type>())
                .ok_or_else(|| invalid("size_bytes"))?;
            for row in 0..batch.num_rows() {
                let path = paths.value(row).to_owned();
                if states.value(row) == ObjectState::Deleted.as_str() {
                    deleted.insert(path);
                } else if size_bytes.is_none_or(|size| u64::try_from(sizes.value(row)) == Ok(size))
                {
                    completed.push(path);
                }
            }
        }
        completed
            .into_iter()
            .find(|path| !deleted.contains(path))
            .map(|path| {
                tenant_path::validate_evidence(&path, tenant).map_err(|_| invalid("storage_path"))
            })
            .transpose()
    }

    /// Fold `card_uid`'s inventory rows into one object per path, a deletion
    /// dominating.
    ///
    /// # Errors
    /// Returns `WYRD_REGISTRY_400_INVALID_CARD_SPEC` when a row is malformed
    /// or its stored path is not `card_uid`'s file in `tenant`.
    fn fold(
        tenant: DataTenantId,
        card_uid: &CardUid,
        batches: &[RecordBatch],
    ) -> Result<CardObjects, WyrdError> {
        let invalid = |what: &str| {
            WyrdError::registry_invalid_card_spec(format!("stored object row is invalid: {what}"))
        };
        let mut objects = CardObjects::default();
        for batch in batches {
            let text = |name: &str| {
                batch
                    .column_by_name(name)
                    .and_then(|column| column.as_string_opt::<i32>())
                    .ok_or_else(|| invalid(name))
            };
            let (paths, digests, types) = (
                text("storage_path")?,
                text("sha256")?,
                text("content_type")?,
            );
            let (origins, relatives, states) =
                (text("origin")?, text("relative_path")?, text("state")?);
            let sizes = batch
                .column_by_name("size_bytes")
                .and_then(|column| column.as_primitive_opt::<Int64Type>())
                .ok_or_else(|| invalid("size_bytes"))?;
            for row in 0..batch.num_rows() {
                let cell = |column: &arrow::array::StringArray| {
                    (!column.is_null(row)).then(|| column.value(row).to_owned())
                };
                if states.value(row) == ObjectState::Deleted.as_str() {
                    objects.deleted = true;
                    continue;
                }
                if ObjectOrigin::parse(origins.value(row)) == Some(ObjectOrigin::CardEnvelope) {
                    objects.envelope = Some((paths.value(row).to_owned(), sizes.value(row)));
                    continue;
                }
                let relative = cell(relatives).ok_or_else(|| invalid("relative_path"))?;
                let bound = tenant_path::validate(paths.value(row), tenant).is_ok_and(|path| {
                    path.card_uid == card_uid.as_str() && path.relative_path == relative
                });
                if !bound {
                    return Err(invalid("storage_path is not bound to its Card"));
                }
                let digest = cell(digests).ok_or_else(|| invalid("sha256"))?;
                let digest = hex::decode(&digest).map_err(|_| invalid("sha256"))?;
                objects.files.insert(
                    relative.clone(),
                    StoredArtifactEntry {
                        relative_path: RelativeArtifactPath::new(&relative)
                            .map_err(|_| invalid("relative_path"))?,
                        sha256: base64::engine::general_purpose::STANDARD.encode(digest),
                        size_bytes: sizes.value(row),
                        content_type: cell(types),
                    },
                );
            }
        }
        if objects.deleted {
            objects.files.clear();
            objects.envelope = None;
        }
        Ok(objects)
    }
}

/// The value of `column` in `row`, a non-null primitive of type `T`.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the column is
/// missing, null, or of another type.
pub(super) fn cell<T: ArrowPrimitiveType>(
    batch: &RecordBatch,
    column: &str,
    row: usize,
) -> Result<T::Native, WyrdError> {
    batch
        .column_by_name(column)
        .and_then(|values| values.as_primitive_opt::<T>())
        .filter(|values| !values.is_null(row))
        .map(|values| values.value(row))
        .ok_or_else(|| malformed(column))
}

/// The text of `column` in `row`.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the column is
/// missing, null, or not text.
pub(super) fn text<'b>(
    batch: &'b RecordBatch,
    column: &str,
    row: usize,
) -> Result<&'b str, WyrdError> {
    batch
        .column_by_name(column)
        .and_then(|values| values.as_string_opt::<i32>())
        .filter(|values| !values.is_null(row))
        .map(|values| values.value(row))
        .ok_or_else(|| malformed(column))
}

/// The instant `micros` after the epoch.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when it is out of
/// range.
pub(super) fn at_micros(micros: i64) -> Result<DateTime<Utc>, WyrdError> {
    DateTime::from_timestamp_micros(micros).ok_or_else(|| malformed("timestamp"))
}

/// Reports a stored row this server cannot read, naming `what` in the log.
pub(super) fn malformed(what: &str) -> WyrdError {
    tracing::warn!(what, "a stored inventory row is malformed");
    BifrostError::QueryVisibilityUnavailable.into()
}

/// Decodes effect rows, leaving out Bifrost files, whose lifetimes are not
/// measured.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is
/// malformed.
fn effects(batches: &[RecordBatch]) -> Result<Vec<Effect>, WyrdError> {
    let mut effects = Vec::new();
    for batch in batches {
        for row in 0..batch.num_rows() {
            let instant =
                |column| cell::<TimestampMicrosecondType>(batch, column, row).and_then(at_micros);
            let effect = Effect {
                backend: text(batch, "backend", row)?
                    .parse()
                    .map_err(|_| malformed("backend"))?,
                path: text(batch, "storage_path", row)?.to_owned(),
                origin: ObjectOrigin::parse(text(batch, "origin", row)?)
                    .ok_or_else(|| malformed("origin"))?,
                state: ObjectState::parse(text(batch, "state", row)?)
                    .ok_or_else(|| malformed("state"))?,
                size_bytes: cell::<Int64Type>(batch, "size_bytes", row)?,
                recorded_at: instant("recorded_at")?,
                arrived_at: instant("arrived_at")?,
            };
            if !effect.origin.is_bifrost() {
                effects.push(effect);
            }
        }
    }
    Ok(effects)
}

/// `at` bound as a microsecond UTC instant.
pub(super) fn instant(at: DateTime<Utc>) -> QueryParam {
    QueryParam::String(at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
}

/// Collect aggregate rows of `origin` and the `value` column, read by
/// `read`, into one total per origin.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a column is
/// missing, a value is null, negative, or out of range, an origin is unknown,
/// or an origin repeats.
fn by_origin<T>(
    batches: &[RecordBatch],
    value: &str,
    read: impl Fn(&ArrayRef, usize) -> Option<T>,
) -> Result<BTreeMap<ObjectOrigin, T>, WyrdError> {
    let mut totals = BTreeMap::new();
    for batch in batches {
        let origins = batch
            .column_by_name("origin")
            .and_then(|column| column.as_string_opt::<i32>())
            .ok_or_else(|| malformed("origin"))?;
        let values = batch
            .column_by_name(value)
            .ok_or_else(|| malformed(value))?;
        for row in 0..batch.num_rows() {
            if origins.is_null(row) || values.is_null(row) {
                return Err(malformed("null"));
            }
            let origin =
                ObjectOrigin::parse(origins.value(row)).ok_or_else(|| malformed("origin"))?;
            let total = read(values, row).ok_or_else(|| malformed(value))?;
            if totals.insert(origin, total).is_some() {
                return Err(malformed("repeated origin"));
            }
        }
    }
    Ok(totals)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, StringArray, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use datafusion::common::ScalarValue;
    use datafusion::datasource::MemTable;
    use datafusion::prelude::{SessionConfig, SessionContext};

    use super::*;

    /// The instant RFC 3339 `text` names.
    ///
    /// # Panics
    /// Panics when `text` does not parse.
    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("test instant parses")
            .with_timezone(&Utc)
    }

    /// One recorded `(path, origin, state, size, recorded_at)`.
    type Fact<'a> = (&'a str, &'a str, &'a str, i64, &'a str);

    /// Runs `sql` bound to `params` over `facts` with each one's backend and
    /// arrival, planned then bound as Oracle does, and returns its rows.
    ///
    /// # Panics
    /// Panics when the fixture cannot be built, or the query does not plan,
    /// bind, or run.
    async fn select(
        sql: &str,
        params: &[DateTime<Utc>],
        facts: &[(&str, Fact<'_>, &str)],
    ) -> Vec<RecordBatch> {
        let instants = |text: fn(&(&str, Fact<'_>, &str)) -> DateTime<Utc>| -> ArrayRef {
            Arc::new(
                TimestampMicrosecondArray::from_iter_values(
                    facts.iter().map(|fact| text(fact).timestamp_micros()),
                )
                .with_timezone("UTC"),
            )
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new("backend", DataType::Utf8, false),
            Field::new("storage_path", DataType::Utf8, false),
            Field::new("origin", DataType::Utf8, false),
            Field::new("state", DataType::Utf8, false),
            Field::new("size_bytes", DataType::Int64, false),
            Field::new(
                "recorded_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
        ]));
        let column = |index: usize| {
            Arc::new(StringArray::from(
                facts
                    .iter()
                    .map(|(backend, fact, _)| [backend, fact.0, fact.1, fact.2][index])
                    .collect::<Vec<_>>(),
            )) as ArrayRef
        };
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                column(0),
                column(1),
                column(2),
                column(3),
                Arc::new(Int64Array::from_iter_values(
                    facts.iter().map(|(_, fact, _)| fact.3),
                )),
                instants(|(_, fact, _)| at(fact.4)),
                instants(|(_, _, arrived)| at(arrived)),
            ],
        )
        .expect("fixture batch");
        let context = SessionContext::new_with_config(
            SessionConfig::new().with_default_catalog_and_schema("bifrost", "storage"),
        );
        context
            .register_table(
                "objects",
                Arc::new(MemTable::try_new(schema, vec![vec![batch]]).expect("table")),
            )
            .expect("registers");
        let bound = params
            .iter()
            .map(|param| match instant(*param) {
                QueryParam::String(text) => ScalarValue::Utf8(Some(text)),
                _ => unreachable!("instants bind as text"),
            })
            .collect::<Vec<_>>();
        context
            .sql(sql)
            .await
            .expect("plans")
            .with_param_values(bound)
            .expect("binds")
            .collect()
            .await
            .expect("runs")
    }

    /// The totals by origin of `sql` over `facts` on one backend, as
    /// [`select`] runs it.
    ///
    /// # Panics
    /// Panics when the query fails or does not fold.
    async fn run(
        sql: &str,
        params: &[DateTime<Utc>],
        facts: &[Fact<'_>],
        value: &str,
    ) -> BTreeMap<ObjectOrigin, u128> {
        let facts: Vec<_> = facts.iter().map(|fact| ("local", *fact, fact.4)).collect();
        let batches = select(sql, params, &facts).await;
        by_origin(&batches, value, |column, row| {
            column
                .as_primitive_opt::<Decimal128Type>()
                .and_then(|sums| u128::try_from(sums.value(row)).ok())
                .or_else(|| {
                    column
                        .as_primitive_opt::<Int64Type>()
                        .and_then(|sums| u128::try_from(sums.value(row)).ok())
                })
        })
        .expect("folds")
    }

    /// Facts covering replay, deletion, a same-instant tie, replacement, and
    /// objects recorded before and after the November 2026 month.
    const FACTS: [(&str, &str, &str, i64, &str); 13] = [
        // Kept all month, recorded long before it, and replayed identically.
        (
            "t/kept",
            "card_file",
            "completed",
            100,
            "2026-01-01T00:00:00Z",
        ),
        (
            "t/kept",
            "card_file",
            "completed",
            100,
            "2026-01-01T00:00:00Z",
        ),
        // Deleted half-way through the month; a late replay of its
        // completion keeps its original instant and revives nothing.
        (
            "t/gone",
            "file_upload",
            "completed",
            10,
            "2026-10-01T00:00:00Z",
        ),
        (
            "t/gone",
            "file_upload",
            "deleted",
            0,
            "2026-11-16T00:00:00Z",
        ),
        (
            "t/gone",
            "file_upload",
            "completed",
            10,
            "2026-10-01T00:00:00Z",
        ),
        // A repeated deletion of the gone object, and a deletion of a path
        // never stored, as a backend that confirms deleting an absent key
        // records them: neither stores nor frees anything.
        (
            "t/gone",
            "file_upload",
            "deleted",
            0,
            "2026-11-20T00:00:00Z",
        ),
        (
            "t/absent",
            "file_upload",
            "deleted",
            0,
            "2026-11-10T00:00:00Z",
        ),
        // Replaced by a larger object a third of the way through.
        (
            "t/swap",
            "rum_source",
            "completed",
            30,
            "2026-10-15T00:00:00Z",
        ),
        (
            "t/swap",
            "rum_source",
            "completed",
            60,
            "2026-11-11T00:00:00Z",
        ),
        // Completed and deleted at the same instant: the deletion wins.
        (
            "t/tie",
            "gateway_capture",
            "completed",
            7,
            "2026-11-05T00:00:00Z",
        ),
        (
            "t/tie",
            "gateway_capture",
            "deleted",
            0,
            "2026-11-05T00:00:00Z",
        ),
        // Deleted before the month, and recorded after it.
        (
            "t/old",
            "card_envelope",
            "deleted",
            0,
            "2026-09-02T00:00:00Z",
        ),
        (
            "t/late",
            "card_envelope",
            "completed",
            1_000,
            "2026-12-02T00:00:00Z",
        ),
    ];

    /// Current storage keeps each object's latest state at the cutoff: a
    /// replay counts once, a deletion removes its path even against a late
    /// replay or a same-instant completion, a repeated or absent-path
    /// deletion changes nothing, a replacement counts its new size, and
    /// later objects are not yet stored.
    ///
    /// # Panics
    /// Panics when a stored total differs.
    #[tokio::test]
    async fn stored_bytes_keep_each_objects_latest_state() {
        let mut facts = FACTS.to_vec();
        facts.push((
            "t/old",
            "card_envelope",
            "completed",
            5,
            "2026-09-01T00:00:00Z",
        ));
        let stored = run(
            STORED_BYTES_SQL,
            &[at("2026-11-30T00:00:00Z")],
            &facts,
            "stored_bytes",
        )
        .await;
        assert_eq!(
            stored.into_iter().collect::<Vec<_>>(),
            [(ObjectOrigin::CardFile, 100), (ObjectOrigin::RumSource, 60)]
        );
    }

    /// Storage time is each completed state's size times its overlap with
    /// the month, in exact byte-microseconds: a kept object the whole month,
    /// a deleted one until its first deletion whatever deletions repeat, a
    /// replaced one at each size for its own interval, zero for a
    /// same-instant completion and deletion, and nothing for a path never
    /// stored or objects gone before or recorded after.
    ///
    /// # Panics
    /// Panics when a total differs.
    #[tokio::test]
    async fn storage_time_counts_each_interval_inside_the_month() {
        let day: u128 = 86_400_000_000;
        let time = run(
            STORAGE_TIME_SQL,
            &[at("2026-11-01T00:00:00Z"), at("2026-12-01T00:00:00Z")],
            &FACTS,
            "byte_microseconds",
        )
        .await;
        assert_eq!(
            time.into_iter().collect::<Vec<_>>(),
            [
                (ObjectOrigin::CardFile, 100 * 30 * day),
                (ObjectOrigin::FileUpload, 10 * 15 * day),
                (ObjectOrigin::RumSource, 30 * 10 * day + 60 * 20 * day),
                // The same-instant completion occupied no time.
                (ObjectOrigin::GatewayCapture, 0),
            ]
        );
        let partial = run(
            STORAGE_TIME_SQL,
            &[at("2026-11-01T00:00:00Z"), at("2026-11-11T12:00:00Z")],
            &FACTS,
            "byte_microseconds",
        )
        .await;
        assert_eq!(
            partial.get(&ObjectOrigin::RumSource).copied(),
            Some(30 * 10 * day + 60 * day / 2),
            "a cutoff inside the month ends the open interval there"
        );
    }

    /// Effects keep their backend, so one path on two backends stays two
    /// objects, and an object's state at a cutoff keeps every effect close
    /// enough to its latest that their order must still be proven, with the
    /// earliest arrival of each. Nothing older, and nothing at or past the
    /// cutoff, is returned.
    ///
    /// # Panics
    /// Panics when a backend, an effect or an arrival is lost or added.
    #[tokio::test]
    async fn effects_keep_their_backend_and_every_unsettled_state() {
        let file = |path, state, size, recorded| (path, "file_upload", state, size, recorded);
        let facts = [
            (
                "s3",
                file("t/a", "completed", 3, "2026-11-01T08:00:00Z"),
                "2026-11-01T08:00:01Z",
            ),
            (
                "s3",
                file("t/a", "completed", 5, "2026-11-01T09:59:57Z"),
                "2026-11-01T10:05:00Z",
            ),
            (
                "s3",
                file("t/a", "completed", 5, "2026-11-01T09:59:57Z"),
                "2026-11-01T10:01:00Z",
            ),
            (
                "s3",
                file("t/a", "deleted", 0, "2026-11-01T09:59:59Z"),
                "2026-11-01T10:00:00Z",
            ),
            (
                "s3",
                file("t/a", "completed", 9, "2026-11-01T10:00:00Z"),
                "2026-11-01T10:00:01Z",
            ),
            (
                "gcs",
                file("t/a", "completed", 7, "2026-11-01T07:00:00Z"),
                "2026-11-01T07:00:01Z",
            ),
        ];
        let cutoff = at("2026-11-01T10:00:00Z");
        let read = async |sql: String, params: Vec<DateTime<Utc>>| {
            let mut found = effects(&select(&sql, &params, &facts).await).expect("rows decode");
            Effect::sort(&mut found);
            found
                .into_iter()
                .map(|effect| {
                    (
                        effect.backend.to_string(),
                        effect.size_bytes,
                        effect.recorded_at,
                        effect.arrived_at,
                    )
                })
                .collect::<Vec<_>>()
        };
        let row = |backend: &str, size, recorded, arrived| {
            (backend.to_owned(), size, at(recorded), at(arrived))
        };
        let other = row("gcs", 7, "2026-11-01T07:00:00Z", "2026-11-01T07:00:01Z");
        let unsettled = [
            row("s3", 5, "2026-11-01T09:59:57Z", "2026-11-01T10:01:00Z"),
            row("s3", 0, "2026-11-01T09:59:59Z", "2026-11-01T10:00:00Z"),
        ];
        let latest = read(
            latest_effects_sql(" AND storage_path IN ('t/a')"),
            vec![cutoff],
        )
        .await;
        for expected in unsettled.iter().chain([&other]) {
            assert!(latest.contains(expected), "{expected:?} in {latest:?}");
        }
        assert_eq!(latest.len(), 3, "{latest:?}");
        let inside = read(
            EFFECTS_SQL.to_owned(),
            vec![at("2026-11-01T07:00:00Z"), at("2026-11-01T08:00:01Z")],
        )
        .await;
        assert!(inside.contains(&other), "{inside:?}");
        assert_eq!(inside.len(), 2, "one per backend: {inside:?}");
    }
}
