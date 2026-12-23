//! The process's one Scribe-bound outbox: audit decisions, gateway capture,
//! Verifier execution inputs, results, and history, and tenant copies of
//! server spans.
//!
//! Producers stage logical [`ScribeWrite`] values on [`ScribeOutbox`] and
//! return at once. The outbox writer hands each tenant's pending slice to
//! [`ScribeSink`], which projects every write into its fixed destination rows,
//! groups those rows by destination into frames under batch ids derived from
//! the slice's idempotency key, splitting any group larger than a quarter of
//! the configured Scribe request ceiling by rows on the blocking pool, and
//! submits up to [`FRAMES_IN_FLIGHT`] chunks of frames at once in-process to
//! this pod's Scribe as canonical batches, never encoded, or over the peer
//! plane to a live one as Arrow IPC streams, each encoded once. A
//! peer call that has not answered within [`PEER_SUBMIT_TIMEOUT`] fails as
//! unavailable, so the retry rotates to the next ready Scribe. Scribe ingress alone
//! admits, accounts, persists, and acknowledges them; nothing here reserves
//! Scribe capacity.
//!
//! A retryable refusal fails the write, so the outbox retries the identical
//! slice and every frame keeps its batch id; Scribe's batch-id dedup absorbs
//! the frames it already accepted. A terminal refusal or a projection
//! failure is logged, counted in
//! `outbox_events_lost_total{outbox="scribe",reason="rejected"}`, and
//! consumed, and a write for a process that can reach no Scribe likewise with
//! `reason="unreachable"`, so later writes for the tenant continue. Each
//! tenant's writes spread over [`SCRIBE_LANES`] lanes by request or
//! Verifier execution, so one call's decision and capture, or one
//! execution's inputs and result, keep their order while different calls
//! and executions are written concurrently; pull request review history
//! has a lane of its own, so no Verifier write waits behind it. These producer lanes are not
//! Scribe shards: Scribe routes every frame it admits by its own key. Each
//! delivery, from the start of its encoding until Scribe answers it, holds
//! one of the process's [`SCRIBE_DELIVERIES`] permits, so encoding work a
//! cancelled write leaves running still counts. Work
//! held here is process memory: abrupt process death or the shutdown
//! deadline loses it without changing the operation that produced it.
//!
//! A queued execution's inputs row, submitted, scheduled, or grouped, carries
//! its [`Queued`] admission; once the write that holds it returns with the
//! row acknowledged, the sink stages it as [`Acknowledged`] work on the
//! [`SubmissionOutbox`] that admits it into the durable queue, so no
//! execution is queued before its inputs are durable.
//!
//! A batch of Verifier execution events is the one write whose frame is not
//! derived from its slice: each of its events travels alone under the batch
//! identity the execution queue persisted before staging it and the event's
//! position, so a resubmission from any process at any request ceiling is
//! deduplicated, and its acknowledgement is reported back to the
//! projector that persisted it. A queued run's result is likewise reported
//! back once its slice is acknowledged and not lost, so the runner commits
//! the run `completed` only after its result is durable.
//!
//! A sink given the Wyrd Postgres owner also schedules grouped verification:
//! once a slice's frames are acknowledged, every grouped inputs or result row
//! that was not lost records its group's activity in one tenant transaction
//! through [`VerifierExecutionQueue::record_group_activity`], before any
//! queued execution is handed off. A failed transaction fails the write, so the
//! outbox retries the identical slice. Activity acknowledged by Scribe but
//! not yet recorded when the process dies is lost with the rest of the
//! outbox.

use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arrow::array::{Array as _, ArrayRef, AsArray as _, RecordBatch, StringArray};
use arrow::compute::concat_batches;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::ipc::writer::StreamWriter;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use uuid::Uuid;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::cluster::ClusterRegistry;
use vala_bifrost_redux::contracts::{
    CanonicalIngress, IngressPayload, Scribe, ScribeError, ScribeIngressFrame, StampedAttribution,
};
use vala_bifrost_redux::gate::attribution::{CardRegistry, batch_card_uids, native_card_uids};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::oracle::dispatcher::BifrostPeerTls;
use vala_bifrost_redux::tables::audit::projection::stage_audit_event;
use vala_bifrost_redux::tables::experiments::{
    ArtifactsTable, HardwareTable, MetricsTable, ParametersTable, RunCardsTable, RunsTable,
};
use vala_bifrost_redux::tables::gateway::CallsTable;
use vala_bifrost_redux::tables::staged::{Cell, StagedRow};
use vala_bifrost_redux::tables::storage::ObjectsTable;
use vala_bifrost_redux::tables::traces::project_resource_spans;
use vala_bifrost_redux::tables::{
    ApprovalsTable, AuditLogTable, DomainTable, EvidenceTable, ExecutionEventsTable,
    ExecutionInputsTable, ExecutionOutputsTable, PullRequestReviewsTable, QueryProfilesTable,
    ResultsTable, RumEventsTable, SpansTable, StorageHourlyTable, UsageHourlyTable,
};
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::outbox::{LossReason, Outbox, OutboxLimits, OutboxSink, Reservation, count_lost};
use wyrd_runtime::{PermissionSet, Principal, PrincipalKind};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PLATFORM_AUDIT_PRINCIPAL, PrincipalId};
use wyrd_spec::ids::{CardUid, ExecutionId, GroupId};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{AuditEvent, NodeId};
use wyrd_spec::vala::{
    ACT_PRINCIPAL_ID, RUN_ID, SUB_PRINCIPAL_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID,
    WYRD_REQUEST_ID,
};
use wyrd_spec::verification::VerificationError;
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_sql::WyrdPostgres;
use wyrd_sql::queries::verifier_executions::{
    CancelledExecution, GroupActivity, VerifierExecutionQueue,
};
use wyrd_tonic::otlp::trace::v1::ResourceSpans;
use wyrd_tonic::prost::Message as _;
use wyrd_tonic::tonic::Code;
use wyrd_tonic::tonic::transport::Channel;
use wyrd_tonic::wyrd::v1::IngestCaptureRequest;
use wyrd_tonic::wyrd::v1::scribe_capture_peer_service_client::ScribeCapturePeerServiceClient;

use crate::components::gateway::CallCapture;
use crate::verification::results::{ResultPayload, ResultRow, checkpoint_schema};
use crate::verification::state::Checkpoint;
use crate::verification::submissions::{Queued, SubmissionSink};

/// The process's one non-blocking outbox for every Scribe-bound write.
pub type ScribeOutbox = Outbox<ScribeSink>;

/// Default of `scribe.outbox_capacity`: the most writes the process Scribe
/// outbox admits at once, queued, retrying, or in flight.
///
/// Every write is weighed by the bytes it owns, so [`SCRIBE_BYTES`] bounds
/// the outbox's memory, as a Kafka producer's `buffer.memory` does; this
/// count only stops a flood of near-empty writes, and is set high enough
/// that small audit decisions are bounded by their bytes rather than shed
/// by count during a short Scribe stall.
/// Most slices written at once, across every tenant and lane.
pub(crate) const SCRIBE_WRITERS: usize = 4;

/// Lanes each tenant's Scribe writes spread over: [`HASHED_LANES`] shared
/// by key, then [`PULL_REQUEST_HISTORY_LANE`]; see [`ScribeSink::lane`].
pub(crate) const SCRIBE_LANES: usize = HASHED_LANES + 1;

/// Lanes a tenant's keyed writes are hashed over.
const HASHED_LANES: usize = 4;

/// The lane of every pull request review history row, apart from the
/// hashed lanes, so a slow, refused or retried history write never holds
/// back a Verifier execution's inputs, state or result behind it.
const PULL_REQUEST_HISTORY_LANE: u64 = HASHED_LANES as u64;

pub(crate) const SCRIBE_CAPACITY: usize = 1 << 20;

/// Longest a lane's oldest staged write waits for others to join its Scribe
/// commit; see [`OutboxSink::LINGER`].
///
/// Each write is a durable Scribe commit whose decode, WAL append and sync,
/// memtable insert, and identity cost nearly the same for one row as for
/// thousands, so without lingering a tenant staging one audit decision per
/// query commits one row per write. Producers never wait for it; only the
/// delay before a staged row is durable and readable grows, by at most this.
const SCRIBE_LINGER: Duration = Duration::from_millis(50);

/// Staged writes at which a lane commits without lingering further; see
/// [`OutboxSink::BATCH_ITEMS`].
const SCRIBE_BATCH_WRITES: usize = 4_096;

/// Accounted bytes at which a lane commits without lingering further, and the
/// most one lane write takes; see [`OutboxSink::BATCH_BYTES`].
///
/// Gateway captures hold their slots until the write carrying them commits,
/// so an unbounded write of a payload-capture backlog, hundreds of
/// megabytes, held the reserved byte share for its whole duration and made
/// new calls wait for it. At the default 16 MiB Scribe request ceiling this
/// is [`FRAMES_IN_FLIGHT`] frames of [`frame_budget`], so one write's frames
/// are all submitted at once and its capacity returns within one round of
/// acknowledgements.
const SCRIBE_BATCH_BYTES: usize = 32 << 20;

/// Default of `scribe.outbox_bytes`: the most accounted bytes the process
/// Scribe outbox admits at once, as [`ScribeSink::weight`]. Reserved writes,
/// gateway captures, may hold three quarters of it, which bounds the
/// captured content a saturated gateway keeps in memory; the remaining
/// 256 MiB holds unreserved writes such as audit decisions and server spans.
pub(crate) const SCRIBE_BYTES: usize = 1 << 30;

/// Longest a peer Scribe may take to acknowledge one frame.
///
/// Matches the other Bifrost peer call budgets. Expiry surfaces as
/// `DeadlineExceeded`, which classifies as [`ScribeRefusal::Unavailable`].
const PEER_SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Most frames of one tenant slice awaiting Scribe's acknowledgement at once.
///
/// Each frame waits for its own durable acknowledgement, so submitting them
/// one at a time made a slice's write time the sum of its acknowledgements.
/// Concurrent frames share Scribe's WAL commits instead. The bound keeps one
/// slice's encoded frames, about this many times the frame budget, within
/// the memory a large backlog may take, and leaves Scribe admission room for
/// the other writers' slices.
pub(crate) const FRAMES_IN_FLIGHT: usize = 8;

/// Most frame deliveries encoding or awaiting acknowledgement across the
/// process: every writer's [`FRAMES_IN_FLIGHT`]. Held as its own count
/// because an encoding a cancelled write left running outlives that write's
/// share.
pub(crate) const SCRIBE_DELIVERIES: usize = SCRIBE_WRITERS * FRAMES_IN_FLIGHT;

/// Frame budget for a Scribe request ceiling of `request_bytes`.
///
/// A tenant slice can hold a long outage's backlog, so each frame's rows, as
/// sliced Arrow bytes, stay within a quarter of the ceiling. The quarter
/// leaves room for IPC framing, so a frame is sized before it is encoded and
/// encoded once, and keeps Scribe's decoded and expanded request bounds,
/// which scale from the same ceiling, out of reach.
const fn frame_budget(request_bytes: usize) -> usize {
    request_bytes / 4
}

/// Sliced Arrow bytes [`Chunk::attributed`] adds to a row: its subject,
/// actor and request id, each a UUID string with its offset.
const ATTRIBUTED_ROW_BYTES: usize = 3 * (36 + size_of::<i32>());

/// One logical write bound for Scribe, staged by its domain owner.
///
/// Each variant projects into a fixed destination set; [`ScribeSink`] owns
/// the Arrow encoding, grouping, identity, and delivery of those rows.
#[derive(Debug)]
pub enum ScribeWrite {
    /// One authorization decision bound for retained audit history, staged
    /// as its `bifrost.system.audit_log` row, its detail already encoded, so
    /// the staging caller, not the one writer every tenant write waits on,
    /// pays for the projection; `None` when the decision could not be
    /// projected, which the sink counts lost.
    Audit(Option<StagedRow>),
    /// One profiled query's executed profile, staged as its
    /// `bifrost.system.query_profiles` row carrying the query's subject,
    /// actor, and request; `None` when the profile could not be projected,
    /// which the sink counts lost. Nothing awaits it: a lost profile leaves
    /// the query's result unchanged and its reopen reports it not recorded.
    QueryProfile(Option<StagedRow>),
    /// One gateway call's validated analytical record, its objects already
    /// persisted.
    Capture(Box<CallCapture>),
    /// One Verifier judgment's output and summary rows.
    ///
    /// A queued result, which its runner awaits through `acked`, is
    /// redelivered by a later attempt, so each of its rows is its own frame
    /// whose batch id derives from the result's `result_id` and table: a
    /// later delivery of the same selected result carries the same two
    /// identities, Scribe's batch-id fence absorbs a row it already accepted
    /// and refuses different rows under an accepted identity as a batch
    /// conflict. A direct result, which nothing awaits, is delivered once and
    /// its rows join their destinations' shared frames like any other row,
    /// so many direct results write one batch per table.
    Result {
        /// The result's rows, output before the summary, each naming the
        /// Card verified as its `subject_card_uid`.
        payload: ResultPayload,
        /// The run's subject and actor, which Scribe stamps on every row.
        attribution: Attribution,
        /// Fired once Scribe acknowledges every row of the result, and only
        /// then; a rejected, unprojectable, or dropped write drops the sender
        /// instead. A queued run commits `completed` only after it fires;
        /// `None` for a write nothing awaits.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// One Verifier execution's input record.
    ExecutionInputs {
        /// The `bifrost.verification.execution_inputs` row.
        row: ResultRow,
        /// The execution's subject and actor, which Scribe stamps on the row.
        attribution: Attribution,
        /// A queued execution and its reserved slot on the outbox that admits
        /// it once Scribe acknowledges the row, so the handoff is never
        /// refused; `None` for a direct execution. The handed-off admission
        /// carries no input values: the runner reads them from the row.
        queued: Option<(Reservation<SubmissionSink>, Box<Queued>)>,
    },
    /// One server span's tenant copy, attributed to the operation that
    /// emitted it.
    ServerSpans {
        /// The emitting operation's subject and actor, which Scribe stamps on
        /// the row.
        attribution: Attribution,
        /// The span as one OTLP resource span, already reduced to the fields
        /// its tenant may see; boxed so the enum stays as small as its
        /// pointer variants.
        spans: Box<ResourceSpans>,
        /// The span's share of [`TENANT_SPAN_PERMITS`], held while the copy
        /// is staged or retried and released once it is written, consumed,
        /// or abandoned.
        permit: OwnedSemaphorePermit,
    },
    /// One storage object's completion or deletion fact, staged as its
    /// `bifrost.storage.objects` row.
    Object {
        /// The `bifrost.storage.objects` row.
        row: StagedRow,
        /// The object's Card subject and the acting caller, which Scribe
        /// stamps on the row.
        attribution: Attribution,
        /// Fired once Scribe acknowledges the frame holding this row, and
        /// only then: a rejected, unprojectable, or dropped write drops the
        /// sender instead. Firing never blocks, so the waiting caller holds
        /// no other write. Taken under its lock because the sink sees the
        /// slice by reference.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// One revision of a Verifier execution's recoverable state, staged as
    /// its `bifrost.verification.execution_events` row.
    ///
    /// The revision is its own frame and its own Scribe batch, identified by
    /// `batch` rather than by the slice, so every submission of it carries
    /// one identity and Scribe's batch-id dedup absorbs a resubmission; a
    /// different revision under the same identity is refused as a batch
    /// conflict. Other executions' revisions in the slice keep their own
    /// acceptance.
    ExecutionState {
        /// The revision's batch identity.
        batch: Uuid,
        /// The frozen revision, whose row the writer prepares as it encodes
        /// the revision's frame.
        checkpoint: Arc<Checkpoint>,
        /// The execution's subject and actor, which Scribe stamps on the row.
        attribution: Attribution,
        /// Fired once Scribe accepts the revision's own frame, without waiting
        /// for the slice's other frames, and only then; a refused,
        /// unprojectable, or dropped write drops the sender instead.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// One committed lifecycle transition of a queued execution, staged as
    /// its `event = 'status'` row of `bifrost.verification.execution_events`
    /// by [`Self::status`].
    ///
    /// Nothing awaits it and it fences nothing: it joins its destination's
    /// shared frame like any ordinary row, so the status rows of many
    /// executions write one batch, and a retry resubmits the same row, event
    /// identity and occurrence time included. `None` when the row could not
    /// be built, which the sink counts lost.
    Status {
        /// The status row.
        row: Option<StagedRow>,
        /// The execution's subject and actor, which Scribe stamps on the row.
        attribution: Attribution,
    },
    /// One first-wins acceptance, staged as its row of `table`: a
    /// subscriber's acceptance of published deferred evidence
    /// ([`ScribeTable::Evidence`]), a decision of an approval occurrence
    /// ([`ScribeTable::Approvals`]), a GitHub delivery outcome
    /// ([`ScribeTable::ExecutionEvents`]), or one execution admitted for a
    /// pull request review generation ([`ScribeTable::PullRequestReviews`]).
    ///
    /// The acceptance is its own frame and its own Scribe batch, identified
    /// by `batch`, which the accepted identity derives, so a resubmission
    /// offers the same identity and Scribe's batch-id dedup absorbs it;
    /// different content under the same identity is refused as a batch
    /// conflict. Its batch fence is [`fenced_batch_id`].
    Fenced {
        /// The destination, one of those listed above.
        table: ScribeTable,
        /// The acceptance's batch identity.
        batch: Uuid,
        /// The acceptance's row of `table`.
        row: StagedRow,
        /// The accepting caller, which Scribe stamps on the row.
        attribution: Attribution,
        /// Fired once Scribe acknowledges the acceptance's own frame, and
        /// only then; a refused, unprojectable, or dropped write drops the
        /// sender instead.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// The rows one accepted Experiment Run operation records in one
    /// `bifrost.experiments` table.
    ///
    /// Like [`Self::Fenced`] the rows are their own frame and Scribe batch,
    /// identified by `batch`, which the operation and table derive, so a
    /// retried operation offers the same identity and Scribe's batch-id
    /// dedup keeps its rows once.
    FencedRows {
        /// The destination, one of the tracking tables.
        table: ScribeTable,
        /// The batch identity of the operation's rows of `table`.
        batch: Uuid,
        /// The rows, in the table's staged schema.
        rows: RecordBatch,
        /// The recording caller, which Scribe stamps on every row.
        attribution: Attribution,
        /// Fired once Scribe has acknowledged every stream the rows were
        /// submitted as, and only then; a write any of whose streams was
        /// refused for good, or that is unprojectable or dropped, drops the
        /// sender instead.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// One accepted browser RUM batch's newly claimed events, staged as
    /// their `bifrost.rum.events` rows.
    ///
    /// The batch is its own frame and its own Scribe batch, identified by
    /// `batch`, which the tenant's application and client batch id derive, so
    /// a retried browser batch re-selects the same claimed events under the
    /// same identity and Scribe's batch-id dedup absorbs it.
    Rum {
        /// The batch identity.
        batch: Uuid,
        /// One row per claimed event; never empty.
        rows: Vec<StagedRow>,
        /// The application's Service version and the relay caller, which
        /// Scribe stamps on every row.
        attribution: Attribution,
        /// Fired once Scribe acknowledges the batch's frame, and only then; a
        /// refused, unprojectable, or dropped write drops the sender instead.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// One persisted usage delivery: a tenant's aggregate
    /// `bifrost.system.usage_hourly` rows, sent as one frame.
    ///
    /// The frame is keyed by `delivery`, the identity the projector
    /// committed before sending, so every resend after a lost
    /// acknowledgement or a takeover carries the identical rows under the
    /// identical batch identity and Scribe's batch-id fence absorbs it.
    UsageDelivery {
        /// The persisted delivery identity.
        delivery: Uuid,
        /// The delivery's aggregate rows, at most one per hour, source, and
        /// meter version.
        rows: RecordBatch,
        /// Fired once Scribe acknowledges the delivery's frame, and only then;
        /// a refused, unprojectable, or dropped write drops the sender instead.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
    /// One reconciled hourly storage batch for `bifrost.system.storage_hourly`.
    StorageHourly {
        /// Deterministic batch identity derived from `(tenant, hour_start)`.
        delivery: Uuid,
        /// Reconciled rows for the hour, one per origin.
        rows: RecordBatch,
        /// Fired once Scribe acknowledges the frame.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
}

/// One queued execution whose input record Scribe acknowledged. Only the
/// Scribe sink builds it, after the row's frame was acknowledged and not
/// lost, so the queue writer admits nothing whose inputs are not durable.
#[derive(Debug, Clone)]
pub struct Acknowledged(Queued);

impl Acknowledged {
    /// The acknowledged admission and its producer claim.
    pub const fn queued(&self) -> &Queued {
        &self.0
    }
}

impl From<AuditEvent> for ScribeWrite {
    /// Stages one decision projected into its row, stamped with the instant
    /// it is staged, which is the instant the boundary decided.
    fn from(event: AuditEvent) -> Self {
        Self::Audit(stage_audit_event(event, Utc::now()).ok())
    }
}

impl From<CallCapture> for ScribeWrite {
    /// Stages one call's capture.
    fn from(capture: CallCapture) -> Self {
        Self::Capture(Box::new(capture))
    }
}

/// One write's rows for one destination, before grouping.
struct Rows {
    /// Destination table.
    table: ScribeTable,
    /// Subject and actor Scribe stamps on every row; ignored for audit rows,
    /// which carry their own attribution as content.
    attribution: Attribution,
    /// The rows.
    part: Part,
}

/// One write's rows as they reach a frame: a staged server row, built with
/// its frame's other staged rows into one batch only when its chunk is
/// encoded, or a batch its producer already projected.
#[derive(Debug, Clone)]
enum Part {
    /// One staged audit or Verifier row.
    Row(StagedRow),
    /// Rows a capture or span projection built.
    Batch(RecordBatch),
    /// One execution state revision, prepared as its staged row when its
    /// chunk is encoded.
    Checkpoint(Arc<Checkpoint>),
}

impl Part {
    /// The schema the rows fill.
    fn schema(&self) -> &SchemaRef {
        match self {
            Self::Row(row) => row.schema(),
            Self::Batch(batch) => batch.schema_ref(),
            Self::Checkpoint(_) => checkpoint_schema(),
        }
    }

    /// How many rows this part holds.
    fn num_rows(&self) -> usize {
        match self {
            Self::Row(_) | Self::Checkpoint(_) => 1,
            Self::Batch(batch) => batch.num_rows(),
        }
    }

    /// Memory the part holds: a staged row's values, a batch's retained
    /// Arrow bytes, or a revision's [`Checkpoint::weight`].
    fn bytes(&self) -> usize {
        match self {
            Self::Row(row) => row.owned_bytes(),
            Self::Checkpoint(checkpoint) => checkpoint.weight(),
            Self::Batch(batch) => {
                wyrd_queue::retained_bytes(batch).unwrap_or_else(|| batch.get_array_memory_size())
            }
        }
    }

    /// The one batch holding `parts`' rows in order, which share one schema.
    ///
    /// A run of staged rows, each revision's prepared row among them, is
    /// built straight into one dense batch, each column allocated once; a
    /// lone batch is shared, and several batches are concatenated. Staged-row
    /// and batch destinations never overlap, so a frame never mixes the two.
    ///
    /// # Errors
    ///
    /// Returns the Arrow error when the rows cannot be built, the batches cannot be concatenated, or staged rows
    /// are mixed with batches.
    fn dense(parts: &[Self]) -> Result<RecordBatch, arrow::error::ArrowError> {
        let staged = parts
            .iter()
            .map(|part| match part {
                Self::Row(row) => Some(row),
                Self::Checkpoint(checkpoint) => Some(checkpoint.row()),
                Self::Batch(_) => None,
            })
            .collect::<Option<Vec<_>>>();
        if let Some(rows) = staged {
            return StagedRow::project(&rows);
        }
        if let [Self::Batch(only)] = parts {
            return Ok(only.clone());
        }
        let batches = parts
            .iter()
            .map(|part| match part {
                Self::Row(_) | Self::Checkpoint(_) => {
                    Err(arrow::error::ArrowError::InvalidArgumentError(
                        "a frame mixes staged rows with batches".to_owned(),
                    ))
                }
                Self::Batch(batch) => Ok(batch.clone()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        concat_batches(parts[0].schema(), &batches)
    }
}

/// Projects `spans` into one canonical `bifrost.traces.spans` batch.
///
/// Gateway capture and server-span tenant copies both project their spans
/// here. `None` when the projection fails or rejects any span, since every
/// span of a write lands or none does.
pub(crate) fn project_spans(spans: &ResourceSpans) -> Option<RecordBatch> {
    project_resource_spans(std::slice::from_ref(spans), None, usize::MAX)
        .ok()
        .filter(|(_, outcome)| outcome.rejected_spans == 0)
        .map(|(batch, _)| batch)
}

impl ScribeWrite {
    /// Projects this write into its destination rows, in write order.
    ///
    /// # Errors
    ///
    /// Returns the projection failure's reason when the rows cannot be built.
    fn rows(&self) -> Result<Vec<Rows>, &'static str> {
        match self {
            Self::Audit(row) => Ok(vec![Rows {
                table: ScribeTable::AuditLog,
                attribution: Attribution::unresolved(),
                part: Part::Row(row.clone().ok_or("projection")?),
            }]),
            Self::QueryProfile(row) => Ok(vec![Rows {
                table: ScribeTable::QueryProfiles,
                attribution: Attribution::unresolved(),
                part: Part::Row(row.clone().ok_or("projection")?),
            }]),
            // Captures are projected in bulk by `ScribeSink::frames`, never
            // one call at a time.
            Self::Capture(_) => Ok(Vec::new()),
            Self::Result {
                payload,
                attribution,
                ..
            } => payload
                .rows()
                .iter()
                .map(|row| {
                    let table = ScribeTable::from_fqn(row.table)
                        .filter(|table| table.is_result())
                        .ok_or("projection")?;
                    Ok(Rows {
                        table,
                        attribution: *attribution,
                        part: Part::Row(row.row.clone()),
                    })
                })
                .collect(),
            Self::ExecutionInputs {
                row, attribution, ..
            } => Ok(vec![Rows {
                table: ScribeTable::from_fqn(row.table)
                    .filter(|table| *table == ScribeTable::ExecutionInputs)
                    .ok_or("projection")?,
                attribution: *attribution,
                part: Part::Row(row.row.clone()),
            }]),
            Self::ServerSpans {
                attribution, spans, ..
            } => Ok(vec![Rows {
                table: ScribeTable::Spans,
                attribution: *attribution,
                part: Part::Batch(project_spans(spans).ok_or("projection")?),
            }]),
            Self::Object {
                row, attribution, ..
            } => Ok(vec![Rows {
                table: ScribeTable::Objects,
                attribution: *attribution,
                part: Part::Row(row.clone()),
            }]),
            Self::ExecutionState {
                checkpoint,
                attribution,
                ..
            } => Ok(vec![Rows {
                table: ScribeTable::ExecutionEvents,
                attribution: *attribution,
                part: Part::Checkpoint(Arc::clone(checkpoint)),
            }]),
            Self::Fenced {
                table,
                row,
                attribution,
                ..
            } => Ok(vec![Rows {
                table: *table,
                attribution: *attribution,
                part: Part::Row(row.clone()),
            }]),
            Self::FencedRows {
                table,
                rows,
                attribution,
                ..
            } => Ok(vec![Rows {
                table: *table,
                attribution: *attribution,
                part: Part::Batch(rows.clone()),
            }]),
            Self::Rum {
                rows, attribution, ..
            } => Ok(vec![Rows {
                table: ScribeTable::RumEvents,
                attribution: *attribution,
                part: Part::Batch(StagedRow::project(rows).map_err(|_| "projection")?),
            }]),
            Self::Status { row, attribution } => Ok(vec![Rows {
                table: ScribeTable::ExecutionEvents,
                attribution: *attribution,
                part: Part::Row(row.clone().ok_or("projection")?),
            }]),
            // The accounting writer owns usage rows; no caller is attributed.
            Self::UsageDelivery { rows, .. } => Ok(vec![Rows {
                table: ScribeTable::UsageHourly,
                attribution: Attribution::unresolved(),
                part: Part::Batch(rows.clone()),
            }]),
            Self::StorageHourly { rows, .. } => Ok(vec![Rows {
                table: ScribeTable::StorageHourly,
                attribution: Attribution::unresolved(),
                part: Part::Batch(rows.clone()),
            }]),
        }
    }

    /// The status row recording that queued `execution`, run by Verifier
    /// `verifier` over `subject` for `attribution`, entered `status` at
    /// `occurred_at`, with the sanitized `error` a cancellation recorded.
    ///
    /// Its owner stages it only after the transition's transaction commits.
    /// The row has `event = 'status'`, `status` as the status serializes, a
    /// new event id, and `sequence` 0, which orders nothing: a reader takes
    /// an execution's newest status by `occurred_at`. `subject_card_uid` is the
    /// execution's subject, its trusted read parent; `value` holds `error`,
    /// so work that never checkpointed keeps its terminal error once its
    /// queue row is gone; every other content and correlation column is null. A status row is never a checkpoint, so
    /// state recovery, which reads checkpoint revisions only, never sees it.
    #[must_use]
    pub fn status(
        execution: ExecutionId,
        verifier: &CardUid,
        subject: &CardUid,
        status: VerificationExecutionStatus,
        error: Option<&VerificationError>,
        attribution: Attribution,
        occurred_at: DateTime<Utc>,
    ) -> Self {
        let (event_id, execution) = (Uuid::now_v7().to_string(), execution.to_string());
        let mut value = error
            .map(EncodedVariant::from_serialize)
            .transpose()
            .inspect_err(|violation| {
                tracing::error!(?violation, %execution, "an execution status error cannot be encoded; it is recorded without one");
            })
            .ok()
            .flatten();
        let schema = checkpoint_schema();
        let cells = schema
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                "event_id" => Cell::text(Some(event_id.as_str())),
                "execution_id" => Cell::text(Some(execution.as_str())),
                "sequence" => Cell::Int(Some(0)),
                "event" => Cell::text(Some("status")),
                "status" => Cell::text(Some(<&'static str>::from(status))),
                "verifier_card_uid" => Cell::text(Some(verifier.as_str())),
                SUBJECT_CARD_UID => Cell::text(Some(subject.as_str())),
                "value" => Cell::Variant(value.take()),
                "occurred_at" => Cell::Micros(Some(occurred_at.timestamp_micros())),
                "item_index" | "iteration_index" | "attempt" | "size_bytes" | "file_count" => {
                    Cell::Int(None)
                }
                // Content, shared dimension, and correlation columns.
                _ => Cell::text(None::<&str>),
            })
            .collect();
        let row = StagedRow::new(Arc::clone(schema), cells)
            .inspect_err(|error| {
                tracing::error!(%error, %execution, "an execution status row cannot be built");
            })
            .ok();
        Self::Status { row, attribution }
    }

    /// The grouped source activity this write records: the owner, subject,
    /// Verifier, and group of a supplied input record or a result's summary
    /// row, or `None` when the write is no grouped Verifier evidence or names
    /// no owner. A group execution's own selector record is not new source
    /// activity; its result is.
    fn group_activity(&self) -> Option<GroupActivity> {
        let row = match self {
            Self::ExecutionInputs { row, .. } => {
                if row.row.text("origin") == Some("group") {
                    return None;
                }
                &row.row
            }
            Self::Result { payload, .. } => payload
                .rows()
                .iter()
                .find(|row| ScribeTable::from_fqn(row.table) == Some(ScribeTable::Results))
                .map(|row| &row.row)?,
            Self::Audit(_)
            | Self::QueryProfile(_)
            | Self::Capture(_)
            | Self::ServerSpans { .. }
            | Self::Object { .. }
            | Self::ExecutionState { .. }
            | Self::Fenced { .. }
            | Self::FencedRows { .. }
            | Self::Rum { .. }
            | Self::UsageDelivery { .. }
            | Self::StorageHourly { .. }
            | Self::Status { .. } => {
                return None;
            }
        };
        let cell = |name: &str| row.text(name);
        let group_id = GroupId::new(cell("group_id")?).ok()?;
        Some(GroupActivity {
            owner_card_uid: CardUid::new(cell(WORKLOAD_CARD_UID)?).ok()?,
            card_uid: CardUid::new(cell(SUBJECT_CARD_UID)?).ok()?,
            verifier_card_uid: CardUid::new(cell("verifier_card_uid")?).ok()?,
            group_id,
        })
    }
}

/// The destinations the Scribe outbox writes: retained audit history and
/// executed query profiles, the two gateway capture tables, the four Verifier
/// tables, the storage object inventory, the tenant usage table, and the pull
/// request review generations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScribeTable {
    /// `bifrost.system.audit_log`, one row per authorization decision.
    AuditLog,
    /// `bifrost.system.query_profiles`, one row per profiled query.
    QueryProfiles,
    /// `bifrost.gateway.calls`, one row per captured call.
    Calls,
    /// `bifrost.traces.spans`, one span per captured attempt or server span.
    Spans,
    /// `bifrost.verification.results`, one canonical summary row per judgment.
    Results,
    /// `bifrost.verification.execution_outputs`, one detailed output per
    /// judgment.
    ExecutionOutputs,
    /// `bifrost.verification.execution_inputs`, one row per execution's inputs.
    ExecutionInputs,
    /// `bifrost.storage.objects`, one row per completed or deleted object.
    Objects,
    /// `bifrost.verification.execution_events`, one row per accepted
    /// revision of an execution's recoverable state.
    ExecutionEvents,
    /// `bifrost.verification.evidence`, one row per subscriber acceptance of
    /// published deferred evidence.
    Evidence,
    /// `bifrost.verification.approvals`, one row per decided approval
    /// occurrence.
    Approvals,
    /// `bifrost.experiments.runs`, one row per Run revision.
    ExperimentRuns,
    /// `bifrost.experiments.parameters`, one row per fixed parameter.
    ExperimentParameters,
    /// `bifrost.experiments.metrics`, one row per metric observation.
    ExperimentMetrics,
    /// `bifrost.experiments.hardware`, one row per hardware measurement.
    ExperimentHardware,
    /// `bifrost.experiments.artifacts`, one row per file/plot or native table output reference.
    ExperimentArtifacts,
    /// `bifrost.experiments.run_cards`, one row per registered Card linked to a Run.
    ExperimentRunCards,
    /// `bifrost.rum.events`, one row per accepted browser event.
    RumEvents,
    /// `bifrost.system.usage_hourly`, one row per tenant, ingestion hour,
    /// source, and meter version of a usage delivery.
    UsageHourly,
    /// `bifrost.system.storage_hourly`, one row per tenant, UTC hour, and
    /// object origin of a reconciled storage pass.
    StorageHourly,
    /// `bifrost.github.pull_request_reviews`, one row per execution admitted
    /// for a pull request review generation.
    PullRequestReviews,
}

impl ScribeTable {
    /// Every destination, in a fixed order.
    const ALL: [Self; 21] = [
        Self::AuditLog,
        Self::QueryProfiles,
        Self::Calls,
        Self::Spans,
        Self::Results,
        Self::ExecutionOutputs,
        Self::ExecutionInputs,
        Self::Objects,
        Self::ExecutionEvents,
        Self::Evidence,
        Self::Approvals,
        Self::ExperimentRuns,
        Self::ExperimentParameters,
        Self::ExperimentMetrics,
        Self::ExperimentHardware,
        Self::ExperimentArtifacts,
        Self::ExperimentRunCards,
        Self::RumEvents,
        Self::UsageHourly,
        Self::StorageHourly,
        Self::PullRequestReviews,
    ];

    /// Fully qualified table name, which the peer RPC carries.
    #[must_use]
    pub const fn fqn(self) -> &'static str {
        match self {
            Self::AuditLog => "bifrost.system.audit_log",
            Self::QueryProfiles => "bifrost.system.query_profiles",
            Self::Calls => "bifrost.gateway.calls",
            Self::Spans => "bifrost.traces.spans",
            Self::Results => "bifrost.verification.results",
            Self::ExecutionOutputs => "bifrost.verification.execution_outputs",
            Self::ExecutionInputs => "bifrost.verification.execution_inputs",
            Self::Objects => "bifrost.storage.objects",
            Self::ExecutionEvents => "bifrost.verification.execution_events",
            Self::Evidence => "bifrost.verification.evidence",
            Self::Approvals => "bifrost.verification.approvals",
            Self::ExperimentRuns => "bifrost.experiments.runs",
            Self::ExperimentParameters => "bifrost.experiments.parameters",
            Self::ExperimentMetrics => "bifrost.experiments.metrics",
            Self::ExperimentHardware => "bifrost.experiments.hardware",
            Self::ExperimentArtifacts => "bifrost.experiments.artifacts",
            Self::ExperimentRunCards => "bifrost.experiments.run_cards",
            Self::RumEvents => "bifrost.rum.events",
            Self::UsageHourly => wyrd_spec::usage::USAGE_HOURLY_TABLE,
            Self::StorageHourly => wyrd_spec::usage::STORAGE_HOURLY_TABLE,
            Self::PullRequestReviews => "bifrost.github.pull_request_reviews",
        }
    }

    /// Resolves a fully qualified name to a destination, refusing any other
    /// table.
    pub(crate) fn from_fqn(fqn: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|table| table.fqn() == fqn)
    }

    /// Whether this destination is a Verifier result table.
    pub(crate) const fn is_result(self) -> bool {
        matches!(self, Self::Results | Self::ExecutionOutputs)
    }

    /// Logical Bifrost table this destination names.
    fn table_ref(self) -> TableRef {
        match self {
            Self::AuditLog => TableRef::new(BifrostNamespace::Audit, AuditLogTable::NAME),
            Self::QueryProfiles => TableRef::new(BifrostNamespace::Audit, QueryProfilesTable::NAME),
            Self::Calls => TableRef::new(BifrostNamespace::Gateway, CallsTable::NAME),
            Self::Spans => TableRef::new(BifrostNamespace::Traces, SpansTable::NAME),
            Self::Results => TableRef::new(BifrostNamespace::Verification, ResultsTable::NAME),
            Self::ExecutionOutputs => {
                TableRef::new(BifrostNamespace::Verification, ExecutionOutputsTable::NAME)
            }
            Self::ExecutionInputs => {
                TableRef::new(BifrostNamespace::Verification, ExecutionInputsTable::NAME)
            }
            Self::Objects => TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME),
            Self::ExecutionEvents => {
                TableRef::new(BifrostNamespace::Verification, ExecutionEventsTable::NAME)
            }
            Self::Evidence => TableRef::new(BifrostNamespace::Verification, EvidenceTable::NAME),
            Self::Approvals => TableRef::new(BifrostNamespace::Verification, ApprovalsTable::NAME),
            Self::ExperimentRuns => TableRef::new(BifrostNamespace::Experiments, RunsTable::NAME),
            Self::ExperimentParameters => {
                TableRef::new(BifrostNamespace::Experiments, ParametersTable::NAME)
            }
            Self::ExperimentMetrics => {
                TableRef::new(BifrostNamespace::Experiments, MetricsTable::NAME)
            }
            Self::ExperimentHardware => {
                TableRef::new(BifrostNamespace::Experiments, HardwareTable::NAME)
            }
            Self::ExperimentArtifacts => {
                TableRef::new(BifrostNamespace::Experiments, ArtifactsTable::NAME)
            }
            Self::ExperimentRunCards => {
                TableRef::new(BifrostNamespace::Experiments, RunCardsTable::NAME)
            }
            Self::RumEvents => TableRef::new(BifrostNamespace::Rum, RumEventsTable::NAME),
            Self::UsageHourly => TableRef::new(BifrostNamespace::Audit, UsageHourlyTable::NAME),
            Self::StorageHourly => TableRef::new(BifrostNamespace::Audit, StorageHourlyTable::NAME),
            Self::PullRequestReviews => {
                TableRef::new(BifrostNamespace::Github, PullRequestReviewsTable::NAME)
            }
        }
    }
}

/// Why Scribe did not acknowledge one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScribeRefusal {
    /// Scribe refused the frame for backpressure.
    #[error("scribe saturated")]
    Saturated,
    /// No Scribe acknowledged: none is reachable yet, or it is closed or
    /// failing.
    #[error("scribe unavailable")]
    Unavailable,
    /// Scribe refused the frame terminally, for example as malformed.
    #[error("scribe rejected the frame")]
    Rejected,
    /// Scribe acknowledged every frame, but recording grouped activity
    /// failed; the slice is retried.
    #[error("group scheduling failed")]
    Scheduling,
}

impl ScribeRefusal {
    /// Closed metric label and diagnostic reason of this refusal.
    const fn reason(self) -> &'static str {
        match self {
            Self::Saturated => "saturated",
            Self::Unavailable => "unavailable",
            Self::Rejected => "rejected",
            Self::Scheduling => "scheduling",
        }
    }

    /// Classifies an in-process Scribe refusal.
    ///
    /// Backpressure and a full WAL are saturation; a closed or failing writer
    /// is unavailable; anything else refuses this frame for good.
    pub(crate) fn from_scribe(error: &ScribeError) -> Self {
        match error {
            ScribeError::IngestBusy { .. } | ScribeError::WalDiskFull => Self::Saturated,
            ScribeError::IngressClosed | ScribeError::Internal { .. } => Self::Unavailable,
            _ => Self::Rejected,
        }
    }

    /// Classifies a peer Scribe's gRPC refusal by status code.
    ///
    /// The peer service projects Scribe errors through Gate's one ingest
    /// status mapping, so saturation arrives as `ResourceExhausted`, and a
    /// closed or failing writer, like an unreachable peer, as `Unavailable`
    /// or `Internal`. A call that outlived its channel deadline arrives as
    /// `Cancelled` from tonic's client timeout or `DeadlineExceeded` from the
    /// peer, and is retried like an unreachable peer.
    fn from_code(code: Code) -> Self {
        match code {
            Code::ResourceExhausted => Self::Saturated,
            Code::Unavailable
            | Code::Internal
            | Code::DeadlineExceeded
            | Code::Cancelled
            | Code::Unknown => Self::Unavailable,
            _ => Self::Rejected,
        }
    }
}

/// The rows of one prepared frame, as its route submits them.
#[derive(Debug, Clone)]
pub(crate) enum FramePayload {
    /// The rows as one Arrow IPC stream, which the peer plane carries and
    /// its receiving Scribe validates in full.
    Ipc(Bytes),
    /// The rows the server built in process, handed to the pod's own Scribe
    /// as canonical batches, never encoded.
    Rows {
        /// The frame's rows, in their own buffers.
        rows: RecordBatch,
        /// The rows' sliced Arrow bytes, which Scribe's request ceiling
        /// measures in place of a stream length.
        wire_bytes: usize,
    },
}

impl FramePayload {
    /// Length of the frame's encoded stream, or its rows' sliced Arrow bytes
    /// in process.
    fn wire_bytes(&self) -> usize {
        match self {
            Self::Ipc(ipc) => ipc.len(),
            Self::Rows { wire_bytes, .. } => *wire_bytes,
        }
    }
}

/// The rows `payload` carries as one Arrow IPC stream: its own stream, or
/// its canonical batches encoded, for test doubles that record what a frame
/// carried.
///
/// # Panics
///
/// Panics when canonical batches do not encode.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn payload_ipc(payload: &IngressPayload) -> Bytes {
    match payload {
        IngressPayload::ArrowIpc(ipc) => ipc.clone(),
        IngressPayload::Canonical(canonical) => {
            let Some(first) = canonical.batches.first() else {
                return Bytes::new();
            };
            let mut writer =
                StreamWriter::try_new(Vec::new(), first.schema_ref()).expect("the stream opens");
            for batch in &canonical.batches {
                writer.write(batch).expect("the batch encodes");
            }
            Bytes::from(writer.into_inner().expect("the stream closes"))
        }
    }
}

/// One prepared frame bound for one tenant's destination.
///
/// The sink and the peer service both submit through [`Self::into_frame`],
/// so a frame admits the same rows under the same identity in-process and
/// over the peer plane.
#[derive(Debug, Clone)]
pub(crate) struct ScribeBatch {
    /// Tenant the rows belong to.
    pub(crate) tenant: DataTenantId,
    /// Destination table.
    pub(crate) table: ScribeTable,
    /// Identity, derived from the slice's idempotency key and the frame's
    /// place in the slice, that Scribe deduplicates resubmissions on.
    pub(crate) batch_id: Uuid,
    /// Request the frame is admitted under.
    pub(crate) request_id: RequestId,
    /// The rows; every row but an audit decision carries the subject and
    /// actor Scribe stamps on it.
    pub(crate) payload: FramePayload,
}

impl ScribeBatch {
    /// Builds the Scribe frame for this batch.
    ///
    /// Every frame is row-attributed: Scribe stamps each row's own carried
    /// subject and actor, workload, and request — an audit decision's being
    /// the decision's own — and authorizes each row's `subject_card_uid`
    /// against the UID-bearing Cards the rows name, which the producing owner
    /// authorized before staging. Every frame names the platform audit
    /// principal, the no-verified-caller marker, as its required tenant
    /// principal; it grants nothing, since every write here is server-internal
    /// and evaluates no permission. With `cards`, each row's shared dimensions
    /// are stamped from the descriptors of its own carried workload and
    /// subject, so a mixed-origin frame keeps every producer's context.
    /// In-process rows travel as canonical batches through Scribe's ordinary
    /// admission, which keeps its tenant, schema, reserved-column, envelope,
    /// and Card-scope checks; an encoded stream is decoded and validated in
    /// full.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeRefusal::Unavailable`] when the tenant registry cannot
    /// be read, so the frame is retried.
    pub(crate) async fn into_frame(
        self,
        cards: Option<&CardRegistry>,
    ) -> Result<ScribeIngressFrame, ScribeRefusal> {
        let dimensions = match (cards, &self.payload) {
            (Some(cards), FramePayload::Ipc(ipc)) => {
                Some(cards.row_dimensions(self.tenant, ipc).await)
            }
            (Some(cards), FramePayload::Rows { rows, .. }) => {
                Some(cards.batch_row_dimensions(self.tenant, rows).await)
            }
            (None, _) => None,
        }
        .transpose()
        .map_err(|_| ScribeRefusal::Unavailable)?;
        let attributed_cards = match &self.payload {
            FramePayload::Ipc(ipc) => native_card_uids(ipc),
            FramePayload::Rows { rows, .. } => batch_card_uids(rows),
        };
        let measured_wire_bytes = self.payload.wire_bytes();
        Ok(ScribeIngressFrame {
            attributed_cards: Some(attributed_cards).filter(|uids| !uids.is_empty()),
            dimensions,
            attribution: StampedAttribution::Rows,
            workload: None,
            principal: Principal::new(
                PLATFORM_AUDIT_PRINCIPAL,
                PrincipalKind::User,
                self.tenant,
                PermissionSet::new(),
            ),
            authenticated_tenant: self.tenant,
            table: self.table.table_ref(),
            expected_schema_fingerprint: None,
            table_version: None,
            request_id: self.request_id,
            batch_id: self.batch_id,
            measured_wire_bytes,
            payload: match self.payload {
                FramePayload::Ipc(ipc) => IngressPayload::ArrowIpc(ipc),
                FramePayload::Rows { rows, .. } => {
                    IngressPayload::Canonical(CanonicalIngress::unreserved(vec![rows]))
                }
            },
        })
    }
}

/// Live, ready Scribes reachable over the peer plane, with one reusable
/// channel each.
///
/// The roster is read from cluster membership on every attempt, so a Scribe
/// that joins, leaves, or stops being ready is followed without restart.
pub(crate) struct ScribePeers {
    /// Authoritative cluster membership.
    cluster: Arc<ClusterRegistry>,
    /// Cluster mTLS identity presented to every peer Scribe.
    tls: BifrostPeerTls,
    /// Reusable channel per Scribe node, keyed with the endpoint it dials.
    ///
    /// An entry is replaced when membership names another endpoint for the
    /// node and dropped when the node leaves the roster. The lock is never
    /// held across an await.
    channels: Mutex<HashMap<NodeId, (String, Channel)>>,
    /// Deadline of every call on a channel built here;
    /// [`PEER_SUBMIT_TIMEOUT`] outside tests.
    timeout: Duration,
}

impl ScribePeers {
    /// Returns the channel of the Scribe that serves write `attempt`.
    ///
    /// Ready Scribes are ordered by node id and attempts rotate across them,
    /// so a retry after a refusal is redirected to the next Scribe. A cached
    /// channel is reused while its endpoint matches; otherwise a lazy channel
    /// is built, so a connect failure surfaces on the RPC itself. Every call
    /// on the channel carries [`Self::timeout`], so a silent peer cannot hold
    /// a tenant's slice.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeRefusal::Unavailable`] when no Scribe is live and
    /// ready or its endpoint is invalid.
    fn channel(&self, attempt: usize) -> Result<Channel, ScribeRefusal> {
        let snapshot = self.cluster.snapshot();
        let mut scribes = snapshot
            .live_scribes()
            .into_iter()
            .filter(|lease| lease.ready)
            .map(|lease| (lease.key.node_id, lease.address.as_str()))
            .collect::<Vec<_>>();
        if scribes.is_empty() {
            return Err(ScribeRefusal::Unavailable);
        }
        scribes.sort_by_key(|(node_id, _)| node_id.as_uuid());
        let (node_id, endpoint) = scribes[attempt % scribes.len()];
        let mut channels = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        channels.retain(|cached, _| scribes.iter().any(|(node, _)| node == cached));
        if let Some((cached, channel)) = channels.get(&node_id)
            && cached == endpoint
        {
            return Ok(channel.clone());
        }
        let channel = self
            .tls
            .endpoint(endpoint.to_owned())
            .map_err(|_| ScribeRefusal::Unavailable)?
            .timeout(self.timeout)
            .connect_lazy();
        channels.insert(node_id, (endpoint.to_owned(), channel.clone()));
        Ok(channel)
    }

    /// Submits `batch` to the Scribe serving `attempt` and waits for its ACK.
    ///
    /// # Errors
    ///
    /// Returns the [`ScribeRefusal`] the peer's status code classifies, or
    /// [`ScribeRefusal::Unavailable`] when no Scribe can be dialed or it did
    /// not answer before the channel's deadline.
    ///
    /// # Panics
    ///
    /// Panics when `batch` holds in-process rows rather than its encoded
    /// stream, which [`ScribeSink::deliver`] rules out by preparing every
    /// frame for the route it submits on.
    async fn submit(&self, batch: &ScribeBatch, attempt: usize) -> Result<(), ScribeRefusal> {
        let FramePayload::Ipc(ipc) = &batch.payload else {
            panic!("a peer frame keeps its encoded stream");
        };
        let mut client = ScribeCapturePeerServiceClient::new(self.channel(attempt)?);
        client
            .ingest_capture(IngestCaptureRequest {
                tenant_id: batch.tenant.to_string(),
                table: batch.table.fqn().to_owned(),
                batch_id: batch.batch_id.to_string(),
                request_id: batch.request_id.as_str().to_owned(),
                arrow_ipc: ipc.clone(),
            })
            .await
            .map(|_| ())
            .map_err(|status| ScribeRefusal::from_code(status.code()))
    }
}

/// Where the sink submits.
pub(crate) enum ScribeRoute {
    /// Scribe runs in this pod and acknowledges in-process; frames are
    /// described from the tenant registry when one is given.
    Local(Arc<dyn Scribe>, Option<CardRegistry>),
    /// This pod runs no Scribe and submits over the peer plane.
    Peer(ScribePeers),
}

impl ScribeRoute {
    /// Selects the route from this process's own dependencies.
    ///
    /// A local Scribe wins. Otherwise a pod with a peer-plane identity
    /// submits to the ready Scribes in `cluster` membership, whatever other
    /// roles it runs. A process with neither reaches no Scribe.
    pub(crate) fn select(
        local: Option<&Arc<vala_bifrost_redux::scribe::ScribeImpl>>,
        cluster: &Arc<ClusterRegistry>,
        tls: Option<&BifrostPeerTls>,
        cards: Option<CardRegistry>,
    ) -> Option<Self> {
        match (local, tls) {
            (Some(scribe), _) => Some(Self::Local(Arc::clone(scribe) as Arc<dyn Scribe>, cards)),
            (None, Some(tls)) => Some(Self::Peer(ScribePeers {
                cluster: Arc::clone(cluster),
                tls: tls.clone(),
                channels: Mutex::new(HashMap::new()),
                timeout: PEER_SUBMIT_TIMEOUT,
            })),
            (None, None) => None,
        }
    }

    /// Whether this route submits to the pod's own Scribe, which takes the
    /// rows of a prepared frame in process.
    const fn in_process(&self) -> bool {
        matches!(self, Self::Local(..))
    }

    /// Submits `batch` once along this route.
    ///
    /// # Errors
    ///
    /// Returns the classified Scribe refusal.
    async fn submit(&self, batch: &ScribeBatch, attempt: usize) -> Result<(), ScribeRefusal> {
        match self {
            Self::Local(scribe, cards) => scribe
                .ingest_frame(batch.clone().into_frame(cards.as_ref()).await?)
                .await
                .map(|_| ())
                .map_err(|error| ScribeRefusal::from_scribe(&error)),
            Self::Peer(peers) => peers.submit(batch, attempt).await,
        }
    }
}

/// Most tenant span copies one process holds unwritten at once.
///
/// The outbox admits at most [`SCRIBE_CAPACITY`] writes, a quarter of them
/// unreserved; this smaller cap on the span producer keeps a sustained Scribe
/// outage's span copies from filling that unreserved share ahead of audit and
/// capture writes.
const TENANT_SPAN_PERMITS: usize = 2_048;

/// Stages the tenant copies of server spans on the process Scribe outbox.
///
/// Telemetry hands each copy over as its span ends, already reduced to the
/// tenant's safe fields; staging returns at once, so a slow or unavailable
/// Scribe never reaches the request. Each staged copy holds one of
/// [`TENANT_SPAN_PERMITS`]; when none is free the copy is dropped and counted
/// lost instead of waiting.
pub(crate) struct ServerSpanSink {
    /// The process outbox every Scribe write is staged on.
    outbox: Arc<ScribeOutbox>,
    /// Permits for copies staged and not yet written, consumed, or abandoned.
    permits: Arc<Semaphore>,
    /// This server's platform diagnostic writer, attached once boot has
    /// composed the outbox when self-collection is enabled. Diagnostics that
    /// end before it is attached, or on a server that does not self-collect,
    /// are dropped.
    diagnostics: std::sync::OnceLock<crate::components::platform::telemetry::DiagnosticWriter>,
}

impl ServerSpanSink {
    /// Stages copies on `outbox` under a full permit pool.
    pub(crate) fn new(outbox: Arc<ScribeOutbox>) -> Self {
        Self {
            outbox,
            permits: Arc::new(Semaphore::new(TENANT_SPAN_PERMITS)),
            diagnostics: std::sync::OnceLock::new(),
        }
    }

    /// Start self-collecting through `writer`; a second attach is ignored.
    pub(crate) fn attach_diagnostics(
        &self,
        writer: crate::components::platform::telemetry::DiagnosticWriter,
    ) {
        let _ = self.diagnostics.set(writer);
    }

    /// This server's diagnostic writer, once attached.
    pub(crate) fn diagnostics(
        &self,
    ) -> Option<&crate::components::platform::telemetry::DiagnosticWriter> {
        self.diagnostics.get()
    }
}

impl wyrd_telemetry::TenantSpanSink for ServerSpanSink {
    /// Stages one copy for the route's tenant under its attribution, or
    /// drops and counts it lost when every permit is held.
    fn stage(&self, route: wyrd_telemetry::TenantSpanRoute, span: ResourceSpans) {
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            count_lost::<ScribeSink>(1, LossReason::Shed);
            return;
        };
        self.outbox.stage(
            route.tenant,
            ScribeWrite::ServerSpans {
                attribution: route.attribution,
                spans: Box::new(span),
                permit,
            },
        );
    }

    /// Stages one safe diagnostic through the attached writer, or drops it
    /// and counts it `unattached` when no writer is attached yet.
    fn stage_diagnostic(&self, span: ResourceSpans) {
        match self.diagnostics.get() {
            Some(writer) => writer.stage(&self.outbox, span),
            None => metrics::counter!(
                crate::components::platform::telemetry::PLATFORM_DIAGNOSTICS_DROPPED_TOTAL,
                "reason" => "unattached"
            )
            .increment(1),
        }
    }
}

/// One timed stage of a Scribe outbox write; see
/// [`crate::app::metrics::SCRIBE_OUTBOX_STAGE_SECONDS`].
#[derive(Debug, Clone, Copy)]
enum Stage {
    /// Projecting a write's rows into frames.
    Frames,
    /// A chunk's wait for a delivery permit.
    Permit,
    /// A chunk's wait for the blocking pool to start its encoding.
    EncodeQueue,
    /// A chunk's encoding.
    Encode,
    /// One stream's submission until Scribe answers it.
    Submit,
}

impl Stage {
    /// Records the time since `started` as one observation of this stage,
    /// only while benchmarking; an ordinary server records nothing.
    fn since(self, started: Instant) {
        if !wyrd_benchmark::enabled() {
            return;
        }
        let stage = match self {
            Self::Frames => "frames",
            Self::Permit => "permit",
            Self::EncodeQueue => "encode_queue",
            Self::Encode => "encode",
            Self::Submit => "submit",
        };
        metrics::histogram!(crate::app::metrics::SCRIBE_OUTBOX_STAGE_SECONDS, "stage" => stage)
            .record(started.elapsed().as_secs_f64());
    }
}

/// Groups, encodes, identifies, and submits one tenant's logical writes.
pub struct ScribeSink {
    /// Submission route selected at boot; `None` reaches no Scribe.
    route: Option<ScribeRoute>,
    /// Write attempts so far; every frame of one attempt goes to the same
    /// peer Scribe, and a retry rotates to the next.
    attempts: AtomicUsize,
    /// Largest rows, in memory and encoded, one frame carries; see
    /// [`frame_budget`].
    frame_budget: usize,
    /// Wyrd Postgres owner recording acknowledged grouped activity; `None`
    /// schedules no group.
    groups: Option<WyrdPostgres>,
    /// The process's [`SCRIBE_DELIVERIES`] permits; each delivery
    /// holds one from the start of its encoding until Scribe answers it.
    deliveries: Arc<Semaphore>,
    /// Parks every encoding after it starts, so a test can cancel its waiter.
    #[cfg(test)]
    encoding_hold: Option<Arc<EncodingHold>>,
}

/// Test seam that parks each encoding on the blocking pool once it starts.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct EncodingHold {
    /// Encodings started so far, and whether parked encodings may finish.
    /// One mutex guards both because `changed` waits on either.
    state: Mutex<HoldState>,
    /// Wakes parked encodings and waiters on the started count.
    changed: std::sync::Condvar,
}

/// The state [`EncodingHold`] guards.
#[cfg(test)]
#[derive(Default)]
struct HoldState {
    /// Encodings started so far.
    started: usize,
    /// Whether parked encodings may finish.
    released: bool,
}

#[cfg(test)]
impl EncodingHold {
    /// Counts one started encoding, then blocks until released.
    ///
    /// The wait is bounded so a failed assertion cannot leave the runtime's
    /// shutdown joined on parked blocking threads forever.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    fn park(&self) {
        let mut state = self.state.lock().expect("hold");
        state.started += 1;
        self.changed.notify_all();
        drop(
            self.changed
                .wait_timeout_while(state, Duration::from_secs(30), |state| !state.released)
                .expect("hold"),
        );
    }

    /// Blocks until `count` encodings have started.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub(crate) fn wait_started(&self, count: usize) {
        drop(
            self.changed
                .wait_while(self.state.lock().expect("hold"), |state| {
                    state.started < count
                })
                .expect("hold"),
        );
    }

    /// Encodings started so far.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub(crate) fn started(&self) -> usize {
        self.state.lock().expect("hold").started
    }

    /// Lets every parked and later encoding finish.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub(crate) fn release(&self) {
        self.state.lock().expect("hold").released = true;
        self.changed.notify_all();
    }
}

impl ScribeSink {
    /// The default outbox limits, [`SCRIBE_CAPACITY`] writes and
    /// [`SCRIBE_BYTES`] bytes, for outboxes built without a configuration.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) const DEFAULT_LIMITS: OutboxLimits = OutboxLimits {
        items: SCRIBE_CAPACITY,
        bytes: SCRIBE_BYTES,
    };

    /// Starts an outbox submitting along `route`, or dropping every write
    /// when `route` is `None`, at the default capacity.
    ///
    /// `request_bytes` is the deployment's configured Scribe request ceiling
    /// (`scribe.ingest_request_bytes`), which every Scribe a frame can reach
    /// enforces.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, because the writer task is
    /// spawned immediately.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub(crate) fn outbox(route: Option<ScribeRoute>, request_bytes: usize) -> Arc<ScribeOutbox> {
        Self::bounded_outbox(route, request_bytes, Self::DEFAULT_LIMITS, None, None)
    }

    /// Starts an outbox like [`Self::outbox`] admitting at most `limits`
    /// writes and bytes (`scribe.outbox_capacity` and `scribe.outbox_bytes`),
    /// recording acknowledged grouped activity through `groups`, and
    /// charging every admitted write to the process `memory` ledger until it
    /// is written or lost, each when given.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, because the writer task is
    /// spawned immediately.
    #[must_use]
    pub(crate) fn bounded_outbox(
        route: Option<ScribeRoute>,
        request_bytes: usize,
        limits: OutboxLimits,
        groups: Option<WyrdPostgres>,
        memory: Option<&wyrd_runtime::resources::ByteLedger>,
    ) -> Arc<ScribeOutbox> {
        let sink = Self::new(route, request_bytes, groups);
        match memory {
            Some(memory) => Outbox::charging(sink, SCRIBE_WRITERS, limits, memory),
            None => Outbox::new(sink, SCRIBE_WRITERS, limits),
        }
    }

    /// A sink submitting along `route` in frames sized for `request_bytes`,
    /// holding the process's [`SCRIBE_DELIVERIES`] permits.
    fn new(route: Option<ScribeRoute>, request_bytes: usize, groups: Option<WyrdPostgres>) -> Self {
        Self {
            route,
            attempts: AtomicUsize::new(0),
            frame_budget: frame_budget(request_bytes),
            groups,
            deliveries: Arc::new(Semaphore::new(SCRIBE_DELIVERIES)),
            #[cfg(test)]
            encoding_hold: None,
        }
    }

    /// Starts an outbox submitting in-process to `scribe`, standing in for a
    /// pod's own Scribe at the default request ceiling, and recording
    /// acknowledged grouped activity through `groups` and describing each
    /// frame's Cards from its registry, when given.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn local_outbox(
        scribe: Arc<dyn Scribe>,
        groups: Option<WyrdPostgres>,
    ) -> Arc<ScribeOutbox> {
        Self::bounded_outbox(
            Some(ScribeRoute::Local(
                scribe,
                groups.clone().map(CardRegistry::new),
            )),
            vala_bifrost_redux::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            Self::DEFAULT_LIMITS,
            groups,
            None,
        )
    }

    /// Record the grouped activity of every acknowledged, not lost write of
    /// `items` in one `tenant` transaction.
    ///
    /// Issues nothing when no write is grouped evidence or no Postgres owner
    /// was given.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeRefusal::Scheduling`] when the transaction fails, so
    /// the outbox retries the slice; Scribe's batch-id fence absorbs its
    /// resubmitted frames.
    async fn schedule_groups(
        &self,
        tenant: DataTenantId,
        items: &[ScribeWrite],
        lost: &BTreeSet<usize>,
    ) -> Result<(), ScribeRefusal> {
        let Some(postgres) = &self.groups else {
            return Ok(());
        };
        let activity: Vec<GroupActivity> = items
            .iter()
            .enumerate()
            .filter(|(index, _)| !lost.contains(index))
            .filter_map(|(_, item)| item.group_activity())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if activity.is_empty() {
            return Ok(());
        }
        let recorded = async {
            let mut conn = postgres.tenant_conn(tenant).await?;
            VerifierExecutionQueue::default()
                .record_group_activity(&mut conn, &activity)
                .await?;
            conn.commit().await?;
            Ok::<_, wyrd_sql::SqlError>(())
        };
        recorded.await.map_err(|error| {
            tracing::warn!(outbox = Self::NAME, %tenant, %error, "grouped activity could not be recorded; the slice will be retried");
            ScribeRefusal::Scheduling
        })
    }

    /// Index acknowledged results in one tenant transaction. Redelivery uses
    /// the same occurrence keys, including fanout and repeat coordinates.
    ///
    /// # Errors
    /// Returns a retryable refusal when the history index cannot be written.
    async fn index_requirements(
        &self,
        tenant: DataTenantId,
        items: &[ScribeWrite],
        lost: &BTreeSet<usize>,
    ) -> Result<(), ScribeRefusal> {
        let entries = items
            .iter()
            .enumerate()
            .filter(|(i, _)| !lost.contains(i))
            .filter_map(|(_, item)| match item {
                ScribeWrite::Result { payload, .. } => Some(payload.history()),
                _ => None,
            })
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return Ok(());
        }
        let Some(postgres) = &self.groups else {
            return Err(ScribeRefusal::Scheduling);
        };
        let recorded = async {
            let mut conn = postgres.tenant_conn(tenant).await?;
            wyrd_sql::queries::requirement_history::record(&mut conn, &entries).await?;
            conn.commit().await?;
            Ok::<_, wyrd_sql::SqlError>(())
        }
        .await;
        recorded.map_err(|error| {
            tracing::warn!(%tenant, %error, "requirement history could not be indexed; the result will be retried");
            ScribeRefusal::Scheduling
        })
    }

    /// Whether this sink reaches any Scribe, in-process or over the peer plane.
    #[must_use]
    pub const fn reaches_scribe(&self) -> bool {
        self.route.is_some()
    }
}

/// Slice position of the write that contributed one row, and the subject and
/// actor Scribe stamps on it.
pub(crate) type Owner = (usize, Attribution);

/// One frame being assembled from consecutive rows of one destination.
struct Frame {
    /// Persisted identity of a frame that is one write's own batch, an
    /// execution state revision's batch or a Verifier result's `result_id`,
    /// which replaces the slice's idempotency key and position in its batch
    /// ids; `None` for a frame shared by the slice's writes.
    key: Option<Uuid>,
    /// Destination table.
    table: ScribeTable,
    /// The rows, all of one schema, shared with every [`Chunk`] cut from
    /// them so no attempt copies a part.
    parts: Arc<Vec<Part>>,
    /// Owner of each row, in row order.
    owners: Vec<Owner>,
}

impl Frame {
    /// Adds `part`, bound for `table` and owned row by row by `owners`, to
    /// the latest frame of `frames` it shares a destination and schema with,
    /// or opens a new frame for it.
    ///
    /// Attribution never splits a frame: each row carries its own pair, so
    /// one frame holds the rows of every caller in the slice.
    fn absorb(frames: &mut Vec<Self>, table: ScribeTable, part: Part, owners: Vec<Owner>) {
        match frames
            .iter_mut()
            .rev()
            .find(|frame| frame.shares(table, &part))
        {
            Some(frame) => {
                // The frame is still being assembled, so no chunk shares
                // its parts and this never copies them.
                Arc::make_mut(&mut frame.parts).push(part);
                frame.owners.extend(owners);
            }
            None => frames.push(Self {
                key: None,
                table,
                parts: Arc::new(vec![part]),
                owners,
            }),
        }
    }

    /// Whether `part`, bound for `table`, shares this frame's destination
    /// and schema, so one Scribe frame can carry both.
    fn shares(&self, table: ScribeTable, part: &Part) -> bool {
        self.key.is_none() && self.table == table && {
            let (ours, theirs) = (self.parts[0].schema(), part.schema());
            Arc::ptr_eq(ours, theirs) || ours == theirs
        }
    }

    /// The [`Chunk`] of this frame's `rows` rows starting at row `first`,
    /// held by the frame's parts in `parts`.
    fn chunk(&self, first: usize, rows: usize, parts: Range<usize>) -> Chunk {
        Chunk {
            table: self.table,
            parts: Arc::clone(&self.parts),
            range: parts,
            owners: self.owners[first..first + rows].to_vec(),
        }
    }
}

impl ScribeSink {
    /// Groups `items` into frames, in first-seen destination order.
    ///
    /// Rows join the latest frame they share a destination and schema with,
    /// and otherwise open a new one, so the frames of an identical slice are
    /// identical. Attribution never splits a frame: every row carries its own
    /// subject and actor, so a slice of many callers' writes still forms one
    /// frame per destination. Nothing is sized per row: one
    /// row's batch allocates many times the bytes it holds, and measuring each
    /// row on the writer cost more than the write itself. [`Self::chunks`]
    /// cuts each frame into budget-sized chunks from one measured row. No write
    /// keys its frame by request: a gateway call row carries its admitting
    /// request as content, like an audit decision, so captures of many calls
    /// share a frame. Captures are gathered after the other writes' rows and
    /// projected in consecutive groups whose estimated call rows, attribution
    /// included, fit `budget`, so each group's batch is built by one payload
    /// concatenation and delivered without a split; a capture larger than
    /// `budget` is its own group. A queued Verifier result's output and
    /// summary are each their own one-row frame keyed by its `result_id`, so
    /// every delivery of a selected result, in any slice, resubmits the same
    /// two batch ids and Scribe's batch-id fence keeps each row once; a direct
    /// result, which nothing awaits, joins the shared frames. Result
    /// summary frames are moved after every detail frame, so a visible
    /// summary's details were acknowledged first. A pull-request execution's
    /// input record is likewise its own frame keyed by its `execution_id`,
    /// so a redelivered webhook restaging a reserved execution resubmits
    /// the batch id its first staging used. Positions of writes that cannot be projected
    /// are added to `lost`.
    fn frames(items: &[ScribeWrite], budget: usize, lost: &mut BTreeSet<usize>) -> Vec<Frame> {
        let mut frames: Vec<Frame> = Vec::new();
        let mut captures: Vec<(usize, &CallCapture)> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if let ScribeWrite::Capture(capture) = item {
                captures.push((index, capture));
                continue;
            }
            if let ScribeWrite::ExecutionState {
                batch,
                checkpoint,
                attribution,
                ..
            } = item
            {
                frames.push(Frame {
                    key: Some(*batch),
                    table: ScribeTable::ExecutionEvents,
                    parts: Arc::new(vec![Part::Checkpoint(Arc::clone(checkpoint))]),
                    owners: vec![(index, *attribution)],
                });
                continue;
            }
            let rows = match item.rows() {
                Ok(rows) => rows,
                Err(reason) => {
                    Self::unprojected(reason, [index], lost);
                    continue;
                }
            };
            let key = match item {
                ScribeWrite::Result { payload, acked, .. }
                    if !payload.history().is_empty()
                        || acked
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_some() =>
                {
                    Some(payload.result_id().as_uuid())
                }
                ScribeWrite::Fenced { batch, .. }
                | ScribeWrite::FencedRows { batch, .. }
                | ScribeWrite::Rum { batch, .. } => Some(*batch),
                ScribeWrite::UsageDelivery { delivery, .. }
                | ScribeWrite::StorageHourly { delivery, .. } => Some(*delivery),
                // An object intake travels under its own stable fence, so a
                // retried completion is absorbed rather than recorded again.
                ScribeWrite::Object { row, .. } => row
                    .text(vala_bifrost_redux::tables::storage::INTAKE_ID)
                    .map(crate::components::storage::inventory::intake_batch_key),
                ScribeWrite::ExecutionInputs { row, .. }
                    if row.row.text("origin") == Some("pull_request") =>
                {
                    row.row
                        .text("execution_id")
                        .and_then(|id| Uuid::parse_str(id).ok())
                }
                _ => None,
            };
            for rows in rows {
                let owners = vec![(index, rows.attribution); rows.part.num_rows()];
                match key {
                    Some(key) => frames.push(Frame {
                        key: Some(key),
                        table: rows.table,
                        parts: Arc::new(vec![rows.part]),
                        owners,
                    }),
                    None => Frame::absorb(&mut frames, rows.table, rows.part, owners),
                }
            }
        }
        let mut groups = Vec::new();
        let (mut first, mut bytes) = (0, 0_usize);
        for (end, (_, capture)) in captures.iter().enumerate() {
            let row = capture.row_bytes() + ATTRIBUTED_ROW_BYTES;
            if end > first && bytes.saturating_add(row) > budget {
                groups.push(&captures[first..end]);
                (first, bytes) = (end, 0);
            }
            bytes = bytes.saturating_add(row);
        }
        if first < captures.len() {
            groups.push(&captures[first..]);
        }
        for group in groups {
            // A group that cannot project together is projected call by call,
            // so only the captures that cannot project are lost.
            let projected = CallCapture::project(group).unwrap_or_else(|_| {
                group
                    .chunks(1)
                    .filter_map(|single| {
                        CallCapture::project(single)
                            .map_err(|drop| Self::unprojected(drop.reason(), [single[0].0], lost))
                            .ok()
                    })
                    .flatten()
                    .collect()
            });
            for (table, batch, owners) in projected {
                Frame::absorb(&mut frames, table, Part::Batch(batch), owners);
            }
        }
        frames.sort_by_key(|frame| frame.table == ScribeTable::Results);
        frames
    }

    /// Logs the writes at `positions` as unprojectable for `reason` and adds
    /// them to `lost`.
    fn unprojected(
        reason: &'static str,
        positions: impl IntoIterator<Item = usize>,
        lost: &mut BTreeSet<usize>,
    ) {
        tracing::warn!(
            outbox = Self::NAME,
            reason,
            "a Scribe write could not be projected; it is dropped"
        );
        lost.extend(positions);
    }

    /// Cuts `frame`'s rows into consecutive [`Chunk`]s of about `budget`
    /// retained Arrow bytes each, without concatenating them.
    ///
    /// The frame's first staged row is measured once and every staged row is
    /// taken to be its size, so cutting costs one measurement per frame; a
    /// projected batch is measured as a whole and never divided. Cutting
    /// depends only on the rows: an identical slice always cuts identically.
    /// Skewed row sizes are left to [`Chunk::encode`]'s split by encoded size.
    /// A keyed frame, a persisted execution event batch or one row of a
    /// Verifier result, is cut one part per chunk whatever the budget, so
    /// each row's identity is its key and position and a replay at another
    /// request ceiling never reuses an identity for different rows.
    fn chunks(frame: &Frame, budget: usize) -> Vec<Chunk> {
        let sample = &frame.parts[0];
        let row_bytes = sample.bytes().div_ceil(sample.num_rows().max(1)).max(1);
        let mut chunks = Vec::new();
        let (mut first, mut rows, mut bytes, mut start) = (0, 0, 0_usize, 0);
        for (index, part) in frame.parts.iter().enumerate() {
            let part_bytes = match part {
                Part::Row(_) => row_bytes,
                Part::Batch(_) | Part::Checkpoint(_) => part.bytes(),
            };
            if rows > 0 && (frame.key.is_some() || bytes.saturating_add(part_bytes) > budget) {
                chunks.push(frame.chunk(first, rows, start..index));
                first += rows;
                (rows, bytes, start) = (0, 0, index);
            }
            rows += part.num_rows();
            bytes = bytes.saturating_add(part_bytes);
        }
        if rows > 0 {
            chunks.push(frame.chunk(first, rows, start..frame.parts.len()));
        }
        chunks
    }
}

/// One run of a frame's consecutive rows, encoded and submitted together.
///
/// It owns everything its encoding reads, so the encoding runs on the
/// blocking pool while the slice's other chunks encode or await Scribe.
struct Chunk {
    /// Destination table.
    table: ScribeTable,
    /// Its frame's staged rows and projected batches, shared rather than
    /// copied.
    parts: Arc<Vec<Part>>,
    /// The run of `parts` holding the chunk's rows, in row order.
    range: Range<usize>,
    /// Owner of each row, in row order.
    owners: Vec<Owner>,
}

/// Where a chunk sits in its write: the slice's idempotency key, the index
/// of its frame among the slice's frames, and its index in that frame.
type Origin = (Uuid, usize, usize);

/// One submitted stream: how Scribe answered, the stream, and the slice
/// positions of the writes its rows came from.
type Submitted = (Result<(), ScribeRefusal>, ScribeBatch, BTreeSet<usize>);

impl Chunk {
    /// The parts holding the chunk's rows, in row order.
    fn rows(&self) -> &[Part] {
        &self.parts[self.range.clone()]
    }

    /// Builds the chunk's rows into one dense batch, appends each row's subject and actor
    /// unless they are audit decisions that carry their own, and cuts them
    /// into frames of at most `budget` sliced row bytes, each under the
    /// identity its `origin` and first row give it and with the slice
    /// positions of the writes its rows came from.
    ///
    /// A single row larger than `budget` still travels alone; Scribe decides
    /// whether its ceiling admits it. The split and identity depend only on
    /// the rows and `origin`, never the route, so a frame keeps one identity
    /// in process and over the peer plane. Over the peer plane each frame is
    /// encoded once as its Arrow IPC stream; in process it carries its rows
    /// and is never encoded, and a frame split from a larger chunk carries its
    /// rows copied into their own buffers, so Scribe charges it only its own
    /// rows.
    ///
    /// # Errors
    ///
    /// Returns the Arrow error when the rows cannot be built, measured, or
    /// encoded.
    fn encode(
        &self,
        tenant: DataTenantId,
        origin: Origin,
        budget: usize,
        in_process: bool,
    ) -> Result<Vec<(ScribeBatch, BTreeSet<usize>)>, arrow::error::ArrowError> {
        let rows = Part::dense(self.rows())?;
        let rows = match self.table {
            ScribeTable::AuditLog | ScribeTable::QueryProfiles => rows,
            _ => self.attributed(&rows)?,
        };
        let mut ranges = Vec::new();
        Self::split(&rows, 0, budget, &mut ranges)?;
        let whole = ranges.len() == 1;
        ranges
            .into_iter()
            .map(|(start, count, sliced)| {
                let owners = self.owners[start..start + count]
                    .iter()
                    .map(|(position, _)| *position)
                    .collect();
                let payload = if in_process {
                    let rows = if whole {
                        rows.clone()
                    } else {
                        let indices = arrow::array::UInt64Array::from_iter_values(
                            (start..start + count).map(|row| row as u64),
                        );
                        arrow::compute::take_record_batch(&rows, &indices)?
                    };
                    FramePayload::Rows {
                        rows,
                        wire_bytes: sliced,
                    }
                } else {
                    let mut writer = StreamWriter::try_new(Vec::new(), &rows.schema())?;
                    writer.write(&rows.slice(start, count))?;
                    FramePayload::Ipc(Bytes::from(writer.into_inner()?))
                };
                Ok((self.identify(tenant, origin, start, payload), owners))
            })
            .collect()
    }

    /// `rows` with each row's owner's subject and actor appended as the
    /// `sub_principal_id` and `act_principal_id` columns Scribe stamps from.
    ///
    /// A gateway call row also carries its admitting request as content, so
    /// that request is appended as the row's `wyrd_request_id`, the key that
    /// joins the call to its audit decisions. A gateway attempt span arrives
    /// already carrying its call's request; every other row takes the
    /// frame's request.
    ///
    /// # Errors
    ///
    /// Returns the Arrow error when the columns cannot be appended.
    fn attributed(&self, rows: &RecordBatch) -> Result<RecordBatch, arrow::error::ArrowError> {
        let column = |pick: fn(&Attribution) -> PrincipalId| {
            Arc::new(StringArray::from_iter_values(
                self.owners.iter().map(|(_, pair)| pick(pair).to_string()),
            )) as ArrayRef
        };
        let mut fields = rows.schema().fields().to_vec();
        fields.push(Arc::new(Field::new(
            SUB_PRINCIPAL_ID,
            DataType::Utf8,
            false,
        )));
        fields.push(Arc::new(Field::new(
            ACT_PRINCIPAL_ID,
            DataType::Utf8,
            false,
        )));
        let mut columns = rows.columns().to_vec();
        columns.push(column(|pair| pair.sub_principal_id));
        columns.push(column(|pair| pair.act_principal_id));
        if let (ScribeTable::Calls, Some(request)) = (self.table, rows.column_by_name("request_id"))
        {
            fields.push(Arc::new(Field::new(WYRD_REQUEST_ID, DataType::Utf8, false)));
            columns.push(Arc::clone(request));
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
    }

    /// Appends `rows`, whose first row is row `first` of its frame, to
    /// `ranges` as one frame's first row, row count, and sliced Arrow bytes,
    /// or, when those bytes exceed `budget` and the rows hold more than one,
    /// as the ranges of each half in turn.
    ///
    /// Rows are sized without encoding them, so a peer frame is encoded
    /// exactly once and an in-process frame never; [`frame_budget`] leaves
    /// the ceiling's other three quarters for IPC framing. Halving depends
    /// only on the rows, so an identical slice always splits identically,
    /// whatever its row sizes.
    ///
    /// # Errors
    ///
    /// Returns the Arrow error when the rows cannot be measured.
    fn split(
        rows: &RecordBatch,
        first: usize,
        budget: usize,
        ranges: &mut Vec<(usize, usize, usize)>,
    ) -> Result<(), arrow::error::ArrowError> {
        let count = rows.num_rows();
        let mut sliced = 0_usize;
        for column in rows.columns() {
            sliced = sliced.saturating_add(column.to_data().get_slice_memory_size()?);
        }
        if sliced <= budget || count < 2 {
            ranges.push((first, count, sliced));
            return Ok(());
        }
        let half = count / 2;
        Self::split(&rows.slice(0, half), first, budget, ranges)?;
        Self::split(
            &rows.slice(half, count - half),
            first + half,
            budget,
            ranges,
        )
    }

    /// Wraps the frame of this chunk's rows from row `start` under the
    /// identity its `origin` gives it.
    ///
    /// The batch id hashes the tenant, destination, the slice's idempotency
    /// key, and the frame's place in the slice. The outbox passes the same
    /// key with every retry of the identical slice, which frames, chunks, and
    /// splits identically, so a retry resubmits the same identity and
    /// Scribe's batch-id dedup absorbs frames it already accepted. The frame
    /// is admitted under a request id derived from the batch id, so it too is
    /// stable across retries. The digest carries `UUIDv7` version and variant
    /// bits.
    ///
    /// # Panics
    ///
    /// Panics only if a `UUIDv7` batch id failed to parse as a request id,
    /// which its construction rules out.
    fn identify(
        &self,
        tenant: DataTenantId,
        (slice, frame, chunk): Origin,
        start: usize,
        payload: FramePayload,
    ) -> ScribeBatch {
        let batch_id = batch_id(tenant, self.table, (slice, frame, chunk), start);
        let request_id =
            RequestId::parse(&batch_id.to_string()).expect("a UUIDv7 batch id is a request id");
        ScribeBatch {
            tenant,
            table: self.table,
            batch_id,
            request_id,
            payload,
        }
    }
}

/// The Scribe batch id of the rows from `start` of chunk `chunk` of frame
/// `frame` of `tenant`'s slice or write key `slice` for `table`, carrying
/// `UUIDv7` version and variant bits.
fn batch_id(
    tenant: DataTenantId,
    table: ScribeTable,
    (slice, frame, chunk): Origin,
    start: usize,
) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(b"wyrd.scribe.outbox.batch-id.v2");
    digest.update(tenant.as_uuid().as_bytes());
    digest.update(table.fqn().as_bytes());
    digest.update(slice.as_bytes());
    for place in [frame, chunk, start] {
        digest.update((place as u64).to_le_bytes());
    }
    let digest: [u8; 32] = digest.finalize().into();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// The Scribe batch id, and so the batch fence, under which `tenant`'s
/// execution state revision staged with batch identity `key` is written: a
/// revision is its own one-row frame and chunk.
pub(crate) fn revision_batch_id(tenant: DataTenantId, key: Uuid) -> Uuid {
    batch_id(tenant, ScribeTable::ExecutionEvents, (key, 0, 0), 0)
}

/// The Scribe batch id, and so the batch fence, under which `tenant`'s
/// [`ScribeWrite::Fenced`] acceptance of `table` staged with batch identity
/// `key` is written: an acceptance is its own one-row frame and chunk.
pub fn fenced_batch_id(tenant: DataTenantId, table: ScribeTable, key: Uuid) -> Uuid {
    batch_id(tenant, table, (key, 0, 0), 0)
}

impl ScribeSink {
    /// Submits every frame of `frames`, the frames of outbox slice `slice`
    /// from index `first` on, along `route` for write `attempt`, keeping up
    /// to [`FRAMES_IN_FLIGHT`] chunks encoding or awaiting acknowledgement.
    /// `items` are the slice's writes.
    ///
    /// Each frame is cut into [`Chunk`]s, and each chunk is concatenated and
    /// encoded on the blocking pool by [`Self::deliver`] only as a slot
    /// frees, so the slice's encoding runs in parallel and at most
    /// [`FRAMES_IN_FLIGHT`] chunks' streams are held at once. Writes whose
    /// rows cannot be encoded, or whose stream Scribe rejects terminally,
    /// are added to `lost`. Each storage object write and execution state
    /// revision of `items` is notified as its own frame is acknowledged; a
    /// Run recording is notified once every chunk has finished, and only
    /// when Scribe acknowledged every one of its streams.
    /// After a retryable refusal no further chunk is started; those in
    /// flight still finish.
    ///
    /// # Errors
    ///
    /// Returns the first retryable refusal once every chunk in flight has
    /// finished.
    ///
    /// # Cancellation
    ///
    /// Dropping the future drops the chunks in flight; Scribe may already
    /// hold some of their streams, and the retried slice resubmits them
    /// under the same batch ids. An encoding already running keeps its
    /// delivery permit until it finishes.
    async fn submit(
        &self,
        route: &ScribeRoute,
        tenant: DataTenantId,
        (slice, items): (Uuid, &[ScribeWrite]),
        (first, frames): (usize, &[Frame]),
        attempt: usize,
        lost: &mut BTreeSet<usize>,
    ) -> Result<(), ScribeRefusal> {
        let budget = self.frame_budget;
        let mut in_flight = FuturesUnordered::new();
        let mut refused = None;
        let mut recorded = BTreeSet::new();
        let chunks = frames.iter().enumerate().flat_map(|(index, frame)| {
            let (key, place) = frame.key.map_or((slice, first + index), |key| (key, 0));
            Self::chunks(frame, budget)
                .into_iter()
                .enumerate()
                .map(move |(chunk, rows)| ((key, place, chunk), rows))
        });
        for (origin, chunk) in chunks {
            if in_flight.len() == FRAMES_IN_FLIGHT
                && let Some(done) = in_flight.next().await
            {
                Self::tally(tenant, items, done, lost, &mut refused, &mut recorded);
            }
            if refused.is_some() {
                break;
            }
            in_flight.push(self.deliver(route, tenant, origin, chunk, attempt));
        }
        while let Some(done) = in_flight.next().await {
            Self::tally(tenant, items, done, lost, &mut refused, &mut recorded);
        }
        if let Some(refusal) = refused {
            return Err(refusal);
        }
        // Every stream was answered: a recording none of whose streams was
        // rejected is written whole.
        for position in recorded.difference(lost) {
            if let Some(ScribeWrite::FencedRows { acked, .. }) = items.get(*position) {
                Self::notify(acked);
            }
        }
        Ok(())
    }

    /// Tell the waiter of `acked` its write is acknowledged, once.
    fn notify(acked: &Mutex<Option<oneshot::Sender<()>>>) {
        if let Some(sender) = acked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            // The waiter may have given up; nothing else is owed.
            let _ = sender.send(());
        }
    }

    /// Takes one of the process's delivery permits, encodes `chunk` on the
    /// blocking pool, then submits its streams along `route` in turn,
    /// stopping after a retryable refusal.
    ///
    /// The encoding owns the permit while it runs, so dropping this future
    /// mid-encoding leaves that work counted until it finishes; once it
    /// returns, this future holds the permit until Scribe has answered every
    /// submitted stream.
    ///
    /// Returns each submitted stream with its answer, and the slice positions
    /// of the chunk's writes when its rows could not be encoded, which is
    /// logged here.
    ///
    /// # Panics
    ///
    /// Re-raises a panic of the encoding, and panics if the process's
    /// delivery semaphore was closed, which nothing does. The encoding is not
    /// cancelled while this future awaits it, since a runtime shutting down
    /// drops this future first.
    async fn deliver(
        &self,
        route: &ScribeRoute,
        tenant: DataTenantId,
        origin: Origin,
        chunk: Chunk,
        attempt: usize,
    ) -> (Vec<Submitted>, Vec<usize>) {
        let waiting = Instant::now();
        let permit = Arc::clone(&self.deliveries)
            .acquire_owned()
            .await
            .expect("the delivery semaphore is never closed");
        Stage::Permit.since(waiting);
        let in_process = route.in_process();
        let budget = self.frame_budget;
        #[cfg(test)]
        let hold = self.encoding_hold.clone();
        let queued = Instant::now();
        let encoding = tokio::task::spawn_blocking(move || {
            Stage::EncodeQueue.since(queued);
            #[cfg(test)]
            if let Some(hold) = hold {
                hold.park();
            }
            let encoding = Instant::now();
            let encoded = chunk.encode(tenant, origin, budget, in_process);
            Stage::Encode.since(encoding);
            let encoded = match encoded {
                Ok(streams) => Ok(streams),
                Err(error) => Err((
                    error,
                    chunk.table,
                    chunk
                        .owners
                        .into_iter()
                        .map(|(position, _)| position)
                        .collect(),
                )),
            };
            (encoded, permit)
        });
        let (encoded, _permit) = match encoding.await {
            Ok(done) => done,
            Err(panicked) => std::panic::resume_unwind(panicked.into_panic()),
        };
        let streams = match encoded {
            Ok(streams) => streams,
            Err((error, table, owners)) => {
                tracing::warn!(outbox = Self::NAME, %tenant, table = table.fqn(), %error, "a Scribe frame could not be encoded; its writes are dropped");
                return (Vec::new(), owners);
            }
        };
        let mut submitted = Vec::with_capacity(streams.len());
        for (batch, owners) in streams {
            let submitting = Instant::now();
            let result = route.submit(&batch, attempt).await;
            Stage::Submit.since(submitting);
            let retryable = matches!(result, Err(refusal) if refusal != ScribeRefusal::Rejected);
            submitted.push((result, batch, owners));
            if retryable {
                break;
            }
        }
        (submitted, Vec::new())
    }

    /// Records one delivered chunk: writes that could not be encoded or
    /// whose stream was rejected terminally are added to `lost`, the first
    /// retryable refusal is kept in `refused` unless an earlier one already
    /// is, and each storage object write and execution state revision of
    /// `items` in an acknowledged stream is notified. A Run recording's
    /// rows may span several streams, so an acknowledged stream only adds
    /// its position to `recorded`; [`Self::submit`] notifies it once every
    /// stream is answered.
    fn tally(
        tenant: DataTenantId,
        items: &[ScribeWrite],
        (submitted, unencodable): (Vec<Submitted>, Vec<usize>),
        lost: &mut BTreeSet<usize>,
        refused: &mut Option<ScribeRefusal>,
        recorded: &mut BTreeSet<usize>,
    ) {
        lost.extend(unencodable);
        for (result, batch, owners) in submitted {
            match result {
                Ok(()) => {
                    for position in owners {
                        match items.get(position) {
                            Some(
                                ScribeWrite::Object { acked, .. }
                                | ScribeWrite::ExecutionState { acked, .. }
                                | ScribeWrite::Fenced { acked, .. }
                                | ScribeWrite::Rum { acked, .. }
                                | ScribeWrite::UsageDelivery { acked, .. }
                                | ScribeWrite::StorageHourly { acked, .. },
                            ) => Self::notify(acked),
                            Some(ScribeWrite::FencedRows { .. }) => {
                                recorded.insert(position);
                            }
                            _ => {}
                        }
                    }
                }
                Err(ScribeRefusal::Rejected) => {
                    tracing::error!(outbox = Self::NAME, %tenant, table = batch.table.fqn(), batch_id = %batch.batch_id, writes = owners.len(), "Scribe rejected a frame terminally; its writes are dropped");
                    lost.extend(owners);
                }
                Err(refusal) => {
                    tracing::warn!(outbox = Self::NAME, %tenant, table = batch.table.fqn(), reason = refusal.reason(), "Scribe refused a frame; the slice will be retried");
                    refused.get_or_insert(refusal);
                }
            }
        }
    }
}

impl OutboxSink for ScribeSink {
    type Item = ScribeWrite;
    type Error = ScribeRefusal;
    const NAME: &'static str = "scribe";
    /// Lanes one tenant's writes spread over, so its captures and decisions
    /// are written by several slices at once instead of waiting on one
    /// slice's acknowledgements.
    const LANES: usize = SCRIBE_LANES;
    const LINGER: Duration = SCRIBE_LINGER;
    const BATCH_ITEMS: usize = SCRIBE_BATCH_WRITES;
    const BATCH_BYTES: usize = SCRIBE_BATCH_BYTES;

    /// A gateway capture and every audit decision lane by their request
    /// correlation ID, so one call's decision and capture share a lane and
    /// different calls spread. A Verifier execution's inputs record and its
    /// result lane by their `execution_id`, so the inputs, staged first,
    /// commit no later than the result while different executions spread. A
    /// queued execution's inputs record lanes by
    /// [`SubmissionSink::admission_lane`] over the hashed lanes, so requests
    /// sharing an idempotency key, or a tenant's scheduled and group
    /// candidates, are acknowledged, and handed to that outbox, in arrival
    /// order; its result is staged only
    /// after the execution was admitted. A revision of an execution's state
    /// lanes by its `execution_id`, so different executions' revisions are
    /// written concurrently. A storage object write lanes by its
    /// `storage_path`, so one object's completion and deletion keep their
    /// order. Server spans take lane 0. A pull request review history row
    /// takes [`PULL_REQUEST_HISTORY_LANE`], which no other write shares,
    /// because no Verifier stage waits for PR history. No reader relies on
    /// cross-batch commit order: group lists order by the recorded input
    /// time or a declared key.
    fn lane(item: &ScribeWrite) -> u64 {
        let execution;
        let key = match item {
            ScribeWrite::Capture(capture) => Some(capture.request_id()),
            ScribeWrite::Audit(Some(row)) | ScribeWrite::QueryProfile(Some(row)) => {
                row.text(WYRD_REQUEST_ID)
            }
            ScribeWrite::Result { payload, .. } => payload
                .rows()
                .first()
                .and_then(|row| row.row.text("execution_id")),
            ScribeWrite::ExecutionInputs {
                queued: Some((_, queued)),
                ..
            } => return SubmissionSink::admission_lane(&queued.admission) % HASHED_LANES as u64,
            ScribeWrite::ExecutionInputs { row, .. } => row.row.text("execution_id"),
            ScribeWrite::Object { row, .. } => row.text("storage_path"),
            ScribeWrite::Fenced { table, row, .. } => match table {
                ScribeTable::PullRequestReviews => return PULL_REQUEST_HISTORY_LANE,
                ScribeTable::Evidence => row.text("commit"),
                _ => row.text("execution_id"),
            },
            // One Run's operations keep their order.
            ScribeWrite::FencedRows { rows, .. } => rows
                .column_by_name(RUN_ID)
                .and_then(|column| column.as_string_opt::<i32>())
                .filter(|runs| !runs.is_empty())
                .map(|runs| runs.value(0)),
            ScribeWrite::ExecutionState { checkpoint, .. } => {
                execution = checkpoint.execution_id().to_string();
                Some(execution.as_str())
            }
            ScribeWrite::Status { row: Some(row), .. } => row.text("execution_id"),
            ScribeWrite::Rum { rows, .. } => {
                rows.first().and_then(|row| row.text("application_id"))
            }
            ScribeWrite::Audit(None)
            | ScribeWrite::QueryProfile(None)
            | ScribeWrite::Status { row: None, .. }
            | ScribeWrite::ServerSpans { .. }
            | ScribeWrite::UsageDelivery { .. }
            | ScribeWrite::StorageHourly { .. } => None,
        };
        key.map_or(0, |key| {
            let mut hasher = DefaultHasher::new();
            key.hash(&mut hasher);
            hasher.finish() % HASHED_LANES as u64
        })
    }

    /// Captured content bytes for a capture, the encoded size of a server
    /// span, and the memory a staged audit, Verifier, or storage object row
    /// holds, as
    /// [`StagedRow::owned_bytes`].
    fn weight(item: &ScribeWrite) -> usize {
        match item {
            ScribeWrite::Audit(row)
            | ScribeWrite::QueryProfile(row)
            | ScribeWrite::Status { row, .. } => row.as_ref().map_or(0, StagedRow::owned_bytes),
            ScribeWrite::Capture(capture) => capture.content_bytes(),
            ScribeWrite::Result { payload, .. } => payload
                .rows()
                .iter()
                .map(ResultRow::owned_bytes)
                .fold(payload.history_weight(), usize::saturating_add),
            ScribeWrite::ExecutionInputs { row, .. } => row.owned_bytes(),
            ScribeWrite::Object { row, .. } | ScribeWrite::Fenced { row, .. } => row.owned_bytes(),
            ScribeWrite::FencedRows { rows, .. } => {
                wyrd_queue::retained_bytes(rows).unwrap_or_else(|| rows.get_array_memory_size())
            }
            ScribeWrite::Rum { rows, .. } => rows.iter().map(StagedRow::owned_bytes).sum(),
            ScribeWrite::ExecutionState { checkpoint, .. } => checkpoint.weight(),
            ScribeWrite::ServerSpans { spans, .. } => spans.encoded_len(),
            ScribeWrite::UsageDelivery { rows, .. } | ScribeWrite::StorageHourly { rows, .. } => {
                rows.get_array_memory_size()
            }
        }
    }

    /// Writes one tenant's slice as destination frames: every detail frame,
    /// then, once all are acknowledged, every result summary frame.
    ///
    /// Within each phase up to [`FRAMES_IN_FLIGHT`] frames await Scribe at
    /// once, so their acknowledgement order is not their row order. Every
    /// frame of this attempt is submitted to the same Scribe, so a retry
    /// after a peer refusal or timeout moves the whole slice to the next
    /// ready one. A frame over the budget is submitted as its row-split
    /// streams. Every frame is submitted even after a terminal refusal; a
    /// retryable refusal submits no further frame, lets those in flight
    /// finish, and fails the write so the outbox retries the identical slice,
    /// whose already acknowledged frames Scribe's batch-id fence absorbs.
    /// Writes that were projected away or whose frame was refused terminally
    /// are counted lost once the slice completes, never on a retried
    /// attempt. A process that reaches no Scribe drops the whole slice.
    /// Once the slice completes, the grouped activity of every write that was
    /// not lost is recorded, then every queued execution whose inputs row was
    /// not lost is staged on its [`SubmissionOutbox`]; a lost row queues nothing.
    /// A failed activity transaction retries the slice before any loss is
    /// counted or reservation consumed.
    ///
    /// # Errors
    ///
    /// Returns the retryable refusal of the first frame Scribe could not take.
    ///
    /// # Panics
    ///
    /// Panics only if a `UUIDv7` batch id failed to parse as a request id,
    /// which its construction rules out.
    async fn write(
        &self,
        tenant: DataTenantId,
        slice: Uuid,
        items: &[ScribeWrite],
    ) -> Result<(), ScribeRefusal> {
        let Some(route) = &self.route else {
            count_lost::<Self>(items.len(), LossReason::Unreachable);
            tracing::warn!(outbox = Self::NAME, %tenant, lost = items.len(), "this process reaches no Scribe; writes are dropped");
            return Ok(());
        };
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        let mut lost = BTreeSet::new();
        let projecting = Instant::now();
        let frames = Self::frames(items, self.frame_budget, &mut lost);
        Stage::Frames.since(projecting);
        let split = frames.partition_point(|frame| frame.table != ScribeTable::Results);
        let (details, summaries) = frames.split_at(split);
        for phase in [(0, details), (split, summaries)] {
            self.submit(route, tenant, (slice, items), phase, attempt, &mut lost)
                .await?;
        }
        self.schedule_groups(tenant, items, &lost).await?;
        self.index_requirements(tenant, items, &lost).await?;
        count_lost::<Self>(lost.len(), LossReason::Rejected);
        for (index, item) in items.iter().enumerate() {
            if let ScribeWrite::ExecutionInputs {
                queued: Some((reserved, queued)),
                ..
            } = item
                && !lost.contains(&index)
            {
                reserved.stage(tenant, Acknowledged((**queued).clone()));
            }
            if let ScribeWrite::Result { acked, .. } = item
                && !lost.contains(&index)
                && let Some(sender) = acked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            {
                // The waiter may have given up; it resubmits or re-executes.
                let _ = sender.send(());
            }
        }
        Ok(())
    }
}

/// Stage the `cancelled` status row of every execution in `cancelled`, which
/// a committed principal revocation or admission fence settled at
/// `occurred_at`, without waiting.
///
/// The caller stages only after its transaction commits.
pub(crate) fn stage_cancelled(
    outbox: &ScribeOutbox,
    tenant: DataTenantId,
    cancelled: Vec<CancelledExecution>,
    occurred_at: DateTime<Utc>,
) {
    for execution in cancelled {
        outbox.stage(
            tenant,
            ScribeWrite::status(
                execution.execution_id,
                &execution.verifier_card_uid,
                &execution.card_uid,
                VerificationExecutionStatus::Cancelled,
                execution.error.as_ref(),
                execution.attribution,
                occurred_at,
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use arrow::array::{Array as _, AsArray as _};
    use arrow::ipc::reader::StreamReader;
    use chrono::Utc;
    use vala_bifrost_redux::catalog::{TableRef, TableUid};
    use vala_bifrost_redux::cluster::{ClusterRegistry, ClusterSnapshot};
    use vala_bifrost_redux::contracts::{FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
    use vala_bifrost_redux::gate::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES;
    use vala_bifrost_redux::oracle::dispatcher::BifrostPeerTls;
    use wyrd_runtime::audit::AuditStage;
    use wyrd_runtime::outbox::OutboxSink as _;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PLATFORM_AUDIT_PRINCIPAL, PrincipalId, PrincipalKindTag};
    use wyrd_spec::card::drift::DriftMethod;
    use wyrd_spec::card::verifier::Check;
    use wyrd_spec::gateway::{GatewayCaptureMode, GatewayPayloadField};
    use wyrd_spec::ids::{CardUid, ExecutionId, FeatureName};
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{
        AuditEvent, AuditOutcome, ClusterCapabilities, ClusterNodeKey, ClusterRole,
        ClusterRoleLease, NodeId, ScribeCapabilitiesV1,
    };
    use wyrd_spec::verification::TaskId;
    use wyrd_spec::verification::execution::{
        ExecutedOutcome, ExecutedRequirement, RequirementDetail, RequirementOutcome,
        RequirementResult,
    };
    use wyrd_spec::verification::{
        DriftReport, DriftVerdict, DriftWindow, FeatureDriftReport, VerificationVerdict,
    };
    use wyrd_testing::bifrost::peer_ca::BifrostPeerCa;
    use wyrd_tonic::tonic::{Code, Request, Response, Status};
    use wyrd_tonic::wyrd::v1::scribe_capture_peer_service_server::{
        ScribeCapturePeerService, ScribeCapturePeerServiceServer,
    };
    use wyrd_tonic::wyrd::v1::{IngestCaptureRequest, IngestCaptureResponse};

    use wyrd_telemetry::{TenantSpanRoute, TenantSpanSink as _};
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    use super::{
        ACT_PRINCIPAL_ID, EncodingHold, FRAMES_IN_FLIGHT, FramePayload, PEER_SUBMIT_TIMEOUT, Part,
        SCRIBE_DELIVERIES, SCRIBE_LANES, SCRIBE_WRITERS, SUB_PRINCIPAL_ID, ScribeOutbox,
        ScribePeers, ScribeRefusal, ScribeRoute, ScribeSink, ScribeTable, ScribeWrite,
        ServerSpanSink, StagedRow, TENANT_SPAN_PERMITS, concat_batches, payload_ipc,
    };
    use base64::Engine as _;

    use crate::components::gateway::CallCapture;
    use crate::components::gateway::capture_tests::{facts, policy};
    use crate::components::gateway::recording::{Received, RecordingScribe, TableGate};
    use crate::grpc::capture_peer::ScribeCapturePeerGrpc;
    use crate::verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
    use wyrd_spec::storage::{
        ObjectDetail, ObjectFact, ObjectOrigin, ObjectState, StorageBackendKind,
    };

    /// One validated `Metadata` capture for `tenant`: a call row naming its
    /// own admitting request and one attempt span.
    ///
    /// # Panics
    ///
    /// Panics when the fixed facts do not project.
    fn capture(tenant: DataTenantId) -> CallCapture {
        let mut facts = facts(policy(GatewayCaptureMode::Metadata, &[]));
        facts.tenant = tenant;
        CallCapture::from_facts(facts).expect("metadata projects")
    }

    /// A fresh Card UID.
    ///
    /// # Panics
    ///
    /// Panics when a v7 UUID is not a Card UID.
    fn uid() -> CardUid {
        CardUid::from_uuid(uuid::Uuid::now_v7()).expect("uid")
    }

    /// A fresh subject judged by the tenant SYSTEM principal.
    fn background() -> Attribution {
        Attribution::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalId::new(uuid::Uuid::now_v7()),
        )
    }

    /// One unscored Drift judgment of `subject` by a fresh Verifier: its
    /// summary row only, attributed to `attribution`.
    ///
    /// # Panics
    ///
    /// Panics when the payload does not build.
    fn result(subject: &CardUid, attribution: Attribution) -> ScribeWrite {
        drift_result(subject, attribution, 0, 0)
    }

    /// One failed Drift judgment of `subject` by a fresh Verifier whose one
    /// requirement scored `features` features, named `f0000`, `f0001`, ...,
    /// and gives a reason of `reason_bytes` characters, attributed to
    /// `attribution`.
    ///
    /// # Panics
    ///
    /// Panics when the payload does not build.
    fn drift_result(
        subject: &CardUid,
        attribution: Attribution,
        features: usize,
        reason_bytes: usize,
    ) -> ScribeWrite {
        execution_result(
            ExecutionId::new_v7(),
            subject,
            attribution,
            features,
            reason_bytes,
        )
    }

    /// [`drift_result`] as the judgment of execution `execution_id`.
    ///
    /// # Panics
    ///
    /// Panics when the payload does not build.
    fn execution_result(
        execution_id: ExecutionId,
        subject: &CardUid,
        attribution: Attribution,
        features: usize,
        reason_bytes: usize,
    ) -> ScribeWrite {
        let verifier = uid();
        let now = Utc::now();
        let window = DriftWindow {
            start: now - chrono::Duration::hours(1),
            end: now,
        };
        let features = (0..features)
            .map(|feature| {
                let name = FeatureName::new(format!("f{feature:04}")).expect("feature name");
                let report = FeatureDriftReport {
                    feature: name.clone(),
                    score: Some(0.4),
                    threshold: Some(0.2),
                    verdict: DriftVerdict::Drift,
                    evidence: None,
                };
                (name, report)
            })
            .collect();
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Failed,
            requirements: vec![ExecutedRequirement {
                result: RequirementResult {
                    lineage: None,
                    id: TaskId::new("drift").expect("task id"),
                    step: None,
                    item_index: None,
                    iteration_index: None,
                    statement: "drift".to_owned(),
                    outcome: RequirementOutcome::Failed,
                    reason: "x".repeat(reason_bytes),
                    actual: None,
                    citations: Vec::new(),
                    rejected_citations: Vec::new(),
                    data: None,
                    detail: Some(RequirementDetail::Drift(DriftReport {
                        method: DriftMethod::Psi,
                        features,
                        verdict: DriftVerdict::Drift,
                    })),
                },
                check: serde_json::from_value::<Check>(serde_json::json!({
                    "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
                }))
                .expect("assert check decodes"),
                provenance: None,
                tool_calls: Vec::new(),
            }],
            steps: Vec::new(),
            evidence: std::collections::BTreeMap::new(),
        };
        let payload = ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: subject,
                subject: None,
                owner_card_uid: None,
                group_id: None,
                deployment_environment: None,
                binding_id: None,
                trigger: None,
                window: Some(&window),
            },
            &verifier,
            now,
            now,
        )
        .build(&outcome)
        .expect("a Drift result builds");
        ScribeWrite::Result {
            payload,
            attribution,
            acked: Mutex::new(None),
        }
    }

    /// Waits for everything staged on `outbox` to be written or consumed.
    ///
    /// # Panics
    ///
    /// Panics when items remain after ten seconds.
    async fn settle(outbox: &ScribeOutbox) {
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(outbox.settle(deadline).await, 0, "the outbox settles");
    }

    /// Proves one tenant slice becomes one frame per destination whatever
    /// its callers: three direct results of one run attribution are one
    /// output frame and one summary frame scoped to the Cards verified, two
    /// calls of different callers admitted under different requests share
    /// one row frame and one span frame, every row carrying its own write's
    /// subject and actor and naming its own admitting request, and the
    /// summary frame is submitted last although it was staged first. Every frame names the no-caller
    /// marker as its transport principal; the verified pairs live on the rows.
    /// The capture frames share a phase and arrive in either order. The
    /// slice is written straight through the sink, since the outbox spreads
    /// different calls over lanes.
    ///
    /// # Panics
    ///
    /// Panics when the write fails or the frames, the summary's position,
    /// rows, requests, or attribution differ.
    #[tokio::test]
    async fn writes_group_by_destination_whatever_their_attribution() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let attribution = background();
        let subjects = [uid(), uid(), uid()];
        let mut slice: Vec<ScribeWrite> = subjects
            .iter()
            .map(|subject| result(subject, attribution))
            .collect();
        let callers = [background(), background()];
        for caller in callers {
            let mut facts = facts(policy(GatewayCaptureMode::Metadata, &[]));
            facts.tenant = tenant;
            facts.attribution = caller;
            slice.push(
                CallCapture::from_facts(facts)
                    .expect("metadata projects")
                    .into(),
            );
        }
        outbox
            .sink()
            .write(tenant, uuid::Uuid::now_v7(), &slice)
            .await
            .expect("the slice is written");

        let received = scribe.received();
        let mut frames = received
            .iter()
            .map(|frame| (frame.table.as_str(), frame.rows))
            .collect::<Vec<_>>();
        frames[..3].sort_unstable();
        assert_eq!(
            frames,
            [
                ("bifrost.gateway.calls", 2),
                ("bifrost.traces.spans", 2),
                ("bifrost.verification.execution_outputs", 3),
                ("bifrost.verification.results", 3),
            ]
        );
        let (judgments, captures): (Vec<_>, Vec<_>) = received
            .iter()
            .partition(|frame| frame.table.starts_with("bifrost.verification."));
        for frame in captures {
            assert_eq!(frame.pairs, callers, "{}", frame.table);
            assert!(frame.card_scope.is_empty());
        }
        let requests = scribe
            .calls()
            .iter()
            .map(|row| row["request_id"].as_str().expect("request_id").to_owned())
            .collect::<HashSet<_>>();
        assert_eq!(requests.len(), 2, "each row names its own request");
        for frame in judgments {
            assert_eq!(frame.pairs, [attribution; 3], "{}", frame.table);
            assert_eq!(
                frame.card_scope.iter().collect::<HashSet<_>>(),
                subjects.iter().collect::<HashSet<_>>()
            );
        }
        assert!(received.iter().all(|frame| frame.tenant == tenant));
        assert!(
            received
                .iter()
                .all(|frame| frame.principal == PLATFORM_AUDIT_PRINCIPAL)
        );
        assert!(
            received
                .iter()
                .all(|frame| frame.batch_id.get_version_num() == 7)
        );
    }

    /// One allowed decision for `operation` in a fresh request, attributed
    /// to a fresh principal.
    fn decision(operation: &str) -> AuditEvent {
        decision_in(RequestId::now_v7(), operation)
    }

    /// One allowed decision for `operation` made while serving `request`,
    /// attributed to a fresh principal.
    fn decision_in(request: RequestId, operation: &str) -> AuditEvent {
        AuditEvent::new(
            request,
            None,
            operation.to_owned(),
            "bifrost".to_owned(),
            None,
            Attribution::direct(PrincipalId::new(uuid::Uuid::now_v7())),
            PrincipalKindTag::User,
            operation.to_owned(),
            AuditOutcome::Allowed,
        )
    }

    /// Proves one gateway call's audit decision and capture share a Scribe
    /// lane while different calls spread over several, writes that carry no
    /// request take lane 0, and a capture weighs at least its captured
    /// payload text while a metadata capture holds none.
    ///
    /// # Panics
    ///
    /// Panics when a call's writes split across lanes, calls do not spread,
    /// or a weight differs.
    #[test]
    fn a_calls_writes_share_a_lane_and_calls_spread() {
        let selected = facts(policy(
            GatewayCaptureMode::Payload,
            &[GatewayPayloadField::Request],
        ));
        let mut event = decision("gateway.chat");
        event.request_id = selected.request_id.clone();
        let call = CallCapture::from_facts(selected).expect("payload projects");
        let content = call.content_bytes();
        assert!(content > 0, "the selected request is accounted");
        let call = ScribeWrite::from(call);
        assert_eq!(
            ScribeSink::lane(&call),
            ScribeSink::lane(&ScribeWrite::from(event))
        );
        assert_eq!(ScribeSink::weight(&call), content);
        assert_eq!(
            ScribeSink::weight(&ScribeWrite::from(capture(DataTenantId::new_v7()))),
            0
        );

        let lanes: BTreeSet<u64> = (0..64)
            .map(|_| {
                ScribeSink::lane(&ScribeWrite::from(decision("gateway.chat"))) % SCRIBE_LANES as u64
            })
            .collect();
        assert!(lanes.len() > 1, "one tenant's calls spread over lanes");
        assert_eq!(ScribeSink::lane(&ScribeWrite::Audit(None)), 0);
    }

    /// A queued execution's inputs record never takes the pull request
    /// history lane, so held PR history never delays verification
    /// admission, and every submission under one key keeps one lane, so its
    /// retries are acknowledged in arrival order.
    ///
    /// # Panics
    ///
    /// Panics when a queued inputs record selects the history lane or one
    /// key's records are split across lanes.
    #[tokio::test]
    async fn queued_inputs_stay_off_the_history_lane() {
        use wyrd_sql::WyrdPostgres;
        use wyrd_sql::queries::verifier_executions::{Admission, Submission};

        use super::{PULL_REQUEST_HISTORY_LANE, Queued, SubmissionSink};
        use crate::verification::submissions::tests::submissions;

        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let queue = SubmissionSink::outbox(
            WyrdPostgres::from_pools(pool, None),
            ScribeSink::bounded_outbox(
                None,
                BIFROST_INGEST_REQUEST_LIMIT_BYTES,
                ScribeSink::DEFAULT_LIMITS,
                None,
                None,
            ),
        );
        let lane = |submission: Submission| {
            let ScribeWrite::ExecutionInputs {
                row, attribution, ..
            } = direct_inputs(submission.execution_id, background())
            else {
                unreachable!("direct_inputs builds an inputs record");
            };
            let write = ScribeWrite::ExecutionInputs {
                row,
                attribution,
                queued: Some((
                    queue.reserve(1).expect("an empty queue admits one"),
                    Box::new(Queued {
                        admission: Admission::Submitted(submission),
                        claim: None,
                        reply: None,
                    }),
                )),
            };
            ScribeSink::lane(&write) % SCRIBE_LANES as u64
        };
        let mut homes: HashMap<String, u64> = HashMap::new();
        for submission in submissions(256, Some(31)) {
            let key = submission.key.as_ref().expect("keyed").key.clone();
            let lane = lane(submission);
            assert_ne!(
                lane, PULL_REQUEST_HISTORY_LANE,
                "a keyed submission took PR history"
            );
            assert_eq!(*homes.entry(key).or_insert(lane), lane, "a key was split");
        }
        for submission in submissions(256, None) {
            assert_ne!(
                lane(submission),
                PULL_REQUEST_HISTORY_LANE,
                "an unkeyed submission took PR history"
            );
        }
    }

    /// One direct execution's inputs record with no declarations, attributed
    /// to `attribution` and queueing nothing.
    ///
    /// # Panics
    ///
    /// Panics when the record does not build.
    fn direct_inputs(execution_id: ExecutionId, attribution: Attribution) -> ScribeWrite {
        let (verifier, subject, now) = (uid(), uid(), Utc::now());
        let row = ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: &subject,
                subject: None,
                owner_card_uid: None,
                group_id: None,
                deployment_environment: None,
                binding_id: None,
                trigger: None,
                window: None,
            },
            &verifier,
            now,
            now,
        )
        .inputs(InputRecord::Direct(&std::collections::BTreeMap::new()))
        .expect("a direct inputs record builds");
        ScribeWrite::ExecutionInputs {
            row,
            attribution,
            queued: None,
        }
    }

    /// One revision of `execution_id`'s state, and the receiver its
    /// acceptance fires.
    ///
    /// # Panics
    /// Panics when a fresh `UUIDv7` is not a valid Card UID, or a stand-in
    /// identity's static name or version fails to parse; neither happens.
    fn execution_state(
        execution_id: ExecutionId,
    ) -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        execution_state_of(
            execution_id,
            wyrd_spec::verification::state::ExecutionState::fresh(),
        )
    }

    /// Revision 1 of `execution_id`'s `state`, and the receiver its
    /// acceptance fires.
    ///
    /// # Panics
    /// Panics when a fresh `UUIDv7` is not a valid Card UID, or a stand-in
    /// identity's static name or version fails to parse; neither happens.
    fn execution_state_of(
        execution_id: ExecutionId,
        state: wyrd_spec::verification::state::ExecutionState,
    ) -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        let (verifier, subject) = (uid(), uid());
        let row = crate::verification::state::StateRow {
            execution_id,
            identity: crate::verification::state::stand_in_identity(&verifier, &subject),
            verifier_uid: verifier,
            card_uid: subject,
            owner_card_uid: None,
            run_id: None,
            deployment_environment: None,
            attribution: background(),
        };
        let (sender, acked) = tokio::sync::oneshot::channel();
        let write = ScribeWrite::ExecutionState {
            batch: uuid::Uuid::now_v7(),
            checkpoint: Arc::new(
                crate::verification::state::Checkpoint::new(1, &state, Arc::new(row))
                    .expect("the state prepares"),
            ),
            attribution: background(),
            acked: Mutex::new(Some(sender)),
        };
        (write, acked)
    }

    /// The staged rows of one Verifier or audit write.
    ///
    /// # Panics
    ///
    /// Panics when the write stages no rows.
    fn staged(write: &ScribeWrite) -> Vec<StagedRow> {
        match write {
            ScribeWrite::Result { payload, .. } => {
                payload.rows().iter().map(|row| row.row.clone()).collect()
            }
            ScribeWrite::ExecutionInputs { row, .. } => vec![row.row.clone()],
            ScribeWrite::Audit(Some(row)) => vec![row.clone()],
            _ => panic!("not a staged write"),
        }
    }

    /// Proves a staged audit or Verifier write is charged the memory its
    /// staged rows hold, and that a large output stays charged at least its
    /// value's bytes.
    ///
    /// # Panics
    ///
    /// Panics when a weight differs from its rows' owned memory or a large
    /// output is undercharged.
    #[test]
    fn staged_writes_charge_their_owned_memory() {
        for write in [
            result(&uid(), background()),
            direct_inputs(ExecutionId::new_v7(), background()),
            ScribeWrite::from(decision("cards.read")),
        ] {
            let owned: usize = staged(&write).iter().map(StagedRow::owned_bytes).sum();
            assert!(owned > 0);
            assert_eq!(ScribeSink::weight(&write), owned);
        }

        let reason = 64 * 1024;
        assert!(ScribeSink::weight(&drift_result(&uid(), background(), 0, reason)) > reason);
    }

    /// Proves a revision is charged the variable values it retains: a
    /// requirement settlement capturing a large actual value, data, and
    /// reason, and the terminal outcome repeating them, charge at least
    /// those bytes without any publication, so an outbox of exactly that
    /// charge refuses another reservation while the revision waits and
    /// admits one once it is written; the process memory ledger holds the
    /// same charge while it waits and nothing once it is written.
    ///
    /// # Panics
    ///
    /// Panics when the revision is undercharged, a reservation is admitted
    /// while it waits, none is once it is written, or the process ledger
    /// differs from the revision's charge.
    #[tokio::test]
    async fn checkpoint_charge_tracks_variable_settlements() {
        let value = 64 * 1024;
        let requirement = ExecutedRequirement {
            result: RequirementResult {
                lineage: None,
                id: TaskId::new("judge").expect("task id"),
                step: None,
                item_index: None,
                iteration_index: None,
                statement: "judge".to_owned(),
                outcome: RequirementOutcome::Passed,
                reason: "r".repeat(value),
                actual: Some(serde_json::Value::String("a".repeat(value))),
                citations: Vec::new(),
                rejected_citations: Vec::new(),
                data: Some(serde_json::Map::from_iter([(
                    "d".to_owned(),
                    serde_json::Value::String("d".repeat(value)),
                )])),
                detail: None,
            },
            check: serde_json::from_value::<Check>(serde_json::json!({
                "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
            }))
            .expect("assert check decodes"),
            provenance: None,
            tool_calls: Vec::new(),
        };
        let mut state = wyrd_spec::verification::state::ExecutionState::fresh();
        state
            .invocations
            .push(wyrd_spec::verification::state::InvocationRecord {
                sequence: 1,
                producer: wyrd_spec::verification::execution::Producer {
                    step_id: requirement.result.id.clone(),
                    item_index: None,
                    iteration_index: None,
                    attempt: 1,
                },
                settlement: Some(
                    wyrd_spec::verification::execution::InvocationSettlement::Requirement {
                        result: Box::new(requirement.clone()),
                    },
                ),
                tool_calls_spent: 0,
                released: false,
            });
        state.terminal = Some(wyrd_spec::verification::state::TerminalSelection {
            result_id: wyrd_spec::ids::VerificationResultId::new_v7(),
            started_at: Utc::now(),
            ended_at: Utc::now(),
            outcome: ExecutedOutcome {
                verdict: VerificationVerdict::Passed,
                requirements: vec![requirement],
                steps: Vec::new(),
                evidence: std::collections::BTreeMap::new(),
            },
        });
        let (write, acked) = execution_state_of(ExecutionId::new_v7(), state);
        let weight = ScribeSink::weight(&write);
        assert!(
            weight >= 6 * value,
            "a revision is charged its six {value}-byte values, not {weight}"
        );

        let scribe = Arc::new(TableGate::new(ScribeTable::ExecutionEvents));
        let memory = wyrd_runtime::resources::ByteLedger::new(u64::MAX);
        let outbox = ScribeSink::bounded_outbox(
            Some(ScribeRoute::Local(Arc::clone(&scribe) as _, None)),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            wyrd_runtime::outbox::OutboxLimits {
                items: 16,
                bytes: weight,
            },
            None,
            Some(&memory),
        );
        let tenant = DataTenantId::new_v7();
        outbox
            .reserve(1)
            .expect("an empty outbox admits the revision")
            .stage(tenant, write);
        let Err(refused) = outbox.reserve(1) else {
            panic!("a waiting revision holds its whole charge");
        };
        assert_eq!(refused.unit, "bytes");
        assert_eq!(
            memory.used(),
            weight as u64,
            "a waiting revision holds its charge on the process ledger"
        );
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), acked)
            .await
            .expect("the revision is written")
            .expect("the revision is accepted");
        assert_eq!(
            outbox
                .settle(Instant::now() + Duration::from_secs(10))
                .await,
            0
        );
        outbox
            .reserve(1)
            .expect("a written revision releases its charge");
        assert_eq!(memory.used(), 0, "a written revision returns its bytes");
    }

    /// Proves cutting a mixed slice's frames into chunks copies no part: every
    /// chunk shares its frame's parts, the chunks' borrowed projections
    /// concatenate to the frame's own dense batch, and cutting the same frame
    /// again, as a retry does, yields the same rows, owners, and batches.
    ///
    /// # Panics
    ///
    /// Panics when a chunk copies its frame's parts or a chunk's rows,
    /// owners, or batch differ from the frame's or a retry's.
    #[test]
    fn borrowed_projection_preserves_mixed_rows_and_retry_frames() {
        let tenant = DataTenantId::new_v7();
        let slice = vec![
            ScribeWrite::from(decision("cards.read")),
            drift_result(&uid(), background(), 2, 3),
            ScribeWrite::from(decision("cards.write \u{e9}")),
            ScribeWrite::from(capture(tenant)),
            ScribeWrite::from(decision("cards.delete")),
        ];
        let mut lost = BTreeSet::new();
        let frames = ScribeSink::frames(&slice, usize::MAX, &mut lost);
        assert!(lost.is_empty());
        for frame in &frames {
            let table = frame.table.fqn();
            let whole = Part::dense(&frame.parts).expect("the frame projects");
            let chunks = ScribeSink::chunks(frame, 1);
            assert_eq!(chunks.len(), frame.parts.len(), "{table}");
            for chunk in &chunks {
                assert!(
                    Arc::ptr_eq(&chunk.parts, &frame.parts),
                    "{table}: a chunk shares its frame's parts"
                );
            }
            let cut = chunks
                .iter()
                .map(|chunk| Part::dense(chunk.rows()).expect("the chunk projects"))
                .collect::<Vec<_>>();
            assert_eq!(
                concat_batches(whole.schema_ref(), &cut).expect("chunks concatenate"),
                whole,
                "{table}"
            );
            let retry = ScribeSink::chunks(frame, 1);
            for (first, again) in chunks.iter().zip(&retry) {
                assert_eq!(first.range, again.range, "{table}");
                assert_eq!(first.owners, again.owners, "{table}");
                assert_eq!(
                    Part::dense(first.rows()).expect("projects"),
                    Part::dense(again.rows()).expect("projects"),
                    "{table}"
                );
            }
        }
    }

    /// Proves the frames of a mixed slice build every staged audit and
    /// Verifier row straight into one dense batch per destination: each
    /// encoded frame decodes to exactly the rows its writes' own one-row
    /// projections hold, in slice order with nulls and Variants intact, each
    /// attributed row followed by its own write's subject and actor, audit
    /// rows carrying none, and gateway captures keeping their bulk
    /// projection.
    ///
    /// # Panics
    ///
    /// Panics when a frame's destination, rows, order, values, owners, or
    /// attribution differ from the reference.
    #[test]
    fn dense_projection_preserves_records_and_attribution() {
        let tenant = DataTenantId::new_v7();
        let (first, second) = (background(), background());
        let slice = vec![
            ScribeWrite::from(decision("cards.read")),
            drift_result(&uid(), first, 2, 3),
            direct_inputs(ExecutionId::new_v7(), second),
            ScribeWrite::from(decision("cards.write \u{e9}")),
            result(&uid(), second),
            ScribeWrite::from(capture(tenant)),
        ];
        let mut lost = BTreeSet::new();
        let frames = ScribeSink::frames(&slice, usize::MAX, &mut lost);
        assert!(lost.is_empty());
        let mut seen = Vec::new();
        for frame in &frames {
            let table = frame.table.fqn();
            let chunks = ScribeSink::chunks(frame, usize::MAX);
            assert_eq!(chunks.len(), 1, "{table}");
            let mut streams = chunks[0]
                .encode(tenant, (uuid::Uuid::now_v7(), 0, 0), usize::MAX, false)
                .expect("the frame encodes");
            assert_eq!(streams.len(), 1, "{table}");
            let (batch, positions) = streams.remove(0);
            let FramePayload::Ipc(ipc) = batch.payload else {
                panic!("a peer frame carries its stream");
            };
            let decoded = StreamReader::try_new(std::io::Cursor::new(ipc.to_vec()), None)
                .expect("the stream opens")
                .map(|batch| batch.expect("the stream decodes"))
                .collect::<Vec<_>>();
            let decoded = concat_batches(decoded[0].schema_ref(), &decoded).expect("one batch");
            let owners = positions.into_iter().collect::<Vec<_>>();
            let reference = if matches!(frame.table, ScribeTable::Calls | ScribeTable::Spans) {
                let ScribeWrite::Capture(capture) = &slice[5] else {
                    unreachable!("position 5 is the capture")
                };
                CallCapture::project(&[(5, &**capture)])
                    .expect("the capture projects")
                    .into_iter()
                    .find(|(destination, _, _)| *destination == frame.table)
                    .map(|(_, batch, _)| batch)
                    .expect("the capture fills this destination")
            } else {
                let rows = owners
                    .iter()
                    .flat_map(|&position| staged(&slice[position]))
                    .filter(|row| Arc::ptr_eq(row.schema(), frame.parts[0].schema()))
                    .map(|row| StagedRow::project(&[row]).expect("one row projects"))
                    .collect::<Vec<_>>();
                concat_batches(rows[0].schema_ref(), &rows).expect("reference rows")
            };
            let width = reference.num_columns();
            assert_eq!(
                decoded
                    .project(&(0..width).collect::<Vec<_>>())
                    .expect("table columns"),
                reference,
                "{table}"
            );
            if frame.table == ScribeTable::AuditLog {
                assert_eq!(
                    decoded.num_columns(),
                    width,
                    "audit rows carry their own pair"
                );
            } else {
                let column = |name: &str| {
                    decoded
                        .column_by_name(name)
                        .expect("attribution column")
                        .as_string::<i32>()
                        .iter()
                        .map(|value| value.expect("attributed").to_owned())
                        .collect::<Vec<_>>()
                };
                let pairs = frame
                    .owners
                    .iter()
                    .map(|(_, pair)| *pair)
                    .collect::<Vec<_>>();
                let ids = |pick: fn(&Attribution) -> PrincipalId| {
                    pairs
                        .iter()
                        .map(|pair| pick(pair).to_string())
                        .collect::<Vec<_>>()
                };
                assert_eq!(column(SUB_PRINCIPAL_ID), ids(|pair| pair.sub_principal_id));
                assert_eq!(column(ACT_PRINCIPAL_ID), ids(|pair| pair.act_principal_id));
            }
            seen.push((frame.table, owners));
        }
        assert_eq!(
            seen,
            [
                (ScribeTable::AuditLog, vec![0, 3]),
                (ScribeTable::ExecutionOutputs, vec![1, 4]),
                (ScribeTable::ExecutionInputs, vec![2]),
                (ScribeTable::Calls, vec![5]),
                (ScribeTable::Spans, vec![5]),
                (ScribeTable::Results, vec![1, 4]),
            ]
        );
    }

    /// Proves one Verifier execution's inputs record, state revisions, and
    /// result share a lane whatever the attempt or Card judged, while
    /// different executions of one tenant spread over several.
    ///
    /// # Panics
    ///
    /// Panics when an execution's writes split across lanes or executions
    /// do not spread.
    #[test]
    fn verification_items_share_execution_lanes_and_executions_spread() {
        let lanes: BTreeSet<u64> = (0..64)
            .map(|_| {
                let execution = ExecutionId::new_v7();
                let lane = ScribeSink::lane(&direct_inputs(execution, background()));
                assert_eq!(ScribeSink::lane(&execution_state(execution).0), lane);
                for _ in 0..2 {
                    let attempt = execution_result(execution, &uid(), background(), 0, 0);
                    assert_eq!(ScribeSink::lane(&attempt), lane);
                }
                lane % SCRIBE_LANES as u64
            })
            .collect();
        assert!(lanes.len() > 1, "one tenant's executions spread over lanes");
    }

    /// Proves a state revision is acknowledged once its own frame is,
    /// while another frame of its slice is still held in Scribe.
    ///
    /// # Panics
    ///
    /// Panics when the revision waits for the held frame or the slice
    /// completes before it is released.
    #[tokio::test]
    async fn a_revision_is_acknowledged_at_its_own_frame() {
        let scribe = Arc::new(TableGate::new(ScribeTable::Objects));
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let (revision, acked) = execution_state(ExecutionId::new_v7());
        let slice = vec![object("held").0, revision];
        let writing = tokio::spawn({
            let outbox = Arc::clone(&outbox);
            async move {
                outbox
                    .sink()
                    .write(tenant, uuid::Uuid::now_v7(), &slice)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), acked)
            .await
            .expect("the revision is not held by its slice")
            .expect("the revision is accepted");
        assert!(!writing.is_finished(), "the object frame is still held");
        scribe.release.add_permits(1);
        writing
            .await
            .expect("the write completes")
            .expect("the slice is written");
    }

    /// A Scribe that holds every frame naming execution `held` until
    /// `release` has a permit, reports the first held frame it admits as
    /// failed, as when its ACK is lost, and acknowledges everything through
    /// `inner`.
    struct Stalling {
        /// Records every admitted frame.
        inner: Arc<RecordingScribe>,
        /// The held execution's ID, as its rows spell it.
        held: String,
        /// Permits the held frames wait for.
        release: tokio::sync::Semaphore,
        /// Signalled when a held frame arrives and after every admission.
        progress: tokio::sync::Notify,
        /// Whether a held frame's ACK was already lost.
        lost: std::sync::atomic::AtomicBool,
    }

    impl Stalling {
        /// Holds execution `held`'s frames.
        fn new(held: ExecutionId) -> Self {
            Self {
                inner: Arc::default(),
                held: held.to_string(),
                release: tokio::sync::Semaphore::new(0),
                progress: tokio::sync::Notify::new(),
                lost: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// Waits until `done` holds of the admitted frames, rechecking after
        /// every admission or held arrival.
        ///
        /// # Panics
        ///
        /// Panics when `done` still fails ten seconds after the last signal.
        async fn until(&self, done: impl Fn(&[Received]) -> bool) {
            while !done(&self.inner.received()) {
                tokio::time::timeout(Duration::from_secs(10), self.progress.notified())
                    .await
                    .expect("the outbox makes progress");
            }
        }
    }

    #[async_trait::async_trait]
    impl Scribe for Stalling {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Admits `frame` through the recording Scribe, after a release
        /// permit when it names the held execution, losing the first held
        /// admission's ACK.
        ///
        /// # Errors
        ///
        /// Returns [`ScribeError::IngressClosed`] for the lost ACK and the
        /// recording Scribe's refusal otherwise.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let held = String::from_utf8_lossy(&payload_ipc(&frame.payload)).contains(&self.held);
            if held {
                self.progress.notify_one();
                self.release
                    .acquire()
                    .await
                    .expect("the release stays open")
                    .forget();
            }
            let admission = self.inner.ingest_frame(frame).await;
            self.progress.notify_one();
            if held && !self.lost.swap(true, Ordering::SeqCst) {
                return Err(ScribeError::IngressClosed);
            }
            admission
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// Proves independent executions drain while one execution's lane is
    /// stalled, and the stalled execution keeps its order across slices and
    /// a lost ACK: execution A's inputs record is held in Scribe while its
    /// result is staged behind it, another execution in another lane of the
    /// same tenant and an execution of another tenant are written in full
    /// meanwhile, and once released A's inputs frame, whose ACK is lost, is
    /// replayed under the same batch id before A's output and then its
    /// summary are submitted.
    ///
    /// # Panics
    ///
    /// Panics when the other executions wait for A, A's frames overtake its
    /// inputs, or the replay changes identity.
    #[tokio::test]
    async fn verification_lanes_keep_phase_order_across_retry() {
        let held = ExecutionId::new_v7();
        let lane = |execution| {
            ScribeSink::lane(&direct_inputs(execution, background())) % SCRIBE_LANES as u64
        };
        let free = std::iter::repeat_with(ExecutionId::new_v7)
            .take(64)
            .find(|execution| lane(*execution) != lane(held))
            .expect("some execution takes another lane");
        let scribe = Arc::new(Stalling::new(held));
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES,
        );
        let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
        let stage = |tenant, execution| {
            outbox.stage(tenant, direct_inputs(execution, background()));
            outbox.stage(
                tenant,
                execution_result(execution, &uid(), background(), 0, 0),
            );
        };
        outbox.stage(tenant, direct_inputs(held, background()));
        tokio::time::timeout(Duration::from_secs(10), scribe.progress.notified())
            .await
            .expect("A's inputs reach Scribe");
        outbox.stage(tenant, execution_result(held, &uid(), background(), 0, 0));
        stage(tenant, free);
        stage(other, ExecutionId::new_v7());

        let summaries = |frames: &[Received]| {
            frames
                .iter()
                .filter(|frame| frame.table == "bifrost.verification.results")
                .count()
        };
        scribe.until(|frames| summaries(frames) == 2).await;
        let names = |frame: &Received, execution: &str| {
            String::from_utf8_lossy(&frame.ipc).contains(execution)
        };
        assert!(
            scribe
                .inner
                .received()
                .iter()
                .all(|frame| !names(frame, &scribe.held)),
            "nothing of A is admitted while it is held"
        );

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settle(&outbox).await;
        let frames: Vec<_> = scribe
            .inner
            .received()
            .into_iter()
            .filter(|frame| names(frame, &scribe.held))
            .collect();
        let tables: Vec<_> = frames.iter().map(|frame| frame.table.as_str()).collect();
        assert_eq!(
            tables,
            [
                "bifrost.verification.execution_inputs",
                "bifrost.verification.execution_inputs",
                "bifrost.verification.execution_outputs",
                "bifrost.verification.results",
            ]
        );
        assert_eq!(
            frames[0].batch_id, frames[1].batch_id,
            "the replay is identical"
        );
        assert_eq!(summaries(&scribe.inner.received()), 3);
    }

    /// One completed storage object write at `path`, and the receiver its
    /// acknowledgement fires.
    fn object(path: &str) -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        let fact = ObjectFact {
            storage_path: path.to_owned(),
            backend: StorageBackendKind::Local,
            size_bytes: 1,
            origin: ObjectOrigin::CardFile,
            state: ObjectState::Completed,
            recorded_at: chrono::Utc::now(),
            card_uid: Some(uid()),
            relative_path: Some("a.txt".to_owned()),
            detail: ObjectDetail {
                attribution: Some(background()),
                sha256: Some(base64::engine::general_purpose::STANDARD.encode([7; 32])),
                ..ObjectDetail::default()
            },
        };
        let (acked, receiver) = tokio::sync::oneshot::channel();
        let write = ScribeWrite::from(wyrd_runtime::objects::StagedObject { fact, acked });
        (write, receiver)
    }

    /// One accepted Run operation's metric rows, each too large to share a
    /// stream under [`SMALL_REQUEST_BYTES`], and the receiver their
    /// acknowledgement fires.
    ///
    /// # Panics
    ///
    /// Panics when the rows do not form a batch.
    fn split_rows() -> (ScribeWrite, tokio::sync::oneshot::Receiver<()>) {
        let names = arrow::array::StringArray::from_iter_values(
            (0..SPLIT_STREAMS).map(|row| format!("{row}").repeat(SMALL_REQUEST_BYTES / 3)),
        );
        let rows = arrow::array::RecordBatch::try_from_iter([(
            "name",
            Arc::new(names) as arrow::array::ArrayRef,
        )])
        .expect("the rows form a batch");
        let (sender, acked) = tokio::sync::oneshot::channel();
        let write = ScribeWrite::FencedRows {
            table: ScribeTable::ExperimentMetrics,
            batch: uuid::Uuid::now_v7(),
            rows,
            attribution: background(),
            acked: Mutex::new(Some(sender)),
        };
        (write, acked)
    }

    /// Streams [`split_rows`] is submitted as: one per row.
    const SPLIT_STREAMS: usize = 4;

    /// Proves a multirow recording whose first stream Scribe acknowledged
    /// and whose second it rejected for good is never reported written: the
    /// slice completes, the remaining streams are still submitted, and the
    /// waiter's sender is dropped, an unknown outcome, never success.
    ///
    /// # Panics
    ///
    /// Panics when the waiter is told the rows were written.
    #[tokio::test]
    async fn a_split_recording_is_not_acknowledged_after_a_later_stream_is_rejected() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.accept_next();
        scribe.refuse_next(ScribeError::PayloadTooLarge {
            bytes: SMALL_REQUEST_BYTES + 1,
            limit: SMALL_REQUEST_BYTES,
        });
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        let (write, acked) = split_rows();
        let slice = vec![write];

        outbox
            .sink()
            .write(DataTenantId::new_v7(), uuid::Uuid::now_v7(), &slice)
            .await
            .expect("a terminal rejection completes the slice");
        drop(slice);

        assert_eq!(
            scribe.attempts(),
            SPLIT_STREAMS,
            "every stream is submitted"
        );
        assert_eq!(scribe.rows(), SPLIT_STREAMS - 1);
        acked
            .await
            .expect_err("a recording missing a rejected stream is not written");
    }

    /// Proves a multirow recording whose first stream Scribe acknowledged
    /// and whose second it deferred is not acknowledged early: the slice
    /// fails for retry with the waiter still pending, and the retried slice
    /// resubmits the same identities, acknowledges the waiter once every
    /// stream is taken, and leaves each row once under its stream's identity.
    ///
    /// # Panics
    ///
    /// Panics when the waiter is notified before the retry, the retry does
    /// not notify it, or a stream changes identity.
    #[tokio::test]
    async fn a_split_recording_is_acknowledged_only_once_every_stream_is() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.accept_next();
        scribe.refuse_next(ScribeError::IngestBusy {
            table: ScribeTable::ExperimentMetrics.fqn().to_owned(),
        });
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        let (write, mut acked) = split_rows();
        let slice = vec![write];
        let (tenant, key) = (DataTenantId::new_v7(), uuid::Uuid::now_v7());

        let refused = outbox.sink().write(tenant, key, &slice).await;
        assert_eq!(refused, Err(ScribeRefusal::Saturated));
        assert!(
            pending(&mut acked),
            "one acknowledged stream of several is not the recording"
        );
        let first = scribe.submitted();
        assert_eq!(first.len(), 2, "no stream follows a deferred one");

        outbox
            .sink()
            .write(tenant, key, &slice)
            .await
            .expect("the retried slice is written");
        acked.await.expect("every stream was acknowledged");
        let retried = scribe.submitted();
        assert_eq!(retried[2..4], first[..], "a retry keeps each identity");
        let kept = retained(scribe.received());
        assert_eq!(kept.len(), SPLIT_STREAMS);
        assert_eq!(
            kept.iter().map(|frame| frame.rows).sum::<usize>(),
            SPLIT_STREAMS
        );
    }

    /// Whether `acked` has not fired yet.
    fn pending(acked: &mut tokio::sync::oneshot::Receiver<()>) -> bool {
        matches!(
            acked.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    }

    /// Proves an inventory write's acknowledgement is its own and isolated.
    ///
    /// While an object frame is held in Scribe its waiter is not notified,
    /// so a caller's bounded wait times out, and audit, capture, a server
    /// span copy, and a direct execution's inputs and result in other lanes
    /// are written meanwhile; a lost ACK is not success, and the waiter is
    /// notified only once the replayed frame is acknowledged. A terminal
    /// rejection and a process that reaches no Scribe drop the waiter's
    /// sender instead, an unknown outcome, never success.
    ///
    /// # Panics
    ///
    /// Panics when a waiter is notified without its own acknowledgement,
    /// another producer waits for the held write, or a lost write notifies.
    #[tokio::test]
    async fn inventory_ack_is_isolated() {
        let lane = |write: &ScribeWrite| ScribeSink::lane(write) % SCRIBE_LANES as u64;
        let path = (0..64)
            .map(|index| format!("held-{index}"))
            .find(|path| lane(&object(path).0) != 0)
            .expect("some path takes a lane other than the span lane");
        let held_lane = lane(&object(&path).0);
        let elsewhere = |make: &dyn Fn() -> ScribeWrite| {
            std::iter::repeat_with(make)
                .take(256)
                .find(|write| lane(write) != held_lane)
                .expect("some write takes another lane")
        };
        let scribe = Arc::new(TableGate::new(ScribeTable::Objects));
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES,
        );
        let tenant = DataTenantId::new_v7();
        let (write, mut acked) = object(&path);
        outbox.stage(tenant, write);
        tokio::time::timeout(Duration::from_secs(10), scribe.arrived.notified())
            .await
            .expect("the object frame reaches Scribe");

        outbox.stage(
            tenant,
            elsewhere(&|| decision("bifrost.record.write").into()),
        );
        outbox.stage(tenant, elsewhere(&|| capture(tenant).into()));
        let (route, span) = span_copy(tenant);
        ServerSpanSink::new(Arc::clone(&outbox)).stage(route, span);
        let execution = std::iter::repeat_with(ExecutionId::new_v7)
            .take(256)
            .find(|execution| lane(&direct_inputs(*execution, background())) != held_lane)
            .expect("some execution takes another lane");
        outbox.stage(tenant, direct_inputs(execution, background()));
        outbox.stage(
            tenant,
            execution_result(execution, &uid(), background(), 0, 0),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let tables: HashSet<_> = scribe
                .inner
                .received()
                .into_iter()
                .map(|frame| frame.table)
                .collect();
            let written = [
                "bifrost.gateway.calls",
                "bifrost.traces.spans",
                "bifrost.verification.execution_inputs",
                "bifrost.verification.results",
            ]
            .iter()
            .all(|table| tables.contains(*table));
            if written && !scribe.inner.audit_frames().is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "other producers wait: {tables:?}"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut acked)
                .await
                .is_err(),
            "a held write's bounded wait times out"
        );

        scribe.inner.refuse_next(ScribeError::IngressClosed);
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), scribe.arrived.notified())
            .await
            .expect("the refused frame is replayed");
        assert!(pending(&mut acked), "a lost ACK is not success");
        scribe.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), acked)
            .await
            .expect("the acknowledgement arrives")
            .expect("its own acknowledgement notifies the waiter");

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settle(&outbox).await;
        scribe.inner.refuse_next(ScribeError::InvalidFrame);
        let (write, rejected) = object(&path);
        outbox.stage(tenant, write);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), rejected)
                .await
                .expect("the rejection settles")
                .is_err(),
            "a rejected write never notifies success"
        );

        let unreachable = ScribeSink::outbox(None, BIFROST_INGEST_REQUEST_LIMIT_BYTES);
        let (write, dropped) = object(&path);
        unreachable.stage(tenant, write);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), dropped)
                .await
                .expect("the drop settles")
                .is_err(),
            "a dropped write never notifies success"
        );
    }

    /// Proves audit decisions stage through the [`AuditStage`] seam and frame
    /// like every other write: one request's decisions share a lane and one
    /// `bifrost.system.audit_log` frame under the platform audit principal with
    /// no Card scope, the reserved system owner's decisions travel in their
    /// own frame, and every frame carries a v7 content identity.
    ///
    /// # Panics
    ///
    /// Panics when the frames, their rows, or attribution differ.
    #[tokio::test]
    async fn audit_decisions_frame_under_the_platform_audit_principal() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let audit: &dyn AuditStage = &*outbox;
        let tenant = DataTenantId::new_v7();
        let request = RequestId::now_v7();
        audit.stage(
            tenant,
            decision_in(request.clone(), "bifrost.query.read_decision"),
        );
        audit.stage(tenant, decision_in(request, "bifrost.record.write"));
        audit.stage(DataTenantId::SYSTEM_OWNER, decision("platform.authorize"));
        settle(&outbox).await;

        let mut frames = scribe
            .audit_frames()
            .into_iter()
            .map(|frame| {
                assert_eq!(frame.table, "bifrost.system.audit_log");
                assert_eq!(frame.principal, PLATFORM_AUDIT_PRINCIPAL);
                assert!(frame.card_scope.is_empty());
                assert_eq!(frame.batch_id.get_version_num(), 7);
                (frame.tenant, frame.rows)
            })
            .collect::<Vec<_>>();
        frames.sort_unstable();
        let mut expected = vec![(tenant, 2), (DataTenantId::SYSTEM_OWNER, 1)];
        expected.sort_unstable();
        assert_eq!(frames, expected);
    }

    /// Proves frames are sized by the bytes their rows hold, not by each
    /// one-row batch's allocated capacity: a slice of many small decisions
    /// travels as one frame, so it waits for one durable acknowledgement
    /// rather than one per few hundred rows. The slice is written straight
    /// through the sink, since the outbox spreads different requests over
    /// lanes.
    ///
    /// # Panics
    ///
    /// Panics when the write fails or the slice is split into more than one
    /// frame.
    #[tokio::test]
    async fn a_slice_of_small_writes_travels_as_one_frame() {
        const DECISIONS: usize = 2_000;
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let slice: Vec<ScribeWrite> = (0..DECISIONS)
            .map(|_| decision("bifrost.record.write").into())
            .collect();
        outbox
            .sink()
            .write(tenant, uuid::Uuid::now_v7(), &slice)
            .await
            .expect("the slice is written");

        let frames: Vec<_> = scribe
            .audit_frames()
            .into_iter()
            .map(|frame| frame.rows)
            .collect();
        assert_eq!(frames, vec![DECISIONS]);
    }

    /// Proves a retryable refusal replays the identical slice: the call and
    /// span frames are in flight together, so when the call frame is refused
    /// both are resubmitted under their original batch ids, and Scribe ends
    /// up holding each frame once.
    ///
    /// # Panics
    ///
    /// Panics when a resubmission changes identity or a frame is missing.
    #[tokio::test]
    async fn a_retry_resubmits_identical_frames() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: "bifrost.gateway.calls".to_owned(),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;

        let submitted = scribe.submitted();
        assert_eq!(submitted.len(), 4, "the whole slice is submitted twice");
        // The two frames are in flight together, so each attempt submits
        // them in whichever order their encodings finish.
        let (mut first, mut retry) = (submitted[..2].to_vec(), submitted[2..].to_vec());
        first.sort_unstable();
        retry.sort_unstable();
        assert_eq!(first, retry, "the retry keeps every identity");
        let held = retained(scribe.received())
            .iter()
            .map(|frame| frame.batch_id)
            .collect::<HashSet<_>>();
        assert_eq!(held, submitted[..2].iter().copied().collect::<HashSet<_>>());
    }

    /// Proves status rows of several executions travel as one ordinary
    /// shared execution-events frame, each row keeping its own attribution
    /// and its status, sequence 0, and occurrence time, and that a refused
    /// attempt and a redelivery resubmit the identical frame under one batch
    /// id with the same event identities.
    ///
    /// # Panics
    ///
    /// Panics when the rows split across frames, lose their attribution, or
    /// change on resubmission.
    #[tokio::test]
    async fn status_rows_share_one_frame_and_keep_identity_on_retry() {
        use wyrd_spec::verification::VerificationExecutionStatus as Status;
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: ScribeTable::ExecutionEvents.fqn().to_owned(),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let callers = [background(), background(), background()];
        let statuses = [Status::Running, Status::Waiting, Status::Cancelled];
        let at = Utc::now();
        let slice: Vec<ScribeWrite> = callers
            .iter()
            .zip(statuses)
            .map(|(caller, status)| {
                ScribeWrite::status(
                    ExecutionId::new_v7(),
                    &uid(),
                    &uid(),
                    status,
                    None,
                    *caller,
                    at,
                )
            })
            .collect();
        let key = uuid::Uuid::now_v7();
        assert!(
            outbox.sink().write(tenant, key, &slice).await.is_err(),
            "the refused attempt fails the slice"
        );
        for _ in 0..2 {
            outbox
                .sink()
                .write(tenant, key, &slice)
                .await
                .expect("the retry is written");
        }

        let submitted = scribe.submitted();
        assert_eq!(submitted.len(), 3, "one frame per attempt");
        assert!(submitted.iter().all(|batch| *batch == submitted[0]));
        let received = scribe.received();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].ipc, received[1].ipc, "the rows are unchanged");
        let frame = &received[0];
        assert_eq!(frame.table, ScribeTable::ExecutionEvents.fqn());
        assert_eq!(frame.rows, 3);
        assert_eq!(frame.pairs, callers);
        let batch = StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
            .expect("the frame opens")
            .next()
            .expect("the frame has a batch")
            .expect("the batch decodes");
        let text = |name: &str| -> Vec<Option<String>> {
            let column = arrow::compute::cast(
                batch.column_by_name(name).expect("the column is present"),
                &arrow::datatypes::DataType::Utf8,
            )
            .expect("the column casts");
            column
                .as_string::<i32>()
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect()
        };
        assert_eq!(text("event"), vec![Some("status".to_owned()); 3]);
        assert_eq!(
            text("status"),
            ["running", "waiting", "cancelled"].map(|word| Some(word.to_owned()))
        );
        assert_eq!(text("sequence"), vec![Some("0".to_owned()); 3]);
        assert_eq!(text("reason"), vec![None; 3]);
        assert_eq!(
            batch.column_by_name("value").expect("value").null_count(),
            3
        );
        let micros = batch
            .column_by_name("occurred_at")
            .expect("occurred_at")
            .as_primitive::<arrow::datatypes::TimestampMicrosecondType>()
            .values()
            .to_vec();
        assert_eq!(micros, vec![at.timestamp_micros(); 3]);
        let ids = text("event_id");
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3);
    }

    /// Proves a queued result keeps its write identities however it is
    /// staged: written in three slices, alongside or after other results and
    /// in either order, its output and its summary are each their own
    /// one-row frame under one batch id per table, carrying the same
    /// encoded rows every time, the two tables' ids differ, and other
    /// results keep their own ids. Five result writes cost ten frames.
    ///
    /// # Panics
    ///
    /// Panics when a resubmission changes a result's identity or rows, two
    /// results or tables share an identity, or a frame holds another row.
    #[tokio::test]
    async fn result_redelivery_keeps_batch_identity() {
        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let attribution = background();
        let [selected, other, later] = [(); 3].map(|()| result(&uid(), attribution));
        let slices = [
            vec![awaited(copied(&selected)), awaited(other)],
            vec![awaited(later), awaited(copied(&selected))],
            vec![awaited(selected)],
        ];
        for slice in &slices {
            outbox
                .sink()
                .write(tenant, uuid::Uuid::now_v7(), slice)
                .await
                .expect("the slice is written");
        }

        let received = scribe.received();
        assert_eq!(received.len(), 10, "two one-row frames per result write");
        let mut identities = HashMap::<(String, String), HashSet<_>>::new();
        for frame in &received {
            let [result_id] = frame_results(frame).try_into().expect("one row per frame");
            identities
                .entry((frame.table.clone(), result_id))
                .or_default()
                .insert((frame.batch_id, frame.ipc.clone()));
        }
        assert_eq!(identities.len(), 6, "three results in two tables");
        assert!(
            identities.values().all(|written| written.len() == 1),
            "every write of a result carries one identity and its rows: {identities:?}"
        );
        let ids = identities
            .values()
            .flatten()
            .map(|(batch_id, _)| *batch_id)
            .collect::<HashSet<_>>();
        assert_eq!(ids.len(), 6, "no two results or tables share an identity");
    }

    /// Proves direct results deliver as destination batches beside a queued
    /// one: a slice of 64 direct executions' inputs and results and one
    /// queued result is one inputs frame, one output frame, and one summary
    /// frame of 64 rows each plus the queued result's two keyed one-row
    /// frames, every summary frame after every detail frame. When Scribe
    /// refuses a frame retryably, writing the slice again under its key
    /// resubmits every frame under its original batch id and Scribe holds
    /// every row once.
    ///
    /// # Panics
    ///
    /// Panics when direct rows split into more frames, a summary precedes a
    /// detail, the retry changes an identity, or a row is missing.
    #[tokio::test]
    async fn direct_results_deliver_as_destination_batches() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::IngestBusy {
            table: "bifrost.verification.execution_inputs".to_owned(),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        let mut slice = Vec::new();
        for _ in 0..64 {
            let attribution = background();
            slice.push(direct_inputs(ExecutionId::new_v7(), attribution));
            slice.push(result(&uid(), attribution));
        }
        slice.push(awaited(result(&uid(), background())));
        let key = uuid::Uuid::now_v7();
        outbox
            .sink()
            .write(tenant, key, &slice)
            .await
            .expect_err("Scribe refuses the first attempt");
        outbox
            .sink()
            .write(tenant, key, &slice)
            .await
            .expect("the retried slice is written");

        let received = retained(scribe.received());
        let mut shape = received
            .iter()
            .map(|frame| (frame.table.as_str(), frame.rows))
            .collect::<Vec<_>>();
        shape.sort_unstable();
        assert_eq!(
            shape,
            [
                ("bifrost.verification.execution_inputs", 64),
                ("bifrost.verification.execution_outputs", 1),
                ("bifrost.verification.execution_outputs", 64),
                ("bifrost.verification.results", 1),
                ("bifrost.verification.results", 64),
            ]
        );
        let submitted = scribe.submitted();
        let (first, retry) = submitted.split_at(submitted.len() - 5);
        assert!(!first.is_empty(), "the refused attempt submitted frames");
        assert!(
            first.iter().all(|id| retry.contains(id)),
            "the retry keeps every identity"
        );
        let tables = retry
            .iter()
            .map(|id| {
                received
                    .iter()
                    .find(|frame| frame.batch_id == *id)
                    .map(|frame| frame.table.as_str())
                    .expect("every submitted frame is held")
            })
            .collect::<Vec<_>>();
        let summaries = tables
            .iter()
            .position(|table| *table == "bifrost.verification.results")
            .expect("summaries are submitted");
        assert!(
            tables[summaries..]
                .iter()
                .all(|table| *table == "bifrost.verification.results"),
            "every summary follows every detail: {tables:?}"
        );
    }

    /// Proves a terminal refusal is consumed: the rejected frame is dropped,
    /// the slice's other frames are still written, and a later write for the
    /// tenant is not blocked behind it.
    ///
    /// # Panics
    ///
    /// Panics when the rejection blocks or retries any write.
    #[tokio::test]
    async fn a_terminal_rejection_never_blocks_later_writes() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::InvalidFrame);
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;

        // Either capture frame may arrive first and take the refusal, so the
        // first slice leaves one frame and the second writes both.
        let mut tables = scribe
            .received()
            .iter()
            .map(|frame| frame.table.clone())
            .collect::<Vec<_>>();
        assert_eq!(tables.len(), 3, "{tables:?}");
        tables[1..].sort_unstable();
        assert_eq!(
            tables[1..],
            ["bifrost.gateway.calls", "bifrost.traces.spans"]
        );
        assert_eq!(scribe.attempts(), 4, "the rejected frame is never retried");
    }

    /// Proves a process that reaches no Scribe consumes its writes.
    ///
    /// # Panics
    ///
    /// Panics when the outbox claims a route or does not settle.
    #[tokio::test]
    async fn an_unreachable_route_drops() {
        let outbox = ScribeSink::outbox(None, BIFROST_INGEST_REQUEST_LIMIT_BYTES);
        assert!(!outbox.sink().reaches_scribe());
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        settle(&outbox).await;
    }

    /// Proves a pod without a local Scribe routes over the peer plane from
    /// membership and its peer identity alone, with no Oracle runtime, and
    /// keeps writes pending while membership names no ready Scribe.
    ///
    /// # Panics
    ///
    /// Panics when no peer route is selected or a write settles without a
    /// Scribe to take it.
    #[tokio::test]
    async fn a_peer_route_needs_no_oracle() {
        let outbox = outage_outbox();
        assert!(outbox.sink().reaches_scribe());
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, capture(tenant));
        let soon = Instant::now() + Duration::from_millis(200);
        assert_eq!(
            outbox.settle(soon).await,
            1,
            "a write waits for a ready Scribe"
        );
    }

    /// An outbox routed over the peer plane while membership names no ready
    /// Scribe: a sustained outage in which every write stays pending.
    ///
    /// # Panics
    ///
    /// Panics when no peer route is selected.
    fn outage_outbox() -> Arc<ScribeOutbox> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused.invalid/none")
            .expect("lazy pool builds without connecting");
        let cluster = Arc::new(ClusterRegistry::new(
            vala_sql::postgres::ValaPostgres::from_pool(pool),
            NodeId::new(uuid::Uuid::now_v7()),
        ));
        let tls = BifrostPeerTls::new(
            Vec::new(),
            "bifrost-peer".to_owned(),
            Vec::new(),
            secrecy::SecretString::from(String::new()),
        );
        let route = ScribeRoute::select(None, &cluster, Some(&tls), None);
        assert!(matches!(route, Some(ScribeRoute::Peer(_))));
        ScribeSink::outbox(route, BIFROST_INGEST_REQUEST_LIMIT_BYTES)
    }

    /// One tenant span copy routed to `tenant`, and the span it carries.
    ///
    /// # Panics
    ///
    /// Panics when the fixed principal id does not parse.
    fn span_copy(tenant: DataTenantId) -> (TenantSpanRoute, ResourceSpans) {
        let span = Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            name: "request".to_owned(),
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            ..Span::default()
        };
        (
            TenantSpanRoute {
                tenant,
                attribution: Attribution::direct(
                    "01900000-0000-7000-8000-000000000007"
                        .parse()
                        .expect("a principal id"),
                ),
            },
            ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            },
        )
    }

    /// Waits for every one of `spans`' permits to be free again.
    ///
    /// A written copy's permit is released when the outbox frees the copy on
    /// the blocking pool, and a cancelled write's when its task is dropped;
    /// both can land after `settle` or `shutdown` returns, so this acquires
    /// the whole pool rather than reading its count.
    ///
    /// # Panics
    ///
    /// Panics when a permit is still held after ten seconds.
    async fn every_permit_returns(spans: &ServerSpanSink) {
        let all = u32::try_from(TENANT_SPAN_PERMITS).expect("the permit pool fits a u32");
        let permits =
            tokio::time::timeout(Duration::from_secs(10), spans.permits.acquire_many(all))
                .await
                .expect("every permit returns")
                .expect("the permit pool stays open");
        drop(permits);
    }

    /// Proves platform diagnostics have their own bounded pool: through a
    /// sustained Scribe outage diagnostics past it, and any record over the
    /// safe-record ceiling, are dropped and counted at once while tenant
    /// copies still stage; a diagnostic ending before the writer is attached
    /// is dropped and counted `unattached`; once Scribe answers, a diagnostic
    /// lands under the system owner in the span table with the writer's
    /// identity.
    ///
    /// # Panics
    ///
    /// Panics when a bound is exceeded, a drop is not counted, a tenant copy
    /// is refused, or the written frame is misattributed.
    #[tokio::test]
    async fn diagnostics_are_bounded_independently_of_tenant_spans() {
        use wyrd_telemetry::TenantSpanSink as _;
        let writer = || {
            crate::components::platform::telemetry::DiagnosticWriter::new(
                wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7()),
                crate::config::ServerTarget::Combined,
            )
        };
        let diagnostic = |padding: usize| {
            let (_, mut copy) = span_copy(DataTenantId::SYSTEM_OWNER);
            copy.scope_spans[0].spans[0].name = "x".repeat(padding.max(1));
            copy
        };
        let outbox = outage_outbox();
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        spans.attach_diagnostics(writer());
        for _ in 0..2_048 + 16 {
            spans.stage_diagnostic(diagnostic(1));
        }
        spans.stage_diagnostic(diagnostic(wyrd_spec::platform_telemetry::RECORD_BYTES));
        assert_eq!(outbox.pending(), 2_048, "the diagnostic cap holds");
        assert_eq!(
            spans
                .diagnostics()
                .map(crate::components::platform::telemetry::DiagnosticWriter::health),
            Some((2_048, 17)),
            "shed and oversize diagnostics are counted"
        );
        let (route, copy) = span_copy(DataTenantId::new_v7());
        spans.stage(route, copy);
        assert_eq!(outbox.pending(), 2_049, "tenant copies keep their own pool");
        outbox.shutdown(Instant::now()).await;

        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || spans.stage_diagnostic(diagnostic(1)));
        let text = handle.render();
        assert!(
            text.contains(r#"wyrd_platform_diagnostics_dropped_total{reason="unattached"} 1"#),
            "an unattached sink counts its drop: {text}"
        );
        settle(&outbox).await;
        assert!(
            scribe.received().is_empty(),
            "an unattached sink drops diagnostics"
        );
        spans.attach_diagnostics(writer());
        spans.stage_diagnostic(diagnostic(1));
        settle(&outbox).await;
        let received = scribe.received();
        assert_eq!(received.len(), 1, "{received:?}");
        assert_eq!(received[0].tenant, DataTenantId::SYSTEM_OWNER);
        assert_eq!(received[0].table, "bifrost.traces.spans");
        assert_eq!(received[0].pairs, [Attribution::unresolved()]);
    }

    /// Proves tenant span staging is capped through a sustained Scribe
    /// outage without starving sibling writes: copies beyond the permit pool
    /// are dropped at once, audit and capture writes still stage, and
    /// abandoning the outbox at shutdown returns every permit. A copy
    /// written once Scribe answers returns its permit too.
    ///
    /// # Panics
    ///
    /// Panics when staging exceeds the cap, a sibling write is refused, or a
    /// permit is not returned.
    #[tokio::test]
    async fn sustained_scribe_outage_caps_tenant_spans() {
        let outbox = outage_outbox();
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        let tenant = DataTenantId::new_v7();
        for _ in 0..TENANT_SPAN_PERMITS + 16 {
            let (route, copy) = span_copy(tenant);
            spans.stage(route, copy);
        }
        assert_eq!(outbox.pending(), TENANT_SPAN_PERMITS, "the cap holds");
        assert_eq!(spans.permits.available_permits(), 0);
        outbox.stage(tenant, decision("cards.read"));
        outbox.stage(tenant, capture(tenant));
        assert_eq!(
            outbox.pending(),
            TENANT_SPAN_PERMITS + 2,
            "audit and capture take no span permit"
        );
        assert_eq!(
            outbox.shutdown(Instant::now()).await,
            TENANT_SPAN_PERMITS + 2
        );
        every_permit_returns(&spans).await;

        let scribe = Arc::new(RecordingScribe::default());
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as _, None);
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        let (route, copy) = span_copy(tenant);
        spans.stage(route, copy);
        settle(&outbox).await;
        let received = scribe.received();
        assert_eq!(received.len(), 1, "{received:?}");
        assert_eq!(received[0].table, "bifrost.traces.spans");
        assert_eq!(received[0].pairs, [route.attribution]);
        every_permit_returns(&spans).await;
    }

    /// A Scribe request ceiling well below the default, so a modest set of
    /// verification outputs needs several frames.
    const SMALL_REQUEST_BYTES: usize = 64 * 1024;

    /// Judgments whose output rows together split into several frames under
    /// [`SMALL_REQUEST_BYTES`] while each row fits.
    const DETAIL_RESULTS: usize = 8;

    /// Reason length of each [`detail`] judgment's one requirement.
    const DETAIL_REASON_BYTES: usize = 4096;

    /// [`DETAIL_RESULTS`] judgments attributed to `attribution`, whose
    /// output rows split into several frames under [`SMALL_REQUEST_BYTES`].
    /// They are attempts of `execution`, so they share one lane and are
    /// written as one slice.
    fn detail(attribution: Attribution, execution: ExecutionId) -> Vec<ScribeWrite> {
        (0..DETAIL_RESULTS)
            .map(|_| execution_result(execution, &uid(), attribution, 1, DETAIL_REASON_BYTES))
            .collect()
    }

    /// Starts an outbox submitting along `route` under a `request_bytes`
    /// Scribe ceiling.
    fn route_outbox(route: ScribeRoute, request_bytes: usize) -> Arc<ScribeOutbox> {
        ScribeSink::bounded_outbox(
            Some(route),
            request_bytes,
            ScribeSink::DEFAULT_LIMITS,
            None,
            None,
        )
    }

    /// Each distinct acknowledged frame once, in first-acknowledged order,
    /// as Scribe's batch-id dedup would retain them.
    fn retained(received: Vec<Received>) -> Vec<Received> {
        let mut seen = HashSet::new();
        received
            .into_iter()
            .filter(|frame| seen.insert(frame.batch_id))
            .collect()
    }

    /// The result ID of every output row in `frames`, in order.
    ///
    /// # Panics
    ///
    /// Panics when an item frame does not decode.
    fn output_results(frames: &[Received]) -> Vec<String> {
        frames
            .iter()
            .filter(|frame| frame.table == "bifrost.verification.execution_outputs")
            .flat_map(frame_results)
            .collect()
    }

    /// The result ID of every row of the Verifier result `frame`, in order.
    ///
    /// # Panics
    ///
    /// Panics when the frame does not decode.
    fn frame_results(frame: &Received) -> Vec<String> {
        StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
            .expect("a result frame opens")
            .flat_map(|batch| {
                let batch = batch.expect("a result batch decodes");
                let ids = batch
                    .column_by_name("result_id")
                    .expect("result_id column")
                    .as_string::<i32>()
                    .clone();
                (0..ids.len())
                    .map(|row| ids.value(row).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Asserts `frames` carry `results` output rows, each result once, in
    /// more than one frame within the small ceiling's budget, and that every
    /// output frame precedes every summary frame. Output frames are in flight
    /// together, so rows are compared without order.
    ///
    /// # Panics
    ///
    /// Panics when a row is missing or repeated, a frame is over budget, or
    /// a summary precedes an output.
    fn assert_bounded_detail(frames: &[Received], results: usize) {
        let tables = frames
            .iter()
            .map(|frame| frame.table.as_str())
            .collect::<Vec<_>>();
        let split = tables
            .iter()
            .position(|table| *table == "bifrost.verification.results")
            .expect("summaries were written");
        let (items, summaries) = tables.split_at(split);
        assert!(
            summaries
                .iter()
                .all(|table| *table == "bifrost.verification.results"),
            "every summary follows every output: {tables:?}"
        );
        assert!(
            items.len() > 1
                && items
                    .iter()
                    .all(|table| *table == "bifrost.verification.execution_outputs"),
            "the outputs split into several frames before the summaries: {tables:?}"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.ipc.len() <= SMALL_REQUEST_BYTES),
            "every frame fits the Scribe request ceiling: {:?}",
            frames
                .iter()
                .map(|frame| (frame.table.as_str(), frame.ipc.len()))
                .collect::<Vec<_>>()
        );
        let rows = output_results(frames);
        assert_eq!(rows.len(), results, "every output row once");
        assert_eq!(
            rows.iter().collect::<HashSet<_>>().len(),
            results,
            "no output row repeats"
        );
    }

    /// A Scribe that acknowledges through `inner` but reports the
    /// `lose`-th submission (zero-based) as failed, as when its ACK is lost.
    struct LostAck {
        /// Records every acknowledged frame.
        inner: Arc<RecordingScribe>,
        /// Submission whose ACK is lost.
        lose: usize,
        /// Submissions so far.
        seen: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Scribe for LostAck {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Acknowledges `frame` through the recording Scribe, then reports
        /// the scripted submission as unavailable.
        ///
        /// # Errors
        ///
        /// Returns [`ScribeError::IngressClosed`] for the lost submission and
        /// the recording Scribe's refusal otherwise.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let admission = self.inner.ingest_frame(frame).await?;
            if self.seen.fetch_add(1, Ordering::Relaxed) == self.lose {
                return Err(ScribeError::IngressClosed);
            }
            Ok(admission)
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// Proves gateway captures larger than one frame are grouped before they
    /// are projected: skewed payload captures, metadata-only captures, a
    /// two-attempt call and many owners reach in-process frames within the
    /// budget, each its own batch built by one payload concatenation and
    /// never copied again by a split, except one oversized capture that
    /// travels alone; the frames read back every row once in slice order
    /// with its own owner, and a retry or the peer plane yields the same
    /// frame ids and rows.
    ///
    /// # Panics
    ///
    /// Panics when a frame is over budget or undercharged, a row is lost,
    /// repeated, reordered or misattributed, the frames copy the payloads
    /// more than once, or a retry or the peer plane changes a frame.
    #[test]
    fn large_captures_reach_bounded_frames_without_a_split_copy() {
        use crate::test_support::CountingAllocator;
        let tenant = DataTenantId::new_v7();
        let budget = 256 * 1024;
        let both = [GatewayPayloadField::Request, GatewayPayloadField::Response];
        let sizes = [
            90_000, 10_000, 150_000, 0, 20_000, 700_000, 0, 60_000, 5_000, 120_000,
        ];
        let slice = sizes
            .iter()
            .enumerate()
            .map(|(index, &bytes)| {
                let mut facts = if bytes == 0 {
                    facts(policy(GatewayCaptureMode::Metadata, &[]))
                } else {
                    facts(policy(GatewayCaptureMode::Payload, &both))
                };
                facts.tenant = tenant;
                if bytes > 0 {
                    facts.request = Some(serde_json::json!({
                        "model": "dep-a/a",
                        "messages": [{"role": "user", "content": "x".repeat(bytes)}],
                    }));
                }
                if index == 2 {
                    let mut retried = facts.attempts[0].clone();
                    retried.ordinal = std::num::NonZeroU32::new(2).expect("nonzero");
                    facts.attempts.push(retried);
                    facts.attempts[0].outcome = facts.outcome;
                }
                ScribeWrite::from(CallCapture::from_facts(facts).expect("the capture projects"))
            })
            .collect::<Vec<_>>();
        let captures = slice
            .iter()
            .enumerate()
            .map(|(index, write)| match write {
                ScribeWrite::Capture(capture) => (index, &**capture),
                _ => unreachable!("every write is a capture"),
            })
            .collect::<Vec<_>>();
        let content = captures
            .iter()
            .map(|(_, capture)| capture.content_bytes())
            .sum::<usize>();
        let reference = CallCapture::project(&captures).expect("the slice projects");

        let key = uuid::Uuid::now_v7();
        let deliver = |in_process| {
            let mut lost = BTreeSet::new();
            let frames = ScribeSink::frames(&slice, budget, &mut lost);
            assert!(lost.is_empty());
            let mut delivered = Vec::new();
            for (index, frame) in frames.iter().enumerate() {
                for (place, chunk) in ScribeSink::chunks(frame, budget).iter().enumerate() {
                    let streams = chunk
                        .encode(tenant, (key, index, place), budget, in_process)
                        .expect("the chunk encodes");
                    delivered.extend(
                        streams
                            .into_iter()
                            .map(|(batch, owners)| (frame.table, batch, owners)),
                    );
                }
            }
            delivered
        };
        let (local, allocated) = CountingAllocator::measure(|| deliver(true));
        assert!(
            allocated < content + content / 2,
            "the payloads are copied once: {allocated} bytes for {content}"
        );
        let decoded = |payload: &FramePayload| match payload {
            FramePayload::Rows { rows, .. } => rows.clone(),
            FramePayload::Ipc(ipc) => {
                let batches = StreamReader::try_new(std::io::Cursor::new(ipc.to_vec()), None)
                    .expect("the stream opens")
                    .map(|batch| batch.expect("the stream decodes"))
                    .collect::<Vec<_>>();
                concat_batches(batches[0].schema_ref(), &batches).expect("one batch")
            }
        };
        for (_, batch, _) in &local {
            let FramePayload::Rows { rows, wire_bytes } = &batch.payload else {
                panic!("a local frame carries its rows");
            };
            assert!(
                *wire_bytes <= budget || rows.num_rows() == 1,
                "{wire_bytes} bytes in {} rows",
                rows.num_rows()
            );
            let retained = wyrd_queue::retained_bytes(rows).expect("retained bytes");
            assert!(
                retained <= *wire_bytes + *wire_bytes / 4 + 4096,
                "a frame owns its rows: {retained} retained for {wire_bytes}"
            );
        }
        for (table, batch, owners) in reference {
            let frames = local
                .iter()
                .filter(|(destination, _, _)| *destination == table)
                .collect::<Vec<_>>();
            let width = batch.num_columns();
            let rows = frames
                .iter()
                .map(|(_, frame, _)| {
                    decoded(&frame.payload)
                        .project(&(0..width).collect::<Vec<_>>())
                        .expect("table columns")
                })
                .collect::<Vec<_>>();
            assert_eq!(
                concat_batches(batch.schema_ref(), &rows).expect("frame rows"),
                batch,
                "{}",
                table.fqn()
            );
            let subjects = frames
                .iter()
                .flat_map(|(_, frame, _)| {
                    let rows = decoded(&frame.payload);
                    rows.column_by_name(SUB_PRINCIPAL_ID)
                        .expect("subject column")
                        .as_string::<i32>()
                        .iter()
                        .map(|value| value.expect("attributed").to_owned())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                subjects,
                owners
                    .iter()
                    .map(|(_, pair)| pair.sub_principal_id.to_string())
                    .collect::<Vec<_>>()
            );
            let positions = frames
                .iter()
                .flat_map(|(_, _, positions)| positions.iter().copied())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                positions,
                owners.iter().map(|(position, _)| *position).collect()
            );
        }
        let ids = |frames: &[(ScribeTable, super::ScribeBatch, BTreeSet<usize>)]| {
            frames
                .iter()
                .map(|(_, batch, owners)| (batch.batch_id, owners.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&deliver(true)),
            ids(&local),
            "a retry frames identically"
        );
        let peer = deliver(false);
        assert_eq!(ids(&peer), ids(&local), "the peer plane frames identically");
        for ((_, ours, _), (_, theirs, _)) in local.iter().zip(&peer) {
            assert_eq!(decoded(&ours.payload), decoded(&theirs.payload));
        }
    }

    /// Proves verification outputs larger than one frame under a lowered
    /// Scribe ceiling reach the local Scribe as bounded frames carrying
    /// every row once before the summaries, and that after a lost
    /// ACK the identical slice resubmits identical frame ids.
    ///
    /// # Panics
    ///
    /// Panics when a frame is over budget, a row is lost or repeated, or the
    /// retry changes a frame's identity.
    #[tokio::test]
    async fn an_oversized_detail_reaches_scribe_in_bounded_frames_that_replay_identically() {
        let recording = Arc::new(RecordingScribe::default());
        let scribe = LostAck {
            inner: Arc::clone(&recording),
            lose: 1,
            seen: AtomicUsize::new(0),
        };
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::new(scribe), None),
            SMALL_REQUEST_BYTES,
        );
        let tenant = DataTenantId::new_v7();
        for write in detail(background(), ExecutionId::new_v7()) {
            outbox.stage(tenant, write);
        }
        settle(&outbox).await;

        let submitted = recording.submitted();
        let frames = retained(recording.received());
        assert!(
            submitted.len() > frames.len(),
            "the lost ACK is retried: {submitted:?}"
        );
        assert_eq!(
            submitted.iter().collect::<HashSet<_>>(),
            frames
                .iter()
                .map(|frame| &frame.batch_id)
                .collect::<HashSet<_>>(),
            "the retry resubmits only identical frame ids"
        );
        assert_bounded_detail(&frames, DETAIL_RESULTS);
    }

    /// Verifier result `write` awaited as a queued runner awaits its
    /// delivery, which keys its frames by its result.
    ///
    /// # Panics
    ///
    /// Panics when `write` is not a Verifier result.
    fn awaited(write: ScribeWrite) -> ScribeWrite {
        let ScribeWrite::Result {
            payload,
            attribution,
            ..
        } = write
        else {
            panic!("not a Verifier result");
        };
        let (sender, _) = tokio::sync::oneshot::channel();
        ScribeWrite::Result {
            payload,
            attribution,
            acked: Mutex::new(Some(sender)),
        }
    }

    /// A copy of the Verifier `write`, sharing its staged rows.
    ///
    /// # Panics
    ///
    /// Panics when `write` is not an unqueued Verifier write.
    fn copied(write: &ScribeWrite) -> ScribeWrite {
        match write {
            ScribeWrite::Result {
                payload,
                attribution,
                ..
            } => ScribeWrite::Result {
                payload: payload.clone(),
                attribution: *attribution,
                acked: Mutex::new(None),
            },
            ScribeWrite::ExecutionInputs {
                row,
                attribution,
                queued: None,
            } => ScribeWrite::ExecutionInputs {
                row: row.clone(),
                attribution: *attribution,
                queued: None,
            },
            _ => panic!("not an unqueued Verifier write"),
        }
    }

    /// Proves the pod's own Scribe and a peer Scribe receive the same
    /// prepared frames: an execution's inputs record, then in a separate
    /// slice its oversized outputs and summaries, each lose one ACK and
    /// replay under the frame ids they first carried, and both routes retain
    /// the same frames, each carrying the same rows, attribution, and encoded
    /// stream within the budget, every
    /// local frame as canonical batches Scribe never decodes and every peer
    /// frame as the IPC stream its receiver validates. A gateway capture
    /// staged alongside travels each route the same way.
    ///
    /// # Panics
    ///
    /// Panics when a route loses, repeats, or changes a frame, a local frame
    /// carries a stream, or a peer frame carries canonical rows.
    #[tokio::test]
    async fn local_canonical_and_peer_ipc_preserve_frames_and_replay() {
        let (attribution, execution) = (background(), ExecutionId::new_v7());
        let inputs = direct_inputs(execution, attribution);
        let results = detail(attribution, execution);
        let lost_ack = |inner: &Arc<RecordingScribe>| LostAck {
            inner: Arc::clone(inner),
            lose: 1,
            seen: AtomicUsize::new(0),
        };

        let local = Arc::new(RecordingScribe::default());
        let ca = BifrostPeerCa::generate("scribe.peer.test").expect("peer CA");
        let leaf = ca.issue_leaf("scribe").expect("peer leaf");
        let peer = Arc::new(RecordingScribe::default());
        let address = serve_peer(
            &ca,
            &leaf,
            ScribeCapturePeerGrpc::new(Arc::new(lost_ack(&peer)) as _, None).into_server(),
        )
        .await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused.invalid/unused")
            .expect("a lazy pool never connects");
        let cluster = ClusterRegistry::new(
            vala_sql::postgres::ValaPostgres::from_pool(pool),
            NodeId::new(uuid::Uuid::now_v7()),
        );
        cluster.publish_snapshot_for_test(ClusterSnapshot::new(vec![scribe_lease(1, address)]));
        let peers = ScribePeers {
            cluster: Arc::new(cluster),
            tls: BifrostPeerTls::new(
                ca.ca_certificate_pem().as_bytes().to_vec(),
                ca.server_name().to_owned(),
                leaf.certificate_pem().as_bytes().to_vec(),
                secrecy::SecretString::from(leaf.private_key_pem().to_owned()),
            ),
            channels: Mutex::new(HashMap::new()),
            timeout: PEER_SUBMIT_TIMEOUT,
        };

        let tenant = DataTenantId::new_v7();
        let mut routes = Vec::new();
        for (route, recording) in [
            (ScribeRoute::Local(Arc::new(lost_ack(&local)), None), &local),
            (ScribeRoute::Peer(peers), &peer),
        ] {
            let in_process = route.in_process();
            let outbox = route_outbox(route, SMALL_REQUEST_BYTES);
            outbox.stage(tenant, copied(&inputs));
            outbox.stage(tenant, capture(tenant));
            settle(&outbox).await;
            for write in &results {
                outbox.stage(tenant, copied(write));
            }
            settle(&outbox).await;

            let submitted = recording.submitted();
            let frames = retained(recording.received());
            assert!(submitted.len() > frames.len(), "a lost ACK replays");
            assert!(
                frames.iter().all(|frame| frame.canonical == in_process),
                "local frames carry rows, peer frames streams"
            );
            let (captured, judged): (Vec<_>, Vec<_>) = frames
                .into_iter()
                .partition(|frame| !frame.table.starts_with("bifrost.verification."));
            let mut captured = captured
                .iter()
                .map(|frame| (frame.table.clone(), frame.rows, frame.pairs.clone()))
                .collect::<Vec<_>>();
            captured.sort_unstable_by(|ours, theirs| ours.0.cmp(&theirs.0));
            assert_eq!(captured.len(), 2, "{captured:?}");
            let (inputs_frames, detail): (Vec<_>, Vec<_>) = judged
                .into_iter()
                .partition(|frame| frame.table == "bifrost.verification.execution_inputs");
            assert_eq!(inputs_frames.len(), 1);
            assert_bounded_detail(&detail, DETAIL_RESULTS);
            let mut frames = inputs_frames
                .into_iter()
                .chain(detail)
                .map(|frame| {
                    assert!(frame.pairs.iter().all(|pair| *pair == attribution));
                    (frame.table, frame.rows, frame.ipc)
                })
                .collect::<Vec<_>>();
            frames.sort_unstable();
            routes.push((
                frames,
                captured
                    .into_iter()
                    .map(|(table, rows, _)| (table, rows))
                    .collect::<Vec<_>>(),
            ));
        }
        let [(local_frames, local_captured), (peer_frames, peer_captured)] =
            <[_; 2]>::try_from(routes).expect("two routes");
        assert_eq!(
            local_frames, peer_frames,
            "both routes admit the same frames"
        );
        assert_eq!(local_captured, peer_captured);
    }

    /// A Scribe that acknowledges through `inner` after yielding, recording
    /// the most submissions it held at once.
    #[derive(Default)]
    struct Overlapping {
        /// Records every acknowledged frame.
        inner: Arc<RecordingScribe>,
        /// Submissions currently held.
        active: AtomicUsize,
        /// Most submissions held at once.
        peak: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Scribe for Overlapping {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Holds `frame` across a few scheduler yields, so submissions the
        /// sink keeps in flight overlap here, then acknowledges it through
        /// the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's refusal.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.inner.ingest_frame(frame).await
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// A Scribe that holds every submission until `release` is set, counting
    /// the submissions it holds per tenant and in all, and their peaks.
    struct HeldAcks {
        /// Records every acknowledged frame.
        inner: Arc<RecordingScribe>,
        /// Submissions held now, per tenant.
        held: Mutex<HashMap<DataTenantId, usize>>,
        /// Most submissions held at once in all, and per tenant.
        peaks: Mutex<(usize, HashMap<DataTenantId, usize>)>,
        /// Submissions held now in all, watched by the test.
        holding: tokio::sync::watch::Sender<usize>,
        /// Set to let every held submission be acknowledged.
        release: tokio::sync::watch::Sender<bool>,
    }

    impl HeldAcks {
        /// A Scribe holding every submission until released.
        fn new() -> Self {
            Self {
                inner: Arc::default(),
                held: Mutex::default(),
                peaks: Mutex::default(),
                holding: tokio::sync::watch::channel(0).0,
                release: tokio::sync::watch::channel(false).0,
            }
        }

        /// Submissions of `tenant` held now.
        ///
        /// # Panics
        ///
        /// Panics when the lock is poisoned.
        fn held(&self, tenant: DataTenantId) -> usize {
            self.held
                .lock()
                .expect("held")
                .get(&tenant)
                .copied()
                .unwrap_or_default()
        }

        /// Adds `delta` to `tenant`'s held count, updating the total and the
        /// peaks.
        ///
        /// # Panics
        ///
        /// Panics when a lock is poisoned.
        fn shift(&self, tenant: DataTenantId, delta: isize) {
            let mut held = self.held.lock().expect("held");
            let count = held.entry(tenant).or_default();
            *count = count.saturating_add_signed(delta);
            let count = *count;
            let total = held.values().sum::<usize>();
            drop(held);
            let mut peaks = self.peaks.lock().expect("peaks");
            peaks.0 = peaks.0.max(total);
            let peak = peaks.1.entry(tenant).or_default();
            *peak = (*peak).max(count);
            drop(peaks);
            self.holding.send_replace(total);
        }
    }

    #[async_trait::async_trait]
    impl Scribe for HeldAcks {
        /// Always ready.
        fn is_ready(&self) -> bool {
            true
        }

        /// Holds `frame` until released, then acknowledges it through the
        /// recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's refusal.
        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let tenant = frame.authenticated_tenant;
            self.shift(tenant, 1);
            let _ = self
                .release
                .subscribe()
                .wait_for(|released| *released)
                .await;
            self.shift(tenant, -1);
            self.inner.ingest_frame(frame).await
        }

        /// Resolves through the recording Scribe.
        ///
        /// # Errors
        ///
        /// Returns the recording Scribe's resolution error.
        async fn resolve_write_table(
            &self,
            tenant: DataTenantId,
            table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            self.inner.resolve_write_table(tenant, table).await
        }
    }

    /// Detail writes of one execution enough for more chunks than one writer
    /// may hold under [`SMALL_REQUEST_BYTES`].
    fn many_details() -> Vec<ScribeWrite> {
        let execution = ExecutionId::new_v7();
        (0..8)
            .flat_map(|_| detail(background(), execution))
            .collect()
    }

    /// Every one of the four writers holds its eight deliveries at once while Scribe withholds acknowledgements, never more
    /// per writer nor more than the process ceiling in all, and encoding alone
    /// frees no capacity; releasing acknowledgements drains every slice.
    ///
    /// # Panics
    ///
    /// Panics when a writer cannot reach or exceeds its eight deliveries, the process ceiling is passed, a
    /// finished encoding returns capacity before its acknowledgement, or a
    /// row is lost.
    #[tokio::test]
    async fn delivery_limits_preserve_per_writer_ack_overlap() {
        let scribe = Arc::new(HeldAcks::new());
        let outbox = ScribeSink::bounded_outbox(
            Some(ScribeRoute::Local(Arc::clone(&scribe) as _, None)),
            SMALL_REQUEST_BYTES,
            ScribeSink::DEFAULT_LIMITS,
            None,
            None,
        );
        let tenants: Vec<DataTenantId> = (0..SCRIBE_WRITERS)
            .map(|_| DataTenantId::new_v7())
            .collect();
        for tenant in &tenants {
            for write in many_details() {
                outbox.stage(*tenant, write);
            }
        }
        let mut holding = scribe.holding.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            holding.wait_for(|held| *held == SCRIBE_DELIVERIES),
        )
        .await
        .expect("every writer reaches its deliveries")
        .expect("the Scribe is alive");
        for tenant in &tenants {
            assert_eq!(
                scribe.held(*tenant),
                FRAMES_IN_FLIGHT,
                "each writer holds its own deliveries"
            );
        }
        assert_eq!(
            outbox.sink().deliveries.available_permits(),
            0,
            "encoded deliveries awaiting acknowledgement keep their capacity"
        );
        scribe.release.send_replace(true);
        settle(&outbox).await;
        let (peak, per_tenant) = scribe.peaks.lock().expect("peaks").clone();
        assert_eq!(peak, SCRIBE_DELIVERIES);
        assert!(
            per_tenant.values().all(|peak| *peak == FRAMES_IN_FLIGHT),
            "no writer passes its own deliveries: {per_tenant:?}"
        );
        assert_eq!(
            outbox.sink().deliveries.available_permits(),
            SCRIBE_DELIVERIES
        );
        assert_eq!(
            output_results(&retained(scribe.inner.received())).len(),
            tenants.len() * 8 * DETAIL_RESULTS
        );
    }

    /// An encoding whose write is cancelled keeps its delivery permit while it
    /// runs, so repeated cancelled attempts stop at the process ceiling and a
    /// retry starts no encoding past it; once released, every permit returns
    /// exactly once and the retry completes.
    ///
    /// # Panics
    ///
    /// Panics when a cancelled encoding frees capacity, an encoding starts
    /// past the ceiling, the retry fails, or capacity returns other than once.
    #[tokio::test]
    async fn cancelled_encoding_retains_delivery_capacity() {
        let hold = Arc::new(EncodingHold::default());
        let mut sink = ScribeSink::new(
            Some(ScribeRoute::Local(
                Arc::new(RecordingScribe::default()),
                None,
            )),
            SMALL_REQUEST_BYTES,
            None,
        );
        sink.encoding_hold = Some(Arc::clone(&hold));
        let tenant = DataTenantId::new_v7();
        let slice = uuid::Uuid::now_v7();
        let items = many_details();
        for attempt in 1..=SCRIBE_WRITERS {
            let mut write = std::pin::pin!(sink.write(tenant, slice, &items));
            assert!(futures_util::FutureExt::now_or_never(write.as_mut()).is_none());
            hold.wait_started(attempt * FRAMES_IN_FLIGHT);
        }
        assert_eq!(hold.started(), SCRIBE_DELIVERIES);
        assert_eq!(
            sink.deliveries.available_permits(),
            0,
            "cancelled encodings keep their capacity"
        );
        let mut retry = std::pin::pin!(sink.write(tenant, slice, &items));
        assert!(futures_util::FutureExt::now_or_never(retry.as_mut()).is_none());
        assert_eq!(
            hold.started(),
            SCRIBE_DELIVERIES,
            "no encoding starts past the process ceiling"
        );
        hold.release();
        tokio::time::timeout(Duration::from_secs(10), retry)
            .await
            .expect("the retry completes")
            .expect("the retry is acknowledged");
        let deliveries = u32::try_from(SCRIBE_DELIVERIES).expect("small ceiling");
        drop(
            tokio::time::timeout(
                Duration::from_secs(10),
                sink.deliveries.acquire_many(deliveries),
            )
            .await
            .expect("every cancelled encoding returns its permit")
            .expect("the semaphore is open"),
        );
        assert_eq!(
            sink.deliveries.available_permits(),
            SCRIBE_DELIVERIES,
            "each permit returns exactly once"
        );
    }

    /// Proves a slice's frames await Scribe together rather than one at a
    /// time, never more than [`FRAMES_IN_FLIGHT`] at once, within the Scribe
    /// request ceiling, and that every summary is acknowledged after every detail row.
    ///
    /// # Panics
    ///
    /// Panics when frames are submitted one at a time, exceed the bound or
    /// the ceiling, lose a row, or a summary precedes a detail frame.
    #[tokio::test]
    async fn a_slice_keeps_a_bounded_number_of_frames_in_flight() {
        const ROUNDS: usize = 4;
        let scribe = Arc::new(Overlapping::default());
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        let tenant = DataTenantId::new_v7();
        let attribution = background();
        let execution = ExecutionId::new_v7();
        for write in (0..ROUNDS).flat_map(|_| detail(attribution, execution)) {
            outbox.stage(tenant, write);
        }
        settle(&outbox).await;

        let frames = scribe.inner.received();
        assert!(
            frames.len() > FRAMES_IN_FLIGHT,
            "the slice needs more frames than may be in flight: {}",
            frames.len()
        );
        let peak = scribe.peak.load(Ordering::SeqCst);
        assert!(
            (2..=FRAMES_IN_FLIGHT).contains(&peak),
            "frames overlap within the bound: {peak}"
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.ipc.len() <= SMALL_REQUEST_BYTES),
            "every frame fits the Scribe request ceiling"
        );
        let summaries = frames
            .iter()
            .position(|frame| frame.table == "bifrost.verification.results")
            .expect("summaries were written");
        let rows = |table: &str| {
            frames
                .iter()
                .filter(|frame| frame.table == table)
                .map(|frame| frame.rows)
                .sum::<usize>()
        };
        assert!(
            frames[summaries..]
                .iter()
                .all(|frame| frame.table == "bifrost.verification.results"),
            "every summary follows every output frame"
        );
        assert_eq!(
            rows("bifrost.verification.execution_outputs"),
            ROUNDS * DETAIL_RESULTS
        );
        assert_eq!(
            rows("bifrost.verification.results"),
            ROUNDS * DETAIL_RESULTS
        );
    }

    /// Proves a single output row larger than the budget is still submitted
    /// alone and whole, and a terminal Scribe size refusal consumes it
    /// without retry while its summary is still written.
    ///
    /// # Panics
    ///
    /// Panics when the row is split, retried, or left staged.
    #[tokio::test]
    async fn an_unsplittable_row_is_submitted_whole_and_terminal_refusal_consumes_it() {
        let scribe = Arc::new(RecordingScribe::default());
        scribe.refuse_next(ScribeError::PayloadTooLarge {
            bytes: SMALL_REQUEST_BYTES + 1,
            limit: SMALL_REQUEST_BYTES,
        });
        let outbox = route_outbox(
            ScribeRoute::Local(Arc::clone(&scribe) as _, None),
            SMALL_REQUEST_BYTES,
        );
        outbox.stage(
            DataTenantId::new_v7(),
            drift_result(&uid(), background(), 0, SMALL_REQUEST_BYTES),
        );
        settle(&outbox).await;

        assert_eq!(
            scribe.attempts(),
            2,
            "the output and summary rows are each submitted once, whole"
        );
        let received = scribe.received();
        assert_eq!(
            received
                .iter()
                .map(|frame| frame.table.as_str())
                .collect::<Vec<_>>(),
            ["bifrost.verification.results"],
            "the refused output row is consumed"
        );
    }

    /// A peer Scribe that accepts every capture call and never answers,
    /// recording the batch id it holds.
    #[derive(Clone, Default)]
    struct SilentPeer {
        /// Batch ids of every call received.
        held: Arc<Mutex<Vec<String>>>,
    }

    #[wyrd_tonic::tonic::async_trait]
    impl ScribeCapturePeerService for SilentPeer {
        /// Records the call's batch id and never returns.
        ///
        /// # Errors
        ///
        /// Never returns.
        async fn ingest_capture(
            &self,
            request: Request<IngestCaptureRequest>,
        ) -> Result<Response<IngestCaptureResponse>, Status> {
            self.held
                .lock()
                .expect("held")
                .push(request.into_inner().batch_id);
            std::future::pending().await
        }
    }

    /// Serves `service` over mutual TLS under `ca` and `leaf` on a loopback
    /// port, returning its address.
    ///
    /// # Panics
    ///
    /// Panics when the listener or TLS server cannot start.
    async fn serve_peer<S>(
        ca: &BifrostPeerCa,
        leaf: &wyrd_testing::bifrost::peer_ca::BifrostPeerLeaf,
        service: ScribeCapturePeerServiceServer<S>,
    ) -> String
    where
        S: ScribeCapturePeerService,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("peer listener binds");
        let port = listener.local_addr().expect("listener address").port();
        let incoming = async_stream::stream! {
            loop {
                yield listener.accept().await.map(|(stream, _)| stream);
            }
        };
        let server = wyrd_tonic::server::mutual_tls_server(
            wyrd_tonic::server::MutualTlsServerConfig::from_pem(
                leaf.certificate_pem().as_bytes(),
                leaf.private_key_pem().as_bytes(),
                ca.ca_certificate_pem().as_bytes(),
            ),
        )
        .expect("mutual TLS server builds");
        tokio::spawn(
            server
                .clone()
                .add_service(service)
                .serve_with_incoming(incoming),
        );
        format!("https://127.0.0.1:{port}")
    }

    /// A ready Scribe lease for `node` answering at `address`.
    fn scribe_lease(node: u128, address: String) -> ClusterRoleLease {
        let now = Utc::now();
        ClusterRoleLease {
            key: ClusterNodeKey {
                node_id: NodeId::new(uuid::Uuid::from_u128(node)),
                role: ClusterRole::Scribe,
            },
            address,
            fencing_token: 1,
            capability_version: 1,
            capabilities: ClusterCapabilities::ScribeV1(ScribeCapabilitiesV1 {
                tail_protocol_version: 1,
            }),
            ready: true,
            started_at: now,
            heartbeat_at: now,
        }
    }

    /// Proves a silent peer cannot hold a tenant: the first ready Scribe
    /// accepts every call and never answers, each held frame times out and
    /// its slice is retried under the same batch ids on the next ready
    /// Scribe, where an oversized verification detail arrives as bounded frames with
    /// every row once and another tenant's capture is written too.
    ///
    /// # Panics
    ///
    /// Panics when a held frame is not retried under its id, a row is lost
    /// or repeated, a frame is over budget, or the other tenant's capture is
    /// missing.
    #[tokio::test]
    async fn a_silent_peer_times_out_and_the_slice_retries_on_the_next_scribe() {
        let ca = BifrostPeerCa::generate("scribe.peer.test").expect("peer CA");
        let leaf = ca.issue_leaf("scribe").expect("peer leaf");
        let silent = SilentPeer::default();
        let silent_address = serve_peer(
            &ca,
            &leaf,
            ScribeCapturePeerServiceServer::new(silent.clone()),
        )
        .await;
        let recording = Arc::new(RecordingScribe::default());
        let ready_address = serve_peer(
            &ca,
            &leaf,
            ScribeCapturePeerGrpc::new(Arc::clone(&recording) as _, None).into_server(),
        )
        .await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused.invalid/unused")
            .expect("a lazy pool never connects");
        let cluster = ClusterRegistry::new(
            vala_sql::postgres::ValaPostgres::from_pool(pool),
            NodeId::new(uuid::Uuid::now_v7()),
        );
        cluster.publish_snapshot_for_test(ClusterSnapshot::new(vec![
            scribe_lease(1, silent_address),
            scribe_lease(2, ready_address),
        ]));
        let peers = ScribePeers {
            cluster: Arc::new(cluster),
            tls: BifrostPeerTls::new(
                ca.ca_certificate_pem().as_bytes().to_vec(),
                ca.server_name().to_owned(),
                leaf.certificate_pem().as_bytes().to_vec(),
                secrecy::SecretString::from(leaf.private_key_pem().to_owned()),
            ),
            channels: Mutex::new(HashMap::new()),
            timeout: Duration::from_millis(300),
        };
        let outbox = route_outbox(ScribeRoute::Peer(peers), SMALL_REQUEST_BYTES);
        let tenant = DataTenantId::new_v7();
        let other = DataTenantId::new_v7();
        for write in detail(background(), ExecutionId::new_v7()) {
            outbox.stage(tenant, write);
        }
        outbox.stage(other, capture(other));
        settle(&outbox).await;

        let held = silent.held.lock().expect("held").clone();
        assert!(!held.is_empty(), "the silent peer held a frame");
        let received = recording.received();
        let acknowledged = received
            .iter()
            .map(|frame| frame.batch_id.to_string())
            .collect::<HashSet<_>>();
        assert!(
            held.iter().all(|id| acknowledged.contains(id)),
            "every held frame is retried under its batch id on the ready Scribe"
        );
        let (mine, others): (Vec<_>, Vec<_>) = retained(received)
            .into_iter()
            .partition(|frame| frame.tenant == tenant);
        assert_bounded_detail(&mine, DETAIL_RESULTS);
        let mut others = others
            .iter()
            .map(|frame| frame.table.as_str())
            .collect::<Vec<_>>();
        others.sort_unstable();
        assert_eq!(
            others,
            ["bifrost.gateway.calls", "bifrost.traces.spans"],
            "the other tenant's capture is written"
        );
    }

    /// Proves in-process refusals and peer status codes classify into the
    /// same retryable and terminal refusals, and an expired peer call, by
    /// either deadline code, retries.
    ///
    /// # Panics
    ///
    /// Panics when a refusal classifies differently.
    #[test]
    fn scribe_refusals_and_peer_codes_classify_alike() {
        let cases = [
            (
                ScribeError::IngestBusy {
                    table: String::new(),
                },
                ScribeRefusal::Saturated,
            ),
            (ScribeError::WalDiskFull, ScribeRefusal::Saturated),
            (ScribeError::IngressClosed, ScribeRefusal::Unavailable),
            (
                ScribeError::Internal {
                    detail: String::new(),
                },
                ScribeRefusal::Unavailable,
            ),
            (ScribeError::InvalidFrame, ScribeRefusal::Rejected),
        ];
        for (error, refusal) in cases {
            assert_eq!(ScribeRefusal::from_scribe(&error), refusal, "{error}");
            let status = vala_bifrost_redux::gate::IngestError::from_scribe(error).into_status();
            assert_eq!(ScribeRefusal::from_code(status.code()), refusal, "{status}");
        }
        for code in [Code::DeadlineExceeded, Code::Cancelled] {
            assert_eq!(ScribeRefusal::from_code(code), ScribeRefusal::Unavailable);
        }
    }
}
