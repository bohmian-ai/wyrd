//! The staging, sealing, outbox, and retry owner for one producer.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use arrow::compute::concat_batches;
use arrow::record_batch::RecordBatch;
use arrow_schema::SchemaRef;
use tokio::time::Instant;
use uuid::Uuid;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::trace::TraceContext;
use wyrd_spec::vala::ids::TableVersion;

use crate::bounded_arrow::body_bytes;
use crate::config::QueueConfig;
use crate::error::WyrdQueueError;
use crate::producer::{ClientByteBudget, ClientByteGuard, Counters, RetryPermit};
use crate::sealed_sender::encode_ipc;
use crate::sink::{BatchSink, DurableBatchAck, OwnedIpcBytes, SealedBatch, SinkError};

/// Initial ceiling for one retained ambiguity backoff.
const RETRY_BACKOFF_INITIAL_MS: u64 = 10;
/// Maximum ceiling for one retained ambiguity backoff.
const RETRY_BACKOFF_MAX_MS: u64 = 1_000;
/// The most producer contexts one sealed frame carries; later distinct
/// contexts are not linked.
pub const MAX_PRODUCER_TRACES: usize = 32;

/// One producer context and the client-byte charge for its strings.
///
/// Every row admitted under the context and every sealed batch that carries
/// it share this one allocation through an [`Arc`], so the context is charged
/// exactly once from admission until its last holder drops: rows release it
/// when sealed unless a batch selected it, and a batch releases it on ACK,
/// terminal loss, or shutdown.
#[derive(Debug)]
pub struct ProducerTrace {
    /// The PRODUCER span's W3C context.
    context: TraceContext,
    /// The reservation for the context's string bytes.
    _charge: ClientByteGuard,
}

impl ProducerTrace {
    /// Charges `context`'s string bytes to `budget` under the admission
    /// ceiling and returns the charged context.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::Backpressure`] when the bytes do not fit.
    pub fn charged(
        budget: &ClientByteBudget,
        context: TraceContext,
    ) -> Result<Self, WyrdQueueError> {
        Ok(Self {
            _charge: budget.reserve(context_bytes(&context))?,
            context,
        })
    }

    /// Borrows the PRODUCER span's W3C context.
    #[must_use]
    pub fn context(&self) -> &TraceContext {
        &self.context
    }
}

/// One staged prepared row and the record reservation that pays for it.
///
/// A row is a one-row slice of its record's prepared batch, so staging can
/// chunk and bisect at row granularity while every row of the record shares
/// the record's single reservation, released once its last row is sealed.
#[derive(Debug)]
pub struct Row {
    /// The prepared row over the producer's output schema.
    pub(crate) batch: RecordBatch,
    /// This row's even share of its record's charge, the staging seal weight.
    pub(crate) bytes: usize,
    /// The record's one handle-wide reservation for its rows.
    pub(crate) _guard: Arc<ClientByteGuard>,
    /// The charged PRODUCER span the record was admitted under, shared by
    /// its rows and by every batch that selects it.
    pub(crate) trace: Option<Arc<ProducerTrace>>,
}

/// One caller-built Arrow batch and the reservation that pays for its arrays.
///
/// The batch is already the durable unit, so it never enters JSON staging: the
/// background owner encodes it as its own sealed batch.
#[derive(Debug)]
pub(crate) struct OwnedBatch {
    /// The caller's batch, sent with its schema unchanged.
    pub(crate) batch: RecordBatch,
    /// The handle-wide reservation charged for the batch's array memory.
    pub(crate) guard: ClientByteGuard,
    /// Originating request the batch's sealed frame is published under.
    pub(crate) request_id: Option<RequestId>,
}

/// One admitted unit of producer work carried by the data channel.
#[derive(Debug)]
pub(crate) enum Entry {
    /// Every JSON row of one logical record, admitted together and staged
    /// with its neighbours.
    Rows(Vec<Row>),
    /// An Arrow batch sealed alone under its own stable identity.
    Batch(OwnedBatch),
}

impl Entry {
    /// Returns the number of rows this entry carries.
    pub(crate) fn rows(&self) -> usize {
        match self {
            Self::Rows(rows) => rows.len(),
            Self::Batch(owned) => owned.batch.num_rows(),
        }
    }
}

/// A retained sealed batch, its retry slot, and when it may next be sent.
#[derive(Debug)]
struct RetryEntry {
    /// The exact batch retained by the ambiguous transport outcome.
    batch: SealedBatch<ClientByteGuard>,
    /// Ambiguous attempts so far, which sizes the next backoff.
    attempts: u32,
    /// Earliest instant the batch may be resent.
    due: Instant,
    /// Counts the entry in the handle's retry metric until it settles.
    permit: RetryPermit,
}

/// One send attempt whose ownership state determines retry-slot reuse.
#[derive(Debug)]
enum SendEntry {
    /// A newly sealed batch that has not been retained yet.
    Fresh(SealedBatch<ClientByteGuard>),
    /// An ambiguous batch moving with its already-held retry slot.
    Retained(RetryEntry),
}

impl SendEntry {
    /// Borrows the stable batch identity and allocation for one sink attempt.
    fn batch(&self) -> &SealedBatch<ClientByteGuard> {
        match self {
            Self::Fresh(batch) => batch,
            Self::Retained(entry) => &entry.batch,
        }
    }
}

/// One finished sink attempt, carrying its batch owner back for settlement.
pub(crate) struct Attempt {
    /// The sealed owner the attempt borrowed, returned untouched.
    entry: SendEntry,
    /// The sink settlement, or the elapsed send deadline.
    result: Result<Result<DurableBatchAck, SinkError>, tokio::time::error::Elapsed>,
}

/// One sink attempt in flight that owns its sealed batch until it settles.
///
/// The future moves the batch owner in, lends it to the sink under the send
/// deadline, and hands it back in an [`Attempt`]. Its owner can therefore keep
/// staging and sealing other rows while the network round trip runs, and can
/// still retain the exact batch identity and bytes when the outcome is
/// ambiguous.
pub(crate) struct InFlight(Pin<Box<dyn Future<Output = Attempt> + Send>>);

impl Future for InFlight {
    type Output = Attempt;

    /// Polls the boxed attempt.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Attempt> {
        self.get_mut().0.as_mut().poll(cx)
    }
}

/// How one finished attempt settled.
#[derive(Debug)]
pub(crate) enum Settled {
    /// The server durably acknowledged the batch, releasing its owner.
    Acked,
    /// The outcome was ambiguous; the batch is retained under its identity.
    Retained(WyrdQueueError),
    /// The server definitely refused the batch; its rows are a counted loss.
    Lost(WyrdQueueError),
}

impl Settled {
    /// Projects the settlement onto the caller-facing result.
    ///
    /// # Errors
    ///
    /// Returns the retained or lost batch's error.
    pub(crate) fn into_result(self) -> Result<(), WyrdQueueError> {
        match self {
            Self::Acked => Ok(()),
            Self::Retained(error) | Self::Lost(error) => Err(error),
        }
    }
}

/// Result of one sealing pass.
#[derive(Debug, Default, Clone)]
pub struct FlushOutcome {
    /// Identities durably acknowledged during the pass.
    pub batch_ids: Vec<[u8; 16]>,
    /// Rows durably acknowledged during the pass.
    pub rows_flushed: usize,
}

/// Minimal flush surface retained for queue consumers that do not need control commands.
#[async_trait::async_trait]
pub trait Flushable: Send + Sync {
    /// Flushes pending work through the durable sink.
    ///
    /// # Errors
    ///
    /// Returns serialization, backpressure, or transport settlement errors.
    async fn flush(&self) -> Result<usize, WyrdQueueError>;
}

/// Staged rows and their admitted JSON bytes, the seal trigger.
#[derive(Debug, Default)]
struct Staging {
    /// Rows awaiting a seal, in admission order.
    rows: VecDeque<Row>,
    /// Sum of the staged rows' JSON lengths.
    bytes: usize,
}

/// Staging, sealing, and retry owner for one destination table.
///
/// Staged rows are sealed synchronously into the outbox, a FIFO of fresh
/// sealed batches awaiting the sink. Retained ambiguous batches wait apart,
/// each until its own backoff elapses, so they never block fresh batches.
/// Every buffer grows only with admitted bytes; nothing is preallocated.
pub struct RecordQueue {
    table: String,
    table_version: TableVersion,
    schema: SchemaRef,
    staging: Mutex<Staging>,
    outbox: Mutex<VecDeque<SealedBatch<ClientByteGuard>>>,
    retained: Mutex<Vec<RetryEntry>>,
    sink: Arc<dyn BatchSink<ClientByteGuard>>,
    config: QueueConfig,
    budget: ClientByteBudget,
    counters: Arc<Counters>,
}

impl RecordQueue {
    /// Constructs one queue over one shared handle budget.
    ///
    /// `schema` is the prepared-row output schema staged rows concatenate
    /// over when sealed; every sealed batch names `table_version`.
    pub(crate) fn new(
        table: String,
        table_version: TableVersion,
        schema: SchemaRef,
        sink: Arc<dyn BatchSink<ClientByteGuard>>,
        config: QueueConfig,
        budget: ClientByteBudget,
        counters: Arc<Counters>,
    ) -> Self {
        Self {
            table,
            table_version,
            schema,
            staging: Mutex::new(Staging::default()),
            outbox: Mutex::new(VecDeque::new()),
            retained: Mutex::new(Vec::new()),
            sink,
            config,
            budget,
            counters,
        }
    }

    /// Locks staging.
    ///
    /// # Panics
    ///
    /// Panics if the staging lock is poisoned.
    fn staging(&self) -> std::sync::MutexGuard<'_, Staging> {
        self.staging.lock().expect("staging lock is not poisoned")
    }

    /// Locks the outbox.
    ///
    /// # Panics
    ///
    /// Panics if the outbox lock is poisoned.
    fn outbox(&self) -> std::sync::MutexGuard<'_, VecDeque<SealedBatch<ClientByteGuard>>> {
        self.outbox.lock().expect("outbox lock is not poisoned")
    }

    /// Locks the retained set.
    ///
    /// # Panics
    ///
    /// Panics if the retained lock is poisoned.
    fn retained(&self) -> std::sync::MutexGuard<'_, Vec<RetryEntry>> {
        self.retained.lock().expect("retained lock is not poisoned")
    }

    /// Appends one admitted row to staging.
    pub(crate) fn push(&self, row: Row) {
        let mut staging = self.staging();
        staging.bytes += row.bytes;
        staging.rows.push_back(row);
        self.counters.staged.fetch_add(1, Ordering::AcqRel);
    }

    /// Returns the staged row count.
    #[must_use]
    pub(crate) fn staging_len(&self) -> usize {
        self.staging().rows.len()
    }

    /// Returns whether staged rows reached the message-size seal target.
    #[must_use]
    pub(crate) fn staging_full(&self) -> bool {
        self.staging().bytes >= self.config.max_message_bytes
    }

    /// Returns whether staging, the outbox, or the retained set still holds
    /// unsettled work.
    #[must_use]
    pub(crate) fn has_pending(&self) -> bool {
        self.staging_len() > 0 || !self.outbox().is_empty() || !self.retained().is_empty()
    }

    /// Returns whether any retained ambiguity still awaits reconciliation.
    #[must_use]
    pub(crate) fn has_retained(&self) -> bool {
        !self.retained().is_empty()
    }

    /// Returns the earliest instant a retained batch may be resent.
    #[must_use]
    pub(crate) fn next_retry_due(&self) -> Option<Instant> {
        self.retained().iter().map(|entry| entry.due).min()
    }

    /// Places one admitted entry without awaiting the sink.
    ///
    /// JSON rows enter staging. An Arrow batch is sealed alone onto the back
    /// of the outbox.
    ///
    /// # Errors
    ///
    /// Returns an Arrow batch's encode, size, or byte-budget error after
    /// settling its rows as lost. JSON rows never fail here.
    pub(crate) fn place(&self, entry: Entry) -> Result<(), WyrdQueueError> {
        match entry {
            Entry::Rows(rows) => {
                for row in rows {
                    self.push(row);
                }
                Ok(())
            }
            Entry::Batch(batch) => self.seal_batch(batch),
        }
    }

    /// Seals one Arrow batch whole as its own frame onto the back of the
    /// outbox, through [`prepare_frame`] without subdivision.
    ///
    /// The batch keeps its admitted array charge until its frame exists; the
    /// frame takes its own charge before encoding. The UUIDv7 minted here
    /// survives every retained retry.
    ///
    /// # Errors
    ///
    /// As [`prepare_frame`]; those rows are settled as lost.
    fn seal_batch(&self, owned: OwnedBatch) -> Result<(), WyrdQueueError> {
        let OwnedBatch {
            batch,
            guard,
            request_id,
        } = owned;
        let rows = batch.num_rows();
        let prepared = prepare_frame(
            &self.budget,
            self.config.max_message_bytes,
            rows,
            false,
            |_| body_bytes(&batch),
            |_| Ok(&batch),
        );
        drop((batch, guard));
        let rows = rows as u64;
        let sealed = prepared.map(|(_, frame)| SealedBatch {
            table: self.table.clone(),
            table_version: self.table_version,
            batch_id: Uuid::now_v7().into_bytes(),
            frame,
            rows,
            request_id,
            producer_traces: Vec::new(),
        });
        match sealed {
            Ok(sealed) => {
                self.outbox().push_back(sealed);
                Ok(())
            }
            Err(error) => {
                self.settle_loss(rows, None, error.code());
                Err(error)
            }
        }
    }

    /// Takes every staged row, leaving staging empty.
    fn drain(&self) -> Vec<Row> {
        let mut staging = self.staging();
        staging.bytes = 0;
        self.counters
            .staged
            .fetch_sub(staging.rows.len(), Ordering::AcqRel);
        staging.rows.drain(..).collect()
    }

    /// Returns unsealed rows to the front of staging, ahead of any row
    /// admitted since they were taken.
    fn restore_unsealed(&self, rows: Vec<Row>) {
        let mut staging = self.staging();
        self.counters.staged.fetch_add(rows.len(), Ordering::AcqRel);
        for row in rows.into_iter().rev() {
            staging.bytes += row.bytes;
            staging.rows.push_front(row);
        }
    }

    /// Concatenates one selected frame candidate of prepared rows.
    ///
    /// The rows were fully converted before admission, so this only copies
    /// them into one batch, which lives only until its frame is encoded.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::SchemaParse`] if the rows do not share the
    /// producer's output schema.
    fn concat(&self, rows: &[Row]) -> Result<RecordBatch, WyrdQueueError> {
        concat_batches(&self.schema, rows.iter().map(|row| &row.batch)).map_err(|e| {
            WyrdQueueError::SchemaParse(format!("staged rows do not concatenate: {e}"))
        })
    }

    /// Retains one ambiguous attempt until its backoff elapses.
    ///
    /// A fresh ambiguity takes a retry slot; a retained attempt keeps its
    /// own. Each ambiguous attempt lengthens the backoff, and the batch keeps
    /// its UUIDv7 and bytes.
    fn retain_retry(&self, entry: SendEntry) {
        let (batch, attempts, permit) = match entry {
            SendEntry::Fresh(batch) => (batch, 0, self.budget.reserve_retry()),
            SendEntry::Retained(entry) => (entry.batch, entry.attempts, entry.permit),
        };
        let due = Instant::now() + retry_backoff(batch.batch_id, attempts);
        self.retained().push(RetryEntry {
            batch,
            attempts: attempts.saturating_add(1),
            due,
            permit,
        });
    }

    /// Settles `rows` this queue accepted but will never publish, exactly once.
    ///
    /// Every post-admission discard routes here: an Arrow batch that cannot
    /// be sealed, a row too large to frame, and a terminal sink refusal. The
    /// rows are counted as dropped, and one warning names only the table,
    /// row count, stable `code`, and the batch and request identities when a
    /// sealed `owner` exists. The owner's bytes and any retry slot are then
    /// released before the handle's loss observer is told, so an observer
    /// reading the handle's ownership sees the settled values without a later
    /// enqueue.
    fn settle_loss(&self, rows: u64, owner: Option<SendEntry>, code: &str) {
        self.counters.dropped.fetch_add(rows, Ordering::AcqRel);
        let batch = owner.as_ref().map(SendEntry::batch);
        tracing::warn!(
            table = %self.table,
            rows,
            code,
            batch_id = ?batch.map(|batch| Uuid::from_bytes(batch.batch_id)),
            request_id = ?batch.and_then(|batch| batch.request_id.as_ref()).map(RequestId::as_str),
            "bifrost rows lost before durable acknowledgement"
        );
        drop(owner);
        self.budget.report_loss(rows);
    }

    /// Takes the next sendable batch into one owned sink attempt.
    ///
    /// A retained batch due by `cutoff` goes first, then the head of the
    /// outbox. A retained attempt is re-retained with a due time after its
    /// own settlement, so a caller that holds `cutoff` at the start of a pass
    /// attempts each retained batch at most once in that pass. The attempt
    /// lends the batch to the sink under the send deadline; a deadline
    /// cancels only the borrowing sink future, and the untouched owner
    /// returns in the [`Attempt`] with the same UUIDv7.
    pub(crate) fn start(&self, cutoff: Instant) -> Option<InFlight> {
        let entry = {
            let mut retained = self.retained();
            retained
                .iter()
                .position(|entry| entry.due <= cutoff)
                .map(|index| SendEntry::Retained(retained.swap_remove(index)))
        }
        .or_else(|| self.outbox().pop_front().map(SendEntry::Fresh))?;
        let sink = Arc::clone(&self.sink);
        let deadline = self.config.flush_timeout();
        Some(InFlight(Box::pin(async move {
            let result = tokio::time::timeout(deadline, sink.send(entry.batch())).await;
            Attempt { entry, result }
        })))
    }

    /// Settles one finished attempt and records an explicit ACK in `outcome`.
    ///
    /// An acknowledgement releases the owner. An ambiguous result or an
    /// elapsed deadline retains the exact owner for a later retry, and a
    /// terminal refusal settles its rows as lost.
    pub(crate) fn settle(&self, attempt: Attempt, outcome: &mut FlushOutcome) -> Settled {
        let Attempt { entry, result } = attempt;
        match result {
            Ok(Ok(DurableBatchAck { batch_id, rows })) => {
                outcome.batch_ids.push(batch_id);
                outcome.rows_flushed += usize::try_from(rows).unwrap_or(usize::MAX);
                Settled::Acked
            }
            Ok(Err(SinkError::Retryable(error))) => {
                self.retain_retry(entry);
                Settled::Retained(WyrdQueueError::Sink(error))
            }
            Ok(Err(SinkError::Terminal(error))) => {
                self.settle_loss(entry.batch().rows, Some(entry), error.code());
                Settled::Lost(WyrdQueueError::Sink(error))
            }
            Err(_) => {
                self.retain_retry(entry);
                Settled::Retained(WyrdQueueError::FlushTimeout)
            }
        }
    }

    /// Sends every sendable batch one at a time, awaiting each.
    ///
    /// # Errors
    ///
    /// Returns the first non-acknowledged settlement; the batches behind it
    /// stay in the outbox.
    async fn send_outbox(&self, outcome: &mut FlushOutcome) -> Result<(), WyrdQueueError> {
        while let Some(attempt) = self.start(Instant::now()) {
            self.settle(attempt.await, outcome).into_result()?;
        }
        Ok(())
    }

    /// Seals all staged rows onto the back of the outbox without awaiting the sink.
    ///
    /// Rows are chunked so each chunk's admitted weight stays within the
    /// message ceiling, and each chunk is framed through [`prepare_frame`],
    /// which takes the frame charge before concatenating anything. The batch
    /// shares its selected producer contexts with their rows, so their
    /// admitted charge moves to the batch instead of being reserved again.
    /// A chunk that cannot be framed seals its longest framable leading part
    /// and retries the rest, so every encodable row still seals; a single row
    /// that cannot be framed is settled as lost. Rows already sealed stay in
    /// the outbox even when a later chunk fails.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::Backpressure`] when the frame reservation is
    /// refused, restoring every unsealed row to staging, and the framing
    /// error of a lost row after restoring the rows behind it.
    pub(crate) fn seal(&self) -> Result<(), WyrdQueueError> {
        let mut chunks = VecDeque::new();
        let mut chunk = Vec::new();
        let mut chunk_bytes = 0;
        for row in self.drain() {
            if !chunk.is_empty() && chunk_bytes + row.bytes > self.config.max_message_bytes {
                chunks.push_back(std::mem::take(&mut chunk));
                chunk_bytes = 0;
            }
            chunk_bytes += row.bytes;
            chunk.push(row);
        }
        if !chunk.is_empty() {
            chunks.push_back(chunk);
        }
        while let Some(mut chunk) = chunks.pop_front() {
            let mut prefix = Vec::with_capacity(chunk.len() + 1);
            prefix.push(0_usize);
            for row in &chunk {
                let total = prefix.last().copied().unwrap_or(0);
                prefix.push(total.saturating_add(body_bytes(&row.batch)));
            }
            let prepared = prepare_frame(
                &self.budget,
                self.config.max_message_bytes,
                chunk.len(),
                true,
                |rows| prefix[rows],
                |rows| self.concat(&chunk[..rows]),
            );
            let (framed, frame) = match prepared {
                Ok(framed) => framed,
                Err(WyrdQueueError::Backpressure) => {
                    chunk.extend(chunks.into_iter().flatten());
                    self.restore_unsealed(chunk);
                    return Err(WyrdQueueError::Backpressure);
                }
                Err(error) => {
                    let rest = chunk.split_off(1);
                    drop(chunk);
                    self.settle_loss(1, None, error.code());
                    self.restore_unsealed(
                        rest.into_iter()
                            .chain(chunks.into_iter().flatten())
                            .collect(),
                    );
                    return Err(error);
                }
            };
            if framed < chunk.len() {
                chunks.push_front(chunk.split_off(framed));
            }
            let producer_traces = producer_traces(&chunk);
            let batch = SealedBatch {
                table: self.table.clone(),
                table_version: self.table_version,
                batch_id: Uuid::now_v7().into_bytes(),
                frame,
                rows: chunk.len() as u64,
                request_id: None,
                producer_traces,
            };
            drop(chunk);
            self.outbox().push_back(batch);
        }
        Ok(())
    }

    /// Sends the outbox, seals staging, and sends what that sealed, in order.
    ///
    /// Batches sealed before a framing failure are still sent before the
    /// failure is reported, so one unframeable row never holds back its
    /// neighbours.
    ///
    /// # Errors
    ///
    /// Returns the first send settlement error, or [`Self::seal`]'s error once
    /// every batch it did seal has been sent.
    pub(crate) async fn flush_into(
        &self,
        outcome: &mut FlushOutcome,
    ) -> Result<(), WyrdQueueError> {
        self.send_outbox(outcome).await?;
        let sealed = self.seal();
        self.send_outbox(outcome).await?;
        sealed
    }

    /// Seals and sends all currently available work, moving rather than
    /// cloning each payload.
    ///
    /// # Errors
    ///
    /// Returns queue backpressure, serialization, terminal sink, or ambiguous
    /// transport errors. Retryable sink errors retain the original sealed owner.
    pub async fn seal_and_send(&self) -> Result<FlushOutcome, WyrdQueueError> {
        let mut outcome = FlushOutcome::default();
        self.flush_into(&mut outcome).await?;
        Ok(outcome)
    }
}

#[async_trait::async_trait]
impl Flushable for RecordQueue {
    async fn flush(&self) -> Result<usize, WyrdQueueError> {
        self.seal_and_send()
            .await
            .map(|outcome| outcome.rows_flushed)
    }
}

/// Prepares one charged frame from the leading rows of `rows` candidate
/// rows, returning how many it took and the frame with its charge.
///
/// This is the one frame preparation every sealed representation shares:
/// buffered rows, queued Arrow batches, and direct leading and verbatim
/// writes. In order, it
///
/// 1. takes one `limit` frame charge from the sealing headroom, so a frame
///    is refused for pressure before anything is concatenated or encoded;
/// 2. selects a leading candidate whose `body` (its [`body_bytes`]) fits
///    `limit`, halving from the whole run, so no oversized remainder is
///    ever built or encoded;
/// 3. builds that `candidate` and encodes it through the capped writer,
///    halving again only when the encoded frame is too large; and
/// 4. shrinks the charge to the frame's retained capacity and counts it as
///    one live batch, so it follows the frame through settlement and retry.
///
/// With `subdivide` false the whole run is the only candidate, so a
/// verbatim write is never split. The candidate and the encoder's scratch
/// are dropped before this returns, so they never outlive preparation into
/// a transport wait; they are bounded by the candidate rather than charged.
/// Division happens only before anything is sent, and always at the front,
/// so order is kept and the rest can be framed next.
///
/// # Errors
///
/// Returns [`WyrdQueueError::Backpressure`] when the frame charge does not
/// fit, [`WyrdQueueError::PayloadTooLarge`] when no allowed candidate fits
/// `limit`, and the candidate's or encoder's
/// [`WyrdQueueError::SchemaParse`] without subdividing.
pub(crate) fn prepare_frame<B: std::borrow::Borrow<RecordBatch>>(
    budget: &ClientByteBudget,
    limit: usize,
    rows: usize,
    subdivide: bool,
    body: impl Fn(usize) -> usize,
    candidate: impl Fn(usize) -> Result<B, WyrdQueueError>,
) -> Result<(usize, OwnedIpcBytes<ClientByteGuard>), WyrdQueueError> {
    let charge = budget.reserve_sealing(limit)?;
    let mut take = rows;
    loop {
        let encoded = if body(take) > limit {
            Err(WyrdQueueError::PayloadTooLarge)
        } else {
            encode_ipc(candidate(take)?.borrow(), limit)
        };
        match encoded {
            Ok(frame) => {
                let charge = charge.resize(frame.capacity()).attach_batch();
                return Ok((take, OwnedIpcBytes::new(frame, charge)));
            }
            Err(WyrdQueueError::PayloadTooLarge) if subdivide && take > 1 => take /= 2,
            Err(error) => return Err(error),
        }
    }
}

/// Derives deterministic equal jitter from a stable batch and attempt number.
///
/// The exponential ceiling starts at 10 ms and caps at one second. The stable
/// mixer chooses within the inclusive upper half of that ceiling, avoiding
/// global randomness while preventing every retained batch from retrying in
/// lockstep.
#[must_use]
pub(crate) fn retry_backoff(batch_id: [u8; 16], attempt: u32) -> Duration {
    let shift = attempt.min(63);
    let ceiling = RETRY_BACKOFF_INITIAL_MS
        .checked_shl(shift)
        .unwrap_or(u64::MAX)
        .min(RETRY_BACKOFF_MAX_MS);
    let floor = ceiling / 2;
    let mut mixed = u64::from(attempt).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for byte in batch_id {
        mixed ^= u64::from(byte);
        mixed = mixed.wrapping_mul(0x100_0000_01b3);
    }
    Duration::from_millis(floor + mixed % (ceiling - floor + 1))
}

/// The heap bytes one producer context owns, charged to the client budget
/// by its [`ProducerTrace`].
pub(crate) fn context_bytes(trace: &TraceContext) -> usize {
    trace.trace_id.len() + trace.span_id.len() + trace.trace_state.len()
}

/// The first [`MAX_PRODUCER_TRACES`] distinct producer contexts of `rows`,
/// by `(trace_id, span_id)`, in row-admission order.
///
/// Rows without a context add nothing, and contexts past the bound are
/// ignored. Each selected context is shared with its rows, not copied.
fn producer_traces(rows: &[Row]) -> Vec<Arc<ProducerTrace>> {
    let mut traces: Vec<Arc<ProducerTrace>> = Vec::new();
    for trace in rows.iter().filter_map(|row| row.trace.as_ref()) {
        if traces.len() == MAX_PRODUCER_TRACES {
            break;
        }
        let context = trace.context();
        if !traces.iter().any(|seen| {
            seen.context().trace_id == context.trace_id && seen.context().span_id == context.span_id
        }) {
            traces.push(Arc::clone(trace));
        }
    }
    traces
}

#[cfg(test)]
mod tests {
    //! Settlement tests for sealing, splitting, and restoration.

    use std::io::Cursor;

    use arrow::array::Int64Array;
    use arrow::ipc::reader::StreamReader;
    use arrow_schema::{DataType, Field, Schema};

    use super::*;
    use wyrd_spec::vala::ids::RunId;

    use crate::bounded_arrow::body_bytes;

    use crate::RowPreflight;
    use crate::sealed_sender::{SealedBatchSender, encode_ipc};
    use crate::sink::MockSink;
    use wyrd_spec::vala::ids::TableVersion;

    /// The preflight over the one-column `id` user schema the tests stage.
    fn preflight() -> RowPreflight {
        RowPreflight::new(&Schema::new(vec![Field::new("id", DataType::Int64, false)]))
    }

    /// The prepared-row output schema a test queue concatenates over.
    fn output_schema() -> SchemaRef {
        Arc::clone(preflight().output_schema())
    }

    /// Builds one prepared, charged queue row for a split-settlement test.
    ///
    /// # Panics
    ///
    /// Panics when the row does not prepare or its charge does not fit.
    fn row(budget: &ClientByteBudget, id: i64) -> Row {
        let card = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b22"
            .parse()
            .expect("valid test card uid");
        let (batch, bytes) = preflight()
            .prepare(&[format!(r#"{{"id":{id}}}"#)], Some(&card), None)
            .expect("row prepares")
            .into_parts();
        Row {
            _guard: Arc::new(budget.reserve(bytes).expect("row bytes fit")),
            bytes,
            batch,
            trace: None,
        }
    }

    /// Reads user IDs from an ordered sequence of IPC receipts.
    fn receipt_ids(receipts: &[crate::sink::BatchReceipt]) -> Vec<i64> {
        receipts
            .iter()
            .flat_map(|receipt| {
                StreamReader::try_new(Cursor::new(&receipt.bytes), None)
                    .expect("receipt is valid IPC")
                    .flat_map(|batch| {
                        let batch = batch.expect("receipt batch decodes");
                        let ids = batch
                            .column(0)
                            .as_any()
                            .downcast_ref::<Int64Array>()
                            .expect("id column is int64");
                        (0..ids.len())
                            .map(|index| ids.value(index))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Seals `batch`, admitted with its array reservation, through a fresh
    /// queue over a `budget_bytes` handle and `max_message_bytes` ceiling,
    /// returning the result, dropped rows, published batches, and the bytes
    /// still reserved once the queue is gone.
    ///
    /// # Panics
    ///
    /// Panics when the budget cannot admit the batch's arrays.
    async fn seal(
        batch: &RecordBatch,
        budget_bytes: usize,
        max_message_bytes: usize,
    ) -> (Result<(), WyrdQueueError>, u64, usize, usize) {
        let budget = ClientByteBudget::new(budget_bytes);
        let sink = Arc::new(MockSink::new());
        let counters = Arc::new(Counters::default());
        let queue = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            batch.schema(),
            sink.clone(),
            QueueConfig {
                max_message_bytes,
                ..QueueConfig::default()
            },
            budget.clone(),
            counters.clone(),
        );
        let owned = OwnedBatch {
            guard: budget
                .reserve(batch.get_array_memory_size())
                .expect("the arrays are admitted"),
            batch: batch.clone(),
            request_id: None,
        };
        let result = match queue.place(Entry::Batch(owned)) {
            Ok(()) => queue.send_outbox(&mut FlushOutcome::default()).await,
            Err(error) => Err(error),
        };
        drop(queue);
        (
            result,
            counters.dropped.load(Ordering::Acquire),
            sink.received().len(),
            budget.used_bytes(),
        )
    }

    /// For a long and a schema-heavy wide batch, sealing reserves the arrays
    /// plus the message ceiling before encoding: a near-ceiling budget seals,
    /// one byte less refuses before the encoder allocates, and an encoding
    /// past the ceiling stops at it. Each refusal settles the rows once and
    /// every outcome releases all bytes.
    #[tokio::test]
    async fn arrow_sealing_reserves_the_encoding_overlap_first() {
        let long = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from_iter_values(0..1024)) as arrow::array::ArrayRef,
        )])
        .expect("long batch builds");
        let wide = RecordBatch::try_from_iter((0..256).map(|column| {
            (
                format!("column_with_a_long_descriptive_name_{column}"),
                Arc::new(Int64Array::from(vec![column])) as arrow::array::ArrayRef,
            )
        }))
        .expect("wide batch builds");
        for batch in [long, wide] {
            let rows = batch.num_rows() as u64;
            let arrays = batch.get_array_memory_size();
            let frame = encode_ipc(&batch, usize::MAX)
                .expect("unbounded encoding")
                .len();
            let near = seal(&batch, arrays + frame, frame).await;
            assert!(near.0.is_ok(), "{:?}", near.0);
            assert_eq!((near.1, near.2, near.3), (0, 1, 0));
            let short = seal(&batch, arrays + frame - 1, frame).await;
            assert!(matches!(short.0, Err(WyrdQueueError::Backpressure)));
            assert_eq!((short.1, short.2, short.3), (rows, 0, 0));
            let oversized = seal(&batch, QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT, frame - 1).await;
            assert!(matches!(oversized.0, Err(WyrdQueueError::PayloadTooLarge)));
            assert_eq!((oversized.1, oversized.2, oversized.3), (rows, 0, 0));
        }

        // A direct write takes its frame charge from the sealing headroom
        // before preparing anything: with ordinary admission saturated it
        // still seals, and with no room for a frame it is refused for
        // pressure even when its input could never fit a frame.
        let batch = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from_iter_values(0..64)) as arrow::array::ArrayRef,
        )])
        .expect("direct batch builds");
        let config = QueueConfig {
            max_message_bytes: 4096,
            client_byte_limit_bytes: 8192,
            ..QueueConfig::default()
        };
        let budget = ClientByteBudget::for_config(&config);
        let sink = Arc::new(MockSink::new());
        let sender = SealedBatchSender::new(sink.clone(), budget.clone(), config);
        let admission = budget
            .reserve(budget.admission_limit())
            .expect("ordinary admission saturates");
        sender
            .send("events", TableVersion::INITIAL, &batch)
            .await
            .expect("a verbatim write seals from the headroom");
        sender
            .send_leading("events", TableVersion::INITIAL, &batch)
            .await
            .expect("a leading write seals from the headroom");
        let headroom = budget
            .reserve_sealing(config.max_message_bytes)
            .expect("the headroom is free again");
        let oversized = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from_iter_values(0..4096)) as arrow::array::ArrayRef,
        )])
        .expect("oversized batch builds");
        for leading in [false, true] {
            let refused = if leading {
                sender
                    .send_leading("events", TableVersion::INITIAL, &oversized)
                    .await
            } else {
                sender
                    .send("events", TableVersion::INITIAL, &oversized)
                    .await
            };
            assert!(
                matches!(refused, Err(WyrdQueueError::Backpressure)),
                "no frame charge refuses before encoding: {refused:?}"
            );
        }
        drop((admission, headroom));
        assert!(
            matches!(
                sender
                    .send("events", TableVersion::INITIAL, &oversized)
                    .await,
                Err(WyrdQueueError::PayloadTooLarge)
            ),
            "a verbatim write is never subdivided"
        );
        assert_eq!(sink.received().len(), 2);
        assert_eq!(budget.used_bytes(), 0);

        // The candidate bound counts the validity the writer synthesizes, only
        // the selected values of a nonzero-offset slice, and only the child
        // range a list row selects, however large its retained child.
        let flat = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from_iter_values(0..4096)) as arrow::array::ArrayRef,
        )])
        .expect("flat batch builds");
        assert_eq!(body_bytes(&flat), 4096 * 8 + 4096 / 8);
        let strings = RecordBatch::try_from_iter([(
            "s",
            Arc::new(arrow::array::StringArray::from(vec![
                "x".repeat(1000),
                "ab".to_owned(),
                "c".to_owned(),
            ])) as arrow::array::ArrayRef,
        )])
        .expect("string batch builds");
        assert_eq!(body_bytes(&strings.slice(1, 2)), 1 + 3 * 4 + 3);
        let lists = RecordBatch::try_from_iter([(
            "l",
            Arc::new(arrow::array::ListArray::from_iter_primitive::<
                arrow::datatypes::Int64Type,
                _,
                _,
            >(vec![
                Some(vec![Some(1)]),
                Some((0..100_000).map(Some).collect::<Vec<_>>()),
            ])) as arrow::array::ArrayRef,
        )])
        .expect("list batch builds");
        let small = lists.slice(0, 1);
        assert_eq!(body_bytes(&small), 1 + 2 * 4 + (1 + 8));
        assert!(
            crate::retained_bytes(&small).expect("sized") > 100_000 * 8,
            "the retained child is large"
        );
        let structs = RecordBatch::try_from_iter([(
            "st",
            Arc::new(arrow::array::StructArray::from(vec![(
                Arc::new(Field::new("v", DataType::Int64, false)),
                Arc::new(Int64Array::from_iter_values(0..100)) as arrow::array::ArrayRef,
            )])) as arrow::array::ArrayRef,
        )])
        .expect("struct batch builds");
        assert_eq!(body_bytes(&structs.slice(10, 16)), 2 + (2 + 16 * 8));
        let sink = Arc::new(MockSink::new());
        let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let sender = SealedBatchSender::new(
            sink.clone(),
            budget.clone(),
            QueueConfig {
                max_message_bytes: 4096,
                ..QueueConfig::default()
            },
        );
        let ack = sender
            .send_leading("events", TableVersion::INITIAL, &lists)
            .await
            .expect("a small nested row over a large child still fits");
        assert_eq!(ack.rows, 1);

        // Preparation charges the frame before building any candidate, builds
        // only candidates whose body fits, and keeps the frame's retained
        // capacity charged until the frame drops.
        let built = std::cell::RefCell::new(Vec::new());
        let refused = ClientByteBudget::new(4095);
        let none = prepare_frame(
            &refused,
            4096,
            4096,
            true,
            |rows| body_bytes(&flat.slice(0, rows)),
            |rows| {
                built.borrow_mut().push(rows);
                Ok(flat.slice(0, rows))
            },
        );
        assert!(matches!(none, Err(WyrdQueueError::Backpressure)));
        assert!(
            built.borrow().is_empty(),
            "nothing is built without a charge"
        );
        let (rows, frame) = prepare_frame(
            &budget,
            4096,
            4096,
            true,
            |rows| body_bytes(&flat.slice(0, rows)),
            |rows| {
                built.borrow_mut().push(rows);
                Ok(flat.slice(0, rows))
            },
        )
        .expect("a leading candidate fits");
        assert!(
            built
                .borrow()
                .iter()
                .all(|&rows| body_bytes(&flat.slice(0, rows)) <= 4096)
        );
        assert_eq!(built.borrow().last(), Some(&rows));
        assert!(budget.used_bytes() >= frame.bytes().len() && budget.used_bytes() <= 4096);
        assert_eq!(budget.metrics().live_batches, 1);
        drop(frame);
        assert_eq!((budget.used_bytes(), budget.metrics().live_batches), (0, 0));
    }

    /// Aggregate oversize bisects left-first and preserves every row exactly
    /// once; a single row too large to frame is the one counted loss.
    #[tokio::test]
    async fn oversize_split_preserves_rows() {
        let schema = output_schema();
        let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let sink = Arc::new(MockSink::new());
        let counters = Arc::new(Counters::default());
        let probe = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            schema.clone(),
            sink.clone(),
            QueueConfig::default(),
            budget.clone(),
            counters.clone(),
        );
        let singleton_bytes = encode_ipc(
            &probe.concat(&[row(&budget, 1)]).expect("singleton builds"),
            usize::MAX,
        )
        .expect("singleton encodes")
        .len();
        let aggregate_rows = (1..=4).map(|id| row(&budget, id)).collect::<Vec<_>>();
        let aggregate_bytes = encode_ipc(
            &probe.concat(&aggregate_rows).expect("aggregate builds"),
            usize::MAX,
        )
        .expect("aggregate encodes")
        .len();
        drop(aggregate_rows);
        assert!(aggregate_bytes > singleton_bytes);
        drop(probe);

        let queue = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            schema,
            sink.clone(),
            QueueConfig {
                max_message_bytes: singleton_bytes,
                ..QueueConfig::default()
            },
            budget,
            counters,
        );
        for id in 1..=4 {
            queue.push(row(&queue.budget, id));
        }
        let full = queue
            .budget
            .reserve(queue.budget.admission_limit() - queue.budget.used_bytes())
            .expect("the budget saturates");
        assert!(matches!(queue.seal(), Err(WyrdQueueError::Backpressure)));
        assert_eq!(queue.staging_len(), 4, "refused rows are restored");
        assert!(
            sink.received().is_empty(),
            "nothing is framed without a charge"
        );
        drop(full);
        let outcome = queue.seal_and_send().await.expect("split leaves settle");
        assert_eq!(outcome.rows_flushed, 4);
        assert_eq!(receipt_ids(&sink.received()), vec![1, 2, 3, 4]);
        assert_eq!(queue.counters.dropped.load(Ordering::Acquire), 0);

        let poison_sink = Arc::new(MockSink::new());
        let poison_budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let poison_counters = Arc::new(Counters::default());
        let poison_queue = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            queue.schema.clone(),
            poison_sink.clone(),
            QueueConfig {
                max_message_bytes: singleton_bytes,
                ..QueueConfig::default()
            },
            poison_budget.clone(),
            poison_counters.clone(),
        );
        poison_queue.push(row(&poison_budget, 1));
        let (batch, bytes) = preflight()
            .prepare(
                &[r#"{"id":2}"#],
                None,
                Some(&RunId::from_string("r".repeat(4096))),
            )
            .expect("an oversized row still prepares")
            .into_parts();
        poison_queue.push(Row {
            _guard: Arc::new(poison_budget.reserve(bytes).expect("row bytes fit")),
            bytes,
            batch,
            trace: None,
        });
        poison_queue.push(row(&poison_budget, 3));
        assert!(matches!(
            poison_queue.seal_and_send().await,
            Err(WyrdQueueError::PayloadTooLarge)
        ));
        assert_eq!(receipt_ids(&poison_sink.received()), vec![1]);
        assert_eq!(poison_queue.staging_len(), 1, "later row restored");
        assert_eq!(poison_counters.dropped.load(Ordering::Acquire), 1);
        poison_queue
            .seal_and_send()
            .await
            .expect("restored later row settles");
        assert_eq!(receipt_ids(&poison_sink.received()), vec![1, 3]);

        // A caller-built Arrow batch over the ceiling is divided by the same
        // policy, before anything of it is sent: each leading slice is its own
        // frame, rows keep their order, and every byte is released. A first
        // row that cannot fit alone is refused with nothing sent.
        let rows = |payloads: &[usize]| {
            RecordBatch::try_from_iter([
                (
                    "id",
                    Arc::new(Int64Array::from_iter_values(
                        (1..=payloads.len()).map(|id| i64::try_from(id).expect("few rows")),
                    )) as arrow::array::ArrayRef,
                ),
                (
                    "payload",
                    Arc::new(arrow::array::StringArray::from_iter_values(
                        payloads.iter().map(|&bytes| "x".repeat(bytes)),
                    )),
                ),
            ])
            .expect("arrow rows build")
        };
        let batch = rows(&[1024; 4]);
        let one_row = encode_ipc(&batch.slice(0, 1), usize::MAX)
            .expect("one row encodes")
            .len();
        let arrow_sink = Arc::new(MockSink::new());
        let arrow_budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let sender = SealedBatchSender::new(
            arrow_sink.clone(),
            arrow_budget.clone(),
            QueueConfig {
                max_message_bytes: one_row,
                ..QueueConfig::default()
            },
        );
        let mut sent = 0;
        while sent < batch.num_rows() {
            let ack = sender
                .send_leading(
                    "events",
                    TableVersion::INITIAL,
                    &batch.slice(sent, batch.num_rows() - sent),
                )
                .await
                .expect("each leading slice fits");
            assert_eq!(ack.rows, 1, "one row fits the ceiling");
            sent += 1;
        }
        assert_eq!(receipt_ids(&arrow_sink.received()), vec![1, 2, 3, 4]);
        assert_eq!(arrow_budget.used_bytes(), 0);
        assert!(matches!(
            sender
                .send_leading("events", TableVersion::INITIAL, &rows(&[4096, 1]))
                .await,
            Err(WyrdQueueError::PayloadTooLarge)
        ));
        assert_eq!(
            arrow_sink.received().len(),
            4,
            "the refused row is never sent"
        );
        assert_eq!(arrow_budget.used_bytes(), 0);
    }

    /// A fixed identity produces the exact deterministic sequence through the
    /// one-second cap, and an ambiguous send is retained with its first
    /// backoff as its due time.
    #[tokio::test]
    async fn retained_retry_backoff_is_deterministic_and_capped() {
        let delays = (0..12)
            .map(|attempt| {
                u64::try_from(retry_backoff([0; 16], attempt).as_millis())
                    .expect("backoff is capped at one second")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            delays,
            vec![5, 15, 27, 47, 157, 293, 358, 975, 692, 910, 627, 796]
        );
        for (attempt, delay) in delays.iter().enumerate() {
            let ceiling = 10_u64
                .checked_shl(u32::try_from(attempt).expect("twelve attempts").min(63))
                .unwrap_or(u64::MAX)
                .min(1_000);
            assert!(*delay >= ceiling / 2);
            assert!(*delay <= ceiling);
        }

        let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let sink = Arc::new(MockSink::new());
        sink.fail_next(1);
        let queue = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            output_schema(),
            sink.clone(),
            QueueConfig::default(),
            budget.clone(),
            Arc::new(Counters::default()),
        );
        queue.push(row(&budget, 1));
        let before = Instant::now();
        assert!(queue.seal_and_send().await.is_err());
        let after = Instant::now();
        let backoff = retry_backoff(sink.attempted()[0], 0);
        let due = queue
            .next_retry_due()
            .expect("the ambiguous batch is retained");
        assert!(due >= before + backoff && due <= after + backoff);
        assert_eq!(budget.metrics().retry_entries, 1);
    }

    /// A retained batch is started only when it was due by the caller's
    /// cutoff: once its retry settles ambiguously again, the same cutoff no
    /// longer starts it even after its new backoff elapses, so a drain pass
    /// that holds its start instant attempts each retained batch once and
    /// cannot be kept open by batches re-arming one another.
    ///
    /// # Panics
    ///
    /// Panics when the batch is not retained after an ambiguous attempt, the
    /// held cutoff restarts it, or a later cutoff does not.
    #[tokio::test(start_paused = true)]
    async fn a_held_cutoff_starts_each_retained_batch_once() {
        let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let sink = Arc::new(MockSink::new());
        let queue = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            output_schema(),
            sink.clone(),
            QueueConfig::default(),
            budget.clone(),
            Arc::new(Counters::default()),
        );
        queue
            .place(Entry::Rows(vec![row(&budget, 1)]))
            .expect("row staged");
        queue.seal().expect("row sealed");
        sink.fail_next(2);

        let first = queue.start(Instant::now()).expect("the fresh batch starts");
        queue.settle(first.await, &mut FlushOutcome::default());
        let due = queue.next_retry_due().expect("the ambiguity is retained");
        tokio::time::advance(due - Instant::now()).await;

        let cutoff = Instant::now();
        let retry = queue.start(cutoff).expect("the due batch starts once");
        queue.settle(retry.await, &mut FlushOutcome::default());
        let due = queue.next_retry_due().expect("the retry is retained again");
        tokio::time::advance(due - Instant::now()).await;

        assert!(
            queue.start(cutoff).is_none(),
            "the held cutoff does not restart a batch re-retained after it"
        );
        let resend = queue
            .start(Instant::now())
            .expect("a later pass retries the batch");
        queue.settle(resend.await, &mut FlushOutcome::default());
        assert_eq!(sink.attempted().len(), 3);
    }

    /// A producer context with distinct trace and span ids for `n`.
    fn trace(n: u8) -> TraceContext {
        TraceContext {
            trace_id: format!("{:032x}", u128::from(n) + 1),
            span_id: format!("{:016x}", u64::from(n) + 1),
            trace_flags: 1,
            trace_state: String::new(),
        }
    }

    /// A queue row admitted under `context`, or under none.
    ///
    /// # Panics
    ///
    /// Panics when the row or its context charge does not fit.
    fn traced_row(budget: &ClientByteBudget, id: i64, context: Option<TraceContext>) -> Row {
        Row {
            trace: context.map(|context| {
                Arc::new(ProducerTrace::charged(budget, context).expect("context bytes fit"))
            }),
            ..row(budget, id)
        }
    }

    /// A seal keeps the first 32 distinct producer contexts in row-admission
    /// order: a repeated context and a context-free row add nothing, and
    /// contexts past the bound are ignored and release their charge with
    /// their rows.
    #[test]
    fn seal_keeps_the_first_distinct_producer_contexts_in_order() {
        let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let mut rows = vec![
            traced_row(&budget, 1, Some(trace(0))),
            traced_row(&budget, 2, None),
            traced_row(&budget, 3, Some(trace(1))),
            traced_row(&budget, 4, Some(trace(0))),
        ];
        rows.extend((2..40).map(|n| traced_row(&budget, i64::from(n), Some(trace(n)))));
        let kept = producer_traces(&rows);
        assert_eq!(kept.len(), MAX_PRODUCER_TRACES);
        assert_eq!(
            kept.iter()
                .map(|kept| kept.context().clone())
                .collect::<Vec<_>>(),
            (0..32).map(trace).collect::<Vec<_>>()
        );
        assert!(
            producer_traces(&[traced_row(&budget, 1, None)]).is_empty(),
            "a context-free row adds nothing"
        );
        drop(rows);
        assert_eq!(
            budget.used_bytes(),
            kept.iter()
                .map(|kept| context_bytes(kept.context()))
                .sum::<usize>(),
            "only the selected contexts stay charged once their rows release"
        );
    }

    /// Every attempt of one sealed batch, including the resend after an
    /// ambiguous settlement, carries byte-identical producer contexts.
    ///
    /// # Panics
    ///
    /// Panics when the batch is not retained after the ambiguity or an
    /// attempt's contexts differ.
    #[tokio::test(start_paused = true)]
    async fn an_ambiguous_retry_resends_the_same_producer_contexts() {
        let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
        let sink = Arc::new(MockSink::new());
        let queue = RecordQueue::new(
            "events".to_owned(),
            wyrd_spec::vala::ids::TableVersion::INITIAL,
            output_schema(),
            sink.clone(),
            QueueConfig::default(),
            budget.clone(),
            Arc::new(Counters::default()),
        );
        queue
            .place(Entry::Rows(vec![
                traced_row(&budget, 1, Some(trace(7))),
                traced_row(&budget, 2, Some(trace(3))),
            ]))
            .expect("rows staged");
        queue.seal().expect("rows sealed");
        sink.fail_next(1);

        let first = queue.start(Instant::now()).expect("the fresh batch starts");
        queue.settle(first.await, &mut FlushOutcome::default());
        let due = queue.next_retry_due().expect("the ambiguity is retained");
        tokio::time::advance(due - Instant::now()).await;
        let retry = queue.start(Instant::now()).expect("the due batch starts");
        queue.settle(retry.await, &mut FlushOutcome::default());

        let attempts = sink.attempted_traces();
        assert_eq!(attempts, vec![vec![trace(7), trace(3)]; 2]);
        assert_eq!(sink.received()[0].producer_traces, attempts[0]);

        // A leading Arrow slice resends its one sealed identity on doubt too.
        let arrow_sink = Arc::new(MockSink::new());
        let sender =
            SealedBatchSender::new(arrow_sink.clone(), budget.clone(), QueueConfig::default());
        let batch = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from_iter_values(0..3)) as arrow::array::ArrayRef,
        )])
        .expect("arrow rows build");
        arrow_sink.fail_next(1);
        let ack = sender
            .send_leading("events", TableVersion::INITIAL, &batch)
            .await
            .expect("the resend settles");
        let attempted = arrow_sink.attempted();
        assert_eq!((attempted.len(), attempted[0]), (2, attempted[1]));
        assert_eq!((ack.batch_id, ack.rows), (attempted[0], 3));
    }
}
