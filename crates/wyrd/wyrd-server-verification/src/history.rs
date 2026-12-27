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
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use arrow::array::{Array, ArrayRef, AsArray as _, LargeBinaryArray, RecordBatch};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, Int64Type, Schema, SchemaRef};
use arrow::error::ArrowError;
use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::verification::{DATA, ExecutionHistoryTable};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;
use vala_verify::{
    Append, HistoryFrames, HistoryLease, HistoryQueue, HistoryRecording, Observed, Selection,
    StateError, VerificationQueue,
};
use vala_verify_history::{Candidate, Frame, Header, HistoryKey, Parent, Pointer};
use wyrd_runtime::outbox::Reservation;
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_server_outbox::{ScribeSink, ScribeTable, ScribeWrite};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, Sha256Hex};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_sql::queries::verifier_executions::{
    Admission, ClaimedProgress, ExecutionLease, ProgressAdvance, ProgressPointer, SubmittedInput,
};

use crate::control::service::{CAPACITY_WAIT, ScribeRecording};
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
    let writes = frames
        .map(|frame| {
            let tenant = frame.header.key.tenant;
            Ok((
                tenant,
                frame.id(),
                batch(&frame),
                row(&frame, &owner.parent)?,
            ))
        })
        .collect::<Result<Vec<_>, ArrowError>>()?;
    let slots = std::iter::once(first).chain(std::iter::repeat(rest));
    Ok(writes
        .into_iter()
        .zip(slots)
        .map(|((tenant, frame, batch, row), slot)| {
            let (sender, durable) = oneshot::channel();
            slot.stage(
                tenant,
                ScribeWrite::Fenced {
                    table: ScribeTable::ExecutionHistory,
                    batch,
                    row,
                    attribution: owner.attribution,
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
fn batch(frame: &Frame<'_>) -> Uuid {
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

/// `frame` as its stored row, readable through `subject`.
///
/// # Errors
/// Returns [`ArrowError`] when a value does not fit its column.
fn row(frame: &Frame<'_>, subject: &CardUid) -> Result<StagedRow, ArrowError> {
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
            "kind" => Cell::text(Some(match parent {
                None => "input",
                Some(_) => "progress",
            })),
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

impl HistoryRecording for ScribeRecording {
    type Frames = ScribeFrames;
    type Owner = FrameOwner;

    /// The process memory ledger.
    fn ledger(&self) -> &ByteLedger {
        self.workloads.memory()
    }

    /// Stage every frame at once, or none.
    ///
    /// The submission holds one slot; an input of several frames reserves the
    /// rest here. When the outbox lacks them, or a frame does not fit the
    /// table, `acknowledged` is dropped, which abandons the submission.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    fn stage_history(
        &self,
        reservation: Reservation<ScribeSink>,
        owner: &FrameOwner,
        input: Candidate,
        mut acknowledged: impl FnMut(Uuid) + Send + 'static,
    ) {
        let execution_id = input.chain().key().execution;
        let extra = match self.outbox.reserve(input.frames().skip(1).count()) {
            Ok(extra) => extra,
            Err(error) => {
                tracing::warn!(%execution_id, %error, "the execution input cannot be staged");
                return;
            }
        };
        let staged = match stage(&reservation, &extra, owner, input.frames()) {
            Ok(staged) => staged,
            Err(error) => {
                tracing::error!(%execution_id, %error, "the execution input cannot be encoded");
                return;
            }
        };
        drop(input);
        tokio::spawn(async move {
            for (frame, durable) in staged {
                if durable.await.is_err() {
                    return;
                }
                acknowledged(frame);
            }
        });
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
        if let Admission::Submitted(submission) = &mut queued.admission {
            submission.input = Some(SubmittedInput::Acknowledged {
                digest: *input.digest.as_bytes(),
                admission_at: key.admission_at,
            });
        }
        <Self as VerificationQueue>::admit(reservation, key.tenant, queued);
    }
}

/// The read of [`ScribeFrames`], which sends each frame it decodes.
type Read = Pin<Box<dyn Future<Output = Result<(), StateError>> + Send>>;

/// One read of an execution's stored frames.
pub struct ScribeFrames {
    /// The rest of the read, until it succeeds.
    read: Option<Read>,
    /// Frames of the batches that arrived. Unbounded, because the reader
    /// takes them between two polls of the read.
    decoded: mpsc::UnboundedReceiver<Frame<'static>>,
}

impl ScribeFrames {
    /// Read the frames of `key` through revision `newest` with `query`, in
    /// one statement on the execution's own admission instant.
    pub(crate) fn new(query: AuthorizedQueryRunner, key: HistoryKey, newest: i64) -> Self {
        let (frames, decoded) = mpsc::unbounded_channel();
        let read = async move {
            let read = query.run_with(request(key, newest), |batch| {
                let rows = decode(key, &batch).map_err(|error| {
                    WyrdError::internal(format!("stored history cannot be decoded: {error}"))
                })?;
                rows.for_each(|frame| drop(frames.send(frame)));
                Ok(())
            });
            match read.await {
                Ok(_) => Ok(()),
                // A tenant that never recorded a history holds no frame.
                Err(error) if error.code() == TABLE_NOT_FOUND => Ok(()),
                Err(error) => Err(StateError::Unavailable(error.to_string())),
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
    /// Returns [`StateError::Busy`] when pressure refuses the read, and
    /// [`StateError::Unavailable`] when it fails or ends early.
    async fn next(&mut self) -> Result<Option<Frame<'static>>, StateError> {
        while let Some(read) = &mut self.read {
            tokio::select! {
                biased;
                Some(frame) = self.decoded.recv() => return Ok(Some(frame)),
                ended = read => {
                    self.read = None;
                    ended?;
                }
            }
        }
        Ok(self.decoded.try_recv().ok())
    }
}

/// The one statement reading the frames of `key` through revision `newest`,
/// newest first.
fn request(key: HistoryKey, newest: i64) -> BifrostQueryRequest {
    BifrostQueryRequest {
        sql: format!(
            "SELECT format, sequence, digest, predecessor_digest, input_digest, facts, \
             ordinal, frames, {DATA} FROM bifrost.verification.{HISTORY_TABLE} \
             WHERE execution_id = {} AND admission_at = {} AND sequence <= {newest} \
             ORDER BY sequence DESC",
            ObservationWindow::text(&key.execution.to_string()),
            ObservationWindow::instant(key.admission_at),
        ),
        params: Vec::new(),
        deadline_ms: None,
        profile: false,
        row_limit: None,
    }
}

/// The frames of `key` in `batch`.
///
/// A row whose header no writer could have stored is logged and left out: it
/// is evidence of nothing, and a revision that needed it stays incomplete.
///
/// # Errors
/// Returns [`ArrowError`] when a column is absent or not of its type.
fn decode(
    key: HistoryKey,
    batch: &RecordBatch,
) -> Result<impl Iterator<Item = Frame<'static>>, ArrowError> {
    let typed = |name: &str, kind: &DataType| -> Result<ArrayRef, ArrowError> {
        let column = batch.column_by_name(name);
        cast(
            column.ok_or_else(|| ArrowError::SchemaError(format!("no {name} column")))?,
            kind,
        )
    };
    let ints = ["format", "sequence", "facts", "ordinal", "frames"]
        .map(|name| typed(name, &DataType::Int64));
    let [format, sequence, facts, ordinal, count] = ints;
    let (format, sequence, facts, ordinal, count) = (format?, sequence?, facts?, ordinal?, count?);
    let [digest, predecessor, input] =
        ["digest", "predecessor_digest", "input_digest"].map(|name| typed(name, &DataType::Utf8));
    let (digest, predecessor, input) = (digest?, predecessor?, input?);
    let data = typed(DATA, &DataType::LargeBinary)?;
    Ok((0..batch.num_rows()).filter_map(move |row| {
        let int = |column: &ArrayRef| {
            let column = column.as_primitive::<Int64Type>();
            column.is_valid(row).then(|| column.value(row))
        };
        let small = |column: &ArrayRef| int(column).and_then(|value| u32::try_from(value).ok());
        let sha = |column: &ArrayRef| {
            let column = column.as_string::<i32>();
            let mut digest = [0; 32];
            column.is_valid(row).then_some(())?;
            hex::decode_to_slice(column.value(row), &mut digest).ok()?;
            Some(Sha256Hex::from(digest))
        };
        let parent = match (predecessor.is_null(row), input.is_null(row)) {
            (true, true) => Some(None),
            _ => sha(&predecessor)
                .zip(sha(&input))
                .map(|(predecessor, input)| Some(Parent { predecessor, input })),
        };
        let frame = (|| {
            Some(Frame {
                header: Header {
                    key,
                    format: small(&format)?,
                    pointer: Pointer {
                        revision: int(&sequence)?,
                        digest: sha(&digest)?,
                    },
                    parent: parent?,
                    facts: small(&facts)?,
                },
                ordinal: small(&ordinal)?,
                frames: small(&count)?,
                bytes: Cow::Owned(data.as_binary::<i64>().value(row).to_vec()),
            })
        })();
        if frame.is_none() {
            tracing::warn!(execution_id = %key.execution, sequence = int(&sequence), "a stored history row has no valid header");
        }
        frame
    }))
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

/// `stored` as Vala names it.
fn pointer(stored: ProgressPointer) -> Pointer {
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

impl ProgressLease {
    /// The access of `lease`, claimed for `tenant`.
    pub(crate) const fn new(
        commits: GroupCommit,
        tenant: DataTenantId,
        lease: ExecutionLease,
    ) -> Self {
        Self {
            commits,
            tenant,
            lease,
        }
    }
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

/// Direct access to one execution's stored frames, for tests that inspect a
/// history, add rows no writer would, or explain the read.
#[cfg(any(test, feature = "test-support"))]
pub struct StoredHistory {
    /// Reads as a principal granted the history table.
    query: AuthorizedQueryRunner,
    /// The execution.
    key: HistoryKey,
}

#[cfg(any(test, feature = "test-support"))]
impl StoredHistory {
    /// The stored frames of `key`, read with `query`.
    #[must_use]
    pub const fn new(query: AuthorizedQueryRunner, key: HistoryKey) -> Self {
        Self { query, key }
    }

    /// Every stored frame through revision `newest`, newest revision first,
    /// as a claim selecting that revision reads them.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when the read fails.
    pub async fn frames(&self, newest: i64) -> Result<Vec<Frame<'static>>, StateError> {
        let mut read = ScribeFrames::new(self.query.clone(), self.key, newest);
        let mut frames = Vec::new();
        while let Some(frame) = read.next().await? {
            frames.push(frame);
        }
        Ok(frames)
    }

    /// The plan of the statement [`Self::frames`] reads with, run to its end
    /// so each scan reports the files it opened and the rows it kept.
    ///
    /// # Errors
    /// Returns the query's refusal.
    pub async fn plan(&self, newest: i64) -> Result<String, WyrdError> {
        let mut explained = request(self.key, newest);
        explained.sql = format!("EXPLAIN ANALYZE {}", explained.sql);
        let mut plan = String::new();
        self.query
            .run_with(explained, |batch| {
                for column in batch.columns() {
                    let text = cast(column, &DataType::Utf8)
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
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta};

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
        let stored = [&input, &invalid, &later].map(|frame| row(frame, &subject).expect("a row"));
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
        let read: Vec<_> = decode(key, &batch).expect("the batch decodes").collect();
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
