//! Thin `test-support` production entry points for multi-run Top-K merge
//! policy verification.

use std::collections::BinaryHeap;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;

use crate::fused::top_k_scan::{merge_worker_iter_into_global_heap, try_drain_sorted_in_batches};
use crate::hash_partition::SubSplitFilter;
use crate::resources::memory::{REGION_MIN, TrackedReservation};

/// Number of `i64` values per 4 KiB page-aligned backing block (`512 × 8 = 4,096 B`).
const I64S_PER_PAGE_BLOCK: usize = REGION_MIN / size_of::<i64>();

/// Safe-Rust 4 KiB page-aligned backing block for observing genuine runtime
/// heap pointer alignment (`ptr as usize % 4096 == 0`) without `unsafe`.
#[repr(C, align(4096))]
struct PageAlignedI64Block([i64; I64S_PER_PAGE_BLOCK]);

/// Observable outcome from executing multi-run Top-K merge through the
/// production worker-to-global merge and 8,192-row drain path.
///
/// Field declaration order is significant: `merged` MUST be declared before
/// `merged_res` so the backing vector is dropped before its governed
/// [`TrackedReservation`] releases.
pub struct TopKMultiRunMergeObservation {
    /// Actual minimum runtime heap pointer alignment observed across all
    /// worker run buffers (capped at [`REGION_MIN`] = `4,096` bytes).
    pub align_bytes: usize,
    /// Total number of rows drained across all production drain batches.
    pub drain_rows: usize,
    /// Number of [`TOP_K_DRAIN_BATCH_ROWS`] (`8,192`-row) drain batches emitted.
    pub drain_batches: usize,
    /// Maximum row count observed in any single emitted drain batch.
    pub max_drain_batch_rows: usize,
    /// Number of independent worker runs consumed.
    pub runs_consumed: usize,
    /// Observed subdivision fan-out from walking [`SubSplitFilter`] children.
    pub subdivision: usize,
    /// Merged sorted values across all runs, retained under `merged_res`.
    merged: Vec<i64>,
    /// Governed memory reservation keeping `merged` charged until this
    /// observation is dropped.
    merged_res: TrackedReservation,
}

impl TopKMultiRunMergeObservation {
    /// Returns the merged sorted values while keeping their backing
    /// [`TrackedReservation`] live.
    #[must_use]
    pub fn merged(&self) -> &[i64] {
        &self.merged
    }
}

impl std::fmt::Debug for TopKMultiRunMergeObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TopKMultiRunMergeObservation")
            .field("align_bytes", &self.align_bytes)
            .field("drain_rows", &self.drain_rows)
            .field("drain_batches", &self.drain_batches)
            .field("max_drain_batch_rows", &self.max_drain_batch_rows)
            .field("runs_consumed", &self.runs_consumed)
            .field("subdivision", &self.subdivision)
            .field("merged_len", &self.merged.len())
            .field("reserved_bytes", &self.merged_res.reserved())
            .finish()
    }
}

/// Allocates one 4 KiB page-aligned worker run after pre-admitting its backing
/// reservation against `global_res`, returning `(worker_blocks, actual_backing_bytes,
/// observed_align, worker_res)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if pre-admitting the worker backing fails, if
/// the buffer pointer is not [`REGION_MIN`]-aligned, or if a synthetic run
/// value overflows `i64`.
fn build_aligned_worker_run(
    global_res: &TrackedReservation,
    run_idx: usize,
    rows_per_run: usize,
    stride: usize,
) -> DataFusionResult<(Vec<PageAlignedI64Block>, usize, usize, TrackedReservation)> {
    let blocks_per_run = rows_per_run.div_ceil(I64S_PER_PAGE_BLOCK);
    let backing_bytes = blocks_per_run.saturating_mul(size_of::<PageAlignedI64Block>());
    let mut worker_res = global_res.new_empty();
    worker_res.sync_exact(backing_bytes)?;
    let mut worker_blocks: Vec<PageAlignedI64Block> = Vec::with_capacity(blocks_per_run);
    let actual_backing_bytes = worker_blocks
        .capacity()
        .saturating_mul(size_of::<PageAlignedI64Block>());
    if actual_backing_bytes != backing_bytes {
        worker_res.sync_exact(actual_backing_bytes)?;
    }
    let ptr_addr = worker_blocks.as_ptr() as usize;
    if !ptr_addr.is_multiple_of(REGION_MIN) {
        return Err(DataFusionError::Internal(format!(
            "worker run buffer address {ptr_addr:#x} is not {REGION_MIN}-byte aligned"
        )));
    }
    let observed_align = (1usize << ptr_addr.trailing_zeros()).min(REGION_MIN);
    for blk in 0..blocks_per_run {
        let mut vals = [0i64; I64S_PER_PAGE_BLOCK];
        for (slot, dst) in vals.iter_mut().enumerate() {
            let i = blk * I64S_PER_PAGE_BLOCK + slot;
            if i < rows_per_run {
                *dst = i
                    .checked_mul(stride)
                    .and_then(|v| v.checked_add(run_idx))
                    .and_then(|v| i64::try_from(v).ok())
                    .and_then(|v| v.checked_mul(3))
                    .and_then(|v| v.checked_sub(5_000))
                    .ok_or_else(|| {
                        DataFusionError::Internal("multi-run merge value overflow".to_owned())
                    })?;
            }
        }
        worker_blocks.push(PageAlignedI64Block(vals));
    }
    Ok((
        worker_blocks,
        actual_backing_bytes,
        observed_align,
        worker_res,
    ))
}

/// Executes `run_count` independent 4 KiB page-aligned worker runs
/// (`rows_per_run` rows each, interleaved by `stride`) through the production
/// worker-to-global merge helper ([`merge_worker_iter_into_global_heap`]) and
/// production 8,192-row drain batcher ([`try_drain_sorted_in_batches`]),
/// reserving both global and worker backing BEFORE allocation and retaining
/// the merged output reservation until the returned
/// [`TopKMultiRunMergeObservation`] drops.
///
/// # Errors
///
/// Returns [`DataFusionError`] if any governed reservation, alignment check,
/// index conversion, or Top-K merge step fails.
pub fn observe_top_k_multi_run_merge_with_shape(
    pool: &Arc<dyn MemoryPool>,
    run_count: usize,
    rows_per_run: usize,
    stride: usize,
) -> DataFusionResult<TopKMultiRunMergeObservation> {
    let heap_limit = run_count.saturating_mul(rows_per_run);
    let global_heap_bytes = heap_limit.saturating_mul(size_of::<i64>());
    let mut global_res = TrackedReservation::new("", pool);
    global_res.sync_exact(global_heap_bytes)?;
    let mut global_heap: BinaryHeap<i64> = BinaryHeap::with_capacity(heap_limit);
    let actual_global_bytes = global_heap.capacity().saturating_mul(size_of::<i64>());
    if actual_global_bytes != global_heap_bytes {
        global_res.sync_exact(actual_global_bytes)?;
    }
    let mut global_bytes = 0usize;

    let mut min_observed_align = REGION_MIN;
    let mut runs_consumed = 0usize;
    for r in 0..run_count {
        let (worker_blocks, actual_backing_bytes, observed_align, worker_res) =
            build_aligned_worker_run(&global_res, r, rows_per_run, stride)?;
        min_observed_align = min_observed_align.min(observed_align);
        let entries = worker_blocks
            .into_iter()
            .flat_map(|b| b.0)
            .take(rows_per_run);
        let transferred = merge_worker_iter_into_global_heap(
            (entries, actual_backing_bytes, 0, worker_res),
            heap_limit,
            (&mut global_heap, &mut global_bytes, &mut global_res),
            |_| 0,
            |entry, worst| entry < worst,
        )?;
        if transferred != rows_per_run {
            return Err(DataFusionError::Internal(format!(
                "run {r} transferred {transferred} != expected {rows_per_run}"
            )));
        }
        runs_consumed = runs_consumed.saturating_add(1);
    }

    let merged = global_heap.into_sorted_vec();
    global_res.sync_exact(merged.capacity().saturating_mul(size_of::<i64>()))?;

    let mut drain_rows = 0usize;
    let mut max_drain_batch_rows = 0usize;
    let drain_batches = try_drain_sorted_in_batches(&merged, |batch| {
        drain_rows = drain_rows.saturating_add(batch.len());
        max_drain_batch_rows = max_drain_batch_rows.max(batch.len());
        Ok(())
    })?;

    let mut subdivision = 0usize;
    let mut cur = Some(SubSplitFilter::root(5).refine_child(0));
    while let Some(child) = cur {
        subdivision = subdivision.saturating_add(1);
        cur = child.next_after_subtree();
    }

    Ok(TopKMultiRunMergeObservation {
        align_bytes: min_observed_align,
        drain_rows,
        drain_batches,
        max_drain_batch_rows,
        runs_consumed,
        subdivision,
        merged,
        merged_res: global_res,
    })
}

/// Executes `run_count` independent worker runs (1,024 rows each, stride 8)
/// through [`observe_top_k_multi_run_merge_with_shape`].
///
/// # Errors
///
/// Returns [`DataFusionError`] if any governed reservation, alignment check, or
/// Top-K merge step fails.
pub fn observe_top_k_multi_run_merge_with_runs(
    pool: &Arc<dyn MemoryPool>,
    run_count: usize,
) -> DataFusionResult<TopKMultiRunMergeObservation> {
    observe_top_k_multi_run_merge_with_shape(pool, run_count, 1_024, 8)
}

/// Runs 8 independent worker runs (1,024 rows each) through
/// [`observe_top_k_multi_run_merge_with_runs`].
///
/// # Errors
///
/// Returns [`DataFusionError`] if any governed reservation, alignment check, or
/// Top-K merge step fails.
pub fn observe_top_k_multi_run_merge(
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<TopKMultiRunMergeObservation> {
    observe_top_k_multi_run_merge_with_runs(pool, 8)
}

#[cfg(test)]
mod multi_run_merge_tests {
    use super::*;
    use crate::fused::top_k_scan::{TOP_K_DRAIN_BATCH_ROWS, VortexTopKScanExec};
    use crate::resources::memory::RegionDepot;
    use arrow::array::Int64Array;
    use arrow::compute::SortOptions;
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::datasource::physical_plan::FileScanConfig;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_plan::ExecutionPlan;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use futures_util::StreamExt as _;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray as VortexStructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::{VortexFormat, VortexSource};

    /// Finds the underlying `(FileScanConfig, VortexSource)` inside a DataFusion plan.
    fn find_vortex_scan(plan: &Arc<dyn ExecutionPlan>) -> Option<(FileScanConfig, VortexSource)> {
        if let Some(dse) = (plan.as_ref() as &dyn std::any::Any).downcast_ref::<DataSourceExec>()
            && let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>()
            && let Some(vs) = fsc.file_source().downcast_ref::<VortexSource>()
        {
            return Some((fsc.clone(), vs.clone()));
        }
        for child in plan.children() {
            if let Some(found) = find_vortex_scan(child) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    fn multi_run_merge_consumes_all_8_runs_and_omitted_run_negative_control_fails() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let full = observe_top_k_multi_run_merge(&pool).expect("8-run merge");
        assert_eq!(full.runs_consumed, 8);
        assert_eq!(full.drain_rows, 8_192);
        assert_eq!(full.drain_batches, 1);
        assert_eq!(full.max_drain_batch_rows, TOP_K_DRAIN_BATCH_ROWS);
        assert_eq!(full.merged().len(), 8_192);
        assert_eq!(full.align_bytes, 4_096);
        assert_eq!(full.subdivision, 8);
        for (idx, &val) in full.merged().iter().enumerate() {
            let expected = i64::try_from(idx).expect("idx fits i64") * 3 - 5_000;
            assert_eq!(val, expected, "mismatch at merged index {idx}");
        }
        assert_eq!(pool.reserved(), 8_192 * size_of::<i64>());
        let full_len = full.merged().len();
        drop(full);
        assert_eq!(pool.reserved(), 0);

        let omitted = observe_top_k_multi_run_merge_with_runs(&pool, 7).expect("7-run control");
        assert_ne!(omitted.runs_consumed, 8);
        assert_ne!(omitted.merged().len(), full_len);
        assert!(
            omitted.merged().iter().enumerate().any(|(idx, &val)| {
                val != i64::try_from(idx).expect("idx fits i64") * 3 - 5_000
            })
        );
        assert_eq!(pool.reserved(), 7 * 1_024 * size_of::<i64>());
        drop(omitted);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn multi_run_merge_refuses_underfunded_before_allocation_and_retains_output_until_drop() {
        let global_bytes = 8 * 1_024 * size_of::<i64>();
        let worker_bytes = 2 * REGION_MIN;

        let (depot_g, pool_g) =
            RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(global_bytes - 1)));
        let err_g = observe_top_k_multi_run_merge(&pool_g);
        assert!(matches!(err_g, Err(DataFusionError::ResourcesExhausted(_))));
        assert_eq!(depot_g.peak_reserved(), 0);
        assert_eq!(pool_g.reserved(), 0);

        let (depot_w, pool_w) = RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(
            global_bytes + worker_bytes - 1,
        )));
        let err_w = observe_top_k_multi_run_merge(&pool_w);
        assert!(matches!(err_w, Err(DataFusionError::ResourcesExhausted(_))));
        assert_eq!(depot_w.peak_reserved(), global_bytes);
        assert_eq!(pool_w.reserved(), 0);

        let (depot_ok, pool_ok) =
            RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(global_bytes + worker_bytes)));
        let obs = observe_top_k_multi_run_merge(&pool_ok).expect("exact-funded 8-run merge");
        assert_eq!(depot_ok.peak_reserved(), global_bytes + worker_bytes);
        assert_eq!(pool_ok.reserved(), global_bytes);
        assert_eq!(obs.merged().len(), 8_192);
        drop(obs);
        assert_eq!(pool_ok.reserved(), 0);
    }

    /// Executes the real production [`VortexTopKScanExec`] drain path on 10,000
    /// winners and asserts the emitted batch sequence is `[8192, 1808]` with
    /// exact sorted output and retained memory accounting.
    fn assert_production_top_k_drains_10k_batches(vals_to_scan: &[i64]) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        rt.block_on(async {
            let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            let vx_session =
                crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
            let struct_arr = VortexStructArray::try_new(
                FieldNames::from(["k"]),
                vec![PrimitiveArray::from_iter(vals_to_scan.iter().rev().copied()).into_array()],
                vals_to_scan.len(),
                Validity::NonNullable,
            )
            .expect("10k struct")
            .into_array();
            let path = ObjPath::from("drain/part-0.vortex");
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            vx_session
                .write_options()
                .write(&mut writer, struct_arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");

            let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
            runtime.register_object_store(
                &Url::parse("memory://topk-drain/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&runtime),
            );
            let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
            let url = ListingTableUrl::parse("memory://topk-drain/drain/").expect("table url");
            let cfg = ListingTableConfig::new(url)
                .with_listing_options(ListingOptions::new(Arc::new(VortexFormat::new(vx_session))))
                .with_schema(Arc::clone(&schema));
            ctx.register_table("t", Arc::new(ListingTable::try_new(cfg).expect("table")))
                .expect("register");
            let scan_plan = ctx
                .sql("SELECT k FROM t")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let (fsc, vs) = find_vortex_scan(&scan_plan).expect("vortex scan");
            let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
                Arc::new(Column::new("k", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            )])
            .expect("lex ordering");
            let exec = Arc::new(
                VortexTopKScanExec::try_new(sort_exprs, 0, 10_000, fsc, vs, schema, None)
                    .expect("10k top-k exec"),
            );
            let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute top-k");
            let mut lens = Vec::new();
            let mut emitted = Vec::with_capacity(vals_to_scan.len());
            while let Some(item) = stream.next().await {
                let batch = item.expect("top-k batch");
                assert!(runtime.memory_pool.reserved() > 0);
                lens.push(batch.num_rows());
                let col = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k col");
                emitted.extend_from_slice(col.values());
            }
            assert_eq!(lens, vec![8_192, 1_808]);
            assert_eq!(emitted, vals_to_scan);
            assert_eq!(runtime.memory_pool.reserved(), 0);
        });
    }

    #[test]
    fn multi_run_merge_exceeding_8192_rows_drains_in_8192_row_batches() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let over =
            observe_top_k_multi_run_merge_with_shape(&pool, 8, 1_250, 8).expect("10k-row merge");
        assert_eq!(over.runs_consumed, 8);
        assert_eq!(over.merged().len(), 10_000);
        assert_eq!(over.drain_rows, 10_000);
        assert_eq!(over.drain_batches, 2);
        assert_eq!(over.max_drain_batch_rows, TOP_K_DRAIN_BATCH_ROWS);
        assert_eq!(over.align_bytes, 4_096);
        for (idx, &val) in over.merged().iter().enumerate() {
            let expected = i64::try_from(idx).expect("idx fits i64") * 3 - 5_000;
            assert_eq!(val, expected, "10k mismatch at merged index {idx}");
        }
        assert_eq!(pool.reserved(), 10_000 * size_of::<i64>());
        let vals_to_scan = over.merged().to_vec();
        drop(over);
        assert_eq!(pool.reserved(), 0);

        assert_production_top_k_drains_10k_batches(&vals_to_scan);
    }
}
