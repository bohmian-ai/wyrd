//! Tier-2 promotion fixture: a real Scribe and a real Forge over one database.
//!
//! Contains no tests. Everything here composes production owners — the real
//! `BifrostCatalog`, the real `ScribeImpl`, the real `Forge` scheduler, and the
//! real `ForgeWorker` — over a repository-managed Postgres and a local
//! warehouse. No durable state is fabricated: every `vala.file_list` row this
//! fixture presents to Forge was written by Scribe from a batch it encoded.
//!
//! Two thin adapters exist because their production counterparts are
//! server-private: a counting [`ForgeObjectStore`] over the same operator, and
//! a delegating [`iceberg::Catalog`] that can refuse or park one commit. Both
//! are plumbing around the real dependency, not a second implementation of it.

use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::{
    ArrayRef, BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
    StructArray, TimestampMicrosecondArray, TimestampNanosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema as ArrowSchema, TimeUnit};
use arrow::ipc::writer::StreamWriter;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::TryStreamExt as _;
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::{
    Catalog, Error as IcebergError, ErrorKind as IcebergErrorKind, Namespace, NamespaceIdent,
    TableCommit, TableCreation, TableIdent,
};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectMeta, ObjectStoreExt as _};
use secrecy::ExposeSecret as _;
use sha2::{Digest as _, Sha256};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::catalog::{
    BifrostCatalog, CreateTableRequest, TableRef, TenantTableBinding, warehouse_uri,
};
use vala_bifrost_redux::forge::{
    Forge, ForgeBuildConfig, ForgeClock, ForgeClockControl, ForgeConfig, ForgeError,
    ForgeObjectPages, ForgeObjectStore, ForgeObjects, ForgeRoleReadiness, ForgeSchedulerTrigger,
    ForgeTelemetry, ForgeWorker, ForgeWorkerCompletionObserver, ForgeWorkerConfig,
};
use vala_bifrost_redux::maintenance::staging_file_channel;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::resources::{
    BifrostResourcePolicy, BifrostRole, BifrostRuntimeResources, BifrostVolumeRoots,
    ForgeResources, ResourceSource, SystemResourceSnapshot,
};
use vala_bifrost_redux::scribe::admission::AdmissionConfig;
use vala_bifrost_redux::scribe::wal::{WalConfig, WalWriter};
use vala_bifrost_redux::scribe::{
    NativeIngressTestFrame, ScribeBuildConfig, ScribeExecutionPools, ScribeImpl,
    ScribeIngressCpuPool, ScribePersistenceConfig, ScribePersistenceCpuPool, ScribePressureConfig,
    ScribeWalIoPool,
};
use vala_bifrost_redux::storage::BifrostStorage;
use vala_sql::OperatorPool;
use vala_sql::queries::forge_tasks::ForgeTasks;
use vala_sql::queries::oracle_reader_authority::TableCut;
use vala_sql::row_types::forge_tasks::ForgeTaskTableIdentity;
use vala_sql::row_types::oracle_reader_authority::TableAuthorityIdentity;
use wyrd_bench::BenchmarkRecorder;
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder};
use wyrd_runtime::objects::{ObjectSlots, ObjectStage};
use wyrd_runtime::outbox::OutboxFull;
use wyrd_spec::DataTenantId;
use wyrd_spec::storage::ObjectFact;
use wyrd_telemetry::{TelemetryGuard, TestTraceCapture};
use wyrd_types::variant::is_variant;

/// Bounded wait every fixture handshake uses instead of a sleep.
const FIXTURE_BOUND: Duration = Duration::from_secs(30);

/// Object-store seam that delegates every call and counts what promotion did.
///
/// The promotion route is defined by what it does *not* do to the object
/// store: it reads footers and never deletes a data object. Counting the
/// delegated calls is therefore the direct proof, and it stays honest because
/// every call still reaches the production implementation.
#[derive(Debug)]
pub(crate) struct CountingObjectStore {
    /// Production Forge object operations every delegated call runs against.
    inner: ForgeObjects,
    /// Number of delegated deletes, which promotion must leave at zero.
    deletes: AtomicUsize,
    /// Number of delegated object reads, shared so a seam can snapshot it.
    reads: Arc<AtomicUsize>,
    /// Number of delegated object stats, which prove a pre-IO refusal.
    stats: AtomicUsize,
    /// Optional pause applied to one delegated stat.
    stat_pause: CallPause,
    /// Remaining delegated stats to fail with an injected transient error.
    stat_errors: AtomicUsize,
    /// Optional pause applied to one delegated delete, before it is submitted.
    delete_pause: CallPause,
    /// Remaining delegated deletes to submit and then report as unknown.
    delete_errors: AtomicUsize,
    /// Remaining delegated deletes to submit and then report as already absent.
    delete_absences: AtomicUsize,
    /// Entries per orphan-listing page; `0` keeps the production page size.
    list_page_entries: AtomicUsize,
    /// Every `start_after` cursor orphan listing has been given, in order.
    list_cursors: Mutex<Vec<Option<String>>>,
}

/// Deterministic pause seam over exactly one delegated object-store call.
///
/// A cleanup candidate's fresh reachability proof begins with a stat, so
/// suspending that one call is the only place a test can observe the durable
/// state a preparation committed while no Postgres transaction is open and no
/// deletion has been submitted. Suspending the delete instead holds the caller
/// inside the polled deletion future, which is the only place the boundary
/// between a pre- and a post-submission outcome can be driven. Both handshakes
/// use `Notify::notify_one`, whose permit is stored, so neither side can miss
/// the other and no sleep is needed. A caller that cancels rather than releases
/// simply drops the suspended future, leaving the real operator untouched.
#[derive(Debug, Default)]
struct CallPause {
    /// One-based call ordinal to suspend at; `0` disables the gate.
    at: AtomicUsize,
    /// Signalled once the selected call is suspended.
    arrived: tokio::sync::Notify,
    /// Signalled by the test to let the suspended call proceed.
    release: tokio::sync::Notify,
}

impl CountingObjectStore {
    /// Wrap production Forge object operations over `storage` in a counting seam.
    pub(crate) fn new(storage: &BifrostStorage) -> Arc<Self> {
        Arc::new(Self {
            inner: ForgeObjects::new(storage),
            deletes: AtomicUsize::new(0),
            reads: Arc::new(AtomicUsize::new(0)),
            stats: AtomicUsize::new(0),
            stat_pause: CallPause::default(),
            stat_errors: AtomicUsize::new(0),
            delete_pause: CallPause::default(),
            delete_errors: AtomicUsize::new(0),
            delete_absences: AtomicUsize::new(0),
            list_page_entries: AtomicUsize::new(0),
            list_cursors: Mutex::new(Vec::new()),
        })
    }

    /// Splits orphan listing into pages of exactly `entries` keys.
    ///
    /// The production adapter owns page granularity, so a scan-bound proof
    /// needs a seam that can make a page small enough for the per-run page cap
    /// to bite deterministically.
    pub(crate) fn page_listing_by(&self, entries: usize) {
        self.list_page_entries.store(entries, Ordering::Release);
    }

    /// Returns every cursor orphan listing has been resumed from, in order.
    pub(crate) fn list_cursors(&self) -> Vec<Option<String>> {
        self.list_cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return how many objects were stat'ed.
    pub(crate) fn stats(&self) -> usize {
        self.stats.load(Ordering::Acquire)
    }

    /// Suspend the stat whose one-based ordinal is `at`, counting from now.
    ///
    /// The caller then awaits [`Self::stat_paused`] and finally calls
    /// [`Self::release_stat`], which is the whole handshake: no other stat is
    /// affected and nothing is timed.
    pub(crate) fn pause_stat_at(&self, at: usize) {
        self.stat_pause
            .at
            .store(self.stats() + at, Ordering::Release);
    }

    /// Wait until the armed stat is suspended inside the delegated call.
    pub(crate) async fn stat_paused(&self) {
        self.stat_pause.arrived.notified().await;
    }

    /// Let the suspended stat proceed to the real operator.
    pub(crate) fn release_stat(&self) {
        self.stat_pause.release.notify_one();
    }

    /// Fail the next `count` delegated stats with an injected transient error.
    ///
    /// The error is a generic object-store failure rather than `NotFound`, so
    /// it exercises the branch where the object's existence stays unknown.
    pub(crate) fn fail_next_stats(&self, count: usize) {
        self.stat_errors.store(count, Ordering::Release);
    }

    /// Let the next `count` delegated deletes take effect, then report failure.
    ///
    /// This is the acceptance-unknown shape a real object store produces when
    /// the deletion happened but its acknowledgement was lost, so the caller
    /// must treat the candidate as uncertain rather than deleted.
    pub(crate) fn fail_next_deletes(&self, count: usize) {
        self.delete_errors.store(count, Ordering::Release);
    }

    /// Let the next `count` delegated deletes take effect, then report absence.
    ///
    /// This is what a store reports when the object is already gone by the time
    /// the deletion is applied, which the caller must treat as a proven absence
    /// rather than as an unknown acceptance.
    pub(crate) fn not_found_next_deletes(&self, count: usize) {
        self.delete_absences.store(count, Ordering::Release);
    }

    /// Suspend the delete whose one-based ordinal is `at`, counting from now.
    ///
    /// The suspension happens before the real operator is called, so a caller
    /// that cancels instead of releasing leaves the object intact while its
    /// deletion counts as submitted.
    pub(crate) fn pause_delete_at(&self, at: usize) {
        self.delete_pause
            .at
            .store(self.deletes() + at, Ordering::Release);
    }

    /// Wait until the armed delete is suspended inside the delegated call.
    pub(crate) async fn delete_paused(&self) {
        self.delete_pause.arrived.notified().await;
    }

    /// Let the suspended delete proceed into the real operator.
    pub(crate) fn release_delete(&self) {
        self.delete_pause.release.notify_one();
    }

    /// Borrow the shared read counter so a catalog seam can snapshot it.
    pub(crate) fn read_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.reads)
    }

    /// Return how many objects were deleted.
    pub(crate) fn deletes(&self) -> usize {
        self.deletes.load(Ordering::Acquire)
    }

    /// Return how many objects or ranges were read.
    pub(crate) fn reads(&self) -> usize {
        self.reads.load(Ordering::Acquire)
    }
}

/// Builds one injected object-store failure for the fault seams below.
fn injected(message: &'static str) -> object_store::Error {
    object_store::Error::Generic {
        store: "fixture",
        source: message.into(),
    }
}

#[async_trait]
impl ForgeObjectStore for CountingObjectStore {
    async fn read(&self, path: &str) -> object_store::Result<Bytes> {
        self.reads.fetch_add(1, Ordering::AcqRel);
        self.inner.read(path).await
    }

    /// Page the production listing, optionally into smaller pages.
    ///
    /// Recording each cursor is what lets a resume proof assert that earlier
    /// pages are never relisted; re-chunking each production page keeps its
    /// order and cursor semantics while letting the page cap bite.
    fn list_pages(&self, prefix: &str, start_after: Option<&str>) -> ForgeObjectPages {
        self.list_cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(start_after.map(ToOwned::to_owned));
        let pages = self.inner.list_pages(prefix, start_after);
        let per_page = self.list_page_entries.load(Ordering::Acquire);
        if per_page == 0 {
            return pages;
        }
        Box::pin(
            pages
                .map_ok(move |page| {
                    futures_util::stream::iter(
                        page.chunks(per_page)
                            .map(|chunk| Ok(chunk.to_vec()))
                            .collect::<Vec<_>>(),
                    )
                })
                .try_flatten(),
        )
    }

    async fn stat(&self, path: &str) -> object_store::Result<ObjectMeta> {
        let ordinal = self.stats.fetch_add(1, Ordering::AcqRel) + 1;
        if self.stat_pause.at.load(Ordering::Acquire) == ordinal {
            self.stat_pause.at.store(0, Ordering::Release);
            self.stat_pause.arrived.notify_one();
            self.stat_pause.release.notified().await;
        }
        if self
            .stat_errors
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(injected("injected expired-cleanup stat failure"));
        }
        self.inner.stat(path).await
    }

    async fn delete(&self, path: &str) -> object_store::Result<()> {
        let ordinal = self.deletes.fetch_add(1, Ordering::AcqRel) + 1;
        if self.delete_pause.at.load(Ordering::Acquire) == ordinal {
            self.delete_pause.at.store(0, Ordering::Release);
            self.delete_pause.arrived.notify_one();
            self.delete_pause.release.notified().await;
        }
        let submitted = self.inner.delete(path).await;
        if self
            .delete_errors
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            submitted?;
            return Err(injected(
                "injected expired-cleanup delete acknowledgement failure",
            ));
        }
        if self
            .delete_absences
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            submitted?;
            return Err(object_store::Error::NotFound {
                path: path.to_owned(),
                source: "injected expired-cleanup delete absence".into(),
            });
        }
        submitted
    }
}

/// Acknowledges that cancellation dropped the parked catalog commit.
///
/// The guard is armed only while `update_table` awaits the fixture release. A
/// deliberate release disarms it; cancellation drops it and wakes the test that
/// has to observe the drain branch rather than guess at it.
struct ParkedCommitDropAck<'a> {
    /// Observable acknowledgement state, set before any waiter registers.
    dropped: &'a AtomicBool,
    /// Wakeup for a waiter already suspended when cancellation lands.
    ready: &'a tokio::sync::Notify,
    /// Whether dropping this guard must publish the acknowledgement.
    armed: bool,
}

impl<'a> ParkedCommitDropAck<'a> {
    /// Arm acknowledgement for one parked catalog commit.
    fn new(dropped: &'a AtomicBool, ready: &'a tokio::sync::Notify) -> Self {
        Self {
            dropped,
            ready,
            armed: true,
        }
    }

    /// Disarm after the fixture released the commit on purpose.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ParkedCommitDropAck<'_> {
    /// Publish acknowledgement only when the parked commit was cancelled.
    fn drop(&mut self) {
        if self.armed {
            self.dropped.store(true, Ordering::Release);
            self.ready.notify_waiters();
        }
    }
}

/// Catalog seam that delegates everything and can refuse or park one commit.
///
/// Only `update_table` is instrumented, and only before delegation, which is
/// exactly where certain non-acceptance lives: a refusal issued here is
/// knowledge that nothing landed, so the branches under test are the real ones
/// rather than a fabricated post-commit state.
#[derive(Debug)]
pub(crate) struct PromotionCatalogSeam {
    /// Real catalog every call is delegated to.
    inner: Arc<dyn Catalog>,
    /// Count of delegated and refused commit attempts.
    attempts: AtomicUsize,
    /// Count of delegated table loads, used to prove pre-IO refusal.
    loads: AtomicUsize,
    /// Remaining commits to refuse outright as definite conflicts.
    reject_budget: AtomicUsize,
    /// Object-store read count observed when the last conflict was issued.
    reads_at_conflict: AtomicUsize,
    /// Shared object-store read counter this seam samples on refusal.
    reads: Arc<AtomicUsize>,
    /// One-shot arm for parking the next commit before delegation.
    park_next: AtomicBool,
    /// Records that a parked commit reached the seam.
    parked: AtomicBool,
    /// Whether the parked commit is released as a definite conflict.
    reject_parked: AtomicBool,
    /// Wakes tests waiting for the parked commit.
    parked_ready: tokio::sync::Notify,
    /// Releases the parked commit.
    parked_release: tokio::sync::Notify,
    /// Records that cancellation dropped the parked commit.
    parked_dropped: AtomicBool,
    /// Wakes tests waiting for that cancellation.
    parked_drop_ready: tokio::sync::Notify,
    /// Whether every accepted commit's response is discarded before returning.
    lose_response: AtomicBool,
    /// Remaining accepted commits whose response never arrives at all.
    stall_response_budget: AtomicUsize,
    /// Storage adapter every loaded table is rebound to, once one is installed.
    ///
    /// The managed core reads inputs and writes rewrite outputs through the
    /// [`FileIO`] carried by the table it was handed, so replacing it here is
    /// the one place a scenario can observe or refuse an individual output
    /// without reimplementing the production write path.
    file_io: std::sync::OnceLock<iceberg::io::FileIO>,
}

impl PromotionCatalogSeam {
    /// Wrap the fixture catalog, sampling `reads` whenever a conflict is issued.
    pub(crate) fn new(inner: Arc<dyn Catalog>, reads: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            attempts: AtomicUsize::new(0),
            loads: AtomicUsize::new(0),
            reject_budget: AtomicUsize::new(0),
            reads_at_conflict: AtomicUsize::new(0),
            reads,
            park_next: AtomicBool::new(false),
            parked: AtomicBool::new(false),
            reject_parked: AtomicBool::new(false),
            parked_ready: tokio::sync::Notify::new(),
            parked_release: tokio::sync::Notify::new(),
            parked_dropped: AtomicBool::new(false),
            parked_drop_ready: tokio::sync::Notify::new(),
            lose_response: AtomicBool::new(false),
            stall_response_budget: AtomicUsize::new(0),
            file_io: std::sync::OnceLock::new(),
        })
    }

    /// Rebinds every table this seam loads onto `file_io`.
    ///
    /// Installed once per seam: a second install would leave earlier and later
    /// loads of the same table reading through different adapters, which is a
    /// scenario nothing needs and every assertion would have to reason about.
    ///
    /// # Panics
    ///
    /// Panics when an adapter is already installed.
    pub(crate) fn intercept_file_io(&self, file_io: iceberg::io::FileIO) {
        assert!(
            self.file_io.set(file_io).is_ok(),
            "one seam installs at most one storage adapter"
        );
    }

    /// Refuse the next `count` commits as definite, non-retryable conflicts.
    pub(crate) fn reject_next_commits(&self, count: usize) {
        self.attempts.store(0, Ordering::Release);
        self.reject_budget.store(count, Ordering::Release);
    }

    /// Refuse every later commit as a definite conflict, keeping the counters.
    ///
    /// Unlike [`Self::reject_next_commits`] this does not zero the attempt
    /// counter, because it is armed *during* a run whose earlier calls the
    /// scenario is still counting. It is what keeps a scenario that parks one
    /// plan's commit meaningful now that an attempt publishes each of its plans
    /// independently: without it the plans the parked one does not represent
    /// would commit normally and hand the attempt a success.
    pub(crate) fn reject_remaining_commits(&self) {
        self.reject_budget.store(usize::MAX, Ordering::Release);
    }

    /// Return how many commit attempts crossed this seam.
    pub(crate) fn attempts(&self) -> usize {
        self.attempts.load(Ordering::Acquire)
    }

    /// Return how many table loads crossed this seam.
    pub(crate) fn loads(&self) -> usize {
        self.loads.load(Ordering::Acquire)
    }

    /// Return the object-store read count sampled at the last refusal.
    pub(crate) fn reads_at_conflict(&self) -> usize {
        self.reads_at_conflict.load(Ordering::Acquire)
    }

    /// Park the next commit before it is delegated.
    pub(crate) fn park_next_commit(&self) {
        self.parked.store(false, Ordering::Release);
        self.reject_parked.store(false, Ordering::Release);
        self.parked_dropped.store(false, Ordering::Release);
        self.park_next.store(true, Ordering::Release);
    }

    /// Wait until a commit is parked at this seam.
    pub(crate) async fn wait_for_parked_commit(&self) {
        while !self.parked.load(Ordering::Acquire) {
            self.parked_ready.notified().await;
        }
    }

    /// Wait until cancellation dropped the parked commit.
    pub(crate) async fn wait_for_parked_commit_drop(&self) {
        while !self.parked_dropped.load(Ordering::Acquire) {
            self.parked_drop_ready.notified().await;
        }
    }

    /// Release the parked commit as a definite conflict and park the next one.
    ///
    /// Arming the follow-up park before the release is what makes the retry
    /// observable: the conflicted call returns, production re-derives and
    /// submits once more, and that second call stops here instead of racing the
    /// test to the real catalog. The parked second call is never released, so
    /// only the production budget can end it.
    pub(crate) fn reject_parked_commit_and_park_next(&self) {
        self.parked.store(false, Ordering::Release);
        self.parked_dropped.store(false, Ordering::Release);
        self.park_next.store(true, Ordering::Release);
        self.reject_parked.store(true, Ordering::Release);
        self.parked_release.notify_waiters();
    }

    /// Arm or disarm losing every accepted commit's response.
    ///
    /// The fault fires strictly after `inner.update_table` returned success, so
    /// the mutation is durably applied and only the caller's knowledge of it is
    /// lost. That is the one shape a pre-delegation refusal cannot produce. It
    /// stays armed rather than firing once because the pinned Iceberg
    /// transaction retries a retryable error itself; only a fault that outlives
    /// that budget delivers the uncertainty to the Forge expiry owner.
    pub(crate) fn lose_commit_responses(&self, armed: bool) {
        self.lose_response.store(armed, Ordering::Release);
    }

    /// Withhold the next `count` accepted commit responses indefinitely.
    ///
    /// [`Self::lose_commit_responses`] returns a retryable error, which the
    /// pinned Iceberg transaction answers by committing again — and the second
    /// call is refused by the real catalog because the first one landed, so the
    /// caller ends up with a *definite* conflict rather than an unknown
    /// acceptance. Withholding the answer instead leaves the call in flight
    /// until the publication budget ends it, which is the one shape that
    /// delivers a landed replacement and an unknowable outcome together.
    pub(crate) fn stall_next_commit_responses(&self, count: usize) {
        self.stall_response_budget.store(count, Ordering::Release);
    }

    /// Release the parked commit to the real catalog.
    ///
    /// `notify_one` stores a permit, so the release holds even when the parked
    /// call has not yet started waiting.
    pub(crate) fn release_parked_commit(&self) {
        self.reject_parked.store(false, Ordering::Release);
        self.parked_release.notify_one();
    }

    /// Release the parked commit as a definite conflict.
    pub(crate) fn reject_parked_commit(&self) {
        self.reject_parked.store(true, Ordering::Release);
        self.parked_release.notify_waiters();
    }
}

#[async_trait]
impl Catalog for PromotionCatalogSeam {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }

    async fn create_namespace(
        &self,
        namespace: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> iceberg::Result<Namespace> {
        self.inner.create_namespace(namespace, properties).await
    }

    async fn get_namespace(&self, namespace: &NamespaceIdent) -> iceberg::Result<Namespace> {
        self.inner.get_namespace(namespace).await
    }

    async fn namespace_exists(&self, namespace: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(namespace).await
    }

    async fn update_namespace(
        &self,
        namespace: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(namespace, properties).await
    }

    async fn drop_namespace(&self, namespace: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(namespace).await
    }

    async fn list_tables(&self, namespace: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        self.inner.list_tables(namespace).await
    }

    async fn create_table(
        &self,
        namespace: &NamespaceIdent,
        creation: TableCreation,
    ) -> iceberg::Result<Table> {
        self.inner.create_table(namespace, creation).await
    }

    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        self.loads.fetch_add(1, Ordering::AcqRel);
        let loaded = self.inner.load_table(table).await?;
        let Some(file_io) = self.file_io.get() else {
            return Ok(loaded);
        };
        let mut builder = Table::builder()
            .identifier(loaded.identifier().clone())
            .metadata(loaded.metadata_ref())
            .file_io(file_io.clone())
            .runtime(iceberg::Runtime::current());
        if let Some(location) = loaded.metadata_location() {
            builder = builder.metadata_location(location.to_owned());
        }
        builder.build()
    }

    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.drop_table(table).await
    }

    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.purge_table(table).await
    }

    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(table).await
    }

    async fn list_table_version_locations(
        &self,
        table: &TableIdent,
        table_uuid: &str,
    ) -> iceberg::Result<Vec<String>> {
        self.inner
            .list_table_version_locations(table, table_uuid)
            .await
    }

    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }

    async fn register_table(
        &self,
        table: &TableIdent,
        metadata_location: String,
    ) -> iceberg::Result<Table> {
        self.inner.register_table(table, metadata_location).await
    }

    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        if self
            .reject_budget
            .try_update(Ordering::AcqRel, Ordering::Acquire, |budget| {
                budget.checked_sub(1)
            })
            .is_ok()
        {
            self.reads_at_conflict
                .store(self.reads.load(Ordering::Acquire), Ordering::Release);
            return Err(IcebergError::new(
                IcebergErrorKind::Unexpected,
                "injected definite Forge commit conflict",
            )
            .with_retryable(false));
        }
        if self.park_next.swap(false, Ordering::AcqRel) {
            let mut ack = ParkedCommitDropAck::new(&self.parked_dropped, &self.parked_drop_ready);
            self.parked.store(true, Ordering::Release);
            self.parked_ready.notify_waiters();
            self.parked_release.notified().await;
            ack.disarm();
            if self.reject_parked.load(Ordering::Acquire) {
                self.reads_at_conflict
                    .store(self.reads.load(Ordering::Acquire), Ordering::Release);
                return Err(IcebergError::new(
                    IcebergErrorKind::Unexpected,
                    "injected definite Forge commit conflict at the parked boundary",
                )
                .with_retryable(false));
            }
        }
        if self
            .stall_response_budget
            .try_update(Ordering::AcqRel, Ordering::Acquire, |budget| {
                budget.checked_sub(1)
            })
            .is_ok()
        {
            // The call is handed to a task the caller cannot cancel, so the
            // replacement lands exactly as it would have while this call never
            // answers. Awaiting the commit here instead would let the caller's
            // publication budget cancel the commit itself, which is a different
            // fault entirely: nothing landed.
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let _ = inner.update_table(commit).await;
            });
            return std::future::pending::<iceberg::Result<Table>>().await;
        }
        let committed = self.inner.update_table(commit).await?;
        if self.lose_response.load(Ordering::Acquire) {
            drop(committed);
            return Err(IcebergError::new(
                IcebergErrorKind::Unexpected,
                "injected lost Forge commit response after catalog acceptance",
            )
            .with_retryable(true));
        }
        Ok(committed)
    }
}

/// One `vala.file_list` row projected to its promotion settlement columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRow {
    /// Durable row identity, which is also the promoted-file identity.
    pub(crate) id: uuid::Uuid,
    /// Canonical object path Scribe published.
    pub(crate) file_path: String,
    /// Whether the row has left the hot source.
    pub(crate) compacted: bool,
    /// Snapshot that represents the row, once settled.
    pub(crate) committed_snapshot_id: Option<i64>,
}

/// A real Scribe and a real Forge composed over one repository-managed database.
///
/// The fixture owns every durable dependency directly rather than borrowing a
/// booted server: `vala-bifrost-redux` is a dependency of `wyrd-server`, so a
/// tier-2 test cannot start one. What it composes is nonetheless the production
/// graph — the same catalog owner, the same Scribe, and the same Forge
/// scheduler and worker a server would build.
/// One durable `vala.forge_tasks` row as the scheduler persisted it.
#[derive(Debug)]
pub(crate) struct ForgeTaskRow {
    /// Durable identity of the task.
    pub(crate) task_id: uuid::Uuid,
    /// Persisted strategy discriminator.
    pub(crate) strategy: String,
    /// Persisted scheduling state.
    pub(crate) state: String,
    /// Snapshot the task was bound to at enqueue.
    pub(crate) base_snapshot_id: i64,
    /// Number of settled attempts the failure taxonomy has counted.
    pub(crate) attempt_count: i32,
    /// Persisted failure class, or `None` while the task carries no failure.
    pub(crate) failure_class: Option<String>,
}

/// An inventory stage that captures every fact the shared recorded store
/// stages, with its tenant, and acknowledges it at once; it never refuses a
/// reservation.
#[derive(Clone, Default)]
pub(crate) struct RecordedObjects(Arc<Mutex<Vec<(DataTenantId, ObjectFact)>>>);

impl RecordedObjects {
    /// The facts staged so far, in staging order.
    pub(crate) fn facts(&self) -> Vec<(DataTenantId, ObjectFact)> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl ObjectStage for RecordedObjects {
    fn reserve(&self, _slots: usize) -> Result<Box<dyn ObjectSlots>, OutboxFull> {
        Ok(Box::new(self.clone()))
    }
}

impl ObjectSlots for RecordedObjects {
    fn stage(&self, tenant: DataTenantId, fact: ObjectFact) -> tokio::sync::oneshot::Receiver<()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((tenant, fact));
        let (acked, receiver) = tokio::sync::oneshot::channel();
        let _ = acked.send(());
        receiver
    }
}

pub(crate) struct PromotionIntegrationFixture {
    /// Real catalog owner used for registration, cuts, and Forge commits.
    pub(crate) catalog: Arc<BifrostCatalog>,
    /// Privileged pool used for read-only durable inspection.
    pub(crate) operator_pool: OperatorPool,
    /// Tenant-scoped SQL handle Forge transitions run through.
    pub(crate) vala: vala_sql::ValaPostgres,
    /// Storage owner whose one object store Scribe, the catalog, and Forge share.
    pub(crate) storage: Arc<BifrostStorage>,
    /// Tenant that owns the table and every sealed row.
    pub(crate) tenant: DataTenantId,
    /// Physical and logical identity of the seeded table.
    pub(crate) binding: TenantTableBinding,
    /// Validated Forge limits every supervised pair is built with.
    pub(crate) config: ForgeConfig,
    /// Forge capability every supervised Forge owner is built with.
    pub(crate) forge_resources: ForgeResources,
    /// Existing spill directory every supervised Forge owner leases.
    pub(crate) forge_spill: PathBuf,
    /// Real Scribe retained so its owned WAL and workers outlive the seals,
    /// and reused by [`PromotionIntegrationFixture::seal_more`] to publish
    /// further hot objects through the same writer.
    scribe: Arc<ScribeImpl>,
    /// Database retained for the fixture lifetime and reused by scenarios that
    /// compose a second production owner — an Oracle reader authority, say —
    /// over the exact same durable state.
    pub(crate) database: wyrd_dev_fixtures::pg::PgFixture,
    /// Warehouse root retained for the fixture lifetime.
    _warehouse: tempfile::TempDir,
    /// WAL root retained for the fixture lifetime.
    _wal_root: tempfile::TempDir,
    /// Scratch root retained for the fixture lifetime.
    _scratch_root: tempfile::TempDir,
}

impl PromotionIntegrationFixture {
    /// Reads the fixture table's current cut through the production
    /// statement a query runs.
    ///
    /// # Panics
    /// Panics when the cut read fails.
    pub(crate) async fn read_cut(&self) -> TableCut {
        self.catalog
            .read_cut(self.tenant, std::slice::from_ref(&self.binding.table_ref))
            .await
            .expect("the registered table's cut reads")
            .pop()
            .expect("one table cut")
    }

    /// Backdates every recorded snapshot supersession of the fixture table by
    /// `age`, so the next expiry pass sees them as that much older.
    ///
    /// Retention is measured in `PostgreSQL` time, which a test cannot advance;
    /// moving the recorded observation is the equivalent. Runs as the fixture
    /// superuser because only Forge's tenant role holds the table.
    ///
    /// # Panics
    /// Panics when the superuser pool or the update fails.
    pub(crate) async fn age_supersessions(&self, age: Duration) {
        let pool = self
            .database
            .superuser_pool()
            .expect("fixture superuser pool");
        let millis = i64::try_from(age.as_millis()).expect("age fits in i64 milliseconds");
        sqlx::query(
            "UPDATE vala.forge_snapshot_supersessions \
                SET observed_at = observed_at - $2 * interval '1 millisecond' \
              WHERE data_tenant_id = $1",
        )
        .bind(self.tenant.as_uuid())
        .bind(millis)
        .execute(&pool)
        .await
        .expect("supersessions backdate");
    }

    /// Reads the fixture table's maintenance-authority identity.
    ///
    /// # Panics
    /// Panics when the table is unregistered or its UID is malformed.
    pub(crate) async fn table_identity(&self) -> TableAuthorityIdentity {
        let table_uid: Vec<u8> =
            sqlx::query_scalar("SELECT table_uid FROM vala.bifrost_tables WHERE data_tenant_id=$1")
                .bind(self.tenant.as_uuid())
                .fetch_one(self.operator_pool.pool())
                .await
                .expect("the fixture table is registered");
        TableAuthorityIdentity {
            tenant: self.tenant,
            table_uid: table_uid.try_into().expect("table uid is 16 bytes"),
            catalog_name: vala_bifrost_redux::catalog::BIFROST_CATALOG_NAME.to_owned(),
            namespace_name: self.binding.table_ref.namespace.as_str().to_owned(),
            table_name: self.binding.table_ref.name.clone(),
        }
    }

    /// Enqueues the fixture's owed promotion and returns its production worker
    /// with the requested existing observer gates, without starting it yet.
    ///
    /// # Panics
    /// Panics when the promotion cannot be built or enqueued, or worker
    /// construction fails.
    pub(crate) async fn plan_worker_for_test(
        &self,
        observer: ForgeWorkerCompletionObserver,
    ) -> ForgeWorker {
        let store = CountingObjectStore::new(&self.storage);
        let forge = self.build_forge_for_test(
            self.catalog.iceberg_catalog(),
            store,
            ForgeClock::system(),
            observer,
            ForgeSchedulerTrigger::default(),
        );
        let identity = ForgeTaskTableIdentity::new(
            "wyrd-redux",
            self.binding.table_ref.namespace.as_str(),
            &self.binding.table_ref.name,
        )
        .expect("fixture table identity");
        let promotion = forge
            .promotion_task_for_test(self.tenant, &identity)
            .await
            .expect("promotion task builds")
            .expect("the sealed rows are owed a promotion");
        ForgeTasks::new(self.operator_pool.clone())
            .enqueue(&promotion)
            .await
            .expect("the promotion enqueues");
        ForgeWorker::new(forge, ForgeWorkerConfig::default(), Uuid::now_v7()).expect("worker")
    }

    /// Commits real Prepared evidence, refuses its terminal settlement, and expires
    /// that owner so a production recovery claim can reconcile the same evidence.
    ///
    /// # Panics
    /// Panics when fault installation, durable preparation, or restoration fails.
    pub(crate) async fn prepare_recovery_episode(
        &self,
        forge: &Arc<Forge>,
        stop: &CancellationToken,
    ) {
        let admin = self
            .database
            .superuser_pool()
            .expect("fixture administrator");
        sqlx::query("CREATE FUNCTION vala.fail_episode_terminal() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.state='succeeded' THEN RAISE EXCEPTION 'held terminal settlement'; END IF; RETURN NEW; END $$")
        .execute(&admin).await.expect("terminal fault");
        sqlx::query("CREATE TRIGGER fail_episode_terminal BEFORE UPDATE ON vala.forge_tasks FOR EACH ROW EXECUTE FUNCTION vala.fail_episode_terminal()")
        .execute(&admin).await.expect("terminal fault boundary");
        let first = ForgeWorker::new(
            Arc::clone(forge),
            ForgeWorkerConfig::default(),
            Uuid::now_v7(),
        )
        .expect("worker");
        assert!(
            first.execute_one_for_test(stop).await.is_err(),
            "terminal SQL refusal must surface; tasks at {}: {:?}",
            Utc::now(),
            self.forge_tasks().await
        );
        let state: String = sqlx::query_scalar("SELECT state FROM vala.forge_tasks")
            .fetch_one(self.operator_pool.pool())
            .await
            .expect("prepared state");
        assert_eq!(
            state, "prepared",
            "real evidence must have committed before terminal refusal"
        );
        sqlx::query("DROP TRIGGER fail_episode_terminal ON vala.forge_tasks")
            .execute(&admin)
            .await
            .expect("restore terminal settlement");
        sqlx::query("UPDATE vala.forge_tasks SET claim_expires_at=now()-interval '1 hour'")
            .execute(&admin)
            .await
            .expect("expired owner");
    }

    /// Start Postgres, compose the production graph, and seal two hot objects.
    ///
    /// The table carries one `value` column and each object lands in its own
    /// closed day; see [`Self::start_with`].
    ///
    /// # Panics
    ///
    /// Panics when any fixture dependency cannot start, when the table cannot
    /// be registered, or when a real Scribe seal publishes fewer than the two
    /// `vala.file_list` rows a promotion group needs.
    pub(crate) async fn start(table_name: &str) -> Self {
        let schema = ingress_schema();
        Self::start_with(
            table_name,
            value_fields(),
            &[ingress_batch(&schema, 0), ingress_batch(&schema, 1)],
        )
        .await
    }

    /// Start Postgres, compose the production graph, register `user_fields`,
    /// and seal one hot object per batch.
    ///
    /// Each batch carries its own [`FIXTURE_TIME_COLUMN`], so the caller decides
    /// which closed day, and therefore which Forge plan, every object joins.
    ///
    /// # Panics
    ///
    /// Panics when any fixture dependency cannot start, when the table cannot
    /// be registered, or when a seal publishes no `vala.file_list` row.
    pub(crate) async fn start_with(
        table_name: &str,
        user_fields: Vec<Field>,
        batches: &[RecordBatch],
    ) -> Self {
        Self::start_with_dimensions(table_name, user_fields, Vec::new(), batches).await
    }

    /// [`Self::start_with`] for a table partitioned by its day and then by
    /// `dimensions`, in that spec order.
    ///
    /// # Panics
    ///
    /// Panics as [`Self::start_with`] does, or when `dimensions` do not form
    /// a valid layout over `user_fields`.
    pub(crate) async fn start_with_dimensions(
        table_name: &str,
        user_fields: Vec<Field>,
        dimensions: Vec<wyrd_spec::vala::api::PartitionFieldWire>,
        batches: &[RecordBatch],
    ) -> Self {
        Self::start_with_layout(
            FixtureLayout {
                namespace: BifrostNamespace::Bifrost,
                time: wyrd_spec::vala::api::PartitionTransformWire::Day,
                dimensions,
            },
            table_name,
            user_fields,
            batches,
        )
        .await
    }

    /// [`Self::start_with`] for a table in `layout`'s namespace, partitioned
    /// by its time transform and then by its dimensions.
    ///
    /// # Panics
    ///
    /// Panics as [`Self::start_with`] does, or when the layout is not valid
    /// over `user_fields`.
    pub(crate) async fn start_with_layout(
        layout: FixtureLayout,
        table_name: &str,
        user_fields: Vec<Field>,
        batches: &[RecordBatch],
    ) -> Self {
        ProcessTelemetry::shared();
        let database = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("Postgres fixture");
        let tenant = database.data_tenant_id();
        let warehouse = tempfile::tempdir().expect("warehouse directory");
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let scratch_root = tempfile::tempdir().expect("scratch directory");

        let storage = BifrostStorage::for_test(warehouse.path(), false);
        let catalog = Arc::new(
            BifrostCatalog::new(
                database.catalog_dsn().expose_secret(),
                Arc::clone(&storage),
                database.vala_postgres().clone(),
            )
            .await
            .expect("Bifrost catalog over the fixture warehouse"),
        );

        let roles = fixture_roles(scratch_root.path(), wal_root.path());
        let scribe_resources = roles.scribe().expect("fixture Scribe capability");
        let forge_resources = roles.forge().expect("fixture Forge capability");
        let forge_spill = scratch_root.path().join("forge-spill");
        std::fs::create_dir_all(&forge_spill).expect("fixture Forge spill root");

        let scribe = start_scribe(
            &database,
            Arc::clone(&catalog),
            Arc::clone(storage.objects()),
            wal_root.path(),
            scribe_resources,
        )
        .await;

        let binding = create_table(&catalog, tenant, table_name, user_fields, &layout).await;
        let operator_pool = database.operator_pool().clone();

        let fixture = Self {
            catalog,
            operator_pool,
            vala: database.vala_postgres().clone(),
            storage,
            tenant,
            binding,
            // No retention window: a replaced snapshot expires on the first
            // pass, as every maintenance scenario expects. The retention
            // scenarios restore the production window.
            config: ForgeConfig {
                snapshot_retention: Duration::ZERO,
                ..ForgeConfig::default()
            },
            forge_resources,
            forge_spill,
            scribe,
            database,
            _warehouse: warehouse,
            _wal_root: wal_root,
            _scratch_root: scratch_root,
        };
        fixture.seal(batches).await;
        fixture
    }

    /// The fixture's own real Scribe.
    pub(crate) fn scribe(&self) -> &ScribeImpl {
        &self.scribe
    }

    /// Starts a second real Scribe over the fixture's catalog, object store,
    /// and database, with its own node, WAL, and empty committed index, as a
    /// restarted pod meets the durable state.
    ///
    /// The returned directories hold its WAL and scratch and must outlive it.
    ///
    /// # Panics
    ///
    /// Panics under the conditions [`start_scribe`] documents.
    pub(crate) async fn start_cold_scribe(
        &self,
    ) -> (Arc<ScribeImpl>, tempfile::TempDir, tempfile::TempDir) {
        let wal_root = tempfile::tempdir().expect("WAL directory");
        let scratch_root = tempfile::tempdir().expect("scratch directory");
        let roles = fixture_roles(scratch_root.path(), wal_root.path());
        let scribe = start_scribe(
            &self.database,
            Arc::clone(&self.catalog),
            Arc::clone(self.storage.objects()),
            wal_root.path(),
            roles.scribe().expect("fixture Scribe capability"),
        )
        .await;
        (scribe, wal_root, scratch_root)
    }

    /// Commits a partition spec that keeps the current fields and adds an
    /// identity partition on `column`, advancing the table version by one,
    /// then evicts the cached definition so the next admission reads it.
    ///
    /// # Panics
    ///
    /// Panics when the table cannot be loaded, `column` is not a column, or
    /// the revision does not commit.
    pub(crate) async fn commit_identity_partition(&self, column: &str) {
        let iceberg = self.catalog.iceberg_catalog();
        let table = iceberg
            .load_table(&self.binding.table_ident())
            .await
            .expect("fixture table load");
        let metadata = table.metadata();
        let version: i64 = metadata
            .properties()
            .get(vala_bifrost_redux::catalog::TABLE_VERSION_PROPERTY)
            .expect("a Bifrost table carries its version")
            .parse()
            .expect("the version is canonical");
        let source = metadata
            .current_schema()
            .field_by_name(column)
            .expect("the partition source is a column")
            .id;
        let spec = metadata
            .default_partition_spec()
            .fields()
            .iter()
            .try_fold(
                iceberg::spec::UnboundPartitionSpec::builder(),
                |builder, field| {
                    builder.add_partition_field(
                        field.source_id,
                        field.name.clone(),
                        field.transform,
                    )
                },
            )
            .and_then(|builder| {
                builder.add_partition_field(
                    source,
                    column.to_owned(),
                    iceberg::spec::Transform::Identity,
                )
            })
            .expect("spec builds")
            .build();
        let transaction = Transaction::new(&table);
        let action = [
            iceberg::TableUpdate::AddSpec { spec },
            iceberg::TableUpdate::SetDefaultSpec { spec_id: -1 },
            iceberg::TableUpdate::SetProperties {
                updates: [(
                    vala_bifrost_redux::catalog::TABLE_VERSION_PROPERTY.to_owned(),
                    (version + 1).to_string(),
                )]
                .into(),
            },
        ]
        .into_iter()
        .fold(
            transaction.apply_updates().requirement(
                iceberg::TableRequirement::DefaultSpecIdMatch {
                    default_spec_id: metadata.default_partition_spec_id(),
                },
            ),
            iceberg::transaction::ApplyUpdatesAction::update,
        );
        ApplyTransactionAction::apply(action, transaction)
            .expect("revision applies")
            .commit(iceberg.as_ref())
            .await
            .expect("revision commits");
        self.catalog
            .evict_current_definition(&self.binding.table_ref, self.tenant);
    }

    /// Build one production Forge owner over explicit catalog and store seams.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot produce a validated Forge graph.
    pub(crate) fn build_forge_for_test(
        &self,
        catalog: Arc<dyn Catalog>,
        object_store: Arc<dyn ForgeObjectStore>,
        clock: ForgeClock,
        completion_observer: ForgeWorkerCompletionObserver,
        scheduler_trigger: ForgeSchedulerTrigger,
    ) -> Arc<Forge> {
        // An hour: the scheduler's periodic pass must never fire on its own, so
        // every planning pass a scenario observes is one it asked for.
        self.build_forge_with_interval(
            catalog,
            object_store,
            clock,
            completion_observer,
            scheduler_trigger,
            Duration::from_hours(1),
        )
    }

    /// Build one production Forge owner over an explicit maintenance interval.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot produce a validated Forge graph.
    fn build_forge_with_interval(
        &self,
        catalog: Arc<dyn Catalog>,
        object_store: Arc<dyn ForgeObjectStore>,
        clock: ForgeClock,
        completion_observer: ForgeWorkerCompletionObserver,
        scheduler_trigger: ForgeSchedulerTrigger,
        maintenance_interval: Duration,
    ) -> Arc<Forge> {
        let (_publisher, hints) =
            staging_file_channel(self.config.max_hints_per_wake).expect("fixture hint capacity");
        Arc::new(
            Forge::new(ForgeBuildConfig {
                resources: self.forge_resources.clone(),
                spill_root: self.forge_spill.clone(),
                vala: self.vala.clone(),
                operator_pool: self.operator_pool.clone(),
                catalog,
                warehouse: warehouse_uri(self.storage.backend()),
                object_store,
                hints,
                config: self.config.clone(),
                maintenance_interval,
                scheduler_owner: Uuid::now_v7(),
                clock,
                completion_observer: Some(completion_observer),
                scheduler_trigger: Some(scheduler_trigger),
                telemetry: Arc::new(ForgeTelemetry::new()),
            })
            .expect("fixture Forge"),
        )
    }

    /// Build one production Forge owner whose operator SQL runs over `operator_pool`.
    ///
    /// Everything else is the fixture's real graph: its catalog, staging
    /// store, system clock and an idle trigger. A scenario passes a narrowed
    /// pool to control when the operator database can answer.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot produce a validated Forge graph.
    pub(crate) fn build_forge_over_operator_pool_for_test(
        &self,
        operator_pool: OperatorPool,
    ) -> Arc<Forge> {
        let (_publisher, hints) =
            staging_file_channel(self.config.max_hints_per_wake).expect("fixture hint capacity");
        Arc::new(
            Forge::new(ForgeBuildConfig {
                resources: self.forge_resources.clone(),
                spill_root: self.forge_spill.clone(),
                vala: self.vala.clone(),
                operator_pool,
                catalog: self.catalog.iceberg_catalog(),
                warehouse: warehouse_uri(self.storage.backend()),
                object_store: CountingObjectStore::new(&self.storage),
                hints,
                config: self.config.clone(),
                maintenance_interval: Duration::from_hours(1),
                scheduler_owner: Uuid::now_v7(),
                clock: ForgeClock::system(),
                completion_observer: None,
                scheduler_trigger: Some(ForgeSchedulerTrigger::default()),
                telemetry: Arc::new(ForgeTelemetry::new()),
            })
            .expect("fixture Forge"),
        )
    }

    /// Reads the promotion settlement columns of the fixture table, in durable order.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn file_rows(&self) -> Vec<FileRow> {
        sqlx::query_as::<_, (uuid::Uuid, String, bool, Option<i64>)>(
            "SELECT id, file_path, compacted, committed_snapshot_id FROM vala.file_list \
             WHERE data_tenant_id = $1 AND namespace = $2 AND table_name = $3 \
             ORDER BY created_at, file_ordinal, id",
        )
        .bind(self.tenant.as_uuid())
        .bind(&self.binding.logical_namespace)
        .bind(&self.binding.table_name)
        .fetch_all(self.operator_pool.pool())
        .await
        .expect("fixture file-list inspection")
        .into_iter()
        .map(
            |(id, file_path, compacted, committed_snapshot_id)| FileRow {
                id,
                file_path,
                compacted,
                committed_snapshot_id,
            },
        )
        .collect()
    }

    /// Reads every durable promotion record of the fixture table, in durable order.
    ///
    /// The raw JSON is returned rather than the decoded record so a scenario
    /// can mutate one field of the persisted evidence exactly as a corrupted or
    /// tampered row would carry it.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn promotion_records(&self) -> Vec<(uuid::Uuid, serde_json::Value)> {
        sqlx::query_as::<_, (uuid::Uuid, serde_json::Value)>(
            "SELECT id, promotion_record FROM vala.file_list \
             WHERE data_tenant_id = $1 AND namespace = $2 AND table_name = $3 \
             ORDER BY created_at, file_ordinal, id",
        )
        .bind(self.tenant.as_uuid())
        .bind(&self.binding.logical_namespace)
        .bind(&self.binding.table_name)
        .fetch_all(self.operator_pool.pool())
        .await
        .expect("fixture promotion-record inspection")
    }

    /// Replaces one row's durable promotion record.
    ///
    /// Writing the evidence directly is the only way to separate what Forge
    /// proves about the object from what Scribe happened to record: the object
    /// itself stays untouched, so any refusal comes from re-deriving the
    /// object's own footer rather than from re-reading the same row twice.
    ///
    /// # Panics
    ///
    /// Panics when the update fails or does not name exactly one row.
    pub(crate) async fn set_promotion_record(&self, id: uuid::Uuid, record: &serde_json::Value) {
        let updated = sqlx::query("UPDATE vala.file_list SET promotion_record = $2 WHERE id = $1")
            .bind(id)
            .bind(record)
            .execute(self.operator_pool.pool())
            .await
            .expect("fixture promotion-record update")
            .rows_affected();
        assert_eq!(updated, 1, "one promotion record is replaced at a time");
    }

    /// Seals `count` more hot objects through the same real Scribe.
    ///
    /// Existing rows are already aged into promotion eligibility, so a second
    /// seal is the only way to put a table into the one state the scheduler
    /// ordering rule is about: live promoted data the rewrite route wants and
    /// unpublished hot data the promotion route owes, at the same time.
    ///
    /// # Panics
    ///
    /// Panics when a seal publishes no new `vala.file_list` row.
    pub(crate) async fn seal_more(&self, count: usize) {
        let first = i64::try_from(self.file_rows().await.len())
            .expect("fixture row counts stay representable");
        let count = i64::try_from(count).expect("fixture seal counts stay representable");
        let schema = ingress_schema();
        let batches: Vec<RecordBatch> = (first..first + count)
            .map(|file_number| ingress_batch(&schema, file_number))
            .collect();
        self.seal(&batches).await;
    }

    /// Seals one hot object per batch into the fixture table and ages them.
    ///
    /// Each batch is appended and sealed through the real Scribe on its own,
    /// so every batch becomes exactly one `vala.file_list` row. The new rows
    /// are then backdated past Forge's settle floor so the next pass sees them.
    ///
    /// # Panics
    ///
    /// Panics when a seal publishes no new `vala.file_list` row.
    pub(crate) async fn seal(&self, batches: &[RecordBatch]) {
        let before = self.file_rows().await.len();
        let seeded_at: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(self.operator_pool.pool())
            .await
            .expect("fixture seed marker");
        for batch in batches {
            append_and_seal(
                &self.scribe,
                &self.catalog,
                self.tenant,
                &self.binding,
                batch,
            )
            .await;
        }
        age_files(&self.operator_pool, self.tenant, &self.binding, seeded_at).await;
        assert_eq!(
            self.file_rows().await.len(),
            before + batches.len(),
            "a real Scribe seal publishes one row per batch"
        );
    }

    /// Seals `count` hot objects of `rows` rows each into one closed day.
    ///
    /// [`Self::seal_more`] puts every object in its own day, which is right for
    /// multi-plan scenarios but never gives a partition two small files. This
    /// seals into the single day `days_before` the fixture day, so the objects
    /// share a partition and the small-files planner can group them. Values
    /// are a fixed pseudo-random sequence: they do not compress, so an
    /// object's size grows with its row count and a scenario can size its
    /// table target from the sealed objects. `first_value` keeps sequences
    /// from different calls disjoint.
    ///
    /// # Panics
    ///
    /// Panics when a seal publishes no new `vala.file_list` row.
    pub(crate) async fn seal_partition_files(
        &self,
        days_before: i64,
        rows: usize,
        count: usize,
        first_value: u64,
    ) {
        let before = self.file_rows().await.len();
        let seeded_at: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(self.operator_pool.pool())
            .await
            .expect("fixture seed marker");
        let schema = ingress_schema();
        let noon = (fixture_day() - chrono::Duration::days(days_before))
            .and_hms_opt(12, 0, 0)
            .expect("fixture timestamp")
            .and_utc()
            .timestamp_micros();
        let rows_u64 = u64::try_from(rows).expect("fixture row counts fit u64");
        for file in 0..u64::try_from(count).expect("fixture seal counts fit u64") {
            let start = first_value + file * rows_u64;
            let values: Vec<i64> = (start..start + rows_u64)
                .map(|index| {
                    // SplitMix64: a bijective scramble, so values stay distinct.
                    let mut mixed = index.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    i64::from_ne_bytes((mixed ^ (mixed >> 31)).to_ne_bytes())
                })
                .collect();
            let times: Vec<i64> = (0..rows)
                .map(|row| noon + i64::try_from(row).expect("fixture row offsets fit i64"))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(values)),
                    Arc::new(TimestampMicrosecondArray::from(times).with_timezone("UTC")),
                ],
            )
            .expect("fixture partition batch");
            append_and_seal(
                &self.scribe,
                &self.catalog,
                self.tenant,
                &self.binding,
                &batch,
            )
            .await;
        }
        age_files(&self.operator_pool, self.tenant, &self.binding, seeded_at).await;
        assert_eq!(
            self.file_rows().await.len(),
            before + count,
            "a real Scribe seal publishes one row per batch"
        );
    }

    /// Seeds one more active tenant and returns its isolation key.
    ///
    /// The Forge claim, admission, and settlement paths are all tenant
    /// qualified, so a scenario that has to prove one tenant's work does not
    /// stop another's needs a second real tenant row rather than a second table
    /// under the same one.
    ///
    /// # Panics
    /// Panics when the tenant row cannot be seeded.
    pub(crate) async fn seed_tenant(&self, slug: &str) -> DataTenantId {
        self.database
            .seed_additional_tenant(slug)
            .await
            .expect("fixture additional tenant")
    }

    /// Registers a table under `tenant` and seals real inputs into it.
    ///
    /// Identical to [`Self::register_and_seal_table`] except that every durable
    /// write is bound to the supplied tenant, which is what lets one fixture
    /// hold two tenants' compaction debt at once.
    ///
    /// # Panics
    /// Panics when registration, sealing, or eligibility aging fails.
    pub(crate) async fn register_and_seal_table_for(
        &self,
        tenant: DataTenantId,
        name: &str,
        count: usize,
    ) {
        let binding = create_table(
            &self.catalog,
            tenant,
            name,
            value_fields(),
            &FixtureLayout::default(),
        )
        .await;
        let seeded_at = Utc::now();
        let schema = ingress_schema();
        for number in 0..count {
            append_and_seal(
                &self.scribe,
                &self.catalog,
                tenant,
                &binding,
                &ingress_batch(
                    &schema,
                    i64::try_from(number).expect("bounded fixture count"),
                ),
            )
            .await;
        }
        age_files(&self.operator_pool, tenant, &binding, seeded_at).await;
    }

    /// Registers a table in `layout` under `tenant` and seals one hot object
    /// per batch into it, returning its binding.
    ///
    /// # Panics
    /// Panics when registration, sealing, or eligibility aging fails.
    pub(crate) async fn register_and_seal_layout_for(
        &self,
        tenant: DataTenantId,
        layout: &FixtureLayout,
        name: &str,
        batches: &[RecordBatch],
    ) -> TenantTableBinding {
        let binding = create_table(&self.catalog, tenant, name, value_fields(), layout).await;
        let seeded_at = Utc::now();
        for batch in batches {
            append_and_seal(&self.scribe, &self.catalog, tenant, &binding, batch).await;
        }
        age_files(&self.operator_pool, tenant, &binding, seeded_at).await;
        binding
    }

    /// Registers a sibling and seals real inputs through this fixture's Scribe.
    ///
    /// # Panics
    /// Panics when registration, sealing, or eligibility aging fails.
    pub(crate) async fn register_and_seal_table(&self, name: &str, count: usize) {
        let binding = create_table(
            &self.catalog,
            self.tenant,
            name,
            value_fields(),
            &FixtureLayout::default(),
        )
        .await;
        let seeded_at = Utc::now();
        let schema = ingress_schema();
        for number in 0..count {
            append_and_seal(
                &self.scribe,
                &self.catalog,
                self.tenant,
                &binding,
                &ingress_batch(
                    &schema,
                    i64::try_from(number).expect("bounded fixture count"),
                ),
            )
            .await;
        }
        age_files(&self.operator_pool, self.tenant, &binding, seeded_at).await;
    }

    /// Provisions one flat built-in table and seals generated rows into it.
    ///
    /// The table is created through the production lazy-provisioning owner, so
    /// its schema, layout, and format are exactly what a tenant's first write
    /// would get, and provisioning again is a no-op. Each sealed object carries
    /// `rows_per_file` rows generated from the built-in's own authored fields
    /// and lands in its own closed day, `first_file` onwards counted back from
    /// the fixture day, so every object is one Forge plan and repeated calls
    /// stay disjoint. The table is declared compaction-enabled as the fixture
    /// table is.
    ///
    /// # Panics
    ///
    /// Panics when the built-in is unknown, when an authored field is not a
    /// type the fixture generator supports, or when
    /// provisioning, sealing, or eligibility aging fails.
    pub(crate) async fn seal_builtin_table(
        &self,
        namespace: BifrostNamespace,
        name: &str,
        first_file: usize,
        files: usize,
        rows_per_file: usize,
    ) -> TenantTableBinding {
        let segment = namespace
            .as_str()
            .strip_prefix("bifrost.")
            .expect("built-in namespaces are vala-qualified");
        let definition = vala_bifrost_redux::tables::builtin_table(segment, name)
            .expect("the built-in definition resolves");
        self.catalog
            .ensure_builtin(
                self.tenant,
                definition,
                wyrd_spec::auth::Attribution::unresolved(),
            )
            .await
            .expect("the built-in provisions");
        let binding = TenantTableBinding::resolve((self.tenant, TableRef::new(namespace, name)))
            .expect("built-in table binding");
        enable_compaction(&self.catalog, &binding).await;
        let seeded_at: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(self.operator_pool.pool())
            .await
            .expect("fixture seed marker");
        let fields = (definition.arrow_fields)();
        let first = i64::try_from(first_file).expect("bounded fixture count");
        let count = i64::try_from(files).expect("bounded fixture count");
        for file_number in first..first + count {
            let batch = flat_builtin_batch(&fields, file_number, rows_per_file);
            append_and_seal(&self.scribe, &self.catalog, self.tenant, &binding, &batch).await;
        }
        age_files(&self.operator_pool, self.tenant, &binding, seeded_at).await;
        binding
    }

    /// Reads every durable Forge task of this fixture's table, in durable order.
    ///
    /// The rows are returned untyped so a scenario asserts on the exact durable
    /// values the scheduler wrote — strategy, state, bound base snapshot, and
    /// bound plan — rather than on a decoded shape that could normalize a
    /// mistake away.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn forge_tasks(&self) -> Vec<ForgeTaskRow> {
        sqlx::query_as::<_, (uuid::Uuid, String, String, i64, i32, Option<String>)>(
            "SELECT task_id, strategy, state, base_snapshot_id, \
                    attempt_count, failure_class \
             FROM vala.forge_tasks \
             WHERE data_tenant_id = $1 AND namespace_name = $2 AND table_name = $3 \
             ORDER BY created_at, task_id",
        )
        .bind(self.tenant.as_uuid())
        .bind(&self.binding.logical_namespace)
        .bind(&self.binding.table_name)
        .fetch_all(self.operator_pool.pool())
        .await
        .expect("fixture Forge task inspection")
        .into_iter()
        .map(
            |(task_id, strategy, state, base_snapshot_id, attempt_count, failure_class)| {
                ForgeTaskRow {
                    task_id,
                    strategy,
                    state,
                    base_snapshot_id,
                    attempt_count,
                    failure_class,
                }
            },
        )
        .collect()
    }

    /// Reads the durable Iceberg-rewrite operation phases for this tenant.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn rewrite_phases(&self) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT phase FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND family = 'iceberg_rewrite' \
             ORDER BY prepared_at, operation_id",
        )
        .bind(self.tenant.as_uuid())
        .fetch_all(self.operator_pool.pool())
        .await
        .expect("fixture operation-state inspection")
    }

    /// Returns each rewrite operation this tenant holds, oldest first.
    ///
    /// The identity is what [`Self::rewrite_phases`] cannot show: an attempt
    /// publishes each of its plans under its own operation, so a scenario that
    /// asks whether the plans settled independently has to compare the ids, not
    /// just count the phases.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn rewrite_operations(&self) -> Vec<(uuid::Uuid, String)> {
        self.rewrite_operations_of(self.tenant).await
    }

    /// Returns each rewrite operation `tenant` holds, oldest first.
    ///
    /// Operation state is tenant-partitioned, so a cross-tenant scenario cannot
    /// read the second tenant's plans through [`Self::rewrite_operations`],
    /// which is bound to the fixture's own tenant. This is the same read
    /// against the tenant the caller names.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn rewrite_operations_of(
        &self,
        tenant: DataTenantId,
    ) -> Vec<(uuid::Uuid, String)> {
        sqlx::query_as::<_, (uuid::Uuid, String)>(
            "SELECT operation_id, phase FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND family = 'iceberg_rewrite' \
             ORDER BY prepared_at, operation_id",
        )
        .bind(tenant.as_uuid())
        .fetch_all(self.operator_pool.pool())
        .await
        .expect("fixture operation-state inspection")
    }

    /// Ages every live claim deadline past due for this fixture's tenant.
    ///
    /// A worker that dies mid-attempt leaves its claim held until the deadline
    /// lapses, and that lapse is wall-clock time no test can wait for. Moving
    /// the stored deadline into the past is the same kind of aging the file
    /// helpers do: it makes time pass, and leaves the production reclaim
    /// transaction to decide what that means.
    ///
    /// # Panics
    ///
    /// Panics when the update fails.
    pub(crate) async fn expire_claims(&self) {
        self.expire_claims_of(self.tenant).await;
    }

    /// Ages another tenant's live claims out the same way.
    ///
    /// A scenario that owns more than one tenant has to return the claims a
    /// stopped generation still holds for *both* of them before the next phase
    /// starts, because one active task per table is a production bound and a
    /// stranded claim of either tenant keeps its table unclaimable.
    ///
    /// # Panics
    ///
    /// Panics when the update fails.
    pub(crate) async fn expire_claims_of(&self, tenant: DataTenantId) {
        sqlx::query(
            "UPDATE vala.forge_tasks SET claim_expires_at = statement_timestamp() - interval '1 minute' \
             WHERE data_tenant_id = $1 AND state IN ('claimed', 'running')",
        )
        .bind(tenant.as_uuid())
        .execute(self.operator_pool.pool())
        .await
        .expect("fixture claim aging");
    }

    /// Lapses the claim of the fixture table's one active Forge task.
    ///
    /// The active task's claim is the table's only exclusive authority, and
    /// every renewal and fenced commit requires it unexpired, so aging it here
    /// is exactly what a lost fence looks like to production code: the next
    /// renewal matches no row and reports the fence as lost. The task's state,
    /// attempt, and owner are untouched.
    ///
    /// # Panics
    ///
    /// Panics when the update fails or the table has no single active task.
    pub(crate) async fn lapse_table_claim(&self) {
        let lapsed = sqlx::query(
            "UPDATE vala.forge_tasks \
             SET claim_expires_at = statement_timestamp() - interval '1 minute' \
             WHERE data_tenant_id = $1 AND namespace_name = $2 AND table_name = $3 \
             AND state IN ('claimed', 'running', 'prepared')",
        )
        .bind(self.tenant.as_uuid())
        .bind(self.binding.table_ref.namespace.as_str())
        .bind(&self.binding.table_ref.name)
        .execute(self.operator_pool.pool())
        .await
        .expect("fixture claim lapse");
        assert_eq!(
            lapsed.rows_affected(),
            1,
            "the publication under test holds exactly one table claim"
        );
    }

    /// Retires the retry backoff the production reclaim path just imposed.
    ///
    /// Reclaim deliberately holds a reclaimed task back for tens of seconds so
    /// a failing task cannot spin. That interval is wall-clock time, so a
    /// scenario proving what the *takeover* does has to age past it rather than
    /// sleep through it.
    ///
    /// # Panics
    ///
    /// Panics when the update fails.
    pub(crate) async fn clear_task_backoff(&self) {
        sqlx::query(
            "UPDATE vala.forge_tasks SET ready_at = statement_timestamp(), \
             next_eligible_at = statement_timestamp() WHERE data_tenant_id = $1",
        )
        .bind(self.tenant.as_uuid())
        .execute(self.operator_pool.pool())
        .await
        .expect("fixture backoff aging");
    }

    /// Moves one exact task to `offset_secs` from now.
    ///
    /// Offering by tenant also releases every unrelated row that tenant owns,
    /// and a scenario that measures one turn's claims cannot afford the tables
    /// an earlier phase left behind competing for them. Naming the task is what
    /// keeps the work under test the work the scenario chose.
    ///
    /// # Panics
    ///
    /// Panics when the update fails or names no task.
    pub(crate) async fn offer_task(&self, task_id: Uuid, offset_secs: i64) {
        let offered = sqlx::query(
            "UPDATE vala.forge_tasks \
             SET next_eligible_at = statement_timestamp() + ($2::text || ' seconds')::interval \
             WHERE task_id = $1",
        )
        .bind(task_id)
        .bind(offset_secs.to_string())
        .execute(self.operator_pool.pool())
        .await
        .expect("fixture task offer");
        assert_eq!(offered.rows_affected(), 1, "the named task exists to offer");
    }

    /// Re-offers the newest settled small-files task as fresh claimable work.
    ///
    /// A task is bound to the snapshot it was planned against, so a table that
    /// another writer compacts between planning and execution hands the worker
    /// a task whose work no longer exists. That is the only way an attempt
    /// reaches the planner and is told to do nothing, and it is not reachable
    /// by scheduling alone: the scheduler stops planning as soon as the table
    /// is compact. Re-offering an already-settled task reproduces exactly that
    /// state — a claimable task over a table with nothing left to select.
    ///
    /// # Panics
    ///
    /// Panics when the update fails or no small-files task exists to re-offer.
    pub(crate) async fn reoffer_settled_small_files_task(&self) {
        let requeued = sqlx::query(
            "UPDATE vala.forge_tasks SET state = 'ready', attempt_id = NULL, \
                    claimed_by = NULL, claim_expires_at = NULL, \
                    watermark_snapshot_id = NULL, watermark_timestamp_ms = NULL, \
                    evidence = NULL, attempt_count = 0, failure_class = NULL, \
                    ready_at = statement_timestamp(), \
                    next_eligible_at = statement_timestamp() \
              WHERE task_id = ( \
                    SELECT task_id FROM vala.forge_tasks \
                     WHERE data_tenant_id = $1 AND namespace_name = $2 \
                       AND table_name = $3 AND strategy = 'small_files' \
                     ORDER BY created_at DESC, task_id DESC LIMIT 1)",
        )
        .bind(self.tenant.as_uuid())
        .bind(&self.binding.logical_namespace)
        .bind(&self.binding.table_name)
        .execute(self.operator_pool.pool())
        .await
        .expect("fixture task re-offer");
        assert_eq!(
            requeued.rows_affected(),
            1,
            "the fixture has one small-files task to re-offer"
        );
    }

    /// Reads the durable promotion operation phases for this fixture's tenant.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn promotion_phases(&self) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT phase FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND family = 'scribe_promotion' \
             ORDER BY prepared_at, operation_id",
        )
        .bind(self.tenant.as_uuid())
        .fetch_all(self.operator_pool.pool())
        .await
        .expect("fixture operation-state inspection")
    }

    /// Counts live Forge claims still held over the fixture table.
    ///
    /// A claim is live while its task is active and its deadline has not
    /// passed; the terminal transition clears it, so zero proves the table is
    /// released.
    ///
    /// # Panics
    ///
    /// Panics when the read-only diagnostic query fails.
    pub(crate) async fn live_claims(&self) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM vala.forge_tasks \
             WHERE data_tenant_id = $1 AND namespace_name = $2 AND table_name = $3 \
             AND state IN ('claimed', 'running', 'prepared') \
             AND claim_expires_at > statement_timestamp()",
        )
        .bind(self.tenant.as_uuid())
        .bind(self.binding.table_ref.namespace.as_str())
        .bind(&self.binding.table_ref.name)
        .fetch_one(self.operator_pool.pool())
        .await
        .expect("fixture claim inspection")
    }

    /// Collects the live data-file paths of the table's current snapshot.
    ///
    /// The table-relative suffix is rewritten onto the tenant object prefix,
    /// exactly as the catalog's own pinning rule does, so a path here compares
    /// directly with a `vala.file_list` path.
    ///
    /// # Panics
    ///
    /// Panics when the table, its manifest list, or a manifest cannot be read.
    pub(crate) async fn live_data_paths(&self) -> BTreeSet<String> {
        let catalog = self.catalog.iceberg_catalog();
        let table = catalog
            .load_table(&self.binding.table_ident())
            .await
            .expect("fixture table load");
        let mut paths = BTreeSet::new();
        let Some(snapshot) = table.metadata().current_snapshot() else {
            return paths;
        };
        let manifests = table
            .manifest_list_reader(snapshot)
            .load()
            .await
            .expect("fixture manifest list");
        for manifest_file in manifests.entries() {
            let manifest = manifest_file
                .load_manifest(table.file_io())
                .await
                .expect("fixture manifest");
            for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
                let path = entry.data_file().file_path().to_owned();
                let canonical = path
                    .strip_prefix(table.metadata().location())
                    .and_then(|suffix| suffix.strip_prefix('/'))
                    .map(|suffix| format!("{}/{suffix}", self.binding.object_prefix))
                    .unwrap_or(path);
                paths.insert(canonical);
            }
        }
        paths
    }

    /// Reads one object's bytes from the fixture's object store.
    ///
    /// # Panics
    ///
    /// Panics when the object cannot be read.
    pub(crate) async fn read_object(&self, key: &str) -> Bytes {
        self.storage
            .objects()
            .get(&ObjectPath::from(key))
            .await
            .expect("fixture object read")
            .bytes()
            .await
            .expect("fixture object bytes")
    }

    /// Writes one object directly into the fixture's object store.
    ///
    /// # Panics
    ///
    /// Panics when the write fails.
    pub(crate) async fn write_object(&self, key: &str, bytes: impl Into<Bytes>) {
        self.storage
            .objects()
            .put(&ObjectPath::from(key), bytes.into().into())
            .await
            .expect("fixture object write");
    }

    /// Deletes one object from the fixture's object store.
    ///
    /// # Panics
    ///
    /// Panics when the delete fails.
    pub(crate) async fn delete_object(&self, key: &str) {
        self.storage
            .objects()
            .delete(&ObjectPath::from(key))
            .await
            .expect("fixture object delete");
    }

    /// Binds the fixture store's object recorder to a fresh
    /// [`RecordedObjects`], so every confirmed effect from now on is
    /// captured as production composition stages it.
    pub(crate) fn record_objects(&self) -> RecordedObjects {
        let recorded = RecordedObjects::default();
        self.storage.recorder().bind(Arc::new(recorded.clone()));
        recorded
    }

    /// Reports whether one object exists in the fixture's object store.
    ///
    /// # Panics
    ///
    /// Panics when the store fails for a reason other than absence.
    pub(crate) async fn object_exists(&self, key: &str) -> bool {
        match self.storage.objects().head(&ObjectPath::from(key)).await {
            Ok(_) => true,
            Err(object_store::Error::NotFound { .. }) => false,
            Err(error) => panic!("fixture object stat failed: {error}"),
        }
    }

    /// Snapshots every object under the table prefix with its exact content hash.
    ///
    /// Comparing the map across a promotion is the direct proof that no data
    /// object was created, rewritten, or deleted: any PUT changes either the
    /// key set or one object's digest.
    ///
    /// # Panics
    ///
    /// Panics when the object store cannot be listed or read.
    pub(crate) async fn object_digests(&self) -> BTreeMap<String, String> {
        let objects = self.storage.objects();
        let prefix = ObjectPath::from(self.binding.object_prefix.as_str());
        let entries = objects
            .list(Some(&prefix))
            .try_collect::<Vec<_>>()
            .await
            .expect("fixture object listing");
        let mut digests = BTreeMap::new();
        for entry in entries {
            let bytes = objects
                .get(&entry.location)
                .await
                .expect("fixture object read")
                .bytes()
                .await
                .expect("fixture object bytes");
            digests.insert(entry.location.to_string(), {
                hex::encode(Sha256::digest(&bytes))
            });
        }
        digests
    }
}

/// Production scheduler and worker supervisors retained for one tier-2 test.
///
/// Deliberately the same lifecycle a server role supervisor runs: the loops are
/// the production ones, and the only additions are the passive trigger and
/// observer the production owner already accepts, so one pass and one attempt
/// are observable without polling or sleeping.
pub(crate) struct SupervisedPromotion {
    /// Passive wake-up for deterministic production scheduler passes.
    scheduler_trigger: ForgeSchedulerTrigger,
    /// Passive observation of returned and successful worker attempts.
    worker_observer: ForgeWorkerCompletionObserver,
    /// Cancellation boundary for the production scheduler loop.
    scheduler_stop: CancellationToken,
    /// Cancellation boundary observed by active worker execution.
    worker_stop: CancellationToken,
    /// Running production scheduler supervisor.
    scheduler_task: JoinHandle<Result<(), ForgeError>>,
    /// Running production worker supervisor.
    worker_task: Option<JoinHandle<Result<(), ForgeError>>>,
    /// Whether a replacement worker is armed but not yet spawned.
    worker_armed: bool,
    /// Forge graph kept alive for the supervised lifetime.
    ///
    /// Retaining it is what lets a scenario stop and restart the worker over
    /// one scheduler generation: the singleton planning fence is TTL-bound and
    /// is never released on shutdown, so a second supervisor in one test would
    /// stand by and plan nothing.
    forge: Arc<Forge>,
    /// Worker bounds every generation of this supervisor's worker is built with.
    worker_config: ForgeWorkerConfig,
    /// Readiness bit every generation of this supervisor's worker publishes.
    ///
    /// The production loop retracts readiness while it holds work it cannot
    /// settle yet, so a scenario about retained ambiguity has to observe the
    /// same handle a server's `/readyz` would rather than a detached one.
    readiness: ForgeRoleReadiness,
}

impl SupervisedPromotion {
    /// Start one production scheduler and worker over explicit seams.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot construct a validated worker graph.
    pub(crate) fn start(
        fixture: &PromotionIntegrationFixture,
        catalog: Arc<dyn Catalog>,
        object_store: Arc<dyn ForgeObjectStore>,
        clock: ForgeClock,
    ) -> Self {
        Self::start_with_worker_bounds(
            fixture,
            catalog,
            object_store,
            clock,
            ForgeWorkerConfig::default(),
        )
    }

    /// Start one supervisor whose worker runs a single compaction plan at a time.
    ///
    /// A scenario that injects a fault by commit *count* — a refusal budget, a
    /// lost response, a parked call — needs to know which plan received it, and
    /// concurrent siblings make that unknowable. The scenarios that prove
    /// reduction, publication, and recovery semantics therefore bound running
    /// parallelism to one, and concurrency has its own scenario.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot construct a validated worker graph.
    pub(crate) fn start_serial(
        fixture: &PromotionIntegrationFixture,
        catalog: Arc<dyn Catalog>,
        object_store: Arc<dyn ForgeObjectStore>,
        clock: ForgeClock,
    ) -> Self {
        Self::start_with_worker_bounds(
            fixture,
            catalog,
            object_store,
            clock,
            ForgeWorkerConfig {
                max_task_parallelism: 1,
                ..ForgeWorkerConfig::default()
            },
        )
    }

    /// Start one production scheduler and worker under explicit worker bounds.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot construct a validated worker graph.
    pub(crate) fn start_with_worker_bounds(
        fixture: &PromotionIntegrationFixture,
        catalog: Arc<dyn Catalog>,
        object_store: Arc<dyn ForgeObjectStore>,
        clock: ForgeClock,
        worker_config: ForgeWorkerConfig,
    ) -> Self {
        let scheduler_trigger = ForgeSchedulerTrigger::with_owner_for_test(uuid::Uuid::now_v7());
        let worker_observer = ForgeWorkerCompletionObserver::new();
        let forge = fixture.build_forge_for_test(
            catalog,
            object_store,
            clock,
            worker_observer.clone(),
            scheduler_trigger.clone(),
        );
        // Every worker generation shares the scheduler's Forge, as one server
        // process does, so its compaction pulls reach the leader term that
        // Forge holds in-process.
        let worker = ForgeWorker::new(Arc::clone(&forge), worker_config, uuid::Uuid::now_v7())
            .expect("fixture Forge worker");
        let scheduler_stop = CancellationToken::new();
        let worker_stop = CancellationToken::new();
        let readiness = ForgeRoleReadiness::detached();
        let scheduler_task = tokio::spawn({
            let forge = Arc::clone(&forge);
            let stop = scheduler_stop.clone();
            async move { forge.run(stop, ForgeRoleReadiness::detached()).await }
        });
        let worker_task = tokio::spawn({
            let stop = worker_stop.clone();
            let readiness = readiness.clone();
            async move { worker.run(stop, readiness).await }
        });
        Self {
            scheduler_trigger,
            worker_observer,
            scheduler_stop,
            worker_stop,
            scheduler_task,
            worker_task: Some(worker_task),
            worker_armed: false,
            forge,
            worker_config,
            readiness,
        }
    }

    /// Reads the readiness bit this supervisor's worker generations publish.
    ///
    /// This is the same handle a server's `/readyz` projects, so a scenario
    /// about a worker that must not advertise itself observes the production
    /// signal rather than inferring readiness from what was claimed.
    pub(crate) fn is_ready(&self) -> bool {
        self.readiness.is_ready()
    }

    /// Borrows the retained Forge graph so a scenario can drive one production
    /// owner directly instead of through a claimed worker attempt.
    pub(crate) fn forge(&self) -> Arc<Forge> {
        Arc::clone(&self.forge)
    }

    /// Shares the production completion observer this supervisor registered.
    ///
    /// The same observer instance reaches every worker built from
    /// [`Self::forge`], so a scenario can arm one of its passive barriers on a
    /// directly constructed worker and still be holding the production seam.
    pub(crate) fn observer(&self) -> &ForgeWorkerCompletionObserver {
        &self.worker_observer
    }

    /// Runs the production reclaim transaction once, outside the worker loop.
    ///
    /// The supervised loop reclaims and then claims in one iteration, so a
    /// scenario that must observe the reclaim *before* the next claim cannot
    /// get there through a tick. This calls the same reclaim the loop calls,
    /// on a worker built from the same retained graph.
    ///
    /// # Panics
    ///
    /// Panics when the worker cannot be built or the reclaim fails.
    pub(crate) async fn reclaim_expired_claims(&self) {
        let worker = ForgeWorker::new(
            Arc::clone(&self.forge),
            self.worker_config,
            uuid::Uuid::now_v7(),
        )
        .expect("fixture Forge worker");
        worker
            .reclaim_expired_attempts_for_test(16)
            .await
            .expect("fixture reclaim pass");
    }

    /// Arm a replacement worker over the same scheduler generation.
    ///
    /// Every `run_one_*` helper stops the worker so the caller's assertions
    /// cannot race a retry. A scenario that needs a second attempt therefore
    /// restarts the worker rather than building a second supervisor, which
    /// would stand by behind the first one's unexpired planning fence.
    ///
    /// The replacement's cancellation token is installed here, so a caller may
    /// capture it before the attempt starts. The worker itself is spawned by
    /// the next `run_one_*` call,
    /// after that call has armed its returned-attempt barrier. Spawning here
    /// instead would let the worker claim an already-ready task and return an
    /// unheld attempt before the barrier existed, which is exactly the retry
    /// the helpers exist to exclude.
    ///
    /// # Panics
    ///
    /// Panics when a worker is already running or armed.
    pub(crate) fn restart_worker(&mut self) {
        assert!(
            self.worker_task.is_none() && !self.worker_armed,
            "a supervisor runs one worker at a time"
        );
        self.worker_stop = CancellationToken::new();
        self.worker_armed = true;
    }

    /// Spawn the armed replacement worker, if the caller armed one.
    ///
    /// # Panics
    ///
    /// Panics when the validated worker graph cannot be constructed.
    fn start_armed_worker(&mut self) {
        if !self.worker_armed {
            return;
        }
        let worker = ForgeWorker::new(
            Arc::clone(&self.forge),
            self.worker_config,
            uuid::Uuid::now_v7(),
        )
        .expect("fixture Forge worker");
        let stop = self.worker_stop.clone();
        let readiness = self.readiness.clone();
        self.worker_task = Some(tokio::spawn(
            async move { worker.run(stop, readiness).await },
        ));
        self.worker_armed = false;
    }

    /// Spawn the armed worker and leave it running under the caller's control.
    ///
    /// Every `run_one_*` helper stops the worker at its first returned attempt,
    /// which is exactly what a scenario about *concurrent* attempts must not
    /// do. This starts the same production worker and hands the scenario the
    /// job of deciding when it has seen enough, so two claims can be in flight
    /// at once against one worker's admission budgets.
    ///
    /// # Panics
    ///
    /// Panics when the validated worker graph cannot be constructed.
    pub(crate) fn start_worker(&mut self) {
        self.start_armed_worker();
    }

    /// Request and await one production planning pass without running work.
    ///
    /// # Panics
    ///
    /// Panics when the scheduler misses its deterministic bound.
    pub(crate) async fn schedule_only(&self) {
        self.schedule_once().await;
    }

    /// Request and await one pass from the running production scheduler.
    ///
    /// # Panics
    ///
    /// Panics when the scheduler misses its deterministic bound.
    async fn schedule_once(&self) {
        let expected = self.request_pass();
        self.await_pass(expected).await;
    }

    /// Request and await one leader maintenance pass.
    ///
    /// The pass runs on the production timer loop: manifest rewrite, snapshot
    /// expiry and cleanup for the held term's maintenance members.
    ///
    /// # Panics
    ///
    /// Panics when the pass misses its deterministic bound.
    pub(crate) async fn maintain_only(&self) {
        let expected = self.scheduler_trigger.completed_passes().saturating_add(1);
        self.scheduler_trigger.request_maintenance();
        self.await_pass(expected).await;
    }

    /// Requests one production pass without awaiting it.
    ///
    /// Returns the completed-pass count that marks the requested pass done,
    /// for a scenario that must act while the pass is still running.
    pub(crate) fn request_pass(&self) -> usize {
        let expected = self.scheduler_trigger.completed_passes().saturating_add(1);
        self.scheduler_trigger.request_pass();
        expected
    }

    /// Awaits the pass whose completion count [`Self::request_pass`] returned.
    ///
    /// # Panics
    ///
    /// Panics when the scheduler misses its deterministic bound.
    pub(crate) async fn await_pass(&self, expected: usize) {
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.scheduler_trigger.wait_for_passes_at_least(expected),
        )
        .await
        .expect("production Forge scheduler pass bound");
    }

    /// Schedule one pass and await exactly one successful worker attempt.
    ///
    /// The attempt is held while the worker is stopped so no retry can race
    /// the caller's assertions.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt failed.
    pub(crate) async fn run_one_success(&mut self) {
        let expected = self.worker_observer.completed().saturating_add(1);
        let expected_errors = self.worker_observer.returned_errors().len();
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        let pass = self.request_pass();
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .expect("production Forge worker attempt bound");
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            expected_errors,
            "the attempt was expected to succeed: {:?}",
            self.worker_observer.returned_errors()
        );
        self.stop_worker().await;
        self.await_pass(pass).await;
        assert_eq!(self.worker_observer.completed(), expected);
    }

    /// Await exactly one successful worker attempt without planning anything.
    ///
    /// The worker slot claims from Postgres on its own loop, so a caller whose
    /// task is already `ready` does not need a planning pass to reach it — and
    /// must not take one. A pass issued while a promotion is still in flight
    /// observes the table mid-settlement and can bind a rewrite against the
    /// pre-promotion snapshot, which makes any later "exactly one rewrite"
    /// statement depend on scheduler and worker interleaving. This settles the
    /// already-enqueued work and leaves planning to the caller's own pass.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt failed.
    pub(crate) async fn settle_one_success(&mut self) {
        let expected = self.worker_observer.completed().saturating_add(1);
        let expected_errors = self.worker_observer.returned_errors().len();
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .expect("production Forge worker attempt bound");
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            expected_errors,
            "the attempt was expected to succeed: {:?}",
            self.worker_observer.returned_errors()
        );
        self.stop_worker().await;
        assert_eq!(self.worker_observer.completed(), expected);
    }

    /// Settle at least one successful attempt without planning anything.
    ///
    /// A route whose passes are deliberately bounded — orphan collection with
    /// one listing page per pass — settles many short attempts in the time the
    /// held-attempt barrier takes to stop the worker. Requiring exactly one
    /// completion would make the scenario depend on that timing, so this
    /// requires progress and success rather than a single episode.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed, an attempt returned an
    /// error, or the worker made no progress at all.
    pub(crate) async fn settle_some_success(&mut self) {
        let before = self.worker_observer.completed();
        let expected_errors = self.worker_observer.returned_errors().len();
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .expect("production Forge worker attempt bound");
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            expected_errors,
            "the attempt was expected to succeed: {:?}",
            self.worker_observer.returned_errors()
        );
        self.stop_worker().await;
        // A promotion the scheduler pass executes records its completion after
        // the held attempt is released, independently of the worker join.
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer
                .wait_for_at_least(before.saturating_add(1)),
        )
        .await
        .expect("the worker settled no attempt");
    }

    /// Schedule one pass and await exactly one successful worker attempt while
    /// `during` drives the seam the attempt is parked on.
    ///
    /// The success sibling of [`Self::run_one_failure_while`]: the control
    /// runs while the attempt is parked, and the attempt must still succeed.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt failed.
    pub(crate) async fn run_one_success_while<F>(&mut self, during: F)
    where
        F: std::future::Future<Output = ()>,
    {
        let expected = self.worker_observer.completed().saturating_add(1);
        let expected_errors = self.worker_observer.returned_errors().len();
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        let pass = self.request_pass();
        tokio::time::timeout(FIXTURE_BOUND, during)
            .await
            .expect("parked production commit seam bound");
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .expect("production Forge worker attempt bound");
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            expected_errors,
            "the attempt was expected to succeed: {:?}",
            self.worker_observer.returned_errors()
        );
        self.stop_worker().await;
        self.await_pass(pass).await;
        assert_eq!(self.worker_observer.completed(), expected);
    }

    /// Schedule one pass and await exactly one returned worker error while
    /// `during` drives the seam the attempt is parked on.
    ///
    /// The control that decides how the attempt ends can only run *while* the
    /// worker is parked at the catalog seam, so it cannot be applied before
    /// scheduling or after the attempt is held.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt unexpectedly
    /// succeeded.
    pub(crate) async fn run_one_failure_while<F>(mut self, during: F) -> Self
    where
        F: std::future::Future<Output = ()>,
    {
        let expected_errors = self
            .worker_observer
            .returned_errors()
            .len()
            .saturating_add(1);
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        let pass = self.request_pass();
        tokio::time::timeout(FIXTURE_BOUND, during)
            .await
            .expect("parked production commit seam bound");
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .expect("production Forge worker attempt bound");
        self.stop_worker().await;
        self.await_pass(pass).await;
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            expected_errors,
            "the attempt was expected to return exactly one error: {:?}",
            self.worker_observer.returned_errors()
        );
        self
    }

    /// Schedule one pass and await the release of one unresolved attempt while
    /// `during` drives the seam the attempt is parked on.
    ///
    /// The sibling of [`Self::run_one_failure_while`] for the outcome that is
    /// not a failure at all: an attempt that cannot account for one of its
    /// operations returns nothing, settles nothing, and writes nothing
    /// durable, so the only thing to wait for is the release itself.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt returned an
    /// error instead of being released.
    pub(crate) async fn run_one_release_while<F>(mut self, during: F) -> Self
    where
        F: std::future::Future<Output = ()>,
    {
        let errors_before = self.worker_observer.returned_errors().len();
        let released_before = self.worker_observer.released_attempts_for_test().len();
        self.start_armed_worker();
        let pass = self.request_pass();
        tokio::time::timeout(FIXTURE_BOUND, during)
            .await
            .expect("parked production commit seam bound");
        tokio::time::timeout(FIXTURE_BOUND, async {
            while self.worker_observer.released_attempts_for_test().len() == released_before {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("production Forge unresolved-release bound");
        self.stop_worker().await;
        self.await_pass(pass).await;
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            errors_before,
            "a released attempt reports no failure: {:?}",
            self.worker_observer.returned_errors()
        );
        self
    }

    /// Run one attempt to a shutdown handoff and join the worker.
    ///
    /// The attempt under test ends with an operation its own worker cannot
    /// account for, so a stopping owner settles nothing for it: there is no
    /// returned attempt to wait on and no error to collect. The `during`
    /// future parks the seam and cancels the worker; this returns once that
    /// worker has joined, having closed only its heartbeat and table fence.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed, when the worker does not
    /// join, or when shutdown settled the attempt it could not account for.
    pub(crate) async fn run_one_handoff_while<F>(mut self, during: F) -> Self
    where
        F: std::future::Future<Output = ()>,
    {
        let settled_before = self.worker_observer.returned_errors().len();
        self.start_armed_worker();
        let pass = self.request_pass();
        tokio::time::timeout(FIXTURE_BOUND, during)
            .await
            .expect("parked production commit seam bound");
        self.join_worker().await;
        self.await_pass(pass).await;
        assert_eq!(
            self.worker_observer.returned_errors().len(),
            settled_before,
            "shutdown settles nothing for an attempt it cannot account for: {:?}",
            self.worker_observer.returned_errors()
        );
        self
    }

    /// Schedule one pass and await exactly one returned worker error.
    ///
    /// Unlike [`Self::run_one_failure_while`] no seam is parked, because the
    /// refusal under test happens before the attempt ever reaches the catalog.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt succeeded.
    pub(crate) async fn run_one_failure(&mut self) -> String {
        self.run_one_failure_progressing(|| 0).await
    }

    /// Schedule one pass and await exactly one returned worker error, bounding
    /// the attempt by stalls rather than by its total length.
    ///
    /// An attempt whose plans each spend the production conflict-retry
    /// schedule sleeps for that schedule once per plan, so its total length
    /// grows with the plan count while no single step does. The attempt bound
    /// therefore restarts whenever `progress` — a monotonic counter such as
    /// the catalog seam's commit attempts — has advanced since the last
    /// window. A window of [`FIXTURE_BOUND`] with no progress is a stuck
    /// worker. [`Self::run_one_failure`] passes a constant counter, so its
    /// attempt keeps the single fixed bound.
    ///
    /// # Panics
    ///
    /// Panics when a window passes without progress, another deterministic
    /// bound is missed, or the attempt succeeded.
    pub(crate) async fn run_one_failure_progressing(
        &mut self,
        progress: impl Fn() -> usize,
    ) -> String {
        let before = self.worker_observer.returned_errors();
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        let pass = self.request_pass();
        let mut seen = progress();
        while tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .is_err()
        {
            let now = progress();
            assert!(now > seen, "production Forge worker attempt bound");
            seen = now;
        }
        self.stop_worker().await;
        self.await_pass(pass).await;
        let after = self.worker_observer.returned_errors();
        assert_eq!(
            after.len(),
            before.len().saturating_add(1),
            "the attempt was expected to return exactly one error: {after:?}"
        );
        after
            .last()
            .expect("one error was just returned")
            .to_owned()
    }

    /// Schedule one pass and hold the rewrite between its handoff and its
    /// publication while `during` mutates real publication authority.
    ///
    /// The barrier is the only point at which a knowable authority change is
    /// both possible and consequential: managed execution has produced its
    /// handoff and outputs, and nothing has yet been derived, audited, or
    /// submitted. `during` therefore mutates the same durable owner production
    /// code will consult — the lease row, the cancellation token, the clock, or
    /// the catalog — rather than any test-only verdict.
    ///
    /// Returns the one error the held attempt returned.
    ///
    /// # Panics
    ///
    /// Panics when a deterministic bound is missed or the attempt did not
    /// return exactly one error.
    pub(crate) async fn run_one_failure_holding_handoff<F>(&mut self, during: F) -> String
    where
        F: std::future::Future<Output = ()>,
    {
        let before = self.worker_observer.returned_errors();
        self.worker_observer
            .hold_after_next_rewrite_handoff_for_test();
        self.worker_observer.hold_after_next_attempt_for_test();
        self.start_armed_worker();
        let pass = self.request_pass();
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer
                .wait_for_held_rewrite_handoff_for_test(),
        )
        .await
        .expect("production Forge rewrite handoff bound");
        tokio::time::timeout(FIXTURE_BOUND, during)
            .await
            .expect("held publication authority mutation bound");
        self.worker_observer.release_held_rewrite_handoff_for_test();
        tokio::time::timeout(
            FIXTURE_BOUND,
            self.worker_observer.wait_for_held_attempt_for_test(),
        )
        .await
        .expect("production Forge worker attempt bound");
        self.stop_worker().await;
        self.await_pass(pass).await;
        let after = self.worker_observer.returned_errors();
        assert_eq!(
            after.len(),
            before.len().saturating_add(1),
            "the held attempt was expected to return exactly one error: {after:?}"
        );
        after
            .last()
            .expect("one error was just returned")
            .to_owned()
    }

    /// Borrows the token the coordinator, and its inline promotions, observe as shutdown.
    pub(crate) fn coordinator_stop(&self) -> CancellationToken {
        self.scheduler_stop.clone()
    }

    /// Borrows the token production worker execution observes as shutdown.
    pub(crate) fn worker_stop(&self) -> CancellationToken {
        self.worker_stop.clone()
    }

    /// Borrows the errors production worker attempts returned so far.
    pub(crate) fn returned_errors(&self) -> Vec<String> {
        self.worker_observer.returned_errors()
    }

    /// Borrows the possible-output set the most recent returned failure carried.
    ///
    /// `None` when no attempt has returned an error yet, or when the newest one
    /// was not an unsettled rewrite. The evidence is taken typed off the
    /// production observer rather than parsed out of the rendered error,
    /// because the object identities are exactly what a refusal has to preserve
    /// and the wrapper's text carries only their count.
    pub(crate) fn last_possible_rewrite_outputs(
        &self,
    ) -> Option<Vec<vala_bifrost_redux::forge::ForgeUnsettledOutput>> {
        self.worker_observer
            .returned_unsettled_outputs()
            .pop()
            .flatten()
    }

    /// Cancel and join the worker before it can retry a returned attempt.
    ///
    /// # Panics
    ///
    /// Panics when the worker misses its bounded shutdown or exits unexpectedly.
    pub(crate) async fn stop_worker(&mut self) {
        self.worker_stop.cancel();
        self.worker_observer.release_held_attempt_for_test();
        self.join_worker().await;
    }

    /// Drop one worker where it stands, without asking it to stop.
    ///
    /// The task is aborted rather than cancelled, so no shutdown branch runs:
    /// no drain, no handoff, no final durable write. Whatever the worker held
    /// in memory is gone with it, which is what a killed process leaves and the
    /// only way a fixture can hand a successor the durable residue alone.
    ///
    /// # Panics
    ///
    /// Panics when no worker is running.
    pub(crate) fn kill_worker(&mut self) {
        self.worker_task
            .take()
            .expect("a killed worker is running")
            .abort();
    }

    /// Cancel and join a worker that is not sitting on the held-attempt barrier.
    ///
    /// Releasing an unheld barrier is not free: the release is a stored
    /// notification permit, so it would let the *next* armed hold fall straight
    /// through and leave its waiter watching a barrier the worker already
    /// passed. A caller that never armed the hold joins the worker directly.
    ///
    /// # Panics
    ///
    /// Panics when the worker misses its bounded shutdown or exits
    /// unexpectedly.
    pub(crate) async fn join_worker(&mut self) {
        self.worker_stop.cancel();
        let task = self.worker_task.take().expect("worker is stopped once");
        tokio::time::timeout(FIXTURE_BOUND, task)
            .await
            .expect("production Forge worker shutdown bound")
            .expect("production Forge worker task")
            .expect("production Forge worker shutdown");
    }

    /// Cancel and join both production supervisors.
    ///
    /// # Panics
    ///
    /// Panics when either production loop misses its bounded shutdown.
    pub(crate) async fn shutdown(mut self) {
        self.scheduler_stop.cancel();
        if self.worker_task.is_some() {
            self.stop_worker().await;
        }
        tokio::time::timeout(FIXTURE_BOUND, self.scheduler_task)
            .await
            .expect("production Forge scheduler shutdown bound")
            .expect("production Forge scheduler task")
            .expect("production Forge scheduler shutdown");
    }
}

/// Composes Scribe and Forge capabilities over the fixture's real volume roots.
///
/// The snapshot is injected rather than probed so capacity is deterministic
/// across machines, while the volume roots are the fixture's actual
/// directories, so scratch accounting is measured against real files.
///
/// # Panics
///
/// Panics when the injected snapshot and policy cannot compose valid roles,
/// which is a construction invariant rather than an input.
fn fixture_roles(
    scratch_root: &std::path::Path,
    wal_root: &std::path::Path,
) -> vala_bifrost_redux::resources::BifrostRoleResources {
    let scribe_stage = wal_root.join("scribe-stage");
    let scribe_output = scratch_root.join("scribe-output");
    for root in [&scribe_stage, &scribe_output] {
        std::fs::create_dir_all(root).expect("fixture volume root");
    }
    BifrostRuntimeResources::from_snapshot(
        SystemResourceSnapshot {
            memory_limit_bytes: 4 * 1024 * 1024 * 1024,
            effective_cpu: 4,
            scratch_capacity_bytes: 10 * 1024 * 1024 * 1024,
            scratch_available_bytes: 10 * 1024 * 1024 * 1024,
            memory_source: ResourceSource::Injected,
            cpu_source: ResourceSource::Injected,
        },
        BifrostResourcePolicy {
            roles: [BifrostRole::Scribe, BifrostRole::Forge]
                .into_iter()
                .collect(),
            process_memory_limit_bytes: None,
            server_memory_min_bytes: None,
            bifrost_memory_limit_bytes: None,
            scratch_limit_bytes: None,
            effective_cpu: None,
            scribe_workers: vala_bifrost_redux::resources::ScribeWorkerOverrides::default(),
            oracle_query_slot_limit: None,
            oracle_partition_scan_bytes: None,
            scratch_root: Some(scratch_root.to_owned()),
            volume_roots: Some(BifrostVolumeRoots {
                wal: wal_root.to_owned(),
                scribe_stage,
                scribe_output_scratch: scribe_output,
            }),
        },
    )
    .expect("fixture Bifrost resources")
    .compose_roles()
    .expect("fixture role resources")
}

/// Registers the publication fence and builds one real Scribe over the fixture.
///
/// Extracted from [`PromotionIntegrationFixture::start`] because the Scribe
/// graph is a self-contained composition: a node identity, its fence row, its
/// WAL writer, and the production build config that binds them to the shared
/// catalog and operator. Nothing about it depends on the Forge side of the
/// fixture.
///
/// # Panics
///
/// Panics when the fence cannot be registered or when the WAL writer, geometry,
/// or Scribe graph cannot be constructed, each of which is a fixture-setup
/// invariant.
async fn start_scribe(
    database: &wyrd_dev_fixtures::pg::PgFixture,
    catalog: Arc<BifrostCatalog>,
    objects: Arc<dyn object_store::ObjectStore>,
    wal_root: &std::path::Path,
    resources: vala_bifrost_redux::resources::ScribeResources,
) -> Arc<ScribeImpl> {
    let output_scratch = resources
        .output_scratch()
        .expect("fixture Scribe output scratch");
    let node_id = vala_bifrost_redux::scribe::stream_identity::NodeId::generate();
    register_scribe_fence(database, node_id).await;
    let wal = Arc::new(
        WalWriter::new(
            wal_root,
            *node_id.as_uuid().as_bytes(),
            1,
            WalConfig::default(),
        )
        .expect("fixture WAL writer"),
    );
    Arc::new(ScribeImpl::new_with_execution_pools(ScribeBuildConfig {
        catalog: Some(catalog),
        operator: objects,
        wal,
        stream: vala_bifrost_redux::scribe::stream_identity::StreamIdentity::new(
            node_id,
            vala_bifrost_redux::scribe::stream_identity::WriterEpoch::new(1),
        ),
        admission: AdmissionConfig::default(),
        coordination_runtime: tokio::runtime::Handle::current(),
        execution_pools: ScribeExecutionPools::new(
            ScribeIngressCpuPool::new_with_capacity(2, 256),
            ScribePersistenceCpuPool::new_with_capacity(2, 64),
            ScribeWalIoPool::new_with_capacity(2, 256),
        ),
        persistence: Some(
            ScribePersistenceConfig::new(Arc::new(database.vala_postgres().clone()), 64, 2)
                .with_operator_pool(database.operator_pool().clone())
                .with_output_scratch(output_scratch),
        ),
        resources,
        ingest_limits: vala_bifrost_redux::gate::limits::IngestLimits::default(),
        geometry: vala_bifrost_redux::scribe::geometry::ScribeGeometry::for_uniform_shard_rotation(
            WalConfig::default().segment_bytes,
            vala_bifrost_redux::scribe::memtable::MEMTABLE_ROTATION_BYTES,
            ScribePressureConfig::default().seal_max_age,
        )
        .expect("fixture Scribe geometry"),
        staging_file_publisher: None,
    }))
}

/// Registers the cluster-node row Scribe's publication fence requires.
///
/// Scribe refuses to publish a `vala.file_list` row without a live fence, so a
/// fixture that skipped this would be testing the fence, not promotion.
///
/// # Panics
///
/// Panics when the privileged registration cannot be issued.
async fn register_scribe_fence(
    database: &wyrd_dev_fixtures::pg::PgFixture,
    node_id: vala_bifrost_redux::scribe::stream_identity::NodeId,
) {
    let superuser = database.superuser_pool().expect("superuser pool");
    sqlx::query(
        "INSERT INTO vala.cluster_nodes \
         (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at) \
         VALUES ($1,$2,'scribe','127.0.0.1:1',$3,now(),now()) \
         ON CONFLICT (data_tenant_id,node_id,role) \
         DO UPDATE SET fencing_token=EXCLUDED.fencing_token,heartbeat_at=now()",
    )
    .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
    .bind(node_id.as_uuid())
    .bind(1_i64)
    .execute(&superuser)
    .await
    .expect("register the Scribe publication fence");
}

/// The newest partition day a fixture row lands in: yesterday, UTC.
///
/// Scribe sets the floor with its event-time acceptance window, and Forge sets
/// the ceiling by refusing to act on a partition that is still open. Yesterday
/// is the most recent closed day, so it satisfies both with the widest margin.
///
/// # Panics
///
/// Panics when midnight is not representable, which cannot happen for a UTC day.
/// Namespace and partition layout of one dynamic fixture table.
#[derive(Debug, Clone)]
pub(crate) struct FixtureLayout {
    /// Logical namespace the table registers in.
    pub(crate) namespace: BifrostNamespace,
    /// Time transform over [`FIXTURE_TIME_COLUMN`], the spec's first field.
    pub(crate) time: wyrd_spec::vala::api::PartitionTransformWire,
    /// Additional partition dimensions, in spec order after the time field.
    pub(crate) dimensions: Vec<wyrd_spec::vala::api::PartitionFieldWire>,
}

impl Default for FixtureLayout {
    /// The default fixture layout: `bifrost.bifrost`, daily, no dimensions.
    fn default() -> Self {
        Self {
            namespace: BifrostNamespace::Bifrost,
            time: wyrd_spec::vala::api::PartitionTransformWire::Day,
            dimensions: Vec::new(),
        }
    }
}

pub(crate) fn fixture_day() -> chrono::NaiveDate {
    Utc::now().date_naive() - chrono::Duration::days(1)
}

/// The time column every dynamic fixture table declares.
///
/// It partitions the table by day, so the value a batch carries selects the
/// closed day, and therefore the Forge plan, that batch joins.
pub(crate) const FIXTURE_TIME_COLUMN: &str = "event_time";

/// The non-null UTC microsecond [`FIXTURE_TIME_COLUMN`] field that
/// [`create_table`] appends to every dynamic fixture table's user fields.
pub(crate) fn fixture_time_field() -> Field {
    Field::new(
        FIXTURE_TIME_COLUMN,
        DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        false,
    )
}

/// User-visible ingress schema for the fixture table: its `value` column and
/// the time column [`create_table`] declares.
pub(crate) fn ingress_schema() -> Arc<ArrowSchema> {
    let mut fields = value_fields();
    fields.push(fixture_time_field());
    Arc::new(ArrowSchema::new(fields))
}

/// User fields of the default fixture table: one non-null `value` column.
pub(crate) fn value_fields() -> Vec<Field> {
    vec![Field::new("value", DataType::Int64, false)]
}

/// Builds one two-row ingress batch whose event times land in its own closed day.
///
/// `file_number` separates the batches so each sealed object carries a distinct
/// value and lands `file_number` days before the fixture day. One file per
/// partition gives Forge's per-partition planner one plan per sealed file, so
/// multi-plan scenarios stay multi-plan.
///
/// # Panics
///
/// Panics when the fixture timestamp or batch cannot be constructed.
fn ingress_batch(schema: &Arc<ArrowSchema>, file_number: i64) -> RecordBatch {
    let base = (fixture_day() - chrono::Duration::days(file_number))
        .and_hms_opt(12, 0, 0)
        .expect("fixture timestamp")
        .and_utc()
        .timestamp_micros();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(vec![file_number, file_number + 10])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![base, base + 1_000]).with_timezone("UTC"),
            ),
        ],
    )
    .expect("fixture ingress batch")
}

/// Generates one batch of distinct rows for a built-in's authored fields.
///
/// Every authored column is populated, including nullable ones, so a rewrite
/// that mixed rows up would be visible in any column. The shared dimensions
/// stay null: Scribe stamps them from the accepted request context and
/// refuses a batch that supplies them. Struct columns recurse
/// into their children and Variant columns hold one distinct JSON object per
/// row. Every timestamp column, the built-in's time column among them, places
/// the whole batch at noon of the day `file_number` days before the fixture
/// day, as [`ingress_batch`] does.
///
/// # Panics
///
/// Panics when a field is not a string, integer, float, boolean, UTC
/// microsecond or nanosecond timestamp, Variant, or Struct of those, or when
/// the batch
/// cannot be assembled.
fn flat_builtin_batch(fields: &[Field], file_number: i64, rows: usize) -> RecordBatch {
    let noon = (fixture_day() - chrono::Duration::days(file_number))
        .and_hms_opt(12, 0, 0)
        .expect("fixture timestamp")
        .and_utc()
        .timestamp_micros();
    let offsets: Vec<i64> = (0..i64::try_from(rows).expect("bounded fixture rows")).collect();
    let columns: Vec<ArrayRef> = fields
        .iter()
        .map(|field| {
            if vala_bifrost_redux::tables::SHARED_DIMENSIONS.contains(&field.name().as_str()) {
                arrow::array::new_null_array(field.data_type(), rows)
            } else {
                fixture_column(field, file_number, noon, &offsets)
            }
        })
        .collect();
    RecordBatch::try_new(Arc::new(ArrowSchema::new(fields.to_vec())), columns)
        .expect("fixture built-in batch")
}

/// Generates one fixture column of distinct non-null values for `field`.
///
/// Values derive from the field name, `file_number`, and each row offset, so
/// every cell of every file is distinct; timestamps are `noon` plus the row
/// offset in microseconds, at the column's own precision.
///
/// # Panics
///
/// Panics when the field type is not one [`flat_builtin_batch`] supports or a
/// Variant value cannot be encoded.
fn fixture_column(field: &Field, file_number: i64, noon: i64, offsets: &[i64]) -> ArrayRef {
    if is_variant(field) {
        let mut builder = VariantColumnBuilder::with_capacity(offsets.len());
        for row in offsets {
            let value = serde_json::json!({ field.name().as_str(): [file_number, row] });
            builder.append(&EncodedVariant::from_json(&value).expect("fixture Variant encodes"));
        }
        return builder.finish();
    }
    match field.data_type() {
        DataType::Utf8 => Arc::new(StringArray::from_iter_values(
            offsets
                .iter()
                .map(|row| format!("{}-{file_number}-{row}", field.name())),
        )),
        DataType::Int64 => Arc::new(Int64Array::from_iter_values(
            offsets.iter().map(|row| file_number * 1_000 + row),
        )),
        DataType::Int32 => Arc::new(Int32Array::from_iter_values(offsets.iter().map(|row| {
            i32::try_from(file_number * 1_000 + row).expect("bounded fixture value")
        }))),
        DataType::Float64 => Arc::new(Float64Array::from_iter_values(offsets.iter().map(|row| {
            f64::from(i32::try_from(file_number * 1_000 + row).expect("bounded fixture value"))
        }))),
        DataType::Boolean => Arc::new(
            offsets
                .iter()
                .map(|row| Some(row % 2 == 0))
                .collect::<BooleanArray>(),
        ),
        DataType::Timestamp(TimeUnit::Microsecond, Some(zone)) => Arc::new(
            TimestampMicrosecondArray::from_iter_values(offsets.iter().map(|row| noon + row))
                .with_timezone(Arc::clone(zone)),
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, Some(zone)) => Arc::new(
            TimestampNanosecondArray::from_iter_values(
                offsets.iter().map(|row| (noon + row) * 1_000),
            )
            .with_timezone(Arc::clone(zone)),
        ),
        DataType::Struct(children) => Arc::new(StructArray::new(
            children.clone(),
            children
                .iter()
                .map(|child| fixture_column(child, file_number, noon, offsets))
                .collect(),
            None,
        )),
        other => panic!(
            "a built-in fixture cannot generate {}: {other}",
            field.name()
        ),
    }
}

/// Encodes one batch as the native Arrow IPC stream Scribe ingress accepts.
///
/// # Panics
///
/// Panics when the batch cannot be written to an IPC stream.
pub(crate) fn ingress_ipc(batch: &RecordBatch) -> bytes::Bytes {
    let mut ipc = Vec::new();
    {
        let mut writer =
            StreamWriter::try_new(&mut ipc, batch.schema().as_ref()).expect("fixture IPC writer");
        writer.write(batch).expect("fixture IPC batch");
        writer.finish().expect("fixture IPC finish");
    }
    bytes::Bytes::from(ipc)
}

/// Registers the fixture table with `user_fields` plus [`fixture_time_field`]
/// through the real catalog, declaring that field its daily time column
/// followed by `dimensions`, and returns its binding.
///
/// # Panics
///
/// Panics when the binding cannot be resolved or the table cannot be created.
async fn create_table(
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    table_name: &str,
    mut user_fields: Vec<Field>,
    layout: &FixtureLayout,
) -> TenantTableBinding {
    user_fields.push(fixture_time_field());
    let mut partition_by = vec![wyrd_spec::vala::api::PartitionFieldWire::new(
        FIXTURE_TIME_COLUMN,
        layout.time,
    )];
    partition_by.extend(layout.dimensions.iter().cloned());
    let binding =
        TenantTableBinding::resolve((tenant, TableRef::new(layout.namespace, table_name)))
            .expect("fixture table binding");
    catalog
        .create_table(CreateTableRequest {
            table: binding.table_ref.clone(),
            user_fields,
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: Some(wyrd_spec::vala::api::PhysicalLayoutWire {
                time_column: Some(FIXTURE_TIME_COLUMN.to_owned()),
                partition_by,
                sort_keys: Vec::new(),
                bloom_columns: Vec::new(),
            }),
        })
        .await
        .expect("fixture table");
    enable_compaction(catalog, &binding).await;
    binding
}

/// Declares the fixture table compaction-enabled, due on every commit, and
/// compacted `full`.
///
/// Rewrites are dispatched by the leader from table properties, as in
/// `RisingWave`; a snapshot-count trigger of one makes each promotion commit
/// due on the next worker pull, so a scenario never waits out the interval.
/// The fixture seals one object per day, which the default `small-files`
/// type leaves waiting for a partner; `full` rewrites each of them, which is
/// what the publication, recovery, admission, and cleanup scenarios built on
/// this fixture need. Small-files scenarios remove the type or seal partners.
///
/// # Panics
/// Panics when the table cannot be loaded or the property commit fails.
async fn enable_compaction(catalog: &BifrostCatalog, binding: &TenantTableBinding) {
    set_table_properties(
        catalog,
        binding,
        &[
            ("wyrd.forge.enable-compaction", "true"),
            ("wyrd.forge.compaction.trigger-snapshot-count", "1"),
            ("wyrd.forge.compaction.type", "full"),
        ],
    )
    .await;
}

/// Removes Iceberg table properties and returns the committed table.
///
/// A scenario about a default removes the fixture's declaration of it, so the
/// table carries what registration alone writes.
///
/// # Panics
/// Panics when the table cannot be loaded or the property commit fails.
pub(crate) async fn remove_table_properties(
    catalog: &BifrostCatalog,
    binding: &TenantTableBinding,
    keys: &[&str],
) -> Table {
    let iceberg = catalog.iceberg_catalog();
    let table = iceberg
        .load_table(&binding.table_ident())
        .await
        .expect("fixture table load");
    let tx = Transaction::new(&table);
    let mut update = tx.update_table_properties();
    for key in keys {
        update = update.remove((*key).to_owned());
    }
    let tx = update.apply(tx).expect("fixture property removal");
    tx.commit(iceberg.as_ref())
        .await
        .expect("fixture property removal commit")
}

/// Commits Iceberg table properties, such as the fixture table's Forge settings.
///
/// The leader reads these settings from the table on each promotion commit it
/// is notified of, so they govern every later commit.
///
/// # Panics
/// Panics when the table cannot be loaded or the property commit fails.
pub async fn set_table_properties(
    catalog: &BifrostCatalog,
    binding: &TenantTableBinding,
    properties: &[(&str, &str)],
) {
    let iceberg = catalog.iceberg_catalog();
    let table = iceberg
        .load_table(&binding.table_ident())
        .await
        .expect("fixture table load");
    let tx = Transaction::new(&table);
    let mut update = tx.update_table_properties();
    for (key, value) in properties {
        update = update.set((*key).to_owned(), (*value).to_owned());
    }
    let tx = update.apply(tx).expect("fixture table properties");
    tx.commit_once(iceberg.as_ref())
        .await
        .expect("fixture table properties commit");
}

/// Drives one real Scribe append and seal for the fixture table.
///
/// Every durable value of the resulting `vala.file_list` row — path, size, row
/// count, event-time bounds, LSN range, partition — is derived by Scribe from
/// the batch it encoded, so the fixture cannot describe a file production would
/// never produce.
///
/// # Panics
///
/// Panics when registration lookup, ingest, or seal fails, each of which is a
/// fixture-setup invariant.
async fn append_and_seal(
    scribe: &ScribeImpl,
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
    batch: &RecordBatch,
) {
    append_only(scribe, catalog, tenant, binding, batch).await;
    scribe.flush_staged().await.expect("fixture Scribe seal");
}

/// Drives one real Scribe append for the fixture table without sealing it.
///
/// The rows stay in the writer's live memtable, which is the only state a
/// live-tail read is allowed to see before a seal publishes an object. Sealing
/// is a separate step so a lifetime proof can hold both states at once.
///
/// # Panics
///
/// Panics when registration lookup or ingest fails, each of which is a
/// fixture-setup invariant.
async fn append_only(
    scribe: &ScribeImpl,
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
    batch: &RecordBatch,
) {
    ingest_unclaimed(
        scribe,
        catalog,
        tenant,
        binding,
        uuid::Uuid::now_v7(),
        batch,
    )
    .await
    .expect("fixture Scribe ingest");
}

/// Drives one real native Scribe append that states no table version.
///
/// The frame carries the table's registered fingerprint and `batch_id`, so a
/// second call with the same batch is an honest retry of the first.
///
/// # Errors
///
/// Returns the Scribe refusal of the frame.
///
/// # Panics
///
/// Panics when the registration lookup fails.
pub(crate) async fn ingest_unclaimed(
    scribe: &ScribeImpl,
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
    batch_id: Uuid,
    batch: &RecordBatch,
) -> Result<vala_bifrost_redux::contracts::FrameAdmission, vala_bifrost_redux::contracts::ScribeError>
{
    ingest_at(scribe, catalog, tenant, binding, None, batch_id, batch).await
}

/// Drives one real native Scribe append claiming `table_version`, or the
/// current version when `None`, as [`ingest_unclaimed`] does.
///
/// Every append for one tenant comes from that tenant's one fixture writer,
/// so a retry under the same batch id carries the same accepted origin.
///
/// # Errors
///
/// Returns the Scribe refusal of the frame.
///
/// # Panics
///
/// Panics when the registration lookup fails.
pub(crate) async fn ingest_at(
    scribe: &ScribeImpl,
    catalog: &BifrostCatalog,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
    table_version: Option<wyrd_spec::vala::ids::TableVersion>,
    batch_id: Uuid,
    batch: &RecordBatch,
) -> Result<vala_bifrost_redux::contracts::FrameAdmission, vala_bifrost_redux::contracts::ScribeError>
{
    let (fingerprint, _) = catalog
        .table_registration(&binding.table_ref, tenant)
        .await
        .expect("fixture table registration");
    let principal = wyrd_runtime::principal::Principal::new(
        wyrd_spec::auth::PrincipalId::new(tenant.as_uuid()),
        wyrd_runtime::principal::PrincipalKind::User,
        tenant,
        wyrd_runtime::PermissionSet::new(),
    );
    scribe
        .ingest_native_for_test(NativeIngressTestFrame {
            principal,
            table: binding.table_ref.clone(),
            expected_schema_fingerprint: fingerprint,
            request_id: wyrd_spec::request_id::RequestId::now_v7(),
            batch_id,
            table_version,
            payload: ingress_ipc(batch),
        })
        .await
}

/// Ages every `file_list` row the fixture just sealed.
///
/// Forge's staging discovery ignores rows younger than its settle floor, so a
/// fixture that wants its files considered on the next pass has to backdate
/// them. Scoping by `since` leaves rows an earlier step kept young untouched.
///
/// # Panics
///
/// Panics when the aging update fails.
async fn age_files(
    operator_pool: &OperatorPool,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
    since: DateTime<Utc>,
) {
    sqlx::query(
        "UPDATE vala.file_list SET created_at = now() - interval '3 minutes' \
         WHERE data_tenant_id = $1 AND namespace = $2 AND table_name = $3 AND created_at >= $4",
    )
    .bind(tenant.as_uuid())
    .bind(&binding.logical_namespace)
    .bind(&binding.table_name)
    .bind(since)
    .execute(operator_pool.pool())
    .await
    .expect("fixture file aging");
}

/// Builds one manual Forge clock and its control for deadline-bounded proofs.
///
/// # Panics
///
/// Panics when the manual clock cannot be initialized.
pub(crate) fn manual_clock() -> (ForgeClock, ForgeClockControl) {
    ForgeClock::manual(Utc::now())
}

/// The integration binary's one production-shaped telemetry installation.
///
/// The metrics recorder and the tracing subscriber are process-global and can
/// be set only once, so this binary has exactly one owner for both. Every
/// fixture entry point initialises it, which is what makes `WYRD_LOG` (else
/// `RUST_LOG`) print the logs of any test that starts a fixture, and
/// [`ForgeTelemetryCheckpoint`] reads from it instead of installing its own.
/// The subscriber is the production pipeline with an in-memory exporter, so
/// what a checkpoint asserts on is production emission.
pub(crate) struct ProcessTelemetry {
    /// Process-wide metrics recorder every production counter writes into.
    recorder: Arc<BenchmarkRecorder>,
    /// Handle over spans exported by the production tracing pipeline.
    capture: TestTraceCapture,
    /// Keeps the installed provider alive for the life of the process.
    _guard: TelemetryGuard,
}

/// The one [`ProcessTelemetry`] of this test process.
static PROCESS_TELEMETRY: std::sync::OnceLock<ProcessTelemetry> = std::sync::OnceLock::new();

impl ProcessTelemetry {
    /// Returns the process telemetry, installing it on first use.
    ///
    /// Log output is filtered by `WYRD_LOG`, else `RUST_LOG`, else `info`;
    /// span capture is unfiltered. Concurrent first callers block until the
    /// one installation finishes.
    ///
    /// # Panics
    ///
    /// Panics when another owner already installed a global metrics recorder
    /// or tracing subscriber in this process, because no assertion over this
    /// owner's recorder or capture could then be trusted.
    pub(crate) fn shared() -> &'static Self {
        PROCESS_TELEMETRY.get_or_init(|| {
            let recorder = BenchmarkRecorder::new()
                .install()
                .expect("no other global metrics recorder is installed in this test process");
            let (guard, capture) =
                wyrd_telemetry::init_test_capture(wyrd_telemetry::TelemetryConfig {
                    filter: "info".to_owned(),
                    service_name: Some("forge-integration".to_owned()),
                    sample_ratio: Some(1.0),
                    ..wyrd_telemetry::TelemetryConfig::default()
                })
                .expect("no other global tracing subscriber is installed in this test process");
            Self {
                recorder,
                capture,
                _guard: guard,
            }
        })
    }
}

/// The one Tier-2 telemetry observer every Forge integration test installs.
///
/// A Forge integration test that only proves durable state cannot distinguish
/// "the route ran" from "the route ran and reported what it did", and the
/// production route is the *only* thing allowed to report. This observer reads
/// the process's [`ProcessTelemetry`] — the real metrics recorder and the
/// production-shaped OpenTelemetry pipeline — so a test asserts on production
/// emission rather than on a test-only signal. It exists here, centrally, so
/// no test grows a private telemetry path of its own.
///
/// Spans are counted from this checkpoint's own mark. Metric snapshots are
/// the recorder's absolute values; nextest runs each test in its own process,
/// and every caller creates its checkpoint before starting a fixture, so those
/// values are the test's own emission.
pub(crate) struct ForgeTelemetryCheckpoint {
    /// Process telemetry this checkpoint observes.
    telemetry: &'static ProcessTelemetry,
    /// Number of spans finished before the workload started.
    span_checkpoint: usize,
}

impl ForgeTelemetryCheckpoint {
    /// Marks a starting point in the process telemetry, installing it first
    /// when no fixture has yet.
    ///
    /// # Panics
    ///
    /// Panics when another owner already installed a global metrics recorder
    /// or tracing subscriber in this process (see [`ProcessTelemetry::shared`]).
    pub(crate) fn install() -> Self {
        let telemetry = ProcessTelemetry::shared();
        Self {
            span_checkpoint: telemetry.capture.checkpoint(),
            telemetry,
        }
    }

    /// Returns the production spans finished since installation, by name.
    pub(crate) fn spans_named(&self, name: &str) -> Vec<wyrd_telemetry::CapturedSpan> {
        self.spans_named_since(self.span_checkpoint, name)
    }

    /// Marks the current end of the finished-span stream.
    ///
    /// Installation is once per process, so a scenario that drives several
    /// independent phases in one process needs a moving origin: a phase that
    /// asserts "no catalog commit was reported" must not be answered by a
    /// commit an earlier phase legitimately made. Pass the returned mark to
    /// [`Self::spans_named_since`].
    pub(crate) fn mark(&self) -> usize {
        self.telemetry.capture.checkpoint()
    }

    /// Returns the production spans finished since `mark`, by name.
    pub(crate) fn spans_named_since(
        &self,
        mark: usize,
        name: &str,
    ) -> Vec<wyrd_telemetry::CapturedSpan> {
        self.telemetry
            .capture
            .finished_since(mark)
            .into_iter()
            .filter(|span| span.name == name)
            .collect()
    }

    /// Returns every production metric series recorded since installation.
    ///
    /// A family-presence assertion cannot distinguish a balanced gauge from a
    /// leaked one, so a scenario that must prove exact label sets or a return
    /// to zero reads the raw series instead.
    pub(crate) fn snapshot(&self) -> wyrd_bench::BenchmarkMetricSnapshot {
        self.telemetry.recorder.snapshot()
    }

    /// Asserts every named production metric family was registered and used.
    ///
    /// # Panics
    ///
    /// Panics naming the missing families when the route did not emit them.
    pub(crate) fn require_metrics(&self, families: &[&str]) {
        self.telemetry
            .recorder
            .require_metrics(families)
            .expect("the production route emits its declared metric families");
    }
}
