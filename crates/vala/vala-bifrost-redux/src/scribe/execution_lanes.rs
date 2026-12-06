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
use crate::scribe::stream_identity::StreamIdentity;
use crate::scribe::wal::{
    PreparedWalAppend, WalAppendResult, WalHandle, WalSegment, WalSegmentRef,
};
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
    pub(crate) fn admit(
        &self,
        tenant: Option<DataTenantId>,
    ) -> Result<Option<Operation>, ScribeError> {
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
pub(crate) struct DecodeContext<'a> {
    /// Source of the trusted subject/actor pair stamped on every row.
    pub(crate) attribution: StampedAttribution,
    /// Verified workload Service release a frame-attributed write stamps as
    /// `workload_card_uid`; ignored for row attribution.
    pub(crate) workload: Option<&'a CardUid>,
    /// Card UIDs every row's `subject_card_uid` is authorized against: the
    /// frame's attributed UIDs, or the principal's signed scope.
    pub(crate) card_scope: Option<&'a [CardUid]>,
    /// Accepted context the shared Service, environment, and subject
    /// dimensions are stamped from; `None` keeps each row's own values.
    pub(crate) dimensions: Option<&'a crate::tables::FrameDimensions>,
    /// Caller-supplied fingerprint required of the caller-owned source
    /// schema; `None` leaves conformance to the registered schema as the only
    /// schema authority.
    pub(crate) expected_schema_fingerprint: Option<SchemaFingerprint>,
    /// Stable request identity stamped into every accepted row.
    pub(crate) request_id: &'a RequestId,
    /// Admission instant in epoch microseconds, read once per batch and
    /// stamped as `wyrd_ingested_at`.
    pub(crate) receipt_micros: i64,
    /// Canonical built-in whose physical identity this decode must preserve.
    ///
    /// `Some` only for a canonical signal table. A dynamic or pre-declared
    /// table leaves this `None` and keeps the existing catalog-fingerprint
    /// check.
    pub(crate) definition: Option<&'static crate::tables::BuiltinTableDefinition>,
    /// Registered Iceberg schema whose field ids every stamped batch carries.
    ///
    /// `None` only for the embedded engine seam, which has no catalog owner
    /// and writes objects that no registered table promotes.
    pub(crate) registered_schema: Option<&'a Arc<IcebergSchema>>,
    /// The ingress lane's remembered conform plans; `None` builds the plan
    /// for every batch.
    pub(crate) conform: Option<&'a ConformPlans>,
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
fn conform_to_registered(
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
struct ConformPlan {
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
    fn build(sent: &Schema, registered: &IcebergSchema) -> Result<Self, ScribeError> {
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
    fn apply(&self, rows: &RecordBatch) -> Result<RecordBatch, ScribeError> {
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
pub(crate) struct ConformPlans {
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
fn enforce_dynamic_variants(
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
fn stamp_correlation_columns(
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

/// Closed set of CPU work permitted after admission has returned.
#[derive(Debug)]
pub(crate) enum ScribePersistenceCpuOp {
    /// Encode one frozen generation into durable staged runs.
    StageMember(Box<StageMemberOp>),
    /// Merge one claim's staged runs into rolling sealed objects.
    AssembleClaim(Box<AssembleClaimOp>),
    /// Encode one target-size generation into its direct claim's objects.
    EncodeDirect(Box<EncodeDirectOp>),
    RestoreReplay {
        replayed: Box<ReplayedSealKey>,
    },
    /// Test-only stalled work proving a detached job retains its root owner.
    ///
    /// Boxed like every sibling so this test-only variant does not set the
    /// size of the operation every production submission moves through.
    #[cfg(test)]
    HoldMemory(Box<HoldMemoryOp>),
}

/// Move-only inputs for the test-only stalled-ownership persistence job.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct HoldMemoryOp {
    /// Root-backed bytes that must remain charged through job completion.
    memory: crate::resources::ScribeMemoryLease,
    /// Deterministic signal emitted after the detached job owns the lease.
    started: std::sync::mpsc::SyncSender<()>,
    /// Deterministic release gate controlled by the cancellation test.
    release: std::sync::mpsc::Receiver<()>,
}

/// Move-only inputs for staging one frozen generation onto the staging volume.
///
/// Staging is the blocking half of the durable boundary the WAL retires
/// against, so it runs on the same bounded lane as Parquet encoding rather
/// than on a runtime thread: the rows are sorted, encoded, fsynced, and
/// preflighted before the operation returns.
#[derive(Debug)]
pub(crate) struct StageMemberOp {
    /// Frozen generation staged without retaining the shard actor.
    pub(crate) frozen: Box<FrozenMemtable>,
    /// Tenant-qualified physical table binding.
    pub(crate) binding: TenantTableBinding,
    /// Physical write recipe resolved before the lane was entered.
    pub(crate) recipe: crate::scribe::write_recipe::WriteRecipe,
    /// Shard, epoch, node, and WAL facts describing where the rows came from.
    pub(crate) origin: crate::scribe::member_stager::StagedMemberOrigin,
    /// Scribe capability charged for the batches the writer materializes.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner of the staged namespace the runs are written into.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Move-only inputs for merging one claim's staged runs into sealed objects.
///
/// The merge decodes one bounded batch per member at a time, which is CPU and
/// allocation bound rather than IO bound, so it belongs on the same lane as
/// encoding rather than on a runtime thread serving other shards.
#[derive(Debug)]
pub(crate) struct AssembleClaimOp {
    /// Claim whose members are being merged.
    pub(crate) claim: Box<crate::scribe::assembly::StagingClaim>,
    /// Runs gathered and re-validated for that claim.
    pub(crate) runs: Box<crate::scribe::claim_assembly::ClaimRuns>,
    /// Object storage the sealed objects stream into.
    pub(crate) remote: crate::scribe::parquet_writer::RemoteObjects,
    /// Scribe capability charged for the batches the writer materializes.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner holding the schema and layout the claim merges under.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Move-only inputs for encoding one target-size generation into the sealed
/// objects its direct claim publishes, without a local run.
#[derive(Debug)]
pub(crate) struct EncodeDirectOp {
    /// Frozen generation encoded without retaining the shard actor.
    pub(crate) frozen: Box<FrozenMemtable>,
    /// The direct claim the objects are sealed for.
    pub(crate) direct: Box<crate::scribe::staging_runtime::DirectClaim>,
    /// Object storage the sealed object streams into.
    pub(crate) remote: crate::scribe::parquet_writer::RemoteObjects,
    /// Scribe capability charged for the batches the writer materializes.
    pub(crate) memory: crate::resources::ScribeResources,
    /// Pod-level owner of the staged lifecycle.
    pub(crate) staging: std::sync::Arc<crate::scribe::staging_runtime::ScribeStagingRuntime>,
}

/// Results produced by [`ScribePersistenceCpuPool`].
#[derive(Debug)]
pub(crate) enum ScribePersistenceCpuResult {
    ReplayRestored(Box<FrozenMemtable>),
    MemberStaged(Box<crate::scribe::member_stager::StagedRuns>),
    ClaimAssembled(Box<crate::scribe::claim_assembly::AssembledClaim>),
    DirectEncoded(Box<crate::scribe::parquet_writer::BoundedParquetArtifactSet>),
}

/// Executes one persistence operation after it has moved onto a Rayon worker.
///
/// Keeping dispatch inside the detached worker preserves ownership of root
/// memory for native and OTLP production even when the async submitter is
/// cancelled.
///
/// # Errors
///
/// Returns the stable preprocessing, projection, encoding, replay, or
/// test-synchronization error produced by the selected operation.
/// Runs one Scribe CPU job on its Rayon worker, on a shared process CPU lane
/// as `tenant`'s Bifrost work when the pool has joined the lanes.
///
/// The job begins its own non-cancellable operation: Scribe keeps its own
/// queue bounds and byte admission, and acknowledged durable work must not
/// be a pressure victim. Request-path jobs pass their frame's tenant;
/// persistence jobs mix tenants and pass `None`.
fn on_lane<T>(
    workloads: Option<&WorkloadManager>,
    tenant: Option<DataTenantId>,
    job: impl FnOnce() -> T,
) -> T {
    let Some(workloads) = workloads else {
        return job();
    };
    let operation = workloads.begin(Workload::Bifrost, tenant, None);
    workloads.lanes().run_blocking(operation.context(), job)
}

fn execute_persistence_operation(
    operation: ScribePersistenceCpuOp,
) -> Result<ScribePersistenceCpuResult, ScribeError> {
    match operation {
        ScribePersistenceCpuOp::StageMember(operation) => stage_member(*operation),
        ScribePersistenceCpuOp::AssembleClaim(operation) => assemble_claim(*operation),
        ScribePersistenceCpuOp::EncodeDirect(operation) => {
            let EncodeDirectOp {
                frozen,
                direct,
                remote,
                memory,
                staging,
            } = *operation;
            staging
                .encode_direct(
                    &direct,
                    &frozen,
                    crate::scribe::parquet_writer::ArtifactDestination::Remote(&remote),
                    memory,
                )
                .map(|artifacts| ScribePersistenceCpuResult::DirectEncoded(Box::new(artifacts)))
        }
        ScribePersistenceCpuOp::RestoreReplay { replayed } => {
            let frozen = crate::scribe::memtable::Memtable::decode_replayed(&replayed)?;
            Ok(ScribePersistenceCpuResult::ReplayRestored(Box::new(frozen)))
        }
        #[cfg(test)]
        ScribePersistenceCpuOp::HoldMemory(held) => {
            let HoldMemoryOp {
                memory,
                started,
                release,
            } = *held;
            started.send(()).map_err(|error| ScribeError::Internal {
                detail: format!("stalled ownership test could not signal start: {error}"),
            })?;
            release.recv().map_err(|error| ScribeError::Internal {
                detail: format!("stalled ownership test release failed: {error}"),
            })?;
            drop(memory);
            Err(ScribeError::Internal {
                detail: "stalled ownership test completed".to_owned(),
            })
        }
    }
}

/// Encodes one frozen generation into durable staged runs.
///
/// The context the runs are recorded under is the one they are encoded with,
/// so a later merge of this member cannot pick up a schema or sort order the
/// rows were not written against.
///
/// # Errors
///
/// Returns the staging failure when the member directory, encoding, fsync,
/// preflight, or durable byte admission refuses the member.
fn stage_member(operation: StageMemberOp) -> Result<ScribePersistenceCpuResult, ScribeError> {
    let StageMemberOp {
        frozen,
        binding,
        recipe,
        origin,
        memory,
        staging,
    } = operation;
    let context = crate::scribe::staging_runtime::ClaimContext {
        schema: std::sync::Arc::clone(&frozen.schema),
        layout: (*recipe.layout).clone(),
        sort_order_id: recipe.sort_order_id,
        binding: binding.clone(),
    };
    staging
        .encode_member(
            crate::scribe::member_stager::StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &recipe.layout,
                origin,
                memory,
                ready_at: chrono::Utc::now(),
            },
            context,
        )
        .map(|staged| ScribePersistenceCpuResult::MemberStaged(Box::new(staged)))
}

/// Merges one claim's staged runs into rolling sealed objects.
///
/// # Errors
///
/// Returns the assembly failure when a run cannot be decoded, the writer
/// refuses a batch, or the merge writes a different number of rows than the
/// claim's members promised.
fn assemble_claim(operation: AssembleClaimOp) -> Result<ScribePersistenceCpuResult, ScribeError> {
    let AssembleClaimOp {
        claim,
        runs,
        remote,
        memory,
        staging,
    } = operation;
    staging
        .assemble(
            &claim,
            crate::scribe::staging_runtime::AssembleRequest {
                runs: &runs,
                destination: crate::scribe::parquet_writer::ArtifactDestination::Remote(&remote),
                memory,
            },
        )
        .map(|assembled| ScribePersistenceCpuResult::ClaimAssembled(Box::new(assembled)))
}

/// Bounded persistence CPU lane for day splitting and WAL serialization.
#[derive(Debug, Clone)]
pub struct ScribePersistenceCpuPool {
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
    /// The process workload manager whose CPU lanes every job runs on, once
    /// the pool joins them at Scribe build.
    workloads: Option<WorkloadManager>,
}

impl ScribePersistenceCpuPool {
    /// Runs every later job on the process CPU lanes as Bifrost work.
    pub(crate) fn join_lanes(&mut self, workloads: &WorkloadManager) {
        self.workloads = Some(workloads.clone());
    }

    /// Closes admission to the persistence CPU lane without waiting for active Rayon work.
    pub(crate) fn close(&self) {
        self.permits.close();
    }
    /// Builds a persistence CPU lane with the fixed test queue bound.
    ///
    /// Production boot always states its own bound through
    /// [`Self::try_new_with_capacity`]; only bounded tests want a default.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed.
    #[cfg(test)]
    pub(crate) fn new(worker_count: usize) -> Self {
        Self::new_with_capacity(worker_count, 64)
    }

    /// Build the fixed persistence CPU lane with an explicit queue bound.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed.
    pub fn new_with_capacity(worker_count: usize, capacity: usize) -> Self {
        Self::try_new_with_capacity(worker_count, capacity)
            .expect("Scribe persistence Rayon pool must be constructible")
    }

    /// Fallible pool builder used by server boot.
    pub fn try_new_with_capacity(
        worker_count: usize,
        capacity: usize,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        let capacity = capacity.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count.max(1))
            .thread_name(|index| format!("wyrd-scribe-persistence-cpu-{index}"))
            .build()?;
        register_lane_gauges("persistence");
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
            workloads: None,
        })
    }

    /// Returns how many Rayon threads run this lane's work.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.pool.current_num_threads()
    }

    /// Acquires one application-level persistence lane permit.
    ///
    /// A saturated lane waits on the bounded semaphore and records one
    /// saturation event; a closed lane refuses the operation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the persistence lane is closed.
    async fn acquire_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ScribeError> {
        match Arc::clone(&self.permits).try_acquire_owned() {
            Ok(permit) => Ok(permit),
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                self.saturation_events.fetch_add(1, Ordering::Relaxed);
                Arc::clone(&self.permits)
                    .acquire_owned()
                    .await
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("persistence CPU lane closed: {error}"),
                    })
            }
            Err(tokio::sync::TryAcquireError::Closed) => Err(ScribeError::Internal {
                detail: "persistence CPU lane closed".to_owned(),
            }),
        }
    }

    /// Runs one persistence CPU operation on the fixed Rayon pool.
    ///
    /// The operation and every root-backed owner it contains move into the
    /// detached worker. Dropping the async waiter therefore cannot release
    /// admitted memory before the worker exits.
    ///
    /// # Errors
    ///
    /// Returns the operation error, a stable panic refusal, or an internal
    /// error when the worker drops its result channel.
    pub(crate) async fn submit(
        &self,
        operation: ScribePersistenceCpuOp,
    ) -> Result<ScribePersistenceCpuResult, ScribeError> {
        let permit = self.acquire_permit().await?;
        let depth = Arc::clone(&self.depth);
        let drained = Arc::clone(&self.drained);
        let panics = Arc::clone(&self.panics);
        let completed = Arc::clone(&self.completed);
        let failed = Arc::clone(&self.failed);
        let (sender, receiver) = oneshot::channel();
        depth.fetch_add(1, Ordering::AcqRel);
        record_lane_enqueued("persistence");
        let active = Arc::clone(&self.active);
        let workloads = self.workloads.clone();
        self.pool.spawn_fifo(move || {
            let started = std::time::Instant::now();
            active.fetch_add(1, Ordering::AcqRel);
            record_lane_started("persistence");
            let result = catch_unwind(AssertUnwindSafe(|| {
                on_lane(workloads.as_ref(), None, || {
                    execute_persistence_operation(operation)
                })
            }));
            depth.fetch_sub(1, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            record_lane_finished("persistence");
            drained.notify_waiters();
            drop(permit);
            let result = result.unwrap_or_else(|_| {
                panics.fetch_add(1, Ordering::Relaxed);
                Err(ScribeError::Internal {
                    detail: "Scribe persistence CPU worker panicked".to_owned(),
                })
            });
            if result.is_ok() {
                completed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
            record_lane_job("persistence", result.is_ok(), started.elapsed());
            let _ = sender.send(result);
        });
        receiver.await.map_err(|_| ScribeError::Internal {
            detail: "Scribe persistence CPU worker dropped its result".to_owned(),
        })?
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

/// Closed set of filesystem work permitted on the WAL IO lane.
#[derive(Debug)]
pub(crate) enum ScribeWalIoOp {
    /// Writes one group's ingress slices, in order, in one WAL IO operation
    /// while retaining every root owner whose payloads it holds.
    WriteIngressSlices {
        /// Fixed shard WAL handle receiving the prepared slices.
        wal: WalHandle,
        /// Move-only current IPC payloads and framing facts, in WAL order.
        appends: Vec<PreparedWalAppend>,
        /// Root leases retained until the detached WAL writes return.
        memory: Vec<crate::resources::ScribeMemoryLease>,
    },
    /// Writes one group's prepared records, in order, in one WAL IO operation.
    WritePrepared {
        /// Fixed shard WAL handle receiving the records.
        wal: WalHandle,
        /// Prepared records in WAL order.
        appends: Vec<PreparedWalAppend>,
    },
    SyncWal {
        wal: WalHandle,
        segments: Vec<Arc<WalSegment>>,
    },
    /// Replays one recovery inventory while pinning the current segment in the
    /// existing WAL owner; an error or cancellation retains unread source bytes.
    ReplayDirectoryStream {
        path: PathBuf,
        /// Existing WAL writer whose retirement references pin the segment being read.
        wal: Arc<crate::scribe::wal::WalWriter>,
        /// Replacement actor stream whose lower same-node epochs are eligible.
        recovery_stream: StreamIdentity,
        shard_senders: Vec<mpsc::Sender<crate::scribe::shards::ShardCommand>>,
        memory: ScribeResources,
        /// Cooperative shutdown flag checked between replay records and settlements.
        cancelled: Arc<AtomicBool>,
        /// Acknowledgement fences that let a shard chain end at a bad record
        /// in its unacknowledged tail; `None` fails every bad record closed.
        fences: Option<crate::scribe::replay::ReplayFences>,
    },
    RetireWal {
        wal: WalHandle,
        /// Segments to release, each with the bound below which the shard's
        /// appends to it are retired.
        segments: Vec<(WalSegmentRef, crate::scribe::wal::WalLsn)>,
    },
}

/// Results produced by [`ScribeWalIoPool`].
#[derive(Debug)]
pub(crate) enum ScribeWalIoResult {
    /// Every ingress slice of one group was accepted by its WAL owner.
    IngressSlicesWritten {
        /// WAL append identities, in the submitted order.
        results: Vec<WalAppendResult>,
        /// Root leases returned after detached WAL work completed.
        memory: Vec<crate::resources::ScribeMemoryLease>,
    },
    /// Every prepared record of one operation was written, in submitted order.
    WalWritten {
        /// WAL append identities, in the submitted order.
        results: Vec<WalAppendResult>,
    },
    WalSynced,
    Completed,
    /// Reports a fully settled in-worker replay after each manifest was durably
    /// advanced before generation retirement and all safe reader pins closed.
    ReplayStreamCompleted {
        /// Number of restored immutable generations.
        restored: usize,
        /// Maximum completed retirements awaiting settlement at one time.
        retirement_high_water: usize,
    },
}

/// One shard's coalescing WAL cleanup backlog.
///
/// The shard owner hands off physical retirement here and never waits for
/// it. At most one batch per shard runs at a time;
/// everything handed off while it runs merges into the next batch, so a slow
/// disk grows one batch's segment list instead of the number of waiting
/// tasks. Retirement segments are concatenated, never deduplicated: each one
/// releases one WAL reference. A failed batch is not re-queued, because
/// releasing its references again would double-count them; the WAL keeps
/// failed deletions deferred and retries them on its next pass.
#[derive(Debug, Clone)]
pub(crate) struct ScribeWalCleanup {
    lane: ScribeWalIoPool,
    wal: WalHandle,
    backlog: Arc<std::sync::Mutex<WalCleanupBacklog>>,
}

/// Work handed to a [`ScribeWalCleanup`] and not yet taken by a batch.
#[derive(Debug, Default)]
struct WalCleanupBacklog {
    /// WAL references to release, one per entry, each with its append bound.
    retire: Vec<(WalSegmentRef, crate::scribe::wal::WalLsn)>,
    /// Callers answered once the batch holding their request finishes.
    waiters: Vec<oneshot::Sender<Result<(), ScribeError>>>,
    /// Whether a batch task is running; it drains the backlog before exiting.
    running: bool,
}

impl WalCleanupBacklog {
    /// Whether no work or waiter is left for a batch.
    fn is_empty(&self) -> bool {
        self.retire.is_empty() && self.waiters.is_empty()
    }
}

impl ScribeWalCleanup {
    /// Creates the cleanup backlog for one shard's WAL handle.
    pub(crate) fn new(lane: ScribeWalIoPool, wal: WalHandle) -> Self {
        Self {
            lane,
            wal,
            backlog: Arc::default(),
        }
    }

    /// Releases one WAL reference per segment in the background, and the
    /// shard's append claims below `below`.
    pub(crate) fn retire(&self, segments: Vec<WalSegmentRef>, below: crate::scribe::wal::WalLsn) {
        if segments.is_empty() {
            return;
        }
        self.enqueue(|backlog| {
            backlog
                .retire
                .extend(segments.into_iter().map(|segment| (segment, below)));
        });
    }

    /// Answers `response` once every cleanup handed off before this call has
    /// finished. Failed cleanup is logged and left deferred in the WAL, so
    /// the answer marks the boundary, not the outcome.
    pub(crate) fn answer_when_finished(&self, response: oneshot::Sender<Result<(), ScribeError>>) {
        self.enqueue(|backlog| backlog.waiters.push(response));
    }

    /// Returns a receiver answered as [`Self::answer_when_finished`] does.
    #[cfg(test)]
    pub(crate) fn finished(&self) -> oneshot::Receiver<Result<(), ScribeError>> {
        let (sender, receiver) = oneshot::channel();
        self.answer_when_finished(sender);
        receiver
    }

    /// Locks the backlog. It holds only plain lists that no panic can leave
    /// half-updated, so a poisoned lock still guards valid state.
    fn lock(&self) -> std::sync::MutexGuard<'_, WalCleanupBacklog> {
        self.backlog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds work and starts a batch task unless one is already running.
    fn enqueue(&self, add: impl FnOnce(&mut WalCleanupBacklog)) {
        let mut backlog = self.lock();
        add(&mut backlog);
        if std::mem::replace(&mut backlog.running, true) {
            return;
        }
        drop(backlog);
        let cleanup = self.clone();
        self.lane
            .spawn_background(async move { cleanup.run().await });
    }

    /// Runs batches until the backlog is empty, then clears `running` under
    /// the same lock, so a later hand-off starts a new task.
    async fn run(&self) {
        loop {
            let batch = {
                let mut backlog = self.lock();
                if backlog.is_empty() {
                    backlog.running = false;
                    return;
                }
                let batch = std::mem::take(&mut *backlog);
                backlog.running = true;
                batch
            };
            if !batch.retire.is_empty() {
                self.lane
                    .run_background(ScribeWalIoOp::RetireWal {
                        wal: self.wal.clone(),
                        segments: batch.retire,
                    })
                    .await;
            }
            for waiter in batch.waiters {
                let _ = waiter.send(Ok(()));
            }
        }
    }
}

/// Bounded filesystem lane for WAL append, sync, replay support, and retirement.
#[derive(Debug, Clone)]
pub struct ScribeWalIoPool {
    /// Rayon executor dedicated to bounded WAL filesystem operations.
    pool: Arc<rayon::ThreadPool>,
    /// Queue permits bounding active and waiting WAL operations.
    permits: Arc<Semaphore>,
    /// Current queued and active operation count.
    depth: Arc<AtomicUsize>,
    /// Current operations executing on Rayon workers.
    active: Arc<AtomicUsize>,
    /// Worker panics converted into typed failures.
    panics: Arc<AtomicU64>,
    /// Successfully completed WAL operations.
    completed: Arc<AtomicU64>,
    /// WAL operations that returned a typed failure.
    failed: Arc<AtomicU64>,
    /// Times admission encountered a full WAL queue.
    saturation_events: Arc<AtomicU64>,
    /// Notification used by bounded drain waiters.
    drained: Arc<Notify>,
    /// Bounds running background cleanup to the pool's extra threads, so
    /// retirement never holds a configured worker that appends and syncs need.
    background_permits: Arc<Semaphore>,
    /// Background jobs spawned and not yet terminal, including those still
    /// waiting for a background permit; drain waits for them too.
    background: Arc<AtomicUsize>,
    /// Deterministic synchronization delay used by approved test harnesses.
    sync_delay: std::time::Duration,
    /// Maximum admitted WAL operations.
    capacity: usize,
    /// Retire operations submitted through the production lane in unit tests.
    #[cfg(test)]
    retire_submissions: Arc<AtomicU64>,
    /// Sync operations submitted through the production lane in unit tests.
    #[cfg(test)]
    sync_submissions: Arc<AtomicU64>,
    /// Record write operations submitted through the production lane in unit tests.
    #[cfg(test)]
    write_submissions: Arc<AtomicU64>,
    /// One armed hold on the next operation of one kind: the worker reports
    /// the completed operation and keeps its result until the holder
    /// releases it.
    #[cfg(test)]
    sync_hold: Arc<std::sync::Mutex<Option<(WalHoldKind, WalSyncHold)>>>,
}

/// The WAL operation kind a test hold catches.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalHoldKind {
    /// [`ScribeWalIoOp::SyncWal`].
    Sync,
    /// [`ScribeWalIoOp::RetireWal`].
    Retire,
}

#[cfg(test)]
impl WalHoldKind {
    /// Reports whether `operation` is of this kind.
    fn matches(self, operation: &ScribeWalIoOp) -> bool {
        matches!(
            (self, operation),
            (Self::Sync, ScribeWalIoOp::SyncWal { .. })
                | (Self::Retire, ScribeWalIoOp::RetireWal { .. })
        )
    }
}

/// A test hold placed on one WAL operation after it completes.
#[cfg(test)]
#[derive(Debug)]
struct WalSyncHold {
    /// Fired by the worker once the held sync has completed.
    reached: oneshot::Sender<()>,
    /// Ends the hold; a dropped sender also releases it.
    release: std::sync::mpsc::Receiver<()>,
}

impl ScribeWalIoPool {
    /// Closes admission to the WAL IO lane without waiting for active Rayon work.
    pub(crate) fn close(&self) {
        self.permits.close();
    }
    /// Build the fixed WAL IO lane.
    #[cfg(test)]
    pub(crate) fn new(worker_count: usize) -> Self {
        Self::new_with_capacity(worker_count, WAL_IO_QUEUE_ITEMS)
    }

    /// Build the fixed WAL IO lane with an explicit queue bound.
    ///
    /// # Panics
    ///
    /// Panics if the fixed Rayon pool cannot be constructed.
    pub fn new_with_capacity(worker_count: usize, capacity: usize) -> Self {
        Self::try_new_with_capacity(worker_count, capacity)
            .expect("Scribe WAL IO Rayon pool must be constructible")
    }

    /// Fallible pool builder used by server boot.
    pub fn try_new_with_capacity(
        worker_count: usize,
        capacity: usize,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        Self::try_new_with_capacity_and_delay(worker_count, capacity, std::time::Duration::ZERO)
    }

    /// Build the WAL lane with a deterministic sync delay for benchmark and
    /// failure-injection harnesses. Production boot passes zero delay.
    pub fn try_new_with_capacity_and_delay(
        worker_count: usize,
        capacity: usize,
        sync_delay: std::time::Duration,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        let capacity = capacity.max(1);
        let worker_count = worker_count.max(1);
        let background_slots = (worker_count / 2).max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count + background_slots)
            .thread_name(|index| format!("wyrd-scribe-wal-io-{index}"))
            .build()?;
        register_lane_gauges("wal_io");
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
            background_permits: Arc::new(Semaphore::new(background_slots)),
            background: Arc::new(AtomicUsize::new(0)),
            sync_delay,
            capacity,
            #[cfg(test)]
            retire_submissions: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            sync_submissions: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            write_submissions: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            sync_hold: Arc::default(),
        })
    }

    pub(crate) async fn submit(
        &self,
        operation: ScribeWalIoOp,
    ) -> Result<ScribeWalIoResult, ScribeError> {
        #[cfg(test)]
        if matches!(&operation, ScribeWalIoOp::RetireWal { .. }) {
            self.retire_submissions.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        if matches!(&operation, ScribeWalIoOp::SyncWal { .. }) {
            self.sync_submissions.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        if matches!(
            &operation,
            ScribeWalIoOp::WriteIngressSlices { .. } | ScribeWalIoOp::WritePrepared { .. }
        ) {
            self.write_submissions.fetch_add(1, Ordering::AcqRel);
        }
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                self.saturation_events.fetch_add(1, Ordering::Relaxed);
                self.permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|error| ScribeError::Internal {
                        detail: format!("WAL IO lane closed: {error}"),
                    })?
            }
            Err(tokio::sync::TryAcquireError::Closed) => {
                return Err(ScribeError::Internal {
                    detail: "WAL IO lane closed".to_owned(),
                });
            }
        };
        let depth = Arc::clone(&self.depth);
        let drained = Arc::clone(&self.drained);
        let panics = Arc::clone(&self.panics);
        let completed = Arc::clone(&self.completed);
        let failed = Arc::clone(&self.failed);
        let delay = self.sync_delay;
        let (sender, receiver) = oneshot::channel();
        #[cfg(test)]
        let hold = {
            let mut armed = self
                .sync_hold
                .lock()
                .expect("WAL sync hold lock must not be poisoned");
            armed
                .as_ref()
                .is_some_and(|(kind, _)| kind.matches(&operation))
                .then(|| armed.take().map(|(_, hold)| hold))
                .flatten()
        };
        depth.fetch_add(1, Ordering::AcqRel);
        record_lane_enqueued("wal_io");
        let active = Arc::clone(&self.active);
        let queued = std::time::Instant::now();
        self.pool.spawn_fifo(move || {
            record_lane_wait("wal_io", queued);
            let started = std::time::Instant::now();
            active.fetch_add(1, Ordering::AcqRel);
            record_lane_started("wal_io");
            let result = catch_unwind(AssertUnwindSafe(|| execute_wal_io(operation, delay)));
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.reached.send(());
                let _ = hold.release.recv();
            }
            depth.fetch_sub(1, Ordering::AcqRel);
            active.fetch_sub(1, Ordering::AcqRel);
            record_lane_finished("wal_io");
            drained.notify_waiters();
            drop(permit);
            let result = result.unwrap_or_else(|_| {
                panics.fetch_add(1, Ordering::Relaxed);
                Err(ScribeError::Internal {
                    detail: "Scribe WAL IO worker panicked".to_owned(),
                })
            });
            if result.is_ok() {
                completed.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
            record_lane_job("wal_io", result.is_ok(), started.elapsed());
            let _ = sender.send(result);
        });
        receiver.await.map_err(|_| ScribeError::Internal {
            detail: "Scribe WAL IO worker dropped its result".to_owned(),
        })?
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
    /// cannot be missed. Background jobs count from the moment they are
    /// spawned, so one still waiting for its permit is not missed either.
    pub(crate) async fn drain(&self) {
        wait_lane_drained(&self.background, &self.drained).await;
        wait_lane_drained(&self.depth, &self.drained).await;
    }

    /// Runs `work` as a detached background task that [`Self::drain`]
    /// waits for from the moment it is spawned.
    fn spawn_background(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        self.background.fetch_add(1, Ordering::AcqRel);
        let lane = self.clone();
        tokio::spawn(async move {
            work.await;
            lane.background.fetch_sub(1, Ordering::AcqRel);
            lane.drained.notify_waiters();
        });
    }

    /// Runs one cleanup operation under a background permit.
    ///
    /// The pool has one extra thread per permit, so the configured workers
    /// stay free for appends and syncs. A failure is logged, not returned:
    /// cleanup results change no owner state, and the WAL keeps a failed
    /// deletion deferred for its next pass.
    async fn run_background(&self, operation: ScribeWalIoOp) {
        let result = match Arc::clone(&self.background_permits).acquire_owned().await {
            Ok(_permit) => self.submit(operation).await,
            Err(error) => Err(ScribeError::Internal {
                detail: format!("WAL background permits closed: {error}"),
            }),
        };
        if let Err(error) = result {
            tracing::warn!(error = %error, "background WAL cleanup failed; the WAL keeps it deferred for the next retirement pass");
        }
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

    /// Returns retirement submissions observed at the production WAL lane boundary.
    #[cfg(test)]
    pub(crate) fn retire_submissions_for_test(&self) -> u64 {
        self.retire_submissions.load(Ordering::Acquire)
    }

    /// Returns sync submissions observed at the production WAL lane boundary.
    #[cfg(test)]
    pub(crate) fn sync_submissions_for_test(&self) -> u64 {
        self.sync_submissions.load(Ordering::Acquire)
    }

    /// Returns record write submissions observed at the production WAL lane boundary.
    #[cfg(test)]
    pub(crate) fn write_submissions_for_test(&self) -> u64 {
        self.write_submissions.load(Ordering::Acquire)
    }

    /// Holds the next submitted sync after it is durable.
    ///
    /// The returned receiver fires once that sync has completed on its worker;
    /// the worker keeps the result from its submitter until the returned
    /// sender sends or is dropped, so a test can observe a durable group while
    /// its IO completion is still outstanding.
    ///
    /// # Panics
    ///
    /// Panics if the hold lock is poisoned.
    #[cfg(test)]
    pub(crate) fn hold_next_sync_for_test(
        &self,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        self.hold_next_for_test(WalHoldKind::Sync)
    }

    /// Holds the next submitted operation of `kind` after it completes; see
    /// [`Self::hold_next_sync_for_test`].
    ///
    /// # Panics
    ///
    /// Panics if the hold lock is poisoned.
    #[cfg(test)]
    pub(crate) fn hold_next_for_test(
        &self,
        kind: WalHoldKind,
    ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, reached_rx) = oneshot::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        *self
            .sync_hold
            .lock()
            .expect("WAL sync hold lock must not be poisoned") =
            Some((kind, WalSyncHold { reached, release }));
        (reached_rx, release_tx)
    }
}

/// Executes one detached WAL operation while retaining its admitted owners.
///
/// # Errors
///
/// Returns the WAL append, synchronization, or retirement error produced by
/// the selected operation.
fn execute_wal_io(
    operation: ScribeWalIoOp,
    delay: std::time::Duration,
) -> Result<ScribeWalIoResult, ScribeError> {
    match operation {
        ScribeWalIoOp::WriteIngressSlices {
            wal,
            appends,
            memory,
        } => {
            let results = appends
                .into_iter()
                .map(|append| wal.append_prepared(append))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ScribeWalIoResult::IngressSlicesWritten { results, memory })
        }
        ScribeWalIoOp::WritePrepared { wal, appends } => {
            let results = appends
                .into_iter()
                .map(|append| wal.append_prepared(append))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ScribeWalIoResult::WalWritten { results })
        }
        ScribeWalIoOp::SyncWal { wal, segments } => {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            wal.sync_segments(&segments)?;
            Ok(ScribeWalIoResult::WalSynced)
        }
        ScribeWalIoOp::ReplayDirectoryStream {
            path,
            wal,
            recovery_stream,
            shard_senders,
            memory,
            cancelled,
            fences,
        } => execute_replay_directory_stream(
            &path,
            wal.as_ref(),
            recovery_stream,
            &shard_senders,
            &memory,
            &cancelled,
            fences.as_ref(),
        ),
        ScribeWalIoOp::RetireWal { wal, segments } => {
            wal.retire_segments_below(&segments)?;
            Ok(ScribeWalIoResult::Completed)
        }
    }
}

/// Replays one bounded WAL inventory and synchronously settles each shard handoff.
///
/// Cancellation is checked before every new shard send. Once sent, the response
/// is awaited before cancellation may terminate recovery, preserving one owner
/// and deterministic settlement.
///
/// # Errors
///
/// Returns [`ScribeError`] for discovery, admission, corruption, cancellation,
/// channel closure, shard restoration failure, or a failed fence lookup.
fn execute_replay_directory_stream(
    path: &Path,
    wal: &crate::scribe::wal::WalWriter,
    recovery_stream: StreamIdentity,
    shard_senders: &[mpsc::Sender<crate::scribe::shards::ShardCommand>],
    memory: &ScribeResources,
    cancelled: &AtomicBool,
    fences: Option<&crate::scribe::replay::ReplayFences>,
) -> Result<ScribeWalIoResult, ScribeError> {
    let mut restored = 0_usize;
    let lookup = |stream, shard| fences.map_or(Ok(None), |fences| fences.newest(stream, shard));
    let mut retirement_settlement = ReplayRetirementSettlement::new(path);
    crate::scribe::replay::replay_wal_directory_stream_accounted(
        path,
        Some(recovery_stream),
        Some(memory),
        Some(wal),
        Some(cancelled),
        fences.map(|_| &lookup as crate::scribe::wal::FenceLookup<'_>),
        |chunk| {
            if cancelled.load(Ordering::Acquire) {
                return Err(ScribeError::Internal {
                    detail: "WAL replay cancelled".to_owned(),
                });
            }
            let shard = chunk
                .states
                .values()
                .next()
                .map(|state| usize::from(state.shard_id))
                .ok_or_else(|| ScribeError::Internal {
                    detail: "replay chunk omitted reconstructed state".to_owned(),
                })?;
            if chunk
                .states
                .values()
                .any(|state| usize::from(state.shard_id) != shard)
            {
                return Err(ScribeError::Internal {
                    detail: "replay chunk crossed recorded shard lanes".to_owned(),
                });
            }
            let state_count = chunk.states.len();
            let (response, receiver) = tokio::sync::oneshot::channel();
            // A lane recorded under an earlier shard count maps onto the
            // running one; the owner retains the replayed segments by path.
            shard_senders[shard % shard_senders.len()]
                .blocking_send(crate::scribe::shards::ShardCommand::Replay {
                    chunk: Box::new(chunk),
                    response,
                })
                .map_err(|_| ScribeError::Internal {
                    detail: "replay owner dropped its command channel".to_owned(),
                })?;
            let outcome = receiver
                .blocking_recv()
                .map_err(|_| ScribeError::Internal {
                    detail: "replay owner dropped its completion response".to_owned(),
                })??;
            let recorded_shard = u8::try_from(shard).map_err(|_| ScribeError::Internal {
                detail: "replay chunk recorded shard exceeds the WAL header width".to_owned(),
            })?;
            for retirement in &outcome.retirements {
                retirement_settlement.settle(retirement, recorded_shard)?;
            }
            restored = restored.saturating_add(state_count);
            Ok(crate::scribe::replay::ReplayChunkSettlement {
                identity_memory: outcome.identity_memory,
            })
        },
    )?;
    Ok(ScribeWalIoResult::ReplayStreamCompleted {
        restored,
        retirement_high_water: retirement_settlement.high_water(),
    })
}

/// Settles one completed replay publication before accepting another response.
struct ReplayRetirementSettlement<'a> {
    /// Root containing the recovered stream manifests.
    wal_dir: &'a Path,
    /// Completed retirements currently awaiting durable settlement.
    pending: usize,
    /// Maximum pending count observed during this replay operation.
    high_water: usize,
}

impl<'a> ReplayRetirementSettlement<'a> {
    /// Creates an empty settlement owner for one WAL root.
    #[must_use]
    const fn new(wal_dir: &'a Path) -> Self {
        Self {
            wal_dir,
            pending: 0,
            high_water: 0,
        }
    }

    /// Durably advances one replay watermark before releasing its generation references.
    ///
    /// The watermark lands in the manifest of `recorded_shard`, the lane whose
    /// WAL segments held the replayed records, so it never covers another
    /// lane's records. The replay reader pins its current segment
    /// independently, so releasing a completed generation cannot unlink a
    /// segment that still has unread records.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when manifest publication or WAL retirement fails.
    fn settle(
        &mut self,
        retirement: &crate::scribe::shards::ReplayRetirement,
        recorded_shard: u8,
    ) -> Result<(), ScribeError> {
        self.pending = self.pending.saturating_add(1);
        self.high_water = self.high_water.max(self.pending);
        let manifest_path = crate::scribe::replay::shard_manifest_path(
            self.wal_dir,
            retirement.stream,
            recorded_shard,
        );
        let result = crate::scribe::manifest::advance(
            &manifest_path,
            retirement.stream,
            [(retirement.seal_key.clone(), retirement.sealed_lsn)],
        )
        .and_then(|()| retirement.wal.retire_segments(&retirement.segments));
        self.pending = self.pending.saturating_sub(1);
        result
    }

    /// Returns the maximum number of completed retirements retained simultaneously.
    #[must_use]
    const fn high_water(&self) -> usize {
        self.high_water
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use arrow::array::{Array, ArrayRef, Int64Array, StringArray, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use arrow::ipc::writer::StreamWriter;
    use arrow::record_batch::RecordBatch;
    use uuid::Uuid;
    use wyrd_runtime::{PermissionSet, Principal, PrincipalKind};
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::auth::PrincipalId;
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::BifrostError;
    use wyrd_spec::vala::managed_columns::{
        ACT_PRINCIPAL_ID, DEPLOYMENT_ENVIRONMENT, SERVICE_NAME, SERVICE_VERSION, SUB_PRINCIPAL_ID,
        SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME, SUBJECT_VERSION, WORKLOAD_CARD_UID,
        WYRD_INGESTED_AT, WYRD_REQUEST_ID, WYRD_ROW_ID,
    };

    use bytes::Bytes;

    use super::{
        DecodeContext, ReplayRetirementSettlement, ScribeIngressCpuPool, ScribePersistenceCpuOp,
        ScribePersistenceCpuPool, ScribeWalCleanup, ScribeWalIoOp, ScribeWalIoPool, WalHoldKind,
        WalSegmentRef, conform_to_registered, decode, decode_rows, record_lane_saturation,
        source_schema_fingerprint, stamp_correlation_columns, wait_lane_drained,
    };
    use crate::contracts::{IngressPayload, ScribeError, StampedAttribution};
    use crate::resources::{BifrostRole, BifrostRuntimeResources, ScribeMemoryCategory};
    use crate::schema::SchemaFingerprint;
    use crate::scribe::replay::ReplayedSealKey;
    use crate::scribe::seal_key::SealKey;
    use crate::scribe::stream_identity::StreamIdentity;
    use crate::tables::managed_columns::ensure_managed_columns;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    use wyrd_runtime::resources::{Workload, WorkloadManager};

    fn principal() -> Principal {
        Principal::new(
            PrincipalId::new(Uuid::now_v7()),
            PrincipalKind::User,
            crate::test_support::tenant(),
            PermissionSet::new(),
        )
    }

    /// Build the default stamping context these unit cases decode under.
    ///
    /// Every field but the principal, its Card UID scope, and the request
    /// identity is the production default.
    fn stamping_context<'a>(
        principal: &'a Principal,
        card_scope: Option<&'a [CardUid]>,
        request_id: &'a RequestId,
    ) -> super::DecodeContext<'a> {
        super::DecodeContext {
            definition: None,
            attribution: Attribution::direct(principal.id).into(),
            workload: principal.workload_uid.as_ref(),
            card_scope,
            dimensions: None,
            expected_schema_fingerprint: Some(SchemaFingerprint([0_u8; 32])),
            request_id,
            receipt_micros: receipt_now(),
            registered_schema: None,
            conform: None,
        }
    }

    /// The current admission instant, for fixtures whose event times are
    /// derived from the same clock.
    ///
    /// # Panics
    ///
    /// Panics when the system clock cannot be read as microseconds since the epoch.
    fn receipt_now() -> i64 {
        super::current_receipt_micros().expect("the receipt clock is readable")
    }

    fn batch(fields: Vec<Field>, columns: Vec<ArrayRef>) -> RecordBatch {
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("test batch")
    }

    #[test]
    fn stamping_preserves_untouched_user_array_identity() {
        let value = Arc::new(Int64Array::from(vec![1_i64, 2_i64])) as ArrayRef;
        let rows = batch(
            vec![Field::new("value", DataType::Int64, false)],
            vec![Arc::clone(&value)],
        );
        let stamped = stamp_correlation_columns(
            &rows,
            &stamping_context(&principal(), None, &RequestId::now_v7()),
        )
        .expect("stamp");
        let value_index = stamped.schema().index_of("value").expect("value column");
        assert!(Arc::ptr_eq(&value, stamped.column(value_index)));
    }

    /// Native stamping writes the complete canonical physical schema.
    ///
    /// # Panics
    ///
    /// Panics when stamping fails, when the stamped batch has no nullable all-null
    /// `run_id`, or when its fingerprint differs from the canonical managed schema
    /// for the same user field.
    #[test]
    fn native_stamping_materializes_nullable_run_id() {
        let rows = batch(
            vec![Field::new("value", DataType::Int64, false)],
            vec![Arc::new(Int64Array::from(vec![1_i64, 2_i64]))],
        );

        let stamped = stamp_correlation_columns(
            &rows,
            &stamping_context(&principal(), None, &RequestId::now_v7()),
        )
        .expect("stamp native batch");

        let run_id = stamped.schema().index_of("run_id").expect("run_id field");
        assert!(stamped.schema().field(run_id).is_nullable());
        assert_eq!(stamped.column(run_id).null_count(), stamped.num_rows());
        let expected = Schema::new(crate::tables::managed_columns::ensure_managed_columns(
            vec![Field::new("value", DataType::Int64, false)],
        ));
        assert_eq!(
            SchemaFingerprint::from_arrow_schema(stamped.schema().as_ref()),
            SchemaFingerprint::from_arrow_schema(&expected),
        );
    }

    /// The user columns the cast tests register, in Iceberg's Arrow form.
    fn cast_table_columns() -> Vec<Field> {
        let element = |data_type| Arc::new(Field::new("element", data_type, true));
        vec![
            Field::new("i", DataType::Int32, true),
            Field::new("u", DataType::Int64, true),
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                true,
            ),
            Field::new("s", DataType::Utf8, true),
            Field::new("b", DataType::LargeBinary, true),
            Field::new("l", DataType::List(element(DataType::Int32)), true),
            Field::new("n", DataType::List(element(DataType::Int64)), true),
        ]
    }

    /// Decode `rows` as one canonical batch for a table registered with
    /// [`cast_table_columns`], the path every production writer takes.
    ///
    /// # Errors
    ///
    /// Returns the decode refusal for `rows`.
    ///
    /// # Panics
    ///
    /// Panics when the registered schema does not convert to Iceberg.
    fn decode_for_cast_table(rows: RecordBatch) -> Result<RecordBatch, ScribeError> {
        let registered = crate::tables::iceberg_schema_for(&Schema::new(ensure_managed_columns(
            cast_table_columns(),
        )))
        .expect("the registered schema converts to Iceberg");
        decode(
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![rows])),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(&Schema::new(
                    cast_table_columns(),
                ))),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: Some(&Arc::new(registered)),
                conform: None,
            },
        )
    }

    /// One valid row and one null row of narrower spellings for every
    /// [`cast_table_columns`] column. The `ts` column holds the instant `1`
    /// labelled `ts_zone`, or a naive reading when it is `None`.
    ///
    /// The writer sends `Int8`, `UInt32`, a `UTC` zone, `LargeUtf8`, `Binary`,
    /// a `List<Int16>` with Arrow's default `item` element, and a `List<Int64>`
    /// differing only in that element name.
    fn narrow_spellings(ts_zone: Option<&str>) -> RecordBatch {
        let item = |data_type| DataType::List(Arc::new(Field::new("item", data_type, true)));
        let mut items = arrow::array::ListBuilder::new(arrow::array::Int16Builder::new());
        items.values().append_value(7);
        items.append(true);
        items.append(false);
        let mut renamed = arrow::array::ListBuilder::new(arrow::array::Int64Builder::new());
        renamed.values().append_value(9);
        renamed.append(true);
        renamed.append(false);
        batch(
            vec![
                Field::new("i", DataType::Int8, true),
                Field::new("u", DataType::UInt32, true),
                Field::new(
                    "ts",
                    DataType::Timestamp(TimeUnit::Microsecond, ts_zone.map(Into::into)),
                    true,
                ),
                Field::new("s", DataType::LargeUtf8, true),
                Field::new("b", DataType::Binary, true),
                Field::new("l", item(DataType::Int16), true),
                Field::new("n", item(DataType::Int64), true),
            ],
            vec![
                Arc::new(arrow::array::Int8Array::from(vec![Some(-3), None])),
                Arc::new(arrow::array::UInt32Array::from(vec![Some(u32::MAX), None])),
                Arc::new(
                    TimestampMicrosecondArray::from(vec![Some(1), None]).with_timezone_opt(ts_zone),
                ),
                Arc::new(arrow::array::LargeStringArray::from(vec![Some("x"), None])),
                Arc::new(arrow::array::BinaryArray::from(vec![
                    Some(b"y".as_slice()),
                    None,
                ])),
                Arc::new(items.finish()),
                Arc::new(renamed.finish()),
            ],
        )
    }

    /// Remembered conform plans conform exactly as a fresh plan does, and a
    /// second batch of the same sent shape reuses the first one's plan.
    ///
    /// # Panics
    ///
    /// Panics when the registered schema does not convert, a batch is
    /// refused, the remembered result differs from the fresh one, or the
    /// second batch rebuilds the plan.
    #[test]
    fn remembered_conform_plan_matches_a_fresh_plan_and_is_reused() {
        let registered = Arc::new(
            crate::tables::iceberg_schema_for(&Schema::new(cast_table_columns()))
                .expect("the registered schema converts to Iceberg"),
        );
        let plans = super::ConformPlans::default();

        let first = plans
            .conform(&narrow_spellings(Some("UTC")), &registered)
            .expect("the first batch conforms");
        let second = plans
            .conform(&narrow_spellings(Some("UTC")), &registered)
            .expect("the second batch conforms");

        assert_eq!(
            first,
            super::conform_to_registered(&narrow_spellings(Some("UTC")), &registered)
                .expect("a fresh plan conforms")
        );
        assert!(
            Arc::ptr_eq(&first.schema(), &second.schema()),
            "the second batch of one sent shape reuses the remembered plan"
        );
    }

    /// The selected schema's top-level requiredness decides which nulls a
    /// scalar may carry, whatever the sender's Arrow field declares.
    ///
    /// A nullable sent field holding a null is refused for a required
    /// registered column; the same field holding only values conforms as
    /// required; an optional registered column keeps its null.
    ///
    /// # Panics
    ///
    /// Panics when a registered schema does not convert, a required column
    /// admits a null, valid values are refused or keep the sender's
    /// nullability, or an optional column refuses its null.
    #[test]
    fn registered_requiredness_decides_scalar_nulls() {
        let registered = |nullable| {
            crate::tables::iceberg_schema_for(&Schema::new(vec![Field::new(
                "value",
                DataType::Int64,
                nullable,
            )]))
            .expect("the registered schema converts to Iceberg")
        };
        let sent = |values: Vec<Option<i64>>| {
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new(
                    "value",
                    DataType::Int64,
                    true,
                )])),
                vec![Arc::new(arrow::array::Int64Array::from(values))],
            )
            .expect("the sent batch satisfies its own schema")
        };

        assert!(matches!(
            conform_to_registered(&sent(vec![Some(1), None]), &registered(false)),
            Err(ScribeError::InvalidFrame)
        ));
        let valid = conform_to_registered(&sent(vec![Some(1), Some(2)]), &registered(false))
            .expect("non-null values conform to a required column");
        assert!(!valid.schema().field(0).is_nullable());
        let optional = conform_to_registered(&sent(vec![Some(1), None]), &registered(true))
            .expect("an optional column keeps its null");
        assert_eq!(optional.column(0).null_count(), 1);
    }

    /// Spellings Iceberg stores as the registered column type are cast to it.
    ///
    /// Each [`narrow_spellings`] column decodes to exactly the registered
    /// layout, nested names included, with its values intact.
    ///
    /// # Panics
    ///
    /// Panics when the batch is refused, a column keeps its sent layout, or a
    /// value is lost.
    #[test]
    fn same_iceberg_type_spellings_cast_to_the_registered_type() {
        let stamped = decode_for_cast_table(narrow_spellings(Some("UTC")))
            .expect("same-Iceberg-type spellings are accepted");

        for declared in &cast_table_columns() {
            let schema = stamped.schema();
            let arrived = schema
                .field_with_name(declared.name())
                .expect("declared field");
            assert_eq!(
                super::layout(arrived.data_type()),
                super::layout(declared.data_type()),
                "`{}` arrives as {:?}",
                declared.name(),
                arrived.data_type()
            );
            let column = stamped
                .column_by_name(declared.name())
                .expect("declared column");
            assert_eq!(
                column.null_count(),
                1,
                "`{}` keeps its null",
                declared.name()
            );
        }
        let ints = stamped
            .column_by_name("u")
            .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
            .expect("u is Int64");
        assert_eq!(ints.value(0), i64::from(u32::MAX));
    }

    /// A zoned timestamp in any display zone is stored as the same instant
    /// under the `+00:00` label.
    ///
    /// # Panics
    ///
    /// Panics when a zone label is refused, kept, or changes the instant.
    #[test]
    fn a_zone_label_never_changes_the_instant() {
        for zone in ["America/Chicago", "-05:00", "+09:00"] {
            let stamped = decode_for_cast_table(narrow_spellings(Some(zone)))
                .unwrap_or_else(|error| panic!("`{zone}` is accepted: {error:?}"));

            let ts = stamped
                .column_by_name("ts")
                .and_then(|column| column.as_any().downcast_ref::<TimestampMicrosecondArray>())
                .expect("ts is a microsecond timestamp");
            assert_eq!(ts.timezone(), Some(iceberg::arrow::UTC_TIME_ZONE), "{zone}");
            assert_eq!(ts.value(0), 1, "{zone}");
        }
    }

    /// A naive timestamp is a wall-clock reading with no instant, so it is
    /// refused for a zoned column rather than guessed as UTC.
    ///
    /// # Panics
    ///
    /// Panics when the naive batch is accepted.
    #[test]
    fn a_naive_timestamp_is_refused_for_a_zoned_column() {
        assert!(matches!(
            decode_for_cast_table(narrow_spellings(None)),
            Err(ScribeError::FingerprintMismatch { .. })
        ));
    }

    /// A wider `Int64` sent for an `Int32` column is a different Iceberg type
    /// and is refused rather than cast.
    ///
    /// # Panics
    ///
    /// Panics when the wider batch is accepted.
    #[test]
    fn a_wider_type_is_refused() {
        let wider = batch(
            vec![Field::new("i", DataType::Int64, true)],
            vec![Arc::new(Int64Array::from(vec![Some(1_i64)]))],
        );

        assert!(matches!(
            decode_for_cast_table(wider),
            Err(ScribeError::FingerprintMismatch { .. })
        ));
    }

    /// A canonical built-in's validator refusal reaches the caller unchanged.
    ///
    /// An undeclared column also changes the storage fingerprint, so this
    /// proves the table's validator runs first and its catalogued
    /// `UndeclaredField` is not reduced to a fingerprint mismatch.
    ///
    /// # Panics
    ///
    /// Panics when the definition is missing or the decode does not refuse
    /// with the catalogued `UndeclaredField`.
    #[test]
    fn canonical_validator_refusal_keeps_its_catalogued_code() {
        let definition =
            crate::tables::builtin_table("traces", "spans").expect("spans is built in");
        let mut fields = (definition.arrow_fields)();
        fields.push(Field::new("surprise", DataType::Utf8, true));
        let rows = RecordBatch::new_empty(Arc::new(Schema::new(fields)));

        let refusal = decode(
            ipc_payload(&rows),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(SchemaFingerprint((definition
                    .schema_fingerprint)(
                ))),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: Some(definition),
                registered_schema: None,
                conform: None,
            },
        )
        .expect_err("an undeclared column is refused");

        assert!(
            matches!(
                refusal,
                ScribeError::ContractViolation(BifrostError::UndeclaredField { ref field, row: 0 })
                    if field == "surprise"
            ),
            "{refusal:?}"
        );
    }

    /// A raw Arrow writer's `series_id` is replaced by the one the point's
    /// identity derives, so admission stores the OTLP path's id.
    ///
    /// # Panics
    ///
    /// Panics when the point does not project or decode, or the decoded id
    /// is the forged one rather than the projected one.
    #[test]
    fn a_raw_metric_series_id_is_overwritten_at_admission() {
        use arrow::array::FixedSizeBinaryArray;
        use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value};
        use wyrd_tonic::otlp::metrics::v1::{
            Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point,
        };

        let request = [ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "queue.depth".to_owned(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint {
                            attributes: vec![KeyValue {
                                key: "queue".to_owned(),
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::StringValue("jobs".to_owned())),
                                }),
                            }],
                            time_unix_nano: 20,
                            value: Some(number_data_point::Value::AsInt(4)),
                            ..NumberDataPoint::default()
                        }],
                    })),
                    ..Metric::default()
                }],
                ..ScopeMetrics::default()
            }],
            ..ResourceMetrics::default()
        }];
        let (projected, _) =
            crate::tables::metrics::project_resource_metrics(&request, None, usize::MAX)
                .expect("the gauge projects");
        let projected = crate::tables::signal::without_correlation_columns(&projected)
            .expect("correlation columns split off");
        let series_ids = |batch: &RecordBatch| {
            batch
                .column_by_name("series_id")
                .and_then(|column| column.as_any().downcast_ref::<FixedSizeBinaryArray>())
                .expect("series_id is FixedSizeBinary(16)")
                .value(0)
                .to_vec()
        };
        let expected = series_ids(&projected);
        let at = projected.schema().index_of("series_id").expect("series_id");
        let mut columns = projected.columns().to_vec();
        columns[at] = Arc::new(
            FixedSizeBinaryArray::try_from_iter([[0xab_u8; 16]].into_iter()).expect("forged id"),
        );
        let raw = RecordBatch::try_new(projected.schema(), columns).expect("raw batch");
        let definition =
            crate::tables::builtin_table("metrics", "points").expect("points is built in");

        let decoded = decode(
            ipc_payload(&raw),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(SchemaFingerprint((definition
                    .schema_fingerprint)(
                ))),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: Some(definition),
                registered_schema: None,
                conform: None,
            },
        )
        .expect("the raw point decodes");

        assert_eq!(series_ids(&decoded), expected);
        assert_ne!(series_ids(&decoded), vec![0xab_u8; 16]);
    }

    /// A decision projected for the audit log decodes, row-attributed, with
    /// the decision's own subject/actor pair and request in the envelope.
    ///
    /// The delivering frame's request and transport identity must never
    /// replace the decision's, so the carried values survive stamping.
    ///
    /// # Panics
    ///
    /// Panics when the decode refuses the row or the pair or request is not
    /// the decision's own.
    #[test]
    fn audit_rows_keep_their_own_subject_and_actor() {
        let definition =
            crate::tables::builtin_table("system", "audit_log").expect("audit_log is built in");
        let pair = Attribution::new(
            PrincipalId::new(Uuid::now_v7()),
            PrincipalId::new(Uuid::now_v7()),
        );
        let event = wyrd_spec::vala::api::AuditEvent::new(
            RequestId::now_v7(),
            None,
            "cards.read".to_owned(),
            "cards".to_owned(),
            None,
            pair,
            wyrd_spec::auth::PrincipalKindTag::User,
            "cards:read".to_owned(),
            wyrd_spec::vala::api::AuditOutcome::Allowed,
        );
        let rows = crate::tables::staged::StagedRow::project(&[
            crate::tables::audit::projection::stage_audit_event(event.clone(), chrono::Utc::now())
                .expect("valid projection"),
        ])
        .expect("one row builds");

        let decoded = decode(
            ipc_payload(&rows),
            &DecodeContext {
                attribution: StampedAttribution::Rows,
                workload: None,
                card_scope: None,
                dimensions: None,
                expected_schema_fingerprint: Some(SchemaFingerprint((definition
                    .schema_fingerprint)(
                ))),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: Some(definition),
                registered_schema: None,
                conform: None,
            },
        )
        .expect("an audit decision decodes");

        let text = |name: &str| {
            decoded
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .map(|column| column.value(0).to_owned())
        };
        assert_eq!(
            text(SUB_PRINCIPAL_ID),
            Some(pair.sub_principal_id.to_string())
        );
        assert_eq!(
            text(ACT_PRINCIPAL_ID),
            Some(pair.act_principal_id.to_string())
        );
        assert_eq!(
            text(WYRD_REQUEST_ID),
            Some(event.request_id.as_str().to_owned()),
            "the decision's request, not the delivering frame's"
        );
    }

    /// A built-in table's shared dimensions are stamped from the frame's
    /// accepted context over whatever the rows carried: each row's Service
    /// from its own workload, so a mixed-origin frame keeps every origin, a
    /// row without a described workload keeps its observed Service, a row
    /// without a subject gets null subject columns, and a subject without a
    /// descriptor refuses.
    ///
    /// # Panics
    ///
    /// Panics when a stamped dimension or the refusal differs.
    #[test]
    fn built_in_rows_take_their_dimensions_from_the_frame_context() {
        let definition =
            crate::tables::builtin_table("system", "audit_log").expect("audit_log is built in");
        let event = wyrd_spec::vala::api::AuditEvent::new(
            RequestId::now_v7(),
            None,
            "cards.read".to_owned(),
            "cards".to_owned(),
            None,
            Attribution::direct(PrincipalId::new(Uuid::now_v7())),
            wyrd_spec::auth::PrincipalKindTag::User,
            "cards:read".to_owned(),
            wyrd_spec::vala::api::AuditOutcome::Allowed,
        );
        let projected = crate::tables::staged::StagedRow::project(&[
            crate::tables::audit::projection::stage_audit_event(event, chrono::Utc::now())
                .expect("valid projection"),
        ])
        .expect("one row builds");
        let uid = || CardUid::new(Uuid::now_v7().to_string()).expect("card uid");
        let (subject, checkout, billing) = (uid(), uid(), uid());
        // Two rows, each naming its own workload and subject; every other
        // dimension the rows carry is a forged label.
        let rows = |origins: [(Option<&str>, Option<&str>); 2]| {
            let schema = projected.schema();
            let mut fields: Vec<Field> =
                schema.fields().iter().map(|f| f.as_ref().clone()).collect();
            let mut columns: Vec<ArrayRef> = fields
                .iter()
                .zip(projected.columns())
                .map(|(field, column)| {
                    if crate::tables::SHARED_DIMENSIONS.contains(&field.name().as_str()) {
                        Arc::new(StringArray::from(vec!["forged"; 2])) as ArrayRef
                    } else {
                        arrow::compute::concat(&[column.as_ref(), column.as_ref()])
                            .expect("two rows")
                    }
                })
                .collect();
            for (name, column) in [
                (WORKLOAD_CARD_UID, origins.map(|(workload, _)| workload)),
                (SUBJECT_CARD_UID, origins.map(|(_, subject)| subject)),
            ] {
                fields.push(Field::new(name, DataType::Utf8, true));
                columns.push(Arc::new(StringArray::from(column.to_vec())));
            }
            batch(fields, columns)
        };
        let descriptor = |kind, name: &str| crate::tables::CardDescriptor {
            kind,
            name: name.to_owned(),
            version: "2".to_owned(),
        };
        let mut dimensions = crate::tables::FrameDimensions {
            environment: Some("prod".to_owned()),
            cards: vec![
                (
                    subject.clone(),
                    descriptor(wyrd_spec::envelope::CardKind::Agent, "planner"),
                ),
                (
                    checkout.clone(),
                    descriptor(wyrd_spec::envelope::CardKind::Service, "checkout"),
                ),
                (
                    billing.clone(),
                    descriptor(wyrd_spec::envelope::CardKind::Service, "billing"),
                ),
            ],
        };
        let scope = [subject.clone()];
        let request_id = RequestId::now_v7();
        let principal = principal();
        let stamp = |origins, dimensions: &crate::tables::FrameDimensions| {
            let mut context = stamping_context(&principal, Some(&scope), &request_id);
            context.attribution = StampedAttribution::Rows;
            context.definition = Some(definition);
            context.dimensions = Some(dimensions);
            stamp_correlation_columns(&rows(origins), &context)
        };
        let text = |stamped: &RecordBatch, name: &str| {
            stamped
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .expect("a dimension is Utf8")
                .iter()
                .map(|value| value.map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let pair = |first: Option<&str>, second: Option<&str>| {
            vec![first.map(str::to_owned), second.map(str::to_owned)]
        };
        let both = |value: &str| pair(Some(value), Some(value));

        let mixed = [
            (Some(checkout.as_str()), Some(subject.as_str())),
            (Some(billing.as_str()), Some(subject.as_str())),
        ];
        let stamped = stamp(mixed, &dimensions).expect("attributed rows stamp");
        assert_eq!(
            text(&stamped, SERVICE_NAME),
            pair(Some("checkout"), Some("billing")),
            "each row keeps its own workload's Service"
        );
        assert_eq!(text(&stamped, SERVICE_VERSION), both("2"));
        assert_eq!(text(&stamped, DEPLOYMENT_ENVIRONMENT), both("prod"));
        assert_eq!(text(&stamped, SUBJECT_KIND), both("Agent"));
        assert_eq!(text(&stamped, SUBJECT_NAME), both("planner"));
        assert_eq!(text(&stamped, SUBJECT_VERSION), both("2"));

        dimensions.environment = None;
        let undescribed = uid();
        let unowned = stamp(
            [(None, None), (Some(undescribed.as_str()), None)],
            &dimensions,
        )
        .expect("unattributed rows stamp");
        assert_eq!(
            text(&unowned, SERVICE_NAME),
            both("forged"),
            "rows without a described workload keep their Service"
        );
        assert_eq!(text(&unowned, DEPLOYMENT_ENVIRONMENT), both("forged"));
        assert_eq!(
            text(&unowned, SUBJECT_NAME),
            pair(None, None),
            "no subject, no label"
        );

        dimensions.cards.retain(|(uid, _)| *uid != subject);
        assert!(
            matches!(stamp(mixed, &dimensions), Err(ScribeError::CardScopeDenied)),
            "a subject without a descriptor refuses"
        );
    }

    /// Stamping writes the one admission instant as `wyrd_ingested_at` on every
    /// row and writes no per-row batch column.
    ///
    /// # Panics
    ///
    /// Panics when the stamped batch carries `wyrd_batch_id`, or when any row's
    /// ingestion time differs from the admission instant in the context.
    #[test]
    fn stamping_writes_the_admission_instant_and_no_batch_column() {
        /// Fixed admission instant, distinct from any live clock reading, so every
        /// stamped row can be compared against one exact value.
        const ADMITTED_AT: i64 = 1_700_000_000_123_456;
        let rows = batch(
            vec![Field::new("value", DataType::Int64, false)],
            vec![Arc::new(Int64Array::from(vec![1_i64, 2_i64]))],
        );
        let principal = principal();
        let request_id = RequestId::now_v7();
        let mut context = stamping_context(&principal, None, &request_id);
        context.receipt_micros = ADMITTED_AT;

        let stamped = stamp_correlation_columns(&rows, &context).expect("stamp");

        assert!(
            stamped.schema().index_of("wyrd_batch_id").is_err(),
            "rows carry no per-row batch identity"
        );
        let ingested = stamped
            .column_by_name(WYRD_INGESTED_AT)
            .expect("ingestion time is stamped")
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("ingestion time is a microsecond timestamp");
        assert!(
            ingested.iter().all(|value| value == Some(ADMITTED_AT)),
            "every row carries the admission instant"
        );
    }

    /// Stamping mints unique, strictly monotonic 16-byte UUIDv7 `wyrd_row_id`
    /// values across byte-identical rows in one batch, and refuses a
    /// caller-supplied `wyrd_row_id` column.
    ///
    /// # Panics
    ///
    /// Panics when `wyrd_row_id` is absent, wrong type, nullable, non-UUIDv7,
    /// not strictly increasing across identical rows, or when a caller-supplied
    /// `wyrd_row_id` is accepted.
    #[test]
    fn stamping_mints_unique_monotonic_row_ids_and_refuses_caller_supplied() {
        let identical = batch(
            vec![Field::new("value", DataType::Int64, false)],
            vec![Arc::new(Int64Array::from(vec![42_i64; 64]))],
        );
        let principal = principal();
        let request_id = RequestId::now_v7();
        let mut context = stamping_context(&principal, None, &request_id);
        context.expected_schema_fingerprint =
            Some(source_schema_fingerprint(identical.schema().as_ref()));

        let stamped =
            decode_rows(&identical, &context, false).expect("decode_rows stamps identical batch");
        let field = stamped
            .schema()
            .field_with_name(WYRD_ROW_ID)
            .expect("wyrd_row_id field")
            .clone();
        assert_eq!(field.data_type(), &DataType::FixedSizeBinary(16));
        assert!(!field.is_nullable());

        let row_ids = stamped
            .column_by_name(WYRD_ROW_ID)
            .expect("wyrd_row_id column")
            .as_any()
            .downcast_ref::<arrow::array::FixedSizeBinaryArray>()
            .expect("wyrd_row_id is FixedSizeBinary(16)");
        assert_eq!(row_ids.len(), 64);
        assert_eq!(row_ids.null_count(), 0);

        let mut previous: Option<&[u8]> = None;
        for row in 0..row_ids.len() {
            let raw = row_ids.value(row);
            let parsed = Uuid::from_slice(raw).expect("16-byte UUID");
            assert_eq!(parsed.get_version(), Some(uuid::Version::SortRand));
            if let Some(prev) = previous {
                assert!(
                    prev < raw,
                    "wyrd_row_id must be strictly monotonic within one batch"
                );
            }
            previous = Some(raw);
        }

        let forged = batch(
            vec![
                Field::new("value", DataType::Int64, false),
                Field::new(WYRD_ROW_ID, DataType::FixedSizeBinary(16), false),
            ],
            vec![
                Arc::new(Int64Array::from(vec![42_i64])),
                Arc::new(
                    arrow::array::FixedSizeBinaryArray::try_from_iter(std::iter::once(
                        [0xaa_u8; 16],
                    ))
                    .expect("forged row id"),
                ),
            ],
        );
        assert!(
            matches!(
                decode_rows(&forged, &context, false),
                Err(ScribeError::InvalidFrame)
            ),
            "caller-supplied wyrd_row_id must be refused"
        );
    }

    /// A row-attributed frame stamps each row's own subject and actor and
    /// refuses a value that is not a principal id, while a frame pair still
    /// refuses caller-supplied principal columns.
    ///
    /// # Panics
    ///
    /// Panics when a decode outcome or a stamped principal differs.
    #[test]
    fn row_attributed_frames_stamp_each_rows_own_pair() {
        let (first, second) = (
            PrincipalId::new(Uuid::now_v7()).to_string(),
            PrincipalId::new(Uuid::now_v7()).to_string(),
        );
        let rows = |sub: &str| {
            batch(
                vec![
                    Field::new("value", DataType::Int64, false),
                    Field::new(SUB_PRINCIPAL_ID, DataType::Utf8, false),
                    Field::new(ACT_PRINCIPAL_ID, DataType::Utf8, false),
                ],
                vec![
                    Arc::new(Int64Array::from(vec![1_i64, 2_i64])),
                    Arc::new(StringArray::from(vec![sub, second.as_str()])),
                    Arc::new(StringArray::from(vec![second.as_str(), first.as_str()])),
                ],
            )
        };
        let attributed = rows(&first);
        let principal = principal();
        let request_id = RequestId::now_v7();
        let mut context = stamping_context(&principal, None, &request_id);
        context.expected_schema_fingerprint = Some(
            crate::contracts::projected_source_schema_fingerprint(attributed.schema().as_ref()),
        );
        assert!(
            matches!(
                decode_rows(&attributed, &context, false),
                Err(ScribeError::InvalidFrame)
            ),
            "a frame pair refuses caller-supplied principals"
        );

        context.attribution = StampedAttribution::Rows;
        let stamped = decode_rows(&attributed, &context, false).expect("row pairs decode");
        let text = |name: &str| {
            stamped
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .expect("a principal column is stamped")
                .iter()
                .map(|value| value.expect("stamped principals are non-null").to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(text(SUB_PRINCIPAL_ID), [first.clone(), second.clone()]);
        assert_eq!(text(ACT_PRINCIPAL_ID), [second.clone(), first.clone()]);
        assert!(matches!(
            decode_rows(&rows("not-a-principal"), &context, false),
            Err(ScribeError::InvalidFrame)
        ));
    }

    /// A row-attributed canonical span decodes with its producer's accepted
    /// environment and request, while a public frame supplying either is
    /// refused: a forged environment as a contract violation and a request as
    /// a reserved column.
    ///
    /// # Panics
    ///
    /// Panics when the span fixture does not project, or a decode outcome or
    /// carried value differs.
    #[test]
    fn row_attributed_spans_carry_their_accepted_environment_and_request() {
        use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

        let definition =
            crate::tables::builtin_table("traces", "spans").expect("spans is built in");
        let resource = ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    name: "chat".to_owned(),
                    start_time_unix_nano: 1,
                    end_time_unix_nano: 2,
                    ..Span::default()
                }],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        };
        let (projected, _) =
            crate::tables::traces::project_resource_spans(&[resource], None, usize::MAX)
                .expect("the span projects");
        let with = |carried: &[(&str, &str)]| {
            let schema = projected.schema();
            let mut fields: Vec<Field> =
                schema.fields().iter().map(|f| f.as_ref().clone()).collect();
            let mut columns = projected.columns().to_vec();
            for (name, value) in carried {
                let column = Arc::new(StringArray::from(vec![*value])) as ArrayRef;
                if let Ok(index) = schema.index_of(name) {
                    columns[index] = column;
                } else {
                    fields.push(Field::new(*name, DataType::Utf8, false));
                    columns.push(column);
                }
            }
            batch(fields, columns)
        };
        let request = RequestId::now_v7();
        let pair = PrincipalId::new(Uuid::now_v7()).to_string();
        let principal = principal();
        let frame_request = RequestId::now_v7();
        let mut context = stamping_context(&principal, None, &frame_request);
        context.definition = Some(definition);
        context.expected_schema_fingerprint =
            Some(SchemaFingerprint((definition.schema_fingerprint)()));
        context.attribution = StampedAttribution::Rows;
        let stamped = decode_rows(
            &with(&[
                (DEPLOYMENT_ENVIRONMENT, "prod"),
                (WYRD_REQUEST_ID, request.as_str()),
                (SUB_PRINCIPAL_ID, &pair),
                (ACT_PRINCIPAL_ID, &pair),
            ]),
            &context,
            false,
        )
        .expect("an accepted origin decodes");
        let text = |name: &str| {
            stamped
                .column_by_name(name)
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .expect("the column is Utf8")
                .value(0)
                .to_owned()
        };
        assert_eq!(text(DEPLOYMENT_ENVIRONMENT), "prod");
        assert_eq!(text(WYRD_REQUEST_ID), request.as_str());

        context.attribution = Attribution::direct(principal.id).into();
        let forged = decode_rows(&with(&[(DEPLOYMENT_ENVIRONMENT, "prod")]), &context, false);
        assert!(
            matches!(
                forged,
                Err(ScribeError::ContractViolation(
                    BifrostError::SchemaParse { .. }
                ))
            ),
            "a public environment must derive from the resource: {forged:?}"
        );
        assert!(
            matches!(
                decode_rows(
                    &with(&[(WYRD_REQUEST_ID, request.as_str())]),
                    &context,
                    false
                ),
                Err(ScribeError::InvalidFrame)
            ),
            "a public frame never supplies its request"
        );
    }

    #[test]
    fn ingress_cpu_runs_on_named_rayon_thread() {
        assert!(
            ScribeIngressCpuPool::new(1)
                .worker_name()
                .starts_with("wyrd-scribe-ingress-cpu-")
        );
    }

    #[tokio::test]
    async fn ingress_cpu_runs_bounded_projection_jobs_on_its_lane() {
        let pool = ScribeIngressCpuPool::new_with_capacity(1, 1);
        let worker_name = pool
            .run(None, || {
                Ok(std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_owned())
            })
            .await
            .expect("projection job completes");
        assert!(worker_name.starts_with("wyrd-scribe-ingress-cpu-"));
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.depth, 0);
        assert_eq!(snapshot.completed, 1);
        assert_eq!(snapshot.failed, 0);
        assert_eq!(snapshot.panicked, 0);
    }

    #[tokio::test]
    async fn rayon_lane_panic_releases_permit_and_returns_typed_error() {
        let pool = ScribeIngressCpuPool::new_with_capacity(1, 1);
        let error = pool
            .run(None, || -> Result<(), crate::contracts::ScribeError> {
                panic!("intentional lane panic");
            })
            .await
            .expect_err("panic must become a typed error");
        assert!(matches!(
            error,
            crate::contracts::ScribeError::Internal { .. }
        ));
        let result = pool
            .run(None, || Ok::<_, crate::contracts::ScribeError>(()))
            .await;
        assert!(result.is_ok(), "panic must release the queue permit");
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.depth, 0);
        assert_eq!(snapshot.panicked, 1);
    }

    /// An already-idle lane must settle the drain without needing a wake edge.
    ///
    /// The lane worker publishes `notify_waiters()` only on a terminal, so a
    /// drain that arrives after the last job finished will never see another
    /// edge. It has to observe the zeroed counter directly or hang.
    #[tokio::test]
    async fn drain_returns_immediately_when_lane_is_already_idle() {
        let depth = AtomicUsize::new(0);
        let drained = Notify::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_lane_drained(&depth, &drained),
        )
        .await
        .expect("an idle lane must not park the drain");
    }

    /// A terminal published concurrently with the drain must still wake it.
    ///
    /// Covers the ordinary concurrent case: a worker reaches its terminal on
    /// another thread while the drain is waiting, and the drain settles rather
    /// than parking. This is coverage, **not** a lost-wakeup regression test —
    /// the lost-wakeup window in the pre-`enable` implementation spans only the
    /// few instructions between sampling `depth` and registering the waiter,
    /// and a sibling thread cannot be steered into it (this test passes against
    /// the unfixed implementation). The registration-before-sample ordering in
    /// [`wait_lane_drained`] rests on Tokio's documented `Notified::enable`
    /// contract, not on this test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn drain_observes_terminal_published_concurrently() {
        for iteration in 0..2_000 {
            let depth = Arc::new(AtomicUsize::new(1));
            let drained = Arc::new(Notify::new());
            let worker_depth = Arc::clone(&depth);
            let worker_drained = Arc::clone(&drained);
            // Mirror a lane worker terminal exactly: decrement, then notify.
            let worker = std::thread::spawn(move || {
                worker_depth.fetch_sub(1, Ordering::AcqRel);
                worker_drained.notify_waiters();
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                wait_lane_drained(&depth, &drained),
            )
            .await
            .unwrap_or_else(|_| {
                panic!("drain missed a concurrent terminal on iteration {iteration}")
            });
            worker.join().expect("lane terminal thread");
        }
    }

    /// Draining the production ingress pool settles after real submitted work.
    ///
    /// Exercises the drain through `ScribeIngressCpuPool::drain`, so the Rayon
    /// closure — not a hand-built counter — is what publishes the terminal,
    /// and asserts the lane's own counter reaches zero with it. Guards the
    /// production drain path against ordinary regressions such as a missing
    /// notify or a counter that never settles; it does not reach the narrow
    /// lost-wakeup interleaving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ingress_pool_drain_settles_after_submitted_work() {
        let pool = ScribeIngressCpuPool::new(2);
        for iteration in 0..500 {
            let job = pool.run(None, || Ok::<_, crate::contracts::ScribeError>(()));
            let (job_result, drain_result) = tokio::join!(
                job,
                tokio::time::timeout(std::time::Duration::from_secs(5), pool.drain())
            );
            assert!(job_result.is_ok(), "lane job {iteration} must succeed");
            drain_result
                .unwrap_or_else(|_| panic!("ingress drain parked on iteration {iteration}"));
            assert_eq!(pool.snapshot().depth, 0);
        }
    }

    #[test]
    fn persistence_cpu_runs_on_separate_named_rayon_thread() {
        assert!(
            ScribePersistenceCpuPool::new(1)
                .worker_name()
                .starts_with("wyrd-scribe-persistence-cpu-")
        );
    }

    /// Canceling an awaiter cannot release bytes still owned by detached Rayon work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canceled_persistence_waiter_retains_memory_until_job_exit() {
        let roles = BifrostRuntimeResources::composed_for_test(
            1024 * 1024 * 1024,
            1024 * 1024 * 1024,
            [BifrostRole::Scribe],
        );
        let scribe = roles.scribe().expect("Scribe role");
        let memory = scribe
            .try_reserve_ingress(ScribeMemoryCategory::Raw, 4096)
            .expect("root-backed test lease");
        let pool = ScribePersistenceCpuPool::new(1);
        let submitted = pool.clone();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let waiter = tokio::spawn(async move {
            submitted
                .submit(ScribePersistenceCpuOp::HoldMemory(Box::new(
                    super::HoldMemoryOp {
                        memory,
                        started: started_tx,
                        release: release_rx,
                    },
                )))
                .await
        });
        tokio::task::spawn_blocking(move || started_rx.recv())
            .await
            .expect("start waiter")
            .expect("detached job started");
        waiter.abort();
        assert_eq!(
            scribe
                .snapshot()
                .expect("charged snapshot")
                .scribe_memory_used_bytes,
            4096
        );
        release_tx.send(()).expect("release detached job");
        pool.drain().await;
        assert_eq!(
            scribe
                .snapshot()
                .expect("settled snapshot")
                .scribe_memory_used_bytes,
            0
        );
    }

    /// The process workload manager of a one-lane test process.
    fn one_lane() -> WorkloadManager {
        wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::MIN,
            1 << 30,
            1 << 30,
        )
        .workloads()
        .clone()
    }

    /// Waits, bounded, until `count` acquirers queue for a lane.
    fn await_waiting(workloads: &WorkloadManager, count: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while workloads.lanes().waiting() < count {
            assert!(
                std::time::Instant::now() < deadline,
                "no Scribe job queued for the held lane"
            );
            std::thread::yield_now();
        }
    }

    /// An ingress job waits for a shared CPU lane another workload holds and
    /// then runs as its tenant's Bifrost work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingress_jobs_run_on_the_shared_cpu_lanes() {
        let workloads = one_lane();
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let held = workloads.lanes().acquire(gateway.context()).await;
        let mut pool = ScribeIngressCpuPool::new_with_capacity(1, 1);
        pool.join_lanes(&workloads);
        let tenant = wyrd_spec::ids::DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id");
        let job = tokio::spawn(async move {
            pool.run(Some(tenant), || {
                Ok(wyrd_runtime::resources::WorkContext::current())
            })
            .await
        });
        let waiter = workloads.clone();
        tokio::task::spawn_blocking(move || await_waiting(&waiter, 1))
            .await
            .expect("waiting check");
        drop(held);
        let context = job
            .await
            .expect("ingress waiter")
            .expect("ingress job completes")
            .expect("the job runs on a lane");
        assert_eq!(context.workload, Workload::Bifrost);
        assert_eq!(
            context.tenant,
            Some(tenant),
            "the lane serves the job's tenant"
        );
    }

    /// Under critical allocator pressure with ledger room, a fresh external
    /// write is refused admission as busy, the existing capacity answer, while
    /// accepted persistence still runs; once pressure recovers a fresh write
    /// is admitted again.
    ///
    /// # Panics
    /// Panics when fresh ingress runs under critical pressure, persistence
    /// does not drain, or ingress stays refused after recovery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn critical_pressure_refuses_fresh_ingress_but_drains_persistence() {
        use wyrd_runtime::resources::PressureState;
        let roles = BifrostRuntimeResources::composed_for_test(
            1024 * 1024 * 1024,
            1024 * 1024 * 1024,
            [BifrostRole::Scribe],
        );
        let memory = roles
            .scribe()
            .expect("Scribe role")
            .try_reserve_ingress(ScribeMemoryCategory::Raw, 4096)
            .expect("root-backed test lease");
        let workloads = one_lane();
        let overcommitted = workloads.observe_commitment();
        overcommitted.set(u64::MAX);
        assert_eq!(workloads.sample(0).state, PressureState::Critical);
        let mut ingress = ScribeIngressCpuPool::new_with_capacity(1, 1);
        ingress.join_lanes(&workloads);
        let mut persistence = ScribePersistenceCpuPool::new(1);
        persistence.join_lanes(&workloads);
        let tenant = wyrd_spec::ids::DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id");

        let refused = ingress.admit(Some(tenant)).map(|_| ());
        assert!(
            matches!(refused, Err(ScribeError::IngestBusy { .. })),
            "fresh ingress is refused under critical pressure: {refused:?}"
        );
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        release_tx.send(()).expect("pre-released job");
        // The stalled-ownership job always ends with its own sentinel error.
        let _ = persistence
            .submit(ScribePersistenceCpuOp::HoldMemory(Box::new(
                super::HoldMemoryOp {
                    memory,
                    started: started_tx,
                    release: release_rx,
                },
            )))
            .await;
        assert!(
            started_rx.try_recv().is_ok(),
            "accepted persistence drains under critical pressure"
        );

        overcommitted.set(0);
        workloads.sample(0);
        assert!(
            ingress
                .admit(Some(tenant))
                .expect("a fresh write is admitted once pressure recovers")
                .is_some()
        );
    }

    /// A persistence job waits for a shared CPU lane another workload holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistence_jobs_run_on_the_shared_cpu_lanes() {
        let roles = BifrostRuntimeResources::composed_for_test(
            1024 * 1024 * 1024,
            1024 * 1024 * 1024,
            [BifrostRole::Scribe],
        );
        let memory = roles
            .scribe()
            .expect("Scribe role")
            .try_reserve_ingress(ScribeMemoryCategory::Raw, 4096)
            .expect("root-backed test lease");
        let workloads = one_lane();
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let held = workloads.lanes().acquire(gateway.context()).await;
        let mut pool = ScribePersistenceCpuPool::new(1);
        pool.join_lanes(&workloads);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        release_tx.send(()).expect("pre-released job");
        let submitted = pool.clone();
        let job = tokio::spawn(async move {
            submitted
                .submit(ScribePersistenceCpuOp::HoldMemory(Box::new(
                    super::HoldMemoryOp {
                        memory,
                        started: started_tx,
                        release: release_rx,
                    },
                )))
                .await
        });
        let waiter = workloads.clone();
        tokio::task::spawn_blocking(move || await_waiting(&waiter, 1))
            .await
            .expect("waiting check");
        assert!(
            started_rx.try_recv().is_err(),
            "the job waits while the lane is held"
        );
        drop(held);
        // The stalled-ownership job always ends with its own sentinel error.
        let _ = job.await.expect("persistence waiter");
        assert!(
            started_rx.try_recv().is_ok(),
            "the job ran once the lane was released"
        );
    }

    /// Builds a two-shard WAL for cleanup tests.
    fn cleanup_wal() -> (tempfile::TempDir, crate::scribe::wal::WalWriter) {
        let wal_root = tempfile::TempDir::new().expect("WAL directory");
        let writer = crate::scribe::wal::WalWriter::new(
            wal_root.path(),
            [3_u8; 16],
            2,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer");
        (wal_root, writer)
    }

    /// Names a segment that was never written; cleanup tolerates it.
    fn segment(name: &str) -> WalSegmentRef {
        WalSegmentRef {
            path: std::path::PathBuf::from(name),
        }
    }

    /// Background WAL cleanup runs on the pool's extra threads, so a held
    /// retirement never keeps a foreground sync from running, even when only
    /// one worker is configured.
    ///
    /// One worker gets one background permit and one extra thread. With
    /// shard 0's retirement held on that thread, shard 1's waits for the
    /// permit before it reaches the lane, while a sync still runs on the
    /// configured worker. Drain waits for both shards' cleanup.
    ///
    /// # Panics
    ///
    /// Panics if shard 1's retirement reaches the lane while shard 0 holds
    /// the only permit, the sync waits behind cleanup, or drain returns early.
    #[tokio::test]
    async fn background_cleanup_never_holds_every_wal_worker() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        let (_root, writer) = cleanup_wal();
        let lane = ScribeWalIoPool::new(1);
        let shard = |id| {
            ScribeWalCleanup::new(
                lane.clone(),
                writer.handle_for_shard(id).expect("WAL handle"),
            )
        };
        let (first, second) = (shard(0), shard(1));
        let (reached, release) = lane.hold_next_for_test(WalHoldKind::Retire);

        first.retire(vec![segment("first.wal")], crate::scribe::wal::WalLsn::END);
        tokio::time::timeout(BOUND, reached)
            .await
            .expect("the first retirement runs")
            .expect("the hold reports");
        second.retire(vec![segment("second.wal")], crate::scribe::wal::WalLsn::END);
        tokio::task::yield_now().await;
        assert_eq!(
            lane.retire_submissions_for_test(),
            1,
            "the second retirement waits for the only background permit"
        );
        tokio::time::timeout(
            BOUND,
            lane.submit(ScribeWalIoOp::SyncWal {
                wal: writer.handle_for_shard(0).expect("WAL handle"),
                segments: Vec::new(),
            }),
        )
        .await
        .expect("a sync does not wait behind background cleanup")
        .expect("the sync completes");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), lane.drain())
                .await
                .is_err(),
            "drain waits for held background cleanup"
        );

        drop(release);
        tokio::time::timeout(BOUND, lane.drain())
            .await
            .expect("drain returns once cleanup ends");
        assert_eq!(lane.retire_submissions_for_test(), 2);
    }

    /// Cleanup handed off while a shard's batch runs merges into one next
    /// batch, so a slow disk cannot pile up waiting tasks, and a waiter is
    /// answered only after the work handed off before it.
    ///
    /// # Panics
    ///
    /// Panics if the held batch does not run, the waiter is answered before
    /// the merged batch, or the three later retirements run as more than one
    /// batch.
    #[tokio::test]
    async fn cleanup_handed_off_during_a_batch_merges_into_one_batch() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        let (_root, writer) = cleanup_wal();
        let lane = ScribeWalIoPool::new(1);
        let cleanup = ScribeWalCleanup::new(
            lane.clone(),
            writer.handle_for_shard(0).expect("WAL handle"),
        );
        let (reached, release) = lane.hold_next_for_test(WalHoldKind::Retire);

        cleanup.retire(vec![segment("held.wal")], crate::scribe::wal::WalLsn::END);
        tokio::time::timeout(BOUND, reached)
            .await
            .expect("the first batch runs")
            .expect("the hold reports");
        for name in ["a.wal", "b.wal", "c.wal"] {
            cleanup.retire(vec![segment(name)], crate::scribe::wal::WalLsn::END);
            // Let any task a hand-off spawned take its work before the next.
            tokio::task::yield_now().await;
        }
        let mut finished = cleanup.finished();
        tokio::task::yield_now().await;
        assert!(
            finished.try_recv().is_err(),
            "the waiter is not answered while earlier cleanup is held"
        );

        drop(release);
        tokio::time::timeout(BOUND, finished)
            .await
            .expect("the waiter is answered")
            .expect("the backlog answers before it exits")
            .expect("the boundary is reported as reached");
        assert_eq!(
            lane.retire_submissions_for_test(),
            2,
            "the three later retirements ran as one batch"
        );
        tokio::time::timeout(BOUND, lane.drain())
            .await
            .expect("drain returns once cleanup ends");
    }

    #[test]
    fn wal_io_runs_on_separate_named_rayon_thread() {
        assert!(
            ScribeWalIoPool::new(1)
                .worker_name()
                .starts_with("wyrd-scribe-wal-io-")
        );
    }

    /// Every concrete execution lane publishes its closed idle gauge series at construction.
    #[tokio::test(flavor = "current_thread")]
    async fn scribe_execution_lanes_register_closed_idle_gauges() {
        let recorder = wyrd_bench::BenchmarkRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let ingress = ScribeIngressCpuPool::new(1);
        let persistence = ScribePersistenceCpuPool::new(1);
        let wal_io = ScribeWalIoPool::new(1);

        let snapshot = recorder.snapshot();
        let expected = [
            "bifrost_scribe_lane_queued{lane=\"ingress\"}",
            "bifrost_scribe_lane_active{lane=\"ingress\"}",
            "bifrost_scribe_lane_queued{lane=\"persistence\"}",
            "bifrost_scribe_lane_active{lane=\"persistence\"}",
            "bifrost_scribe_lane_queued{lane=\"wal_io\"}",
            "bifrost_scribe_lane_active{lane=\"wal_io\"}",
        ];
        assert_eq!(snapshot.gauges.len(), expected.len());
        for series in expected {
            assert_eq!(snapshot.gauges.get(series), Some(&0.0), "{series}");
        }

        let worker_ingress = ingress.clone();
        let worker_persistence = persistence.clone();
        let worker_wal_io = wal_io.clone();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("lane test runtime")
                .block_on(exercise_lane_owners(
                    &worker_ingress,
                    &worker_persistence,
                    &worker_wal_io,
                ));
        })
        .join()
        .expect("lane operation thread");

        for owner in [
            ingress.snapshot(),
            persistence.snapshot(),
            wal_io.snapshot(),
        ] {
            assert_eq!(owner.depth, 0);
            assert_eq!(owner.completed + owner.failed, 1);
        }

        let drained = recorder.snapshot();
        for series in expected {
            assert_eq!(drained.gauges.get(series), Some(&0.0), "{series}");
        }
    }

    /// Executes and drains one bounded operation through every concrete lane owner.
    async fn exercise_lane_owners(
        ingress: &ScribeIngressCpuPool,
        persistence: &ScribePersistenceCpuPool,
        wal_io: &ScribeWalIoPool,
    ) {
        ingress
            .run(None, || Ok::<_, ScribeError>(()))
            .await
            .expect("ingress job");
        let replayed = ReplayedSealKey {
            stream: StreamIdentity::new(
                crate::scribe::stream_identity::NodeId::generate(),
                crate::scribe::stream_identity::WriterEpoch::new(1),
            ),
            seal_key: idle_seal_key(),
            shard_id: 0,
            wal_lane: 0,
            data_records: Vec::new(),
            append_metas: Vec::new(),
            wal_segments: Vec::new(),
            commits: Vec::new(),
        };
        let _ = persistence
            .submit(ScribePersistenceCpuOp::RestoreReplay {
                replayed: Box::new(replayed),
            })
            .await;
        let root = tempfile::tempdir().expect("WAL root");
        let writer = crate::scribe::wal::WalWriter::new(
            root.path(),
            *crate::scribe::stream_identity::NodeId::generate().as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer");
        wal_io
            .submit(crate::scribe::execution_lanes::ScribeWalIoOp::SyncWal {
                wal: writer.handle_for_shard(0).expect("WAL handle"),
                segments: Vec::new(),
            })
            .await
            .expect("WAL sync");
        ingress.drain().await;
        persistence.drain().await;
        wal_io.drain().await;
    }

    /// Builds the stable owner-local seal key used by lane transition proof.
    fn idle_seal_key() -> SealKey {
        SealKey::new(
            crate::test_support::tenant(),
            crate::catalog::TableRef::new(crate::namespaces::BifrostNamespace::Bifrost, "idle"),
            crate::test_support::day_partition(2026, 1, 1),
        )
    }

    /// Incremental replay settlement never retains more than one completed group.
    #[test]
    fn replay_retirement_settlement_has_one_pending_group() {
        let root = tempfile::tempdir().expect("WAL root");
        let node = crate::scribe::stream_identity::NodeId::generate();
        let stream = StreamIdentity::new(node, crate::scribe::stream_identity::WriterEpoch::new(1));
        let writer = crate::scribe::wal::WalWriter::new(
            root.path(),
            *node.as_bytes(),
            1,
            crate::scribe::wal::WalConfig::default(),
        )
        .expect("WAL writer");
        let wal = writer.handle_for_shard(0).expect("WAL handle");
        let manifest_path = crate::scribe::replay::shard_manifest_path(root.path(), stream, 0);
        let shard_dir = manifest_path.parent().expect("shard directory");
        std::fs::create_dir_all(shard_dir).expect("shard directory");
        let seal_key = idle_seal_key();
        let mut settlement = ReplayRetirementSettlement::new(root.path());
        for index in 1_u64..=2 {
            let path = shard_dir.join(format!("{}.wal", index - 1));
            crate::scribe::wal::WalSegment::create(
                &path,
                crate::scribe::wal::SegmentHeader::new(*node.as_bytes(), 1, index - 1, 0),
            )
            .expect("retirement fixture");
            let segment = crate::scribe::wal::WalSegmentRef { path };
            wal.retain_segments(std::slice::from_ref(&segment))
                .expect("generation reference");
            let retirement = crate::scribe::shards::ReplayRetirement {
                wal: wal.clone(),
                segments: vec![segment.clone()],
                stream,
                seal_key: seal_key.clone(),
                sealed_lsn: crate::scribe::wal::WalLsn::new(index),
            };
            settlement.settle(&retirement, 0).expect("settlement");
            assert!(!segment.path.exists(), "settled segment retires");
            settlement
                .settle(&retirement, 0)
                .expect("settlement retry is idempotent");
        }
        assert_eq!(settlement.high_water(), 1);
        assert_eq!(
            crate::scribe::manifest::read_manifest(&manifest_path)
                .expect("manifest read")
                .expect("manifest")
                .get_sealed_lsn(&seal_key),
            Some(crate::scribe::wal::WalLsn::new(2))
        );
    }

    /// Projected payloads retain their caller-provided run identifier as the
    /// correlation value used by the projected-observation path.
    ///
    /// # Panics
    ///
    /// Panics when the projected payload is refused or when its `run_id` column is
    /// missing, not UTF-8, or not the caller's value.
    #[test]
    fn projected_run_id_remains_correlation_data() {
        let rows = batch(
            vec![Field::new("run_id", DataType::Utf8, false)],
            vec![Arc::new(StringArray::from(vec!["client-run"]))],
        );
        let error = decode(
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ])),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(
                    rows.schema().as_ref(),
                )),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
        .expect("projected run_id is correlation data");
        let run_id = error
            .column_by_name("run_id")
            .expect("projected run_id remains present")
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("run_id is Utf8");
        assert_eq!(run_id.value(0), "client-run");
    }

    /// Encodes a `RecordBatch` as Arrow IPC bytes for native ingress tests.
    fn ipc_bytes(b: &RecordBatch) -> Bytes {
        let mut payload = Vec::new();
        let mut w = StreamWriter::try_new(&mut payload, b.schema().as_ref()).expect("IPC writer");
        w.write(b).expect("IPC write");
        w.finish().expect("IPC finish");
        payload.into()
    }

    /// Decode one native ingress payload with fixed request, batch-id, and
    /// event-window fixtures, deriving the expected fingerprint from `schema`.
    ///
    /// The `run_id` canonicalization cases differ only in their input schema, so
    /// this helper keeps the boilerplate `decode` arguments out of each case.
    ///
    /// # Errors
    /// Returns the same [`ScribeError`] as [`decode`] when the payload fails
    /// native decoding, schema validation, or physical-field canonicalization.
    fn decode_native(
        payload: IngressPayload,
        principal: &Principal,
        schema: &Schema,
    ) -> Result<RecordBatch, ScribeError> {
        decode(
            payload,
            &DecodeContext {
                attribution: Attribution::direct(principal.id).into(),
                workload: None,
                card_scope: principal.card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(schema)),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
    }

    /// Native payloads preserve one valid client run identifier while stamping
    /// exactly one authoritative nullable `run_id` column for the physical record.
    ///
    /// # Panics
    ///
    /// Panics when the fixture Card does not parse, decode rejects the valid
    /// Utf8 `run_id`, the output does not carry exactly one nullable Utf8
    /// `run_id` holding the client value, or an Int64 or duplicated `run_id`
    /// is accepted or refused with anything other than `InvalidFrame`.
    #[test]
    fn native_run_id_is_replaced_by_one_authoritative_nullable_field() {
        let card = CardRef::from_str("Service/python-integration-writer@1.0.0").expect("card");
        let card = CardRef {
            uid: Some(CardUid::new(Uuid::now_v7().to_string()).expect("card uid")),
            ..card
        };
        let principal = crate::test_support::scoped_service(
            vec![card.uid.clone().expect("resolved card uid")],
            PermissionSet::new(),
        );
        let rows = batch(
            vec![
                Field::new("value", DataType::Int64, false),
                Field::new("run_id", DataType::Utf8, false),
                Field::new(SUBJECT_CARD_UID, DataType::Utf8, false),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1_i64])),
                Arc::new(StringArray::from(vec!["client-run"])),
                Arc::new(StringArray::from(vec![uid_text(&card)])),
            ],
        );
        let native = decode_native(
            IngressPayload::ArrowIpc(ipc_bytes(&rows)),
            &principal,
            rows.schema().as_ref(),
        )
        .expect("native run_id is preserved and canonicalized");
        assert_eq!(
            native
                .schema()
                .fields()
                .iter()
                .filter(|f| f.name() == "run_id")
                .count(),
            1
        );
        let run_id_index = native.schema().index_of("run_id").expect("native run_id");
        assert!(native.schema().field(run_id_index).is_nullable());
        let run_id = native
            .column(run_id_index)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("native run_id is Utf8");
        assert_eq!(run_id.value(0), "client-run");

        let invalid_type = batch(
            vec![Field::new("run_id", DataType::Int64, false)],
            vec![Arc::new(Int64Array::from(vec![1_i64]))],
        );
        let invalid = decode_native(
            IngressPayload::ArrowIpc(ipc_bytes(&invalid_type)),
            &principal,
            invalid_type.schema().as_ref(),
        )
        .expect_err("native run_id type is validated");
        assert!(matches!(invalid, ScribeError::InvalidFrame));

        let duplicate = batch(
            vec![
                Field::new("run_id", DataType::Utf8, false),
                Field::new("run_id", DataType::Utf8, false),
            ],
            vec![
                Arc::new(StringArray::from(vec!["first"])),
                Arc::new(StringArray::from(vec!["second"])),
            ],
        );
        let dup_err = decode_native(
            IngressPayload::ArrowIpc(ipc_bytes(&duplicate)),
            &principal,
            duplicate.schema().as_ref(),
        )
        .expect_err("duplicate native physical fields fail closed");
        assert!(matches!(dup_err, ScribeError::InvalidFrame));
    }

    /// A `card_uid` value outside the service principal's own Card scope is refused
    /// during decode, before any writer admission sees the frame.
    ///
    /// # Panics
    ///
    /// Panics when decode accepts the out-of-scope row or refuses it with anything
    /// other than `CardScopeDenied`.
    #[test]
    fn card_scope_rejects_before_writer_admission() {
        let card = resolved_card("Service/billing@1.0.0");
        let principal = crate::test_support::scoped_service(
            vec![card.uid.clone().expect("resolved card uid")],
            PermissionSet::new(),
        );
        let rows = batch(
            vec![Field::new(SUBJECT_CARD_UID, DataType::Utf8, false)],
            vec![Arc::new(StringArray::from(vec![
                Uuid::now_v7().to_string(),
            ]))],
        );
        let error = decode(
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ])),
            &DecodeContext {
                attribution: Attribution::direct(principal.id).into(),
                workload: None,
                card_scope: principal.card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(
                    rows.schema().as_ref(),
                )),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
        .expect_err("card outside scope");
        assert!(matches!(
            error,
            crate::contracts::ScribeError::CardScopeDenied
        ));
    }

    /// A duplicated Arrow column name is refused before any correlation or
    /// managed-column work, on a dynamic table with no built-in definition.
    ///
    /// `card_uid` is a permitted client correlation column rather than a
    /// server-owned one, so a duplicate pair is removed wholesale by the later
    /// projection while name lookup only ever sees the first occurrence. An
    /// authorized (here null) first column could therefore hide a second,
    /// out-of-scope assertion. The shared decode guard rejects the frame first.
    ///
    /// # Panics
    ///
    /// Panics when decode accepts the duplicated column or refuses it with anything
    /// other than `InvalidFrame`.
    #[test]
    fn duplicate_arrow_column_names_fail_closed_for_dynamic_tables() {
        let rows = batch(
            vec![
                Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
                Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
            ],
            vec![
                Arc::new(StringArray::from(vec![None::<&str>])),
                Arc::new(StringArray::from(vec![Some(Uuid::now_v7().to_string())])),
            ],
        );
        let error = decode(
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ])),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(
                    rows.schema().as_ref(),
                )),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
        .expect_err("a duplicated column name fails closed before WAL");
        assert!(matches!(error, ScribeError::InvalidFrame));
    }

    /// Decode keeps the caller's field order and binds each value to its field by
    /// name, so a payload whose fields are not in alphabetical order keeps every
    /// value under its own name.
    ///
    /// # Panics
    ///
    /// Panics when decode refuses the payload, when the decoded fields change
    /// order, or when either column's value moves to the other field.
    #[test]
    fn schema_fields_map_by_name_not_position() {
        let rows = batch(
            vec![
                Field::new("second", DataType::Int64, false),
                Field::new("first", DataType::Int64, false),
            ],
            vec![
                Arc::new(Int64Array::from(vec![2_i64])),
                Arc::new(Int64Array::from(vec![1_i64])),
            ],
        );
        let decoded = decode(
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ])),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(
                    rows.schema().as_ref(),
                )),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
        .expect("schema is valid");
        assert_eq!(decoded.schema().field(0).name(), "second");
        assert_eq!(decoded.schema().field(1).name(), "first");
        assert_eq!(
            decoded
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            2
        );
        assert_eq!(
            decoded
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            1
        );
    }

    /// Decode finishes schema validation and server stamping before
    /// acknowledgement: the decoded batch carries the principal, event-time,
    /// ingestion-time, and request columns, and neither a tenant column nor a
    /// per-row batch column.
    ///
    /// # Panics
    ///
    /// Panics when decode refuses the payload, when a stamped managed column is
    /// missing, or when a tenant or batch-identity column is present.
    #[test]
    fn ipc_decode_schema_type_validation_and_stamping_precede_ack() {
        let rows = batch(
            vec![Field::new("value", DataType::Int64, false)],
            vec![Arc::new(Int64Array::from(vec![1_i64]))],
        );
        let decoded = decode(
            IngressPayload::Canonical(crate::contracts::CanonicalIngress::unreserved(vec![
                rows.clone(),
            ])),
            &DecodeContext {
                attribution: Attribution::direct(principal().id).into(),
                workload: None,
                card_scope: principal().card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(
                    rows.schema().as_ref(),
                )),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
        .expect("schema is valid");
        assert!(decoded.schema().index_of("data_tenant_id").is_err());
        assert!(decoded.schema().index_of(SUB_PRINCIPAL_ID).is_ok());
        assert!(decoded.schema().index_of(ACT_PRINCIPAL_ID).is_ok());
        assert!(decoded.schema().index_of("wyrd_batch_id").is_err());
        assert!(decoded.schema().index_of(WYRD_INGESTED_AT).is_ok());
        assert!(decoded.schema().index_of(WYRD_INGESTED_AT).is_ok());
        assert!(decoded.schema().index_of(WYRD_REQUEST_ID).is_ok());
    }

    /// The signed UID text of a resolved scope member, as a writer sends it.
    ///
    /// # Panics
    /// Panics when `card` carries no UID.
    fn uid_text(card: &CardRef) -> String {
        card.uid
            .as_ref()
            .expect("resolved card carries a UID")
            .to_string()
    }

    /// Builds a card-scoped service principal used by native ingest arms.
    ///
    /// # Panics
    /// Panics when the static Card reference or the minted UUIDv7 Card UID
    /// fails to parse.
    fn scoped_service_principal() -> (Principal, CardRef) {
        let card = CardRef::from_str("Service/python-integration-writer@1.0.0").expect("card");
        let card = CardRef {
            uid: Some(CardUid::new(Uuid::now_v7().to_string()).expect("card uid")),
            ..card
        };
        let principal = crate::test_support::scoped_service(
            vec![card.uid.clone().expect("resolved card uid")],
            PermissionSet::new(),
        );
        (principal, card)
    }

    /// Encodes one record batch as a native Arrow IPC stream payload.
    fn ipc_payload(rows: &RecordBatch) -> IngressPayload {
        let mut payload = Vec::new();
        let mut writer = StreamWriter::try_new(&mut payload, rows.schema().as_ref())
            .expect("IPC writer initializes");
        writer.write(rows).expect("IPC batch writes");
        writer.finish().expect("IPC writer finishes");
        IngressPayload::ArrowIpc(payload.into())
    }

    /// Field names of a stamped batch, in physical order.
    fn stamped_field_names(batch: &RecordBatch) -> Vec<String> {
        batch
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect()
    }

    /// The canonical managed field-name order for a single `value` user column.
    fn canonical_managed_order() -> Vec<String> {
        Schema::new(crate::tables::managed_columns::ensure_managed_columns(
            vec![Field::new("value", DataType::Int64, false)],
        ))
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect()
    }

    /// A stamped native payload has the canonical managed field order the
    /// Oracle's pinned sealed-fragment fingerprint requires.
    ///
    /// # Panics
    ///
    /// Panics when the payload is refused or when the stamped field order differs
    /// from the canonical managed order.
    #[test]
    fn native_stamping_lands_in_canonical_managed_order() {
        let (principal, card) = scoped_service_principal();
        let rows = batch(
            vec![
                Field::new("value", DataType::Int64, false),
                Field::new(SUBJECT_CARD_UID, DataType::Utf8, false),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1_i64])),
                Arc::new(StringArray::from(vec![uid_text(&card)])),
            ],
        );
        let decoded = decode(
            ipc_payload(&rows),
            &DecodeContext {
                attribution: Attribution::direct(principal.id).into(),
                workload: None,
                card_scope: principal.card_scope(),
                dimensions: None,
                expected_schema_fingerprint: Some(source_schema_fingerprint(
                    rows.schema().as_ref(),
                )),
                request_id: &RequestId::now_v7(),
                receipt_micros: receipt_now(),
                definition: None,
                registered_schema: None,
                conform: None,
            },
        )
        .expect("native ingest is stamped");
        assert_eq!(
            stamped_field_names(&decoded),
            canonical_managed_order(),
            "stamping must yield the canonical managed field order",
        );
    }

    /// Every server-owned column and any other `wyrd_*` name, such as the
    /// unmanaged `wyrd_custom`, is reserved and rejected when a native
    /// payload supplies it.
    ///
    /// # Panics
    ///
    /// Panics when a native payload supplying any other managed column is accepted
    /// or refused with anything other than `InvalidFrame`.
    #[test]
    fn native_other_reserved_columns_still_rejected() {
        let (principal, card) = scoped_service_principal();
        for reserved in [
            WYRD_INGESTED_AT,
            WYRD_REQUEST_ID,
            SUB_PRINCIPAL_ID,
            ACT_PRINCIPAL_ID,
            "wyrd_custom",
        ] {
            let rows = batch(
                vec![
                    Field::new(reserved, DataType::Utf8, false),
                    Field::new(SUBJECT_CARD_UID, DataType::Utf8, false),
                ],
                vec![
                    Arc::new(StringArray::from(vec!["caller"])),
                    Arc::new(StringArray::from(vec![uid_text(&card)])),
                ],
            );
            let error = decode(
                ipc_payload(&rows),
                &DecodeContext {
                    attribution: Attribution::direct(principal.id).into(),
                    workload: None,
                    card_scope: principal.card_scope(),
                    dimensions: None,
                    expected_schema_fingerprint: Some(source_schema_fingerprint(
                        rows.schema().as_ref(),
                    )),
                    request_id: &RequestId::now_v7(),
                    receipt_micros: receipt_now(),
                    definition: None,
                    registered_schema: None,
                    conform: None,
                },
            )
            .expect_err("server-owned managed columns are reserved");
            assert!(matches!(error, ScribeError::InvalidFrame), "{reserved}");
        }
    }

    /// Lane saturation emits a closed lane-labelled rejection counter.
    ///
    /// Proves [`record_lane_saturation`] advances
    /// `bifrost_scribe_lane_saturation_total{lane}` under the closed lane
    /// vocabulary and carries no tenant, table, or request identity, so a lane
    /// shedding load is distinguishable in telemetry from a memory rejection.
    #[test]
    fn lane_saturation_emits_rejection_counter() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            record_lane_saturation("ingress");
            record_lane_saturation("ingress");
        });
        let snapshot = recorder.snapshot();
        assert_eq!(
            snapshot
                .counters
                .get("bifrost_scribe_lane_saturation_total{lane=\"ingress\"}")
                .copied(),
            Some(2)
        );
        assert!(!snapshot.counters.keys().any(|key| {
            ["tenant", "table", "request", "node", "error", "sql"]
                .iter()
                .any(|forbidden| key.contains(forbidden))
        }));
    }

    /// Resolve one card text into a reference carrying a freshly minted UID.
    ///
    /// Scope members are signed with their registry UID at mint time, so a test
    /// scope must model the same shape: identity plus a trusted UID.
    fn resolved_card(text: &str) -> CardRef {
        let card = CardRef::from_str(text).expect("scope member parses");
        CardRef {
            uid: Some(CardUid::new(Uuid::now_v7().to_string()).expect("card uid")),
            ..card
        }
    }

    /// The signed UIDs of resolved `cards`, in order.
    ///
    /// # Panics
    /// Panics when any of `cards` carries no UID.
    fn member_uids(cards: &[&CardRef]) -> Vec<CardUid> {
        cards
            .iter()
            .map(|card| card.uid.clone().expect("resolved card uid"))
            .collect()
    }

    /// How a single-row fixture carries its optional `card_uid` correlation.
    #[derive(Debug, Clone, Copy)]
    enum SuppliedCardUid<'a> {
        /// The batch has no `card_uid` column at all.
        Absent,
        /// The batch has the column and the row's value is null.
        Null,
        /// The batch has the column and the row carries this text.
        Text(&'a str),
    }

    /// Stamp one single-row batch carrying the supplied optional `card_uid`.
    ///
    /// # Errors
    /// Returns the stamping refusal, `CardScopeDenied` for an unauthorized UID.
    fn stamp_card_uid(
        principal: &Principal,
        card_uid: SuppliedCardUid<'_>,
    ) -> Result<RecordBatch, ScribeError> {
        let mut fields = vec![Field::new("value", DataType::Int64, false)];
        let mut columns: Vec<ArrayRef> = vec![Arc::new(Int64Array::from(vec![1_i64]))];
        let value = match card_uid {
            SuppliedCardUid::Absent => None,
            SuppliedCardUid::Null => Some(None),
            SuppliedCardUid::Text(text) => Some(Some(text)),
        };
        if let Some(value) = value {
            fields.push(Field::new(SUBJECT_CARD_UID, DataType::Utf8, true));
            columns.push(Arc::new(StringArray::from(vec![value])));
        }
        stamp_correlation_columns(
            &batch(fields, columns),
            &stamping_context(principal, principal.card_scope(), &RequestId::now_v7()),
        )
    }

    /// Read the single stamped `card_uid` value of a one-row batch.
    ///
    /// # Panics
    /// Panics when the batch has no `Utf8` `card_uid` column.
    fn stamped_card_uid(stamped: &RecordBatch) -> Option<String> {
        let index = stamped
            .schema()
            .index_of(SUBJECT_CARD_UID)
            .expect("subject_card_uid column");
        let uids = stamped
            .column(index)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("subject_card_uid is Utf8");
        (!uids.is_null(0)).then(|| uids.value(0).to_owned())
    }

    /// Optional and scoped Card correlation stamps only signed UIDs.
    ///
    /// # Panics
    ///
    /// Panics when an absent or null correlation does not stamp a null
    /// `card_uid`, when a scoped member's signed UID is not stamped unchanged,
    /// or when a UID outside the scope, a member's reference text, or
    /// malformed text is admitted.
    #[test]
    fn optional_and_scoped_card_correlations_stamp_signed_uids() {
        let root = resolved_card("Service/checkout@1.0.0");
        let secondary = resolved_card("Agent/planner@2.0.0");
        let principal = crate::test_support::scoped_service(
            member_uids(&[&root, &secondary]),
            PermissionSet::new(),
        );

        for (label, supplied) in [
            ("absent", SuppliedCardUid::Absent),
            ("explicit null", SuppliedCardUid::Null),
        ] {
            let stamped = stamp_card_uid(&principal, supplied)
                .unwrap_or_else(|_| panic!("{label} correlation is admitted"));
            assert_eq!(
                stamped_card_uid(&stamped),
                None,
                "{label} correlation stamps no card_uid"
            );
            for column in [SUB_PRINCIPAL_ID, ACT_PRINCIPAL_ID] {
                let stamped_principal = stamped
                    .column_by_name(column)
                    .and_then(|values| values.as_any().downcast_ref::<StringArray>())
                    .unwrap_or_else(|| panic!("{column} is a Utf8 column"));
                assert_eq!(
                    stamped_principal.value(0),
                    principal.id.to_string(),
                    "{label} correlation still stamps the exact {column}"
                );
            }
        }

        for member in [&root, &secondary] {
            let uid = uid_text(member);
            let stamped = stamp_card_uid(&principal, SuppliedCardUid::Text(&uid))
                .expect("a signed scope member is admitted");
            assert_eq!(
                stamped_card_uid(&stamped),
                Some(uid),
                "{member} stamps its own signed UID, never the root's"
            );
        }

        for (label, supplied) in [
            ("a member's reference text", root.to_string()),
            ("malformed correlation text", "not-a-card-uid".to_owned()),
            ("a UID outside the scope", Uuid::now_v7().to_string()),
        ] {
            let error = stamp_card_uid(&principal, SuppliedCardUid::Text(&supplied))
                .expect_err("{label} fails closed");
            assert!(
                matches!(error, ScribeError::CardScopeDenied),
                "{label} fails closed without registry IO"
            );
        }
    }

    /// The SYSTEM writer may correlate result rows only with its one signed
    /// Verifier, and Scribe stamps that Verifier's signed UID.
    ///
    /// The SYSTEM principal has no root Card, so its signed scope is the sole
    /// authority for row correlation: a row naming another Verifier is a
    /// forgery and refuses the frame before admission.
    ///
    /// # Panics
    ///
    /// Panics when the signed Verifier is refused or stamps a UID other than
    /// its signed one, or when a different Verifier's UID is admitted.
    #[test]
    fn system_writer_correlates_only_its_signed_verifier() {
        let verifier = resolved_card("Verifier/drift@1.0.0");
        let principal = Principal::new(
            PrincipalId::new(Uuid::now_v7()),
            PrincipalKind::System,
            crate::test_support::tenant(),
            PermissionSet::new(),
        )
        .with_card_access(
            wyrd_spec::auth::CardAccess::Scoped {
                cards: member_uids(&[&verifier]),
            },
            None,
        );
        let uid = uid_text(&verifier);

        let stamped = stamp_card_uid(&principal, SuppliedCardUid::Text(&uid))
            .expect("the signed Verifier is admitted");
        assert_eq!(stamped_card_uid(&stamped), Some(uid));

        let forged = uid_text(&resolved_card("Verifier/other@1.0.0"));
        assert!(matches!(
            stamp_card_uid(&principal, SuppliedCardUid::Text(&forged)),
            Err(ScribeError::CardScopeDenied)
        ));
    }

    /// A column whose storage matches a registered Variant but whose Variant
    /// identity does not — the bare storage Struct, or the marker with
    /// parameters — is refused as an unsupported type naming the column,
    /// while the canonical Variant conforms unchanged.
    ///
    /// # Panics
    ///
    /// Panics when a mismatched identity conforms or is refused with another
    /// error, or the canonical Variant is refused.
    #[test]
    fn a_variant_identity_mismatch_is_an_unsupported_type() {
        let variant = wyrd_types::variant::variant_field("payload", true);
        let registered =
            iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&Schema::new(vec![
                variant.clone(),
            ]))
            .expect("a Variant registers");
        let storage =
            arrow::array::StructArray::new_null(wyrd_types::variant::variant_storage_fields(), 1);
        let send = |field: Field| {
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![field])),
                vec![Arc::new(storage.clone()) as ArrayRef],
            )
            .expect("batch builds")
        };
        let mut parameters = variant.metadata().clone();
        parameters.insert(
            arrow_schema::extension::EXTENSION_TYPE_METADATA_KEY.to_owned(),
            "{\"shredded\":true}".to_owned(),
        );

        conform_to_registered(&send(variant.clone()), &registered)
            .expect("the canonical Variant conforms");
        for sent in [
            Field::new("payload", variant.data_type().clone(), true),
            variant.with_metadata(parameters),
        ] {
            assert!(matches!(
                conform_to_registered(&send(sent), &registered),
                Err(ScribeError::ContractViolation(BifrostError::UnsupportedType { ref field, .. }))
                    if field == "payload"
            ));
        }
    }

    /// A registered `(a, b)` table: two optional Long columns.
    fn registered_ab() -> iceberg::spec::Schema {
        let long = || iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Long);
        iceberg::spec::Schema::builder()
            .with_fields(vec![
                Arc::new(iceberg::spec::NestedField::optional(1, "a", long())),
                Arc::new(iceberg::spec::NestedField::optional(2, "b", long())),
            ])
            .build()
            .expect("the (a, b) schema builds")
    }

    /// Columns are matched to the registered schema by name: a batch sent as
    /// `(card_uid, b, a)` comes back as `(a, b, card_uid)` with each column's
    /// values intact; the unregistered `card_uid` input keeps its place after
    /// the registered columns for the later checks to judge.
    ///
    /// # Panics
    ///
    /// Panics when the batch is refused, the order differs, or a value moves.
    #[test]
    fn columns_are_put_in_declared_order_by_name() {
        let rows = RecordBatch::try_from_iter([
            (
                SUBJECT_CARD_UID,
                Arc::new(StringArray::from(vec![None::<&str>])) as ArrayRef,
            ),
            ("b", Arc::new(Int64Array::from(vec![2])) as ArrayRef),
            ("a", Arc::new(Int64Array::from(vec![1])) as ArrayRef),
        ])
        .expect("batch builds");

        let ordered = conform_to_registered(&rows, &registered_ab()).expect("names all match");

        let names = ordered
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>();
        assert_eq!(names, ["a", "b", SUBJECT_CARD_UID]);
        assert_eq!(
            ordered.column(0).as_ref(),
            &Int64Array::from(vec![1]) as &dyn Array
        );
    }
}
