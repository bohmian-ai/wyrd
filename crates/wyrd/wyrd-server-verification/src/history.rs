//! The IO of incremental execution histories: frames stored and read as
//! `bifrost.verification.execution_history` rows, and the queue row whose
//! pointer selects one history.
//!
//! Vala frames, digests, selects and validates every history; nothing here
//! judges one. Each frame is one row, staged on the process Scribe outbox as
//! its own batch under an identity its content derives, so a retry, in this
//! process or another, is absorbed. The rows are read by a principal granted
//! that table alone. A pointer moves only through [`ProgressLease`], in a
//! tenant transaction fenced by the claim's lease token.

use std::borrow::Cow;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Instant;

use arrow::array::{LargeBinaryArray, RecordBatch};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;
use bifrost_oracle::oracle::ORACLE_WIRE_BATCH_BYTES;
use bifrost_oracle::oracle::verification::FrameRows;
use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::verification::{DATA, ExecutionHistoryTable};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
#[cfg(any(test, feature = "test-support"))]
use vala_verify::read_history;
use vala_verify::{
    Append, HistoryFrames, HistoryLease, HistoryQueue, HistoryRecording, Observed,
    SelectedProgress, Selection, StateError, VerificationQueue,
};
#[cfg(any(test, feature = "test-support"))]
use vala_verify_history::History;
use vala_verify_history::{
    Admission as InputAdmission, Candidate, CandidateError, Disposition, Fact, Facts, Frame,
    Header, HeldFrame, HistoryKey, Lifecycle, Pointer, Source, Terminal, Won,
};
use wyrd_runtime::outbox::Reservation;
use wyrd_runtime::resources::{ByteCharge, ByteLedger, LedgerRefusal};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_server_outbox::{InputActivity, ScribeSink, ScribeTable, ScribeWrite};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId, Sha256Hex};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_spec::verification::state::TerminalSelection;
use wyrd_sql::queries::verifier_executions::{
    AcknowledgedInput, Admission, ClaimedExecution, ClaimedProgress, ExecutionLease, GroupActivity,
    ProgressAdvance, ProgressPointer, SubmittedInput,
};

use crate::control::service::{CAPACITY_WAIT, ScribeRecording, staging_full};
use crate::domain_state::VerificationState;
use crate::drift::ObservationWindow;
use crate::group_commit::{CommitError, GroupCommit};
use crate::hosted::blocks::as_admitted_operation;
use crate::submissions::{Queued, SubmissionQueue, SubmissionSink};

/// The table every frame is a row of.
pub(crate) const HISTORY_TABLE: &str = "execution_history";

/// The one schema every staged frame shares: the table's fields, then the
/// workload, subject and run columns Scribe attributes rows by.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = ExecutionHistoryTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// Who one execution's frames are stored for, fixed when it is admitted and
/// the same for every worker that continues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameOwner {
    /// The Card whose `executions:read` covers the rows. Scribe stamps its
    /// registered identity on each, and Oracle hides a row without one, so a
    /// frame stored without its parent could never be resumed from.
    pub parent: CardUid,
    /// The principals the execution was accepted under.
    pub attribution: Attribution,
    /// The group activity a supplied input makes once Scribe holds all of it;
    /// `None` when it belongs to no owned group, and for all progress, which
    /// may never win.
    pub activity: Option<GroupActivity>,
}

impl FrameOwner {
    /// Who revision zero, holding `input`, is stored for. A group's own
    /// selection is not new source activity; its result is.
    pub(crate) fn of_input(
        parent: CardUid,
        attribution: Attribution,
        input: &InputAdmission,
    ) -> Self {
        let identity = &input.identity;
        let activity = (|| {
            if matches!(input.source, Some(Source::Group(_))) {
                return None;
            }
            Some(GroupActivity {
                owner_card_uid: identity.owner_card_uid.clone()?,
                card_uid: parent.clone(),
                verifier_card_uid: identity.verifier.uid.clone()?,
                group_id: identity.group_id.clone()?,
            })
        })();
        Self {
            parent,
            attribution,
            activity,
        }
    }
}

/// Every staged frame's identity with the receiver its acknowledgement fires,
/// which closes instead when the frame is lost for good.
type Staged = Vec<(Uuid, oneshot::Receiver<()>)>;

/// Stage each of `frames` for `owner` as its own batch, the first on `first`
/// and the others on `rest`; nothing is staged unless every frame encodes.
///
/// # Errors
/// Returns [`ArrowError`] when a frame does not fit the table.
fn stage<'f>(
    first: &Reservation<ScribeSink>,
    rest: &Reservation<ScribeSink>,
    owner: &FrameOwner,
    frames: impl Iterator<Item = Frame<'f>>,
) -> Result<Staged, ArrowError> {
    let mut input = None;
    let writes = frames
        .map(|frame| {
            let tenant = frame.header.key.tenant;
            Ok((
                tenant,
                frame.id(),
                batch(&frame),
                row(kind(&frame), &frame, &owner.parent)?,
                // One activity per input, made by all of its frames.
                owner
                    .activity
                    .as_ref()
                    .filter(|_| frame.header.parent.is_none())
                    .map(|activity| {
                        input
                            .get_or_insert_with(|| InputActivity::new(activity, frame.frames))
                            .frame(frame.ordinal)
                    }),
            ))
        })
        .collect::<Result<Vec<_>, ArrowError>>()?;
    let slots = std::iter::once(first).chain(std::iter::repeat(rest));
    Ok(writes
        .into_iter()
        .zip(slots)
        .map(|((tenant, frame, batch, row, activity), slot)| {
            let (sender, durable) = oneshot::channel();
            slot.stage(
                tenant,
                ScribeWrite::Fenced {
                    table: ScribeTable::ExecutionHistory,
                    batch,
                    row,
                    attribution: owner.attribution,
                    activity,
                    acked: Mutex::new(Some(sender)),
                },
            );
            (frame, durable)
        })
        .collect())
}

/// The batch identity `frame` is stored under: its own identity and its
/// admission instant. A keyed submission retried before anything was
/// admitted offers the same input under a later instant, which is a
/// different row and so must not meet the first one's fence.
pub(crate) fn batch(frame: &Frame<'_>) -> Uuid {
    let digest = Sha256::new()
        .chain_update(frame.id().as_bytes())
        .chain_update(
            frame
                .header
                .key
                .admission_at
                .timestamp_micros()
                .to_be_bytes(),
        )
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// The kind of the history record `frame` is a part of.
const fn kind(frame: &Frame<'_>) -> &'static str {
    match frame.header.parent {
        None => "input",
        Some(_) => "progress",
    }
}

/// `frame` as the stored row of a record of `kind`, readable through
/// `subject`.
///
/// # Errors
/// Returns [`ArrowError`] when a value does not fit its column.
pub(crate) fn row(
    kind: &str,
    frame: &Frame<'_>,
    subject: &CardUid,
) -> Result<StagedRow, ArrowError> {
    let Header {
        key,
        format,
        pointer,
        parent,
        facts,
    } = &frame.header;
    let int = |value: u32| Cell::Int(Some(i64::from(value)));
    let cells = SCHEMA
        .fields()
        .iter()
        .map(|field| match field.name().as_str() {
            "execution_id" => Cell::text(Some(key.execution.to_string())),
            "admission_at" => Cell::Micros(Some(key.admission_at.timestamp_micros())),
            "kind" => Cell::text(Some(kind)),
            "format" => int(*format),
            "sequence" => Cell::Int(Some(pointer.revision)),
            "digest" => Cell::text(Some(pointer.digest.to_string())),
            "predecessor_digest" => Cell::text(parent.map(|parent| parent.predecessor.to_string())),
            "input_digest" => Cell::text(parent.map(|parent| parent.input.to_string())),
            "facts" => int(*facts),
            "ordinal" => int(frame.ordinal),
            "frames" => int(frame.frames),
            DATA => Cell::Nested(Arc::new(LargeBinaryArray::from_vec(vec![&*frame.bytes]))),
            SUBJECT_CARD_UID => Cell::text(Some(subject.as_str())),
            // Shared dimensions, which Scribe stamps, and the workload and run.
            _ => Cell::text(None::<&str>),
        })
        .collect();
    StagedRow::new(Arc::clone(&SCHEMA), cells)
}

/// One completed direct execution as its records: its input, then its
/// outcome and the one version of its lifecycle that selects it.
///
/// The three name one execution, admission instant, input digest and result.
/// They are not fenced: the outbox delivers a direct execution once.
pub struct DirectHistory {
    /// The admitted input.
    input: Candidate,
    /// The outcome, following that input.
    outcome: Candidate,
    /// The published lifecycle, naming the outcome.
    lifecycle: Lifecycle,
}

impl DirectHistory {
    /// The records of `key`, which `admission` started and `selected` ended,
    /// charged to `ledger`.
    ///
    /// # Errors
    /// Returns [`CandidateError`] when either does not encode or fit a
    /// history.
    pub fn new(
        key: HistoryKey,
        admission: &InputAdmission,
        selected: &TerminalSelection,
        ledger: &ByteLedger,
    ) -> Result<Self, CandidateError> {
        let input = Candidate::input(key, admission, ledger)?;
        let mut facts = Facts::new(ledger);
        facts.capture_if(&Fact::Selected(Cow::Borrowed(selected)), |_, _| true);
        let outcome = input.chain().next(facts)?;
        let lifecycle = Lifecycle {
            execution: key.execution,
            version: 1,
            status: VerificationExecutionStatus::Completed,
            input: Some(input.pointer().digest),
            terminal: Some(Terminal {
                selected: Some(outcome.pointer()),
                disposition: Disposition::Won(Won {
                    result_id: selected.result_id,
                    verdict: selected.outcome.verdict,
                    started_at: selected.started_at,
                    ended_at: selected.ended_at,
                }),
            }),
        };
        Ok(Self {
            input,
            outcome,
            lifecycle,
        })
    }

    /// The published lifecycle.
    pub const fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    /// The input's rows and the outcome's, each readable through `subject`.
    ///
    /// # Errors
    /// Returns [`ArrowError`] when a frame does not fit the table.
    pub fn rows(
        &self,
        subject: &CardUid,
    ) -> Result<[Vec<(ScribeTable, StagedRow)>; 2], ArrowError> {
        let rows = |revision: &Candidate| {
            revision
                .frames()
                .map(|frame| {
                    Ok((
                        ScribeTable::ExecutionHistory,
                        row(kind(&frame), &frame, subject)?,
                    ))
                })
                .collect::<Result<_, ArrowError>>()
        };
        Ok([rows(&self.input)?, rows(&self.outcome)?])
    }
}

impl HistoryRecording for ScribeRecording {
    type Frames = ScribeFrames;
    type Owner = FrameOwner;
    type Lease = ProgressLease;

    /// The process memory ledger.
    fn ledger(&self) -> &ByteLedger {
        self.workloads.memory()
    }

    /// Stage every frame at once, or none.
    ///
    /// The submission holds one slot; an input of several frames reserves the
    /// rest here.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when the outbox lacks
    /// them, and an internal error when a frame does not fit the table.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    fn stage_history(
        &self,
        reservation: Reservation<ScribeSink>,
        owner: &FrameOwner,
        input: Candidate,
        mut acknowledged: impl FnMut(Uuid) + Send + 'static,
    ) -> Result<(), WyrdError> {
        let extra = self
            .outbox
            .reserve(input.frames().skip(1).count())
            .map_err(staging_full)?;
        let staged = stage(&reservation, &extra, owner, input.frames()).map_err(|error| {
            WyrdError::internal(format!("the execution input cannot be encoded: {error}"))
        })?;
        drop(input);
        tokio::spawn(async move {
            for (frame, durable) in staged {
                if durable.await.is_err() {
                    return;
                }
                acknowledged(frame);
            }
        });
        Ok(())
    }

    /// Stage every frame at once and wait for Scribe to acknowledge each.
    ///
    /// The outbox itself retries a write whose reply was lost, under the
    /// same batch identity, and drops an acknowledgement only for a frame it
    /// will never deliver. So the one uncertain answer is that a bounded wait
    /// found no room for the frames beyond the first; nothing is staged then.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    async fn append(
        &self,
        reservation: &Reservation<ScribeSink>,
        owner: &FrameOwner,
        candidate: &Candidate,
    ) -> Append {
        let deadline = Instant::now() + CAPACITY_WAIT;
        let extra = candidate.frames().skip(1).count();
        let Ok(extra) = self.outbox.reserve_until(extra, deadline).await else {
            return Append::Acknowledged(Vec::new());
        };
        let staged = match stage(reservation, &extra, owner, candidate.frames()) {
            Ok(staged) => staged,
            Err(error) => {
                let execution_id = candidate.chain().key().execution;
                tracing::error!(%execution_id, %error, "recorded progress cannot be encoded");
                return Append::Refused;
            }
        };
        let mut acknowledged = Vec::with_capacity(staged.len());
        for (frame, durable) in staged {
            if durable.await.is_err() {
                return Append::Refused;
            }
            acknowledged.push(frame);
        }
        Append::Acknowledged(acknowledged)
    }
}

impl HistoryQueue for SubmissionQueue {
    /// Stage `queued` on its reserved slot, carrying the input its row is
    /// inserted with as the selected revision.
    fn activate(
        reservation: Reservation<SubmissionSink>,
        key: HistoryKey,
        input: Pointer,
        mut queued: Queued,
    ) {
        let input = AcknowledgedInput {
            digest: *input.digest.as_bytes(),
            admission_at: key.admission_at,
        };
        match &mut queued.admission {
            Admission::Submitted(submission) => {
                submission.input = Some(SubmittedInput::Acknowledged(input));
            }
            Admission::Scheduled(admission) => admission.job.input = Some(input),
            Admission::PullRequest(admission) => admission.input = Some(input),
            Admission::Grouped(admission) => admission.input = Some(input),
        }
        <Self as VerificationQueue>::admit(reservation, key.tenant, queued);
    }
}

/// The read of [`ScribeFrames`], which sends each frame it decodes.
type Read = Pin<Box<dyn Future<Output = Result<(), StateError>> + Send>>;

/// One read of stored history frames, holding a bounded window of
/// them however many are stored.
///
/// Everything it buffers is charged before it is allocated: its window of the
/// stream and one decoded frame waiting to be taken. Dropping it, at any
/// point, drops the stream and those buffers before their charges. A frame it
/// returned carries its own charge and outlives it.
pub struct ScribeFrames {
    /// The rest of the read, until it ends.
    read: Option<Read>,
    /// The next frame. The read waits while one is here.
    decoded: mpsc::Receiver<HeldFrame>,
}

/// How many times the length of an encoded batch the stream may allocate for
/// it: the buffer Oracle encoded it into, which doubles as it grows, the copy
/// it is decoded from, and one more of every column Arrow has to realign.
const WINDOW_COPIES: u64 = 4;

/// What a read is charged for the stream itself before it starts: one batch
/// as large as Oracle encodes several rows, which any stored frame fits.
const WINDOW_BYTES: u64 = WINDOW_COPIES * ORACLE_WIRE_BATCH_BYTES as u64;

/// The charge of one read's window of its stream, which only grows.
pub(crate) struct Window(ByteCharge);

impl Window {
    /// Charge `ledger` for a stream not yet opened.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when it does not fit.
    pub(crate) fn open(ledger: &ByteLedger) -> Result<Self, StateError> {
        ledger.try_charge(WINDOW_BYTES).map(Self).map_err(refused)
    }

    /// Charge for a batch of `encoded` bytes before it is decoded.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when it does not fit.
    pub(crate) fn admit(&mut self, encoded: usize) -> Result<(), StateError> {
        let needed = WINDOW_COPIES.saturating_mul(encoded as u64);
        let more = needed.saturating_sub(self.0.bytes());
        self.0.try_grow(more).map_err(refused)
    }
}

impl ScribeFrames {
    /// Read the frames of `key` through revision `newest` with `query`, in
    /// one statement on the execution's own admission instant, charging
    /// every buffer to `ledger`.
    pub(crate) fn new(
        query: AuthorizedQueryRunner,
        key: HistoryKey,
        newest: i64,
        ledger: &ByteLedger,
    ) -> Self {
        Self::of(query, request(key, newest), &[key], ledger)
    }

    /// Read only the revision each of `selected` names with `query`, in one
    /// statement on their admission instants, charging every buffer to
    /// `ledger`.
    pub(crate) fn ends(
        query: AuthorizedQueryRunner,
        selected: &[(HistoryKey, Pointer)],
        ledger: &ByteLedger,
    ) -> Self {
        let keys: Vec<_> = selected.iter().map(|&(key, _)| key).collect();
        Self::of(query, ends(selected), &keys, ledger)
    }

    /// Read the frames of `keys` that `statement` returns.
    fn of(
        query: AuthorizedQueryRunner,
        statement: BifrostQueryRequest,
        keys: &[HistoryKey],
        ledger: &ByteLedger,
    ) -> Self {
        let (frames, decoded) = mpsc::channel(1);
        let keys: HashMap<_, _> = keys.iter().map(|key| (key.execution, *key)).collect();
        let ledger = ledger.clone();
        let read = async move {
            // Declared before the query, so its buffers are gone first.
            let mut window = Window::open(&ledger)?;
            let refusal = OnceLock::new();
            let refuse = |error: StateError| {
                let public = WyrdError::internal(error.to_string());
                let _ = refusal.set(error);
                public
            };
            let read = query.run_paced(
                statement,
                |encoded| window.admit(encoded).map_err(refuse),
                |batch| {
                    let (keys, frames, ledger, refuse) = (&keys, &frames, &ledger, &refuse);
                    async move { send(keys, &batch, ledger, frames).await.map_err(refuse) }
                },
            );
            let read = read.await;
            match (refusal.into_inner(), read) {
                (Some(refused), _) => Err(refused),
                (None, Ok(_)) => Ok(()),
                // A tenant that never recorded a history holds no frame.
                (None, Err(error)) if error.code() == TABLE_NOT_FOUND => Ok(()),
                (None, Err(error)) => Err(StateError::Unavailable(error.to_string())),
            }
        };
        Self {
            read: Some(Box::pin(read)),
            decoded,
        }
    }

    /// This read as new Verification work of `tenant`, which process
    /// pressure admits when it starts or refuses with [`StateError::Busy`].
    pub(crate) fn admitted(mut self, state: &VerificationState, tenant: DataTenantId) -> Self {
        let state = state.clone();
        self.read = self.read.map(|read| -> Read {
            Box::pin(async move {
                as_admitted_operation(&state, tenant, tokio::time::Instant::now(), read)
                    .await
                    .map_err(|_paused| StateError::Busy)?
            })
        });
        self
    }
}

impl HistoryFrames for ScribeFrames {
    /// The next decoded frame, driving the read until one arrives; `None`
    /// only once the stream ended cleanly after its validated terminal.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when pressure refuses the read or memory
    /// for a buffer, and [`StateError::Unavailable`] when it fails or ends
    /// early.
    async fn next(&mut self) -> Result<Option<HeldFrame>, StateError> {
        let mut next = None;
        while let Some(read) = &mut self.read {
            tokio::select! {
                biased;
                Some(frame) = self.decoded.recv() => {
                    next = Some(frame);
                    break;
                }
                ended = read => {
                    self.read = None;
                    ended?;
                }
            }
        }
        Ok(next.or_else(|| self.decoded.try_recv().ok()))
    }
}

/// Send each frame of one of `keys` in `batch`, waiting for the reader before the
/// next is copied out of it, and charging each copy to `ledger` before it is
/// made.
///
/// # Errors
/// Returns [`StateError::Busy`] when a buffer does not fit its ledger, and
/// [`StateError::Unavailable`] when a column is absent or not of its type.
async fn send(
    keys: &HashMap<ExecutionId, HistoryKey>,
    batch: &RecordBatch,
    ledger: &ByteLedger,
    frames: &mpsc::Sender<HeldFrame>,
) -> Result<(), StateError> {
    let rows = FrameRows::new(batch).map_err(|error| undecoded(&error))?;
    for row in 0..batch.num_rows() {
        let Some(frame) = rows
            .execution(row)
            .and_then(|execution| keys.get(&execution))
            .and_then(|key| rows.frame(*key, row))
        else {
            continue;
        };
        if frames.send(held(frame, ledger)?).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// `frame` owning its bytes, which `ledger` is charged for before they are
/// copied.
///
/// # Errors
/// Returns [`StateError::Busy`] when they do not fit.
pub(crate) fn held(frame: Frame<'_>, ledger: &ByteLedger) -> Result<HeldFrame, StateError> {
    let charge = ledger
        .try_charge(frame.bytes.len() as u64)
        .map_err(refused)?;
    Ok(HeldFrame::new(frame.into_owned(), charge))
}

/// A stored batch whose columns are not its table's.
pub(crate) fn undecoded(error: &ArrowError) -> StateError {
    StateError::Unavailable(format!("stored history cannot be decoded: {error}"))
}

/// A buffer the process has no memory for now, which a later claim retries.
fn refused(_refusal: LedgerRefusal) -> StateError {
    StateError::Busy
}

/// The one statement reading the frames of `key` through revision `newest`,
/// newest first.
fn request(key: HistoryKey, newest: i64) -> BifrostQueryRequest {
    statement(&format!(
        "execution_id = {} AND admission_at = {} AND sequence <= {newest} ORDER BY sequence DESC",
        ObservationWindow::text(&key.execution.to_string()),
        ObservationWindow::instant(key.admission_at),
    ))
}

/// The one statement reading only the frames of the revisions `selected`
/// names, within the admission instants they span.
fn ends(selected: &[(HistoryKey, Pointer)]) -> BifrostQueryRequest {
    let list = |value: fn(&(HistoryKey, Pointer)) -> String| {
        let values = selected
            .iter()
            .map(|selected| ObservationWindow::text(&value(selected)));
        values.collect::<Vec<_>>().join(", ")
    };
    let admitted = selected.iter().map(|(key, _)| key.admission_at);
    let (first, last) = (admitted.clone().min(), admitted.max());
    statement(&format!(
        "execution_id IN ({}) AND admission_at >= {} AND admission_at <= {} AND digest IN ({})",
        list(|(key, _)| key.execution.to_string()),
        ObservationWindow::instant(first.unwrap_or_default()),
        ObservationWindow::instant(last.unwrap_or_default()),
        list(|(_, pointer)| pointer.digest.to_string()),
    ))
}

/// The statement reading every column a frame is decoded from where
/// `condition` holds.
fn statement(condition: &str) -> BifrostQueryRequest {
    BifrostQueryRequest {
        sql: format!(
            "SELECT kind, format, sequence, digest, predecessor_digest, input_digest, facts, \
             ordinal, frames, {DATA}, execution_id, admission_at FROM bifrost.verification.{HISTORY_TABLE} \
             WHERE {condition}"
        ),
        params: Vec::new(),
        deadline_ms: None,
        profile: false,
        row_limit: None,
    }
}

/// The history `execution` of `tenant` resumes from, as its queue row holds
/// it in `progress`.
pub(crate) fn selected(
    tenant: DataTenantId,
    execution: ExecutionId,
    progress: ClaimedProgress,
) -> (HistoryKey, Pointer) {
    let key = HistoryKey {
        tenant,
        execution,
        admission_at: progress.admission_at,
    };
    (key, pointer(progress.selected))
}

/// The progress of `tenant`'s claimed `run`, recorded through `recording` and
/// selected under the claim's lease through `commits`. `system` produces it
/// for the run's subject.
pub(crate) fn progress(
    recording: ScribeRecording,
    commits: GroupCommit,
    tenant: DataTenantId,
    run: &ClaimedExecution,
    system: PrincipalId,
) -> SelectedProgress<ScribeRecording> {
    let (key, selected) = selected(tenant, run.lease.execution_id, run.progress);
    SelectedProgress::new(
        recording,
        FrameOwner {
            parent: run.card_uid.clone(),
            attribution: Attribution::new(run.attribution.sub_principal_id, system),
            activity: None,
        },
        ProgressLease {
            commits,
            tenant,
            lease: run.lease,
        },
        key,
        selected,
    )
}

/// `stored` as Vala names it.
pub(crate) fn pointer(stored: ProgressPointer) -> Pointer {
    Pointer {
        revision: stored.revision,
        digest: Sha256Hex::from(stored.digest),
    }
}

/// One claim's fenced access to the pointer of its queue row, grouped with
/// other claims' by [`GroupCommit`].
pub struct ProgressLease {
    /// Applies and reads pointers.
    commits: GroupCommit,
    /// The execution's tenant.
    tenant: DataTenantId,
    /// The claim, whose token fences every change.
    lease: ExecutionLease,
}

impl HistoryLease for ProgressLease {
    type Error = CommitError;

    /// Advance the row while this claim's lease is unexpired and the row
    /// still holds the previous pair.
    ///
    /// # Errors
    /// Returns [`CommitError`] when whether it applied is unknown.
    async fn select(&self, selection: &Selection) -> Result<bool, CommitError> {
        let previous = selection.previous();
        let advance = ProgressAdvance {
            lease: self.lease,
            previous: ProgressPointer {
                revision: previous.revision,
                digest: *previous.digest.as_bytes(),
            },
            next_digest: *selection.next().digest.as_bytes(),
        };
        self.commits.progress(self.tenant, advance).await
    }

    /// Read the row's ownership and pair in one statement.
    ///
    /// # Errors
    /// Returns [`CommitError`] when the read did not complete.
    async fn observe(&self) -> Result<Option<Observed>, CommitError> {
        let row = self.commits.progress(self.tenant, self.lease).await?;
        Ok(row.map(|row| Observed {
            owned: row.owned,
            selected: pointer(row.selected),
        }))
    }
}

/// The plan of `explained`, run to its end with `query`.
///
/// # Errors
/// Returns the query's refusal.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn explain(
    query: &AuthorizedQueryRunner,
    mut explained: BifrostQueryRequest,
) -> Result<String, WyrdError> {
    use arrow::array::AsArray as _;
    explained.sql = format!("EXPLAIN ANALYZE {}", explained.sql);
    let mut plan = String::new();
    query
        .run_with(explained, |batch| {
            for column in batch.columns() {
                let text = arrow::compute::cast(column, &DataType::Utf8)
                    .map_err(|error| WyrdError::internal(error.to_string()))?;
                for line in text.as_string::<i32>().iter().flatten() {
                    plan.push_str(line);
                    plan.push('\n');
                }
            }
            Ok(())
        })
        .await?;
    Ok(plan)
}

/// Direct access to one execution's stored frames, for tests that inspect a
/// history, add rows no writer would, or explain the read.
#[cfg(any(test, feature = "test-support"))]
pub struct StoredHistory {
    /// Reads as a principal granted the history table.
    query: AuthorizedQueryRunner,
    /// The execution.
    key: HistoryKey,
    /// Charged for everything a read holds.
    ledger: ByteLedger,
}

#[cfg(any(test, feature = "test-support"))]
impl StoredHistory {
    /// The stored frames of `key`, read with `query` within `ledger`.
    #[must_use]
    pub const fn new(query: AuthorizedQueryRunner, key: HistoryKey, ledger: ByteLedger) -> Self {
        Self { query, key, ledger }
    }

    /// The stream a claim selecting revision `newest` reads.
    #[must_use]
    pub fn read(&self, newest: i64) -> ScribeFrames {
        ScribeFrames::new(self.query.clone(), self.key, newest, &self.ledger)
    }

    /// The history `selected` ends, recovered as a claim recovers it.
    ///
    /// # Errors
    /// As [`read_history`].
    pub async fn recover(&self, selected: Pointer) -> Result<History, StateError> {
        read_history(
            self.read(selected.revision),
            &self.ledger,
            self.key,
            selected,
        )
        .await
    }

    /// The live state of a worker holding the claim `run` of this execution
    /// until `deadline` or `lost`, over the owners of `state`, recording its
    /// revisions through `outbox`.
    ///
    /// # Errors
    /// As [`read_history`].
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    pub async fn resume(
        &self,
        state: &VerificationState,
        outbox: Arc<wyrd_server_outbox::ScribeOutbox>,
        run: &ClaimedExecution,
        deadline: tokio::time::Instant,
        lost: tokio_util::sync::CancellationToken,
    ) -> Result<crate::state::HostedRunState, StateError> {
        let progress = progress(
            ScribeRecording::new(outbox, state.resources.workloads().clone()),
            GroupCommit::new(
                state.postgres.wyrd(),
                wyrd_sql::queries::verifier_executions::VerifierExecutionQueue::default(),
            ),
            self.key.tenant,
            run,
            run.attribution.act_principal_id,
        );
        let history = self.recover(pointer(run.progress.selected)).await?;
        Ok(vala_verify::RunState::resume(
            progress, history, deadline, lost,
        ))
    }

    /// Every stored frame through revision `newest`, newest revision first,
    /// as a claim selecting that revision reads them, copied out of the
    /// ledger.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when the read fails.
    pub async fn frames(&self, newest: i64) -> Result<Vec<Frame<'static>>, StateError> {
        let mut read = self.read(newest);
        let mut frames = Vec::new();
        while let Some(frame) = read.next().await? {
            frames.push(Frame::clone(&frame));
        }
        Ok(frames)
    }

    /// The plan of the statement [`Self::frames`] reads with, run to its end
    /// so each scan reports the files it opened and the rows it kept.
    ///
    /// # Errors
    /// Returns the query's refusal.
    pub async fn plan(&self, newest: i64) -> Result<String, WyrdError> {
        explain(&self.query, request(self.key, newest)).await
    }

    /// As [`Self::plan`], for the statement a publisher reads the ends of
    /// `selected` with.
    ///
    /// # Errors
    /// Returns the query's refusal.
    pub async fn plan_ends(&self, selected: &[(HistoryKey, Pointer)]) -> Result<String, WyrdError> {
        explain(&self.query, ends(selected)).await
    }

    /// As [`Self::plan`], for the statement a published read of this
    /// execution makes. The query needs both history and lifecycle reads.
    ///
    /// # Errors
    /// Returns the query's refusal.
    pub async fn plan_published(&self) -> Result<String, WyrdError> {
        let statement = crate::published::statement(self.key.execution);
        explain(&self.query, statement).await
    }

    /// As [`Self::plan`], for the statement the sources `selector` names are
    /// read with, whichever execution this is. The query needs both history
    /// and lifecycle reads.
    ///
    /// # Errors
    /// Returns the query's refusal, and a visibility error when the selection
    /// names nothing to read.
    pub async fn plan_sources(
        &self,
        selector: &vala_verify_history::GroupSelector,
    ) -> Result<String, WyrdError> {
        crate::groups::values::SourceReader::new(&self.query, self.key.tenant, &self.ledger)
            .plan(selector)
            .await
    }

    /// Store `frames` for `owner` through `outbox` as a writer stores a
    /// revision's, and wait until each is acknowledged.
    ///
    /// # Panics
    /// Panics when the outbox is full, a frame does not encode, or one is
    /// lost.
    pub async fn store(
        outbox: &Arc<wyrd_server_outbox::ScribeOutbox>,
        owner: &FrameOwner,
        frames: &[Frame<'_>],
    ) {
        let slots = outbox
            .reserve(frames.len())
            .expect("the outbox has room for the frames");
        let staged =
            stage(&slots, &slots, owner, frames.iter().cloned()).expect("the frames encode");
        for (_, durable) in staged {
            durable.await.expect("the frame is acknowledged");
        }
    }

    /// Record a delivered GitHub outcome of this execution, not cancelled, at
    /// each of `selected` for `owner` through `outbox`, as the delivery owner
    /// records one, and wait until each is acknowledged.
    ///
    /// # Panics
    /// Panics when the outbox is full, a row does not encode, or one is lost.
    pub async fn store_deliveries(
        &self,
        outbox: &Arc<wyrd_server_outbox::ScribeOutbox>,
        owner: &FrameOwner,
        selected: &[Pointer],
    ) {
        use crate::github_delivery::outcomes::{Outcome, OutcomeKey};
        use wyrd_spec::verification::execution::{GithubDelivery, GithubDeliveryStatus};

        let slots = outbox
            .reserve(selected.len())
            .expect("the outbox has room for the outcomes");
        let outcome = Outcome {
            delivery: GithubDelivery {
                status: GithubDeliveryStatus::Delivered,
                reason: None,
                problems: Vec::new(),
            },
            result_id: None,
            report: None,
        };
        let mut staged = Vec::with_capacity(selected.len());
        for pointer in selected {
            let own = OutcomeKey::new(
                self.key,
                Some(*pointer),
                VerificationExecutionStatus::Waiting,
            );
            let (sender, durable) = oneshot::channel();
            slots.stage(
                self.key.tenant,
                ScribeWrite::Fenced {
                    table: ScribeTable::ExecutionHistory,
                    batch: own.batch(),
                    row: own
                        .row(&outcome, &owner.parent)
                        .expect("the outcome encodes"),
                    attribution: owner.attribution,
                    activity: None,
                    acked: Mutex::new(Some(sender)),
                },
            );
            staged.push(durable);
        }
        for durable in staged {
            durable.await.expect("the outcome is acknowledged");
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta};
    use vala_verify_history::Parent;

    use super::*;

    /// A frame of revision `revision`, which has a parent unless it is zero.
    ///
    /// # Panics
    /// Panics when a generated id is not valid.
    fn frame(revision: i64) -> Frame<'static> {
        let digest = |byte| Sha256Hex::from([byte; 32]);
        Frame {
            header: Header {
                key: HistoryKey {
                    tenant: DataTenantId::new(Uuid::now_v7()).expect("a tenant id"),
                    execution: ExecutionId::new(Uuid::now_v7()).expect("an execution id"),
                    admission_at: DateTime::UNIX_EPOCH,
                },
                format: 1,
                pointer: Pointer {
                    revision,
                    digest: digest(1),
                },
                parent: (revision > 0).then(|| Parent {
                    predecessor: digest(2),
                    input: digest(3),
                }),
                facts: 4,
            },
            ordinal: 5,
            frames: 6,
            bytes: Cow::Borrowed(b"\x00\xff"),
        }
    }

    /// The input and a later revision read back as they were stored, and a
    /// row no writer could have stored is left out without hiding the others.
    ///
    /// # Panics
    /// Panics when a stored frame changes or the invalid row is returned.
    #[test]
    fn stored_frames_read_back_and_an_invalid_row_is_left_out() {
        let subject = CardUid::from_uuid(Uuid::now_v7()).expect("a Card uid");
        let input = frame(0);
        let key = input.header.key;
        let mut later = frame(7);
        later.header.key = key;
        let mut invalid = later.clone();
        invalid.header.parent = None;
        let stored = [&input, &invalid, &later]
            .map(|frame| row(kind(frame), frame, &subject).expect("a row"));
        assert_eq!(stored[0].text(SUBJECT_CARD_UID), Some(subject.as_str()));
        let batch = StagedRow::project(&stored).expect("a batch");
        // Half a parent is no parent: only the input digest is present.
        let mut columns = batch.columns().to_vec();
        let at = batch.schema().index_of("input_digest").expect("the column");
        let digest = Sha256Hex::from([3; 32]).to_string();
        columns[at] = Arc::new(arrow::array::StringArray::from(vec![
            None,
            Some(digest.as_str()),
            Some(digest.as_str()),
        ]));
        let batch = RecordBatch::try_new(batch.schema(), columns).expect("the batch");
        let rows = FrameRows::new(&batch).expect("the batch decodes");
        let read: Vec<_> = (0..batch.num_rows())
            .filter_map(|row| rows.frame(key, row))
            .collect();
        assert_eq!(read, [input, later]);
    }

    /// A retry of one frame meets its first append's fence, and the same
    /// input admitted at another instant does not.
    ///
    /// # Panics
    /// Panics when either identity is wrong.
    #[test]
    fn a_batch_is_identified_by_its_frame_and_admission() {
        let first = frame(0);
        let mut later = first.clone();
        assert_eq!(batch(&first), batch(&later));
        later.header.key.admission_at += TimeDelta::microseconds(1);
        assert_ne!(batch(&first), batch(&later));
    }
}
