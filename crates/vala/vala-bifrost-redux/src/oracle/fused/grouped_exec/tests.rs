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
    CompactEmitOpts, CompactLateReduceCtx, CompactTopKCandidate, CompactWorkerRegistry,
    DictGroupAccumulator, DictGroupAggKind, DictRegistry, DictTopKSpec, DictValuesSlice,
    compact_candidates_allocated_bytes, reduce_and_emit_compact_top_k_candidates,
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
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;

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
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(n);
    let codes: Vec<u32> = (0..n)
        .map(|i| u32::try_from(i).expect("code fits u32"))
        .collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");
    let mut acc = DictGroupAccumulator::new(aggs);
    acc.consume_live_codes(slice, &counter, source_field, None, None, None)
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

include!("tests/top_k.rs");
include!("tests/fingerprint.rs");
include!("tests/survivors.rs");
