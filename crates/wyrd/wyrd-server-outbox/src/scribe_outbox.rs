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
//! that was not lost, a supplied input's last history frame and a winning
//! lifecycle version included, records its group's activity in one tenant
//! transaction through [`VerifierExecutionQueue::record_group_activity`],
//! before any queued execution is handed off. A failed transaction fails the write, so the
//! outbox retries the identical slice. Activity acknowledged by Scribe but
//! not yet recorded when the process dies is lost with the rest of the
//! outbox.

use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use arrow::array::{Array as _, ArrayRef, AsArray as _, RecordBatch, StringArray};
use arrow::compute::concat_batches;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::ipc::writer::StreamWriter;
use base64::Engine as _;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::cluster::BifrostPeerTls;
use bifrost_oracle::cluster::ClusterRegistry;
use bifrost_oracle::contracts::{
    CanonicalIngress, IngressPayload, Scribe, ScribeError, ScribeIngressFrame, StampedAttribution,
};
use bifrost_oracle::gate::attribution::{CardRegistry, batch_card_uids, native_card_uids};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::audit::projection::stage_audit_event;
use bifrost_oracle::tables::experiments::{
    ArtifactsTable, HardwareTable, MetricsTable, ParametersTable, RunCardsTable, RunsTable,
};
use bifrost_oracle::tables::gateway::CallsTable;
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::storage::{INTAKE_ID, ObjectsTable};
use bifrost_oracle::tables::traces::project_resource_spans;
use bifrost_oracle::tables::{
    ApprovalsTable, AuditLogTable, DeliveriesTable, DestinationTestsTable, DomainTable,
    EvidenceTable, ExecutionEventsTable, ExecutionHistoryTable, ExecutionInputsTable,
    ExecutionOutputsTable, ExecutionsTable, PullRequestReviewsTable, QueryProfilesTable,
    ResultsTable, RumEventsTable, SpansTable, StorageHourlyTable, UsageHourlyTable,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use uuid::Uuid;
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::objects::StagedObject;
use wyrd_runtime::outbox::{LossReason, Outbox, OutboxLimits, OutboxSink, count_lost};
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

use crate::capture::CallCapture;
use crate::diagnostics::DiagnosticWriter;
use crate::records::{
    Checkpoint, QueuedHandoff, ResultPayload, ResultRow, checkpoint_schema, intake_batch_key,
};
use wyrd_server_foundation::metrics::{
    PLATFORM_DIAGNOSTICS_DROPPED_TOTAL, SCRIBE_OUTBOX_STAGE_SECONDS,
};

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
pub const SCRIBE_WRITERS: usize = 4;

/// Lanes each tenant's Scribe writes spread over: [`HASHED_LANES`] shared
/// by key, [`PULL_REQUEST_HISTORY_LANE`], and [`USAGE_DELIVERY_LANE`]; see
/// [`ScribeSink::lane`].
pub const SCRIBE_LANES: usize = HASHED_LANES + 2;

/// Lanes a tenant's keyed writes are hashed over.
const HASHED_LANES: usize = 4;

/// The lane a tenant's writes keyed by `key` are written in, in order, while
/// writes in another lane do not wait for them.
#[must_use]
pub fn keyed_lane(key: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish() % HASHED_LANES as u64
}

/// The lane of every pull request review history row, apart from the
/// hashed lanes, so a slow, refused or retried history write never holds
/// back a Verifier execution's inputs, state or result behind it.
pub const PULL_REQUEST_HISTORY_LANE: u64 = HASHED_LANES as u64;

/// The dedicated lane of `bifrost.system.usage_hourly` deliveries, apart from
/// the hashed lanes, so refused or retrying writes during Scribe memtable
/// pressure never head-of-line block the usage delivery that unblocks
/// retirement of pressure-sealed generations.
const USAGE_DELIVERY_LANE: u64 = HASHED_LANES as u64 + 1;

/// Longest one write waits for its captures' objects before it gives its
/// writer back and is retried, so slow object storage never occupies the
/// process's [`SCRIBE_WRITERS`]. Only that lane's later writes wait with it,
/// and the producer bounds the whole wait.
const OBJECT_SETTLE_WAIT: Duration = Duration::from_millis(100);

/// Default of `scribe.outbox_capacity`: the most writes the process Scribe
/// outbox admits at once, queued, retrying, or in flight.
pub const SCRIBE_CAPACITY: usize = 1 << 20;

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
/// Scribe outbox admits at once, as [`ScribeSink::weight`]. Reserved writes may
/// hold three quarters of it; the remaining 256 MiB holds unreserved writes
/// such as gateway captures, audit decisions and server spans, which bounds
/// the captured content a saturated gateway keeps in memory.
pub const SCRIBE_BYTES: usize = 1 << 30;

/// Longest a peer Scribe may take to acknowledge one frame.
///
/// Matches the other Bifrost peer call budgets. Expiry surfaces as
/// `DeadlineExceeded`, which classifies as [`ScribeRefusal::Unavailable`].
pub const PEER_SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Most frames of one tenant slice awaiting Scribe's acknowledgement at once.
///
/// Each frame waits for its own durable acknowledgement, so submitting them
/// one at a time made a slice's write time the sum of its acknowledgements.
/// Concurrent frames share Scribe's WAL commits instead. The bound keeps one
/// slice's encoded frames, about this many times the frame budget, within
/// the memory a large backlog may take, and leaves Scribe admission room for
/// the other writers' slices.
pub const FRAMES_IN_FLIGHT: usize = 8;

/// Most frame deliveries encoding or awaiting acknowledgement across the
/// process: every writer's [`FRAMES_IN_FLIGHT`]. Held as its own count
/// because an encoding a cancelled write left running outlives that write's
/// share.
pub const SCRIBE_DELIVERIES: usize = SCRIBE_WRITERS * FRAMES_IN_FLIGHT;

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

/// The group source activity one supplied input makes, carried by each of its
/// frames and made only once Scribe acknowledged them all.
///
/// Frames are acknowledged in whichever slices they are written, so each notes
/// itself. A frame Scribe rejects never does, and its input then never makes
/// any activity. Noting one again, as a retried slice does, changes nothing.
#[derive(Debug, Clone)]
pub struct InputActivity {
    /// The activity.
    activity: GroupActivity,
    /// The frame carrying this.
    ordinal: u32,
    /// The input's frames.
    frames: u32,
    /// The frames acknowledged so far, shared by them all.
    acknowledged: Arc<Mutex<BTreeSet<u32>>>,
}

impl InputActivity {
    /// The `activity` of an input stored as `frames` frames, none of them
    /// acknowledged, as its first frame carries it.
    #[must_use]
    pub fn new(activity: &GroupActivity, frames: u32) -> Self {
        Self {
            activity: activity.clone(),
            ordinal: 0,
            frames,
            acknowledged: Arc::default(),
        }
    }

    /// The same activity, as frame `ordinal` carries it.
    #[must_use]
    pub fn frame(&self, ordinal: u32) -> Self {
        Self {
            ordinal,
            ..self.clone()
        }
    }

    /// Note that Scribe acknowledged this frame.
    fn acknowledge(&self) {
        self.acknowledged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.ordinal);
    }

    /// The activity, once every frame was acknowledged.
    fn whole(&self) -> Option<GroupActivity> {
        let acknowledged = self
            .acknowledged
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        (acknowledged == self.frames as usize).then(|| self.activity.clone())
    }
}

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
        /// Producer-owned handoff staged once Scribe acknowledges the row;
        /// `None` for a direct execution.
        queued: Option<QueuedHandoff>,
    },
    /// Some of one direct execution's own records, each with its destination:
    /// the frames of its history ([`ScribeTable::ExecutionHistory`]) and the
    /// one version of its lifecycle ([`ScribeTable::Executions`]).
    ///
    /// Nothing awaits it and it is delivered once, so its rows join their
    /// destinations' shared frames, as an unawaited [`Self::Result`]'s do.
    Direct {
        /// The records.
        rows: Vec<(ScribeTable, StagedRow)>,
        /// The caller, which Scribe stamps on every row.
        attribution: Attribution,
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
    /// ([`ScribeTable::ExecutionEvents`]), one frame of an execution's history
    /// ([`ScribeTable::ExecutionHistory`]), one version of an execution's
    /// lifecycle ([`ScribeTable::Executions`]), one execution admitted for a pull
    /// request review generation ([`ScribeTable::PullRequestReviews`]), one
    /// notification test send ([`ScribeTable::DestinationTests`]), or one
    /// settled delivery attempt ([`ScribeTable::Deliveries`]).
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
        /// The group source activity a frame of a supplied grouped input
        /// makes with the input's other frames, which no row can name itself.
        /// `None` for every other row.
        activity: Option<InputActivity>,
        /// Fired once Scribe acknowledges the acceptance's own frame and any
        /// group activity it makes is recorded, and only then; a refused,
        /// unprojectable, or dropped write drops the sender instead.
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
        /// Deterministic batch identity derived from the tenant and the
        /// publication's revision.
        delivery: Uuid,
        /// The publication's rows, one per hour and origin.
        rows: RecordBatch,
        /// Fired once Scribe acknowledges the frame.
        acked: Mutex<Option<oneshot::Sender<()>>>,
    },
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

/// The one schema every staged storage inventory row shares.
static STORAGE_OBJECT_SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = ObjectsTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// Project one confirmed storage [`wyrd_spec::storage::ObjectFact`] into its
/// staged `bifrost.storage.objects` row.
fn object_row(fact: &wyrd_spec::storage::ObjectFact) -> StagedRow {
    let sha256 = fact.detail.sha256.as_deref().and_then(|digest| {
        base64::engine::general_purpose::STANDARD
            .decode(digest)
            .map(hex::encode)
            .inspect_err(|error| {
                tracing::warn!(%error, path = %fact.storage_path, "an object digest is not base64; it is recorded null");
            })
            .ok()
    });
    let card_uid = fact.card_uid.as_ref().map(ToString::to_string);
    let backend = fact.backend.to_string();
    let recorder = fact.recorder_id.to_string();
    let cells = STORAGE_OBJECT_SCHEMA
        .fields()
        .iter()
        .map(|field| match field.name().as_str() {
            "storage_path" => Cell::text(Some(fact.storage_path.as_str())),
            "upload_id" => Cell::text(fact.detail.upload_id.as_deref()),
            "backend" => Cell::text(Some(backend.as_str())),
            "sha256" => Cell::text(sha256.as_deref()),
            "size_bytes" => Cell::Int(Some(i64::try_from(fact.size_bytes).unwrap_or(i64::MAX))),
            "content_type" => Cell::text(fact.detail.content_type.as_deref()),
            "sse_marker" => Cell::text(fact.detail.sse_marker.as_deref()),
            "origin" => Cell::text(Some(fact.origin.as_str())),
            SUBJECT_CARD_UID => Cell::text(card_uid.as_deref()),
            "relative_path" => Cell::text(fact.relative_path.as_deref()),
            "state" => Cell::text(Some(fact.state.as_str())),
            INTAKE_ID => Cell::text(fact.detail.intake_id.as_deref()),
            "recorded_at" => Cell::Micros(Some(fact.recorded_at.timestamp_micros())),
            "recorder_id" => Cell::text(Some(recorder.as_str())),
            "began_at" => Cell::Micros(Some(fact.began_at.timestamp_micros())),
            _ => Cell::text(None::<&str>),
        })
        .collect();
    StagedRow::new(Arc::clone(&STORAGE_OBJECT_SCHEMA), cells)
        .expect("invariant: every object cell matches the inventory schema it is built from")
}

impl From<StagedObject> for ScribeWrite {
    /// Projects one confirmed effect as its inventory row, stamped with the
    /// writer's attribution and carrying its acknowledgement sender.
    fn from(staged: StagedObject) -> Self {
        Self::Object {
            row: object_row(&staged.fact),
            attribution: staged
                .fact
                .detail
                .attribution
                .unwrap_or_else(Attribution::unresolved),
            acked: Mutex::new(Some(staged.acked)),
        }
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
pub enum Part {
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
    #[must_use]
    pub fn schema(&self) -> &SchemaRef {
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
    pub fn dense(parts: &[Self]) -> Result<RecordBatch, arrow::error::ArrowError> {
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
pub fn project_spans(spans: &ResourceSpans) -> Option<RecordBatch> {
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
            Self::Direct { rows, attribution } => Ok(rows
                .iter()
                .map(|(table, row)| Rows {
                    table: *table,
                    attribution: *attribution,
                    part: Part::Row(row.clone()),
                })
                .collect()),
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
    /// Verifier, and group of a supplied input record, a result's summary row,
    /// a direct execution's lifecycle or a queued one's winning version, or
    /// `None` when the write is no grouped Verifier evidence or names no
    /// owner. A frame of a supplied input records it only once every frame of
    /// that input was acknowledged. A group execution's own selector record is
    /// not new source activity; its result is. Progress, which may never win, and a
    /// lifecycle version without a result are not activity either.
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
            Self::Direct { rows, .. } => rows
                .iter()
                .find(|(table, _)| *table == ScribeTable::Executions)
                .map(|(_, row)| row)?,
            Self::Fenced {
                activity: Some(activity),
                ..
            } => return activity.whole(),
            Self::Fenced {
                table: ScribeTable::Executions,
                row,
                ..
            } if row.text("result_id").is_some() => row,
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
    /// `bifrost.verification.execution_history`, one row per frame of an
    /// execution's private history. No ordinary store creates it.
    ExecutionHistory,
    /// `bifrost.verification.executions`, one row per published lifecycle
    /// version of an execution. No ordinary store creates it.
    Executions,
    /// `bifrost.verification.evidence`, one row per subscriber acceptance of
    /// published deferred evidence.
    Evidence,
    /// `bifrost.verification.approvals`, one row per decided approval
    /// occurrence.
    Approvals,
    /// `bifrost.verification.deliveries`, one row per settled delivery attempt.
    Deliveries,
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
    /// `bifrost.system.usage_hourly`, one row per tenant, acceptance instant,
    /// source, and meter version of a usage delivery.
    UsageHourly,
    /// `bifrost.system.storage_hourly`, one row per tenant, UTC hour, and
    /// object origin of a reconciled storage pass.
    StorageHourly,
    /// `bifrost.github.pull_request_reviews`, one row per execution admitted
    /// for a pull request review generation.
    PullRequestReviews,
    /// `bifrost.system.destination_tests`, one row per notification test send.
    DestinationTests,
}

impl ScribeTable {
    /// Every destination, in a fixed order.
    const ALL: [Self; 25] = [
        Self::AuditLog,
        Self::QueryProfiles,
        Self::Calls,
        Self::Spans,
        Self::Results,
        Self::ExecutionOutputs,
        Self::ExecutionInputs,
        Self::Objects,
        Self::ExecutionEvents,
        Self::ExecutionHistory,
        Self::Executions,
        Self::Evidence,
        Self::Approvals,
        Self::Deliveries,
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
        Self::DestinationTests,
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
            Self::ExecutionHistory => "bifrost.verification.execution_history",
            Self::Executions => "bifrost.verification.executions",
            Self::Evidence => "bifrost.verification.evidence",
            Self::Approvals => "bifrost.verification.approvals",
            Self::Deliveries => "bifrost.verification.deliveries",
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
            Self::DestinationTests => "bifrost.system.destination_tests",
        }
    }

    /// Resolves a fully qualified name to a destination, refusing any other
    /// table.
    #[must_use]
    pub fn from_fqn(fqn: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|table| table.fqn() == fqn)
    }

    /// Whether this destination is a Verifier result table.
    #[must_use]
    pub const fn is_result(self) -> bool {
        matches!(self, Self::Results | Self::ExecutionOutputs)
    }

    /// Whether this destination holds the summaries that announce an
    /// execution's details, so its frames wait for every detail frame.
    const fn is_summary(self) -> bool {
        matches!(self, Self::Results | Self::Executions)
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
            Self::ExecutionHistory => {
                TableRef::new(BifrostNamespace::Verification, ExecutionHistoryTable::NAME)
            }
            Self::Executions => {
                TableRef::new(BifrostNamespace::Verification, ExecutionsTable::NAME)
            }
            Self::Evidence => TableRef::new(BifrostNamespace::Verification, EvidenceTable::NAME),
            Self::Approvals => TableRef::new(BifrostNamespace::Verification, ApprovalsTable::NAME),
            Self::Deliveries => {
                TableRef::new(BifrostNamespace::Verification, DeliveriesTable::NAME)
            }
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
            Self::DestinationTests => {
                TableRef::new(BifrostNamespace::Audit, DestinationTestsTable::NAME)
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
    /// A capture's objects are still being stored; nothing was submitted and
    /// the slice is retried.
    #[error("captured objects are still being stored")]
    Objects,
}

impl ScribeRefusal {
    /// Closed metric label and diagnostic reason of this refusal.
    const fn reason(self) -> &'static str {
        match self {
            Self::Saturated => "saturated",
            Self::Unavailable => "unavailable",
            Self::Rejected => "rejected",
            Self::Scheduling => "scheduling",
            Self::Objects => "objects",
        }
    }

    /// Classifies an in-process Scribe refusal.
    ///
    /// Backpressure and a full WAL are saturation; a closed or failing writer
    /// is unavailable; anything else refuses this frame for good.
    #[must_use]
    pub fn from_scribe(error: &ScribeError) -> Self {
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
    /// Maps a gRPC status code to its retryable/terminal refusal class.
    #[must_use]
    pub fn from_code(code: Code) -> Self {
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
pub enum FramePayload {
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
#[must_use]
pub fn payload_ipc(payload: &IngressPayload) -> Bytes {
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
pub struct ScribeBatch {
    /// Tenant the rows belong to.
    pub tenant: DataTenantId,
    /// Destination table.
    pub table: ScribeTable,
    /// Identity, derived from the slice's idempotency key and the frame's
    /// place in the slice, that Scribe deduplicates resubmissions on.
    pub batch_id: Uuid,
    /// Request the frame is admitted under.
    pub request_id: RequestId,
    /// The rows; every row but an audit decision carries the subject and
    /// actor Scribe stamps on it.
    pub payload: FramePayload,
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
    pub async fn into_frame(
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
pub struct ScribePeers {
    /// Authoritative cluster membership.
    pub cluster: Arc<ClusterRegistry>,
    /// Cluster mTLS identity presented to every peer Scribe.
    pub tls: BifrostPeerTls,
    /// Reusable channel per Scribe node, keyed with the endpoint it dials.
    ///
    /// An entry is replaced when membership names another endpoint for the
    /// node and dropped when the node leaves the roster. The lock is never
    /// held across an await.
    pub channels: Mutex<HashMap<NodeId, (String, Channel)>>,
    /// Deadline of every call on a channel built here;
    /// [`PEER_SUBMIT_TIMEOUT`] outside tests.
    pub timeout: Duration,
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
pub enum ScribeRoute {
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
    #[must_use]
    pub fn select(
        local: Option<&Arc<bifrost_oracle::scribe::ScribeImpl>>,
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
    #[must_use]
    pub const fn in_process(&self) -> bool {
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
pub const TENANT_SPAN_PERMITS: usize = 2_048;

/// Stages the tenant copies of server spans on the process Scribe outbox.
///
/// Telemetry hands each copy over as its span ends, already reduced to the
/// tenant's safe fields; staging returns at once, so a slow or unavailable
/// Scribe never reaches the request. Each staged copy holds one of
/// [`TENANT_SPAN_PERMITS`]; when none is free the copy is dropped and counted
/// lost instead of waiting.
pub struct ServerSpanSink {
    /// The process outbox every Scribe write is staged on.
    outbox: Arc<ScribeOutbox>,
    /// Permits for copies staged and not yet written, consumed, or abandoned.
    permits: Arc<Semaphore>,
    /// This server's platform diagnostic writer, attached once boot has
    /// composed the outbox when self-collection is enabled. Diagnostics that
    /// end before it is attached, or on a server that does not self-collect,
    /// are dropped.
    diagnostics: std::sync::OnceLock<DiagnosticWriter>,
}

impl ServerSpanSink {
    /// Borrow the tenant-span semaphore for test-tier backpressure assertions.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn permits(&self) -> &Arc<Semaphore> {
        &self.permits
    }

    /// Stages copies on `outbox` under a full permit pool.
    #[must_use]
    pub fn new(outbox: Arc<ScribeOutbox>) -> Self {
        Self {
            outbox,
            permits: Arc::new(Semaphore::new(TENANT_SPAN_PERMITS)),
            diagnostics: std::sync::OnceLock::new(),
        }
    }

    /// Start self-collecting through `writer`; a second attach is ignored.
    pub fn attach_diagnostics(&self, writer: DiagnosticWriter) {
        let _ = self.diagnostics.set(writer);
    }

    /// This server's diagnostic writer, once attached.
    #[must_use]
    pub fn diagnostics(&self) -> Option<&DiagnosticWriter> {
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
                PLATFORM_DIAGNOSTICS_DROPPED_TOTAL,
                "reason" => "unattached"
            )
            .increment(1),
        }
    }
}

/// One timed stage of a Scribe outbox write; see
/// [`SCRIBE_OUTBOX_STAGE_SECONDS`].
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
        metrics::histogram!(SCRIBE_OUTBOX_STAGE_SECONDS, "stage" => stage)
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
    #[cfg(any(test, feature = "test-support"))]
    encoding_hold: Option<Arc<EncodingHold>>,
}

/// Test seam that parks each encoding on the blocking pool once it starts.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct EncodingHold {
    /// Encodings started so far, and whether parked encodings may finish.
    /// One mutex guards both because `changed` waits on either.
    state: Mutex<HoldState>,
    /// Wakes parked encodings and waiters on the started count.
    changed: std::sync::Condvar,
}

/// The state [`EncodingHold`] guards.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct HoldState {
    /// Encodings started so far.
    started: usize,
    /// Whether parked encodings may finish.
    released: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl EncodingHold {
    /// Starts an outbox whose writer parks inside every blocking encode until
    /// [`Self::release`] is called.
    ///
    /// # Panics
    /// Panics outside the runtime that drives the writer.
    #[must_use]
    pub fn stalled_outbox(self: &Arc<Self>, scribe: Arc<dyn Scribe>) -> Arc<ScribeOutbox> {
        let mut sink = ScribeSink::new(
            Some(ScribeRoute::Local(scribe, None)),
            bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            None,
        );
        sink.encoding_hold = Some(Arc::clone(self));
        Outbox::new(
            sink,
            1,
            OutboxLimits {
                items: 32,
                ..ScribeSink::DEFAULT_LIMITS
            },
        )
    }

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
    pub fn wait_started(&self, count: usize) {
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
    #[must_use]
    pub fn started(&self) -> usize {
        self.state.lock().expect("hold").started
    }

    /// Lets every parked and later encoding finish.
    ///
    /// # Panics
    ///
    /// Panics when the lock is poisoned.
    pub fn release(&self) {
        self.state.lock().expect("hold").released = true;
        self.changed.notify_all();
    }
}

impl ScribeSink {
    /// The default outbox limits, [`SCRIBE_CAPACITY`] writes and
    /// [`SCRIBE_BYTES`] bytes, for outboxes built without a configuration.
    #[cfg(any(test, feature = "test-support"))]
    pub const DEFAULT_LIMITS: OutboxLimits = OutboxLimits {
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
    pub fn outbox(route: Option<ScribeRoute>, request_bytes: usize) -> Arc<ScribeOutbox> {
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
    pub fn bounded_outbox(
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

    /// Returns the currently available delivery permits on this sink (test helper).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn available_deliveries(&self) -> usize {
        self.deliveries.available_permits()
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
            #[cfg(any(test, feature = "test-support"))]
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
        Self::bounded_local_outbox(scribe, groups, Self::DEFAULT_LIMITS)
    }

    /// Starts an outbox like [`Self::local_outbox`] admitting at most
    /// `limits` writes and bytes.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, because the writer task is
    /// spawned immediately.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn bounded_local_outbox(
        scribe: Arc<dyn Scribe>,
        groups: Option<WyrdPostgres>,
        limits: OutboxLimits,
    ) -> Arc<ScribeOutbox> {
        Self::bounded_outbox(
            Some(ScribeRoute::Local(
                scribe,
                groups.clone().map(CardRegistry::new),
            )),
            bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            limits,
            groups,
            None,
        )
    }

    /// Record the grouped activity of every acknowledged, not lost write of
    /// `items` in one `tenant` transaction, that of an input stored as several
    /// frames with the last of them to be acknowledged.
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
            .inspect(|(_, item)| {
                if let ScribeWrite::Fenced {
                    activity: Some(input),
                    ..
                } = item
                {
                    input.acknowledge();
                }
            })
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

    /// Whether this sink reaches any Scribe, in-process or over the peer plane.
    #[must_use]
    pub const fn reaches_scribe(&self) -> bool {
        self.route.is_some()
    }
}

/// Slice position of the write that contributed one row, and the subject and
/// actor Scribe stamps on it.
pub type Owner = (usize, Attribution);

/// One frame being assembled from consecutive rows of one destination.
pub struct Frame {
    /// Persisted identity of a frame that is one write's own batch, an
    /// execution state revision's batch or a Verifier result's `result_id`,
    /// which replaces the slice's idempotency key and position in its batch
    /// ids; `None` for a frame shared by the slice's writes.
    pub key: Option<Uuid>,
    /// Destination table.
    pub table: ScribeTable,
    /// The rows, all of one schema, shared with every [`Chunk`] cut from
    /// them so no attempt copies a part.
    pub parts: Arc<Vec<Part>>,
    /// Owner of each row, in row order.
    pub owners: Vec<Owner>,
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
    /// result, which nothing awaits, joins the shared frames. Result and
    /// lifecycle summary frames are moved after every detail frame, so a visible
    /// summary's details were acknowledged first. A pull-request execution's
    /// input record is likewise its own frame keyed by its `execution_id`,
    /// so a redelivered webhook restaging a reserved execution resubmits
    /// the batch id its first staging used. Positions of writes that cannot be projected
    /// are added to `lost`.
    pub fn frames(items: &[ScribeWrite], budget: usize, lost: &mut BTreeSet<usize>) -> Vec<Frame> {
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
                    if acked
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
                    .text(bifrost_oracle::tables::storage::INTAKE_ID)
                    .map(intake_batch_key),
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
        frames.sort_by_key(|frame| frame.table.is_summary());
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
    #[must_use]
    pub fn chunks(frame: &Frame, budget: usize) -> Vec<Chunk> {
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
pub struct Chunk {
    /// Destination table.
    pub table: ScribeTable,
    /// Its frame's staged rows and projected batches, shared rather than
    /// copied.
    pub parts: Arc<Vec<Part>>,
    /// The run of `parts` holding the chunk's rows, in row order.
    pub range: Range<usize>,
    /// Owner of each row, in row order.
    pub owners: Vec<Owner>,
}

/// Where a chunk sits in its write: the slice's idempotency key, the index
/// of its frame among the slice's frames, and its index in that frame.
pub type Origin = (Uuid, usize, usize);

/// One submitted stream: how Scribe answered, the stream, and the slice
/// positions of the writes its rows came from.
type Submitted = (Result<(), ScribeRefusal>, ScribeBatch, BTreeSet<usize>);

impl Chunk {
    /// The parts holding the chunk's rows, in row order.
    #[must_use]
    pub fn rows(&self) -> &[Part] {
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
    pub fn encode(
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
#[must_use]
pub fn revision_batch_id(tenant: DataTenantId, key: Uuid) -> Uuid {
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
        #[cfg(any(test, feature = "test-support"))]
        let hold = self.encoding_hold.clone();
        let queued = Instant::now();
        let encoding = tokio::task::spawn_blocking(move || {
            Stage::EncodeQueue.since(queued);
            #[cfg(any(test, feature = "test-support"))]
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
    /// `items` in an acknowledged stream is notified, except one that makes
    /// group activity, which [`Self::write`] notifies once that is recorded.
    /// A Run recording's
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
                            // Notified once its activity is recorded.
                            Some(ScribeWrite::Fenced {
                                activity: Some(_), ..
                            }) => {}
                            Some(item @ ScribeWrite::Fenced { .. })
                                if item.group_activity().is_some() => {}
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
    /// different calls spread, also while a capture waits for its
    /// objects. A Verifier execution's inputs record and its result lane by their `execution_id`, so the inputs, staged first,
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
                queued: Some(queued),
                ..
            } => return queued.lane() % HASHED_LANES as u64,
            ScribeWrite::ExecutionInputs { row, .. } => row.row.text("execution_id"),
            ScribeWrite::Direct { rows, .. } => {
                rows.first().and_then(|(_, row)| row.text("execution_id"))
            }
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
            ScribeWrite::UsageDelivery { .. } => return USAGE_DELIVERY_LANE,
            ScribeWrite::Audit(None)
            | ScribeWrite::QueryProfile(None)
            | ScribeWrite::Status { row: None, .. }
            | ScribeWrite::ServerSpans { .. }
            | ScribeWrite::StorageHourly { .. } => None,
        };
        key.map_or(0, keyed_lane)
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
            ScribeWrite::Result { payload, .. } => {
                payload.rows().iter().map(ResultRow::owned_bytes).sum()
            }
            ScribeWrite::ExecutionInputs { row, .. } => row.owned_bytes(),
            ScribeWrite::Direct { rows, .. } => rows.iter().map(|(_, row)| row.owned_bytes()).sum(),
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
    /// A slice whose captures' objects are still being stored submits nothing
    /// and is retried, so a row never references an object that is not there.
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
    /// not lost is staged on its [`SubmissionOutbox`] and every fenced write
    /// still waiting is notified; a lost row queues nothing.
    /// A failed activity transaction retries the slice before any loss is
    /// counted or reservation consumed.
    ///
    /// # Errors
    ///
    /// Returns the retryable refusal of the first frame Scribe could not take,
    /// or [`ScribeRefusal::Objects`] while a capture's objects are unsettled.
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
        let objects = futures_util::future::join_all(items.iter().filter_map(|item| match item {
            ScribeWrite::Capture(capture) => capture.objects_settled(),
            _ => None,
        }));
        if tokio::time::timeout(OBJECT_SETTLE_WAIT, objects)
            .await
            .is_err()
        {
            return Err(ScribeRefusal::Objects);
        }
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        let mut lost = BTreeSet::new();
        let projecting = Instant::now();
        let frames = Self::frames(items, self.frame_budget, &mut lost);
        Stage::Frames.since(projecting);
        let split = frames.partition_point(|frame| !frame.table.is_summary());
        let (details, summaries) = frames.split_at(split);
        for phase in [(0, details), (split, summaries)] {
            self.submit(route, tenant, (slice, items), phase, attempt, &mut lost)
                .await?;
        }
        self.schedule_groups(tenant, items, &lost).await?;
        count_lost::<Self>(lost.len(), LossReason::Rejected);
        for (index, item) in items.iter().enumerate() {
            if let ScribeWrite::ExecutionInputs {
                queued: Some(queued),
                ..
            } = item
                && !lost.contains(&index)
            {
                queued.acknowledge(tenant);
            }
            if let ScribeWrite::Fenced { acked, .. } = item
                && !lost.contains(&index)
            {
                Self::notify(acked);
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
pub fn stage_cancelled(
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
mod unit_tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use arrow::array::LargeBinaryArray;
    use arrow::datatypes::DataType;
    use arrow::ipc::reader::StreamReader;
    use async_trait::async_trait;
    use bifrost_oracle::catalog::{TableRef, TableUid};
    use bifrost_oracle::contracts::{FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
    use bifrost_oracle::tables::builtin_table;
    use bifrost_oracle::tables::staged::{Cell, StagedRow};
    use wyrd_runtime::outbox::{OutboxLimits, OutboxSink as _};
    use wyrd_server_foundation::ServerTarget;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId, PrincipalKindTag};
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{AuditEvent, AuditOutcome, NodeId};
    use wyrd_telemetry::{TenantSpanRoute, TenantSpanSink as _};
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    use super::{
        EncodingHold, FRAMES_IN_FLIGHT, Part, SCRIBE_DELIVERIES, SCRIBE_WRITERS, ScribeOutbox,
        ScribeRoute, ScribeSink, ScribeTable, ScribeWrite, ServerSpanSink, concat_batches,
        payload_ipc,
    };
    use crate::diagnostics::DiagnosticWriter;

    /// Scribe that answers scripted failures, then acknowledges and records.
    #[derive(Default)]
    struct ScriptedScribe {
        failures: Mutex<Vec<ScribeError>>,
        received_tables: Mutex<Vec<(DataTenantId, String, usize)>>,
        attempts: AtomicUsize,
    }

    impl ScriptedScribe {
        /// A recorder that answers `failures` in order before it accepts frames.
        fn with_failures(failures: Vec<ScribeError>) -> Self {
            Self {
                failures: Mutex::new(failures),
                received_tables: Mutex::new(Vec::new()),
                attempts: AtomicUsize::new(0),
            }
        }

        /// The tenant, table and row count of every acknowledged frame.
        ///
        /// # Panics
        /// Panics when the record lock is poisoned.
        fn received(&self) -> Vec<(DataTenantId, String, usize)> {
            self.received_tables.lock().expect("lock").clone()
        }
    }

    #[async_trait]
    impl Scribe for ScriptedScribe {
        fn is_ready(&self) -> bool {
            true
        }

        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let next_err = {
                let mut guard = self.failures.lock().expect("lock");
                if guard.is_empty() {
                    None
                } else {
                    Some(guard.remove(0))
                }
            };
            if let Some(err) = next_err {
                return Err(err);
            }
            let ipc = payload_ipc(&frame.payload);
            let rows: usize = StreamReader::try_new(std::io::Cursor::new(ipc), None)
                .expect("ipc opens")
                .map(|b| b.expect("batch").num_rows())
                .sum();
            self.received_tables.lock().expect("lock").push((
                frame.authenticated_tenant,
                frame.table.fqn(),
                rows,
            ));
            Ok(FrameAdmission {
                batch_id: frame.batch_id,
                rows_accepted: u64::try_from(rows).unwrap_or(u64::MAX),
                receipt_micros: 0,
                first_commit: true,
            })
        }

        async fn resolve_write_table(
            &self,
            _tenant: DataTenantId,
            _table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            Err(ScribeError::Internal {
                detail: "test mock".to_owned(),
            })
        }
    }

    /// One allowed decision named `operation`.
    fn decision(operation: &str) -> AuditEvent {
        let principal = PrincipalId::new(uuid::Uuid::now_v7());
        AuditEvent {
            request_id: RequestId::now_v7(),
            trace_id: None,
            operation: operation.to_owned(),
            resource: "card/a".to_owned(),
            card_ref: None,
            sub_principal_id: principal,
            sub_principal_kind: PrincipalKindTag::Service,
            act_principal_id: principal,
            credential_id: None,
            permission: "cards:read".to_owned(),
            outcome: AuditOutcome::Allowed,
            detail: None,
        }
    }

    /// One single-span resource routed as `tenant`'s copy.
    fn span_copy(tenant: DataTenantId) -> (TenantSpanRoute, ResourceSpans) {
        let principal = PrincipalId::new(uuid::Uuid::now_v7());
        let route = TenantSpanRoute {
            tenant,
            attribution: Attribution::new(principal, principal),
        };
        let span = ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    name: "op".to_owned(),
                    start_time_unix_nano: 1_000,
                    end_time_unix_nano: 2_000,
                    ..Span::default()
                }],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        };
        (route, span)
    }

    /// Wait until `outbox` holds no pending write.
    ///
    /// # Panics
    /// Panics when the outbox does not settle in time.
    async fn settle(outbox: &ScribeOutbox) {
        let remaining = outbox
            .settle(Instant::now() + Duration::from_secs(10))
            .await;
        assert_eq!(remaining, 0, "outbox must drain");
    }

    #[tokio::test]
    async fn outbox_stages_retries_transient_refusal_consumes_terminal_and_shuts_down() {
        let scribe = Arc::new(ScriptedScribe::with_failures(vec![
            ScribeError::WalDiskFull,
        ]));
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as Arc<dyn Scribe>, None);
        let tenant = DataTenantId::new_v7();
        outbox.stage(tenant, decision("cards.get"));
        settle(&outbox).await;
        assert_eq!(scribe.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            scribe.received(),
            vec![(tenant, "bifrost.system.audit_log".to_owned(), 1)]
        );

        let rejecting = Arc::new(ScriptedScribe::with_failures(vec![
            ScribeError::InvalidFrame,
        ]));
        let outbox2 = ScribeSink::local_outbox(Arc::clone(&rejecting) as Arc<dyn Scribe>, None);
        outbox2.stage(tenant, decision("cards.bad"));
        settle(&outbox2).await;
        assert_eq!(rejecting.attempts.load(Ordering::SeqCst), 1);
        assert!(rejecting.received().is_empty());

        outbox
            .shutdown(Instant::now() + Duration::from_secs(5))
            .await;
        outbox2
            .shutdown(Instant::now() + Duration::from_secs(5))
            .await;
    }

    #[tokio::test]
    async fn diagnostics_are_bounded_independently_of_tenant_spans() {
        /// Scribe that refuses every frame.
        struct OutageScribe;
        #[async_trait]
        impl Scribe for OutageScribe {
            fn is_ready(&self) -> bool {
                true
            }
            async fn ingest_frame(
                &self,
                _frame: ScribeIngressFrame,
            ) -> Result<FrameAdmission, ScribeError> {
                Err(ScribeError::IngressClosed)
            }
            async fn resolve_write_table(
                &self,
                _tenant: DataTenantId,
                _table: &TableRef,
            ) -> Result<TableUid, ScribeError> {
                Err(ScribeError::IngressClosed)
            }
        }

        let writer =
            || DiagnosticWriter::new(NodeId::new(uuid::Uuid::now_v7()), ServerTarget::Combined);
        let diagnostic = |padding: usize| {
            let (_, mut copy) = span_copy(DataTenantId::SYSTEM_OWNER);
            copy.scope_spans[0].spans[0].name = "x".repeat(padding.max(1));
            copy
        };
        let outbox = ScribeSink::local_outbox(Arc::new(OutageScribe), None);
        let spans = ServerSpanSink::new(Arc::clone(&outbox));
        spans.attach_diagnostics(writer());
        for _ in 0..2_048 + 16 {
            spans.stage_diagnostic(diagnostic(1));
        }
        spans.stage_diagnostic(diagnostic(wyrd_spec::platform_telemetry::RECORD_BYTES));
        assert_eq!(outbox.pending(), 2_048, "the diagnostic cap holds");
        assert_eq!(
            spans.diagnostics().map(DiagnosticWriter::health),
            Some((2_048, 17)),
            "shed and oversize diagnostics are counted"
        );
        let (route, copy) = span_copy(DataTenantId::new_v7());
        spans.stage(route, copy);
        assert_eq!(outbox.pending(), 2_049, "tenant copies keep their own pool");
        outbox.shutdown(Instant::now()).await;

        let scribe = Arc::new(crate::recording::RecordingScribe::default());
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
        assert!(scribe.received().is_empty());
        spans.attach_diagnostics(writer());
        spans.stage_diagnostic(diagnostic(1));
        settle(&outbox).await;
        let received = scribe.received();
        assert_eq!(received.len(), 1, "one diagnostic is one frame");
        let frame = &received[0];
        assert_eq!(frame.tenant, DataTenantId::SYSTEM_OWNER);
        assert_eq!(frame.table, "bifrost.traces.spans");
        assert_eq!(frame.rows, 1);
        assert_eq!(
            frame.pairs,
            [wyrd_spec::auth::Attribution::unresolved()],
            "a diagnostic names no principal"
        );
        outbox
            .shutdown(Instant::now() + Duration::from_secs(5))
            .await;
    }

    /// One row of verification table `name` naming `execution`, every other
    /// column its default.
    ///
    /// # Panics
    /// Panics when no such table is declared or a column has another type.
    fn execution_row(name: &str, execution: &str) -> StagedRow {
        let table = builtin_table("verification", name).expect("a declared table");
        let schema = Arc::new(arrow::datatypes::Schema::new((table.arrow_fields)()));
        let cells = schema.fields().iter().map(|field| match field.data_type() {
            _ if field.name() == "execution_id" => Cell::text(Some(execution)),
            DataType::Utf8 => Cell::text(Some("")),
            DataType::Int64 => Cell::Int(Some(0)),
            DataType::Timestamp(..) => Cell::Micros(Some(0)),
            DataType::LargeBinary => {
                Cell::Nested(Arc::new(LargeBinaryArray::from_vec(vec![b"part"])))
            }
            other => panic!("{name}.{} is {other}", field.name()),
        });
        StagedRow::new(Arc::clone(&schema), cells.collect()).expect("the row fits")
    }

    /// The two writes of a direct execution: its input frame, then two
    /// outcome frames with the lifecycle selecting them.
    fn direct_pair() -> [ScribeWrite; 2] {
        let execution = uuid::Uuid::now_v7().to_string();
        let row = |table, name| (table, execution_row(name, &execution));
        let frame = || row(ScribeTable::ExecutionHistory, "execution_history");
        let ended = row(ScribeTable::Executions, "executions");
        [vec![frame()], vec![ended, frame(), frame()]].map(|rows| ScribeWrite::Direct {
            rows,
            attribution: Attribution::unresolved(),
        })
    }

    /// A direct execution's pair fills the reservation taken before it ran.
    /// Its lifecycle is delivered only once every history frame was
    /// acknowledged, through a retried refusal, and each write and its slot
    /// is then released. A refusal no retry can cure is counted lost, reaches
    /// no caller, and releases the slots too, as does a caller that gives up
    /// before recording anything.
    ///
    /// # Panics
    /// Panics when the lifecycle is delivered first, a row is stored twice, a
    /// loss is uncounted, or a slot stays held.
    #[tokio::test(flavor = "current_thread")]
    async fn a_direct_pair_spends_its_reservation_and_is_counted_when_lost() {
        /// The table the input and outcome rows are delivered to.
        const HISTORY: &str = "bifrost.verification.execution_history";
        /// The table the lifecycle summary is delivered to.
        const EXECUTIONS: &str = "bifrost.verification.executions";
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let metrics = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let lost = || -> u64 {
            let rendered = metrics.render();
            let losses = rendered.lines().filter(|line| {
                line.starts_with("outbox_events_lost_total") && line.contains("rejected")
            });
            losses
                .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
                .sum()
        };
        let tenant = DataTenantId::new_v7();
        // Reservations may hold three of these four items.
        let limits = OutboxLimits {
            items: 4,
            ..ScribeSink::DEFAULT_LIMITS
        };
        let open = |scribe: &Arc<ScriptedScribe>| {
            ScribeSink::bounded_local_outbox(Arc::clone(scribe) as Arc<dyn Scribe>, None, limits)
        };

        let scribe = Arc::new(ScriptedScribe::with_failures(vec![
            ScribeError::WalDiskFull,
        ]));
        let outbox = open(&scribe);
        drop(outbox.reserve(2).expect("the abandoned call is admitted"));
        let reservation = outbox.reserve(2).expect("its slots came back");
        for write in direct_pair() {
            reservation.stage(tenant, write);
        }
        drop(reservation);
        settle(&outbox).await;
        let received = scribe.received();
        let (ended, frames) = received.split_last().expect("rows are delivered");
        assert_eq!(*ended, (tenant, EXECUTIONS.to_owned(), 1));
        assert!(frames.iter().all(|(_, table, _)| table == HISTORY));
        assert_eq!(frames.iter().map(|(_, _, rows)| rows).sum::<usize>(), 3);
        assert_eq!(lost(), 0, "nothing is lost");
        outbox.reserve(3).expect("written work releases its slots");

        let rejecting = Arc::new(ScriptedScribe::with_failures(vec![
            ScribeError::InvalidFrame,
            ScribeError::InvalidFrame,
            ScribeError::InvalidFrame,
            ScribeError::InvalidFrame,
        ]));
        let outbox = open(&rejecting);
        let reservation = outbox.reserve(2).expect("the call is admitted");
        for write in direct_pair() {
            reservation.stage(tenant, write);
        }
        drop(reservation);
        settle(&outbox).await;
        assert_eq!(rejecting.received(), []);
        assert_eq!(lost(), 2, "both writes are counted");
        outbox.reserve(3).expect("lost work releases its slots");
    }

    #[tokio::test]
    async fn cancelled_encoding_retains_delivery_capacity() {
        let hold = Arc::new(EncodingHold::default());
        let mut sink = ScribeSink::new(
            Some(ScribeRoute::Local(
                Arc::new(ScriptedScribe::default()),
                None,
            )),
            64 * 1024,
            None,
        );
        sink.encoding_hold = Some(Arc::clone(&hold));
        let tenant = DataTenantId::new_v7();
        let slice = uuid::Uuid::now_v7();
        let items: Vec<ScribeWrite> = (0..(FRAMES_IN_FLIGHT * 4))
            .map(|i| {
                let mut ev = decision("cards.read");
                ev.resource = format!("card/{i}/{}", "x".repeat(4_096));
                ScribeWrite::from(ev)
            })
            .collect();
        for attempt in 1..=SCRIBE_WRITERS {
            let mut write = std::pin::pin!(sink.write(tenant, slice, &items));
            assert!(futures_util::FutureExt::now_or_never(write.as_mut()).is_none());
            hold.wait_started(attempt * FRAMES_IN_FLIGHT);
        }
        assert_eq!(hold.started(), SCRIBE_DELIVERIES);
        assert_eq!(sink.deliveries.available_permits(), 0);
        let mut retry = std::pin::pin!(sink.write(tenant, slice, &items));
        assert!(futures_util::FutureExt::now_or_never(retry.as_mut()).is_none());
        assert_eq!(hold.started(), SCRIBE_DELIVERIES);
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
        assert_eq!(sink.deliveries.available_permits(), SCRIBE_DELIVERIES);
    }

    #[test]
    fn borrowed_chunk_projection_matches_dense_frame() {
        let slice = vec![
            ScribeWrite::from(decision("cards.read")),
            ScribeWrite::from(decision("cards.write \u{e9}")),
            ScribeWrite::from(decision("cards.delete")),
        ];
        let mut lost = BTreeSet::new();
        let frames = ScribeSink::frames(&slice, usize::MAX, &mut lost);
        assert!(lost.is_empty());
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        let whole = Part::dense(&frame.parts).expect("frame projects");
        let chunks = ScribeSink::chunks(frame, 1);
        assert_eq!(chunks.len(), frame.parts.len());
        let cut = chunks
            .iter()
            .map(|chunk| Part::dense(chunk.rows()).expect("chunk projects"))
            .collect::<Vec<_>>();
        assert_eq!(
            concat_batches(whole.schema_ref(), &cut).expect("chunks concatenate"),
            whole
        );
    }
}
