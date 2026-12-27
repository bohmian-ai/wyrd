//! Test-only faults injected between the result writer and Scribe.
//!
//! [`PublicationFault`] wraps the pod's real Scribe in a decorator the
//! runtime's result outbox writes through, so a runtime test can lose or hold
//! the acknowledgement of one table's batch, settle the outbox, and observe
//! every batch it submitted.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use bifrost_oracle::catalog::{TableRef, TableUid};
use bifrost_oracle::contracts::{FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
use wyrd_runtime::outbox::OutboxLimits;
use wyrd_spec::DataTenantId;
use wyrd_sql::WyrdPostgres;

use wyrd_server_outbox::{ScribeOutbox, ScribeSink, payload_ipc};

/// One-shot faults on result writes, plus a record of every submitted batch.
///
/// `lose_ack_next` lets Scribe durably accept one table's batch and then
/// reports it busy, so the outbox must resend the identical batch;
/// `reject_next` refuses one table's next batch terminally without
/// forwarding it; `hold_next` keeps one table's next batch from Scribe until
/// released, and `hold_reply_next` keeps its acknowledgement instead, once
/// Scribe stored it. Each of those fires once. `withhold_after` acknowledges
/// one table's later batches without storing them, as storage that lost sight
/// of durable rows does, until `restore`. `interrupt` makes Scribe unavailable
/// for every table until `resume`.
#[derive(Clone, Default)]
pub struct PublicationFault {
    /// One-shot lost acknowledgement after this table's durable batch.
    lose_ack_on: Arc<Mutex<Option<String>>>,
    /// One-shot terminal refusal of this table's next batch.
    reject_on: Arc<Mutex<Option<String>>>,
    /// One-shot hold before this table's next batch reaches Scribe.
    hold_on: Arc<Mutex<Option<(String, Hold)>>>,
    /// One-shot hold of the acknowledgement of this table's next stored batch.
    hold_reply_on: Arc<Mutex<Option<(String, Hold)>>>,
    /// Whether every batch is refused as busy, unforwarded.
    interrupted: Arc<AtomicBool>,
    /// The table whose batches are withheld, and those batches.
    withheld: Arc<Mutex<Withheld>>,
    /// Every batch submitted, in submission order.
    sent: Arc<Mutex<Vec<SentBatch>>>,
    /// Most writes the composed outbox admits; the default limit when `None`.
    capacity: Option<usize>,
    /// The result outbox the runtime writes through, once composed.
    outbox: Arc<OnceLock<Arc<ScribeOutbox>>>,
}

/// Batches acknowledged to their writer and kept from Scribe.
#[derive(Default)]
struct Withheld {
    /// The table and how many more of its batches are still forwarded.
    armed: Option<(String, usize)>,
    /// The batches kept, in submission order.
    frames: Vec<ScribeIngressFrame>,
}

/// One result batch exactly as the writer submitted it to Scribe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentBatch {
    /// Fully qualified destination table.
    pub table: String,
    /// The batch ID Scribe deduplicates on.
    pub batch_id: uuid::Uuid,
    /// The batch's rows as one Arrow IPC stream: the stream it carried, or
    /// its in-process rows encoded.
    pub bytes: Vec<u8>,
}

impl PublicationFault {
    /// Faults on an outbox that admits at most `capacity` writes, as
    /// `scribe.outbox_capacity` bounds a server's own.
    #[must_use]
    pub fn bounded(capacity: usize) -> Self {
        Self {
            capacity: Some(capacity),
            ..Self::default()
        }
    }

    /// Report the next durably accepted batch for `table` as busy.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    pub fn lose_ack_next(&self, table: &str) {
        *self.lose_ack_on.lock().expect("fault lock") = Some(table.to_owned());
    }

    /// Refuse the next batch for `table` terminally, as Scribe refuses a
    /// batch it cannot admit, without forwarding it.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    pub fn reject_next(&self, table: &str) {
        *self.reject_on.lock().expect("fault lock") = Some(table.to_owned());
    }

    /// Hold the next batch for `table` before it reaches Scribe until the
    /// returned [`Hold`] is released.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    pub fn hold_next(&self, table: &str) -> Hold {
        let hold = Hold::default();
        *self.hold_on.lock().expect("fault lock") = Some((table.to_owned(), hold.clone()));
        hold
    }

    /// Hold the acknowledgement of the next batch for `table`, once Scribe
    /// stored it, until the returned [`Hold`] is released.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    pub fn hold_reply_next(&self, table: &str) -> Hold {
        let hold = Hold::default();
        *self.hold_reply_on.lock().expect("fault lock") = Some((table.to_owned(), hold.clone()));
        hold
    }

    /// Refuse every batch as busy, storing none, until [`Self::resume`].
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::SeqCst);
    }

    /// Accept batches again after [`Self::interrupt`].
    pub fn resume(&self) {
        self.interrupted.store(false, Ordering::SeqCst);
    }

    /// Forward the next `forwarded` batches of `table`, then acknowledge its
    /// later ones without storing them until [`Self::restore`].
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    pub fn withhold_after(&self, table: &str, forwarded: usize) {
        self.withheld.lock().expect("fault lock").armed = Some((table.to_owned(), forwarded));
    }

    /// Stop withholding, store the withheld batches in `scribe` in submission
    /// order except the last `kept`, and return how many were stored. The
    /// kept ones are stored by a later call.
    ///
    /// # Errors
    /// Returns the refusal of the first batch `scribe` does not accept.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    pub async fn restore(&self, scribe: &dyn Scribe, kept: usize) -> Result<usize, ScribeError> {
        let frames = {
            let mut withheld = self.withheld.lock().expect("fault lock");
            withheld.armed = None;
            let stored = withheld.frames.len().saturating_sub(kept);
            withheld.frames.drain(..stored).collect::<Vec<_>>()
        };
        let stored = frames.len();
        for frame in frames {
            scribe.ingest_frame(frame).await?;
        }
        Ok(stored)
    }

    /// Whether the next batch of `table` is withheld, counting it against
    /// those still forwarded.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    fn withholds(&self, table: &str) -> bool {
        match &mut self.withheld.lock().expect("fault lock").armed {
            Some((armed, 0)) => armed == table,
            Some((armed, forwarded)) if armed == table => {
                *forwarded -= 1;
                false
            }
            _ => false,
        }
    }

    /// Keep `frame` and acknowledge it as if it were stored.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    fn keep(&self, frame: ScribeIngressFrame) -> FrameAdmission {
        let admission = FrameAdmission {
            batch_id: frame.batch_id,
            rows_accepted: 1,
            receipt_micros: chrono::Utc::now().timestamp_micros(),
            first_commit: true,
        };
        let mut withheld = self.withheld.lock().expect("fault lock");
        withheld.frames.push(frame);
        admission
    }

    /// Every batch submitted once everything staged so far is written, in
    /// submission order.
    ///
    /// Settles the composed result outbox for up to thirty seconds first, so
    /// a run that completed after staging has its batches recorded.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned or staged results stay
    /// unwritten past the wait.
    pub async fn sent(&self) -> Vec<SentBatch> {
        if let Some(outbox) = self.outbox.get() {
            let left = outbox
                .settle(Instant::now() + Duration::from_secs(30))
                .await;
            assert_eq!(left, 0, "staged results are written");
        }
        self.sent_so_far()
    }

    /// Every batch submitted so far, in submission order, whatever is still
    /// staged, held or refused.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    #[must_use]
    pub fn sent_so_far(&self) -> Vec<SentBatch> {
        self.sent.lock().expect("fault lock").clone()
    }

    /// The result outbox a composed runtime writes through, once one is
    /// composed, so a test can hold its capacity while the server's own
    /// outbox stays free.
    #[must_use]
    pub fn composed_outbox(&self) -> Option<Arc<ScribeOutbox>> {
        self.outbox.get().cloned()
    }

    /// The result outbox writing through these faults to `inner` and
    /// recording grouped activity through `groups`, created on first use and
    /// shared by every later caller.
    ///
    /// The outbox's writer starts on the shared Wyrd runtime, like every
    /// server owner, so a test server's teardown can still drive and cancel
    /// its in-flight writes after the test's own runtime stops polling.
    pub(crate) fn outbox(&self, inner: Arc<dyn Scribe>, groups: WyrdPostgres) -> Arc<ScribeOutbox> {
        let fault = self.clone();
        Arc::clone(self.outbox.get_or_init(move || {
            let _shared = wyrd_runtime::runtime().enter();
            let limits = OutboxLimits {
                items: fault.capacity.unwrap_or(ScribeSink::DEFAULT_LIMITS.items),
                ..ScribeSink::DEFAULT_LIMITS
            };
            let scribe = Arc::new(FaultScribe { inner, fault });
            ScribeSink::bounded_local_outbox(scribe, Some(groups), limits)
        }))
    }
}

/// One held step: [`arrived`](Self::arrived) once the work reaches it, and
/// continued once [`release`](Self::release)d.
#[derive(Clone, Default)]
pub struct Hold {
    /// Cancelled once the held work reaches the step.
    arrived: CancellationToken,
    /// Cancelled to continue the held work.
    released: CancellationToken,
}

impl Hold {
    /// Wait until the held work reaches the step.
    pub async fn arrived(&self) {
        self.arrived.cancelled().await;
    }

    /// Continue the held work.
    pub fn release(&self) {
        self.released.cancel();
    }

    /// Report the held work arrived and wait until it is released.
    pub(crate) async fn wait(&self) {
        self.arrived.cancel();
        self.released.cancelled().await;
    }
}

/// Scribe decorator applying a [`PublicationFault`] to every submission.
pub(crate) struct FaultScribe {
    /// The pod's real Scribe.
    inner: Arc<dyn Scribe>,
    /// Shared fault state.
    fault: PublicationFault,
}

#[async_trait::async_trait]
impl Scribe for FaultScribe {
    /// Mirrors the real Scribe's readiness.
    fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    /// Record and forward `frame`, rejecting, withholding or holding it, or
    /// holding or losing its acknowledgement when armed.
    ///
    /// # Errors
    /// Returns `FingerprintMismatch` for an armed rejection, `IngestBusy` for
    /// an armed lost acknowledgement or while interrupted, and otherwise the
    /// real Scribe's outcome.
    ///
    /// # Panics
    /// Panics when the fault lock is poisoned.
    async fn ingest_frame(&self, frame: ScribeIngressFrame) -> Result<FrameAdmission, ScribeError> {
        let table = frame.table.fqn();
        self.fault.sent.lock().expect("fault lock").push(SentBatch {
            table: table.clone(),
            batch_id: frame.batch_id,
            bytes: payload_ipc(&frame.payload).to_vec(),
        });
        if self.fault.interrupted.load(Ordering::SeqCst) {
            return Err(ScribeError::IngestBusy { table });
        }
        if take_if(&self.fault.reject_on, &table) {
            return Err(ScribeError::FingerprintMismatch { table });
        }
        if self.fault.withholds(&table) {
            return Ok(self.fault.keep(frame));
        }
        if let Some(hold) = take_hold(&self.fault.hold_on, &table) {
            hold.wait().await;
        }
        let admission = self.inner.ingest_frame(frame).await?;
        if let Some(hold) = take_hold(&self.fault.hold_reply_on, &table) {
            hold.wait().await;
        }
        if take_if(&self.fault.lose_ack_on, &table) {
            return Err(ScribeError::IngestBusy { table });
        }
        Ok(admission)
    }

    /// Forwards table resolution to the real Scribe.
    ///
    /// # Errors
    /// Returns the real Scribe's resolution error.
    async fn resolve_write_table(
        &self,
        tenant: DataTenantId,
        table: &TableRef,
    ) -> Result<TableUid, ScribeError> {
        self.inner.resolve_write_table(tenant, table).await
    }
}

/// Clear `slot` and return its hold when it names `table`.
///
/// # Panics
/// Panics when the fault lock is poisoned.
fn take_hold(slot: &Mutex<Option<(String, Hold)>>, table: &str) -> Option<Hold> {
    let mut armed = slot.lock().expect("fault lock");
    armed
        .take_if(|(held, _)| held == table)
        .map(|(_, hold)| hold)
}

/// Clear `slot` and return true when it names `table`.
///
/// # Panics
/// Panics when the fault lock is poisoned.
fn take_if(slot: &Mutex<Option<String>>, table: &str) -> bool {
    let mut armed = slot.lock().expect("fault lock");
    if armed.as_deref() == Some(table) {
        *armed = None;
        return true;
    }
    false
}
