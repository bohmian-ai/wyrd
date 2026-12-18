use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use arrow::array::{Array as _, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::object_store::ObjectStoreUrl;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::error::DataFusionError;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::limit::GlobalLimitExec;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;
use vortex::session::VortexSession;
use vortex_datafusion::VortexSource;

use super::{
    DictExecTestHooks, FusedDictGroupExec, FusedDictGroupSpec, RadixMergeCtx,
    merge_partials_parallel_radix,
};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::oracle::exec::HotObjects;
use crate::oracle::fused::dictionary::countwalk::{
    CodeCountsView, DictGroupAccumulator, DictGroupAggKind, DictTopKSpec, DictValuesSlice,
};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::storage::BifrostStorage;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};
use crate::vortex::BifrostVortexWriter;

/// Writes `num_files` dictionary-friendly Vortex files into an in-memory
/// object store and returns `(store, file_groups, table_schema, session)`.
async fn build_multi_file_vortex_fixture(
    num_files: usize,
    rows_per_file: usize,
    distinct_urls: usize,
) -> (
    Arc<dyn ObjectStore>,
    Vec<FileGroup>,
    SchemaRef,
    VortexSession,
) {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut file_groups = Vec::with_capacity(num_files);

    for file_idx in 0..num_files {
        let mut vals: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
        for r in 0..rows_per_file {
            if distinct_urls <= 100 && r % 50 == 0 {
                vals.push(None);
            } else {
                let key_id = if distinct_urls <= 100 && r % 5 == 0 {
                    r % 4
                } else if distinct_urls <= 100 {
                    (file_idx * 7 + r) % distinct_urls
                } else {
                    (file_idx * rows_per_file + r) % distinct_urls
                };
                vals.push(Some(format!(
                    "https://example.com/vortex/dict/group/long-payload-segment/{key_id:06}"
                )));
            }
        }
        let arr = Arc::new(StringArray::from(vals));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("record batch");
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(rb, &schema)
            .expect("from arrow");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let path = format!("part-{file_idx}.vortex");
        let size = u64::try_from(buf.len()).expect("size fits u64");
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put file");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(path, size)]));
    }

    (store, file_groups, schema, session)
}

/// Builds a [`FusedDictGroupSpec`] over `file_groups` for unit tests.
fn make_spec(
    table_schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    session: &VortexSession,
    output_mode: AggregateOutputMode,
) -> FusedDictGroupSpec {
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(table_schema)),
        session.clone(),
    ));
    let fsc = FileScanConfigBuilder::new(url, Arc::clone(&source) as Arc<_>)
        .with_file_groups(file_groups)
        .build();
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    FusedDictGroupSpec {
        file_scan_config: fsc,
        vortex_source: source,
        source_scan_col: 0,
        source_field: Arc::clone(&table_schema.fields()[0]),
        key_expr: None,
        key_output_type: DataType::Utf8,
        aggs: vec![DictGroupAggKind::CountStar],
        output_mode,
        output_schema: out_schema,
        has_filter: false,
    }
}

/// Builds a [`FusedDictGroupExec`] with optional `top_k` for unit tests.
fn make_exec(
    table_schema: &SchemaRef,
    file_groups: Vec<FileGroup>,
    session: &VortexSession,
    output_mode: AggregateOutputMode,
    top_k: Option<DictTopKSpec>,
) -> FusedDictGroupExec {
    FusedDictGroupExec::from_spec(make_spec(table_schema, file_groups, session, output_mode))
        .with_top_k(top_k)
}

/// Collects emitted `(key, count)` batches into an order-independent map.
fn batches_to_map(batches: &[RecordBatch]) -> BTreeMap<Option<String>, i64> {
    let mut out = BTreeMap::new();
    for batch in batches {
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");
        for r in 0..batch.num_rows() {
            let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
            *out.entry(k).or_insert(0) += counts.value(r);
        }
    }
    out
}

/// Class B proof: live multi-worker execution across widths W = 1, 2, 4
/// produces identical results, proves deterministic concurrent overlap via
/// an execution-local barrier (`Barrier::new(2)`), and proves exact
/// worker width on a single splittable file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_morsel_workers_width_invariance_and_concurrency() {
    let (store, file_groups, schema, session) = build_multi_file_vortex_fixture(4, 2_000, 40).await;
    let url = ObjectStoreUrl::parse("memory://test").expect("url");

    let mut baseline_map: Option<BTreeMap<Option<String>, i64>> = None;

    for width in [1_usize, 2, 4] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        rt.register_object_store(url.as_ref(), Arc::clone(&store));
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(width),
            rt,
        );
        let hooks = DictExecTestHooks {
            worker_barrier: (width == 2).then(|| Arc::new(Barrier::new(2))),
            ..DictExecTestHooks::default()
        };
        let exec = Arc::new(
            make_exec(
                &schema,
                file_groups.clone(),
                &session,
                AggregateOutputMode::Single,
                None,
            )
            .with_test_hooks(hooks.clone()),
        );
        let batches = tokio::time::timeout(Duration::from_secs(5), collect(exec, ctx.task_ctx()))
            .await
            .expect("workers must overlap concurrently without deadlock")
            .expect("collect");
        assert_eq!(hooks.spawned_workers.load(Ordering::Relaxed), width);
        assert_eq!(
            pool.reserved(),
            0,
            "all governed memory must be released after completion"
        );

        let map = batches_to_map(&batches);
        assert_eq!(map.values().sum::<i64>(), 8_000);
        if let Some(ref expected) = baseline_map {
            assert_eq!(&map, expected, "output must be invariant across W={width}");
        } else {
            baseline_map = Some(map);
        }
    }

    // A single small file still supplies one tail slice per worker.
    let (store1, fg1, schema1, session1) = build_multi_file_vortex_fixture(1, 200, 10).await;
    let rt1 = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)))
        .build_arc()
        .expect("runtime");
    rt1.register_object_store(url.as_ref(), store1);
    let ctx1 =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), rt1);
    let mut single_row = fg1[0].files()[0].clone();
    single_row
        .extensions
        .insert(vortex_datafusion::VortexAccessPlan::default().with_row_range(0..1));
    let hooks1 = DictExecTestHooks::default();
    let exec1 = Arc::new(
        make_exec(&schema1, fg1, &session1, AggregateOutputMode::Single, None)
            .with_test_hooks(hooks1.clone()),
    );
    let result = collect(exec1, ctx1.task_ctx()).await.expect("single file");
    assert_eq!(hooks1.spawned_workers.load(Ordering::Relaxed), 4);
    assert_eq!(batches_to_map(&result).values().sum::<i64>(), 200);

    // An indivisible access range must not seed idle workers.
    let hooks = DictExecTestHooks::default();
    let exec = make_exec(
        &schema1,
        vec![FileGroup::new(vec![single_row])],
        &session1,
        AggregateOutputMode::Single,
        None,
    )
    .with_test_hooks(hooks.clone());
    let result = collect(Arc::new(exec), ctx1.task_ctx())
        .await
        .expect("one row");
    assert_eq!(hooks.spawned_workers.load(Ordering::Relaxed), 1);
    assert_eq!(batches_to_map(&result).values().sum::<i64>(), 1);
}

/// Class A + C proof: typed `DictTopKSpec` emits and materializes ONLY
/// `<= limit + offset` string rows in `Single` mode, and NEVER prunes
/// groups in `Partial` mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_k_bound_limits_emitted_rows_in_single_and_preserves_all_in_partial() {
    let (store, file_groups, schema, session) = build_multi_file_vortex_fixture(4, 1_000, 40).await;
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)))
        .build_arc()
        .expect("runtime");
    rt.register_object_store(url.as_ref(), Arc::clone(&store));
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(4), rt);

    let full_exec = Arc::new(make_exec(
        &schema,
        file_groups.clone(),
        &session,
        AggregateOutputMode::Single,
        None,
    ));
    let full_map = batches_to_map(&collect(full_exec, ctx.task_ctx()).await.expect("full"));
    assert_eq!(full_map.len(), 41); // 40 URLs + NULL

    let top_k = DictTopKSpec {
        limit: 12,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let top_exec = Arc::new(make_exec(
        &schema,
        file_groups.clone(),
        &session,
        AggregateOutputMode::Single,
        Some(top_k),
    ));
    assert_eq!(top_exec.top_k(), Some(top_k));
    let top_batches = collect(top_exec, ctx.task_ctx()).await.expect("top-k");
    let emitted_rows: usize = top_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(emitted_rows, 12);
    let key_col = top_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let expected_bytes: usize = (0..key_col.len()).map(|i| key_col.value(i).len()).sum();
    assert_eq!(key_col.value_data().len(), expected_bytes);

    // Verify Partial mode preserves all groups across its partitions.
    let partial_exec = Arc::new(make_exec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Partial,
        Some(top_k),
    ));
    let partial_batches = collect(partial_exec, ctx.task_ctx())
        .await
        .expect("partial");
    let partial_map = batches_to_map(&partial_batches);
    assert_eq!(partial_map, full_map);
}

/// Verifies high-cardinality (`>= 16_384` groups) full radix merge parity and
/// Top-15 pre-materialized ordering against an independent oracle.
///
/// # Panics
///
/// Panics if query execution fails or any count, ordering, byte-size, or
/// memory-pool settlement assertion fails.
async fn verify_high_card_radix_full_and_top_k(
    store: &Arc<dyn ObjectStore>,
    file_groups: &[FileGroup],
    schema: &SchemaRef,
    session: &VortexSession,
) {
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    rt.register_object_store(url.as_ref(), Arc::clone(store));
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);

    let full_exec = Arc::new(make_exec(
        schema,
        file_groups.to_vec(),
        session,
        AggregateOutputMode::Single,
        None,
    ));
    let full_batches = collect(full_exec, ctx.task_ctx())
        .await
        .expect("radix full");
    let full_map = batches_to_map(&full_batches);
    let mut expected_map: BTreeMap<Option<String>, i64> = BTreeMap::new();
    for file_idx in 0..2_usize {
        for r in 0..10_000_usize {
            let key_id = (file_idx * 10_000 + r) % 20_000;
            let key = Some(format!(
                "https://example.com/vortex/dict/group/long-payload-segment/{key_id:06}"
            ));
            *expected_map.entry(key).or_insert(0) += 1;
        }
    }
    assert_eq!(
        full_map, expected_map,
        "high-cardinality radix merge must match independent oracle for all 20,000 groups"
    );
    assert_eq!(pool.reserved(), 0);

    let top_k = DictTopKSpec {
        limit: 15,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let top_exec = Arc::new(make_exec(
        schema,
        file_groups.to_vec(),
        session,
        AggregateOutputMode::Single,
        Some(top_k),
    ));
    let top_batches = collect(top_exec, ctx.task_ctx())
        .await
        .expect("radix top-k");
    let top_rows: usize = top_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(top_rows, 15);
    let top_key_col = top_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let top_cnt_col = top_batches[0]
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("counts");
    let actual_top: Vec<(Option<String>, i64)> = (0..top_key_col.len())
        .map(|i| {
            let k = (!top_key_col.is_null(i)).then(|| top_key_col.value(i).to_owned());
            (k, top_cnt_col.value(i))
        })
        .collect();
    let mut expected_top: Vec<(Option<String>, i64)> = expected_map.into_iter().collect();
    expected_top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    expected_top.truncate(15);
    assert_eq!(
        actual_top, expected_top,
        "radix Top-K winners must match independent oracle in exact (count DESC, key ASC) order"
    );
    let expected_bytes: usize = (0..top_key_col.len())
        .map(|i| top_key_col.value(i).len())
        .sum();
    assert_eq!(top_key_col.value_data().len(), expected_bytes);
    assert_eq!(pool.reserved(), 0);
}

/// Builds one worker partial containing 10 skewed hot keys and 20,000 disjoint
/// cold long-URL keys with its memory admitted to `mem_pool`.
///
/// # Panics
///
/// Panics if Arrow consumption or memory reservation fails.
fn build_skewed_radix_partial(
    worker_id: usize,
    source_field: &Arc<Field>,
    mem_pool: &Arc<dyn MemoryPool>,
) -> (DictGroupAccumulator, FusedReservation) {
    let mut vals: Vec<String> = Vec::with_capacity(20_500);
    // 10 hot keys with distinct cross-worker counts (worker 0 + worker 1).
    for hot in 0..10_usize {
        let repeats = 20 + hot + worker_id;
        for _ in 0..repeats {
            vals.push(format!(
                "https://example.com/radix/topk/hot-winner-payload/{hot:06}/{}",
                "h".repeat(80)
            ));
        }
    }
    // 20,000 disjoint cold long-URL keys per worker (40,000 cold total).
    let base = worker_id * 20_000;
    for cold in base..base + 20_000 {
        vals.push(format!(
            "https://example.com/radix/topk/cold-loser-payload/{cold:06}/{}",
            "c".repeat(80)
        ));
    }
    let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vals));
    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    acc.consume_fallback_arrow(&arr, None, source_field, None, None)
        .expect("consume skewed");
    let mut res = FusedReservation::new("test-radix-skewed-src", mem_pool);
    res.sync_exact(acc.allocated_bytes())
        .expect("admit skewed src");
    (acc, res)
}

/// Asserts that `topk_merged` contains the exact 10 skewed hot winners in
/// descending count order.
///
/// # Panics
///
/// Panics if batch count, row count, column types, or any ranked winner fails
/// parity.
fn assert_skewed_top_k_winners(topk_merged: &[RecordBatch]) {
    assert_eq!(topk_merged.len(), 1);
    assert_eq!(topk_merged[0].num_rows(), 10);
    let win_keys = topk_merged[0]
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("win keys");
    let win_cnts = topk_merged[0]
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("win cnts");
    for rank in 0..10_usize {
        let expected_hot = 9 - rank;
        let expected_key = format!(
            "https://example.com/radix/topk/hot-winner-payload/{expected_hot:06}/{}",
            "h".repeat(80)
        );
        let expected_cnt =
            i64::try_from((20 + expected_hot) + (20 + expected_hot + 1)).expect("count fits i64");
        assert_eq!(win_keys.value(rank), expected_key);
        assert_eq!(win_cnts.value(rank), expected_cnt);
    }
}

/// Verifies that immediate per-partition Top-K pruning drops each completed
/// radix partition's full destination memory before moving to the next
/// partition, keeping peak reserved memory strictly below full-merge retention
/// while producing exact oracle winners.
///
/// # Panics
///
/// Panics if either radix merge fails, peak reservation is not strictly lower
/// under Top-K pruning, or reservations fail to settle to 0.
async fn verify_radix_per_partition_top_k_peak_memory(
    spec_topk: &Arc<FusedDictGroupSpec>,
    source_field_topk: &Arc<Field>,
) {
    let full_peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
        Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)),
    ));
    let full_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&full_peak_pool) as Arc<dyn MemoryPool>;
    let fp0 = build_skewed_radix_partial(0, source_field_topk, &full_pool_dyn);
    let fp1 = build_skewed_radix_partial(1, source_field_topk, &full_pool_dyn);
    let full_merged = merge_partials_parallel_radix(
        vec![fp0, fp1],
        RadixMergeCtx {
            spec: spec_topk,
            target_partitions: 1,
            top_k: None,
            having_count_floor: None,
            work_diag: None,
            cancel: None,
            pool: &full_pool_dyn,
            merge_barrier: None,
            merge_stats: None,
        },
    )
    .await
    .expect("full skewed merge");
    assert!(
        full_pool_dyn.reserved() > 0,
        "full merge output batches must remain reserved until dropped or yielded"
    );
    drop(full_merged);
    let full_peak = full_peak_pool.peak_reserved();
    assert_eq!(full_pool_dyn.reserved(), 0);

    let topk_peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
        Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)),
    ));
    let topk_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&topk_peak_pool) as Arc<dyn MemoryPool>;
    let tp0 = build_skewed_radix_partial(0, source_field_topk, &topk_pool_dyn);
    let tp1 = build_skewed_radix_partial(1, source_field_topk, &topk_pool_dyn);
    let topk_merged = merge_partials_parallel_radix(
        vec![tp0, tp1],
        RadixMergeCtx {
            spec: spec_topk,
            target_partitions: 1,
            top_k: Some(DictTopKSpec {
                limit: 10,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            }),
            having_count_floor: None,
            work_diag: None,
            cancel: None,
            pool: &topk_pool_dyn,
            merge_barrier: None,
            merge_stats: None,
        },
    )
    .await
    .expect("top-k skewed merge")
    .into_batches();
    let topk_peak = topk_peak_pool.peak_reserved();
    assert_eq!(topk_pool_dyn.reserved(), 0);
    assert!(
        topk_peak < full_peak,
        "immediate per-partition Top-K drop must keep peak reservation ({topk_peak}) strictly below full merge peak ({full_peak})"
    );
    assert_skewed_top_k_winners(&topk_merged);
}

/// Builds a 10,000-key partial accumulator starting at `offset` and admits its
/// allocation to `mem_pool`.
///
/// # Panics
///
/// Panics if Arrow consumption or memory reservation fails.
fn build_radix_oom_partial(
    offset: usize,
    source_field: &Arc<Field>,
    mem_pool: &Arc<dyn MemoryPool>,
) -> (DictGroupAccumulator, FusedReservation) {
    let vals: Vec<String> = (offset..offset + 10_000)
        .map(|i| format!("https://example.com/radix/oom/very-long-url-payload/{i:06}"))
        .collect();
    let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vals));
    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    acc.consume_fallback_arrow(&arr, None, source_field, None, None)
        .expect("consume");
    let mut res = FusedReservation::new("test-radix-src", mem_pool);
    res.sync_exact(acc.allocated_bytes()).expect("admit src");
    (acc, res)
}

/// Verifies radix merge destination pre-admission OOM refusal settles all
/// reservations back to `0`.
///
/// # Panics
///
/// Panics if radix merge does not fail with `ResourcesExhausted` or leaves any
/// reserved bytes behind.
async fn verify_radix_merge_oom_pre_admission_refusal(
    spec: &Arc<FusedDictGroupSpec>,
    source_field: &Arc<Field>,
) {
    let tight_radix_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let p0 = build_radix_oom_partial(0, source_field, &tight_radix_pool);
    let p1 = build_radix_oom_partial(10_000, source_field, &tight_radix_pool);
    let src_bytes = tight_radix_pool.reserved();
    assert!(src_bytes > 0);
    // Size `oom_pool` so BOTH sources AND the ~160 KiB scatter buffer are
    // admitted, leaving only 2 KiB (< 1 subdivided leaf) so refusal fires
    // inside a destination merge worker's pre-admission check.
    let scatter_bytes = 20_000_usize
        .saturating_mul(size_of::<(u32, u32)>())
        .saturating_add(2_usize.saturating_mul(size_of::<Vec<(u32, u32)>>()));
    let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        src_bytes
            .saturating_add(scatter_bytes)
            .saturating_add(2 * 1024),
    ));
    let oom_p0 = build_radix_oom_partial(0, source_field, &oom_pool);
    let oom_p1 = build_radix_oom_partial(10_000, source_field, &oom_pool);
    drop((p0, p1));
    assert_eq!(tight_radix_pool.reserved(), 0);

    let radix_err = merge_partials_parallel_radix(
        vec![oom_p0, oom_p1],
        RadixMergeCtx {
            spec,
            target_partitions: 2,
            top_k: None,
            having_count_floor: None,
            work_diag: None,
            cancel: None,
            pool: &oom_pool,
            merge_barrier: None,
            merge_stats: None,
        },
    )
    .await
    .expect_err("radix merge destination pre-admission must reject under tight memory pool");
    assert!(
        matches!(radix_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted from radix merge worker, got {radix_err:?}"
    );
    assert_eq!(
        oom_pool.reserved(),
        0,
        "radix merge OOM must settle all reservations to 0"
    );
}

/// Verifies that in-flight cancellation while radix merge workers hold
/// admitted destination reservations aborts and drains all merge workers so
/// `reserved() == 0` immediately upon return.
///
/// # Panics
///
/// Panics if merge workers fail to admit memory, cancellation does not return
/// a cancellation error, or reserved bytes fail to settle to 0.
async fn verify_radix_merge_in_flight_cancellation(
    spec: &Arc<FusedDictGroupSpec>,
    source_field: &Arc<Field>,
) {
    let scatter_bytes = 20_000_usize
        .saturating_mul(size_of::<(u32, u32)>())
        .saturating_add(2_usize.saturating_mul(size_of::<Vec<(u32, u32)>>()));
    let radix_cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let rc_p0 = build_radix_oom_partial(0, source_field, &radix_cancel_pool);
    let rc_p1 = build_radix_oom_partial(10_000, source_field, &radix_cancel_pool);
    let pre_merge_bytes = radix_cancel_pool.reserved().saturating_add(scatter_bytes);
    let radix_cancel_token = CancellationToken::new();
    let radix_merge_barrier = Arc::new(Barrier::new(3));
    let spec_rc = Arc::clone(spec);
    let pool_rc = Arc::clone(&radix_cancel_pool);
    let token_rc = radix_cancel_token.clone();
    let barrier_rc = Arc::clone(&radix_merge_barrier);
    let radix_handle = tokio::spawn(async move {
        merge_partials_parallel_radix(
            vec![rc_p0, rc_p1],
            RadixMergeCtx {
                spec: &spec_rc,
                target_partitions: 2,
                top_k: None,
                having_count_floor: None,
                work_diag: None,
                cancel: Some(&token_rc),
                pool: &pool_rc,
                merge_barrier: Some(barrier_rc),
                merge_stats: None,
            },
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while radix_cancel_pool.reserved() <= pre_merge_bytes {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("merge workers should admit destination reservations");
    radix_cancel_token.cancel();
    let rc_err = radix_handle
        .await
        .expect("join")
        .expect_err("cancelled radix merge must return error");
    assert!(
        matches!(rc_err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
        "expected radix merge cancellation error, got {rc_err:?}"
    );
    assert_eq!(
        radix_cancel_pool.reserved(),
        0,
        "cancelled radix merge must drain all merge workers and settle to 0"
    );
}

/// Verifies that in-flight cancellation while sibling scan workers hold
/// admitted memory aborts and drains all siblings so `reserved() == 0`.
///
/// # Panics
///
/// Panics if workers fail to admit memory, cancellation does not return a
/// cancellation error, or reservations fail to settle to 0.
async fn verify_exec_in_flight_worker_cancellation(
    store: Arc<dyn ObjectStore>,
    file_groups: Vec<FileGroup>,
    schema: &SchemaRef,
    session: &VortexSession,
) {
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let cancel_rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&cancel_pool))
        .build_arc()
        .expect("runtime");
    cancel_rt.register_object_store(url.as_ref(), store);
    let cancel_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(2),
        cancel_rt,
    );
    let cancel_token = CancellationToken::new();
    let cancel_barrier = Arc::new(Barrier::new(3));
    let hooks = DictExecTestHooks {
        worker_barrier: Some(Arc::clone(&cancel_barrier)),
        cancel_override: Some(cancel_token.clone()),
        ..DictExecTestHooks::default()
    };
    let cancel_exec = Arc::new(
        make_exec(
            schema,
            file_groups,
            session,
            AggregateOutputMode::Single,
            None,
        )
        .with_test_hooks(hooks),
    );
    let task_ctx = cancel_ctx.task_ctx();
    let handle = tokio::spawn(async move { collect(cancel_exec, task_ctx).await });

    tokio::time::timeout(Duration::from_secs(5), async {
        while cancel_pool.reserved() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("workers should admit memory");
    assert!(cancel_pool.reserved() > 0);

    cancel_token.cancel();
    let cancel_err = handle
        .await
        .expect("join")
        .expect_err("cancelled execution must return error");
    assert!(
        matches!(cancel_err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
        "expected cancellation error, got {cancel_err:?}"
    );
    assert_eq!(
        cancel_pool.reserved(),
        0,
        "all sibling worker reservations must settle to 0 before cancellation returns"
    );
}

/// Class C + D proof: exercises the production `>= 16_384`-group parallel
/// radix merge path end-to-end (full emission + Top-K pre-materialization),
/// radix merge OOM pre-admission refusal, and in-flight worker cancellation
/// settling all sibling reservations to `0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn high_cardinality_radix_merge_success_oom_and_cancellation() {
    let (store, file_groups, schema, session) =
        build_multi_file_vortex_fixture(2, 10_000, 20_000).await;
    verify_high_card_radix_full_and_top_k(&store, &file_groups, &schema, &session).await;

    let spec = Arc::new(make_spec(
        &schema,
        file_groups.clone(),
        &session,
        AggregateOutputMode::Single,
    ));
    let source_field = Arc::clone(&schema.fields()[0]);
    verify_radix_per_partition_top_k_peak_memory(&spec, &source_field).await;
    verify_radix_merge_oom_pre_admission_refusal(&spec, &source_field).await;
    verify_radix_merge_in_flight_cancellation(&spec, &source_field).await;
    verify_exec_in_flight_worker_cancellation(store, file_groups, &schema, &session).await;
}

/// Class D proof: tight `MemoryPool` rejects execution with
/// `ResourcesExhausted` BEFORE allocating scratch/accumulators and settles
/// reserved bytes back to `0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tight_memory_pool_rejects_before_allocation_and_releases_to_zero() {
    let (store, file_groups, schema, session) = build_multi_file_vortex_fixture(2, 500, 40).await;
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256));
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&tight_pool))
        .build_arc()
        .expect("runtime");
    rt.register_object_store(url.as_ref(), store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
    let exec = Arc::new(make_exec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Single,
        None,
    ));

    let err = collect(exec, ctx.task_ctx())
        .await
        .expect_err("tight memory pool must reject before allocation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool reservation must settle to 0 after failure"
    );
}

/// Builds a 20,000-group dictionary-origin worker partial backed by a
/// `RetainedFlatDict` (allocating zero `StringArena` bytes) and admits its
/// memory to `pool`.
///
/// # Panics
///
/// Panics if offset conversion, tile consumption, or reservation admission
/// fails, or if the partial allocates any `StringArena` bytes.
fn build_retained_flat_dict_partial(
    start_id: usize,
    aggs: &[DictGroupAggKind],
    source_field: &Arc<Field>,
    pool: &Arc<dyn MemoryPool>,
) -> (DictGroupAccumulator, FusedReservation) {
    use vortex::buffer::Buffer;

    let n = 20_000_usize;
    let mut offsets: Vec<u32> = Vec::with_capacity(n + 1);
    let mut bytes: Vec<u8> = Vec::with_capacity(n * 64);
    offsets.push(0);
    for i in start_id..start_id + n {
        let s = format!("https://bounded-merge.example.com/radix/subdiv/path/{i:08}");
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let flat = FlatDict {
        offsets: Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let slice = DictValuesSlice::Flat(RetainedFlatDict::Uncached(Arc::new(
        UncachedFlatDictReservation {
            flat,
            reservation: None,
        },
    )));
    let counts = vec![1_u32; n];
    let touched: Vec<u32> = (0..n)
        .map(|i| u32::try_from(i).expect("code fits u32"))
        .collect();
    let view = CodeCountsView {
        counts: &counts,
        touched: &touched,
        live_code_count: n,
        null_count: 0,
        is_dense: true,
    };
    let mut acc = DictGroupAccumulator::new(aggs);
    acc.consume_live_codes(slice, &view, source_field, None, None, None)
        .expect("consume live codes");
    assert_eq!(
        acc.keys().arena().allocated_bytes(),
        0,
        "dictionary-origin partial must allocate ZERO StringArena bytes"
    );
    let mut res = FusedReservation::new("partial", pool);
    res.sync_exact(acc.allocated_bytes())
        .expect("admit partial");
    (acc, res)
}

/// Non-cheatable proof (b): bounded merge workers reuse a single
/// destination table across radix partitions and recursively subdivide
/// in-place under a tight [`PeakTrackingPool`] budget while preserving
/// exact SQL counts and zero `StringArena` bytes for dictionary-origin keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_merge_reuses_table_and_recursively_subdivides_under_tight_peak_pool() {
    use super::RadixMergeStats;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let (_, file_groups, schema, session) = build_multi_file_vortex_fixture(1, 10, 5).await;
    let spec = Arc::new(make_spec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Single,
    ));
    let source_field = Arc::clone(&schema.fields()[0]);
    let aggs = vec![DictGroupAggKind::CountStar];

    // Measure partial + scatter baseline to set a tight finite pool limit
    // that admits retained output batches (~2.2 MiB for 30,000 emitted
    // URLs) while forcing recursive subdivision and bounded table reuse.
    let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (p0_probe, r0_probe) =
        build_retained_flat_dict_partial(0, &aggs, &source_field, &probe_pool);
    let (p1_probe, r1_probe) =
        build_retained_flat_dict_partial(10_000, &aggs, &source_field, &probe_pool);
    let base_bytes = p0_probe
        .allocated_bytes()
        .saturating_add(p1_probe.allocated_bytes());
    drop((p0_probe, r0_probe, p1_probe, r1_probe));

    // 40,000 scatter entries × 8 bytes = ~320 KiB, plus ~2.5 MiB for the
    // 30,000 emitted output rows retained on `local_batches_res`, plus
    // 256 KiB working-set headroom forcing multi-level recursive
    // subdivision and bounded destination table reuse across leaves.
    let scatter_est = 40_000_usize * size_of::<(u32, u32)>() + 16 * 1024;
    let output_batches_est = 30_000_usize * 84;
    let tight_limit = base_bytes
        .saturating_add(scatter_est)
        .saturating_add(output_batches_est)
        .saturating_add(256 * 1024);

    let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        tight_limit,
    ))));
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<_>;
    let p0 = build_retained_flat_dict_partial(0, &aggs, &source_field, &pool_dyn);
    let p1 = build_retained_flat_dict_partial(10_000, &aggs, &source_field, &pool_dyn);
    let stats = Arc::new(RadixMergeStats::default());

    let batches = merge_partials_parallel_radix(
        vec![p0, p1],
        RadixMergeCtx {
            spec: &spec,
            target_partitions: 2,
            top_k: None,
            having_count_floor: None,
            work_diag: None,
            cancel: None,
            pool: &pool_dyn,
            merge_barrier: None,
            merge_stats: Some(Arc::clone(&stats)),
        },
    )
    .await
    .expect("bounded radix merge with recursive subdivision must succeed")
    .into_batches();

    assert_eq!(peak_pool.reserved(), 0, "pool must settle to 0");
    assert!(
        peak_pool.peak_reserved() <= tight_limit,
        "peak reserved {} exceeded tight limit {tight_limit}",
        peak_pool.peak_reserved()
    );
    let subdivisions = stats.subdivisions.load(Ordering::Relaxed);
    let max_depth = stats.max_depth.load(Ordering::Relaxed);
    let leaf_merges = stats.leaf_merges.load(Ordering::Relaxed);
    let dest_grows = stats.dest_table_grows.load(Ordering::Relaxed);
    assert!(
        subdivisions > 0 && max_depth >= 1,
        "expected recursive subdivision under tight pool, got subdivisions={subdivisions}, max_depth={max_depth}"
    );
    assert!(
        leaf_merges > dest_grows,
        "expected bounded destination table reuse across leaves (leaf_merges={leaf_merges} > dest_grows={dest_grows})"
    );

    let merged_map = batches_to_map(&batches);
    assert_eq!(merged_map.len(), 30_000);
    // 0..10_000 appear once, 10_000..20_000 appear twice, 20_000..30_000 appear once.
    let key_once = Some(format!(
        "https://bounded-merge.example.com/radix/subdiv/path/{:08}",
        42
    ));
    let key_twice = Some(format!(
        "https://bounded-merge.example.com/radix/subdiv/path/{:08}",
        15_000
    ));
    assert_eq!(merged_map.get(&key_once).copied(), Some(1));
    assert_eq!(merged_map.get(&key_twice).copied(), Some(2));
}

/// Builds a [`SessionContext`] configured with `pool`, `target_partitions`,
/// and `store` registered at `memory://test`.
///
/// # Panics
///
/// Panics if the static URL fails to parse or the DataFusion runtime fails to
/// build.
fn make_memory_test_session(
    store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> SessionContext {
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(pool)
        .build_arc()
        .expect("runtime");
    rt.register_object_store(url.as_ref(), store);
    SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(target_partitions),
        rt,
    )
}

/// Verifies live concurrent multi-worker overlap through a
/// `ControlledObjectStore` overlap barrier and clean settlement of both active
/// reads and memory reservations.
///
/// # Panics
///
/// Panics if execution fails or fewer than 2 workers overlap concurrently.
async fn verify_controlled_store_live_overlap(
    raw_store: Arc<dyn ObjectStore>,
    file_groups: Vec<FileGroup>,
    schema: &SchemaRef,
    session: &VortexSession,
) {
    use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

    let controlled_overlap = Arc::new(ControlledObjectStore::with_overlap_barrier(raw_store, 2));
    let overlap_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let overlap_ctx = make_memory_test_session(
        Arc::clone(&controlled_overlap) as Arc<dyn ObjectStore>,
        Arc::clone(&overlap_pool) as Arc<dyn MemoryPool>,
        4,
    );
    let exec = Arc::new(make_exec(
        schema,
        file_groups,
        session,
        AggregateOutputMode::Single,
        None,
    ));
    let batches = collect(exec, overlap_ctx.task_ctx())
        .await
        .expect("overlapping multi-worker scan must succeed");
    let total_rows: i64 = batches_to_map(&batches).values().sum();
    assert_eq!(total_rows, 4_000);
    assert!(
        controlled_overlap.peak_active() >= 2,
        "expected >= 2 simultaneous live workers in object-store reads, got {}",
        controlled_overlap.peak_active()
    );
    assert_eq!(controlled_overlap.current_active(), 0);
    assert_eq!(overlap_pool.reserved(), 0);
}

/// Verifies live in-flight cancellation while 2 workers are parked inside
/// object-store I/O holding admitted `FusedReservation`s.
///
/// # Panics
///
/// Panics if workers do not park, cancellation fails to propagate, or active
/// reads/reservations do not settle to 0.
async fn verify_controlled_store_in_flight_cancellation(
    raw_store: Arc<dyn ObjectStore>,
    file_groups: Vec<FileGroup>,
    schema: &SchemaRef,
    session: &VortexSession,
) {
    use tokio::sync::{Notify, watch};

    use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

    let park_ready = Arc::new(Notify::new());
    let (_release_tx, release_rx) = watch::channel(false);
    let controlled_park = Arc::new(
        ControlledObjectStore::with_overlap_barrier(raw_store, 0).with_park_gate(
            2,
            Arc::clone(&park_ready),
            release_rx,
        ),
    );
    let cancel_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let cancel_ctx = make_memory_test_session(
        Arc::clone(&controlled_park) as Arc<dyn ObjectStore>,
        Arc::clone(&cancel_pool) as Arc<dyn MemoryPool>,
        4,
    );
    let cancel_token = CancellationToken::new();
    let cancel_exec = Arc::new(
        make_exec(
            schema,
            file_groups,
            session,
            AggregateOutputMode::Single,
            None,
        )
        .with_test_hooks(DictExecTestHooks {
            cancel_override: Some(cancel_token.clone()),
            ..DictExecTestHooks::default()
        }),
    );
    let task_ctx = cancel_ctx.task_ctx();
    let handle = tokio::spawn(async move { collect(cancel_exec, task_ctx).await });

    tokio::time::timeout(Duration::from_secs(5), park_ready.notified())
        .await
        .expect("2 workers should park concurrently inside ControlledObjectStore");
    assert!(
        cancel_pool.reserved() > 0,
        "parked workers must hold live admitted reservations before cancellation"
    );
    cancel_token.cancel();

    let err = handle
        .await
        .expect("join")
        .expect_err("cancelled execution must return error");
    assert!(
        matches!(err, DataFusionError::Execution(ref msg) if msg.contains("cancelled")),
        "expected cancellation error, got {err:?}"
    );
    assert_eq!(
        cancel_pool.reserved(),
        0,
        "cancelled execution must settle PeakTrackingPool reserved bytes to 0"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while controlled_park.current_active() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        controlled_park.current_active(),
        0,
        "cancelled execution must drain all parked object-store reads to 0"
    );
}

/// Non-cheatable proof (d): live multi-worker overlap proven through
/// [`ControlledObjectStore::with_overlap_barrier`] and live in-flight
/// cancellation while workers are parked inside object-store I/O settling
/// both [`PeakTrackingPool::reserved`] and [`ControlledObjectStore::current_active`]
/// to `0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_multi_worker_overlap_and_in_flight_cancellation_via_controlled_object_store() {
    let (raw_store, file_groups, schema, session) =
        build_multi_file_vortex_fixture(4, 1_000, 32).await;
    verify_controlled_store_live_overlap(
        Arc::clone(&raw_store),
        file_groups.clone(),
        &schema,
        &session,
    )
    .await;
    verify_controlled_store_in_flight_cancellation(raw_store, file_groups, &schema, &session).await;
}

/// Verifies that radix partition bucket selection and recursive subdivision
/// bits are strictly disjoint from `FlatTagTable`'s 7-bit H2 tag
/// (`hash >> 57`), so every partition bucket preserves full 7-bit H2 SIMD
/// entropy across `2..=4,096` partitions.
#[test]
fn radix_partition_and_subdivision_bits_are_disjoint_from_h2_tag() {
    use super::{
        RADIX_HASH_BIT_END, RADIX_HASH_BIT_OFFSET, RADIX_HASH_MAX_BITS, radix_partition_index,
        radix_subdiv_bit_pos,
    };

    // 1. Changing any bit in `hash >> 57` (all 128 H2 tags) must NEVER
    //    alter `radix_partition_index(hash, num_parts)`.
    for num_parts in [2_usize, 16, 64, 128, 4_096] {
        for target_part in [0_usize, 1, num_parts / 2, num_parts - 1] {
            let base_hash = (u64::try_from(target_part).expect("part fits u64")
                << RADIX_HASH_BIT_OFFSET)
                | 0x0000_0000_00AB_CDEF_u64;
            let mut seen_h2_tags = [false; 128];
            for h2 in 0_u64..128 {
                let hash = (h2 << 57) | base_hash;
                assert_eq!(
                    radix_partition_index(hash, num_parts),
                    target_part,
                    "H2 tag {h2} must not correlate with partition bucket for num_parts={num_parts}"
                );
                let extracted_h2 = usize::try_from(hash >> 57).expect("h2 fits usize");
                seen_h2_tags[extracted_h2] = true;
            }
            assert!(
                seen_h2_tags.iter().all(|&seen| seen),
                "all 128 H2 tags must remain reachable within bucket {target_part} at num_parts={num_parts}"
            );
        }
    }

    // 2. Every recursive subdivision bit position must stay strictly inside
    //    `24..57`, never touching H2 tag bits `57..=63` or low table bits `0..24`.
    for step in 0..RADIX_HASH_MAX_BITS {
        let bit_pos = radix_subdiv_bit_pos(step);
        assert!(
            (RADIX_HASH_BIT_OFFSET..RADIX_HASH_BIT_END).contains(&bit_pos),
            "subdivision step {step} chose out-of-range bit {bit_pos}"
        );
        assert!(
            bit_pos < 57,
            "subdivision bit {bit_pos} must never overlap FlatTagTable H2 tag bits 57..=63"
        );
    }
}

/// Live concurrent radix merge overlap proof: spawns `>= 2` merge workers
/// synchronized through `Barrier::new(2)` inside `merge_partials_parallel_radix`,
/// proving real simultaneous merge execution (would deadlock if sequential
/// or `< 2` workers) and exact output + memory settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_concurrent_radix_merge_overlap_with_barrier() {
    use super::RadixMergeStats;

    let (_, file_groups, schema, session) = build_multi_file_vortex_fixture(1, 10, 5).await;
    let spec = Arc::new(make_spec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Single,
    ));
    let source_field = Arc::clone(&schema.fields()[0]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));

    let build_partial = |offset: usize| {
        let vals: Vec<String> = (offset..offset + 10_000)
            .map(|i| format!("https://overlap.example.com/radix/key/{i:06}"))
            .collect();
        let arr: arrow::array::ArrayRef = Arc::new(StringArray::from(vals));
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        acc.consume_fallback_arrow(&arr, None, &source_field, None, None)
            .expect("consume");
        let mut res = FusedReservation::new("test-overlap-src", &pool);
        res.sync_exact(acc.allocated_bytes()).expect("admit src");
        (acc, res)
    };

    let p0 = build_partial(0);
    let p1 = build_partial(5_000);
    let stats = Arc::new(RadixMergeStats::default());
    let barrier = Arc::new(Barrier::new(2));

    let retained = tokio::time::timeout(
        Duration::from_secs(5),
        merge_partials_parallel_radix(
            vec![p0, p1],
            RadixMergeCtx {
                spec: &spec,
                target_partitions: 2,
                top_k: None,
                having_count_floor: None,
                work_diag: None,
                cancel: None,
                pool: &pool,
                merge_barrier: Some(barrier),
                merge_stats: Some(Arc::clone(&stats)),
            },
        ),
    )
    .await
    .expect("2 merge workers must overlap concurrently at Barrier::new(2) without deadlock")
    .expect("concurrent radix merge must succeed");

    assert!(
        stats.merge_workers_spawned.load(Ordering::Relaxed) >= 2,
        "expected merge_workers_spawned >= 2, got {}",
        stats.merge_workers_spawned.load(Ordering::Relaxed)
    );
    assert!(
        pool.reserved() > 0,
        "output batches must retain memory reservation until yielded or dropped"
    );
    let batches = retained.into_batches();
    assert_eq!(
        pool.reserved(),
        0,
        "dropping RetainedBatches must settle pool to 0"
    );
    let merged = batches_to_map(&batches);
    assert_eq!(merged.len(), 15_000);
    assert_eq!(merged.values().sum::<i64>(), 20_000);
}

/// Live output-reservation retention proof: executes `FusedDictGroupExec`
/// over a multi-batch radix merge, polls the first batch from the live
/// stream while unemitted batches remain buffered inside the stream,
/// verifies `pool.reserved() > 0` while unemitted batches sit in the
/// stream, and verifies `pool.reserved() == 0` immediately on stream drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_output_reservation_retained_while_unemitted_batch_sits_in_stream_and_settles_on_drop()
{
    use datafusion::physical_plan::ExecutionPlan as _;
    use futures_util::StreamExt as _;

    let (store, file_groups, schema, session) =
        build_multi_file_vortex_fixture(2, 10_000, 20_000).await;
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    rt.register_object_store(url.as_ref(), store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
    let exec = Arc::new(make_exec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Single,
        None,
    ));

    let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute stream");
    let first_batch = stream
        .next()
        .await
        .expect("stream must yield at least one batch")
        .expect("first batch must succeed");
    assert!(first_batch.num_rows() > 0);
    assert!(
        pool.reserved() > 0,
        "unemitted batches sitting in stream must keep pool.reserved() > 0"
    );

    drop(stream);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping stream with unemitted batches must immediately settle pool.reserved() to 0"
    );
}

/// Single-batch output-reservation retention proof: verifies that
/// `RetainedBatches::pop_next()` retains the yielded batch's reservation
/// across yielding the single/final batch (`pool.reserved() > 0`) and
/// releases it only on the next poll (EOF -> `None`) or on `drop(stream)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_output_reservation_retained_across_single_batch_yield_and_settles_on_eof_or_drop() {
    use datafusion::physical_plan::ExecutionPlan as _;
    use futures_util::StreamExt as _;

    let (store, file_groups, schema, session) = build_multi_file_vortex_fixture(1, 200, 32).await;
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    rt.register_object_store(url.as_ref(), store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(1), rt);
    let exec = Arc::new(make_exec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Single,
        None,
    ));

    // 1. Poll single batch -> reservation stays held until EOF poll.
    let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute stream");
    let batch = stream
        .next()
        .await
        .expect("single-batch stream must yield one batch")
        .expect("batch ok");
    assert!(batch.num_rows() > 0);
    assert!(
        pool.reserved() >= batch.get_array_memory_size() && pool.reserved() > 0,
        "single-batch stream must retain emitted batch reservation until EOF/drop (reserved={}, batch={})",
        pool.reserved(),
        batch.get_array_memory_size()
    );
    assert!(
        stream.next().await.is_none(),
        "single-batch stream must end on second poll"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "single-batch stream must settle pool.reserved() to 0 on EOF"
    );
    drop(stream);

    // 2. Poll single batch -> drop stream directly without polling EOF.
    let mut stream2 = exec.execute(0, ctx.task_ctx()).expect("execute stream 2");
    let batch2 = stream2
        .next()
        .await
        .expect("second run yields one batch")
        .expect("batch 2 ok");
    assert!(
        pool.reserved() >= batch2.get_array_memory_size() && pool.reserved() > 0,
        "emitted final batch reservation must stay held before drop"
    );
    drop(stream2);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping stream holding emitted final batch must settle pool.reserved() to 0"
    );
}

/// Writes 2 sealed warehouse Vortex files (`part-0.vortex`, `part-1.vortex`)
/// into `dir_path` and returns `(expected_p0, expected_p1, file_sizes)`.
///
/// # Panics
///
/// Panics if batch construction, Vortex sealing, or file writing fails.
async fn write_partial_isolation_warehouse_files(
    dir_path: &std::path::Path,
    schema: &SchemaRef,
) -> (
    BTreeMap<Option<String>, i64>,
    BTreeMap<Option<String>, i64>,
    Vec<u64>,
) {
    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let rows_per_file = 500_usize;
    let distinct_urls = 32_usize;
    let mut expected_p0: BTreeMap<Option<String>, i64> = BTreeMap::new();
    let mut expected_p1: BTreeMap<Option<String>, i64> = BTreeMap::new();
    let mut file_sizes = Vec::with_capacity(2);
    for (file_idx, expected_map) in [(0_usize, &mut expected_p0), (1_usize, &mut expected_p1)] {
        let mut vals: Vec<Option<String>> = Vec::with_capacity(rows_per_file);
        for r in 0..rows_per_file {
            let val = if r % 50 == 0 {
                None
            } else {
                let key_id = (file_idx * 7 + r) % distinct_urls;
                Some(format!(
                    "https://example.com/vortex/dict/group/long-payload-segment/{key_id:06}"
                ))
            };
            *expected_map.entry(val.clone()).or_insert(0) += 1;
            vals.push(val);
        }
        let arr = Arc::new(StringArray::from(vals));
        let rb = RecordBatch::try_new(Arc::clone(schema), vec![arr]).expect("record batch");
        let rel_path = format!("part-{file_idx}.vortex");
        let rel_path_clone = rel_path.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let mut writer =
                BifrostVortexWriter::try_new(Vec::new(), rb.schema_ref(), &rel_path_clone, &[])
                    .expect("writer opens");
            writer.write(&rb).expect("batch writes");
            writer.finish(tenant, None).expect("writer seals").2
        })
        .await
        .expect("join blocking seal");
        std::fs::write(dir_path.join(&rel_path), &bytes).expect("write sealed file");
        file_sizes.push(u64::try_from(bytes.len()).expect("size fits u64"));
    }
    (expected_p0, expected_p1, file_sizes)
}

/// Constructs a real warehouse-backed [`FusedDictGroupExec`] in `Partial` mode
/// paired with a [`ControlledObjectStore`] that bypasses `part-0.vortex` and
/// parks `part-1.vortex` on `release_rx`.
///
/// # Panics
///
/// Panics if fixture storage cannot be unwrapped, the warehouse source is not
/// a [`VortexSource`], or the controlled store fails to install.
fn build_partial_isolation_exec(
    dir_path: &std::path::Path,
    schema: &SchemaRef,
    file_sizes: &[u64],
    park_ready: Arc<tokio::sync::Notify>,
    release_rx: tokio::sync::watch::Receiver<bool>,
) -> (
    Arc<FusedDictGroupExec>,
    Arc<crate::oracle::fused::test_support::ControlledObjectStore>,
) {
    use crate::oracle::fused::test_support::ControlledObjectStore;

    let tenant = *crate::oracle::exec::tests::FIXTURE_TENANT;
    let controlled_holder: Arc<std::sync::OnceLock<Arc<ControlledObjectStore>>> =
        Arc::new(std::sync::OnceLock::new());
    let Ok(raw_storage) = Arc::try_unwrap(BifrostStorage::for_test(dir_path, true)) else {
        panic!("fresh fixture storage must be unshared");
    };
    let storage = raw_storage.with_objects_for_test({
        let controlled_holder = Arc::clone(&controlled_holder);
        move |inner| {
            let controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(inner, 0)
                    .with_bypass_path("part-0.vortex")
                    .with_park_gate(1, park_ready, release_rx),
            );
            let _ = controlled_holder.set(Arc::clone(&controlled));
            controlled as Arc<dyn ObjectStore>
        }
    });
    let controlled_store = Arc::clone(
        controlled_holder
            .get()
            .expect("ControlledObjectStore installed"),
    );
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", dir_path.display()),
    ));
    let bound_file_source = crate::oracle::vortex_scan::vortex_source(
        &HotObjects::Warehouse(warehouse),
        tenant,
        schema,
    );
    let bound_vortex_source = Arc::new(
        (bound_file_source.as_ref() as &dyn std::any::Any)
            .downcast_ref::<VortexSource>()
            .expect("warehouse source must be VortexSource")
            .clone(),
    );
    let partitioned_groups = vec![
        FileGroup::new(vec![PartitionedFile::new("part-0.vortex", file_sizes[0])]),
        FileGroup::new(vec![PartitionedFile::new("part-1.vortex", file_sizes[1])]),
    ];
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    let fsc = FileScanConfigBuilder::new(url, Arc::clone(&bound_vortex_source) as Arc<_>)
        .with_file_groups(partitioned_groups)
        .build();
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let exec = Arc::new(FusedDictGroupExec::from_spec(FusedDictGroupSpec {
        file_scan_config: fsc,
        vortex_source: bound_vortex_source,
        source_scan_col: 0,
        source_field: Arc::clone(&schema.fields()[0]),
        key_expr: None,
        key_output_type: DataType::Utf8,
        aggs: vec![DictGroupAggKind::CountStar],
        output_mode: AggregateOutputMode::Partial,
        output_schema: out_schema,
        has_filter: false,
    }));
    (exec, controlled_store)
}

/// Multi-partition `AggregateOutputMode::Partial` isolation proof: binds a
/// REAL warehouse [`VortexSource`] carrying [`VortexAttemptSession`] /
/// [`VortexAttemptContext`] (so `bind_source_attempt_context` mutates the
/// live attempt token checked by `TenantVortexReaderFactory`,
/// `ImmutableSegmentUnwrapCache`, and `FrontCodedDictCache`), keeps
/// partition 1 deterministically parked inside active scan/preparation via
/// [`ControlledObjectStore`] while partition 0 completes and drops its
/// `CancelOnDropGuard`, then releases partition 1 and proves partition 1
/// finishes cleanly with exact row parity and `0` pool/store settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_mode_concurrent_partitions_do_not_poison_siblings_on_completion() {
    use datafusion::physical_plan::ExecutionPlan as _;
    use futures_util::StreamExt as _;
    use tokio::sync::{Notify, watch};

    let dir = tempfile::tempdir().expect("tempdir");
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let (expected_p0, expected_p1, file_sizes) =
        write_partial_isolation_warehouse_files(dir.path(), &schema).await;

    // Bypass part-0.vortex so partition 0 completes freely while partition 1
    // (part-1.vortex) parks deterministically inside ControlledObjectStore.
    let park_ready = Arc::new(Notify::new());
    let (release_tx, release_rx) = watch::channel(false);
    let (exec, controlled_store) = build_partial_isolation_exec(
        dir.path(),
        &schema,
        &file_sizes,
        Arc::clone(&park_ready),
        release_rx,
    );

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = make_memory_test_session(
        Arc::clone(&controlled_store) as Arc<dyn ObjectStore>,
        Arc::clone(&pool),
        2,
    );

    // 1. Start partition 1 FIRST and wait until it is deterministically
    //    parked inside ControlledObjectStore on part-1.vortex.
    let p1_exec = Arc::clone(&exec);
    let p1_ctx = ctx.task_ctx();
    let p1_task = tokio::spawn(async move {
        let mut p1_stream = p1_exec.execute(1, p1_ctx).expect("execute p1");
        let mut batches = Vec::new();
        while let Some(res) = p1_stream.next().await {
            batches.push(res?);
        }
        drop(p1_stream);
        Ok::<_, DataFusionError>(batches)
    });
    tokio::time::timeout(Duration::from_secs(5), park_ready.notified())
        .await
        .expect("partition 1 must park inside ControlledObjectStore");
    assert!(
        controlled_store.current_active() >= 1,
        "partition 1 must be actively parked in ControlledObjectStore"
    );

    // 2. While partition 1 is parked, start, drain, and drop partition 0
    //    so its per-partition CancelOnDropGuard fires. If partition 0 had
    //    bound its partition-local `exec_cancel` into the shared
    //    VortexAttemptSession, dropping p0_stream would cancel the shared
    //    attempt token and poison partition 1 upon release.
    let mut p0_stream = exec.execute(0, ctx.task_ctx()).expect("execute p0");
    let mut p0_batches = Vec::new();
    while let Some(res) = p0_stream.next().await {
        p0_batches.push(res.expect("partition 0 batch must succeed"));
    }
    drop(p0_stream);

    // 3. Release partition 1 and assert it finishes cleanly with exact
    //    per-key row parity (NOT cancelled by partition 0's drop guard).
    release_tx.send(true).expect("release partition 1");
    let p1_batches = tokio::time::timeout(Duration::from_secs(5), p1_task)
        .await
        .expect("partition 1 must finish within 5s")
        .expect("partition 1 task join")
        .expect("partition 1 must not be cancelled by sibling completion");

    assert_eq!(
        batches_to_map(&p0_batches),
        expected_p0,
        "partition 0 row parity mismatch"
    );
    assert_eq!(
        batches_to_map(&p1_batches),
        expected_p1,
        "partition 1 row parity mismatch"
    );
    assert_eq!(
        controlled_store.current_active(),
        0,
        "all object-store reads must settle to 0"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "pool must settle to 0 after both partitions finish"
    );
}

/// Real in-flight active-stream-drop cancellation proof: runs
/// `FusedDictGroupExec` with NO external parent cancellation token and with
/// `ControlledObjectStore`'s park gate left permanently CLOSED, drops the
/// live stream while workers are parked holding admitted reservations, and
/// verifies that both `PeakTrackingPool::reserved()` and
/// `ControlledObjectStore::current_active()` settle to `0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_active_stream_drop_cancels_in_flight_workers_with_closed_gate_and_settles_to_zero() {
    use datafusion::physical_plan::ExecutionPlan as _;
    use futures_util::StreamExt as _;
    use tokio::sync::{Notify, watch};

    use crate::oracle::fused::test_support::{ControlledObjectStore, PeakTrackingPool};

    let (raw_store, file_groups, schema, session) =
        build_multi_file_vortex_fixture(4, 1_000, 32).await;
    let park_ready = Arc::new(Notify::new());
    // Gate stays CLOSED for the entire test (never signaled).
    let (_release_tx, release_rx) = watch::channel(false);
    let controlled_park = Arc::new(
        ControlledObjectStore::with_overlap_barrier(raw_store, 0).with_park_gate(
            2,
            Arc::clone(&park_ready),
            release_rx,
        ),
    );
    let cancel_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let cancel_ctx = make_memory_test_session(
        Arc::clone(&controlled_park) as Arc<dyn ObjectStore>,
        Arc::clone(&cancel_pool) as Arc<dyn MemoryPool>,
        4,
    );
    // No `cancel_override` or external parent CancellationToken.
    let exec = Arc::new(make_exec(
        &schema,
        file_groups,
        &session,
        AggregateOutputMode::Single,
        None,
    ));
    let mut stream = exec
        .execute(0, cancel_ctx.task_ctx())
        .expect("execute stream");

    // Poll the live stream until 2 workers park inside ControlledObjectStore.
    tokio::select! {
        item = stream.next() => {
            panic!("stream unexpectedly finished while ControlledObjectStore gate was closed: {item:?}");
        }
        () = async {
            tokio::time::timeout(Duration::from_secs(5), park_ready.notified())
                .await
                .expect("2 workers should park concurrently inside ControlledObjectStore");
        } => {}
    }

    assert!(
        cancel_pool.reserved() > 0,
        "parked workers must hold live admitted reservations before stream drop"
    );
    assert!(
        controlled_park.current_active() >= 2,
        "expected >= 2 parked object-store reads before stream drop, got {}",
        controlled_park.current_active()
    );

    // Drop the active stream directly with the park gate still CLOSED.
    drop(stream);

    // Allow aborted worker tasks to unwind on the runtime and settle all
    // reservations and active object-store reads to 0.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while cancel_pool.reserved() != 0 || controlled_park.current_active() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "active stream drop did not settle within 5s (reserved={}, active={})",
            cancel_pool.reserved(),
            controlled_park.current_active()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        cancel_pool.reserved(),
        0,
        "active stream drop must settle PeakTrackingPool reserved bytes to 0"
    );
    assert_eq!(
        controlled_park.current_active(),
        0,
        "active stream drop must drain all parked object-store reads to 0"
    );
}

/// Runs one `FrontLightWorkerState` over `(vals, codes, validity)` and merges
/// via `OwnerFold`, returning each group's `(count, sum)` keyed by its string
/// key (`None` for the NULL group).
///
/// # Panics
///
/// Panics if the worker cannot open, a leaf is declined, or the merge fails.
fn run_fl_direct_merge(
    aggs: Vec<DictGroupAggKind>,
    vals: vortex::array::ArrayRef,
    codes: vortex::array::ArrayRef,
    validity: vortex::array::validity::Validity,
) -> BTreeMap<Option<String>, (i64, i64)> {
    run_fl_worker_merge(aggs, (vals, codes, validity), false, false).0
}

/// Builds the production [`super::FrontLightScanShared`] for one nullable
/// `url` key with `aggs`, over an empty scan on `pool`, together with its spec
/// and the 2-word (or, with `use_4w_layout`, wide 4-word) count layout.
///
/// # Panics
///
/// Panics if the layout or phase plan cannot be built, or if the 4-word
/// layout does not have two key words and no validity slot.
fn make_fl_worker_test_shared(
    aggs: Vec<DictGroupAggKind>,
    use_4w_layout: bool,
    pool: &Arc<dyn MemoryPool>,
) -> (
    Arc<FusedDictGroupSpec>,
    Arc<super::EngineCountLayout>,
    Arc<super::FrontLightScanShared>,
) {
    use super::{
        EngineCountLayout, FRONT_LIGHT_PBITS, FrontLightScanShared, MorselScheduler,
        SharedFileScanPool,
    };
    use crate::oracle::engine::t1::T1Plan;

    let mut spec = make_spec(
        &Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)])),
        Vec::new(),
        &VortexSession::empty(),
        AggregateOutputMode::Final,
    );
    let mut out_fields = vec![Field::new("url", DataType::Utf8, true)];
    for (idx, _) in aggs.iter().enumerate() {
        out_fields.push(Field::new(format!("c{idx}"), DataType::Int64, false));
    }
    spec.aggs = aggs;
    spec.output_schema = Arc::new(Schema::new(out_fields));
    let spec = Arc::new(spec);
    let lay = Arc::new(if use_4w_layout {
        let l =
            EngineCountLayout::try_new_with_config(&spec, &spec.file_scan_config, None, None, None)
                .map(EngineCountLayout::with_reference_costs)
                .expect("4w lay");
        assert_eq!((l.desc.words, l.desc.key_words), (4, 2));
        assert!(l.desc.validity.is_none());
        l
    } else {
        EngineCountLayout::try_new(&spec, None, None).expect("lay")
    });
    let shared = Arc::new(FrontLightScanShared {
        scheduler: Arc::new(MorselScheduler::new(&spec.file_scan_config, 1)),
        scan_pool: Arc::new(SharedFileScanPool::empty()),
        parallel_row_range: false,
        vortex_source: Arc::clone(&spec.vortex_source),
        file_scan_config: spec.file_scan_config.clone(),
        key_scan_cols: vec![0],
        key_fields: vec![Arc::clone(&spec.source_field)],
        layout: Arc::clone(&lay),
        object_store: Arc::new(InMemory::new()),
        cancel: None,
        work_diag: None,
        substrate: None,
        pool: Arc::clone(pool),
        next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        allow_fp_only: false,
        t1_plan: T1Plan::default(),
        pbits: FRONT_LIGHT_PBITS,
        t1_words: 4_096,
        front_words: 1_024,
        slab_depot: crate::oracle::engine::block_store::SlabDepot::new(pool),
        worker_barrier: None,
        active_workers: None,
    });
    (spec, lay, shared)
}

/// Opens a [`super::FrontLightWorkerState`] over `shared` writing through
/// `t1` and `fl_buf`, with every reservation charged to `pool`.
///
/// # Panics
///
/// Panics if [`FrontLight`](crate::oracle::engine::front_light::FrontLight) or
/// the block store cannot open.
fn make_fl_test_worker<'a>(
    shared: &'a super::FrontLightScanShared,
    spec: &FusedDictGroupSpec,
    lay: &super::EngineCountLayout,
    pool: &Arc<dyn MemoryPool>,
    t1: crate::oracle::engine::t1::T1<'a>,
    fl_buf: &'a mut [u64],
) -> super::FrontLightWorkerState<'a> {
    use super::{FRONT_LIGHT_PARTS, FrontLightWorkerState, WorkerScanCounts};
    use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use vortex::array::VortexSessionExecute as _;

    FrontLightWorkerState {
        shared,
        t1,
        front: crate::oracle::engine::front_light::FrontLight::try_open(
            fl_buf,
            lay.front_plan.clone(),
        )
        .expect("fl"),
        store: crate::oracle::engine::block_store::BlockStore::new(
            FRONT_LIGHT_PARTS,
            lay.desc.words,
            FusedReservation::new("b", pool),
        )
        .expect("bs"),
        lane: PreparedLaneStorage::new(Some(FusedReservation::new("l", pool))),
        ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
        dict_cache: HashMap::new(),
        tuple_part_cache: HashMap::new(),
        local_parts: Vec::new(),
        part_charge: super::RetainedPartCharge::new(pool),
        scan_counts: WorkerScanCounts::default(),
        segments_scanned: 0,
        input_rows: 0,
        null_rows: 0,
        claim_seq: 0,
        claim_rows: 0,
        multi_u32_scratch: vec![[0_u32; 1_024]],
        multi_mask_scratch: vec![[false; 1_024]],
        direct_writes: (0, 0, 0),
    }
}

/// Helper running `FrontLightWorkerState` with optional 4-word non-nullable
/// layout over a `4,096`-word opened `FrontLight`, returning
/// `(group_map, worker_null_rows)`. With `decline`, the claim first routes to
/// `FrontLight` on that storage, then `FrontLight` declines its first
/// non-skipped tile, so the worker resumes direct from that tile.
///
/// # Panics
///
/// Panics if opening `T1`, consuming the claim, or finishing `FrontLight` or
/// `T1` fails, if the worker declines the claim, if a `decline` claim would not
/// route to `FrontLight` or writes no direct record, or if the merge leaves a
/// reservation unsettled.
fn run_fl_worker_merge(
    aggs: Vec<DictGroupAggKind>,
    (vals, codes, validity): (
        vortex::array::ArrayRef,
        vortex::array::ArrayRef,
        vortex::array::validity::Validity,
    ),
    use_4w_layout: bool,
    decline: bool,
) -> (BTreeMap<Option<String>, (i64, i64)>, u64) {
    use crate::oracle::engine::front_light::SingleClaimRoute;
    use crate::oracle::engine::t1::{T1, T1Plan};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let (spec, lay, shared) = make_fl_worker_test_shared(aggs, use_4w_layout, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 4_096]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    if decline {
        let route = lay.front_plan.single_claim_route(
            w.front.storage_words(),
            codes.len() as u64,
            vals.len(),
        );
        assert_eq!(
            route,
            SingleClaimRoute::Front,
            "claim must reach FrontLight before it declines"
        );
        w.front.decline_new_parts();
    }
    assert!(
        w.try_consume_single_dict_leaf(&vals, codes, &[validity])
            .expect("consume")
    );
    let direct = w.direct_writes.0 + w.direct_writes.1;
    assert!(!decline || direct > 0, "declined tile resumes direct");
    let null_rows = w.null_rows;
    let (mut st, mut t1, local_parts) = (w.store, w.t1, w.local_parts);
    w.front.finish(&mut t1, &mut st).expect("fl finish");
    let state = t1.suspend();
    drop((w.lane, w.dict_cache, w.part_charge, shared));
    let resident = (st, state, std::mem::take(&mut t1_buf));
    (
        merge_fl_worker_store_to_map(resident, local_parts, lay, spec, &pool),
        null_rows,
    )
}

/// Retains one worker's `(store, T1 state, T1 storage)` as
/// [`super::WorkerPartitions`] and folds it through `OwnerFold` into `(key -> (c0, c1))`.
///
/// # Panics
///
/// Panics if retention, a fold, an output column downcast, or charge release fails.
fn merge_fl_worker_store_to_map(
    (st, state, buf): (
        crate::oracle::engine::block_store::BlockStore,
        crate::oracle::engine::t1::T1State,
        Vec<u64>,
    ),
    local_parts: Vec<(u32, super::WorkerPartEntry)>,
    lay: Arc<super::EngineCountLayout>,
    spec: Arc<FusedDictGroupSpec>,
    pool: &Arc<dyn MemoryPool>,
) -> BTreeMap<Option<String>, (i64, i64)> {
    use super::{
        EngineMergeShared, EnginePartitionInput, FRONT_LIGHT_PARTS, FRONT_LIGHT_PBITS,
        MergeWorkerOut, WorkerPartitions, fold_engine_partition,
    };

    let storage = crate::oracle::engine::resident::T1StorageGuard {
        buf,
        res: crate::oracle::memory::TrackedReservation::new("fl_t1", pool),
        region: crate::oracle::memory::RegionDepot::governing(pool),
    };
    let parts = WorkerPartitions::retain(st, storage, state, &lay.desc, &CancellationToken::new())
        .expect("retain");
    let mut parts_by_id: Vec<_> = (0..local_parts.len()).map(|_| None).collect();
    for (pid, entry) in local_parts {
        parts_by_id[pid as usize] = entry.into_single();
    }
    let merge_shared = EngineMergeShared {
        stores: vec![parts],
        parts_by_id,
        layout: lay,
        spec,
        pbits: FRONT_LIGHT_PBITS,
        top_k: None,
        global_floor: None,
        next_part: std::sync::atomic::AtomicUsize::new(0),
        cancel: CancellationToken::new(),
        cancel_flag: crate::oracle::engine::topk::CancelFlag::new(CancellationToken::new()),
        pool: Arc::clone(pool),
        work_diag: None,
        render_metrics: None,
    };
    let input = EnginePartitionInput::new(
        &merge_shared.stores,
        &merge_shared.layout.desc,
        &merge_shared.cancel_flag,
    );
    let (mut fc_scratch, mut reusable, mut out) = (None, None, MergeWorkerOut::new("m", pool));
    for p in 0..FRONT_LIGHT_PARTS {
        fold_engine_partition(
            (0, p, 64),
            &input,
            &merge_shared,
            &mut fc_scratch,
            &mut reusable,
            &mut out,
        )
        .expect("fold");
    }
    let mut map = BTreeMap::new();
    for rb in &out.batches {
        let ks = rb
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("ks");
        let c0 = rb
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c0");
        let c1 = rb
            .columns()
            .get(2)
            .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
        for row in 0..rb.num_rows() {
            let k = (!ks.is_null(row)).then(|| ks.value(row).to_owned());
            let v1 = c1.map_or(c0.value(row), |a| a.value(row));
            map.insert(k, (c0.value(row), v1));
        }
    }
    drop((out, reusable, merge_shared));
    assert_eq!(pool.reserved(), 0);
    map
}

/// A Direct `FrontLight` claim counts `COUNT(*)` over every row, including
/// rows whose dictionary entry is NULL, and `COUNT(col)` only over non-NULL
/// entries, while rows with an invalid code count under the NULL group.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn test_front_light_direct_claim_count_star_and_count_col() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let dict_vals: Vec<Option<&str>> = (0..4_096)
        .map(|i| {
            if i == 1 {
                None
            } else {
                Some(if i % 2 == 0 { "even" } else { "odd" })
            }
        })
        .collect();
    let vals = VarBinViewArray::from_iter(
        dict_vals,
        vortex::dtype::DType::Utf8(vortex::dtype::Nullability::Nullable),
    )
    .into_array();
    let codes = PrimitiveArray::from_iter([0_u32, 1, 2, 3, 0, 1]).into_array();
    let validity = Validity::Array(
        vortex::array::arrays::BoolArray::from_iter([true, true, true, false, true, true])
            .into_array(),
    );

    let map_star = run_fl_direct_merge(
        vec![DictGroupAggKind::CountStar],
        vals.clone(),
        codes.clone(),
        validity.clone(),
    );
    assert_eq!(map_star.get(&Some("even".to_owned())), Some(&(3, 3)));
    assert_eq!(map_star.get(&None), Some(&(3, 3)));

    let map_both = run_fl_direct_merge(
        vec![DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol],
        vals,
        codes,
        validity,
    );
    assert_eq!(map_both.get(&Some("even".to_owned())), Some(&(3, 3)));
    assert_eq!(map_both.get(&None), Some(&(3, 0)));
}

/// A Direct `FrontLight` claim over a dictionary larger than the per-code
/// counter domain still merges codes on both sides of the domain boundary
/// into their exact string groups.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn test_front_light_direct_claim_past_percode_domain() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let big_len = crate::oracle::engine::countwalk::PERCODE_CODE_DOMAIN + 32;
    let dict_vals: Vec<String> = (0..big_len)
        .map(|i| {
            if i == 5 || i == big_len - 1 {
                "hot".to_owned()
            } else {
                format!("k-{i}")
            }
        })
        .collect();
    let vals = VarBinViewArray::from_iter_str(dict_vals.iter().map(String::as_str)).into_array();
    let last_code = u32::try_from(big_len - 1).expect("u32");
    let codes = PrimitiveArray::from_iter([5_u32, last_code, 7, 5]).into_array();
    let map = run_fl_direct_merge(
        vec![DictGroupAggKind::CountStar],
        vals,
        codes,
        Validity::AllValid,
    );
    assert_eq!(map.get(&Some("hot".to_owned())), Some(&(3, 3)));
    assert_eq!(map.get(&Some("k-7".to_owned())), Some(&(1, 1)));
}

/// The compact 4-word `FrontLight` layout counts invalid codes and NULL
/// dictionary entries as worker NULL rows exactly once and folds the
/// remaining rows into exact per-string `COUNT(*)` groups.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn test_front_light_compact_4_word_count_star_with_nulls() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let vals = VarBinViewArray::from_iter(
        [Some("a"), None, Some("b")],
        vortex::dtype::DType::Utf8(vortex::dtype::Nullability::Nullable),
    )
    .into_array();
    let codes = PrimitiveArray::from_iter([0_u32, 1, 2, 0, 2]).into_array();
    let val = Validity::Array(BoolArray::from_iter([true, true, true, false, true]).into_array());
    let (map, null_rows) = run_fl_worker_merge(
        vec![DictGroupAggKind::CountStar],
        (vals, codes, val),
        true,
        false,
    );
    assert_eq!(null_rows, 2);
    assert_eq!(map.get(&Some("a".to_owned())), Some(&(1, 1)));
    assert_eq!(map.get(&Some("b".to_owned())), Some(&(2, 2)));
}

/// Consumes each `(dict, codes)` claim in order through one 4-word worker
/// whose held `T1` (`plan`, pinned to [`super::FRONT_LIGHT_PBITS`]) may enter
/// bypass mid-claim, runs `after`, finishes, and returns `(groups, records)`.
/// Asserts every fingerprint's records land only in the partition its route
/// hash selects, with the claims' exact count and minimum rep, and that every
/// reservation settles. Expected reps assume parts register in first-claim
/// order. `pool_bytes` sizes the greedy pool.
///
/// # Panics
///
/// Panics if worker setup, any claim, the drain, or an exactness or
/// reservation-settlement assertion fails.
pub(super) fn fl_claims_fold(
    pool_bytes: usize,
    dicts: &[Vec<String>],
    claims: &[(usize, Vec<u32>)],
    mut plan: crate::oracle::engine::t1::T1Plan,
    after: impl FnOnce(&mut super::FrontLightWorkerState<'_>),
) -> (usize, usize) {
    use crate::oracle::engine::key::{CodeRepresentative, KeyHash, fp128_bytes};
    use crate::oracle::engine::owner::PartitionInput as _;
    use crate::oracle::engine::t1::T1;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_bytes));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 16_384], vec![0_u64; 1_024]);
    let pbits = super::FRONT_LIGHT_PBITS;
    plan.pinned_partition_bits = Some(pbits);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, plan).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let vals: Vec<_> = dicts
        .iter()
        .map(|d| VarBinViewArray::from_iter_str(d.iter().map(String::as_str)).into_array())
        .collect();
    let (mut want, mut parts) = (BTreeMap::new(), Vec::new());
    for (d, codes) in claims {
        w.claim_seq += 1;
        let ca = PrimitiveArray::from_iter(codes.iter().copied()).into_array();
        let ok = w.try_consume_single_dict_leaf(&vals[*d], ca, &[Validity::AllValid]);
        assert!(ok.expect("consume"));
        let part = parts.iter().position(|p| p == d).unwrap_or_else(|| {
            parts.push(*d);
            parts.len() - 1
        });
        for &c in codes {
            let rep = CodeRepresentative::new(u32::try_from(part).expect("u32"), c).word();
            let fp = fp128_bytes(dicts[*d][c as usize].as_bytes());
            let home = KeyHash::of(&fp[..lay.desc.route_words.min(2)]).partition(u32::from(pbits));
            let e = want.entry(fp).or_insert((home, 0, u64::MAX));
            (e.1, e.2) = (e.1 + 1, e.2.min(rep));
        }
    }
    after(&mut w);
    let mut st = w.store;
    w.front.finish(&mut w.t1, &mut st).expect("fl finish");
    w.t1.finish(&mut st).expect("t1 finish");
    let mut got = BTreeMap::new();
    for p in 0..u32::try_from(super::FRONT_LIGHT_PARTS).expect("u32") {
        st.visit_partition(p, &mut |sl| {
            for &[lo, hi, n, rep] in sl.as_chunks::<4>().0 {
                let e = got.entry([lo, hi]).or_insert((p, 0, u64::MAX));
                assert_eq!(e.0, p, "fingerprint split across partitions");
                (e.1, e.2) = (e.1 + n, e.2.min(rep));
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .expect("visit");
    }
    assert_eq!(got, want, "route partition, count, and rep");
    let (groups, records) = (got.len(), st.total_records());
    drop((st, w.lane, w.dict_cache, w.part_charge, shared));
    assert_eq!(pool.reserved(), 0);
    (groups, records)
}

/// A short claim on the dictionary bound in `FrontLight` is re-admitted and
/// streams direct, leaving the bound part untouched and counting its NULL
/// rows (row-masked and NULL entries) exactly once.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn test_fl_short_claim_on_bound_dictionary_streams_direct_counting_nulls_once() {
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::{DType, Nullability};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let dict = (0..1_024).map(|i| (i != 1).then(|| format!("v{i}")));
    let vals = VarBinViewArray::from_iter(dict, DType::Utf8(Nullability::Nullable)).into_array();
    let first = PrimitiveArray::from_iter((0..2_048_u32).map(|i| (i * 7) % 1_024)).into_array();
    let ok = w.try_consume_single_dict_leaf(&vals, first, &[Validity::AllValid]);
    assert!(ok.expect("first"));
    let bound = w.front.bound_counted_rows_mut().copied();
    let before = w.null_rows;
    w.claim_seq += 1;
    let codes = PrimitiveArray::from_iter([0_u32, 1, 1, 2, 3]).into_array();
    let mask = Validity::Array(BoolArray::from_iter([true, true, true, false, true]).into_array());
    let ok = w.try_consume_single_dict_leaf(&vals, codes, &[mask]);
    assert!(ok.expect("second"));
    assert_eq!(
        w.front.bound_counted_rows_mut().copied(),
        bound,
        "short claim never reaches FrontLight"
    );
    assert_eq!(w.null_rows - before, 3, "2 NULL-entry rows + 1 masked");
}

/// Four 16,384-row spans of one scheduled 65,536-row claim over a
/// 131,072-code dictionary (too few rows each, enough together) route to
/// `FrontLight` from the first span: no record reaches `T1` before
/// `FrontLight` finishes, and every row is counted exactly once.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn test_fl_split_claim_routes_first_span_front_on_scheduled_claim_rows() {
    use crate::oracle::engine::owner::PartitionInput as _;
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    let (span_rows, codes_len) = (16_384_u32, 131_072_u32);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let (spec, lay, shared) =
        make_fl_worker_test_shared(vec![DictGroupAggKind::CountStar], true, &pool);
    let plan = &lay.front_plan;
    assert!(
        plan.single_claim_words(u64::from(span_rows), codes_len as usize)
            .is_none()
    );
    assert!(
        plan.single_claim_words(u64::from(4 * span_rows), codes_len as usize)
            .is_some()
    );
    let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
    let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
    let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
    let dict: Vec<_> = (0..codes_len).map(|i| format!("v{i}")).collect();
    let vals = VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
    (w.claim_seq, w.claim_rows) = (1, u64::from(4 * span_rows));
    for span in 0..4 {
        let codes = (0..span_rows).map(|i| (span * span_rows + i) * 2 % codes_len);
        let ca = PrimitiveArray::from_iter(codes).into_array();
        assert!(
            w.try_consume_single_dict_leaf(&vals, ca, &[Validity::AllValid])
                .expect("span")
        );
        let direct = (w.t1.len(), w.t1.flushes(), w.store.total_records());
        assert_eq!(direct, (0, 0, 0), "span {span} routed Direct");
    }
    let mut st = w.store;
    w.front.finish(&mut w.t1, &mut st).expect("fl finish");
    w.t1.finish(&mut st).expect("t1 finish");
    let (mut groups, mut rows) = (0_u64, 0_u64);
    for p in 0..u32::try_from(super::FRONT_LIGHT_PARTS).expect("u32") {
        st.visit_partition(p, &mut |sl| {
            for &[_, _, n, _] in sl.as_chunks::<4>().0 {
                (groups, rows) = (groups + 1, rows + n);
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .expect("visit");
    }
    assert_eq!(
        (groups, rows),
        (u64::from(4 * span_rows), u64::from(4 * span_rows))
    );
    drop((st, w.lane, w.dict_cache, w.part_charge, shared));
    assert_eq!(pool.reserved(), 0);
}

/// A claim routed to `FrontLight` whose first tile is all row-NULL (skipped,
/// its NULLs credited) and whose next tile `FrontLight` genuinely declines
/// (its decline latch is set after the claim routes to it) resumes direct at
/// that tile: every non-NULL row is
/// counted once and NULL rows (row-masked and NULL entries, including the
/// declined tile's) are credited exactly once.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn test_fl_mid_claim_decline_resumes_direct_without_duplicates() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::{DType, Nullability};

    let dict = (0..2_048).map(|i| (i != 1).then(|| format!("v{i}")));
    let vals = VarBinViewArray::from_iter(dict, DType::Utf8(Nullability::Nullable)).into_array();
    let codes: Vec<u32> = (0..1_024)
        .chain(0..2_048)
        .chain([1; 10])
        .chain(0..8)
        .collect();
    let mask: Vec<bool> = (0..codes.len()).map(|i| i >= 1_024).collect();
    let (codes, mask) = (
        PrimitiveArray::from_iter(codes).into_array(),
        BoolArray::from_iter(mask).into_array(),
    );
    let input = (vals, codes, Validity::Array(mask));
    let (map, null_rows) =
        run_fl_worker_merge(vec![DictGroupAggKind::CountStar], input, true, true);
    assert_eq!(
        null_rows,
        1_024 + 12,
        "skipped tile, then 12 rows of code 1's NULL entry"
    );
    assert_eq!(map.len(), 2_047);
    for i in 0..2_048 {
        let want = (i != 1).then_some(if i < 8 { (2, 2) } else { (1, 1) });
        assert_eq!(map.get(&Some(format!("v{i}"))).copied(), want, "v{i}");
    }
}

/// A production [`FrontLight`](crate::oracle::engine::front_light::FrontLight)
/// worker's prepared lane storage charges the query pool: nothing at open,
/// one charge on the first claim that the second claim reuses, a refusal on
/// the lane reservation when the pool admits the opened worker but not its
/// first lane decode, and a zero balance once the worker drops.
///
/// # Panics
///
/// Panics if a worker cannot open, or if a lane charge, refusal, or pool
/// balance differs from the expectation.
#[test]
fn front_light_worker_lane_storage_charges_query_pool_on_first_use() {
    use crate::oracle::engine::t1::{T1, T1Plan};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;

    /// Opens production worker scratch on a `limit`-byte pool, makes two
    /// claims of `codes` over `vals` through its lane, and returns the pool
    /// bytes once opened, the claim result, and the pool balance once
    /// everything drops. The claim result is `Ok([first, second])` with the
    /// lane charge after each claim, or `Err(text)` with the refusal of the
    /// first claim the pool declined (the second claim never runs then).
    ///
    /// # Panics
    ///
    /// Panics if the scratch, `T1`, or the test worker cannot open, if the
    /// lane is charged before its first claim, or if a claim is declined.
    fn run(
        limit: usize,
        vals: &vortex::array::ArrayRef,
        codes: &vortex::array::ArrayRef,
    ) -> (usize, Result<[usize; 2], String>, usize) {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let aggs = vec![DictGroupAggKind::CountStar];
        let (spec, lay, shared) = make_fl_worker_test_shared(aggs, false, &pool);
        let scratch = super::alloc_worker_engine_scratch(0, &shared).expect("scratch");
        let (mut t1_buf, mut fl_buf) = (vec![0_u64; 4_096], vec![0_u64; 1_024]);
        let t1 = T1::try_open(&mut t1_buf, &lay.desc, T1Plan::default()).expect("t1");
        let mut w = make_fl_test_worker(&shared, &spec, &lay, &pool, t1, &mut fl_buf);
        w.lane = scratch.lane;
        assert_eq!(w.lane.reserved_bytes(), 0);
        let opened = pool.reserved();
        let mut claim = || {
            w.try_consume_single_dict_leaf(vals, codes.clone(), &[Validity::NonNullable])
                .map(|claimed| {
                    assert!(claimed);
                    w.lane.reserved_bytes()
                })
                .map_err(|e| e.to_string())
        };
        let charged = claim().and_then(|first| claim().map(|second| [first, second]));
        drop(w);
        drop((scratch.store, scratch.buf, scratch.reservation, shared));
        (opened, charged, pool.reserved())
    }
    let vals = VarBinViewArray::from_iter_str(["even", "odd"]).into_array();
    let codes = PrimitiveArray::from_iter((0..2_048).map(|i| u32::from(i % 2 == 1))).into_array();
    let (opened, charged, settled) = run(16 << 20, &vals, &codes);
    let [first, second] = charged.expect("ample pool admits both claims");
    assert!(first > 0, "production lane must charge the query pool");
    assert_eq!((second, settled), (first, 0));
    let (_, refused, settled) = run(opened + first - 1, &vals, &codes);
    let err = refused.expect_err("tight pool refuses the first lane decode");
    assert!(err.contains("FusedDictGroupExec[prepared_lane:0]"), "{err}");
    assert_eq!(settled, 0);
}

include!("tests/top_k.rs");
include!("tests/fingerprint.rs");
include!("tests/survivors.rs");
include!("tests/claims.rs");
include!("tests/front_codes.rs");
include!("tests/part_charges.rs");
include!("tests/counted_records.rs");
