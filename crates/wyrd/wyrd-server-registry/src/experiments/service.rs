//! Experiment tracking behavior shared by HTTP and MCP.
//!
//! [`Tracking`] owns every Run operation for one caller. PostgreSQL
//! coordinates writes: a start, a recording batch, or an end is accepted on
//! the Run's coordination row first, under the row's lock, and only then
//! staged to the six `bifrost.experiments` tables and awaited. A caller that
//! gets no acknowledgement retries with the same idempotency key, which
//! restages the same rows under the same batch identity, so Scribe keeps them
//! once.
//!
//! Bifrost owns every recorded read. A search, a Run, its metric history, its
//! output artifacts, its files, and its registered Cards are what
//! [`HistoryReader`] shows of the six tables plus `bifrost.storage.objects`.
//! No read consults the coordination row, so a Run is absent from reads until
//! its first revision is visible.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arrow::array::RecordBatch;
use arrow::datatypes::Schema;
use base64::Engine as _;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::managed_columns::is_reserved_column;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_queue::json_result::{DEFAULT_MAX_BYTES, JsonResultBuilder};
use wyrd_runtime::Permission;
use wyrd_semver::VersionRange;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    CompareRunsRequest, CompareRunsResponse, ComparedRun, DescriptionChange, EndRunRequest,
    ExperimentSelector, ExperimentSource, HARDWARE_PAGE, HardwareLimitation, HardwareRecording,
    HardwareSample, MAX_PAGE_LIMIT, MetricHistoriesRequest, MetricHistoriesResponse,
    MetricHistoryQuery, MetricPoint, MetricSeriesOutcome, MetricSeriesPage, Page, PageRequest,
    RUN_TABLE_PAGE, RecordArtifact, RecordRunRequest, RecordRunResponse, RunArtifact,
    RunArtifactsQuery, RunCardAssociation, RunFile, RunFilesQuery, RunHardwareRequest, RunQuery,
    RunRecord, RunSort, RunStatus, RunSummary, RunTable, RunTablePreview, RunTablePreviewRequest,
    RunTablesRequest, SortDirection, StartRunRequest, TABLE_OUTPUT_IDENTITY_COLUMNS,
    TABLE_PREVIEW_ROWS,
};
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::metadata::Labels;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::DeclareCardRequest;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam, QueryTerminalOutcome};
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::vala::managed_columns::RUN_ID;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::cards::{
    get_card_by_ref, get_card_by_uid, get_cards_by_uids, get_latest_card_by_range,
};
use wyrd_sql::queries::experiment_runs::{
    ExperimentRunOperation, ExperimentRunRow, NewExperimentRun, accept_experiment_run_operation,
    experiment_run, register_experiment_run, started_experiment_run,
};
use wyrd_sql::row_types::cards::ParsedCardRow;

use super::history::{
    ArtifactRow, ArtifactTarget, FilePage, HistoryOrder, HistoryReader, Interval, MetricRow,
    Operation, OrderBy, RecordedArtifact, RecordedMetric, RecordedRun, Revision, RunCardRow,
    RunHistory, Selection, SeriesPage, SeriesPredicate, SortKey, StoredFile, TablePaths,
};
use crate::cards::resolve::ReactionResources;
use crate::cards::service as cards;
use crate::state::RegistryState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_foundation::registry_db_error;
use wyrd_server_outbox::{ScribeTable, ScribeWrite};

/// One registered Run with its metadata decoded from `wyrd.experiment_runs`.
#[derive(Debug, Clone)]
struct Run {
    /// The registration row.
    row: ExperimentRunRow,
    /// The decoded lifecycle status.
    status: RunStatus,
    /// The decoded current labels.
    labels: Labels,
    /// The decoded hardware limitations.
    hardware_limitations: Vec<HardwareLimitation>,
}

impl Run {
    /// Decode `row`.
    ///
    /// # Errors
    /// Returns an internal error when the stored status, labels, or hardware
    /// limitations are not what this server wrote.
    fn decode(row: ExperimentRunRow) -> Result<Self, WyrdError> {
        let status = RunStatus::parse(&row.status)
            .ok_or_else(|| WyrdError::internal("stored Run status is unknown"))?;
        let labels = serde_json::from_value(row.labels.clone())
            .map_err(|error| WyrdError::internal(format!("stored Run labels: {error}")))?;
        let hardware_limitations = serde_json::from_value(row.hardware_limitations.clone())
            .map_err(|error| {
                WyrdError::internal(format!("stored Run hardware limitations: {error}"))
            })?;
        Ok(Self {
            row,
            status,
            labels,
            hardware_limitations,
        })
    }

    /// The Run's public id.
    fn run_id(&self) -> RunId {
        RunId::from_string(self.row.run_id.to_string())
    }

    /// The identity rows of the operation accepted at `sequence` carry.
    fn operation(&self, sequence: i64) -> Operation<'_> {
        Operation {
            run_id: self.row.run_id,
            experiment_uid: &self.row.experiment_card_uid,
            started_at: self.row.started_at,
            sequence,
        }
    }

    /// The Run's current state as one revision, using the resolved readable
    /// Experiment and optional source Repository identities.
    fn revision(
        &self,
        experiment: &CardRef,
        source_repository: Option<&CardRef>,
        recorded_at: DateTime<Utc>,
    ) -> Revision {
        Revision {
            experiment_name: experiment.name.to_string(),
            experiment_version: experiment.version.to_string(),
            run_name: self.row.run_name.clone(),
            parent_run_id: self.row.parent_run_id,
            status: self.status,
            started_at: self.row.started_at,
            ended_at: self.row.ended_at,
            closed_sequence: self.row.closed_sequence,
            recorded_at,
            description: self.row.description.clone(),
            labels: self.labels.clone(),
            source_repository_uid: self.row.source_repository_uid.clone(),
            source_repository_name: source_repository.map(|repo| repo.name.to_string()),
            source_repository_version: source_repository.map(|repo| repo.version.to_string()),
            source_commit: self.row.source_commit.clone(),
            source_uri: self.row.source_uri.clone(),
            source_dirty: self.row.source_dirty,
            hardware_enabled: self.row.hardware_enabled,
            hardware_limitations: self.hardware_limitations.clone(),
        }
    }

    /// The row recording `revision` as the revision of `sequence`.
    ///
    /// # Errors
    /// Returns an internal error when the row cannot be built.
    fn staged(&self, sequence: i64, revision: &Revision) -> Result<RecordBatch, WyrdError> {
        self.operation(sequence).revision(revision)
    }
}

/// The exact reference of the registered Card `row`, with its UID.
fn card_ref(row: &ParsedCardRow) -> CardRef {
    CardRef {
        kind: row.kind.clone(),
        name: row.name.clone(),
        version: row.version.clone(),
        uid: Some(row.card_uid.clone()),
    }
}

/// The exact reference a recorded row names by readable identity and UID.
///
/// # Errors
/// Returns an internal error when the recorded identity is malformed.
fn exact(kind: CardKind, name: &str, version: &str, uid: &str) -> Result<CardRef, WyrdError> {
    let malformed = || WyrdError::internal("a recorded Card identity is malformed");
    Ok(CardRef {
        kind,
        name: name.parse().map_err(|_| malformed())?,
        version: version.parse().map_err(|_| malformed())?,
        uid: Some(uid.parse().map_err(|_| malformed())?),
    })
}

/// `metric` as a public point.
fn point(metric: &RecordedMetric) -> MetricPoint {
    MetricPoint {
        name: metric.name.clone(),
        value: metric.value,
        step: metric.step,
        timestamp: metric.observed_at,
        recorded_at: metric.recorded_at,
    }
}

impl RunCardRow {
    /// The exact Card this row names.
    ///
    /// # Errors
    /// Returns an internal error when the recorded identity is malformed.
    fn card(&self) -> Result<CardRef, WyrdError> {
        let kind = CardKind::from_wire_name(&self.card_kind)
            .ok_or_else(|| WyrdError::internal("a recorded Card kind is unknown"))?;
        exact(kind, &self.card_name, &self.card_version, &self.card_uid)
    }
}

/// SHA-256 of `value`'s JSON, as hex: the content identity of one request.
///
/// # Errors
/// Returns an internal error when the value does not serialize.
fn digest(value: &impl Serialize) -> Result<String, WyrdError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| WyrdError::internal(format!("request hash: {error}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// `run_id` as the UUID Runs are registered under.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` when it is not a UUID, since
/// no Run has such an id.
fn run_uuid(run_id: &RunId) -> Result<Uuid, WyrdError> {
    Uuid::parse_str(run_id.as_str())
        .map_err(|_| WyrdError::experiment_run_not_found(run_id.as_str()))
}

/// The refusal of a write or resume of the ended Run `run`.
fn closed(run: &Run) -> WyrdError {
    WyrdError::ExperimentRunClosed {
        message: format!("the Run ended {}; start a new Run", run.row.status),
        details: serde_json::json!({ "run_id": run.row.run_id, "status": run.row.status }),
    }
}

/// The refusal of an idempotency key reused with other content.
fn request_conflict(key: Uuid) -> WyrdError {
    WyrdError::ExperimentRequestConflict {
        message: "the idempotency key was already used with different content".to_owned(),
        details: serde_json::json!({ "idempotency_key": key }),
    }
}

/// An opaque page cursor holding `position`.
///
/// # Errors
/// Returns an internal error when the position does not serialize.
fn cursor(position: &impl Serialize) -> Result<String, WyrdError> {
    let bytes = serde_json::to_vec(position)
        .map_err(|error| WyrdError::internal(format!("page cursor: {error}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The position the page cursor `cursor` holds.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the cursor was not
/// returned by this read.
fn position<T: serde::de::DeserializeOwned>(cursor: &str) -> Result<T, WyrdError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| {
            WyrdError::experiment_invalid_input("cursor", "is not a cursor this read returned")
        })
}

/// Where a Run file page ended: the listing it belongs to and its last
/// file's order key.
#[derive(Debug, Serialize, Deserialize)]
struct FilePosition {
    /// Content hash of the Run, search, path prefix, and content-type
    /// prefix the listing read.
    query: String,
    /// Run-relative path of the previous page's last file.
    path: String,
    /// Output path of the previous page's last file.
    output_path: String,
}

/// Where a search page ended: the query it belongs to and the sorted value
/// and Run of its last item.
#[derive(Debug, Serialize, Deserialize)]
struct SearchPosition {
    /// Content hash of the query without its paging.
    query: String,
    /// The exact Experiment version the first page selected, when the query
    /// names an Experiment.
    experiment: Option<String>,
    /// Sorted value of the previous page's last Run, at its exact
    /// precision; absent when it has none.
    value: Option<SortKey>,
    /// Last Run of the previous page.
    after: Uuid,
}

/// Where a metric history page ended: the read it belongs to and the order
/// keys of its last observation.
#[derive(Debug, Serialize, Deserialize)]
struct HistoryPosition {
    /// Content hash of the Run, metric and query without its paging.
    query: String,
    /// The order keys of the previous page's last observation.
    after: [i64; 4],
}

/// The content identity of `query`'s read of `run_id`'s metric `name`,
/// without its paging, and the order keys its cursor continues after.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed cursor or one
/// of another read.
fn history_position(
    run_id: &RunId,
    name: &str,
    query: &MetricHistoryQuery,
) -> Result<(String, Option<[i64; 4]>), WyrdError> {
    let identity = digest(&(
        run_id,
        name,
        MetricHistoryQuery {
            cursor: None,
            limit: None,
            ..query.clone()
        },
    ))?;
    let Some(cursor) = &query.cursor else {
        return Ok((identity, None));
    };
    let position: HistoryPosition = position(cursor)?;
    if position.query != identity {
        return Err(WyrdError::experiment_invalid_input(
            "cursor",
            "belongs to another read",
        ));
    }
    Ok((identity, Some(position.after)))
}

/// The first `size` of `points` and, when more were read, the cursor of the
/// read `identity` after the last of them.
///
/// # Errors
/// Returns an internal error when the cursor cannot be encoded.
fn history_page(
    mut points: Vec<RecordedMetric>,
    size: usize,
    identity: String,
    order: HistoryOrder,
) -> Result<(Vec<MetricPoint>, Option<String>), WyrdError> {
    let more = points.len() > size;
    points.truncate(size);
    let next_cursor = match points.last() {
        Some(last) if more => Some(cursor(&HistoryPosition {
            query: identity,
            after: order.key(last),
        })?),
        _ => None,
    };
    Ok((points.iter().map(point).collect(), next_cursor))
}

/// Where `cursor` continues a listing of `run_id`: the position it holds
/// beside the Run it was returned for.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed cursor or one
/// of another Run.
fn run_position<T: serde::de::DeserializeOwned>(
    run_id: &RunId,
    cursor: Option<&str>,
) -> Result<Option<T>, WyrdError> {
    let Some((run, after)) = cursor.map(position::<(String, T)>).transpose()? else {
        return Ok(None);
    };
    if run != run_id.as_str() {
        return Err(WyrdError::experiment_invalid_input(
            "cursor",
            "belongs to another Run",
        ));
    }
    Ok(Some(after))
}

/// The indices of `schema`'s columns an output table's author declared,
/// leaving out the identity columns Wyrd adds to every output row.
fn authored_columns(schema: &Schema) -> Vec<usize> {
    let managed =
        |name: &str| is_reserved_column(name) || TABLE_OUTPUT_IDENTITY_COLUMNS.contains(&name);
    (0..schema.fields().len())
        .filter(|index| !managed(schema.field(*index).name()))
        .collect()
}

/// `runs` in full, in order: their parameters, latest metrics, registered
/// Cards and hardware state, each read once for all of them.
///
/// # Errors
/// Returns the query error when a read fails and an internal error when a
/// recorded identity is malformed.
async fn records(
    reader: &HistoryReader,
    runs: Vec<RecordedRun>,
) -> Result<Vec<RunRecord>, WyrdError> {
    if runs.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = runs.iter().map(|run| run.run_id).collect();
    let starts: Vec<(Uuid, DateTime<Utc>)> = runs
        .iter()
        .map(|run| (run.run_id, run.revision.started_at))
        .collect();
    let mut histories = reader.histories(&ids, Interval::default()).await?;
    let mut run_cards = reader.run_cards(&starts).await?;
    let mut measurements = reader.hardware_measurements(&ids).await?;
    runs.into_iter()
        .map(|run| {
            let history = histories.remove(&run.run_id).unwrap_or_default();
            let summary = Tracking::summarize(&run, &history)?;
            let mut cards: Vec<RunCardAssociation> = Vec::new();
            for row in run_cards.remove(&run.run_id).unwrap_or_default() {
                let association = RunCardAssociation { card: row.card()? };
                if !cards.contains(&association) {
                    cards.push(association);
                }
            }
            Ok(RunRecord {
                summary,
                cards,
                hardware: HardwareRecording {
                    enabled: run.revision.hardware_enabled,
                    measurements: measurements.remove(&run.run_id).unwrap_or_default(),
                    limitations: run.revision.hardware_limitations,
                },
            })
        })
        .collect()
}

/// Experiment tracking for one caller.
pub struct Tracking<'a> {
    /// Process state: the registry, the Scribe outbox, and the query plane.
    state: &'a RegistryState,
    /// The authenticated caller every operation is authorized and recorded
    /// for.
    caller: &'a Caller,
}

impl<'a> Tracking<'a> {
    /// Tracking for `caller` through `state`.
    #[must_use]
    pub const fn new(state: &'a RegistryState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// Authorize and audit `required` for `operation` on `resource`.
    ///
    /// # Errors
    /// Returns the permission denial.
    fn authorize(
        &self,
        required: &Permission,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        self.state
            .authorize(self.caller, required, operation, resource)
    }

    /// A transaction in the caller's tenant.
    ///
    /// # Errors
    /// Returns registry unavailability.
    async fn conn(&self) -> Result<TenantConn<'a>, WyrdError> {
        self.state
            .registry_tenant_conn(self.caller.data_tenant_id)
            .await
    }

    /// The registered Run `run_id`, locked for the transaction when
    /// `for_update`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` when the tenant has no
    /// such Run, and registry errors.
    async fn load(
        conn: &mut TenantConn<'_>,
        run_id: &RunId,
        for_update: bool,
    ) -> Result<Run, WyrdError> {
        let row = experiment_run(conn, run_uuid(run_id)?, for_update)
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| WyrdError::experiment_run_not_found(run_id.as_str()))?;
        Run::decode(row)
    }

    /// Resolve the readable Experiment and optional source Repository Cards
    /// of `run` from the registry.
    ///
    /// # Errors
    /// Returns registry errors or an internal error when a stored UID is
    /// malformed.
    async fn resolve_run_cards(
        conn: &mut TenantConn<'_>,
        run: &Run,
    ) -> Result<(CardRef, Option<CardRef>), WyrdError> {
        let exp_uid: CardUid = run
            .row
            .experiment_card_uid
            .parse()
            .map_err(|_| WyrdError::internal("stored experiment_card_uid is malformed"))?;
        let experiment = card_ref(&get_card_by_uid(conn, &exp_uid).await?);
        let source_repo = match &run.row.source_repository_uid {
            Some(uid) => {
                let repo_uid: CardUid = uid.parse().map_err(|_| {
                    WyrdError::internal("stored source_repository_uid is malformed")
                })?;
                Some(card_ref(&get_card_by_uid(conn, &repo_uid).await?))
            }
            None => None,
        };
        Ok((experiment, source_repo))
    }

    /// The registered Card at the exact reference `card`, which must be of
    /// `kind` when one is required, after the caller's read of it is
    /// authorized and audited as `operation`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` for a
    /// Card of another kind or a UID that is another Card's, the permission
    /// denial, and registry errors including not-found.
    async fn linked(
        &self,
        conn: &mut TenantConn<'_>,
        (field, card): (&str, &CardRef),
        kind: Option<CardKind>,
        operation: &str,
    ) -> Result<ParsedCardRow, WyrdError> {
        if kind.is_some_and(|kind| kind != card.kind) {
            return Err(WyrdError::experiment_invalid_input(
                field,
                format!("is a {} Card", card.kind.wire_name()),
            ));
        }
        let row = get_card_by_ref(conn, card.kind.clone(), &card.name, &card.version).await?;
        if row.card_blob_uri.is_none() {
            return Err(WyrdError::registry_card_not_found(
                "Card is not available until its immutable blob is active",
            ));
        }
        if card.uid.as_ref().is_some_and(|uid| uid != &row.card_uid) {
            return Err(WyrdError::experiment_invalid_input(
                field,
                "its UID is not the UID of the Card at that reference",
            ));
        }
        self.authorize(
            &Permission::card_read(),
            operation,
            &format!("card:{}", row.card_uid),
        )?;
        Ok(row)
    }

    /// The exact Experiment `selector` names for a start keyed `key`: an
    /// exact reference as given, or the latest Active version of a name,
    /// declared through ordinary Card declaration when the name has none.
    ///
    /// # Errors
    /// Returns the errors of [`Self::linked`] for an exact reference, and
    /// the declaration's errors when a missing name cannot be declared.
    async fn experiment(
        &self,
        selector: &ExperimentSelector,
        key: Uuid,
    ) -> Result<CardRef, WyrdError> {
        let name = match selector {
            ExperimentSelector::Exact(card) => {
                let mut conn = self.conn().await?;
                let row = self
                    .linked(
                        &mut conn,
                        ("experiment", card),
                        Some(CardKind::Experiment),
                        "experiment.run.start",
                    )
                    .await?;
                return Ok(card_ref(&row));
            }
            ExperimentSelector::Name(name) => name,
        };
        if let Some(latest) = self.latest(name).await? {
            return Ok(latest);
        }
        let request: DeclareCardRequest = serde_json::from_value(serde_json::json!({
            "submissions": [{
                "apiVersion": "wyrd/v1",
                "kind": "Experiment",
                "metadata": { "name": name },
                "spec": {},
                "artifacts": [],
            }],
        }))
        .map_err(|error| WyrdError::internal(format!("Experiment declaration: {error}")))?;
        let declaration = format!("experiment-run-start-{key}");
        let declared = cards::declare_card(
            self.state,
            self.caller,
            &declaration,
            request,
            ReactionResources::default(),
        )
        .await?;
        let uid = declared
            .root
            .uid
            .ok_or_else(|| WyrdError::internal("a declared Experiment has a UID"))?;
        let outcome = cards::complete_card(self.state, self.caller, &uid, &declaration).await?;
        Ok(outcome.card_ref)
    }

    /// The latest Active Experiment named `name`, if the tenant has one.
    ///
    /// # Errors
    /// Returns registry errors other than not-found.
    async fn latest(&self, name: &CardName) -> Result<Option<CardRef>, WyrdError> {
        let mut conn = self.conn().await?;
        let range = VersionRange::default();
        match get_latest_card_by_range(&mut conn, CardKind::Experiment, name, &range).await {
            Ok(row) => Ok(Some(card_ref(&row))),
            Err(WyrdError::RegistryCardNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stage `writes`, the rows the operation `sequence` of `run` records,
    /// and wait for each table's own Scribe acknowledgement.
    ///
    /// Each table's rows are one batch whose identity the Run and sequence
    /// derive, so staging an accepted operation again changes nothing.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when a batch gets
    /// no reserved slot or no acknowledgement within half the request
    /// timeout; the caller retries the same request.
    async fn stage(
        &self,
        run: &Run,
        sequence: i64,
        writes: Vec<(ScribeTable, RecordBatch)>,
    ) -> Result<(), WyrdError> {
        let unavailable = |table: ScribeTable| {
            WyrdError::from(BifrostError::WriterUnavailable {
                table: table.fqn().to_owned(),
            })
        };
        let mut identity = Sha256::new();
        identity.update(run.row.run_id.as_bytes());
        identity.update(sequence.to_le_bytes());
        let identity: [u8; 32] = identity.finalize().into();
        let mut batch = [0_u8; 16];
        batch.copy_from_slice(&identity[..16]);
        let batch = Uuid::from_bytes(batch);

        let outbox = self.state.bifrost.scribe_outbox();
        let deadline = Instant::now() + self.state.settings.limits.timeout / 2;
        let mut acks = Vec::with_capacity(writes.len());
        for (table, rows) in writes {
            if rows.num_rows() == 0 {
                continue;
            }
            let slot = outbox.reserve_until(1, deadline).await.map_err(|full| {
                tracing::warn!(
                    admitted = full.admitted,
                    limit = full.limit,
                    "an experiment record got no reserved slot"
                );
                unavailable(table)
            })?;
            let (sender, ack) = oneshot::channel();
            slot.stage(
                self.caller.data_tenant_id,
                ScribeWrite::FencedRows {
                    table,
                    batch,
                    rows,
                    attribution: self.caller.attribution(),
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
                    run_id = %run.row.run_id,
                    sequence,
                    timed_out = outcome.is_err(),
                    "an experiment record was not acknowledged"
                );
                Err(unavailable(ScribeTable::ExperimentRuns))
            }
        }
    }

    /// The public summary of `run` with `history`, its exact Cards named by
    /// the readable identity its revision recorded.
    ///
    /// # Errors
    /// Returns an internal error when a recorded identity is malformed.
    fn summarize(run: &RecordedRun, history: &RunHistory) -> Result<RunSummary, WyrdError> {
        let revision = &run.revision;
        let repository = match (
            &revision.source_repository_uid,
            &revision.source_repository_name,
            &revision.source_repository_version,
        ) {
            (Some(uid), Some(name), Some(version)) => {
                Some(exact(CardKind::Repository, name, version, uid)?)
            }
            _ => None,
        };
        let source = ExperimentSource {
            repository,
            commit: revision.source_commit.clone(),
            uri: revision.source_uri.clone(),
            dirty: revision.source_dirty,
        };
        Ok(RunSummary {
            run_id: RunId::from_string(run.run_id.to_string()),
            experiment_ref: exact(
                CardKind::Experiment,
                &revision.experiment_name,
                &revision.experiment_version,
                &run.experiment_uid,
            )?,
            run_name: revision.run_name.clone(),
            parent_run_id: revision
                .parent_run_id
                .map(|parent| RunId::from_string(parent.to_string())),
            status: revision.status,
            started_at: revision.started_at,
            ended_at: revision.ended_at,
            description: revision.description.clone(),
            labels: revision.labels.clone(),
            parameters: history.parameters.clone(),
            metrics: history.latest.iter().map(point).collect(),
            source: (source != ExperimentSource::default()).then_some(source),
        })
    }

    /// The summary a write of `run` answers with: the state its
    /// coordination accepted, with what Bifrost already shows of its
    /// history.
    ///
    /// # Errors
    /// Returns the errors of [`HistoryReader::open`] and its reads.
    async fn acknowledged(&self, run: &Run, revision: Revision) -> Result<RunSummary, WyrdError> {
        let reader = HistoryReader::open(self.state, self.caller.data_tenant_id).await?;
        let id = [run.row.run_id];
        let history = reader
            .histories(&id, Interval::default())
            .await?
            .remove(&run.row.run_id)
            .unwrap_or_default();
        Self::accepted(run, revision, &history)
    }

    /// The summary of the state `run`'s coordination accepted, with
    /// `history`.
    ///
    /// # Errors
    /// Returns an internal error when the accepted state is malformed.
    fn accepted(
        run: &Run,
        revision: Revision,
        history: &RunHistory,
    ) -> Result<RunSummary, WyrdError> {
        let accepted = RecordedRun {
            run_id: run.row.run_id,
            experiment_uid: run.row.experiment_card_uid.clone(),
            revision,
        };
        Self::summarize(&accepted, history)
    }

    /// Start one fresh Run in the Experiment `request` selects.
    ///
    /// A repeated start with the same key returns the Run the first one
    /// registered.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid request or
    /// a parent in another Experiment, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`
    /// for a missing parent, `WYRD_EXPERIMENT_409_RUN_CLOSED` for an ended
    /// parent, `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` for a reused key with
    /// other content, the permission denial, registry errors, and the
    /// retryable errors of [`Self::stage`].
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.start"))]
    pub async fn start(&self, request: &StartRunRequest) -> Result<RunSummary, WyrdError> {
        request.validate()?;
        self.authorize(
            &Permission::card_write(),
            "experiment.run.start",
            "experiments",
        )?;
        let hash = digest(request)?;
        let key = request.idempotency_key;

        let mut conn = self.conn().await?;
        let started = started_experiment_run(&mut conn, key)
            .await
            .map_err(registry_db_error)?;
        if let Some(row) = started {
            let run = Run::decode(row)?;
            if run.row.start_hash != hash {
                conn.commit().await.map_err(registry_db_error)?;
                return Err(request_conflict(key));
            }
            let (experiment, source_repo) = Self::resolve_run_cards(&mut conn, &run).await?;
            conn.commit().await.map_err(registry_db_error)?;
            let revision = run.revision(&experiment, source_repo.as_ref(), run.row.started_at);
            // Only a Run nothing was recorded on is still its first revision.
            if run.row.run_sequence == 0 {
                let staged = run.staged(0, &revision)?;
                self.stage(&run, 0, vec![(ScribeTable::ExperimentRuns, staged)])
                    .await?;
            }
            return self.acknowledged(&run, revision).await;
        }
        conn.commit().await.map_err(registry_db_error)?;

        let experiment = self.experiment(&request.experiment, key).await?;
        let experiment_uid = experiment
            .uid
            .as_ref()
            .ok_or_else(|| WyrdError::internal("a resolved Experiment has a UID"))?
            .to_string();
        let mut conn = self.conn().await?;
        let mut source_repo: Option<CardRef> = None;
        if let Some(repository) = request
            .source
            .as_ref()
            .and_then(|source| source.repository.as_ref())
        {
            let row = self
                .linked(
                    &mut conn,
                    ("source.repository", repository),
                    Some(CardKind::Repository),
                    "experiment.run.start",
                )
                .await?;
            source_repo = Some(card_ref(&row));
        }
        let parent = match &request.parent_run_id {
            Some(parent) => {
                let parent = Self::load(&mut conn, parent, false).await?;
                if parent.status.is_terminal() {
                    return Err(closed(&parent));
                }
                if parent.row.experiment_card_uid != experiment_uid {
                    return Err(WyrdError::experiment_invalid_input(
                        "parent_run_id",
                        "the parent Run belongs to another Experiment version",
                    ));
                }
                Some(parent.row.run_id)
            }
            None => None,
        };
        let labels_json = serde_json::to_value(&request.labels)
            .map_err(|error| WyrdError::internal(format!("Run labels: {error}")))?;
        let source_repo_uid = source_repo
            .as_ref()
            .and_then(|repo| repo.uid.as_ref())
            .map(ToString::to_string);
        let (row, _) = register_experiment_run(
            &mut conn,
            NewExperimentRun {
                run_id: Uuid::now_v7(),
                start_key: key,
                start_hash: &hash,
                experiment_card_uid: &experiment_uid,
                parent_run_id: parent,
                run_name: request.run_name.as_deref(),
                description: request.description.as_deref(),
                labels: &labels_json,
                source_repository_uid: source_repo_uid.as_deref(),
                source_commit: request
                    .source
                    .as_ref()
                    .and_then(|source| source.commit.as_deref()),
                source_uri: request
                    .source
                    .as_ref()
                    .and_then(|source| source.uri.as_deref()),
                source_dirty: request.source.as_ref().and_then(|source| source.dirty),
            },
        )
        .await
        .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let run = Run::decode(row)?;
        if run.row.start_hash != hash {
            return Err(request_conflict(key));
        }
        let revision = run.revision(&experiment, source_repo.as_ref(), run.row.started_at);
        let staged = run.staged(0, &revision)?;
        self.stage(&run, 0, vec![(ScribeTable::ExperimentRuns, staged)])
            .await?;
        Self::accepted(&run, revision, &RunHistory::default())
    }

    /// Continue the unfinished Run `run_id`: the next writer of a Run whose
    /// previous writer stopped.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown Run,
    /// `WYRD_EXPERIMENT_409_RUN_CLOSED` for an ended one, the permission
    /// denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.resume", %run_id))]
    pub async fn resume(&self, run_id: &RunId) -> Result<RunSummary, WyrdError> {
        self.authorize(
            &Permission::card_write(),
            "experiment.run.resume",
            &format!("run:{run_id}"),
        )?;
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, false).await?;
        if run.status.is_terminal() {
            conn.commit().await.map_err(registry_db_error)?;
            return Err(closed(&run));
        }
        let (experiment, source_repo) = Self::resolve_run_cards(&mut conn, &run).await?;
        conn.commit().await.map_err(registry_db_error)?;
        let revision = run.revision(&experiment, source_repo.as_ref(), Utc::now());
        self.acknowledged(&run, revision).await
    }

    /// Record one batch on the running Run `run_id`.
    ///
    /// The batch is accepted as a whole or not at all. Repeating it with
    /// the same key and content records nothing twice.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid batch;
    /// `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`;
    /// `WYRD_EXPERIMENT_409_RUN_CLOSED` once the Run ended;
    /// `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` for a reused key with other
    /// content; the permission denial; registry errors; and the retryable
    /// errors of [`Self::stage`].
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.record", %run_id))]
    pub async fn record(
        &self,
        run_id: &RunId,
        request: &RecordRunRequest,
    ) -> Result<RecordRunResponse, WyrdError> {
        request.validate()?;
        self.authorize(
            &Permission::card_write(),
            "experiment.run.record",
            &format!("run:{run_id}"),
        )?;
        let hash = digest(request)?;
        let now = Utc::now();
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, true).await?;
        let replay = run.row.last_request_key == request.idempotency_key;
        if replay && run.row.last_request_hash != hash {
            return Err(request_conflict(request.idempotency_key));
        }
        if !replay && run.status.is_terminal() {
            return Err(closed(&run));
        }
        let card_rows = self.linked_cards(&mut conn, &request.cards, now).await?;
        let artifact_rows = self
            .validated_artifacts(&request.artifacts, replay, now)
            .await?;

        let metadata_changed = !request.labels.is_empty()
            || !request.description.is_keep()
            || request.hardware.is_some();

        let run = if replay {
            run
        } else {
            let mut labels = run.labels.clone();
            labels.extend(request.labels.clone());
            let description = match &request.description {
                DescriptionChange::Keep => run.row.description.clone(),
                DescriptionChange::Clear => None,
                DescriptionChange::Set(description) => Some(description.clone()),
            };
            let (hardware_enabled, hardware_limitations) = match &request.hardware {
                Some(hardware) => (hardware.enabled, hardware.limitations.clone()),
                None => (run.row.hardware_enabled, run.hardware_limitations.clone()),
            };
            let labels_json = serde_json::to_value(&labels)
                .map_err(|error| WyrdError::internal(format!("Run labels: {error}")))?;
            let limitations_json =
                serde_json::to_value(&hardware_limitations).map_err(|error| {
                    WyrdError::internal(format!("Run hardware limitations: {error}"))
                })?;
            let row = accept_experiment_run_operation(
                &mut conn,
                run.row.run_id,
                ExperimentRunOperation {
                    key: request.idempotency_key,
                    hash: &hash,
                    description: description.as_deref(),
                    labels: &labels_json,
                    hardware_enabled,
                    hardware_limitations: &limitations_json,
                    ended: None,
                },
            )
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| closed(&run))?;
            Run::decode(row)?
        };
        let revision = if metadata_changed {
            let (experiment, source_repo) = Self::resolve_run_cards(&mut conn, &run).await?;
            Some(run.revision(&experiment, source_repo.as_ref(), now))
        } else {
            None
        };
        conn.commit().await.map_err(registry_db_error)?;

        let sequence = run.row.run_sequence;
        let operation = run.operation(sequence);
        let metrics = request
            .metrics
            .iter()
            .map(|metric| {
                Ok(MetricRow {
                    metric,
                    observed_at: metric.timestamp().ok_or_else(|| {
                        WyrdError::experiment_invalid_input("metrics", "a metric has no timestamp")
                    })?,
                })
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let mut seen_params = HashSet::new();
        let parameters: Vec<_> = request
            .parameters
            .iter()
            .filter(|parameter| seen_params.insert(parameter.name()))
            .collect();
        let mut writes = vec![
            (
                ScribeTable::ExperimentParameters,
                operation.parameters(&parameters)?,
            ),
            (
                ScribeTable::ExperimentArtifacts,
                operation.artifacts(&artifact_rows)?,
            ),
            (
                ScribeTable::ExperimentRunCards,
                operation.run_cards(&card_rows)?,
            ),
            (ScribeTable::ExperimentMetrics, operation.metrics(&metrics)?),
            (
                ScribeTable::ExperimentHardware,
                operation.hardware(&request.hardware_measurements)?,
            ),
        ];
        if let Some(revision) = &revision {
            writes.push((ScribeTable::ExperimentRuns, run.staged(sequence, revision)?));
        }
        self.stage(&run, sequence, writes).await?;
        Ok(RecordRunResponse {
            run_id: run.run_id(),
            sequence,
        })
    }

    /// Validate each artifact reference in `artifacts`: file paths must
    /// belong to the caller's tenant and be read-authorized; table
    /// references must name a registered `bifrost.datasets` table with the
    /// matching UID.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT`, permission denials, or
    /// `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`.
    async fn validated_artifacts(
        &self,
        artifacts: &[RecordArtifact],
        replay: bool,
        recorded_at: DateTime<Utc>,
    ) -> Result<Vec<ArtifactRow>, WyrdError> {
        let mut rows = Vec::with_capacity(artifacts.len());
        for artifact in artifacts {
            let target = match artifact {
                RecordArtifact::File { storage_path, .. } => {
                    let validated = wyrd_storage::tenant_path::validate(
                        storage_path,
                        self.caller.data_tenant_id,
                    )
                    .map_err(|_| {
                        WyrdError::experiment_invalid_input(
                            "artifacts.storage_path",
                            "storage_path is not a valid tenant object path",
                        )
                    })?;
                    self.authorize(
                        &Permission::card_read(),
                        "experiment.run.link",
                        &format!("card:{}", validated.card_uid),
                    )?;
                    ArtifactTarget::File {
                        storage_path: storage_path.clone(),
                    }
                }
                RecordArtifact::Table {
                    path,
                    table_uid,
                    table_name,
                } => {
                    if !replay {
                        self.registered_output(path, table_uid, table_name).await?;
                    }
                    ArtifactTarget::Table {
                        table_uid: table_uid.clone(),
                        table_name: table_name.clone(),
                    }
                }
            };
            rows.push(ArtifactRow {
                path: artifact.path().to_owned(),
                target,
                recorded_at,
            });
        }
        Ok(rows)
    }

    /// Check that `(table_uid, table_name)` names a table the tenant
    /// registered in `bifrost.datasets` under that identity.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a name outside
    /// `bifrost.datasets`, an unregistered table, or another table's
    /// identity, and `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when the
    /// catalog cannot be read, so the caller retries.
    async fn registered_output(
        &self,
        path: &str,
        table_uid: &str,
        table_name: &str,
    ) -> Result<(), WyrdError> {
        let refused = || {
            WyrdError::experiment_invalid_input(
                "artifacts.table_uid",
                format!(
                    "output {path} names no table the tenant registered as {table_name} with that identity"
                ),
            )
        };
        let table = TableRef::parse_fqn(table_name)
            .filter(|table| table.namespace == BifrostNamespace::Datasets)
            .ok_or_else(refused)?;
        let registered = SystemReadAuthority::table_uid(
            &self.state.bifrost,
            &self.state.postgres,
            self.caller.data_tenant_id,
            &table,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, "an output binding cannot be checked");
            WyrdError::from(BifrostError::WriterUnavailable {
                table: table_name.to_owned(),
            })
        })?;
        match registered {
            Some(uid) if Uuid::parse_str(table_uid).ok() == Some(uid) => Ok(()),
            _ => Err(refused()),
        }
    }

    /// Resolve and authorize each registered Card in `cards`.
    ///
    /// # Errors
    /// Returns the errors of [`Self::linked`].
    async fn linked_cards(
        &self,
        conn: &mut TenantConn<'_>,
        cards: &[CardRef],
        recorded_at: DateTime<Utc>,
    ) -> Result<Vec<RunCardRow>, WyrdError> {
        let mut rows = Vec::with_capacity(cards.len());
        for card in cards {
            let resolved = self
                .linked(conn, ("cards", card), None, "experiment.run.link")
                .await?;
            rows.push(RunCardRow {
                card_uid: resolved.card_uid.to_string(),
                card_kind: resolved.kind.wire_name().to_owned(),
                card_name: resolved.name.to_string(),
                card_version: resolved.version.to_string(),
                recorded_at,
            });
        }
        Ok(rows)
    }

    /// End the Run `run_id` with the terminal status `request` names.
    ///
    /// Ending an ended Run with the same status again is accepted and
    /// changes nothing.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a non-terminal
    /// status, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// `WYRD_EXPERIMENT_409_STATUS_CONFLICT` when the Run ended with another
    /// status, the permission denial, registry errors, and the retryable
    /// errors of [`Self::stage`].
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.end", %run_id))]
    pub async fn end(
        &self,
        run_id: &RunId,
        request: &EndRunRequest,
    ) -> Result<RunSummary, WyrdError> {
        request.validate()?;
        self.authorize(
            &Permission::card_write(),
            "experiment.run.end",
            &format!("run:{run_id}"),
        )?;
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, true).await?;
        let run = if run.status.is_terminal() {
            if run.status != request.status {
                return Err(WyrdError::ExperimentStatusConflict {
                    message: format!("the Run already ended {}", run.row.status),
                    details: serde_json::json!({
                        "run_id": run.row.run_id,
                        "status": run.row.status,
                    }),
                });
            }
            run
        } else {
            let row = accept_experiment_run_operation(
                &mut conn,
                run.row.run_id,
                ExperimentRunOperation {
                    key: request.idempotency_key,
                    hash: &digest(request)?,
                    description: run.row.description.as_deref(),
                    labels: &run.row.labels,
                    hardware_enabled: run.row.hardware_enabled,
                    hardware_limitations: &run.row.hardware_limitations,
                    ended: Some(request.status.as_str()),
                },
            )
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| closed(&run))?;
            Run::decode(row)?
        };
        let (experiment, source_repo) = Self::resolve_run_cards(&mut conn, &run).await?;
        conn.commit().await.map_err(registry_db_error)?;
        let sequence = run.row.run_sequence;
        let recorded_at = run.row.ended_at.unwrap_or_else(Utc::now);
        let revision = run.revision(&experiment, source_repo.as_ref(), recorded_at);
        let staged = run.staged(sequence, &revision)?;
        self.stage(&run, sequence, vec![(ScribeTable::ExperimentRuns, staged)])
            .await?;
        self.acknowledged(&run, revision).await
    }

    /// Read the Run `run_id` with its registered Cards and hardware state,
    /// as Bifrost shows them.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, also for a Run whose
    /// first revision is not visible yet, the permission denial, and read
    /// errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.read", %run_id))]
    pub async fn get(&self, run_id: &RunId) -> Result<RunRecord, WyrdError> {
        let (reader, run) = self.read(run_id, "experiment.run.read").await?;
        let record = records(&reader, vec![run])
            .await?
            .pop()
            .ok_or_else(|| WyrdError::internal("a recorded Run has a record"))?;
        reader.release(record).await
    }

    /// Read the selected Runs of one Experiment side by side, each detail
    /// read once for the whole selection.
    ///
    /// A Run the Experiment does not hold is that Run's own outcome and
    /// never fails the others.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid selection,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.compare"))]
    pub async fn compare(
        &self,
        request: &CompareRunsRequest,
    ) -> Result<CompareRunsResponse, WyrdError> {
        request.validate()?;
        let (reader, recorded) = self
            .read_all(request.run_ids.iter(), "experiment.run.compare")
            .await?;
        let selected = recorded
            .into_values()
            .filter(|run| run.experiment_uid == request.experiment_uid.as_str())
            .collect();
        let mut records: HashMap<String, RunRecord> = records(&reader, selected)
            .await?
            .into_iter()
            .map(|record| (record.summary.run_id.to_string(), record))
            .collect();
        let runs = request
            .run_ids
            .iter()
            .map(|run_id| match records.remove(run_id.as_str()) {
                Some(record) => ComparedRun::Run(Box::new(record)),
                None => ComparedRun::Problem(
                    WyrdError::experiment_run_not_found(run_id.as_str()).problem(),
                ),
            })
            .collect();
        reader.release(CompareRunsResponse { runs }).await
    }

    /// The Runs `run_ids` Bifrost shows, by id, and the reader that read
    /// them, after the caller's read of each is authorized and audited as
    /// `operation`. A Run with no visible revision is absent.
    ///
    /// # Errors
    /// Returns the permission denial and read errors.
    async fn read_all<'r>(
        &self,
        run_ids: impl Iterator<Item = &'r RunId>,
        operation: &str,
    ) -> Result<(HistoryReader, HashMap<Uuid, RecordedRun>), WyrdError> {
        let mut named = BTreeSet::new();
        for run_id in run_ids {
            if named.insert(run_id.as_str()) {
                self.authorize(
                    &Permission::card_read(),
                    operation,
                    &format!("run:{run_id}"),
                )?;
            }
        }
        let ids: Vec<Uuid> = named
            .into_iter()
            .filter_map(|run_id| Uuid::parse_str(run_id).ok())
            .collect();
        let reader = HistoryReader::open_for(self.state, self.caller).await?;
        let recorded = reader
            .recorded(&ids)
            .await?
            .into_iter()
            .map(|run| (run.run_id, run))
            .collect();
        Ok((reader, recorded))
    }

    /// The Run `run_id` as Bifrost shows it and the reader that read it,
    /// after the caller's read is authorized and audited as `operation`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` when Bifrost shows no
    /// revision of the Run, `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when
    /// it shows none because the query ran without one of its sources, the
    /// permission denial, and read errors.
    async fn read(
        &self,
        run_id: &RunId,
        operation: &str,
    ) -> Result<(HistoryReader, RecordedRun), WyrdError> {
        self.authorize(
            &Permission::card_read(),
            operation,
            &format!("run:{run_id}"),
        )?;
        let run = run_uuid(run_id)?;
        let reader = HistoryReader::open_for(self.state, self.caller).await?;
        let recorded = reader
            .recorded(&[run])
            .await?
            .pop()
            .ok_or_else(|| WyrdError::experiment_run_not_found(run_id.as_str()))?;
        Ok((reader, recorded))
    }

    /// The UID of the Card at the exact reference `card`, `None` when the
    /// tenant has no such Card or the reference carries the UID of another
    /// one, so a filter naming it matches nothing.
    ///
    /// # Errors
    /// Returns registry errors other than not-found.
    async fn uid(conn: &mut TenantConn<'_>, card: &CardRef) -> Result<Option<String>, WyrdError> {
        match get_card_by_ref(conn, card.kind.clone(), &card.name, &card.version).await {
            Ok(row) => Ok(card
                .uid
                .as_ref()
                .is_none_or(|uid| uid == &row.card_uid)
                .then(|| row.card_uid.to_string())),
            Err(WyrdError::RegistryCardNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Search the tenant's recorded Runs: every filter of `query` must
    /// hold, the order is the query's explicit sort or latest finished
    /// first, and pages are continued by the cursor the previous page
    /// returned.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid query or a
    /// cursor of another query, the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.search"))]
    pub async fn search(&self, query: &RunQuery) -> Result<Page<RunSummary>, WyrdError> {
        query.validate()?;
        self.authorize(
            &Permission::card_read(),
            "experiment.run.search",
            "experiments",
        )?;
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let identity = digest(&RunQuery {
            cursor: None,
            limit: None,
            ..query.clone()
        })?;
        let after = match &query.cursor {
            Some(cursor) => {
                let position: SearchPosition = position(cursor)?;
                if position.query != identity {
                    return Err(WyrdError::experiment_invalid_input(
                        "cursor",
                        "belongs to another query",
                    ));
                }
                Some(position)
            }
            None => None,
        };
        let empty = Page {
            items: Vec::new(),
            next_cursor: None,
        };

        // Resolve every Card the query names once; one that does not exist
        // matches no Run.
        let mut conn = self.conn().await?;
        let experiment = match &query.experiment {
            None => None,
            Some(_) if after.is_some() => after
                .as_ref()
                .and_then(|position| position.experiment.clone()),
            Some(ExperimentSelector::Exact(card)) => match Self::uid(&mut conn, card).await? {
                Some(uid) => Some(uid),
                None => return Ok(empty),
            },
            Some(ExperimentSelector::Name(name)) => {
                let range = VersionRange::default();
                match get_latest_card_by_range(&mut conn, CardKind::Experiment, name, &range).await
                {
                    Ok(row) => Some(row.card_uid.to_string()),
                    Err(WyrdError::RegistryCardNotFound { .. }) => return Ok(empty),
                    Err(error) => return Err(error),
                }
            }
        };
        let mut named: HashMap<String, String> = HashMap::new();
        let mut cards: Vec<&CardRef> = query.cards.iter().map(|filter| &filter.card).collect();
        cards.extend(query.source.iter().map(|source| &source.repository));
        for card in cards {
            match Self::uid(&mut conn, card).await? {
                Some(uid) => named.insert(card.to_string(), uid),
                None => return Ok(empty),
            };
        }
        conn.commit().await.map_err(registry_db_error)?;
        let parent = query.parent_run_id.as_ref().map(run_uuid).transpose();
        let Ok(parent) = parent else {
            return Ok(empty);
        };
        let run_ids: Vec<Uuid> = query
            .run_ids
            .iter()
            .filter_map(|run_id| run_uuid(run_id).ok())
            .collect();
        if run_ids.is_empty() && !query.run_ids.is_empty() {
            return Ok(empty);
        }
        let observed = Interval {
            from: query.metric_observed_from,
            before: query.metric_observed_before,
        };

        let uid = |card: &CardRef| named.get(&card.to_string()).map(String::as_str);
        let (order_by, direction) = match &query.sort {
            None => (OrderBy::Ended, SortDirection::Desc),
            Some(RunSort::StartedAt { direction }) => (OrderBy::Started, *direction),
            Some(RunSort::EndedAt { direction }) => (OrderBy::Ended, *direction),
            Some(RunSort::Metric { name, direction }) => (OrderBy::Metric(name), *direction),
        };
        let selection = Selection {
            experiment_uid: experiment.as_deref(),
            statuses: &query.statuses,
            parent,
            run_ids: &run_ids,
            started: Interval {
                from: query.started_from,
                before: query.started_before,
            },
            ended: Interval {
                from: query.ended_from,
                before: query.ended_before,
            },
            observed,
            labels: &query.labels,
            source: query
                .source
                .as_ref()
                .and_then(|source| Some((uid(&source.repository)?, source.commit.as_deref()))),
            parameters: &query.parameters,
            cards: query
                .cards
                .iter()
                .filter_map(|filter| uid(&filter.card))
                .collect(),
            metrics: query
                .metrics
                .iter()
                .map(|predicate| SeriesPredicate {
                    name: &predicate.name,
                    op: predicate.op,
                    value: predicate.value,
                })
                .collect(),
            order_by,
            direction,
            after: after.map(|position| (position.value, position.after)),
            limit: size + 1,
        };

        let reader = HistoryReader::open_for(self.state, self.caller).await?;
        let mut selected = reader.select(&selection).await?;
        let more = selected.len() > size;
        selected.truncate(size);
        let next_cursor = match selected.last() {
            Some((after, value)) if more => Some(cursor(&SearchPosition {
                query: identity,
                experiment: experiment.clone(),
                value: *value,
                after: *after,
            })?),
            _ => None,
        };
        let ids: Vec<Uuid> = selected.iter().map(|(run, _)| *run).collect();
        let mut recorded: HashMap<Uuid, RecordedRun> = reader
            .recorded(&ids)
            .await?
            .into_iter()
            .map(|run| (run.run_id, run))
            .collect();
        let mut histories = reader.histories(&ids, observed).await?;
        let mut items = Vec::with_capacity(ids.len());
        for id in &ids {
            let Some(run) = recorded.remove(id) else {
                continue;
            };
            let history = histories.remove(id).unwrap_or_default();
            items.push(Self::summarize(&run, &history)?);
        }
        reader.release(Page { items, next_cursor }).await
    }

    /// One page of the Run `run_id`'s observations of metric `name` inside
    /// the query's observation bounds, in its order: accepted order
    /// ascending unless it names another.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for reversed bounds, a
    /// malformed page size, or a cursor of another read, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.metrics", %run_id))]
    pub async fn metric_history(
        &self,
        run_id: &RunId,
        name: &str,
        query: &MetricHistoryQuery,
    ) -> Result<Page<MetricPoint>, WyrdError> {
        query.validate()?;
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let (identity, after) = history_position(run_id, name, query)?;
        let order = HistoryOrder {
            keys: query.order.unwrap_or_default(),
            direction: query.direction.unwrap_or(SortDirection::Asc),
        };
        let observed = Interval {
            from: query.observed_from,
            before: query.observed_before,
        };
        let (reader, run) = self.read(run_id, "experiment.run.metrics").await?;
        let points = reader
            .metric_history(
                run.run_id,
                name,
                (observed, order),
                after.as_ref().map(|keys| &keys[..]),
                size + 1,
            )
            .await?;
        let (items, next_cursor) = history_page(points, size, identity, order)?;
        reader.release(Page { items, next_cursor }).await
    }

    /// The next page of each requested metric series, read by one statement
    /// after one resolution of their Runs.
    ///
    /// A missing Run or a cursor of another series is that series' own
    /// outcome and never fails the others.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid batch, the
    /// permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.metrics"))]
    pub async fn metric_histories(
        &self,
        request: &MetricHistoriesRequest,
    ) -> Result<MetricHistoriesResponse, WyrdError> {
        request.validate()?;
        let size = MAX_PAGE_LIMIT as usize;
        let order = HistoryOrder {
            keys: request.order.unwrap_or_default(),
            direction: request.direction.unwrap_or(SortDirection::Asc),
        };
        let (reader, recorded) = self
            .read_all(
                request.series.iter().map(|series| &series.run_id),
                "experiment.run.metrics",
            )
            .await?;
        // Each series' content identity and page, or why it has none.
        let planned: Vec<Result<(String, SeriesPage<'_>), WyrdError>> = request
            .series
            .iter()
            .map(|series| {
                let run = run_uuid(&series.run_id)?;
                if !recorded.contains_key(&run) {
                    return Err(WyrdError::experiment_run_not_found(series.run_id.as_str()));
                }
                let query = MetricHistoryQuery {
                    order: request.order,
                    direction: request.direction,
                    cursor: series.cursor.clone(),
                    ..MetricHistoryQuery::default()
                };
                let (identity, after) = history_position(&series.run_id, &series.name, &query)?;
                let page = SeriesPage {
                    run,
                    name: &series.name,
                    after,
                };
                Ok((identity, page))
            })
            .collect();
        let pages: Vec<SeriesPage<'_>> = planned
            .iter()
            .filter_map(|series| series.as_ref().ok().map(|(_, page)| *page))
            .collect();
        let mut histories = reader
            .metric_histories(&pages, order, size + 1)
            .await?
            .into_iter();
        let mut series = Vec::with_capacity(planned.len());
        for planned in planned {
            series.push(match planned {
                Ok((identity, _)) => {
                    let (points, next_cursor) =
                        history_page(histories.next().unwrap_or_default(), size, identity, order)?;
                    MetricSeriesOutcome::Page(MetricSeriesPage {
                        points,
                        next_cursor,
                    })
                }
                Err(error) => MetricSeriesOutcome::Problem(error.problem()),
            });
        }
        reader.release(MetricHistoriesResponse { series }).await
    }

    /// One page of the Run `run_id`'s hardware samples in observation,
    /// sequence and ordinal order. A Run that recorded no hardware answers an
    /// empty page without reading samples.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a cursor of another
    /// Run, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, the permission denial, and
    /// read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.hardware", %run_id))]
    pub async fn hardware(
        &self,
        run_id: &RunId,
        request: &RunHardwareRequest,
    ) -> Result<Page<HardwareSample>, WyrdError> {
        let after = run_position(run_id, request.cursor.as_deref())?;
        let (reader, run) = self.read(run_id, "experiment.run.hardware").await?;
        let mut items = if run.revision.hardware_enabled {
            reader
                .hardware_samples(&run, after, HARDWARE_PAGE + 1)
                .await?
        } else {
            Vec::new()
        };
        let more = items.len() > HARDWARE_PAGE;
        items.truncate(HARDWARE_PAGE);
        let next_cursor = match items.last() {
            Some(last) if more => Some(cursor(&(
                run_id.as_str(),
                [
                    last.observed_at.timestamp_micros(),
                    last.run_sequence,
                    last.record_ordinal,
                ],
            ))?),
            _ => None,
        };
        reader.release(Page { items, next_cursor }).await
    }

    /// The Run `run_id`'s paths whose current output is a native table: one
    /// page in path order, or the one exact path `request` names.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed path or a
    /// cursor of another Run, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, the
    /// permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.tables", %run_id))]
    pub async fn tables(
        &self,
        run_id: &RunId,
        request: &RunTablesRequest,
    ) -> Result<Page<RunTable>, WyrdError> {
        request.validate()?;
        let after: Option<String> = run_position(run_id, request.cursor.as_deref())?;
        let (reader, run) = self.read(run_id, "experiment.run.tables").await?;
        let paths = match &request.path {
            Some(path) => TablePaths::At(path),
            None => TablePaths::After(after.as_deref()),
        };
        let mut tables = reader.tables(&run, paths, RUN_TABLE_PAGE + 1).await?;
        let more = tables.len() > RUN_TABLE_PAGE;
        tables.truncate(RUN_TABLE_PAGE);
        let next_cursor = match tables.last() {
            Some(last) if more => Some(cursor(&(run_id.as_str(), &last.path))?),
            _ => None,
        };
        let items = tables
            .into_iter()
            .map(|table| RunTable {
                path: table.path,
                table_uid: table.table_uid,
                table_name: table.table_name,
                recorded_at: table.recorded_at,
                run_sequence: table.sequence,
                record_ordinal: table.ordinal,
            })
            .collect();
        reader.release(Page { items, next_cursor }).await
    }

    /// The first rows the Run `run_id` wrote to the native table its output
    /// path currently holds, read with the caller's own table access.
    ///
    /// The path is resolved again here, so a table replaced since the caller
    /// listed it is refused before any of its rows are read.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the path no longer
    /// holds the table `request` names, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// the permission denial of the Run or of the table, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.table_preview", %run_id))]
    pub async fn table_preview(
        &self,
        run_id: &RunId,
        request: &RunTablePreviewRequest,
    ) -> Result<RunTablePreview, WyrdError> {
        request.validate()?;
        let (reader, run) = self.read(run_id, "experiment.run.table_preview").await?;
        let current = reader
            .tables(&run, TablePaths::At(&request.path), 1)
            .await?
            .pop()
            .filter(|table| table.table_uid == request.table_uid)
            .ok_or_else(|| {
                WyrdError::experiment_invalid_input(
                    "table_uid",
                    "the output path no longer holds this table; list the Run's tables again",
                )
            })?;
        let table = TableRef::parse_fqn(&current.table_name)
            .filter(|table| table.namespace == BifrostNamespace::Datasets)
            .ok_or_else(|| WyrdError::internal("a recorded output table name is malformed"))?;
        let preview = self.output_rows(&run, &table).await?;
        reader.release(preview).await
    }

    /// Up to [`TABLE_PREVIEW_ROWS`] rows `run` wrote to `table`, read as the
    /// caller.
    ///
    /// # Errors
    /// Returns the table's own permission denial, query errors, and
    /// `WYRD_VALA_413_QUERY_RESULT_TOO_LARGE` past the preview's byte ceiling.
    async fn output_rows(
        &self,
        run: &RecordedRun,
        table: &TableRef,
    ) -> Result<RunTablePreview, WyrdError> {
        // Oracle tracks a running query by request identity, which the Run
        // reads of this request already hold.
        let reader = Caller {
            request_id: RequestId::now_v7(),
            ..self.caller.clone()
        };
        let runner = AuthorizedQueryRunner::new(
            Arc::clone(&self.state.bifrost),
            reader.query_context(None)?,
            CancellationToken::new(),
        );
        let [experiment, ..] = TABLE_OUTPUT_IDENTITY_COLUMNS;
        let budget = self.state.settings.limits.timeout / 2;
        let mut result = JsonResultBuilder::new(TABLE_PREVIEW_ROWS, DEFAULT_MAX_BYTES);
        let mut held = 0;
        let outcome = runner
            .run_with(
                BifrostQueryRequest {
                    sql: format!(
                        "SELECT * FROM {} WHERE {experiment} = $1 AND {RUN_ID} = $2 LIMIT {}",
                        table.fqn(),
                        TABLE_PREVIEW_ROWS + 1
                    ),
                    params: vec![
                        QueryParam::String(run.experiment_uid.clone()),
                        QueryParam::String(run.run_id.to_string()),
                    ],
                    deadline_ms: Some(i64::try_from(budget.as_millis()).unwrap_or(i64::MAX)),
                    profile: false,
                    row_limit: None,
                },
                |batch| {
                    let shown = batch.num_rows().min(TABLE_PREVIEW_ROWS - held);
                    held += shown;
                    let authored = batch
                        .project(&authored_columns(&batch.schema()))
                        .map_err(|error| WyrdError::internal(error.to_string()))?;
                    result.accept_batch(&authored.slice(0, shown))
                },
            )
            .await?;
        if outcome.terminal.outcome == QueryTerminalOutcome::Degraded {
            return Err(BifrostError::QueryVisibilityUnavailable.into());
        }
        let authored = outcome
            .schema
            .project(&authored_columns(&outcome.schema))
            .map_err(|error| WyrdError::internal(error.to_string()))?;
        result.accept_schema(&authored)?;
        let mut preview = result.finish(&outcome.terminal)?;
        let malformed = |error: serde_json::Error| WyrdError::internal(error.to_string());
        Ok(RunTablePreview {
            columns: serde_json::from_value(preview["columns"].take()).map_err(malformed)?,
            rows: serde_json::from_value(preview["rows"].take()).map_err(malformed)?,
            truncated: outcome.rows > TABLE_PREVIEW_ROWS as u64,
        })
    }

    /// One page of the Run `run_id`'s named outputs under the path prefix
    /// `query` gives: the current selection of each path (greatest
    /// `(run_sequence, record_ordinal)`), and earlier selections when
    /// `query.history` is set.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed page size
    /// or cursor, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, the permission
    /// denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.artifacts", %run_id))]
    pub async fn artifacts(
        &self,
        run_id: &RunId,
        query: &RunArtifactsQuery,
    ) -> Result<Page<RunArtifact>, WyrdError> {
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let after: Option<(String, i64, i64)> =
            query.cursor.as_deref().map(position).transpose()?;
        let (reader, run) = self.read(run_id, "experiment.run.artifacts").await?;
        let artifacts = reader
            .artifacts(run.run_id, run.revision.started_at)
            .await?;
        // Artifacts are sorted by `(sequence, ordinal)`, so the last one of a
        // path is its current selection.
        let mut current: HashMap<&str, (i64, i64)> = HashMap::new();
        let matching: Vec<_> = artifacts
            .iter()
            .filter(|artifact| artifact.row.path.starts_with(&query.path))
            .collect();
        for artifact in &matching {
            current.insert(
                artifact.row.path.as_str(),
                (artifact.sequence, artifact.ordinal),
            );
        }
        let mut listed: Vec<_> = matching
            .iter()
            .map(|artifact| {
                let key = (
                    artifact.row.path.clone(),
                    artifact.sequence,
                    artifact.ordinal,
                );
                let selected = current.get(artifact.row.path.as_str())
                    == Some(&(artifact.sequence, artifact.ordinal));
                (key, selected, *artifact)
            })
            .filter(|(key, selected, _)| {
                (query.history || *selected) && after.as_ref().is_none_or(|after| key > after)
            })
            .collect();
        listed.sort_by(|(left, ..), (right, ..)| left.cmp(right));
        let more = listed.len() > size;
        listed.truncate(size);
        let next_cursor = match listed.last() {
            Some((key, ..)) if more => Some(cursor(key)?),
            _ => None,
        };
        let bound: Vec<(&str, &str)> = listed
            .iter()
            .filter_map(|((path, ..), _, artifact)| match &artifact.row.target {
                ArtifactTarget::File { storage_path } => {
                    Some((storage_path.as_str(), path.as_str()))
                }
                ArtifactTarget::Table { .. } => None,
            })
            .collect();
        let mut resolved_file_meta: HashMap<String, (CardRef, String)> = HashMap::new();
        if !bound.is_empty() {
            let stored_files = reader
                .files(FilePage {
                    bound: &bound,
                    search: "",
                    prefix: "",
                    content_type: "",
                    after: None,
                    limit: bound.len(),
                })
                .await?;
            let resolved_cards = self.resolve_stored_file_cards(&stored_files).await?;
            for file in stored_files {
                if let Some(card) = resolved_cards.get(&file.card_uid) {
                    resolved_file_meta
                        .entry(file.output_path)
                        .or_insert_with(|| (card.clone(), file.relative_path));
                }
            }
        }
        let items = listed
            .into_iter()
            .map(
                |((path, ..), selected, artifact)| match &artifact.row.target {
                    ArtifactTarget::File { storage_path } => {
                        let (card_ref, relative_path) = resolved_file_meta
                            .get(&path)
                            .map_or((None, None), |(card, rel)| {
                                (Some(card.clone()), Some(rel.clone()))
                            });
                        RunArtifact::File {
                            path,
                            storage_path: storage_path.clone(),
                            card_ref,
                            relative_path,
                            recorded_at: artifact.row.recorded_at,
                            current: selected,
                        }
                    }
                    ArtifactTarget::Table {
                        table_uid,
                        table_name,
                    } => RunArtifact::Table {
                        path,
                        table_uid: table_uid.clone(),
                        table_name: table_name.clone(),
                        recorded_at: artifact.row.recorded_at,
                        current: selected,
                    },
                },
            )
            .collect();
        reader.release(Page { items, next_cursor }).await
    }

    /// Resolve exact [`CardRef`]s for a page of [`StoredFile`]s using
    /// `bifrost.storage.objects` subject dimensions first, falling back to one
    /// bounded bulk PostgreSQL lookup for any legacy row lacking them.
    ///
    /// # Errors
    /// Returns internal or registry errors if a stored Card UID is malformed or
    /// the bulk lookup fails.
    async fn resolve_stored_file_cards(
        &self,
        files: &[StoredFile],
    ) -> Result<HashMap<String, CardRef>, WyrdError> {
        let mut resolved_cards: HashMap<String, CardRef> = HashMap::new();
        let mut missing_uids: Vec<CardUid> = Vec::new();
        let mut seen_missing: HashSet<&str> = HashSet::new();
        for file in files {
            if let (Some(name), Some(version)) = (&file.subject_name, &file.subject_version) {
                let kind = file
                    .subject_kind
                    .as_deref()
                    .and_then(CardKind::from_wire_name)
                    .unwrap_or(CardKind::Artifact);
                resolved_cards.insert(
                    file.card_uid.clone(),
                    exact(kind, name, version, &file.card_uid)?,
                );
            } else if !resolved_cards.contains_key(&file.card_uid)
                && seen_missing.insert(file.card_uid.as_str())
            {
                let parsed: CardUid = file
                    .card_uid
                    .parse()
                    .map_err(|_| WyrdError::internal("stored subject_card_uid is malformed"))?;
                missing_uids.push(parsed);
            }
        }
        if !missing_uids.is_empty() {
            let mut conn = self.conn().await?;
            let rows = get_cards_by_uids(&mut conn, &missing_uids).await?;
            conn.commit().await.map_err(registry_db_error)?;
            for row in rows {
                resolved_cards.insert(row.card_uid.to_string(), card_ref(&row));
            }
        }
        Ok(resolved_cards)
    }

    /// One page of the completed files of the Run `run_id`'s current file
    /// outputs, joined with `bifrost.storage.objects` by `storage_path`, in
    /// Run-relative path order, or the one file at the query's exact path.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed page size
    /// or a cursor of another listing, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.files", %run_id))]
    pub async fn files(
        &self,
        run_id: &RunId,
        query: &RunFilesQuery,
    ) -> Result<Page<RunFile>, WyrdError> {
        query.validate()?;
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let search = query.search.to_lowercase();
        let identity = digest(&(run_id.as_str(), &search, &query.prefix, &query.content_type))?;
        let after = query
            .cursor
            .as_deref()
            .map(position::<FilePosition>)
            .transpose()?;
        if after.as_ref().is_some_and(|after| after.query != identity) {
            return Err(WyrdError::experiment_invalid_input(
                "cursor",
                "belongs to another file listing",
            ));
        }
        let (reader, run) = self.read(run_id, "experiment.run.files").await?;
        let artifacts = reader
            .artifacts(run.run_id, run.revision.started_at)
            .await?;
        // Artifacts are sorted by `(sequence, ordinal)`, so the last entry
        // per path is its current selection.
        let mut current: BTreeMap<&str, &RecordedArtifact> = BTreeMap::new();
        for artifact in &artifacts {
            current.insert(artifact.row.path.as_str(), artifact);
        }
        let bound: Vec<(&str, &str)> = current
            .iter()
            .filter(|(path, _)| query.path.as_deref().is_none_or(|exact| exact == **path))
            .filter_map(|(path, artifact)| match &artifact.row.target {
                ArtifactTarget::File { storage_path } => Some((storage_path.as_str(), *path)),
                ArtifactTarget::Table { .. } => None,
            })
            .collect();
        let mut files = reader
            .files(FilePage {
                bound: &bound,
                search: &search,
                prefix: &query.prefix,
                content_type: &query.content_type,
                after: after
                    .as_ref()
                    .map(|after| (after.path.as_str(), after.output_path.as_str())),
                limit: size + 1,
            })
            .await?;
        let more = files.len() > size;
        files.truncate(size);
        let next_cursor = match files.last() {
            Some(last) if more => Some(cursor(&FilePosition {
                query: identity,
                path: last.path.clone(),
                output_path: last.output_path.clone(),
            })?),
            _ => None,
        };
        let resolved_cards = self.resolve_stored_file_cards(&files).await?;
        let mut items = Vec::with_capacity(files.len());
        for file in files {
            let artifact = resolved_cards
                .get(&file.card_uid)
                .cloned()
                .ok_or_else(|| WyrdError::internal("a listed file has no resolved Card"))?;
            let bound = current
                .get(file.output_path.as_str())
                .ok_or_else(|| WyrdError::internal("a listed file has no output reference"))?;
            items.push(RunFile {
                path: file.path,
                output_path: file.output_path,
                artifact,
                relative_path: file.relative_path,
                size_bytes: file.size_bytes,
                content_type: file.content_type,
                sha256: file.sha256,
                recorded_at: file.recorded_at,
                run_sequence: bound.sequence,
                record_ordinal: bound.ordinal,
            });
        }
        reader.release(Page { items, next_cursor }).await
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{SearchPosition, SortKey, cursor, position};

    /// A cursor names its query and its last Run, and anything else is
    /// refused as invalid input instead of restarting the listing.
    ///
    /// # Panics
    /// Panics when a cursor does not round-trip or a forged one is accepted.
    #[test]
    fn a_cursor_round_trips_and_a_forged_one_is_refused() {
        let after = Uuid::from_u128(7);
        let token = cursor(&SearchPosition {
            query: "digest".to_owned(),
            experiment: Some("experiment-uid".to_owned()),
            value: Some(SortKey::Micros(1_800_000_000_123_457)),
            after,
        })
        .expect("a position encodes");
        let read: SearchPosition = position(&token).expect("its own cursor decodes");
        assert_eq!(
            (
                read.query.as_str(),
                read.experiment.as_deref(),
                read.value,
                read.after
            ),
            (
                "digest",
                Some("experiment-uid"),
                Some(SortKey::Micros(1_800_000_000_123_457)),
                after
            )
        );

        let refused = position::<SearchPosition>("not-a-cursor").expect_err("a forged cursor");
        assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    }
}
