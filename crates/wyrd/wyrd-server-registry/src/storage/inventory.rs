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
//! authorization. [`ObjectInventory::stored_objects`] lists what a caller may
//! see, a bounded span of history per page; an absent row is retryable readiness, never proof of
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
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::Permission;
use wyrd_runtime::permission::CardPermissionScope;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::registry::{RelativeArtifactPath, StoredArtifactEntry};
use wyrd_spec::storage::{
    MAX_STORED_OBJECT_PAGE, StoredObject, StoredObjectKind, StoredObjectPage, StoredObjectQuery,
    UploadId,
};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam, QueryTerminalOutcome};
use wyrd_spec::vala::managed_columns::SUBJECT_CARD_UID;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::cards::{ObjectOwners, object_owners};
use wyrd_storage::tenant_path::{self, ValidatedPath};

use crate::cards::operations::authorize_card_objects;
use crate::state::RegistryState;
use crate::storage::coverage::CLOCK_BOUND;
use crate::storage::lifetimes::{Effect, ORDER_BOUND};
use std::sync::Arc;
use wyrd_server_auth::{Caller, SystemReadAuthority};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND, sql_quote_text};
use wyrd_server_foundation::registry_db_error;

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

/// Every distinct effect recorded in `[$1, $2)`.
const EFFECTS_SQL: &str = "SELECT DISTINCT backend, storage_path, origin, state, size_bytes, \
     recorded_at, recorder_id, began_at \
     FROM bifrost.storage.objects WHERE recorded_at >= $1 AND recorded_at < $2";

/// The earliest effect recorded in `[$2, $3)` that arrived at or after `$1`.
const LATE_EFFECT_SQL: &str = "SELECT min(recorded_at) AS recorded_at \
     FROM bifrost.storage.objects \
     WHERE wyrd_ingested_at >= $1 AND recorded_at >= $2 AND recorded_at < $3";

/// Every distinct effect recorded before `$1`, narrowed by `filter`, whose
/// order still matters then: each object's latest, any other confirmed less
/// than [`ORDER_BOUND`] before that one was issued, and any recorded from `$2`
/// on.
fn latest_effects_sql(filter: &str) -> String {
    format!(
        "SELECT DISTINCT backend, storage_path, origin, state, size_bytes, recorded_at, \
         recorder_id, began_at \
         FROM (SELECT *, first_value(began_at) OVER ( \
         PARTITION BY backend, storage_path \
         ORDER BY recorded_at DESC, began_at) AS latest_began \
         FROM {OBJECTS} WHERE recorded_at < $1{filter}) AS recorded \
         WHERE recorded_at >= latest_began - INTERVAL '{} seconds' OR recorded_at >= $2",
        ORDER_BOUND.num_seconds()
    )
}

/// Paths one [`ObjectInventory::latest_effects`] statement names.
const PATH_CHUNK: usize = 500;

/// History one listing page reads.
const PAGE_SPAN: TimeDelta = TimeDelta::days(31);

/// More than the database's clock, which stamps an upload's completion, and a
/// server's, which stamps its deletion, can differ by.
const CLOCK_SLACK: TimeDelta = TimeDelta::minutes(1);

/// The Card a Card object's path names, `<tenant>/cards/<card>/...`. A record
/// the storage reconciler restored binds no Card, so only the path tells.
const PATH_CARD: &str = "split_part(storage_path, '/', 3)";

/// One listing page: the newest `rows` objects of `scope` completed in
/// `[$1, $2)`, or at `$2` past the path `after`, that no deletion since `$3`
/// names by path or by Card, each beside the latest of those deletions. One
/// row of null objects carries that instant for an empty page.
///
/// A deletion always follows its object's completion, so none older than the
/// page's span matters.
// ponytail: an object may be deleted at any later time and only its deletion
// record says so, so an older page reads every deletion since its span. Bound
// it once an object's current state is recorded where its completion is.
fn page_sql(scope: &str, after: Option<&str>, rows: u32) -> String {
    let tied = after.map_or_else(String::new, |path| {
        format!(
            " OR (recorded_at = $2 AND storage_path > {})",
            sql_quote_text(path)
        )
    });
    format!(
        "WITH deleted AS (SELECT backend, storage_path, {SUBJECT_CARD_UID}, recorded_at \
         FROM {OBJECTS} WHERE state = 'deleted' AND recorded_at >= $3 AND ({scope})), \
         stored AS (SELECT backend, storage_path, max(recorded_at) AS recorded_at, \
         last_value(origin ORDER BY recorded_at) AS origin, \
         last_value(size_bytes ORDER BY recorded_at) AS size_bytes, \
         max({PATH_CARD}) AS card_uid, max(content_type) AS content_type \
         FROM {OBJECTS} WHERE state = 'completed' AND recorded_at >= $1 \
         AND recorded_at <= $2 AND (recorded_at < $2{tied}) AND ({scope}) \
         GROUP BY backend, storage_path), \
         page AS (SELECT stored.* FROM stored \
         LEFT ANTI JOIN deleted ON stored.backend = deleted.backend \
         AND stored.storage_path = deleted.storage_path \
         LEFT ANTI JOIN deleted AS card ON stored.card_uid = card.{SUBJECT_CARD_UID} \
         ORDER BY stored.recorded_at DESC, stored.storage_path LIMIT {rows}) \
         SELECT latest.last_deleted_at, page.* \
         FROM (SELECT max(recorded_at) AS last_deleted_at FROM deleted) AS latest \
         LEFT JOIN page ON true ORDER BY page.recorded_at DESC, page.storage_path"
    )
}

/// Where one listing page continues: objects stored before `before`, and
/// those stored at it whose path follows `after`.
#[derive(Debug, Serialize, Deserialize)]
struct PagePosition {
    /// The instant the page starts below.
    before: DateTime<Utc>,
    /// The last path already listed at `before`.
    after: Option<String>,
}

impl PagePosition {
    /// The position `cursor` names, or the newest object without one.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` when it is not a cursor.
    fn decode(cursor: Option<&str>) -> Result<Self, WyrdError> {
        let Some(cursor) = cursor else {
            // A completion stamped by a clock ahead of this one still counts.
            return Ok(Self {
                before: Utc::now() + CLOCK_SLACK,
                after: None,
            });
        };
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(cursor)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| invalid_query("cursor", "cursor was not issued by this listing"))
    }

    /// The opaque cursor naming this position.
    ///
    /// # Errors
    /// Returns an internal error when serialization fails.
    fn encode(&self) -> Result<String, WyrdError> {
        let bytes = serde_json::to_vec(self).map_err(|error| {
            WyrdError::internal(format!("cursor serialization failed: {error}"))
        })?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }
}

/// Refuses the listing query's `field`.
fn invalid_query(field: &str, message: &str) -> WyrdError {
    WyrdError::Validation {
        message: message.to_owned(),
        details: serde_json::json!({ "field": field }),
    }
}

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
    /// Only a `file_upload` record whose path was minted under `upload_id`
    /// qualifies, and never one whose path a deletion names. The path decides
    /// because a record the storage reconciler restored carries no upload. The returned path is the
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
                    "origin = {} AND (storage_path LIKE {} OR state = {})",
                    sql_quote_text(ObjectOrigin::FileUpload.as_str()),
                    sql_quote_text(&format!("%/{upload_id}")),
                    sql_quote_text(ObjectState::Deleted.as_str())
                ),
            )
            .await?;
        Self::file_fold(tenant, None, &batches)
    }

    /// One page of the stored objects `caller` may see, newest first.
    ///
    /// Files need an explicit `storage:delete` grant, and Card files and
    /// definitions Card read, within its granted families and versions. Both
    /// decisions are audited and either suffices. What the caller may see and
    /// what is still stored are decided inside the one inventory statement,
    /// before the page is cut. One registry statement names the Cards: before
    /// the page for a scoped Card reader, whose Cards narrow it, and after it
    /// for anyone else. Gateway captures and RUM source maps are not listed;
    /// they count only in the measured capacity.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` for a limit outside 1 to 100 or an
    /// undecodable cursor, the permission refusal of a caller with neither
    /// grant, registry unavailability, the errors of [`Self::query`], and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` for a malformed row.
    #[tracing::instrument(skip_all, fields(tenant = %caller.data_tenant_id))]
    pub async fn stored_objects(
        &self,
        caller: &Caller,
        query: &StoredObjectQuery,
    ) -> Result<StoredObjectPage, WyrdError> {
        const OPERATION: &str = "storage.object.list";
        let limit = query.limit.unwrap_or(MAX_STORED_OBJECT_PAGE);
        if !(1..=MAX_STORED_OBJECT_PAGE).contains(&limit) {
            return Err(invalid_query("limit", "limit must be between 1 and 100"));
        }
        let position = PagePosition::decode(query.cursor.as_deref())?;
        let searched_from = position
            .before
            .checked_sub_signed(PAGE_SPAN)
            .ok_or_else(|| invalid_query("cursor", "cursor is out of range"))?;
        let deleted_from = searched_from
            .checked_sub_signed(CLOCK_SLACK)
            .ok_or_else(|| invalid_query("cursor", "cursor is out of range"))?;

        let files = self
            .state
            .authorize(caller, &Permission::storage_delete(), OPERATION, "files");
        let cards = authorize_card_objects(self.state, caller, OPERATION, "cards");
        let files_included = files.is_ok();
        let visible = match (files, cards) {
            (Err(refused), Err(_)) => return Err(refused),
            (Ok(()), Err(_)) => Some(Vec::new()),
            (_, Ok(visible)) => visible,
        };
        let owners = match &visible {
            Some(visible) => Some(self.owners(caller, None, Some(visible)).await?),
            None => None,
        };

        let quoted = |origin: ObjectOrigin| sql_quote_text(origin.as_str());
        let mut scope = Vec::new();
        if files_included {
            scope.push(format!("origin = {}", quoted(ObjectOrigin::FileUpload)));
        }
        let card_origins = format!(
            "origin IN ({}, {})",
            quoted(ObjectOrigin::CardFile),
            quoted(ObjectOrigin::CardEnvelope)
        );
        match &owners {
            None => scope.push(card_origins),
            // ponytail: names every Card a scoped reader may see; record the
            // Card family on inventory rows if grants cover thousands.
            Some(owners) if !owners.cards.is_empty() => {
                let uids: Vec<_> = owners
                    .cards
                    .keys()
                    .map(|uid| sql_quote_text(uid.as_str()))
                    .collect();
                scope.push(format!(
                    "{card_origins} AND {PATH_CARD} IN ({})",
                    uids.join(", ")
                ));
            }
            Some(_) => {}
        }
        let mut page = StoredObjectPage {
            items: Vec::new(),
            searched_from,
            files_included,
            capacity_pending_until: None,
            next_cursor: None,
        };
        if scope.is_empty() {
            return Ok(page);
        }
        let batches = self
            .query(
                caller.data_tenant_id,
                page_sql(&scope.join(" OR "), position.after.as_deref(), limit + 1),
                vec![
                    instant(searched_from),
                    instant(position.before),
                    instant(deleted_from),
                ],
            )
            .await?;
        let mut rows = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                page.capacity_pending_until =
                    optional::<TimestampMicrosecondType>(batch, "last_deleted_at", row)?
                        .map(|at| at_micros(at).map(|at| at + CLOCK_BOUND))
                        .transpose()?;
                rows.extend(ListedRow::decode(caller.data_tenant_id, batch, row)?);
            }
        }
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let owners = if let Some(owners) = owners {
            owners
        } else {
            let uids: BTreeSet<_> = rows.iter().filter_map(|row| row.card.clone()).collect();
            let uids: Vec<_> = uids.into_iter().collect();
            self.owners(caller, Some(&uids), None).await?
        };
        let next = match rows.last() {
            Some(last) if more => Some(PagePosition {
                before: last.object.recorded_at,
                after: Some(last.storage_path.clone()),
            }),
            _ if searched_from > owners.since - CLOCK_SLACK => Some(PagePosition {
                before: searched_from,
                after: None,
            }),
            _ => None,
        };
        page.next_cursor = next.map(|next| next.encode()).transpose()?;
        if let (true, Some(last)) = (more, rows.last()) {
            page.searched_from = last.object.recorded_at;
        }
        page.items = rows
            .into_iter()
            .map(|row| {
                let mut object = row.object;
                if let StoredObjectKind::CardFile { owner, .. }
                | StoredObjectKind::CardDefinition { owner } = &mut object.kind
                {
                    *owner = row.card.and_then(|uid| owners.cards.get(&uid).cloned());
                }
                object
            })
            .collect();
        Ok(page)
    }

    /// The Cards a listing may name, by `uids` or else inside `visible`, and
    /// the tenant's start.
    ///
    /// # Errors
    /// Returns registry unavailability, also for a tenant without a SYSTEM
    /// principal.
    async fn owners(
        &self,
        caller: &Caller,
        uids: Option<&[CardUid]>,
        visible: Option<&[CardPermissionScope]>,
    ) -> Result<ObjectOwners, WyrdError> {
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let owners = object_owners(&mut conn, uids, visible).await?;
        conn.commit().await.map_err(registry_db_error)?;
        owners.ok_or_else(|| WyrdError::registry_unavailable("the tenant has no SYSTEM principal"))
    }

    /// The executed plan of the first listing page over every File of
    /// `tenant` stored before `before`.
    ///
    /// # Errors
    /// Returns the errors of [`Self::query`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn explain_stored_files(
        &self,
        tenant: DataTenantId,
        before: DateTime<Utc>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let scope = format!(
            "origin = {}",
            sql_quote_text(ObjectOrigin::FileUpload.as_str())
        );
        let sql = page_sql(&scope, None, MAX_STORED_OBJECT_PAGE + 1);
        let from = before - PAGE_SPAN;
        let params = vec![instant(from), instant(before), instant(from - CLOCK_SLACK)];
        self.query(tenant, format!("EXPLAIN ANALYZE {sql}"), params)
            .await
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
    /// recorded when `paths` is `None`: its latest before `cutoff`, any other
    /// whose order with that one must still be proven, and any recorded from
    /// `since` on, which an effect past `cutoff` may have overlapped.
    ///
    /// # Errors
    /// Returns the errors of [`Self::effects`].
    pub(super) async fn latest_effects(
        &self,
        tenant: DataTenantId,
        cutoff: DateTime<Utc>,
        since: DateTime<Utc>,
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
            let batches = self
                .query(tenant, sql, vec![instant(cutoff), instant(since)])
                .await?;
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

/// One object a listing page read, before its owner is named.
struct ListedRow {
    /// The backend path, which orders objects stored at one instant.
    storage_path: String,
    /// The owning Card.
    card: Option<CardUid>,
    /// The listed object, without its owner.
    object: StoredObject,
}

impl ListedRow {
    /// Decodes `row` of a [`page_sql`] batch; `None` for the row an empty page
    /// carries.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the row is
    /// malformed, or its path is not `tenant`'s.
    fn decode(
        tenant: DataTenantId,
        batch: &RecordBatch,
        row: usize,
    ) -> Result<Option<Self>, WyrdError> {
        let text = |column: &str| -> Result<Option<String>, WyrdError> {
            let values = batch
                .column_by_name(column)
                .and_then(|values| values.as_string_opt::<i32>())
                .ok_or_else(|| malformed(column))?;
            Ok((!values.is_null(row)).then(|| values.value(row).to_owned()))
        };
        let Some(storage_path) = text("storage_path")? else {
            return Ok(None);
        };
        // The path names a File's upload and digest and a Card object's Card
        // and file, which a record the storage reconciler restored does not
        // repeat.
        let bound = || -> Result<(CardUid, String), WyrdError> {
            let path = tenant_path::validate(&storage_path, tenant)
                .map_err(|_| malformed("storage_path"))?;
            let card = CardUid::new(&path.card_uid).map_err(|_| malformed("storage_path"))?;
            Ok((card, path.relative_path))
        };
        let origin = text("origin")?.and_then(|origin| ObjectOrigin::parse(&origin));
        let (card, kind) = match origin {
            Some(ObjectOrigin::FileUpload) => {
                let path = tenant_path::validate_evidence(&storage_path, tenant).ok();
                let file = path.and_then(|path| {
                    let mut segments = path.full.rsplit('/');
                    Some(StoredObjectKind::File {
                        upload_id: segments.next()?.parse().ok()?,
                        sha256: segments.next()?.to_owned(),
                    })
                });
                (None, file.ok_or_else(|| malformed("storage_path"))?)
            }
            Some(ObjectOrigin::CardFile) => {
                let (card, path) = bound()?;
                (Some(card), StoredObjectKind::CardFile { path, owner: None })
            }
            Some(ObjectOrigin::CardEnvelope) => {
                let (card, _) = bound()?;
                (Some(card), StoredObjectKind::CardDefinition { owner: None })
            }
            _ => return Err(malformed("origin")),
        };
        let size = cell::<Int64Type>(batch, "size_bytes", row)?;
        Ok(Some(Self {
            card,
            object: StoredObject {
                kind,
                content_type: text("content_type")?,
                size_bytes: u64::try_from(size).map_err(|_| malformed("size_bytes"))?,
                recorded_at: at_micros(cell::<TimestampMicrosecondType>(
                    batch,
                    "recorded_at",
                    row,
                )?)?,
            },
            storage_path,
        }))
    }
}

/// The value of `column` in `row`, a primitive of type `T`, or `None` when it
/// is null.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the column is
/// missing or of another type.
fn optional<T: ArrowPrimitiveType>(
    batch: &RecordBatch,
    column: &str,
    row: usize,
) -> Result<Option<T::Native>, WyrdError> {
    batch
        .column_by_name(column)
        .and_then(|values| values.as_primitive_opt::<T>())
        .map(|values| (!values.is_null(row)).then(|| values.value(row)))
        .ok_or_else(|| malformed(column))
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
                recorder: text(batch, "recorder_id", row)?
                    .parse()
                    .map_err(|_| malformed("recorder_id"))?,
                began_at: instant("began_at")?,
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
    use uuid::Uuid;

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
    /// start, planned then bound as Oracle does, and returns its rows.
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
            Field::new("recorder_id", DataType::Utf8, false),
            Field::new(
                "began_at",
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
                Arc::new(StringArray::from(vec![
                    Uuid::nil().to_string();
                    facts.len()
                ])),
                instants(|(_, _, began)| at(began)),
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
    /// objects, and an object's state at a cutoff keeps every effect whose
    /// order still matters: any that its latest may have overlapped, however
    /// long that one took, and any from the given instant on. A replay
    /// collapses, and nothing else, and nothing at or past the cutoff, is
    /// returned.
    ///
    /// # Panics
    /// Panics when a backend, an effect or its start is lost or added.
    #[tokio::test]
    async fn effects_keep_their_backend_and_every_unsettled_state() {
        let fact = |backend, state, size, recorded, began| {
            (
                backend,
                ("t/a", "file_upload", state, size, recorded),
                began,
            )
        };
        let (seven, eight) = ("2026-11-01T07:00:00Z", "2026-11-01T08:00:00Z");
        let (nine, ten) = ("2026-11-01T09:00:00Z", "2026-11-01T10:00:00Z");
        let facts = [
            fact("s3", "completed", 3, eight, eight),
            fact("s3", "completed", 5, nine, nine),
            fact("s3", "completed", 5, nine, nine),
            // Issued just after the write was confirmed, answered much later.
            fact(
                "s3",
                "deleted",
                0,
                "2026-11-01T09:59:59Z",
                "2026-11-01T09:00:02Z",
            ),
            fact("s3", "completed", 9, ten, ten),
            fact("gcs", "completed", 7, seven, seven),
        ];
        let read = async |sql: String, params: [&str; 2]| {
            let mut found = effects(&select(&sql, &params.map(at), &facts).await)
                .expect("rows decode")
                .into_iter()
                .map(|effect| {
                    let backend = effect.backend.to_string();
                    (backend, effect.size_bytes, effect.began_at)
                })
                .collect::<Vec<_>>();
            found.sort();
            found
        };
        let row = |backend: &str, size, began| (backend.to_owned(), size, at(began));
        let latest = latest_effects_sql(" AND storage_path IN ('t/a')");
        let unsettled = [
            row("gcs", 7, seven),
            row("s3", 0, "2026-11-01T09:00:02Z"),
            row("s3", 5, nine),
        ];
        assert_eq!(read(latest.clone(), [ten, ten]).await, unsettled);
        let mut since = unsettled.to_vec();
        since.insert(2, row("s3", 3, eight));
        assert_eq!(read(latest, [ten, eight]).await, since);
        assert_eq!(
            read(EFFECTS_SQL.to_owned(), [seven, "2026-11-01T08:00:01Z"]).await,
            [row("gcs", 7, seven), row("s3", 3, eight)]
        );
    }
}
