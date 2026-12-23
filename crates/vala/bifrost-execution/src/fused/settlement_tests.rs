//! Shutdown settlement for one Oracle owner: retirement fences every cache,
//! frees parked regions, and the last borrower's drop reaches zero.

use std::error::Error;
use std::sync::Arc;

use arrow::array::{Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use bytes::Bytes;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfigBuilder;
use datafusion::datasource::source::DataSourceExec;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::prelude::SessionConfig;
use futures_util::StreamExt as _;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::test_support::{ControlledObjectStore, PARK_WAIT, await_parked};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::hot_files::HotObjects;
use crate::resources::memory::{PooledInitializedU64, RegionDepot};
use crate::resources::{OracleResourceRequest, OracleResources, OracleSettlementSample};
use crate::storage::file_cache::{ObjectIdentity, TestFlightPause};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};
use crate::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};

type TestResult = Result<(), Box<dyn Error>>;

const MIB: usize = 1 << 20;

/// Rows in every fixture Vortex object; several row blocks, so a scan
/// decodes more than one segment.
const ROWS: usize = 20_000;

/// Object a scan reads without passing the park gate.
const WARM: &str = "tenant/spans/warm.vortex";

/// Object whose reads park until released or cancelled.
const BLOCKED: &str = "tenant/spans/blocked.vortex";

/// One Oracle owner serving real Vortex objects from a local warehouse
/// whose store a test may wrap, e.g. to park reads.
struct Warehouse {
    /// Keeps the warehouse root alive.
    _root: tempfile::TempDir,
    /// The owner whose settlement the test samples.
    oracle: OracleResources,
    /// Warehouse objects read through `oracle`'s caches.
    store: Arc<BifrostIcebergStorage>,
    /// Tenant every object is sealed for.
    tenant: DataTenantId,
    /// Schema of every object.
    schema: SchemaRef,
}

impl Warehouse {
    /// Opens an empty warehouse whose object store is `wrap`ped.
    ///
    /// # Errors
    /// Returns an error when the root, policy, or caches cannot be built.
    fn open(
        wrap: impl FnOnce(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let oracle = OracleResources::for_test();
        let policy = BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), 1 << 30, true)?;
        let backend = wyrd_storage::BackendConfig::Local {
            root: root.path().to_path_buf(),
        };
        let storage = BifrostStorage::new(&backend, policy)?
            .with_objects_for_test(wrap)
            .with_oracle_caches(&oracle.metadata())?;
        let store = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", root.path().display()),
        ));
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("service", DataType::Utf8, false),
        ]));
        Ok(Arc::new(Self {
            _root: root,
            oracle,
            store,
            tenant: DataTenantId::new_v7(),
            schema,
        }))
    }

    /// Seals [`ROWS`] rows as a Vortex object at `name`, returning its size.
    ///
    /// # Errors
    /// Returns an error when encoding or the put fails.
    async fn write(&self, name: &str) -> Result<usize, Box<dyn Error>> {
        let ids = (0..ROWS).map(|id| i64::try_from(id).unwrap_or(i64::MAX));
        let services = (0..ROWS).map(|id| ["api", "db", "queue", "web"][id % 4]);
        let batch = RecordBatch::try_new(
            Arc::clone(&self.schema),
            vec![
                Arc::new(Int64Array::from_iter_values(ids)),
                Arc::new(StringArray::from_iter_values(services)),
            ],
        )?;
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            &self.schema,
            name,
            VortexWriterOptions::default(),
        )?;
        writer.write(&batch)?;
        let (_, _, bytes) = writer.finish(self.tenant, None)?;
        let size = bytes.len();
        let objects = self.store.storage().objects();
        objects
            .put(&Path::from(name), Bytes::from(bytes).into())
            .await?;
        Ok(size)
    }

    /// Scans `name` as one admitted Oracle query: the production cached
    /// Vortex source executes on the query's governed runtime, and, as the
    /// Oracle query stream does, `cancel` races every batch and drops the
    /// stream when it fires. The query releases when the scan returns.
    ///
    /// # Errors
    /// Returns the admission refusal or the scan's error.
    async fn scan(
        &self,
        name: &str,
        size: usize,
        cancel: CancellationToken,
    ) -> DataFusionResult<usize> {
        let query = self
            .oracle
            .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Interactive, 2))
            .map_err(|error| DataFusionError::External(Box::new(error)))?;
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&self.store)),
            self.tenant,
            &self.schema,
            true,
            None,
        );
        let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
            .with_file(PartitionedFile::new(
                name,
                u64::try_from(size).unwrap_or(u64::MAX),
            ))
            .build();
        let plan = DataSourceExec::from_data_source(config);
        let execution = query.execution();
        let pool = Arc::clone(execution.memory_pool());
        bind_plan_attempt_context(plan.as_ref(), Some(cancel.clone()), Some(pool));
        let task = datafusion::prelude::SessionContext::new_with_config_rt(
            execution.configure(SessionConfig::new()),
            Arc::clone(execution.runtime()),
        )
        .task_ctx();
        let mut batches = datafusion::physical_plan::execute_stream(plan, task)?;
        let mut rows = 0;
        loop {
            tokio::select! {
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                batch = batches.next() => match batch {
                    Some(batch) => rows += batch?.num_rows(),
                    None => return Ok(rows),
                },
            }
        }
    }

    /// Retires this owner's caches and shared depots.
    fn retire(&self) {
        self.oracle.retire(self.store.storage());
    }
}

/// Builds a local store carrying `oracle`'s footer and range caches.
///
/// # Errors
/// Returns an error when the policy, the local backend, or `oracle`'s
/// caches cannot be built.
fn storage(
    oracle: &OracleResources,
    root: &std::path::Path,
) -> Result<BifrostStorage, Box<dyn Error>> {
    let policy = BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), 1 << 30, true)?;
    let backend = wyrd_storage::BackendConfig::Local {
        root: root.join("warehouse"),
    };
    Ok(BifrostStorage::new(&backend, policy)?.with_oracle_caches(&oracle.metadata())?)
}

/// Leases a root-backed T1 buffer from `pool`; dropping it parks the buffer.
///
/// # Errors
/// Returns the refusal when `pool` cannot grant the buffer's charge.
fn lease(pool: &Arc<dyn MemoryPool>) -> datafusion::error::Result<PooledInitializedU64> {
    PooledInitializedU64::try_take(RegionDepot::governing(pool), 64 << 10, "t1", pool)
}

/// Caches one MiB under `name` and returns the shared handle.
fn cache_range(storage: &BifrostStorage, name: &str) -> Option<Bytes> {
    let ranges = storage.data_cache()?;
    let path = Path::from(name);
    let _ = ranges.put(&path, 0..MIB as u64, Bytes::from(vec![7; MIB]));
    ranges.get(&path, &(0..MIB as u64))
}

/// Shutdown frees parked depot buffers and released cache entries, leaving
/// no root reservation.
///
/// # Errors
/// Returns an error when fixture setup or a snapshot fails.
///
/// # Panics
/// Panics when nothing was parked or cached before retirement, or any byte
/// survives it.
#[test]
fn reset_1a_shutdown_reclaims_idle_depots() -> TestResult {
    let root = tempfile::tempdir()?;
    let oracle = OracleResources::for_test();
    let storage = storage(&oracle, root.path())?;
    let query =
        oracle.try_acquire_query(OracleResourceRequest::for_class(QueryClass::Interactive, 1))?;
    drop(lease(query.execution().memory_pool())?);
    drop(cache_range(&storage, "tenant/spans/a.vortex"));
    drop(query);

    let before = oracle.settlement()?;
    assert!(before.parked_bytes > 0, "the released T1 buffer parks");
    assert_eq!(before.root_reserved_bytes, before.parked_bytes);
    assert!(before.cached_bytes >= MIB, "the range stays cached");

    oracle.retire(&storage);
    assert_eq!(oracle.settlement()?, OracleSettlementSample::default());
    Ok(())
}

/// A Forge reservation in the shared root never hides an Oracle cache
/// charge or reads as Oracle query memory: each figure comes from its own
/// owner.
///
/// # Errors
/// Returns an error when fixture setup, the Forge growth, or a snapshot
/// fails.
///
/// # Panics
/// Panics when Forge bytes leak into an Oracle field or mask its cache.
#[test]
fn reset_1a_settlement_attributes_each_owner() -> TestResult {
    let root = tempfile::tempdir()?;
    let roles = crate::resources::BifrostRuntimeResources::composed_for_test(
        1 << 30,
        1 << 30,
        [
            crate::resources::BifrostRole::Oracle,
            crate::resources::BifrostRole::Forge,
        ],
    );
    let (oracle, forge) = (
        roles.oracle().ok_or("Oracle role")?,
        roles.forge().ok_or("Forge role")?,
    );
    let storage = storage(&oracle, root.path())?;
    let pool = forge.rewrite_memory_pool();
    let rewrite =
        datafusion::execution::memory_pool::MemoryConsumer::new("rewrite").register(&pool);
    rewrite.try_grow(8 * MIB)?;
    drop(cache_range(&storage, "tenant/spans/a.vortex"));

    let sample = oracle.settlement()?;
    assert_eq!((sample.query_bytes, sample.parked_bytes), (0, 0));
    assert!(
        sample.cached_bytes >= MIB,
        "Forge bytes mask no cache charge"
    );
    assert!(
        sample.cached_bytes < 8 * MIB,
        "Forge bytes are not cache bytes"
    );
    assert!(sample.root_reserved_bytes >= 8 * MIB, "the root is shared");
    drop(rewrite);
    oracle.retire(&storage);
    assert_eq!(oracle.settlement()?, OracleSettlementSample::default());
    Ok(())
}

/// A buffer or cached range a borrower still holds keeps its charge through
/// shutdown, and its last drop returns every byte instead of re-parking or
/// re-caching it.
///
/// # Errors
/// Returns an error when fixture setup or a snapshot fails.
///
/// # Panics
/// Panics when a held borrow reads as settled, or its drop leaves a residual.
#[test]
fn reset_1a_shutdown_rejects_live_borrower() -> TestResult {
    let root = tempfile::tempdir()?;
    let oracle = OracleResources::for_test();
    let storage = storage(&oracle, root.path())?;
    let query =
        oracle.try_acquire_query(OracleResourceRequest::for_class(QueryClass::Interactive, 1))?;
    let buffer = lease(query.execution().memory_pool())?;
    let range = cache_range(&storage, "tenant/spans/a.vortex").ok_or("range cached")?;

    oracle.retire(&storage);
    let held = oracle.settlement()?;
    assert!(
        held.query_bytes > 0,
        "a live buffer is not a clean settlement"
    );
    assert!(
        held.pinned_bytes >= MIB,
        "a held range is an outstanding pin, not a clean settlement"
    );
    assert_eq!((held.parked_bytes, held.cached_bytes), (0, 0));

    drop(buffer);
    drop(query);
    drop(range);
    assert_eq!(oracle.settlement()?, OracleSettlementSample::default());
    Ok(())
}

/// A real query parked on IO that never completes observes cancellation
/// while its owner retires concurrently, exits, and returns every charge
/// without refilling a retired cache.
///
/// # Errors
/// Returns an error when fixture setup, the warm scan, or a snapshot fails.
///
/// # Panics
/// Panics when the parked query holds nothing, survives cancellation, or a
/// charge survives its exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_1a_cancellation_drains_workers() -> TestResult {
    let (ready, (release, gate)) = (Arc::new(Notify::new()), watch::channel(false));
    let parked = Arc::clone(&ready);
    let warehouse = Warehouse::open(move |inner| {
        Arc::new(
            ControlledObjectStore::with_overlap_barrier(inner, 0)
                .with_park_gate(1, parked, gate)
                .with_bypass_path(WARM),
        )
    })?;
    let (warm, blocked) = (
        warehouse.write(WARM).await?,
        warehouse.write(BLOCKED).await?,
    );
    assert_eq!(
        warehouse.scan(WARM, warm, CancellationToken::new()).await?,
        ROWS
    );
    let cancel = CancellationToken::new();
    let mut query = tokio::spawn({
        let (warehouse, cancel) = (Arc::clone(&warehouse), cancel.clone());
        async move { warehouse.scan(BLOCKED, blocked, cancel).await }
    });
    await_parked(&ready, &mut query, &release).await;
    assert_eq!(
        warehouse.oracle.live_slot_units(),
        1,
        "the parked query is live"
    );
    assert!(
        warehouse.oracle.settlement()?.cached_bytes > 0,
        "the warm scan left cache charges to settle"
    );

    cancel.cancel();
    warehouse.retire();
    let exited = tokio::time::timeout(PARK_WAIT / 6, query).await;
    let _ = release.send(true);
    assert!(exited??.is_err(), "the cancelled query fails");
    assert_eq!(warehouse.oracle.live_slot_units(), 0);
    warehouse.store.storage().sweep_released_footers();
    assert_eq!(
        warehouse.oracle.settlement()?,
        OracleSettlementSample::default()
    );
    Ok(())
}

/// A real query paused after reserving its prepared-index build while its
/// owner retires publishes nothing when resumed: the late index and opened
/// file return uncached, and every charge settles once the query exits.
///
/// # Errors
/// Returns an error when fixture setup, the scan, or a snapshot fails, or
/// the build never reaches its pause.
///
/// # Panics
/// Panics when the paused build holds no reservation, the resumed query
/// fails, or a late publication leaves a charge behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_1a_retirement_fences_outstanding_fill() -> TestResult {
    let warehouse = Warehouse::open(|inner| inner)?;
    let size = warehouse.write(WARM).await?;
    let storage = warehouse.store.storage();
    let files = storage.immutable_file_cache().ok_or("file cache")?;
    let pause = TestFlightPause::new();
    files.set_prepared_index_pause(Some(Arc::clone(&pause)));
    let query = tokio::spawn({
        let warehouse = Arc::clone(&warehouse);
        async move { warehouse.scan(WARM, size, CancellationToken::new()).await }
    });
    tokio::time::timeout(PARK_WAIT, pause.wait_leader_entered()).await?;
    assert!(
        files.accounted_bytes().1 > 0,
        "the paused build holds its reservation"
    );

    warehouse.retire();
    pause.release();
    assert_eq!(query.await??, ROWS, "the resumed query reads uncached");
    assert_eq!(
        files.accounted_bytes(),
        (0, 0),
        "the late index never publishes"
    );
    storage.sweep_released_footers();
    assert_eq!(
        warehouse.oracle.settlement()?,
        OracleSettlementSample::default()
    );
    Ok(())
}

/// Retiring one owner leaves a second owner's caches resident and readable,
/// while the retired owner refuses every late insert, slice coordinate, and
/// decode-depot reactivation.
///
/// # Errors
/// Returns an error when fixture setup or a snapshot fails.
///
/// # Panics
/// Panics when retirement reaches the surviving owner, or a retired cache
/// accepts a late insert.
#[test]
fn reset_1a_cache_owner_isolation() -> TestResult {
    let (root_a, root_b) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let (first, second) = (OracleResources::for_test(), OracleResources::for_test());
    let (retiring, surviving) = (
        storage(&first, root_a.path())?,
        storage(&second, root_b.path())?,
    );
    drop(cache_range(&retiring, "tenant/spans/a.vortex"));
    drop(cache_range(&surviving, "tenant/spans/a.vortex"));
    let resident = second.settlement()?;
    let (depot, dicts) = (
        first.metadata().decode_depot(),
        retiring.decoded_onpair_cache().ok_or("decoded cache")?,
    );
    let slice = (ObjectIdentity::from_path("tenant/spans/a.vortex", None), 7);
    depot.activate();
    dicts.register_dict_slices(&[(slice, (1, 0))]);
    assert!(first.settlement()?.allocator_committed_bytes > 0);

    first.retire(&retiring);
    assert_eq!(first.settlement()?, OracleSettlementSample::default());
    assert!(dicts.lookup_dict_slice(slice.0, slice.1).is_none());
    depot.activate();
    dicts.register_dict_slices(&[(slice, (1, 0))]);
    assert!(
        cache_range(&retiring, "tenant/spans/late.vortex").is_none(),
        "a retired range cache refuses a late insert"
    );
    assert!(
        dicts.lookup_dict_slice(slice.0, slice.1).is_none(),
        "a retired coordinate map refuses a late registration"
    );
    assert_eq!(
        first.settlement()?,
        OracleSettlementSample::default(),
        "a retired decode depot refuses reactivation"
    );

    let ranges = surviving.data_cache().ok_or("range cache")?;
    let read = ranges.get(&Path::from("tenant/spans/a.vortex"), &(0..MIB as u64));
    assert_eq!(
        read.map(|bytes| bytes.len()),
        Some(MIB),
        "the survivor reads its range"
    );
    assert_eq!(second.settlement()?, resident);

    second.retire(&surviving);
    assert_eq!(second.settlement()?, OracleSettlementSample::default());
    Ok(())
}

/// Repeating one real query reuses the caches its first pass filled, so
/// residency stops growing after that pass and teardown releases all of it.
///
/// # Errors
/// Returns an error when fixture setup, a scan, or a snapshot fails.
///
/// # Panics
/// Panics when a settled query holds bytes, residency grows across
/// repetitions, or any byte survives teardown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1a_repeated_suite_settles() -> TestResult {
    let warehouse = Warehouse::open(|inner| inner)?;
    let size = warehouse.write(WARM).await?;
    let mut steady = None;
    for pass in 0..5 {
        let rows = warehouse.scan(WARM, size, CancellationToken::new()).await?;
        assert_eq!(rows, ROWS, "pass {pass} reads every row");
        let sample = warehouse.oracle.settlement()?;
        assert_eq!(
            sample.query_bytes, 0,
            "pass {pass}: a settled query holds nothing"
        );
        assert!(sample.cached_bytes > 0, "pass {pass}: the scan is cached");
        if pass > 0 {
            assert_eq!(
                *steady.get_or_insert(sample),
                sample,
                "pass {pass}: residency is bounded"
            );
        }
    }

    warehouse.retire();
    warehouse.store.storage().sweep_released_footers();
    assert_eq!(
        warehouse.oracle.settlement()?,
        OracleSettlementSample::default()
    );
    Ok(())
}

/// Steady-state grow/shrink cycles on an Oracle query pool allocate
/// nothing while a metrics recorder is installed.
///
/// # Panics
///
/// Panics when the counting allocator is inactive, growth is refused, or
/// any cycle allocates.
#[test]
fn oracle_memory_transitions_allocate_nothing() {
    use datafusion::execution::memory_pool::MemoryConsumer;

    use super::test_support::count_thread_allocation_stats;
    use crate::resources::{BifrostRole, BifrostRuntimeResources};

    let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
    assert!(control.total_calls() >= 1);
    assert!(control.allocated_bytes >= 4096);

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let roles =
            BifrostRuntimeResources::composed_for_test(768 << 20, 512 << 20, [BifrostRole::Oracle]);
        let oracle = roles.oracle().expect("Oracle capability");
        let query = oracle
            .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Interactive, 8))
            .expect("query owner");
        let pool = Arc::clone(query.execution().memory_pool());
        let bytes = MemoryConsumer::new("steady-transitions").register(&pool);
        bytes.try_grow(1).expect("floor");
        bytes.try_grow(64).expect("warm grow");
        bytes.shrink(64);

        let ((), stats) = count_thread_allocation_stats(|| {
            for _ in 0..65_536 {
                bytes.try_grow(64).expect("funded growth");
                bytes.shrink(64);
            }
        });
        assert_eq!(stats.total_calls(), 0);
        assert_eq!(stats.allocated_bytes + stats.reallocated_bytes, 0);
        assert_eq!(pool.reserved(), 1);
    });
}
