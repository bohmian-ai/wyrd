use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use arrow::array::{Float64Array, Int8Array, Int64Array, StringArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::object_store::ObjectStoreUrl;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{
    GreedyMemoryPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::SessionConfig;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use tokio::sync::Notify;
use vortex_datafusion::{VortexSource, VortexTableOptions};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::*;
use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
use crate::oracle::fused::spec::ScalarAggKind;
use crate::oracle::fused::test_support::ControlledObjectStore;
use crate::oracle::vortex_scan::oracle_vortex_session;
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

/// Test [`MemoryPool`] wrapper that records worker shrink events and any
/// post-shrink regrow events to verify high-water headroom retention (zero
/// intermediate shrink/reacquire across repeated `> 1 MiB` spans).
#[derive(Debug)]
struct ShrinkTrackingPool {
    inner: GreedyMemoryPool,
    peak_reserved: AtomicUsize,
    worker_shrinks: AtomicUsize,
    worker_grows_after_shrink: AtomicUsize,
}

impl ShrinkTrackingPool {
    /// Creates a new tracking pool capped at `limit` bytes.
    fn new(limit: usize) -> Self {
        Self {
            inner: GreedyMemoryPool::new(limit),
            peak_reserved: AtomicUsize::new(0),
            worker_shrinks: AtomicUsize::new(0),
            worker_grows_after_shrink: AtomicUsize::new(0),
        }
    }

    /// Returns the peak reserved bytes observed across this pool's lifetime.
    fn peak_reserved(&self) -> usize {
        self.peak_reserved.load(Ordering::SeqCst)
    }

    /// Returns the number of nonzero shrink calls issued by scalar workers.
    fn worker_shrinks(&self) -> usize {
        self.worker_shrinks.load(Ordering::SeqCst)
    }

    /// Returns the number of worker growth calls that occurred after any
    /// worker shrink (must be `0` when high-water headroom is retained
    /// until teardown).
    fn worker_grows_after_shrink(&self) -> usize {
        self.worker_grows_after_shrink.load(Ordering::SeqCst)
    }
}

impl fmt::Display for ShrinkTrackingPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "ShrinkTrackingPool({})", self.inner)
    }
}

impl MemoryPool for ShrinkTrackingPool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.peak_reserved
            .fetch_max(self.inner.reserved(), Ordering::SeqCst);
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        if shrink > 0
            && reservation
                .consumer()
                .name()
                .starts_with("FusedScalarAggregateExec[worker:")
        {
            self.worker_shrinks.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        if additional > 0
            && reservation
                .consumer()
                .name()
                .starts_with("FusedScalarAggregateExec[worker:")
            && self.worker_shrinks.load(Ordering::SeqCst) > 0
        {
            self.worker_grows_after_shrink
                .fetch_add(1, Ordering::SeqCst);
        }
        self.inner.try_grow(reservation, additional)?;
        self.peak_reserved
            .fetch_max(self.inner.reserved(), Ordering::SeqCst);
        Ok(())
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

/// Returns the standard two-column `(wyrd_ingested_at, val: Int8)` schema
/// shared across scalar aggregate unit tests.
fn test_ts_val_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("val", DataType::Int8, false),
    ]))
}

/// Builds a [`TaskContext`] backed by `pool` and `target_partitions` with
/// `store` registered at `url`.
///
/// # Panics
///
/// Panics if `RuntimeEnvBuilder` fails or `url` cannot be parsed as an
/// [`ObjectStoreUrl`].
fn build_test_task_ctx(
    url: &str,
    store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> Arc<TaskContext> {
    let runtime_env = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(pool)
            .build()
            .expect("runtime env"),
    );
    runtime_env.register_object_store(ObjectStoreUrl::parse(url).expect("url").as_ref(), store);
    Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(target_partitions))
            .with_runtime(runtime_env),
    )
}

/// Extracts row `0` from an [`Int64Array`] column at `idx`.
///
/// # Panics
///
/// Panics if column `idx` is missing, has a different Arrow type, or is empty.
fn col_i64(batch: &RecordBatch, idx: usize) -> i64 {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("Int64Array column")
        .value(0)
}

/// Extracts row `0` from an [`Int8Array`] column at `idx`.
///
/// # Panics
///
/// Panics if column `idx` is missing, has a different Arrow type, or is empty.
fn col_i8(batch: &RecordBatch, idx: usize) -> i8 {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<Int8Array>()
        .expect("Int8Array column")
        .value(0)
}

/// Extracts row `0` from a [`UInt64Array`] column at `idx`.
///
/// # Panics
///
/// Panics if column `idx` is missing, has a different Arrow type, or is empty.
fn col_u64(batch: &RecordBatch, idx: usize) -> u64 {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .expect("UInt64Array column")
        .value(0)
}

/// Extracts row `0` from a [`Float64Array`] column at `idx`.
///
/// # Panics
///
/// Panics if column `idx` is missing, has a different Arrow type, or is empty.
fn col_f64(batch: &RecordBatch, idx: usize) -> f64 {
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("Float64Array column")
        .value(0)
}

/// Sums the metric named `name` on `exec`, defaulting to `0` when absent.
///
/// # Panics
///
/// Panics if `exec.metrics()` returns `None`.
fn metric_usize(exec: &FusedScalarAggregateExec, name: &str) -> usize {
    exec.metrics()
        .expect("metrics")
        .sum_by_name(name)
        .map_or(0, |v| v.as_usize())
}

/// Writes a compact Vortex file containing `count` rows of `(wyrd_ingested_at, val: Int8)`
/// encoded via FastLanes (eligible for [`vortex::encodings::fastlanes::PreparedPrimitive`])
/// and returns `(raw_bytes, sum, min, max)`.
///
/// # Panics
///
/// Panics if the test fixture batch or Vortex writer fails.
fn make_test_vortex_bytes(
    tenant: DataTenantId,
    schema: &Arc<Schema>,
    base_val: i8,
    count: usize,
) -> (Bytes, i64, i8, i8) {
    let ts: Vec<i64> = (0..count)
        .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("index fits i64"))
        .collect();
    let vals: Vec<i8> = (0..count)
        .map(|i| base_val + i8::try_from(i % 24).expect("fits i8"))
        .collect();
    let sum: i64 = vals.iter().map(|&v| i64::from(v)).sum();
    let min_v = vals.iter().copied().min().unwrap_or(i8::MAX);
    let max_v = vals.iter().copied().max().unwrap_or(i8::MIN);
    let batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(arrow::array::TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int8Array::from(vals)),
        ],
    )
    .expect("build batch");
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        schema,
        "scalar-exec-unit",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open writer");
    writer.write(&batch).expect("write batch");
    let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
    (Bytes::from(raw), sum, min_v, max_v)
}

/// Constructs a [`FusedScalarAggregateExec`] computing `COUNT(*)`, `SUM(val)`,
/// `AVG(val)`, `MIN(val)`, and `MAX(val)` over `file_groups` in `output_mode`.
///
/// # Panics
///
/// Panics if the static test object-store URL fails to parse.
fn build_scalar_exec(
    table_schema: Arc<Schema>,
    file_groups: Vec<FileGroup>,
    output_mode: AggregateOutputMode,
) -> Arc<FusedScalarAggregateExec> {
    let mut options = VortexTableOptions::default();
    options.scan_v2 = true;
    let vortex_source = Arc::new(
        VortexSource::new(Arc::clone(&table_schema).into(), oracle_vortex_session())
            .with_options(options)
            .with_projection_pushdown(true),
    );
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://scalar-test").expect("parse url"),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(file_groups)
    .build();

    let aggs = vec![
        ScalarAggKind::CountStar,
        ScalarAggKind::Sum {
            col_idx: 0,
            input_type: DataType::Int8,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        ScalarAggKind::Avg {
            col_idx: 0,
            input_type: DataType::Int8,
            input_nullable: false,
        },
        ScalarAggKind::Min {
            col_idx: 0,
            data_type: DataType::Int8,
            input_nullable: false,
        },
        ScalarAggKind::Max {
            col_idx: 0,
            data_type: DataType::Int8,
            input_nullable: false,
        },
    ];
    let output_schema = match output_mode {
        AggregateOutputMode::Partial => Arc::new(Schema::new(vec![
            Field::new("count_star", DataType::Int64, false),
            Field::new("sum", DataType::Int64, true),
            Field::new("avg_count", DataType::UInt64, true),
            Field::new("avg_sum", DataType::Float64, true),
            Field::new("min", DataType::Int8, true),
            Field::new("max", DataType::Int8, true),
        ])),
        AggregateOutputMode::Single | AggregateOutputMode::Final => Arc::new(Schema::new(vec![
            Field::new("count_star", DataType::Int64, false),
            Field::new("sum", DataType::Int64, true),
            Field::new("avg", DataType::Float64, true),
            Field::new("min", DataType::Int8, true),
            Field::new("max", DataType::Int8, true),
        ])),
    };
    // Tests built via `build_scalar_exec` exercise the parallel tile-decode
    // worker path (overlap barriers, `prepared_tiles_consumed`, worker
    // scratch reservations, and sibling abort/drop). Mark `has_filter: true`
    // so they bypass the unfiltered `Zoned` summary fast path; dedicated
    // `Zoned` summary tests cover `has_filter: false` and `WHERE col <> 0`.
    Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        vortex_source,
        file_scan_config,
        needed_scan_cols: vec![1],
        col_to_aggs: vec![vec![1, 2, 3, 4]],
        aggs,
        output_schema,
        output_mode,
        has_filter: true,
    }))
}

/// Verifies that `scoped_file_scan_config` restricts `Partial` mode to the
/// requested file group while preserving original `group_idx` values for
/// [`MorselScheduler`].
///
/// # Panics
///
/// Panics if morsel counts or `group_idx` assignments deviate from expected.
#[test]
fn scoped_file_scan_config_restricts_morsels_to_partial_partition_and_preserves_group_idx() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, false)]));
    let source = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        oracle_vortex_session(),
    ));
    let cfg = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://morsel-scope").expect("parse url"),
        source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![
        FileGroup::new(vec![PartitionedFile::new("g0_small.vortex", 16 * 1024)]),
        FileGroup::new(vec![PartitionedFile::new(
            "g1_large.vortex",
            32 * 1024 * 1024,
        )]),
    ])
    .build();

    for (group, size) in [(0, 16 * 1024), (1, 32 * 1024 * 1024)] {
        let scoped = scoped_file_scan_config(&cfg, Some(group));
        let scheduler = MorselScheduler::new(scoped.as_ref(), 8);
        let mut cursor = 0;
        for worker in (0..8).cycle().take(32) {
            let morsel = scheduler
                .next_for_worker(worker)
                .expect("width-sized claim");
            assert_eq!(morsel.group_idx, group);
            let range = morsel.file.range.expect("byte range");
            assert_eq!(range.start, cursor);
            assert!(range.end > range.start);
            cursor = range.end;
        }
        assert_eq!(cursor, size);
        assert!(scheduler.next_for_worker(0).is_none());
    }
}

/// Writes `file_count` compact Vortex files (`2,500` rows each) into `store`
/// starting at `start_idx` and returns `(files, sum, min, max)`.
///
/// # Panics
///
/// Panics if file generation or object-store writes fail.
async fn put_parity_file_group(
    store: &InMemory,
    tenant: DataTenantId,
    schema: &Arc<Schema>,
    start_idx: usize,
    file_count: usize,
) -> (Vec<PartitionedFile>, i64, i8, i8) {
    let mut files = Vec::with_capacity(file_count);
    let mut group_sum = 0_i64;
    let mut group_min = i8::MAX;
    let mut group_max = i8::MIN;
    for idx in start_idx..(start_idx + file_count) {
        let base = i8::try_from(idx * 25 + 1).expect("fits i8");
        let (raw, file_sum, file_min, file_max) =
            make_test_vortex_bytes(tenant, schema, base, 2_500);
        let path = format!("tenant/f{idx}.vortex");
        store
            .put(&ObjectPath::from(path.as_str()), raw.clone().into())
            .await
            .expect("put file");
        files.push(PartitionedFile::new(path, raw.len() as u64));
        group_sum += file_sum;
        group_min = group_min.min(file_min);
        group_max = group_max.max(file_max);
    }
    (files, group_sum, group_min, group_max)
}

/// Runs `Single` mode at `width` target partitions and asserts exact aggregate
/// parity, prepared-tile metrics, concurrent worker overlap, and zero pool
/// settlement.
///
/// # Panics
///
/// Panics if any aggregate column, work counter, overlap barrier, or memory
/// settlement invariant fails.
async fn assert_single_mode_width_parity(
    backing: &Arc<InMemory>,
    schema: &Arc<Schema>,
    file_groups: Vec<FileGroup>,
    width: usize,
    expected: (i64, i8, i8),
) {
    let (expected_total_sum, expected_min, expected_max) = expected;
    let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(backing) as Arc<dyn ObjectStore>,
        width,
    ));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        width,
    );
    let exec_single =
        build_scalar_exec(Arc::clone(schema), file_groups, AggregateOutputMode::Single);
    let batches = collect(Arc::clone(&exec_single) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("single mode collect");
    assert_eq!(batches.len(), 1);
    let b = &batches[0];
    assert_eq!(col_i64(b, 0), 10_000);
    assert_eq!(col_i64(b, 1), expected_total_sum);
    assert!((col_f64(b, 2) - (expected_total_sum as f64 / 10_000.0)).abs() < 1e-9);
    assert_eq!(col_i8(b, 3), expected_min);
    assert_eq!(col_i8(b, 4), expected_max);

    let prepared_tiles = metric_usize(&exec_single, PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = metric_usize(&exec_single, GENERIC_DECODE_SPANS_METRIC);
    assert!(
        prepared_tiles > 0,
        "width={width}: expected prepared_tiles_consumed > 0, got {prepared_tiles}"
    );
    assert_eq!(
        generic_spans, 0,
        "width={width}: expected generic_decode_spans == 0, got {generic_spans}"
    );
    if width >= 2 {
        assert!(
            store.peak_active() >= 2,
            "width={width}: expected >= 2 overlapping active worker reads, got {}",
            store.peak_active()
        );
    }
    assert_eq!(pool.reserved(), 0, "width={width}: pool must settle to 0");
}

/// Executes `Partial` mode on partition `1` with a 2-worker overlap barrier and
/// checks all 6 intermediate state columns plus output reservation retention
/// until stream completion.
///
/// # Panics
///
/// Panics if worker overlap, any partial column, or reservation retention fails.
async fn assert_partial_partition_one_parity(
    backing: &Arc<InMemory>,
    schema: &Arc<Schema>,
    file_groups: Vec<FileGroup>,
    expected_g1: (i64, i8, i8),
) {
    let (expected_g1_sum, expected_g1_min, expected_g1_max) = expected_g1;
    let partial_store = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(backing) as Arc<dyn ObjectStore>,
        2,
    ));
    let partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let partial_ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(&partial_store) as Arc<dyn ObjectStore>,
        Arc::clone(&partial_pool),
        4,
    );
    let exec_partial = build_scalar_exec(
        Arc::clone(schema),
        file_groups,
        AggregateOutputMode::Partial,
    );
    let mut p1_stream = exec_partial
        .execute(1, partial_ctx)
        .expect("execute partition 1");
    let p1_batch = p1_stream
        .next()
        .await
        .expect("partition 1 batch")
        .expect("partition 1 ok");
    assert!(
        partial_store.peak_active() >= 2,
        "Partial mode with 2 files must overlap >= 2 workers, got {}",
        partial_store.peak_active()
    );
    assert_eq!(col_i64(&p1_batch, 0), 5_000);
    assert_eq!(col_i64(&p1_batch, 1), expected_g1_sum);
    assert_eq!(col_u64(&p1_batch, 2), 5_000);
    assert!((col_f64(&p1_batch, 3) - expected_g1_sum as f64).abs() < 1e-9);
    assert_eq!(col_i8(&p1_batch, 4), expected_g1_min);
    assert_eq!(col_i8(&p1_batch, 5), expected_g1_max);
    assert_eq!(
        partial_pool.reserved(),
        p1_batch.get_array_memory_size(),
        "output batch reservation must remain retained while partial stream is live"
    );
    assert!(
        p1_stream.next().await.is_none(),
        "partial scalar stream must complete after single row"
    );
    assert_eq!(
        partial_pool.reserved(),
        0,
        "pool must settle to 0 after partial stream completion"
    );
}

/// Verifies that a 1 KiB [`MemoryPool`] refuses `Single`-mode scalar execution
/// before scratch allocation and settles to zero reserved bytes.
///
/// # Panics
///
/// Panics if execution succeeds, returns a non-OOM error, or leaks memory.
async fn assert_tight_pool_refuses_scalar_exec(
    backing: Arc<InMemory>,
    schema: Arc<Schema>,
    file_groups: Vec<FileGroup>,
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let tight_ctx = build_test_task_ctx(
        "memory://scalar-test",
        backing as Arc<dyn ObjectStore>,
        Arc::clone(&tight_pool),
        4,
    );
    let exec_tight = build_scalar_exec(schema, file_groups, AggregateOutputMode::Single);
    let err = collect(exec_tight as Arc<dyn ExecutionPlan>, tight_ctx)
        .await
        .expect_err("tight pool must refuse before allocation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(tight_pool.reserved(), 0, "tight pool must settle to 0");
}

/// Proves Class B (width invariance across `W = 1, 2, 4` and deterministic
/// live worker overlap via a 2-worker barrier in both `Single` and `Partial`
/// modes, checking all `Partial` state columns), Class C
/// (`prepared_tiles_consumed > 0 && generic_decode_spans == 0`), and Class D
/// (tight `MemoryPool` pre-admission refusal and zero settlement).
///
/// # Panics
///
/// Panics if any aggregate column, concurrency barrier, work counter, or
/// memory-pool invariant fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_multi_morsel_single_and_partial_modes_preserve_exact_parity() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let tenant = DataTenantId::new_v7();
    let schema = test_ts_val_schema();
    let backing = Arc::new(InMemory::new());

    // 4 files across 2 file groups (2 files per group), 2,500 rows each = 10,000 rows total.
    let (group0_files, g0_sum, g0_min, g0_max) =
        put_parity_file_group(&backing, tenant, &schema, 0, 2).await;
    let (group1_files, g1_sum, g1_min, g1_max) =
        put_parity_file_group(&backing, tenant, &schema, 2, 2).await;
    let expected_total = (g0_sum + g1_sum, g0_min.min(g1_min), g0_max.max(g1_max));
    let expected_g1 = (g1_sum, g1_min, g1_max);

    for width in [1_usize, 2, 4] {
        assert_single_mode_width_parity(
            &backing,
            &schema,
            vec![
                FileGroup::new(group0_files.clone()),
                FileGroup::new(group1_files.clone()),
            ],
            width,
            expected_total,
        )
        .await;
    }

    assert_partial_partition_one_parity(
        &backing,
        &schema,
        vec![
            FileGroup::new(group0_files.clone()),
            FileGroup::new(group1_files.clone()),
        ],
        expected_g1,
    )
    .await;

    assert_tight_pool_refuses_scalar_exec(
        backing,
        schema,
        vec![FileGroup::new(group0_files), FileGroup::new(group1_files)],
    )
    .await;
}

/// Writes four Vortex files each decoding a `> 1.5 MiB` UTF-8 Arrow string
/// span into `store` and returns their [`PartitionedFile`] descriptors.
///
/// # Panics
///
/// Panics if batch construction, Vortex writing, or object-store puts fail.
async fn write_large_utf8_vortex_files(
    store: &InMemory,
    tenant: DataTenantId,
    schema: &Arc<Schema>,
) -> Vec<PartitionedFile> {
    let mut files = Vec::new();
    let payload = "x".repeat(4 * 1024);
    for idx in 0..4_usize {
        let n = 400_usize;
        let ts: Vec<i64> = (0..n)
            .map(|i| 1_700_000_000_000_000 + i64::try_from(idx * n + i).expect("index fits i64"))
            .collect();
        let strings: Vec<String> = (0..n).map(|i| format!("{idx}_{i:04}_{payload}")).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(arrow::array::TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(StringArray::from(strings)),
            ],
        )
        .expect("build string batch");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            schema,
            "scalar-headroom-test",
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open writer");
        writer.write(&batch).expect("write batch");
        let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
        let path = format!("tenant/large_{idx}.vortex");
        store
            .put(
                &ObjectPath::from(path.as_str()),
                Bytes::from(raw.clone()).into(),
            )
            .await
            .expect("put file");
        files.push(PartitionedFile::new(path, raw.len() as u64));
    }
    files
}

/// Builds a `Single`-mode [`FusedScalarAggregateExec`] computing `MIN(s)` and
/// `MAX(s)` over UTF-8 files to exercise generic fallback span headroom.
///
/// # Panics
///
/// Panics if the static test object-store URL fails to parse.
fn build_utf8_min_max_exec(
    str_schema: Arc<Schema>,
    files: Vec<PartitionedFile>,
) -> Arc<FusedScalarAggregateExec> {
    let mut options = VortexTableOptions::default();
    options.scan_v2 = true;
    let vortex_source = Arc::new(
        VortexSource::new(Arc::clone(&str_schema).into(), oracle_vortex_session())
            .with_options(options)
            .with_projection_pushdown(true),
    );
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://scalar-test").expect("parse url"),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(files)])
    .build();
    Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        vortex_source,
        file_scan_config,
        needed_scan_cols: vec![1],
        col_to_aggs: vec![vec![0, 1]],
        aggs: vec![
            ScalarAggKind::MinBytes {
                col_idx: 0,
                data_type: DataType::Utf8,
            },
            ScalarAggKind::MaxBytes {
                col_idx: 0,
                data_type: DataType::Utf8,
            },
        ],
        output_schema: Arc::new(Schema::new(vec![
            Field::new("min_s", DataType::Utf8, true),
            Field::new("max_s", DataType::Utf8, true),
        ])),
        output_mode: AggregateOutputMode::Single,
        has_filter: false,
    }))
}

/// Proves Class D high-water headroom retention across repeated `> 1 MiB`
/// fallback spans on a single worker: zero intermediate shrink/reacquire
/// occurs between spans, leaving only the single teardown shrink when the
/// worker drops scratch.
///
/// # Panics
///
/// Panics if more than one worker shrink occurs or if the pool does not
/// settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_spans_retain_high_water_headroom_without_intermediate_shrinks() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let tenant = DataTenantId::new_v7();
    let str_schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("s", DataType::Utf8, false),
    ]));
    let store = Arc::new(InMemory::new());
    // Four files each decoding a > 1.5 MiB Arrow string span (above 1 MiB MEMORY_SYNC_GRANULARITY).
    let files = write_large_utf8_vortex_files(&store, tenant, &str_schema).await;
    let exec = build_utf8_min_max_exec(str_schema, files);

    let tracking_pool = Arc::new(ShrinkTrackingPool::new(64 * 1024 * 1024));
    let pool: Arc<dyn MemoryPool> = Arc::clone(&tracking_pool) as Arc<dyn MemoryPool>;
    let task_ctx = build_test_task_ctx(
        "memory://scalar-test",
        store as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        1,
    );

    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect large spans");
    assert_eq!(batches.len(), 1);
    let generic_spans = metric_usize(&exec, GENERIC_DECODE_SPANS_METRIC);
    assert_eq!(
        generic_spans, 4,
        "expected all 4 >1.5 MiB fallback spans to be consumed, got {generic_spans}"
    );
    assert!(
        tracking_pool.peak_reserved() > 1_500_000,
        "expected actual consumed fallback spans to exceed 1.5 MiB, got peak={} B",
        tracking_pool.peak_reserved()
    );
    assert_eq!(
        tracking_pool.worker_grows_after_shrink(),
        0,
        "worker must never shrink and reacquire headroom across repeated >1 MiB spans"
    );
    // Exactly 2 shrinks total on teardown: `sync_exact(acc.allocated_bytes())`
    // at worker exit + `MemoryReservation::drop` after emission (zero during scan).
    assert_eq!(
        tracking_pool.worker_shrinks(),
        2,
        "expected only teardown + drop shrinks across 4 repeated >1 MiB spans, got {}",
        tracking_pool.worker_shrinks()
    );
    assert_eq!(pool.reserved(), 0, "pool must settle to 0");
}

/// Writes two 1,024-row Vortex files at `p0` and `p1` into `backing` and
/// returns a single [`FileGroup`] containing both files.
///
/// # Panics
///
/// Panics if file generation or object-store writes fail.
async fn put_two_live_vortex_files(
    backing: &InMemory,
    tenant: DataTenantId,
    schema: &Arc<Schema>,
    p0: &str,
    p1: &str,
) -> Vec<FileGroup> {
    let (raw0, _, _, _) = make_test_vortex_bytes(tenant, schema, 1, 1_024);
    let (raw1, _, _, _) = make_test_vortex_bytes(tenant, schema, 30, 1_024);
    backing
        .put(&ObjectPath::from(p0), raw0.clone().into())
        .await
        .expect("put p0");
    backing
        .put(&ObjectPath::from(p1), raw1.clone().into())
        .await
        .expect("put p1");
    vec![FileGroup::new(vec![
        PartitionedFile::new(p0, raw0.len() as u64),
        PartitionedFile::new(p1, raw1.len() as u64),
    ])]
}

/// Parks two live workers with nonzero charged memory, cancels the bound
/// `CancellationToken`, and asserts prompt cancellation and zero settlement.
///
/// # Panics
///
/// Panics if workers fail to park with live reservations, cancellation does
/// not terminate promptly, or reserved memory leaks.
async fn assert_coordinator_cancel_settles_live_workers(
    backing: &Arc<InMemory>,
    schema: &Arc<Schema>,
    files: Vec<FileGroup>,
) {
    let two_active = Arc::new(Notify::new());
    let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
    let hold_store = Arc::new(
        ControlledObjectStore::with_overlap_barrier(Arc::clone(backing) as Arc<dyn ObjectStore>, 1)
            .with_park_gate(2, Arc::clone(&two_active), release_rx),
    );
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    let cancel_token = grant.cancellation.clone();
    let cancel_ctx = bind_test_session(
        SessionConfig::new().with_target_partitions(2),
        Arc::clone(&cancel_pool),
        grant,
    );
    cancel_ctx.runtime_env().register_object_store(
        ObjectStoreUrl::parse("memory://scalar-test")
            .expect("url")
            .as_ref(),
        Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
    );
    let exec_cancel = build_scalar_exec(Arc::clone(schema), files, AggregateOutputMode::Single);

    let notified = two_active.notified();
    let handle = tokio::spawn(collect(exec_cancel as Arc<dyn ExecutionPlan>, cancel_ctx));
    tokio::time::timeout(Duration::from_secs(5), notified)
        .await
        .expect("two workers must become live");
    assert!(
        cancel_pool.reserved() > 0,
        "live workers must hold nonzero governed memory before cancel"
    );
    cancel_token.cancel();

    let err = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("cancelled query must terminate promptly")
        .expect("join handle ok")
        .expect_err("cancelled query must return error");
    assert!(
        err.to_string().contains("query cancelled"),
        "unexpected cancellation error: {err}"
    );
    assert_eq!(
        cancel_pool.reserved(),
        0,
        "coordinator cancel must settle all worker reservations to 0"
    );
}

/// Injects a worker failure on `fail_path` while a sibling worker is live with
/// charged memory and asserts prompt abort-and-drain with zero settlement.
///
/// # Panics
///
/// Panics if the failure is not propagated, the sibling did not overlap, or
/// memory does not settle to zero.
async fn assert_sibling_error_aborts_and_drains(
    backing: Arc<InMemory>,
    schema: Arc<Schema>,
    files: Vec<FileGroup>,
    fail_path: &str,
) {
    let (_fail_release_tx, fail_release_rx) = tokio::sync::watch::channel(false);
    let fail_store = Arc::new(
        ControlledObjectStore::with_overlap_barrier(backing as Arc<dyn ObjectStore>, 2)
            .with_fail_on_path(fail_path.to_owned())
            .with_park_gate(2, Arc::new(Notify::new()), fail_release_rx),
    );
    let err_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let err_ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(&fail_store) as Arc<dyn ObjectStore>,
        Arc::clone(&err_pool),
        2,
    );
    let exec_err = build_scalar_exec(schema, files, AggregateOutputMode::Single);
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        collect(exec_err as Arc<dyn ExecutionPlan>, err_ctx),
    )
    .await
    .expect("sibling-error query must terminate promptly")
    .expect_err("injected worker failure must fail query");
    assert!(
        err.to_string().contains("injected worker read failure"),
        "unexpected error: {err}"
    );
    assert!(
        fail_store.peak_active() >= 2,
        "sibling worker must have been live concurrently"
    );
    assert_eq!(
        err_pool.reserved(),
        0,
        "abort-and-drain must settle live sibling reservation to 0"
    );
}

/// Proves in-flight coordinator cancellation and sibling-error abort-and-drain:
///
/// 1. Holds two live workers with charged `FusedReservation`s inside active
///    reads, cancels through `FusedScalarAggregateExec::execute`'s bound
///    `CancellationToken`, and asserts terminal cancellation + immediate
///    `0`-byte settlement.
/// 2. Injects a failure in one worker while a sibling worker is live with
///    charged memory, and asserts the coordinator aborts and drains the
///    sibling so memory settles to `0` before returning the error.
///
/// # Panics
///
/// Panics if workers fail to overlap with live charges, if cancellation or
/// error propagation does not fire, or if memory does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coordinator_cancels_and_aborts_live_workers_with_zero_settlement() {
    let tenant = DataTenantId::new_v7();
    let schema = test_ts_val_schema();
    let backing = Arc::new(InMemory::new());
    let p0 = "tenant/live_0.vortex";
    let p1 = "tenant/live_1.vortex";
    let files = put_two_live_vortex_files(&backing, tenant, &schema, p0, p1).await;

    // 1. In-flight coordinator cancellation with >= 2 live workers holding charged memory.
    assert_coordinator_cancel_settles_live_workers(&backing, &schema, files.clone()).await;

    // 2. Sibling-error abort-and-drain: p0 fails while p1 is live with charged memory.
    assert_sibling_error_aborts_and_drains(backing, schema, files, p0).await;
}

/// Writes 4 file groups of 2 Vortex files each (`512` rows per file) into
/// `backing` to exercise execution-wide worker budget sharing in `Partial` mode.
///
/// # Panics
///
/// Panics if file generation or object-store writes fail.
async fn seed_budget_file_groups(
    backing: &InMemory,
    tenant: DataTenantId,
    schema: &Arc<Schema>,
) -> Vec<FileGroup> {
    let mut groups = Vec::with_capacity(4);
    for g in 0..4_usize {
        let mut g_files = Vec::with_capacity(2);
        for f in 0..2_usize {
            let (raw, _, _, _) = make_test_vortex_bytes(tenant, schema, 1, 512);
            let path = format!("tenant/budget_g{g}_f{f}.vortex");
            backing
                .put(&ObjectPath::from(path.as_str()), raw.clone().into())
                .await
                .expect("put file");
            g_files.push(PartitionedFile::new(path, raw.len() as u64));
        }
        groups.push(FileGroup::new(g_files));
    }
    groups
}

/// Verifies that `Partial` mode shares one execution-wide worker budget
/// (`target_partitions`) across partitions rather than multiplying `P x W`,
/// and that empty-input execution pre-admits accumulator bytes before
/// constructing `ScalarAggAccumulator`.
///
/// # Panics
///
/// Panics if concurrent active reads exceed `target_partitions` or if
/// empty-input pre-admission fails to refuse under a 1-byte pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_mode_shares_worker_budget_and_empty_input_pre_admits() {
    let tenant = DataTenantId::new_v7();
    let schema = test_ts_val_schema();
    let backing = Arc::new(InMemory::new());

    // 4 file groups (4 Partial partitions), 2 files per group, target_partitions = 2.
    // Without a shared budget, 4 partitions x 2 workers = 8 concurrent workers.
    // With the shared execution-wide semaphore, peak active must stay <= 2.
    let groups = seed_budget_file_groups(&backing, tenant, &schema).await;

    let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(&backing) as Arc<dyn ObjectStore>,
        1,
    ));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let task_ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        2,
    );
    let exec = build_scalar_exec(Arc::clone(&schema), groups, AggregateOutputMode::Partial);
    let batches = collect(exec as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("partial collect");
    assert_eq!(batches.len(), 4);
    assert!(
        store.peak_active() <= 2,
        "Partial mode must not exceed target_partitions=2 concurrent workers, observed peak_active={}",
        store.peak_active()
    );
    assert_eq!(pool.reserved(), 0);

    // Empty-input pre-admission must refuse before constructing ScalarAggAccumulator
    // under a 1-byte pool and settle to 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1));
    let tiny_env = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&tiny_pool))
            .build()
            .expect("tiny runtime env"),
    );
    let tiny_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(1))
            .with_runtime(tiny_env),
    );
    let empty_exec = build_scalar_exec(schema, vec![], AggregateOutputMode::Single);
    let err = collect(empty_exec as Arc<dyn ExecutionPlan>, tiny_ctx)
        .await
        .expect_err("1-byte pool must refuse empty-input accumulator pre-admission");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Builds a 1,500-row nullable `Int64` sequence with alternating `+/-2^54`
/// cancellation pairs and mixed nulls crossing two 1,024-row tiles.
///
/// # Panics
///
/// Panics if test indices fail to fit in `i64`.
fn build_cancellation_i64_values() -> Vec<Option<i64>> {
    let big = 1_i64 << 54;
    (0..1_500_usize)
        .map(|i| {
            let valid = !(i / 4).is_multiple_of(5);
            valid.then(|| {
                let sign = if (i / 4).is_multiple_of(2) { 1 } else { -1 };
                match i % 4 {
                    0 => sign * big,
                    1 => i64::try_from(i * 3 + 1).expect("fits"),
                    2 => -sign * big,
                    _ => -i64::try_from(i % 7).expect("fits") + 2,
                }
            })
        })
        .collect()
}

/// Computes reference `(count, wrapping_sum, chunk_exact_avg, min, max)` over
/// `opts` using the same 1,024-element chunk summation order as Arrow.
///
/// # Panics
///
/// Panics if `opts` has no non-null values or count overflows `i64`.
fn expected_cancellation_i64_stats(opts: &[Option<i64>]) -> (i64, i64, f64, i64, i64) {
    use arrow::array::Float64Array as ArrowFloat64Array;
    use vortex::encodings::fastlanes::FL_CHUNK_SIZE;

    let expected_cnt = i64::try_from(opts.iter().flatten().count()).expect("fits");
    let expected_sum: i64 = opts
        .iter()
        .flatten()
        .copied()
        .fold(0_i64, i64::wrapping_add);
    let expected_min = opts.iter().flatten().copied().min().expect("non-empty");
    let expected_max = opts.iter().flatten().copied().max().expect("non-empty");
    let expected_fp_sum: f64 = opts
        .chunks(FL_CHUNK_SIZE)
        .map(|chunk| {
            arrow::compute::sum(&ArrowFloat64Array::from(
                chunk
                    .iter()
                    .map(|opt| opt.map(|v| v as f64))
                    .collect::<Vec<_>>(),
            ))
            .unwrap_or(0.0)
        })
        .sum();
    let expected_avg = expected_fp_sum / (expected_cnt as f64);
    (
        expected_cnt,
        expected_sum,
        expected_avg,
        expected_min,
        expected_max,
    )
}

/// Writes `opts` into an uncompressed single-column (`val: Int64`) Vortex file
/// buffer using an empty BtrBlocks compressor strategy.
///
/// # Panics
///
/// Panics if struct-array construction or Vortex writing fails.
async fn write_uncompressed_i64_vortex(opts: &[Option<i64>]) -> Vec<u8> {
    use vortex::array::IntoArray as _;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};

    let prim = vortex::array::arrays::PrimitiveArray::from_option_iter(opts.iter().copied());
    let struct_arr = vortex::array::arrays::StructArray::try_new(
        vortex::dtype::FieldNames::from(["val"]),
        vec![prim.into_array()],
        opts.len(),
        vortex::array::validity::Validity::NonNullable,
    )
    .expect("struct array");
    let vx_session = oracle_vortex_session();
    let strategy = WriteStrategyBuilder::from_session(&vx_session)
        .with_btrblocks_builder(vortex::compressor::BtrBlocksCompressorBuilder::empty())
        .build();
    let mut raw = Vec::new();
    vx_session
        .write_options()
        .with_strategy(strategy)
        .write(&mut raw, struct_arr.into_array().to_array_stream())
        .await
        .expect("write uncompressed primitive vortex file");
    raw
}

/// Builds a `Single`-mode [`FusedScalarAggregateExec`] computing `COUNT`,
/// `SUM`, `AVG`, `MIN`, and `MAX` on nullable `Int64` column `val`.
///
/// # Panics
///
/// Panics if the static test object-store URL fails to parse.
fn build_nullable_i64_scalar_exec(
    schema: Arc<Schema>,
    path: &str,
    file_size: u64,
) -> Arc<FusedScalarAggregateExec> {
    let aggs = vec![
        ScalarAggKind::Count {
            col_idx: 0,
            input_type: DataType::Int64,
        },
        ScalarAggKind::Sum {
            col_idx: 0,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Avg {
            col_idx: 0,
            input_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Min {
            col_idx: 0,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Max {
            col_idx: 0,
            data_type: DataType::Int64,
            input_nullable: true,
        },
    ];
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("cnt", DataType::Int64, false),
        Field::new("sum_v", DataType::Int64, true),
        Field::new("avg_v", DataType::Float64, true),
        Field::new("min_v", DataType::Int64, true),
        Field::new("max_v", DataType::Int64, true),
    ]));
    let vortex_source = Arc::new(
        VortexSource::new(Arc::clone(&schema).into(), oracle_vortex_session())
            .with_options(VortexTableOptions::default()),
    );
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://scalar-test").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        path, file_size,
    )])])
    .build();
    Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
        file_scan_config,
        vortex_source,
        aggs,
        needed_scan_cols: vec![0],
        col_to_aggs: vec![vec![0, 1, 2, 3, 4]],
        output_schema,
        output_mode: AggregateOutputMode::Single,
        // Exercise the uncompressed primitive tile-decode path directly.
        has_filter: true,
    }))
}

/// Proves through the real [`FusedScalarAggregateExec`] production path
/// that uncompressed host-resident nullable `Primitive` `Int64` Vortex
/// files never allocate `PrimitiveTileScratch<i64>` (`19,456` B): worker
/// peak memory on [`crate::oracle::fused::test_support::PeakTrackingPool`]
/// stays strictly below `size_of::<PrimitiveTileScratch<i64>>()`, settles
/// to `0`, reports `prepared_tiles_consumed >= 2` with
/// `generic_decode_spans == 0`, and produces exact `COUNT`/`SUM`/`MIN`/
/// `MAX` plus bit-exact `AVG` (`to_bits()`) on a rounding- and
/// cancellation-sensitive (`+/-2^54`) mixed-validity fixture.
///
/// # Panics
///
/// Panics if tile scratch is eagerly allocated, metrics deviate, or any
/// aggregate disagrees with expected values.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_scalar_exec_uncompressed_primitive_avoids_tile_scratch_allocation() {
    use vortex::encodings::fastlanes::PrimitiveTileScratch;

    use crate::oracle::fused::test_support::PeakTrackingPool;

    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, true)]));

    let opts = build_cancellation_i64_values();
    let (expected_cnt, expected_sum, expected_avg, expected_min, expected_max) =
        expected_cancellation_i64_stats(&opts);
    let raw = write_uncompressed_i64_vortex(&opts).await;
    let file_size = raw.len() as u64;

    let backing = Arc::new(InMemory::new());
    let path = "tenant/uncompressed_i64.vortex";
    backing
        .put(&ObjectPath::from(path), raw.into())
        .await
        .expect("put file");

    let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let pool = Arc::new(PeakTrackingPool::new(inner_pool));
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&pool) as Arc<dyn MemoryPool>;
    let task_ctx = build_test_task_ctx(
        "memory://scalar-test",
        backing as Arc<dyn ObjectStore>,
        pool_dyn,
        1,
    );
    let exec = build_nullable_i64_scalar_exec(schema, path, file_size);

    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect uncompressed primitive scalar exec");
    assert_eq!(batches.len(), 1);
    let rb = &batches[0];
    assert_eq!(col_i64(rb, 0), expected_cnt);
    assert_eq!(col_i64(rb, 1), expected_sum);
    let got_avg = col_f64(rb, 2);
    assert_eq!(
        got_avg.to_bits(),
        expected_avg.to_bits(),
        "production AVG must match bit-exact 4-lane reference: got={got_avg} expected={expected_avg}"
    );
    assert_eq!(col_i64(rb, 3), expected_min);
    assert_eq!(col_i64(rb, 4), expected_max);

    assert!(
        metric_usize(&exec, PREPARED_TILES_CONSUMED_METRIC) >= 2,
        "expected >= 2 borrowed primitive tiles consumed"
    );
    assert_eq!(
        metric_usize(&exec, GENERIC_DECODE_SPANS_METRIC),
        0,
        "uncompressed primitive must not fall back to generic Arrow decode"
    );
    assert!(
        pool.peak_reserved() < size_of::<PrimitiveTileScratch<i64>>(),
        "production FusedScalarAggregateExec must NOT allocate PrimitiveTileScratch<i64> ({} B) for uncompressed primitive input; observed peak_reserved={} B",
        size_of::<PrimitiveTileScratch<i64>>(),
        pool.peak_reserved()
    );
    assert_eq!(pool.reserved(), 0);
}

/// Sizes a pool 1 byte below `MorselScheduler` + seed pre-admission for a
/// 128-file scan and asserts scheduler OOM rejects cleanly before worker start.
///
/// # Panics
///
/// Panics if scheduler footprint is not larger than the worker scratch floor,
/// if execution succeeds, if the wrong consumer fails, or if memory leaks.
async fn assert_scheduler_pre_admission_oom(schema: &Arc<Schema>, store: &Arc<InMemory>) {
    let many_files: Vec<PartitionedFile> = (0..128_usize)
        .map(|i| PartitionedFile::new(format!("tenant/oom_sched_{i:03}.vortex"), 16 * 1024))
        .collect();
    let sched_exec = build_scalar_exec(
        Arc::clone(schema),
        vec![FileGroup::new(many_files)],
        AggregateOutputMode::Single,
    );
    let sched_needed = MorselScheduler::estimated_bytes(&sched_exec.spec.file_scan_config, 8)
        .saturating_add(8_usize.saturating_mul(size_of::<(usize, RunningClaim)>()));
    assert!(
        sched_needed > MIN_SCRATCH_RESERVATION_BYTES,
        "scheduler footprint ({sched_needed} B) must exceed worker scratch floor ({MIN_SCRATCH_RESERVATION_BYTES} B)"
    );
    let tight_sched_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(sched_needed.saturating_sub(1)));
    let tight_sched_ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(store) as Arc<dyn ObjectStore>,
        Arc::clone(&tight_sched_pool),
        8,
    );
    let err = collect(sched_exec as Arc<dyn ExecutionPlan>, tight_sched_ctx)
        .await
        .expect_err("tight pool must reject MorselScheduler scheduling allocation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted from scheduler pre-admission, got {err:?}"
    );
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("FusedScalarAggregateExec[scheduler]"),
        "expected ResourcesExhausted from FusedScalarAggregateExec[scheduler], got: {err_msg}"
    );
    assert!(
        !err_msg.contains("FusedScalarAggregateExec[worker:"),
        "scheduler pre-admission must fail before worker startup, got: {err_msg}"
    );
    assert_eq!(tight_sched_pool.reserved(), 0);
}

/// Verifies that a non-empty scalar stream retains its emitted output batch
/// reservation until the stream is dropped early, then settles to zero.
///
/// # Panics
///
/// Panics if file setup, execution, output retention, or drop settlement fails.
async fn assert_non_empty_output_reservation_retained_until_drop(
    schema: &Arc<Schema>,
    tenant: DataTenantId,
    store: &Arc<InMemory>,
    retain_pool: &Arc<dyn MemoryPool>,
    retain_ctx: Arc<TaskContext>,
) {
    let (raw, _, _, _) = make_test_vortex_bytes(tenant, schema, 5, 512);
    let path = "tenant/output_retain.vortex";
    store
        .put(&ObjectPath::from(path), raw.clone().into())
        .await
        .expect("put file");
    let retain_exec = build_scalar_exec(
        Arc::clone(schema),
        vec![FileGroup::new(vec![PartitionedFile::new(
            path,
            raw.len() as u64,
        )])],
        AggregateOutputMode::Single,
    );
    let mut stream = retain_exec.execute(0, retain_ctx).expect("execute");
    let batch = stream
        .next()
        .await
        .expect("yields single row")
        .expect("batch ok");
    let expected_out_bytes = batch.get_array_memory_size();
    assert!(expected_out_bytes > 0);
    assert_eq!(
        retain_pool.reserved(),
        expected_out_bytes,
        "emitted batch reservation must stay held while stream is alive"
    );
    drop(stream);
    assert_eq!(
        retain_pool.reserved(),
        0,
        "dropping stream after yielding batch must settle output reservation to 0"
    );
}

/// Verifies that an empty-input scalar stream retains its emitted output batch
/// reservation until stream completion (`None`), then settles to zero.
///
/// # Panics
///
/// Panics if execution, output retention, completion, or settlement fails.
async fn assert_empty_output_reservation_retained_until_complete(
    schema: Arc<Schema>,
    retain_pool: &Arc<dyn MemoryPool>,
    retain_ctx: Arc<TaskContext>,
) {
    let empty_exec = build_scalar_exec(schema, vec![], AggregateOutputMode::Single);
    let mut empty_stream = empty_exec.execute(0, retain_ctx).expect("execute empty");
    let empty_batch = empty_stream
        .next()
        .await
        .expect("yields empty-input row")
        .expect("empty batch ok");
    let expected_empty_bytes = empty_batch.get_array_memory_size();
    assert!(expected_empty_bytes > 0);
    assert_eq!(
        retain_pool.reserved(),
        expected_empty_bytes,
        "empty-input output batch reservation must stay held until stream completion"
    );
    assert!(empty_stream.next().await.is_none());
    assert_eq!(
        retain_pool.reserved(),
        0,
        "completing empty-input stream must settle output reservation to 0"
    );
}

/// Verifies both G1/G2 closeout memory invariants on
/// [`FusedScalarAggregateExec`]:
///
/// 1. Scheduling vectors (`MorselScheduler` `segments`, `slots`, and
///    `seed_claims`) are pre-admitted against [`FusedReservation`] BEFORE
///    allocation so a tight pool rejects large file-group scheduling
///    cleanly with [`DataFusionError::ResourcesExhausted`] and settles to
///    zero.
/// 2. The emitted single-row output [`RecordBatch`] reservation stays
///    retained across yielding the batch until stream completion (`None`)
///    or early stream drop (for both non-empty and empty-input scans).
///
/// # Panics
///
/// Panics if tight scheduling OOM fails to reject, if output reservation
/// drops before stream completion/drop, or if pool does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scalar_exec_pre_admits_scheduler_and_retains_emitted_output_reservation() {
    let tenant = DataTenantId::new_v7();
    let schema = test_ts_val_schema();
    let store = Arc::new(InMemory::new());

    // 1. Scheduling pre-admission OOM before any worker starts.
    assert_scheduler_pre_admission_oom(&schema, &store).await;

    let retain_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let retain_ctx = build_test_task_ctx(
        "memory://scalar-test",
        Arc::clone(&store) as Arc<dyn ObjectStore>,
        Arc::clone(&retain_pool),
        1,
    );

    // 2. Non-empty output reservation retained until early stream drop.
    assert_non_empty_output_reservation_retained_until_drop(
        &schema,
        tenant,
        &store,
        &retain_pool,
        Arc::clone(&retain_ctx),
    )
    .await;

    // 3. Empty-input output reservation retained until stream completion.
    assert_empty_output_reservation_retained_until_complete(schema, &retain_pool, retain_ctx).await;
}

include!("tests/lifecycle_and_zones.rs");

/// Builds a single-file [`FusedScalarAggregateExec`] and a parked
/// [`ControlledObjectStore`] that holds the first storage read until the
/// returned watch sender releases the gate.
///
/// # Panics
///
/// Panics if file generation or object-store writes fail.
async fn build_parked_single_file_worker_fixture(
    schema: Arc<Schema>,
    rows: usize,
) -> (
    Arc<FusedScalarAggregateExec>,
    Arc<ControlledObjectStore>,
    Arc<Notify>,
    tokio::sync::watch::Sender<bool>,
) {
    let (raw, _, _, _) = make_test_vortex_bytes(DataTenantId::new_v7(), &schema, 1, rows);
    let path = "tenant/active.vortex";
    let mut file = PartitionedFile::new(path, raw.len() as u64);
    file.extensions
        .insert(VortexAccessPlan::default().with_row_range(0..rows as u64));
    let backing = Arc::new(InMemory::new());
    backing
        .put(&ObjectPath::from(path), raw.into())
        .await
        .expect("put");
    let ready = Arc::new(Notify::new());
    let (release, gate) = tokio::sync::watch::channel(false);
    let store = Arc::new(
        ControlledObjectStore::with_overlap_barrier(backing, 1).with_park_gate(
            1,
            Arc::clone(&ready),
            gate,
        ),
    );
    let exec = build_scalar_exec(
        schema,
        vec![FileGroup::new(vec![file])],
        AggregateOutputMode::Single,
    );
    (exec, store, ready, release)
}

/// Holds a real scalar worker inside its first storage read after the cursor
/// drains. Its peer must take only the unread back half and finish that scan.
///
/// # Panics
///
/// Panics if the owner does not publish work, the ranges overlap or memory leaks.
#[tokio::test]
async fn byte_governed_morsel_limit_and_dict_eval_contract() {
    use datafusion::physical_plan::metrics::Count;

    let schema = test_ts_val_schema();
    let rows = 8 * 5 * 8_192;
    let (exec, store, ready, release) = build_parked_single_file_worker_fixture(schema, rows).await;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let mut reservation = FusedReservation::new("active-claim", &pool);
    let scheduler = Arc::new(
        MorselScheduler::try_new_reserved(&exec.spec.file_scan_config, 2, 0, &mut reservation)
            .expect("admit scheduler"),
    );
    for _ in 0..7 {
        scheduler.pop_pilot().expect("drain preceding claim");
    }
    let shared = Arc::new(ScalarWorkerShared {
        spec: Arc::clone(&exec.spec),
        object_store: store,
        narrowed_files: Mutex::new(Vec::new()),
        scheduler: Some(Arc::clone(&scheduler)),
        cancel: CancellationToken::new(),
        work_diag: None,
        substrate: ScalarSubstrateMetrics {
            files_opened: Count::new(),
            scans_built: Count::new(),
            segments_scanned: Count::new(),
            bytes_read: Count::new(),
        },
        pool: Arc::clone(&pool),
    });
    let owner = tokio::spawn(run_scalar_worker(0, None, Arc::clone(&shared)));
    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("owner in flight");
    // Let the blocked owner accumulate enough elapsed time to clear the
    // production half-duration split floor before the idle peer probes it.
    tokio::time::sleep(Duration::from_millis(2)).await;
    let peer = run_scalar_worker(1, None, shared);
    tokio::pin!(peer);
    assert!(
        futures_util::poll!(&mut peer).is_pending(),
        "idle worker must enter the blocked scan"
    );
    release.send(true).expect("release");
    let (peer, peer_charge) = peer.await.expect("peer");
    let (owner, owner_charge) = owner.await.expect("join").expect("owner");
    // The peer can take a second cut if it finishes before the owner resumes.
    let (ScalarAggState::Count(local), ScalarAggState::Count(stolen)) =
        (&owner.states()[0], &peer.states()[0])
    else {
        panic!("count states");
    };
    assert!(matches!(
        (*local, *stolen),
        (24_576, 16_384) | (16_384, 24_576)
    ));
    let mut result = owner;
    result.merge_from(&peer);
    let expected_sum: i64 = (7 * rows / 8..rows)
        .map(|idx| i64::try_from(1 + idx % 24).expect("fixture value"))
        .sum();
    assert!(
        matches!(result.states()[1], ScalarAggState::SumI64 {sum, has_value: true} if sum == expected_sum)
    );
    drop((
        result,
        peer,
        owner_charge,
        peer_charge,
        scheduler,
        reservation,
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Thin `TableProvider` serving one real sealed Vortex file through
/// `vortex_source_with_options` + `hot_file_scan` for warmed SQL parity tests.
#[derive(Debug)]
struct NestedStructHotTable {
    /// Arrow schema containing `[s: Struct<{a, b}>, target: Utf8]`.
    schema: arrow::datatypes::SchemaRef,
    /// Warehouse owning the object store, `FileMetadataCache`, and `ImmutableFileCache`.
    warehouse: Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    /// Tenant identity for seal validation and cache keying.
    tenant: DataTenantId,
    /// Object path inside the warehouse store.
    location: String,
    /// Persisted file size in bytes.
    size_bytes: usize,
}

#[async_trait::async_trait]
impl datafusion::datasource::TableProvider for NestedStructHotTable {
    fn schema(&self) -> arrow::datatypes::SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> datafusion::datasource::TableType {
        datafusion::datasource::TableType::Base
    }

    async fn scan(
        &self,
        _state: &dyn datafusion::catalog::Session,
        projection: Option<&[usize]>,
        filters: &[datafusion::prelude::Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
        use crate::oracle::HotFileSource;
        use crate::oracle::exec::{HotObjects, hot_file_scan};
        use crate::oracle::vortex_scan::vortex_source_with_options;
        use crate::resources::OracleSessionShape;

        let objects = HotObjects::Warehouse(Arc::clone(&self.warehouse));
        let source = vortex_source_with_options(&objects, self.tenant, &self.schema, true, None);
        let plan = hot_file_scan(
            source,
            vec![HotFileSource {
                location: self.location.clone(),
                size_bytes: self.size_bytes,
                row_count: None,
                event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            }],
            &objects,
            &self.schema,
            None,
            &Arc::new(OracleSessionShape::for_test().config_options()),
            None,
        )?;
        let _ = filters;
        if let Some(indices) = projection {
            let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> = indices
                .iter()
                .map(|&idx| {
                    let field = self.schema.field(idx);
                    (
                        Arc::new(datafusion::physical_expr::expressions::Column::new(
                            field.name(),
                            idx,
                        ))
                            as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                        field.name().clone(),
                    )
                })
                .collect();
            return Ok(Arc::new(
                datafusion::physical_plan::projection::ProjectionExec::try_new(exprs, plan)?,
            ));
        }
        Ok(plan)
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&datafusion::prelude::Expr],
    ) -> DataFusionResult<Vec<datafusion::logical_expr::TableProviderFilterPushDown>> {
        Ok(vec![
            datafusion::logical_expr::TableProviderFilterPushDown::Inexact;
            filters.len()
        ])
    }
}

/// Builds a `[s: Struct<{a: Utf8, b: Utf8}>, target: Utf8]` batch where `s.b`
/// values (`"alpha"`..`"beta"`) are strictly disjoint from `target` values
/// (`"yak"`, `"zebra"`), optionally making the predecessor struct `s` nullable.
fn build_nested_struct_utf8_batch(s_nullable: bool, rows: usize) -> RecordBatch {
    use arrow::array::{ArrayRef, StringArray, StructArray};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::Fields;

    let a_vals: Vec<&str> = (0..rows)
        .map(|i| if i % 2 == 0 { "aaa" } else { "aab" })
        .collect();
    let b_vals: Vec<&str> = (0..rows)
        .map(|i| if i % 2 == 0 { "alpha" } else { "beta" })
        .collect();
    let target_vals: Vec<&str> = (0..rows)
        .map(|i| if i % 2 == 0 { "zebra" } else { "yak" })
        .collect();

    let inner_fields = Fields::from(vec![
        Field::new("a", DataType::Utf8, false),
        Field::new("b", DataType::Utf8, false),
    ]);
    let nulls = s_nullable.then(|| {
        let mut valid = vec![true; rows];
        valid[0] = false;
        NullBuffer::from(valid)
    });
    let s_col = StructArray::try_new(
        inner_fields.clone(),
        vec![
            Arc::new(StringArray::from(a_vals)) as ArrayRef,
            Arc::new(StringArray::from(b_vals)) as ArrayRef,
        ],
        nulls,
    )
    .expect("struct predecessor array");
    let schema = Arc::new(Schema::new(vec![
        Field::new("s", DataType::Struct(inner_fields), s_nullable),
        Field::new("target", DataType::Utf8, false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(s_col) as ArrayRef,
            Arc::new(StringArray::from(target_vals)) as ArrayRef,
        ],
    )
    .expect("nested predecessor batch")
}

/// Runs `sql` through `fuse_vortex_plans` (`FusedScalarAggregateExec`) and
/// plain DataFusion `SessionContext`, asserting exact `COUNT(*)` parity and
/// verifying `FusedScalarAggregateExec` appears in the fused physical plan.
async fn assert_nested_count_sql_parity(
    warehouse: &Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    tenant: wyrd_spec::DataTenantId,
    batch: &RecordBatch,
    location: &str,
    size_bytes: usize,
    sql: &str,
    expected_count: i64,
) {
    use datafusion::prelude::SessionContext;

    let ctx = SessionContext::new();
    let table = Arc::new(NestedStructHotTable {
        schema: batch.schema(),
        warehouse: Arc::clone(warehouse),
        tenant,
        location: location.to_owned(),
        size_bytes,
    });
    ctx.register_table("t", table).expect("register hot table");
    let baseline_plan = ctx
        .sql(sql)
        .await
        .expect("parse sql")
        .create_physical_plan()
        .await
        .expect("physical plan");
    let fused = crate::oracle::fused::planner::fuse_vortex_plans(baseline_plan);
    let plan_display = datafusion::physical_plan::displayable(fused.as_ref())
        .indent(true)
        .to_string();
    assert!(
        plan_display.contains("FusedScalarAggregateExec"),
        "expected FusedScalarAggregateExec in plan for `{sql}`, got:\n{plan_display}"
    );
    let fused_batches = datafusion::physical_plan::collect(fused, ctx.task_ctx())
        .await
        .expect("collect fused sql");
    let fused_count = fused_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);

    let ref_ctx = SessionContext::new();
    ref_ctx
        .register_batch("t", batch.clone())
        .expect("register ref batch");
    let ref_batches = ref_ctx
        .sql(sql)
        .await
        .expect("ref sql")
        .collect()
        .await
        .expect("ref collect");
    let ref_count = ref_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("ref i64 count")
        .value(0);
    assert_eq!(ref_count, expected_count, "reference parity for `{sql}`");
    assert_eq!(fused_count, ref_count, "fused SQL parity for `{sql}`");
}

/// Creates a local `BifrostIcebergStorage` with Oracle caches wired for warmed
/// `PreparedFileIndex` SQL parity tests.
fn make_nested_test_warehouse() -> (
    tempfile::TempDir,
    Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
) {
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::resources::OracleResources;
    use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};

    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = OracleResources::for_test();
    let managed = oracle
        .snapshot()
        .expect("oracle snapshot")
        .plan
        .managed_memory_bytes as u64;
    let policy = BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed, true)
        .expect("storage policy");
    let storage = BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: dir.path().to_path_buf(),
        },
        policy,
    )
    .expect("storage")
    .with_oracle_caches(&oracle.metadata())
    .expect("oracle caches");
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", dir.path().display()),
    ));
    (dir, warehouse)
}

/// Runs one warmed nested-predecessor parity check for `s_nullable` (`false`
/// or `true`), verifying `PreparedFileIndex` slot alignment and warmed
/// `FusedScalarAggregateExec` SQL parity for matching and disjoint literals.
async fn verify_nested_predecessor_case(s_nullable: bool) {
    use crate::storage::file_cache::StatScalar;
    use object_store::ObjectStoreExt as _;

    const ROWS: usize = 64;
    let batch = build_nested_struct_utf8_batch(s_nullable, ROWS);
    let tenant = DataTenantId::new_v7();
    let raw = crate::vortex::tests::write_sealed(&batch, &[], tenant);
    let (_dir, warehouse) = make_nested_test_warehouse();
    let location = format!("tenant/nested_utf8_eq_nullable_{s_nullable}.vortex");
    let path = ObjectPath::from(location.as_str());
    warehouse
        .storage()
        .objects()
        .put(&path, raw.clone().into())
        .await
        .expect("put nested file");

    let sql_match = "SELECT COUNT(*) FROM t WHERE target = 'zebra'";
    let expected_match = i64::try_from(ROWS / 2).expect("fits i64");

    // Pass 1 warms OpenedVortexFileCache + PreparedFileIndex.
    assert_nested_count_sql_parity(
        &warehouse,
        tenant,
        &batch,
        &location,
        raw.len(),
        sql_match,
        expected_match,
    )
    .await;

    let prepared = crate::oracle::vortex_scan::lookup_cached_prepared_index_for_test(
        warehouse.storage().metadata_cache().expect("meta cache"),
        &path,
        tenant,
        raw.len() as u64,
    )
    .expect("PreparedFileIndex populated after pass 1");
    let idx = prepared.value();
    assert_eq!(
        idx.columns.len(),
        2,
        "strictly 2 top-level slots [s, target]"
    );
    if !s_nullable {
        assert!(!idx.columns[0].file_stats.exact, "preserve unknown slot");
    }
    assert!(idx.columns[1].file_stats.exact);
    assert_eq!(
        idx.columns[1].file_stats.min,
        Some(StatScalar::Bytes(b"yak".to_vec()))
    );
    assert_eq!(
        idx.columns[1].file_stats.max,
        Some(StatScalar::Bytes(b"zebra".to_vec()))
    );

    // Pass 2 exercises warmed `try_prune_count_eq_bytes_cached` against `PreparedFileIndex`.
    for (sql, want) in [
        (sql_match, expected_match),
        ("SELECT COUNT(*) FROM t WHERE target = 'alpha'", 0),
        ("SELECT COUNT(*) FROM t WHERE target = 'zzzzz'", 0),
    ] {
        assert_nested_count_sql_parity(&warehouse, tenant, &batch, &location, raw.len(), sql, want)
            .await;
    }
    crate::oracle::vortex_scan::invalidate_opened_vortex_file_and_sync(&path, tenant);
}

/// Regression proof: nested struct predecessors (`[s:{a,b}, target]`, both
/// non-nullable and nullable) never shift `PreparedFileIndex` top-level slots
/// or alias `target` to `s.b` during warmed UTF-8 equality count pruning.
///
/// # Panics
///
/// Panics if `PreparedFileIndex` slot alignment or warmed SQL parity fails.
#[tokio::test]
async fn nested_struct_predecessor_warmed_utf8_equality_count_parity() {
    verify_nested_predecessor_case(false).await;
    verify_nested_predecessor_case(true).await;
}
