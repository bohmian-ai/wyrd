//! Bounded CPU execution lanes used by Scribe admission.

use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use arrow::array::{
    Array, ArrayRef, AsArray, FixedSizeBinaryBuilder, StringArray, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use futures_util::FutureExt as _;
use iceberg::spec::Schema as IcebergSchema;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use uuid::{ContextV7, Timestamp, Uuid};
use wyrd_runtime::resources::{Operation, Workload, WorkloadManager};

use crate::catalog::TenantTableBinding;
use crate::contracts::{IngressPayload, ScribeError, StampedAttribution};
use crate::resources::ScribeResources;
use crate::schema::fingerprint::SchemaFingerprint;
use crate::scribe::memtable::FrozenMemtable;
use crate::scribe::replay::ReplayedSealKey;
use crate::scribe::wal::{
    PreparedWalAppend, WalAppendResult, WalHandle, WalSegment, WalSegmentRef,
};
use crate::stream_identity::StreamIdentity;
use std::str::FromStr;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::ids::{CardUid, DataTenantId};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::managed_columns::{
    ACT_PRINCIPAL_ID, DEPLOYMENT_ENVIRONMENT, RUN_ID, SERVICE_NAME, SERVICE_VERSION,
    SUB_PRINCIPAL_ID, SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME, SUBJECT_VERSION,
    WORKLOAD_CARD_UID, WYRD_INGESTED_AT, WYRD_REQUEST_ID, WYRD_ROW_ID,
};

use crate::tables::managed_columns::{
    MANAGED_COLUMNS, ensure_managed_columns, is_managed_column, is_reserved_column,
};

#[cfg(test)]
const INGRESS_QUEUE_ITEMS: usize = 256;
#[cfg(test)]
const WAL_IO_QUEUE_ITEMS: usize = 256;

/// Publish both lane gauges at zero so the lane's series exist before any job.
///
/// A Prometheus gauge only appears in a render once a handle has been created
/// for its exact label set, so a lane that never received work would otherwise
/// leave a hole rather than a zero and be indistinguishable from a lane that is
/// absent. Called once per pool from its constructor, which is also the only
/// point at which the lane's occupancy is authoritatively zero.
fn register_lane_gauges(lane: &'static str) {
    metrics::gauge!("bifrost_scribe_lane_queued", "lane" => lane).increment(0.0);
    metrics::gauge!("bifrost_scribe_lane_active", "lane" => lane).increment(0.0);
}

/// Wait until a lane's outstanding-job counter reaches zero.
///
/// The wake edge is the `Notify::notify_waiters()` call a lane worker makes
/// immediately after decrementing `depth` on its terminal. That call wakes only
/// waiters that are *already registered*, and `Notify::notified()` does not
/// register a waiter until its future is first polled. Building the future,
/// observing a non-zero `depth`, and only then awaiting therefore drops any
/// notification published in between, parking the drain forever on a lane that
/// has already gone idle. The window is small but genuinely reachable: the
/// decrement and the notify run on a Rayon worker thread concurrent with this
/// caller.
///
/// Registering with [`tokio::sync::futures::Notified::enable`] before sampling
/// `depth` closes it. Any `notify_waiters()` published after that registration
/// is delivered to this waiter, and the loop re-checks `depth` after each wake
/// so a superseded or spurious edge simply re-arms. Returns immediately when
/// the lane is already idle.
async fn wait_lane_drained(depth: &AtomicUsize, drained: &Notify) {
    loop {
        let notified = drained.notified();
        tokio::pin!(notified);
        // Register before the load: a terminal that lands between the two must
        // wake this waiter rather than fall into a gap where it does not exist.
        notified.as_mut().enable();
        if depth.load(Ordering::Acquire) == 0 {
            return;
        }
        notified.await;
    }
}

/// Count one job entering the lane's application queue.
///
/// Paired one-to-one with the `depth` increment at submit. The gauge is moved
/// additively rather than set from a snapshot of `depth`: a read-then-set
/// publishes a value another thread may already have superseded, which leaves
/// the gauge stale — including stale non-zero once the lane has quiesced.
/// Every mutation of this gauge is a single `+1`/`-1` at the transition that
/// causes it, so concurrent lane workers compose instead of clobbering.
fn record_lane_enqueued(lane: &'static str) {
    metrics::gauge!("bifrost_scribe_lane_queued", "lane" => lane).increment(1.0);
}

/// Move one job from waiting to running when its lane worker starts it.
///
/// `bifrost_scribe_lane_queued` counts only jobs waiting to start, so the
/// start transition decrements it and increments `bifrost_scribe_lane_active`.
/// See [`record_lane_enqueued`] for why both moves are additive.
fn record_lane_started(lane: &'static str) {
    metrics::gauge!("bifrost_scribe_lane_queued", "lane" => lane).decrement(1.0);
    metrics::gauge!("bifrost_scribe_lane_active", "lane" => lane).increment(1.0);
}

/// Release one running job from the active gauge once its worker finished.
///
/// Runs on every terminal including a caught panic, after
/// [`record_lane_started`] already removed the job from the waiting gauge, so
/// a quiesced lane settles both gauges at exactly zero.
fn record_lane_finished(lane: &'static str) {
    metrics::gauge!("bifrost_scribe_lane_active", "lane" => lane).decrement(1.0);
}

/// Records the time since `queued`, when a `lane` job was submitted, as one
/// [`LANE_WAIT_SECONDS`] observation, only while benchmarking.
fn record_lane_wait(lane: &'static str, queued: std::time::Instant) {
    if wyrd_benchmark::enabled() {
        metrics::histogram!(LANE_WAIT_SECONDS, "lane" => lane)
            .record(queued.elapsed().as_secs_f64());
    }
}

/// Benchmark-only histogram of a lane job's wait from submission until a
/// worker started it, by `lane`; the job's own run is
/// `bifrost_scribe_lane_job_seconds`.
const LANE_WAIT_SECONDS: &str = "bifrost_scribe_lane_wait_seconds";

fn record_lane_job(lane: &'static str, succeeded: bool, elapsed: std::time::Duration) {
    let status = if succeeded { "completed" } else { "failed" };
    metrics::counter!("bifrost_scribe_lane_jobs_total", "lane" => lane, "status" => status)
        .increment(1);
    metrics::histogram!("bifrost_scribe_lane_job_seconds", "lane" => lane)
        .record(elapsed.as_secs_f64());
}

/// Count one lane-saturation rejection, labelled by the lane that shed it (D84).
///
/// A saturated CPU lane rejects a job with `IngestBusy` when no application
/// queue slot is free. The internal `saturation_events` counter already tracks
/// this for the lane's own health snapshot, but the rejection was invisible in
/// production telemetry; this makes it a first-class
/// `bifrost_scribe_lane_saturation_total{lane}` counter so a lane shedding load
/// is distinguishable from a memory-ceiling rejection. The `lane` label reuses
/// the closed lane vocabulary shared with [`record_lane_enqueued`] and
/// [`record_lane_job`] and carries no tenant, table, or request identity.
fn record_lane_saturation(lane: &'static str) {
    metrics::counter!("bifrost_scribe_lane_saturation_total", "lane" => lane).increment(1);
}

/// One claimed application queue slot of the ingress lane.
///
/// Claimed by [`ScribeIngressCpuPool::try_slot`] and consumed by
/// [`ScribeIngressCpuPool::spawn`]; dropping an unused slot returns it.
#[derive(Debug)]
pub(crate) struct IngressSlot(tokio::sync::OwnedSemaphorePermit);

/// The latency-sensitive native decode lane. Its queue is application-bounded;
/// Rayon never becomes the source of untracked backpressure.
#[derive(Debug, Clone)]
pub struct ScribeIngressCpuPool {
    pool: Arc<rayon::ThreadPool>,
    permits: Arc<Semaphore>,
    depth: Arc<AtomicUsize>,
    active: Arc<AtomicUsize>,
    panics: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
    saturation_events: Arc<AtomicU64>,
    drained: Arc<Notify>,
    capacity: usize,
    /// Conform plans shared by every decode this lane runs.
    conform: Arc<ConformPlans>,
    /// IPC encoder contexts this lane's workers reuse, once Scribe build
    /// charges them; empty until then.
    encoders: Arc<crate::scribe::preprocess::EncoderContexts>,
    /// The process workload manager whose CPU lanes every job runs on, once
    /// the pool joins them at Scribe build.
    workloads: Option<WorkloadManager>,
}

impl ScribeIngressCpuPool {
    /// Lets each of this lane's workers keep one IPC encoder context of at
    /// most `cap` retained bytes, charged to `resources`.
    pub(crate) fn retain_encoders(
        &mut self,
        resources: crate::resources::ScribeResources,
        cap: usize,
    ) {
        self.encoders = Arc::new(crate::scribe::preprocess::EncoderContexts::new(
            self.pool.current_num_threads(),
            resources,
            cap,
        ));
    }

    /// The IPC encoder contexts this lane's workers reuse.
    pub(crate) const fn encoders(&self) -> &Arc<crate::scribe::preprocess::EncoderContexts> {
        &self.encoders
    }

    /// Runs every later job on the process CPU lanes as Bifrost work.
    pub(crate) fn join_lanes(&mut self, workloads: &WorkloadManager) {
        self.workloads = Some(workloads.clone());
    }
    /// The conform plans this lane's decodes remember, shared with native
    /// sources that conform on the persistence lane.
    pub(crate) const fn conform_plans(&self) -> &Arc<ConformPlans> {
        &self.conform
    }

    /// Closes admission to the ingress lane without waiting for active Rayon work.
    pub(crate) fn close(&self) {
        self.permits.close();
    }
    /// Build the fixed ingress pool with named worker threads.
    #[cfg(test)]
    pub(crate) fn new(worker_count: usize) -> Self {
        Self::new_with_capacity(worker_count, INGRESS_QUEUE_ITEMS)
    }

    /// Build the fixed ingress pool with an explicit application queue bound.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed during boot.
    pub fn new_with_capacity(worker_count: usize, capacity: usize) -> Self {
        Self::try_new_with_capacity(worker_count, capacity)
            .expect("Scribe ingress Rayon pool must be constructible")
    }

    /// Fallible pool builder used by server boot.
    pub fn try_new_with_capacity(
        worker_count: usize,
        capacity: usize,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        let capacity = capacity.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count.max(1))
            .thread_name(|index| format!("wyrd-scribe-ingress-cpu-{index}"))
            .start_handler(crate::scribe::preprocess::mark_ingress_worker)
            .build()?;
        register_lane_gauges("ingress");
        Ok(Self {
            pool: Arc::new(pool),
            permits: Arc::new(Semaphore::new(capacity)),
            depth: Arc::new(AtomicUsize::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            panics: Arc::new(AtomicU64::new(0)),
            completed: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicU64::new(0)),
            saturation_events: Arc::new(AtomicU64::new(0)),
            drained: Arc::new(Notify::new()),
            capacity,
            conform: Arc::default(),
            encoders: Arc::default(),
            workloads: None,
        })
    }

    /// Admits one fresh external write as `tenant`'s Bifrost work when the
    /// pool has joined the process lanes, without waiting.
    ///
    /// Gate asks before it accepts a public write: while process pressure
    /// pauses new Bifrost work the write is refused as busy, Scribe's existing
    /// capacity answer, before it takes a queue slot or any memory. Accepted
    /// work, such as server outbox deliveries and persistence, never asks, so
    /// it keeps draining.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] while pressure pauses new Bifrost
    /// work.
    pub fn admit(&self, tenant: Option<DataTenantId>) -> Result<Option<Operation>, ScribeError> {
        let Some(workloads) = &self.workloads else {
            return Ok(None);
        };
        // Admission answers on its first poll unless pressure pauses the work;
        // dropping the pending admission withdraws its demand.
        let Some(operation) = workloads
            .admit(Workload::Bifrost, tenant, None)
            .now_or_never()
        else {
            self.saturation_events.fetch_add(1, Ordering::Relaxed);
            record_lane_saturation("ingress");
            return Err(ScribeError::IngestBusy {
                table: "ingress".to_owned(),
            });
        };
        Ok(Some(operation))
    }

    /// Submit one native decode without waiting for an application queue slot.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the ingress queue is saturated,
    /// and propagates any error produced by the free [`decode`] function.
    pub(crate) async fn decode(
        &self,
        tenant: Option<DataTenantId>,
        payload: IngressPayload,
        inputs: IngressDecodeInputs,
    ) -> Result<RecordBatch, ScribeError> {
        let IngressDecodeInputs {
            attribution,
            workload,
            card_scope,
            dimensions,
            expected_schema_fingerprint,
            request_id,
            receipt_micros,
            definition,
            registered_schema,
        } = inputs;
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            self.saturation_events.fetch_add(1, Ordering::Relaxed);
            record_lane_saturation("ingress");
            return Err(ScribeError::IngestBusy {
                table: "ingress".to_owned(),
            });
        };
        self.depth.fetch_add(1, Ordering::AcqRel);
        record_lane_enqueued("ingress");
        let (sender, receiver) = oneshot::channel();
        let depth = Arc::clone(&self.depth);
        let active = Arc::clone(&self.active);
        let drained = Arc::clone(&self.drained);
        let panics = Arc::clone(&self.panics);
        let completed = Arc::clone(&self.completed);
        let failed = Arc::clone(&self.failed);
        let conform = Arc::clone(&self.conform);
        let workloads = self.workloads.clone();
        let queued = std::time::Instant::now();
        self.pool.spawn_fifo(move || {
            record_lane_wait("ingress", queued);
            let started = std::time::Instant::now();
            active.fetch_add(1, Ordering::AcqRel);
            record_lane_started("ingress");
            let result = catch_unwind(AssertUnwindSafe(|| {
                on_lane(workloads.as_ref(), tenant, || {
                    decode(
                        payload,
                        &DecodeContext {
                            attribution,
                            workload: workload.as_ref(),
                            card_scope: card_scope.as_deref(),
                            dimensions: dimensions.as_ref(),
                            expected_schema_fingerprint,
                            request_id: &request_id,
                            receipt_micros,
                            definition,
                            registered_schema: registered_schema.as_ref(),
                            conform: Some(&conform),
                        },
                    )
                })
            }));
            depth.fetch_sub(1, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            record_lane_finished("ingress");
            drained.notify_waiters();
            drop(permit);
            let result = if let Ok(result) = result {
                result
            } else {
                panics.fetch_add(1, Ordering::Relaxed);
                Err(ScribeError::Internal {
                    detail: "Scribe ingress CPU worker panicked".to_owned(),
                })
            };
            if result.is_ok() {
                completed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
            record_lane_job("ingress", result.is_ok(), started.elapsed());
            let _ = sender.send(result);
        });
        receiver.await.map_err(|_| ScribeError::Internal {
            detail: "Scribe ingress CPU worker dropped its result".to_owned(),
        })?
    }

    /// Runs one pre-ACK CPU job, such as preprocessing an admitted append, on
    /// this lane as `tenant`'s work.
    ///
    /// Request-path work stays here rather than on the persistence lane, so a
    /// background staging encode or claim merge never queues ahead of a write.
    /// The job is moved into the worker, so a cancelled caller still leaves the
    /// job owning whatever memory it carries until it finishes.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the ingress queue is saturated,
    /// the job's own error, or [`ScribeError::Internal`] when the worker panics
    /// or drops its result.
    pub(crate) async fn run<T, F>(
        &self,
        tenant: Option<DataTenantId>,
        job: F,
    ) -> Result<T, ScribeError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, ScribeError> + Send + 'static,
    {
        let slot = self.claim_slot()?;
        self.spawn(slot, tenant, job).await
    }

    /// Claims one application queue slot for a job that cannot wait.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngestBusy`] when the lane is full, counting the
    /// refusal as lane saturation.
    pub(crate) fn claim_slot(&self) -> Result<IngressSlot, ScribeError> {
        self.try_slot().ok_or_else(|| {
            self.saturation_events.fetch_add(1, Ordering::Relaxed);
            record_lane_saturation("ingress");
            ScribeError::IngestBusy {
                table: "ingress".to_owned(),
            }
        })
    }

    /// Claims one of this lane's application queue slots without waiting.
    ///
    /// Returns `None` when the lane is full. Unlike [`Self::run`], a miss is
    /// not counted as saturation: a caller that can fall back to running the
    /// job later, such as a group's optional second conversion, has refused
    /// nothing.
    pub(crate) fn try_slot(&self) -> Option<IngressSlot> {
        self.permits
            .clone()
            .try_acquire_owned()
            .ok()
            .map(IngressSlot)
    }

    /// Starts `job` on this lane in `slot` as `tenant`'s work and returns its
    /// completion.
    ///
    /// The job and the slot move to the worker at once, so dropping the
    /// returned future never cancels the job: the job still owns whatever
    /// memory it carries until it finishes, and the slot frees only then.
    ///
    /// # Errors
    ///
    /// The returned future yields the job's own error, or
    /// [`ScribeError::Internal`] when the worker panics or drops its result.
    pub(crate) fn spawn<T, F>(
        &self,
        slot: IngressSlot,
        tenant: Option<DataTenantId>,
        job: F,
    ) -> impl std::future::Future<Output = Result<T, ScribeError>> + Send + 'static
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, ScribeError> + Send + 'static,
    {
        let IngressSlot(permit) = slot;
        self.depth.fetch_add(1, Ordering::AcqRel);
        record_lane_enqueued("ingress");
        let (sender, receiver) = oneshot::channel();
        let depth = Arc::clone(&self.depth);
        let active = Arc::clone(&self.active);
        let drained = Arc::clone(&self.drained);
        let panics = Arc::clone(&self.panics);
        let completed = Arc::clone(&self.completed);
        let failed = Arc::clone(&self.failed);
        let workloads = self.workloads.clone();
        let queued = std::time::Instant::now();
        self.pool.spawn_fifo(move || {
            record_lane_wait("ingress", queued);
            let started = std::time::Instant::now();
            active.fetch_add(1, Ordering::AcqRel);
            record_lane_started("ingress");
            let result = catch_unwind(AssertUnwindSafe(|| {
                on_lane(workloads.as_ref(), tenant, job)
            }));
            depth.fetch_sub(1, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            record_lane_finished("ingress");
            drained.notify_waiters();
            drop(permit);
            let result = if let Ok(result) = result {
                result
            } else {
                panics.fetch_add(1, Ordering::Relaxed);
                Err(ScribeError::Internal {
                    detail: "Scribe ingress CPU worker panicked".to_owned(),
                })
            };
            if result.is_ok() {
                completed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
            record_lane_job("ingress", result.is_ok(), started.elapsed());
            let _ = sender.send(result);
        });
        async move {
            receiver.await.map_err(|_| ScribeError::Internal {
                detail: "Scribe ingress CPU worker dropped its result".to_owned(),
            })?
        }
    }

    pub(crate) fn snapshot(&self) -> crate::scribe::telemetry::ExecutorSnapshot {
        crate::scribe::telemetry::ExecutorSnapshot {
            depth: self.depth.load(Ordering::Acquire),
            capacity: self.capacity,
            saturation_events: self.saturation_events.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            panicked: self.panics.load(Ordering::Relaxed),
        }
    }

    /// Wait until every job submitted to this lane has reached a terminal.
    ///
    /// Shutdown uses this to establish that no worker thread is still touching
    /// WAL state, resource leases, or lane metrics before the owning Scribe
    /// releases them. Delegates to [`wait_lane_drained`], which registers for
    /// the drain edge before sampling the counter so an already-idle lane
    /// cannot be missed.
    pub(crate) async fn drain(&self) {
        wait_lane_drained(&self.depth, &self.drained).await;
    }

    #[cfg(test)]
    fn worker_name(&self) -> String {
        self.pool.install(|| {
            std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned()
        })
    }
}

/// Decode one admitted Arrow payload, validate its projected schema and card
/// scope, then stamp the server-owned physical columns before persistence.
///
/// Native payloads may carry one nullable Utf8 `run_id` correlation field. The
/// table's time column is ordinary content the writer supplies. Every managed
/// column (`wyrd_ingested_at`, `wyrd_request_id`, principal, and card columns)
/// is unconditionally server-owned and is rejected when supplied.
///
/// A [`IngressPayload::Canonical`] payload is server-built: Gate's projection
/// already validated every Variant it encoded, and replay and the audit
/// publisher carry rows admitted that way. Its values are therefore trusted
/// and the built-in value validator is skipped; the reserved-column refusal
/// and the fingerprint check still bind its shape. A native IPC payload is
/// the trust boundary and is validated in full.
///
/// # Errors
/// Returns [`ScribeError::InvalidFrame`] for malformed IPC, a reserved
/// server-owned column supplied by the caller, a duplicate field, and for
/// failed physical assembly; returns [`ScribeError::FingerprintMismatch`]
/// or authorization errors when the admitted payload does not match the registered
/// table contract.
fn decode(
    payload: IngressPayload,
    context: &DecodeContext<'_>,
) -> Result<RecordBatch, ScribeError> {
    let trusted = matches!(payload, IngressPayload::Canonical(_));
    let batches = match payload {
        IngressPayload::ArrowIpc(bytes) => {
            let reader = arrow::ipc::reader::StreamReader::try_new(Cursor::new(bytes), None)
                .map_err(|_| ScribeError::InvalidFrame)?;
            reader
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ScribeError::InvalidFrame)?
        }
        IngressPayload::Canonical(canonical) => canonical.batches,
    };
    let schema = batches
        .first()
        .map(RecordBatch::schema)
        .ok_or(ScribeError::InvalidFrame)?;
    let rows = if batches.len() == 1 {
        batches
            .into_iter()
            .next()
            .ok_or(ScribeError::InvalidFrame)?
    } else {
        arrow::compute::concat_batches(&schema, &batches).map_err(|_| ScribeError::InvalidFrame)?
    };
    decode_rows(&rows, context, trusted)
}

/// Validates and stamps one current native record batch.
///
/// This entry point lets persistence preprocessing consume a native stream one
/// source at a time without collecting or concatenating its record batches.
///
/// # Errors
///
/// Returns the same schema, scope, row, and managed-column errors
/// as the ordinary ingress decode path.
pub(crate) fn decode_native_batch(
    rows: &RecordBatch,
    context: &DecodeContext<'_>,
) -> Result<RecordBatch, ScribeError> {
    decode_rows(rows, context, false)
}

/// The owned decode inputs one ingress frame hands to the bounded CPU lane.
///
/// The lane moves these into its worker, so they are owned rather than the
/// borrowed [`DecodeContext`] the decode itself assembles from them.
pub(crate) struct IngressDecodeInputs {
    /// Source of the trusted subject/actor pair stamped on every row.
    pub(crate) attribution: StampedAttribution,
    /// Verified workload Service release a frame-attributed write stamps as
    /// `workload_card_uid`; ignored for row attribution.
    pub(crate) workload: Option<CardUid>,
    /// Card UIDs every row's `subject_card_uid` is authorized against: the
    /// frame's attributed UIDs, or the principal's signed scope.
    pub(crate) card_scope: Option<Vec<CardUid>>,
    /// Accepted context the shared Service, environment, and subject
    /// dimensions are stamped from; `None` keeps each row's own values.
    pub(crate) dimensions: Option<crate::tables::FrameDimensions>,
    /// Caller-supplied fingerprint required of the caller-owned source
    /// schema; `None` leaves conformance to the registered schema as the only
    /// schema authority.
    pub(crate) expected_schema_fingerprint: Option<SchemaFingerprint>,
    /// Stable request identity stamped into every accepted row.
    pub(crate) request_id: RequestId,
    /// Admission instant stamped as `wyrd_ingested_at`.
    pub(crate) receipt_micros: i64,
    /// Canonical built-in whose physical identity the decode must preserve.
    pub(crate) definition: Option<&'static crate::tables::BuiltinTableDefinition>,
    /// Registered Iceberg schema whose field ids every stamped batch carries.
    ///
    /// `None` only for the embedded engine seam, which has no catalog owner
    /// and writes objects that no registered table promotes.
    pub(crate) registered_schema: Option<Arc<IcebergSchema>>,
}

/// Immutable validation and stamping context for one decoded batch.
///
/// Native persistence preprocessing builds one of these per record batch of a
/// request; every batch of one request stamps the same request identity and
/// admission instant.
pub struct DecodeContext<'a> {
    /// Source of the trusted subject/actor pair stamped on every row.
    pub attribution: StampedAttribution,
    /// Verified workload Service release a frame-attributed write stamps as
    /// `workload_card_uid`; ignored for row attribution.
    pub workload: Option<&'a CardUid>,
    /// Card UIDs every row's `subject_card_uid` is authorized against: the
    /// frame's attributed UIDs, or the principal's signed scope.
    pub card_scope: Option<&'a [CardUid]>,
    /// Accepted context the shared Service, environment, and subject
    /// dimensions are stamped from; `None` keeps each row's own values.
    pub dimensions: Option<&'a crate::tables::FrameDimensions>,
    /// Caller-supplied fingerprint required of the caller-owned source
    /// schema; `None` leaves conformance to the registered schema as the only
    /// schema authority.
    pub expected_schema_fingerprint: Option<SchemaFingerprint>,
    /// Stable request identity stamped into every accepted row.
    pub request_id: &'a RequestId,
    /// Admission instant in epoch microseconds, read once per batch and
    /// stamped as `wyrd_ingested_at`.
    pub receipt_micros: i64,
    /// Canonical built-in whose physical identity this decode must preserve.
    ///
    /// `Some` only for a canonical signal table. A dynamic or pre-declared
    /// table leaves this `None` and keeps the existing catalog-fingerprint
    /// check.
    pub definition: Option<&'static crate::tables::BuiltinTableDefinition>,
    /// Registered Iceberg schema whose field ids every stamped batch carries.
    ///
    /// `None` only for the embedded engine seam, which has no catalog owner
    /// and writes objects that no registered table promotes.
    pub registered_schema: Option<&'a Arc<IcebergSchema>>,
    /// The ingress lane's remembered conform plans; `None` builds the plan
    /// for every batch.
    pub conform: Option<&'a ConformPlans>,
}

/// Applies source-contract validation and server-managed stamping to one batch.
///
/// With a registered schema, the batch is first conformed to it
/// ([`conform_to_registered`]): columns are matched by name and put in the
/// registered order, equivalent spellings are cast to the registered type,
/// and a Variant identity mismatch is refused, so the writer's column order
/// and Arrow spelling never matter.
///
/// The final step stamps the registered Iceberg table's field ids onto every
/// field when the context carries that schema, so the WAL, staged runs, and
/// sealed objects all number their columns exactly as the table does.
///
/// `trusted` marks server-built rows; it is forwarded to
/// [`enforce_builtin_source_contract`], which then skips the value walk.
///
/// # Errors
///
/// Returns a stable Scribe refusal for a duplicated column name, reserved
/// columns, fingerprint mismatch, card-scope failure, or managed column
/// construction failure, a fingerprint mismatch
/// when a stamped field has no registered counterpart, and
/// [`ScribeError::ContractViolation`] carrying the catalogued error when a
/// built-in's declared Variant arrives without its extension, or when any
/// table's Variant holds a value that cannot be stored.
fn decode_rows(
    rows: &RecordBatch,
    context: &DecodeContext<'_>,
    trusted: bool,
) -> Result<RecordBatch, ScribeError> {
    let mut seen = std::collections::HashSet::with_capacity(rows.schema().fields().len());
    for field in rows.schema().fields() {
        // Duplicate names are refused for every table kind — built-in, dynamic,
        // and pre-declared — before fingerprint, correlation, or stamping work.
        // `card_uid` is a permitted client correlation column, so a duplicate
        // pair is removed wholesale by projection while name lookup only ever
        // resolves the first occurrence; an authorized first value would
        // otherwise hide a second, unauthorized assertion.
        if !seen.insert(field.name().as_str()) {
            return Err(ScribeError::InvalidFrame);
        }
        // `run_id` and `subject_card_uid` are caller correlation that this
        // function relinquishes and restamps exactly once in their slots,
        // `subject_card_uid` only after authorizing it, and a row-attributed
        // frame's workload, principal pair, and request are validated and
        // restamped the same way. Every other reserved column is
        // unconditionally server-owned, so supplying one is a refusal rather
        // than an override.
        let name = field.name().as_str();
        let carried = context.attribution == StampedAttribution::Rows
            && matches!(
                name,
                WORKLOAD_CARD_UID | SUB_PRINCIPAL_ID | ACT_PRINCIPAL_ID | WYRD_REQUEST_ID
            );
        if is_reserved_column(name) && name != RUN_ID && name != SUBJECT_CARD_UID && !carried {
            return Err(ScribeError::InvalidFrame);
        }
    }
    let conformed;
    let rows = match context.registered_schema {
        Some(registered) => {
            conformed = match context.conform {
                Some(plans) => plans.conform(rows, registered)?,
                None => conform_to_registered(rows, registered)?,
            };
            &conformed
        }
        None => rows,
    };
    let derived;
    let rows = match context.definition {
        Some(definition) => match enforce_builtin_source_contract(
            rows,
            definition,
            trusted,
            context.attribution == StampedAttribution::Rows,
        )? {
            Some(admitted) => {
                derived = admitted;
                &derived
            }
            None => rows,
        },
        None => rows,
    };
    if let Some(definition) = context.definition
        && matches!(context.attribution, StampedAttribution::Frame(_))
        && (definition.canonical_fields)().is_none()
    {
        refuse_supplied_dimensions(rows)?;
    }
    if let Some(expected) = context.expected_schema_fingerprint
        && source_schema_fingerprint(rows.schema().as_ref()) != expected
    {
        return Err(ScribeError::FingerprintMismatch {
            table: "resolved ingress table".to_owned(),
        });
    }
    if let (None, Some(registered)) = (context.definition, context.registered_schema) {
        enforce_dynamic_variants(rows, registered)?;
    }
    let stamped = stamp_correlation_columns(rows, context)?;
    match context.registered_schema {
        Some(registered) => crate::tables::stamp_registered_field_ids(&stamped, registered)
            .map_err(|_| ScribeError::FingerprintMismatch {
                table: "resolved ingress table".to_owned(),
            }),
        None => Ok(stamped),
    }
}

/// Conforms a batch to its table's registered Iceberg schema in one pass.
///
/// The registered Iceberg schema is the table's source of truth, so every
/// later check, the WAL, and storage see its Arrow form. Columns are matched
/// by name, never position, and put in the registered order; a column the
/// table does not register — a server-owned input such as `card_uid`, or a
/// column from a stale or wrong declaration — keeps its relative place after
/// the registered columns. Each matched column is then judged by
/// iceberg-rust's own Arrow conversion through
/// [`crate::tables::same_iceberg_type`]:
///
/// - the same Iceberg type already in the registered layout is kept exactly
///   as sent, field included, since the registered form differs only in
///   nested field metadata (Iceberg's field ids) that the layout ignores and
///   Arrow would refuse to relabel;
/// - the same Iceberg type in another Arrow spelling (`Int8` for `int`, a
///   `UTC` zone for `+00:00`, a list element named `item`) is cast once with
///   Arrow's `cast` to the registered type, keeping the sent field's name
///   and metadata;
/// - every matched column takes the registered top-level requiredness, so
///   Arrow refuses a null in a required column even when the sender's field
///   declared it nullable;
/// - a column whose storage matches but whose Variant identity does not — a
///   Struct sent for a Variant, a Variant sent for a Struct, or a Variant
///   marker with parameters, at any depth — is refused as an unsupported type
///   before any value is read, because the storage-only fingerprint cannot
///   see the extension;
/// - any other matched column, an unreserved column the table does not
///   register, and an unreserved registered column that was not sent are
///   refused, so the registered schema of the
///   selected table version alone decides the caller-owned columns; reserved
///   columns are left for managed stamping.
///
/// # Errors
///
/// Returns [`ScribeError::ContractViolation`] carrying
/// [`BifrostError::UnsupportedType`] for a Variant identity mismatch,
/// [`ScribeError::FingerprintMismatch`] for a column the registered schema
/// does not accept, a missing registered column, a registered schema with no
/// Arrow form, or an equivalent column Arrow cannot cast, and
/// [`ScribeError::InvalidFrame`] when Arrow refuses the conformed batch, such
/// as a null in a column the registered schema requires.
pub(crate) fn conform_to_registered(
    rows: &RecordBatch,
    registered: &IcebergSchema,
) -> Result<RecordBatch, ScribeError> {
    ConformPlan::build(&rows.schema(), registered)?.apply(rows)
}

/// How every batch of one sent Arrow schema conforms to one registered
/// Iceberg schema.
///
/// The decision is a pure function of the two schemas, so it is made once by
/// [`Self::build`] and then applied to each batch of that shape by
/// [`Self::apply`], which only moves or casts columns.
#[derive(Debug)]
pub struct ConformPlan {
    /// The conformed schema every applied batch carries.
    schema: SchemaRef,
    /// Each output column's sent index, with the registered type it is cast
    /// to when the sent spelling differs.
    columns: Vec<(usize, Option<DataType>)>,
}

impl ConformPlan {
    /// Decides the conformance of `sent` to `registered`, as documented on
    /// [`conform_to_registered`].
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::ContractViolation`] carrying
    /// [`BifrostError::UnsupportedType`] for a Variant identity mismatch and
    /// [`ScribeError::FingerprintMismatch`] for a column the registered schema
    /// does not accept, a missing registered column, or a registered schema
    /// with no Arrow form.
    pub fn build(sent: &Schema, registered: &IcebergSchema) -> Result<Self, ScribeError> {
        let mismatch = || ScribeError::FingerprintMismatch {
            table: "resolved ingress table".to_owned(),
        };
        let target = iceberg::arrow::schema_to_arrow_schema(registered).map_err(|_| mismatch())?;
        if target.fields().iter().any(|wanted| {
            !is_reserved_column(wanted.name()) && sent.index_of(wanted.name()).is_err()
        }) {
            return Err(mismatch());
        }
        let registered_columns = target
            .fields()
            .iter()
            .filter_map(|wanted| Some((sent.index_of(wanted.name()).ok()?, Some(wanted))));
        let unregistered = (0..sent.fields().len())
            .filter(|&index| target.field_with_name(sent.field(index).name()).is_err())
            .map(|index| (index, None));
        let mut fields = Vec::with_capacity(sent.fields().len());
        let mut columns = Vec::with_capacity(sent.fields().len());
        for (index, wanted) in registered_columns.chain(unregistered) {
            let field = &sent.fields()[index];
            let cast = match wanted {
                Some(wanted) if crate::tables::same_iceberg_type(field, wanted) => {
                    (layout(field.data_type()) != layout(wanted.data_type()))
                        .then(|| wanted.data_type().clone())
                }
                Some(wanted)
                    if SchemaFingerprint::from_fields([field])
                        == SchemaFingerprint::from_fields([wanted]) =>
                {
                    return Err(ScribeError::ContractViolation(
                        BifrostError::UnsupportedType {
                            field: field.name().clone(),
                            data_type: field.data_type().to_string(),
                        },
                    ));
                }
                Some(_) => return Err(mismatch()),
                None if !is_reserved_column(field.name()) => return Err(mismatch()),
                None => None,
            };
            // The selected schema owns top-level requiredness, so Arrow
            // refuses a null the sender's own field would have allowed.
            let nullable = wanted.map_or(field.is_nullable(), |wanted| wanted.is_nullable());
            fields.push(if cast.is_none() && nullable == field.is_nullable() {
                Arc::clone(field)
            } else {
                let conformed = field.as_ref().clone().with_nullable(nullable);
                Arc::new(match &cast {
                    Some(data_type) => conformed.with_data_type(data_type.clone()),
                    None => conformed,
                })
            });
            columns.push((index, cast));
        }
        Ok(Self {
            schema: Arc::new(Schema::new_with_metadata(fields, sent.metadata().clone())),
            columns,
        })
    }

    /// Moves each column of `rows` into its conformed place, casting the ones
    /// whose sent spelling differs from the registered type.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::FingerprintMismatch`] when Arrow cannot cast an
    /// equivalent column and [`ScribeError::InvalidFrame`] when Arrow refuses
    /// the conformed batch, such as a null in a required registered column.
    pub fn apply(&self, rows: &RecordBatch) -> Result<RecordBatch, ScribeError> {
        let columns = self
            .columns
            .iter()
            .map(|(index, cast)| {
                let column = rows.column(*index);
                match cast {
                    Some(data_type) => arrow::compute::cast(column, data_type).map_err(|_| {
                        ScribeError::FingerprintMismatch {
                            table: "resolved ingress table".to_owned(),
                        }
                    }),
                    None => Ok(Arc::clone(column)),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        RecordBatch::try_new(Arc::clone(&self.schema), columns)
            .map_err(|_| ScribeError::InvalidFrame)
    }
}

/// The conform plan of each registered schema the ingress lane decoded
/// against, for the sent schema shape it saw last.
///
/// A registered table's schema never changes and the catalog keeps its one
/// `Arc` for the node's life, so the plans grow with registered tables, never
/// with writes. Writers of one table send one shape in practice; a different
/// shape replaces the remembered plan, so alternating shapes only rebuild.
/// A refusal is never remembered.
#[derive(Debug, Default)]
pub struct ConformPlans {
    /// Plans keyed by the registered schema's address; each entry holds that
    /// `Arc`, so the address cannot be reused while the entry exists.
    plans: std::sync::RwLock<std::collections::HashMap<usize, RememberedPlan>>,
}

/// One remembered plan with the two schemas it was built for.
#[derive(Debug)]
struct RememberedPlan {
    /// Registered schema the plan conforms to, held to pin its address.
    registered: Arc<IcebergSchema>,
    /// Sent schema the plan was built from.
    sent: SchemaRef,
    /// The plan itself.
    plan: Arc<ConformPlan>,
}

impl ConformPlans {
    /// Conforms `rows` to `registered`, building and remembering the plan
    /// only when this registered schema has none for the sent shape.
    ///
    /// # Errors
    ///
    /// Returns the [`ConformPlan::build`] refusal for a non-conforming shape
    /// and the [`ConformPlan::apply`] failure for a failed cast.
    ///
    /// # Panics
    ///
    /// Panics when the plan lock is poisoned, which no holder can cause: it
    /// is held only to clone or insert one entry.
    fn conform(
        &self,
        rows: &RecordBatch,
        registered: &Arc<IcebergSchema>,
    ) -> Result<RecordBatch, ScribeError> {
        let sent = rows.schema();
        let key = Arc::as_ptr(registered).addr();
        let remembered = self
            .plans
            .read()
            .expect("the conform plan lock is never poisoned")
            .get(&key)
            .filter(|entry| {
                Arc::ptr_eq(&entry.registered, registered)
                    && (Arc::ptr_eq(&entry.sent, &sent) || entry.sent == sent)
            })
            .map(|entry| Arc::clone(&entry.plan));
        if let Some(plan) = remembered {
            return plan.apply(rows);
        }
        let plan = Arc::new(ConformPlan::build(&sent, registered)?);
        self.plans
            .write()
            .expect("the conform plan lock is never poisoned")
            .insert(
                key,
                RememberedPlan {
                    registered: Arc::clone(registered),
                    sent,
                    plan: Arc::clone(&plan),
                },
            );
        plan.apply(rows)
    }
}

/// Fingerprints one Arrow type's exact layout, nested names included.
///
/// Metadata is ignored, so a sent column already in the registered form is
/// left as is while one spelling a list element `item` or map entries
/// `entries` is cast to Iceberg's names like any other spelling.
fn layout(data_type: &DataType) -> SchemaFingerprint {
    SchemaFingerprint::from_arrow_schema_exact(&Schema::new(vec![Field::new(
        "",
        data_type.clone(),
        true,
    )]))
}

/// Validates a dynamic table's Variant values at the trust boundary.
///
/// A dynamic table has no built-in validator, so this is where its Variant
/// values are checked before admission; [`conform_to_registered`] has already
/// refused any Variant identity that differs from the registration. The
/// registered Iceberg schema, converted to Arrow by iceberg-rust, is the
/// declaration: never the supplied schema. The batch goes through
/// [`crate::tables::validate_declared_variants`], the same walk built-in
/// validators run, so each present Variant value must decode within the
/// encoding, depth, and size limits. It runs after the fingerprint check and
/// before card scope, stamping, dispatch, or any WAL mutation, and reads the
/// batch only.
///
/// # Errors
///
/// Returns [`ScribeError::FingerprintMismatch`] when the registered schema
/// has no Arrow form, and [`ScribeError::ContractViolation`] carrying the
/// Variant refusal for the first failing value in row, then field, order.
pub fn enforce_dynamic_variants(
    rows: &RecordBatch,
    registered: &IcebergSchema,
) -> Result<(), ScribeError> {
    let declared = iceberg::arrow::schema_to_arrow_schema(registered).map_err(|_| {
        ScribeError::FingerprintMismatch {
            table: "resolved ingress table".to_owned(),
        }
    })?;
    let declared: Vec<Field> = declared
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    crate::tables::validate_declared_variants(&declared, rows)
        .map_err(ScribeError::ContractViolation)
}

/// Enforces one built-in's user contract before the fingerprint check.
///
/// The caller's user block — the batch without server-owned columns — goes
/// through the table's own value validator, the one seam every built-in
/// owns, so the Variant contract and a canonical signal's ledger refuse with
/// their catalogued code before the storage fingerprint could reduce them to
/// a mismatch. A canonical signal table additionally refuses any unknown
/// `wyrd_*` field first, and afterwards requires its user block to match
/// `(definition.arrow_fields)()` in order, so no structurally different Arrow
/// spelling reaches the physical schema. Field metadata is not compared: the
/// field id is the server's own physical identity, stamped downstream from
/// the registered table, and the declared metadata from the definition, so a
/// writer building from the published description neither supplies them nor
/// can be wrong about them.
///
/// `trusted` marks server-built rows whose values were validated when they
/// were built; for them the reserved-column refusal still runs but the value
/// validator does not walk the batch a second time.
///
/// `carried` marks a row-attributed frame, whose producer accepted each row's
/// origin: its `wyrd_request_id` is that row's admitting request, and on a
/// canonical signal its `deployment_environment` is that request's accepted
/// environment rather than a resource promotion, so the validator judges
/// every other field against the environment the resource derives. A public
/// frame supplies neither.
///
/// Returns `Some` batch to admit in place of `rows` when the table declares
/// [`derived_columns`](crate::tables::BuiltinTableDefinition::derived_columns):
/// `rows` with each derived column replaced by the validator's value, so a
/// writer-supplied value is never stored. Trusted rows derived theirs when
/// they were built and return `None`, as does every table without one.
///
/// # Errors
///
/// Returns [`ScribeError::InvalidFrame`] for an unknown reserved column or a
/// derived column the batch or the validator output lacks,
/// and [`ScribeError::ContractViolation`] carrying the validator's
/// catalogued refusal. Column order is not judged here: callers reorder by
/// name first, and the fingerprint check that follows owns the rest.
fn enforce_builtin_source_contract(
    rows: &RecordBatch,
    definition: &'static crate::tables::BuiltinTableDefinition,
    trusted: bool,
    carried: bool,
) -> Result<Option<RecordBatch>, ScribeError> {
    let canonical = (definition.canonical_fields)().is_some();
    let schema = rows.schema();
    if canonical
        && schema.fields().iter().any(|field| {
            field.name().starts_with("wyrd_") && !(carried && field.name() == WYRD_REQUEST_ID)
        })
    {
        return Err(ScribeError::InvalidFrame);
    }
    if trusted {
        return Ok(None);
    }
    let fields = user_fields(rows);
    let mut columns = user_columns(rows);
    if carried
        && canonical
        && let Some(environment) = fields
            .iter()
            .position(|field| field.name() == DEPLOYMENT_ENVIRONMENT)
    {
        columns[environment] =
            resource_environment(rows).map_err(ScribeError::ContractViolation)?;
    }
    let user = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
        .map_err(|_| ScribeError::InvalidFrame)?;
    let validated =
        (definition.canonical_validator)(&user).map_err(ScribeError::ContractViolation)?;
    if definition.derived_columns.is_empty() {
        return Ok(None);
    }
    let mut admitted = rows.columns().to_vec();
    for column in definition.derived_columns {
        let (Ok(at), Some(derived)) = (schema.index_of(column), validated.column_by_name(column))
        else {
            return Err(ScribeError::InvalidFrame);
        };
        admitted[at] = Arc::clone(derived);
    }
    RecordBatch::try_new(schema, admitted)
        .map(Some)
        .map_err(|_| ScribeError::InvalidFrame)
}

/// The `deployment_environment` each row of a canonical signal batch derives
/// from its `resource_attributes`, as the signal's projection promotes it.
///
/// # Errors
///
/// Returns [`BifrostError::SchemaParse`] when the batch has no
/// `resource_attributes` column, and the
/// [`crate::tables::signal::stored_attributes`] refusal of a row whose
/// attributes cannot be read.
fn resource_environment(rows: &RecordBatch) -> Result<ArrayRef, BifrostError> {
    use crate::tables::signal::{ResourcePromotions, stored_attributes, utf8_opt_column};

    let column =
        rows.column_by_name("resource_attributes")
            .ok_or_else(|| BifrostError::SchemaParse {
                detail: "canonical batch is missing column resource_attributes".to_owned(),
            })?;
    let environments = (0..rows.num_rows())
        .map(|row| {
            stored_attributes(column.as_ref(), row)
                .map(|set| ResourcePromotions::extract(&set).deployment_environment)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(utf8_opt_column(&environments))
}

/// Refuses a public non-signal built-in batch that supplies a shared
/// dimension.
///
/// Such a table has no source field a supplied Service, environment, or
/// subject value could be validated against: its [`SHARED_DIMENSIONS`] come
/// only from the accepted request context that [`stamp_dimensions`] applies.
/// A public writer therefore sends each one null, and any value refuses the
/// whole batch before ACK. Row-attributed frames are server-built from their
/// producer's accepted origin and never reach this check, and the canonical
/// signals validate their resource promotions against their source fields
/// instead.
///
/// [`SHARED_DIMENSIONS`]: crate::tables::SHARED_DIMENSIONS
///
/// # Errors
///
/// Returns [`ScribeError::ContractViolation`] carrying
/// [`BifrostError::SchemaParse`] naming the first dimension a row supplies.
fn refuse_supplied_dimensions(rows: &RecordBatch) -> Result<(), ScribeError> {
    for column in crate::tables::SHARED_DIMENSIONS {
        if rows
            .column_by_name(column)
            .is_some_and(|values| values.null_count() != values.len())
        {
            return Err(ScribeError::ContractViolation(BifrostError::SchemaParse {
                detail: format!(
                    "{column} is stamped from the accepted request context; send it null"
                ),
            }));
        }
    }
    Ok(())
}

/// Confirms a stamped canonical batch still carries its table-owned identity.
///
/// The stamped batch is built from `(definition.schema)()`, so its correlation
/// and managed `Field`s — metadata, nullability — are
/// the table's own rather than locally reconstructed. This re-derives the
/// canonical physical fingerprint from the stamped schema and compares it with
/// the definition's resolved identity, so any future divergence between the
/// stamping order and the table's declaration fails closed here.
///
/// # Errors
///
/// Returns [`ScribeError::FingerprintMismatch`] when the stamped physical
/// schema does not fingerprint to the table's resolved canonical physical
/// identity.
fn enforce_canonical_physical_identity(
    stamped: &RecordBatch,
    definition: &'static crate::tables::BuiltinTableDefinition,
) -> Result<(), ScribeError> {
    let mismatch = || ScribeError::FingerprintMismatch {
        table: format!("{}.{}", definition.namespace, definition.name),
    };
    let expected = crate::tables::ResolvedSchemaIdentity::for_builtin(definition)
        .canonical_physical_fingerprint
        .ok_or_else(mismatch)?;
    let actual = crate::tables::CanonicalPhysicalFingerprint::from_physical_fields(
        stamped.schema().fields(),
    )
    .map_err(|_| mismatch())?;
    if actual == expected {
        Ok(())
    } else {
        Err(mismatch())
    }
}

/// Fingerprints the caller-owned block of one source schema.
///
/// Every reserved column — the managed envelope and every `wyrd_*` name — is
/// dropped first, so the result is comparable with the registered table's
/// user-field fingerprint.
fn source_schema_fingerprint(schema: &Schema) -> SchemaFingerprint {
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .filter(|field| !is_reserved_column(field.name()))
        .map(|field| field.as_ref().clone())
        .collect();
    SchemaFingerprint::from_arrow_schema(&Schema::new(fields))
}

/// Captures one deterministic receipt timestamp for planning and projection.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the system clock precedes the UNIX
/// epoch or the microsecond count exceeds Arrow's signed timestamp range.
pub(crate) fn current_receipt_micros() -> Result<i64, ScribeError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| ScribeError::Internal {
            detail: format!("system clock is before UNIX epoch: {error}"),
        })?
        .as_micros()
        .try_into()
        .map_err(|_| ScribeError::Internal {
            detail: "receipt timestamp exceeds Arrow range".to_owned(),
        })
}

/// Authorize every client-supplied `card_uid` against the writer's Card scope.
///
/// A batch without the column carries no Card correlation. Within the column,
/// a null is a valid uncorrelated row; a present value must parse as a
/// [`CardUid`] carried by a member of `scope`. `scope` is a Card-bound
/// principal's verified signed scope, whose members the mint resolved with
/// registry UIDs, or the registry-resolved Cards Gate attached for an unbound
/// writer, so a Card that is unregistered, of a non-observation kind, or
/// outside the signed scope is refused alike. Authorization is decided for the
/// whole batch before any row is admitted, so a single denied row refuses the
/// frame. Returns one canonical UID text per row, in row order, which is what
/// `card_uid` stores; the check performs no IO.
///
/// # Errors
///
/// Returns [`ScribeError::CardScopeDenied`] when the column is not UTF-8, or
/// when a row supplies a present value and there is no scope, the value is not
/// a UID, or no scope member carries it. A batch whose correlation column is
/// entirely null needs no scope.
fn authorized_card_uids(
    rows: &RecordBatch,
    scope: Option<&[CardUid]>,
) -> Result<Vec<Option<String>>, ScribeError> {
    let Some(column) = rows.column_by_name(SUBJECT_CARD_UID) else {
        return Ok(vec![None; rows.num_rows()]);
    };
    let uids = column
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or(ScribeError::CardScopeDenied)?;
    uids.iter()
        .map(|uid| {
            uid.map(|raw| {
                let uid = CardUid::from_str(raw).map_err(|_| ScribeError::CardScopeDenied)?;
                if !scope.is_some_and(|scope| scope.contains(&uid)) {
                    return Err(ScribeError::CardScopeDenied);
                }
                Ok(uid.to_string())
            })
            .transpose()
        })
        .collect()
}

/// Lifts a caller-supplied `run_id` column out of a payload, if it carries one.
///
/// `run_id` is a correlation name the caller may echo, so the column is taken
/// verbatim rather than re-stamped. Uniqueness is checked here because a
/// duplicated correlation name would make the batch's logical identity
/// ambiguous once the managed block is appended.
///
/// # Errors
/// Returns [`ScribeError::InvalidFrame`] when the payload carries more than one
/// `run_id` column or when its type is not `Utf8`.
fn caller_run_id_column(rows: &RecordBatch) -> Result<Option<ArrayRef>, ScribeError> {
    let schema = rows.schema();
    let mut matched = None;
    for (index, field) in schema.fields().iter().enumerate() {
        if field.name() != RUN_ID {
            continue;
        }
        if matched.replace((index, field)).is_some() {
            return Err(ScribeError::InvalidFrame);
        }
    }
    matched
        .map(|(index, field)| {
            if field.data_type() != &DataType::Utf8 {
                return Err(ScribeError::InvalidFrame);
            }
            Ok(Arc::clone(rows.column(index)))
        })
        .transpose()
}

/// Stamps server-owned correlation and managed columns onto one admitted batch.
///
/// Native Arrow payloads may supply one valid nullable `run_id` correlation
/// field; it is removed from the user projection and reinserted exactly once as
/// the canonical nullable physical column. Omitted native values become null.
///
/// The stamped batch's managed field order is the
/// [`MANAGED_COLUMNS`](crate::tables::managed_columns::MANAGED_COLUMNS) order in
/// every payload mode (D88). `wyrd_ingested_at` is the one admission instant in
/// `context`, read once per batch at admission. Projected payloads retain
/// their remaining correlation values unchanged. Each row's `card_uid` is
/// authorized against `context.card_scope` before anything is stamped.
/// A built-in table's shared dimensions are then stamped from
/// `context.dimensions` by [`stamp_dimensions`].
///
/// # Errors
/// Returns [`ScribeError::CardScopeDenied`] when a row's `card_uid` is not
/// authorized, [`ScribeError::InvalidFrame`] when a row-attributed frame's
/// subject or actor column is missing or malformed, and a typed Scribe error
/// when timestamp construction, managed-array construction, or final batch
/// validation fails.
pub fn stamp_correlation_columns(
    rows: &RecordBatch,
    context: &DecodeContext<'_>,
) -> Result<RecordBatch, ScribeError> {
    let DecodeContext {
        attribution,
        request_id,
        receipt_micros,
        ..
    } = context;
    let (attribution, request_id, receipt_micros) = (*attribution, *request_id, *receipt_micros);
    let card_uids = authorized_card_uids(rows, context.card_scope)?;
    let caller_run_id = caller_run_id_column(rows)?;
    let mut fields = user_fields(rows);
    let mut columns = user_columns(rows);
    let managed = managed_arrays(
        rows,
        &ManagedValues {
            attribution,
            card_uid: Arc::new(StringArray::from(card_uids)),
            request_id,
            receipt_micros,
            caller_run_id,
            workload: context.workload,
        },
    )?;
    if let (Some(dimensions), Some(_)) = (context.dimensions, context.definition) {
        let stamped = |name: &str| {
            MANAGED_COLUMNS
                .iter()
                .zip(&managed)
                .find(|(column, _)| column.field.name == name)
                .and_then(|(_, array)| array.as_string_opt::<i32>())
                .ok_or(ScribeError::InvalidFrame)
        };
        stamp_dimensions(
            &fields,
            &mut columns,
            dimensions,
            stamped(WORKLOAD_CARD_UID)?,
            stamped(SUBJECT_CARD_UID)?,
        )?;
    }
    fields.extend(ensure_managed_columns(Vec::new()));
    columns.extend(managed);
    // A canonical built-in constructs only the arrays here: every correlation
    // and managed `Field` — with its metadata — is
    // cloned from the table's own physical schema, and the locally assembled
    // field list is compared against it first so a drifting stamping order is
    // refused rather than silently relabelled.
    let Some(definition) = context.definition else {
        return RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
            .map_err(|_| ScribeError::InvalidFrame);
    };
    let physical = (definition.schema)();
    let aligned = physical.fields().len() == fields.len()
        && physical
            .fields()
            .iter()
            .zip(&fields)
            .all(|(owned, assembled)| {
                owned.name() == assembled.name()
                    && owned.is_nullable() == assembled.is_nullable()
                    && owned.data_type().equals_datatype(assembled.data_type())
            });
    if !aligned {
        return Err(ScribeError::FingerprintMismatch {
            table: format!("{}.{}", definition.namespace, definition.name),
        });
    }
    // The arrays are the writer's; the identity on them is the table's. Every
    // column is re-typed onto the physical field it fills, so the stamped
    // batch carries the table layer's nested field identity whether or not
    // the writer echoed it.
    let columns = physical
        .fields()
        .iter()
        .zip(columns)
        .map(|(field, column)| {
            crate::tables::restamp_field_identity(column.as_ref(), field.data_type())
                .map_err(|_| ScribeError::InvalidFrame)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let stamped = RecordBatch::try_new(physical, columns).map_err(|_| ScribeError::InvalidFrame)?;
    if (definition.canonical_fields)().is_some() {
        enforce_canonical_physical_identity(&stamped, definition)?;
    }
    Ok(stamped)
}

/// Overwrites a built-in table's shared dimensions with the frame's accepted
/// context.
///
/// Only a dimension the payload declares is replaced, and only from a value
/// the context owns: each row's workload Service name and version, the
/// accepted request environment, and each row's subject descriptor, null for
/// a row without a subject. A row whose workload is absent or undescribed, or
/// a frame without an accepted environment, keeps the row's observed Service
/// or environment value; subject columns never do.
///
/// # Errors
///
/// Returns [`ScribeError::CardScopeDenied`] when a row's authorized subject
/// has no descriptor in the context, and [`ScribeError::InvalidFrame`] when a
/// declared Service column is not `Utf8`.
fn stamp_dimensions(
    fields: &[Field],
    columns: &mut [ArrayRef],
    dimensions: &crate::tables::FrameDimensions,
    workloads: &StringArray,
    subjects: &StringArray,
) -> Result<(), ScribeError> {
    let subject_of = subjects
        .iter()
        .map(|uid| {
            uid.map(|uid| dimensions.describe(uid).ok_or(ScribeError::CardScopeDenied))
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let service_of: Vec<_> = workloads
        .iter()
        .map(|uid| uid.and_then(|uid| dimensions.describe(uid)))
        .collect();
    let subject = |value: fn(&crate::tables::CardDescriptor) -> &str| -> ArrayRef {
        Arc::new(
            subject_of
                .iter()
                .map(|descriptor| descriptor.map(value))
                .collect::<StringArray>(),
        )
    };
    let service = |observed: &ArrayRef, value: fn(&crate::tables::CardDescriptor) -> &str| {
        let observed = observed
            .as_string_opt::<i32>()
            .ok_or(ScribeError::InvalidFrame)?;
        Ok::<ArrayRef, ScribeError>(Arc::new(
            service_of
                .iter()
                .zip(observed.iter())
                .map(|(owned, observed)| owned.map(value).or(observed))
                .collect::<StringArray>(),
        ))
    };
    for (field, column) in fields.iter().zip(columns.iter_mut()) {
        let stamped = match field.name().as_str() {
            SERVICE_NAME => Some(service(column, |descriptor| &descriptor.name)?),
            SERVICE_VERSION => Some(service(column, |descriptor| &descriptor.version)?),
            DEPLOYMENT_ENVIRONMENT => dimensions.environment.as_deref().map(|environment| {
                Arc::new(StringArray::from(vec![environment; subjects.len()])) as ArrayRef
            }),
            SUBJECT_KIND => Some(subject(|descriptor| descriptor.kind.wire_name())),
            SUBJECT_NAME => Some(subject(|descriptor| &descriptor.name)),
            SUBJECT_VERSION => Some(subject(|descriptor| &descriptor.version)),
            _ => None,
        };
        if let Some(stamped) = stamped {
            *column = stamped;
        }
    }
    Ok(())
}

/// Returns the caller's user fields, in order, without the managed columns.
///
/// Every stamped column is excluded from the user projection and
/// materialized in its declared slot by [`managed_arrays`], regardless of
/// whether the caller supplied it: `run_id` so the canonical nullable column
/// is stamped exactly once, and `subject_card_uid` so only its authorized
/// value is stamped.
fn user_fields(rows: &RecordBatch) -> Vec<Field> {
    rows.schema()
        .fields()
        .iter()
        .filter(|field| !is_managed_column(field.name()))
        .map(|field| field.as_ref().clone())
        .collect()
}

/// Returns the caller's user columns, in order, without the managed columns;
/// the column-wise twin of [`user_fields`].
fn user_columns(rows: &RecordBatch) -> Vec<ArrayRef> {
    rows.schema()
        .fields()
        .iter()
        .zip(rows.columns())
        .filter(|(field, _)| !is_managed_column(field.name()))
        .map(|(_, column)| Arc::clone(column))
        .collect()
}

/// The per-batch values the managed columns are stamped from.
struct ManagedValues<'a> {
    /// Source of the trusted pair stamped as `sub_principal_id` and
    /// `act_principal_id`.
    attribution: StampedAttribution,
    /// Authorized `subject_card_uid` of each row, in row order.
    card_uid: ArrayRef,
    /// Request identity stamped as `wyrd_request_id`.
    request_id: &'a RequestId,
    /// Admission instant stamped as `wyrd_ingested_at`.
    receipt_micros: i64,
    /// Caller `run_id` column lifted out of the user projection, if supplied.
    caller_run_id: Option<ArrayRef>,
    /// Verified workload a frame-attributed write stamps on every row.
    workload: Option<&'a CardUid>,
}

/// Builds the stamped `name` principal column of `rows` from `attribution`.
///
/// A frame pair fills every row with the principal `pick` selects. A
/// row-attributed frame keeps the rows' own `name` column, after checking that
/// it is `Utf8` and every value is a principal id, so the stamped column holds
/// only well-formed principals whichever source named them.
///
/// # Errors
///
/// Returns [`ScribeError::InvalidFrame`] when a row-attributed frame has no
/// `name` column, or it is not `Utf8`, holds a null, or holds a value that is
/// not a principal id.
fn principal_column(
    rows: &RecordBatch,
    attribution: StampedAttribution,
    name: &str,
    pick: fn(Attribution) -> PrincipalId,
) -> Result<ArrayRef, ScribeError> {
    match attribution {
        StampedAttribution::Frame(pair) => Ok(Arc::new(StringArray::from(vec![
            pick(pair)
                .to_string();
            rows.num_rows()
        ]))),
        StampedAttribution::Rows => {
            let column = rows.column_by_name(name).ok_or(ScribeError::InvalidFrame)?;
            let values = column
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or(ScribeError::InvalidFrame)?;
            let valid = values.null_count() == 0
                && values
                    .iter()
                    .flatten()
                    .all(|value| PrincipalId::from_str(value).is_ok());
            valid
                .then(|| Arc::clone(column))
                .ok_or(ScribeError::InvalidFrame)
        }
    }
}

/// Returns a row-attributed frame's own `name` column, if it carries one.
///
/// A trusted producer may carry a managed value per row; the column must be
/// `Utf8` and every present value must satisfy `valid`, so a carried value is
/// as well-formed as one Scribe derives itself. A null stays null.
///
/// # Errors
///
/// Returns [`ScribeError::InvalidFrame`] when the column is not `Utf8` or a
/// present value fails `valid`.
fn carried_column(
    rows: &RecordBatch,
    name: &str,
    valid: fn(&str) -> bool,
) -> Result<Option<ArrayRef>, ScribeError> {
    let Some(column) = rows.column_by_name(name) else {
        return Ok(None);
    };
    let values = column
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or(ScribeError::InvalidFrame)?;
    values
        .iter()
        .flatten()
        .all(valid)
        .then(|| Some(Arc::clone(column)))
        .ok_or(ScribeError::InvalidFrame)
}

/// Builds one array per managed column, in declared order.
///
/// The layout — which columns, in which order, with which type — comes from
/// [`MANAGED_COLUMNS`](crate::tables::managed_columns::MANAGED_COLUMNS); this
/// function supplies only each column's values; `wyrd_ingested_at` is the
/// admission instant.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when a declared managed column has no
/// stamping rule here, and [`ScribeError::InvalidFrame`] when a
/// row-attributed frame's principal column is missing or malformed, or its
/// workload or request column is malformed.
fn managed_arrays(
    rows: &RecordBatch,
    values: &ManagedValues<'_>,
) -> Result<Vec<ArrayRef>, ScribeError> {
    let row_count = rows.num_rows();
    let admitted_at = Arc::new(
        TimestampMicrosecondArray::from(vec![values.receipt_micros; row_count])
            .with_timezone(iceberg::arrow::UTC_TIME_ZONE),
    ) as ArrayRef;
    MANAGED_COLUMNS
        .iter()
        .map(|column| {
            Ok(match column.field.name {
                RUN_ID => values.caller_run_id.as_ref().map_or_else(
                    || Arc::new(StringArray::from(vec![None::<&str>; row_count])) as ArrayRef,
                    Arc::clone,
                ),
                WORKLOAD_CARD_UID => match values.attribution {
                    StampedAttribution::Frame(_) => {
                        Arc::new(StringArray::from(vec![
                            values.workload.map(CardUid::as_str);
                            row_count
                        ]))
                    }
                    StampedAttribution::Rows => carried_column(rows, WORKLOAD_CARD_UID, |value| {
                        CardUid::from_str(value).is_ok()
                    })?
                    .unwrap_or_else(|| Arc::new(StringArray::from(vec![None::<&str>; row_count]))),
                },
                SUBJECT_CARD_UID => Arc::clone(&values.card_uid),
                SUB_PRINCIPAL_ID => {
                    principal_column(rows, values.attribution, SUB_PRINCIPAL_ID, |pair| {
                        pair.sub_principal_id
                    })?
                }
                ACT_PRINCIPAL_ID => {
                    principal_column(rows, values.attribution, ACT_PRINCIPAL_ID, |pair| {
                        pair.act_principal_id
                    })?
                }
                WYRD_REQUEST_ID => {
                    let carried = match values.attribution {
                        StampedAttribution::Frame(_) => None,
                        StampedAttribution::Rows => {
                            carried_column(rows, WYRD_REQUEST_ID, |value| {
                                RequestId::parse(value).is_ok()
                            })?
                        }
                    };
                    carried.unwrap_or_else(|| {
                        Arc::new(StringArray::from(vec![
                            values.request_id.as_str();
                            row_count
                        ]))
                    })
                }
                WYRD_INGESTED_AT => Arc::clone(&admitted_at),
                WYRD_ROW_ID => stamp_row_ids(row_count)?,
                other => {
                    return Err(ScribeError::Internal {
                        detail: format!("managed column {other} has no stamping rule"),
                    });
                }
            })
        })
        .collect()
}

/// Mints `row_count` strictly monotonic 16-byte UUIDv7 values for `wyrd_row_id`.
///
/// Uses a per-batch [`ContextV7`] so even large batches admitted within one
/// millisecond receive strictly increasing, unique 16-byte identifiers.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] if building the fixed-width Arrow array
/// fails.
fn stamp_row_ids(row_count: usize) -> Result<ArrayRef, ScribeError> {
    let mut builder = FixedSizeBinaryBuilder::with_capacity(row_count, 16);
    let context = ContextV7::new();
    for _ in 0..row_count {
        let id = Uuid::new_v7(Timestamp::now(&context));
        builder
            .append_value(id.as_bytes())
            .map_err(|err| ScribeError::Internal {
                detail: format!("failed to append {WYRD_ROW_ID}: {err}"),
            })?;
    }
    Ok(Arc::new(builder.finish()) as ArrayRef)
}

mod workers;
#[cfg(test)]
use workers::ReplayRetirementSettlement;
use workers::on_lane;
pub(crate) use workers::{
    AssembleClaimOp, EncodeDirectOp, PrepareDirectClaimOp, ScribePersistenceCpuOp,
    ScribePersistenceCpuResult, ScribeWalCleanup, ScribeWalIoOp, ScribeWalIoResult, StageMemberOp,
};
#[cfg(test)]
pub(crate) use workers::{HoldMemoryOp, WalHoldKind};
pub use workers::{ScribePersistenceCpuPool, ScribeWalIoPool};
#[cfg(test)]
mod tests;
