//! The server's one owner of `bifrost.storage.objects`, the completed-object
//! inventory.
//!
//! Completion, Card reconciliation, and envelope writes record each object
//! through [`ObjectInventory::record`], which stages the row on the process
//! Scribe outbox and waits, within half the request timeout, for that row's
//! own acknowledgement; no other producer waits on it. Card deletion records
//! one `deleted` row the same way. Card reads never consult it: they serve
//! files from the Card's PostgreSQL manifest. One Card's recorded objects read
//! back through [`ObjectInventory::card_objects`], and one completed
//! verification File resolves through [`ObjectInventory::file_object`], under
//! a SYSTEM principal granted only this table, after the caller's domain
//! authorization; an absent row is retryable readiness, never proof of
//! deletion.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use arrow::array::ArrayRef;
use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::datatypes::{DataType, Decimal128Type, Field, Int64Type, Schema, SchemaRef};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::DomainTable as _;
use vala_bifrost_redux::tables::staged::{Cell, StagedRow};
use vala_bifrost_redux::tables::storage::{INTAKE_ID, ObjectsTable};
pub use vala_bifrost_redux::tables::storage::{ObjectOrigin, ObjectState};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, Sha256Hex};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::registry::{RelativeArtifactPath, StoredArtifactEntry};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_storage::tenant_path::{self, ValidatedPath};

use crate::query::scheduled::ScheduledQueryCaller;
use crate::scribe_outbox::ScribeWrite;
use crate::state::AppState;
use crate::verification::authority::SystemReadAuthority;
use crate::verification::drift::ObservationWindow;
use crate::verification::inputs::TABLE_NOT_FOUND;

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

/// The one schema every staged inventory row shares: the table's fields,
/// then the workload, subject, and run columns Scribe attributes rows by.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = ObjectsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// One object fact to record.
#[derive(Debug, Clone)]
pub struct ObjectFact {
    /// Tenant-qualified stored object path, the object's logical identity.
    pub storage_path: String,
    /// Upload session that completed the object; `None` for an envelope.
    pub upload_id: Option<String>,
    /// Configured storage backend spelling.
    pub backend: String,
    /// Declared SHA-256 as storage's base64; `None` for an envelope or a
    /// deletion.
    pub sha256: Option<String>,
    /// Stored byte length.
    pub size_bytes: i64,
    /// Content type, when known.
    pub content_type: Option<String>,
    /// Server-side-encryption marker, when known.
    pub sse_marker: Option<String>,
    /// Where the object came from.
    pub origin: ObjectOrigin,
    /// Owning Card, stored as the row's `subject_card_uid`.
    pub card_uid: Option<CardUid>,
    /// Card-relative path; `None` for an envelope or deletion.
    pub relative_path: Option<String>,
    /// Completion or deletion.
    pub state: ObjectState,
    /// The logical completion that accepted this object, set only by its
    /// completion owner; `None` for reconciliation, envelopes, and deletions.
    pub intake: Option<ObjectIntake>,
}

/// The stable identity of one accepted object intake.
///
/// Usage accounting counts an object's content once per intake. Every retry
/// of one completion carries the same identity and instant, so its inventory
/// row is identical and travels under one Scribe batch fence
/// ([`Self::batch_key`]), which absorbs the resubmission instead of counting
/// it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectIntake {
    /// The completing upload's id.
    pub id: String,
    /// The completion's durable instant, stamped as the row's `recorded_at`.
    pub accepted_at: DateTime<Utc>,
}

impl ObjectIntake {
    /// The Scribe batch identity every submission of intake `id` carries.
    #[must_use]
    pub fn batch_key(id: &str) -> uuid::Uuid {
        let digest: [u8; 32] = Sha256::new()
            .chain_update(b"wyrd.storage.object-intake.v1\0")
            .chain_update(id.as_bytes())
            .finalize()
            .into();
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }
}

impl ObjectFact {
    /// The deletion of every object of `card_uid`, recorded at its envelope
    /// path so it lanes and dedupes like the Card's other rows.
    pub fn deleted(card_uid: &CardUid, storage_path: String, backend: String) -> Self {
        Self {
            storage_path,
            upload_id: None,
            backend,
            sha256: None,
            size_bytes: 0,
            content_type: None,
            sse_marker: None,
            origin: ObjectOrigin::CardEnvelope,
            card_uid: Some(card_uid.clone()),
            relative_path: None,
            state: ObjectState::Deleted,
            intake: None,
        }
    }

    /// This fact as its staged row, stamped `recorded_at` with its intake's
    /// accepted instant, else now.
    ///
    /// # Errors
    /// Returns an internal error when the digest is not base64 or a value
    /// does not fit its column.
    pub(crate) fn row(&self) -> Result<StagedRow, WyrdError> {
        let sha256 = self
            .sha256
            .as_deref()
            .map(|digest| {
                base64::engine::general_purpose::STANDARD
                    .decode(digest)
                    .map(hex::encode)
                    .map_err(|error| WyrdError::internal(format!("object digest: {error}")))
            })
            .transpose()?;
        let card_uid = self.card_uid.as_ref().map(ToString::to_string);
        let recorded_at = self
            .intake
            .as_ref()
            .map_or_else(Utc::now, |intake| intake.accepted_at);
        let cells = SCHEMA
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                "storage_path" => Cell::text(Some(self.storage_path.as_str())),
                "upload_id" => Cell::text(self.upload_id.as_deref()),
                "backend" => Cell::text(Some(self.backend.as_str())),
                "sha256" => Cell::text(sha256.as_deref()),
                "size_bytes" => Cell::Int(Some(self.size_bytes)),
                "content_type" => Cell::text(self.content_type.as_deref()),
                "sse_marker" => Cell::text(self.sse_marker.as_deref()),
                "origin" => Cell::text(Some(self.origin.as_str())),
                SUBJECT_CARD_UID => Cell::text(card_uid.as_deref()),
                "relative_path" => Cell::text(self.relative_path.as_deref()),
                "state" => Cell::text(Some(self.state.as_str())),
                INTAKE_ID => Cell::text(self.intake.as_ref().map(|intake| intake.id.as_str())),
                "recorded_at" => Cell::Micros(Some(recorded_at.timestamp_micros())),
                // Shared dimensions and the workload and run columns.
                _ => Cell::text(None::<&str>),
            })
            .collect();
        StagedRow::new(Arc::clone(&SCHEMA), cells)
            .map_err(|error| WyrdError::internal(format!("object row: {error}")))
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
    state: &'s AppState,
    /// The tenant SYSTEM principal reads run as, when the caller already
    /// holds it; `None` reads it from the tenant's registry per read.
    system: Option<PrincipalId>,
    /// The tenant SYSTEM read authority reads run under, when the caller
    /// already resolved it; `None` resolves it per read.
    authority: Option<SystemReadAuthority>,
}

impl<'s> ObjectInventory<'s> {
    /// The inventory of `state`.
    pub const fn new(state: &'s AppState) -> Self {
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

    /// Longest an inventory write or read waits: half the request timeout,
    /// so the request ends inside its own deadline.
    fn budget(&self) -> Duration {
        self.state.settings.limits.timeout / 2
    }

    /// Record `facts` for `tenant` under `attribution` and wait for each
    /// row's own Scribe acknowledgement.
    ///
    /// Each row is staged on its own reserved outbox slot, so unreserved
    /// audit traffic cannot shed it; a full reserved share makes the call
    /// wait for a slot instead.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when a row gets no
    /// reserved slot, or is rejected, dropped, or unacknowledged, within
    /// [`Self::budget`];
    /// the outcome is unknown and the caller retries. Returns an internal
    /// error when a fact cannot be projected.
    #[tracing::instrument(skip_all, fields(%tenant, rows = facts.len()))]
    pub async fn record(
        &self,
        tenant: DataTenantId,
        attribution: Attribution,
        facts: &[ObjectFact],
    ) -> Result<(), WyrdError> {
        let outbox = self.state.bifrost.scribe_outbox();
        let deadline = Instant::now() + self.budget();
        let unavailable = || {
            WyrdError::from(BifrostError::WriterUnavailable {
                table: OBJECTS.to_owned(),
            })
        };
        let mut acks = Vec::with_capacity(facts.len());
        for fact in facts {
            let row = fact.row()?;
            let slot = outbox.reserve_until(1, deadline).await.map_err(|full| {
                tracing::warn!(
                    admitted = full.admitted,
                    limit = full.limit,
                    unit = full.unit,
                    "an object inventory write got no reserved slot"
                );
                unavailable()
            })?;
            let (sender, ack) = oneshot::channel();
            slot.stage(
                tenant,
                ScribeWrite::Object {
                    row,
                    attribution,
                    acked: Mutex::new(Some(sender)),
                },
            );
            acks.push(ack);
        }
        let acked =
            tokio::time::timeout_at(deadline.into(), futures_util::future::try_join_all(acks));
        match acked.await {
            Ok(Ok(_)) => Ok(()),
            outcome => {
                tracing::warn!(
                    timed_out = outcome.is_err(),
                    "an object inventory write was not acknowledged"
                );
                Err(unavailable())
            }
        }
    }

    /// Stage `facts` for `tenant` under `attribution` without waiting, for a
    /// producer whose own write never waits, such as a Gateway capture.
    ///
    /// Each row travels like the producer's record: unreserved, so the
    /// outbox may shed it under the same pressure, and a fact that cannot be
    /// projected is logged and dropped.
    pub(crate) fn stage(
        &self,
        tenant: DataTenantId,
        attribution: Attribution,
        facts: &[ObjectFact],
    ) {
        let outbox = self.state.bifrost.scribe_outbox();
        for fact in facts {
            match fact.row() {
                Ok(row) => {
                    // A shed row is counted by the outbox itself.
                    outbox.stage(
                        tenant,
                        ScribeWrite::Object {
                            row,
                            attribution,
                            acked: Mutex::new(None),
                        },
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, "an object inventory fact does not project; it is dropped");
                }
            }
        }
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
                &format!(
                    "{SUBJECT_CARD_UID} = {}",
                    ObservationWindow::text(card_uid.as_str())
                ),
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
                    ObservationWindow::text(ObjectOrigin::FileUpload.as_str()),
                    ObservationWindow::text(&sha256.to_string()),
                    ObservationWindow::text(ObjectState::Deleted.as_str())
                ),
            )
            .await?;
        Self::file_fold(tenant, size_bytes, &batches)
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
    async fn query(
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
            SystemReadAuthority::resolve(self.state, tenant, system, &table)
                .await
                .map_err(|error| unavailable(&error))?
        };
        let query = ScheduledQueryCaller::new(
            self.state.clone(),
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
            Ok(_) => {}
        }
        Ok(batches)
    }

    /// Select one available File object of `size_bytes` from matching rows:
    /// a completed row whose path no deletion names.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is
    /// malformed or its path is not `tenant`'s File object.
    fn file_fold(
        tenant: DataTenantId,
        size_bytes: u64,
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
                } else if u64::try_from(sizes.value(row)).ok() == Some(size_bytes) {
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

/// `at` bound as a microsecond UTC instant.
fn instant(at: DateTime<Utc>) -> QueryParam {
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
    let malformed = |what: &str| {
        tracing::warn!(what, "an object inventory aggregate is malformed");
        WyrdError::from(BifrostError::QueryVisibilityUnavailable)
    };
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
    use arrow::datatypes::TimeUnit;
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

    /// Runs `sql` bound to `params` over `facts` of `(path, origin, state,
    /// size, recorded_at)`, planned then bound as Oracle does, and returns
    /// its totals by origin.
    ///
    /// # Panics
    /// Panics when the fixture cannot be built, or the query does not plan,
    /// bind, run, or fold.
    async fn run(
        sql: &str,
        params: &[DateTime<Utc>],
        facts: &[(&str, &str, &str, i64, &str)],
        value: &str,
    ) -> BTreeMap<ObjectOrigin, u128> {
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
        ]));
        let column = |index: usize| {
            Arc::new(StringArray::from(
                facts
                    .iter()
                    .map(|fact| [fact.0, fact.1, fact.2][index])
                    .collect::<Vec<_>>(),
            )) as ArrayRef
        };
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["local"; facts.len()])),
                column(0),
                column(1),
                column(2),
                Arc::new(Int64Array::from(
                    facts.iter().map(|fact| fact.3).collect::<Vec<_>>(),
                )),
                Arc::new(
                    TimestampMicrosecondArray::from(
                        facts
                            .iter()
                            .map(|fact| at(fact.4).timestamp_micros())
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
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
        let batches = context
            .sql(sql)
            .await
            .expect("plans")
            .with_param_values(bound)
            .expect("binds")
            .collect()
            .await
            .expect("runs");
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
    const FACTS: [(&str, &str, &str, i64, &str); 11] = [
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
    /// replay or a same-instant completion, a replacement counts its new
    /// size, and later objects are not yet stored.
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
    /// a deleted one until its deletion, a replaced one at each size for its
    /// own interval, zero for a same-instant completion and deletion, and
    /// nothing for objects gone before or recorded after.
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
}
