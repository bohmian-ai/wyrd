//! Thin `test-support` production entry points for Group 3 differential oracle
//! verification of composite DISTINCT Q11, Top-K scan plan admission, and
//! multi-run merge policy.

use std::collections::BinaryHeap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use arrow::array::{Array as _, Int32Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::{RuntimeEnv, RuntimeEnvBuilder};
use datafusion::physical_plan::{ExecutionPlan, collect, replace_children_if_necessary};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use url::Url;
use vortex::array::IntoArray as _;
use vortex::array::arrays::{
    DictArray, PrimitiveArray, StructArray as VortexStructArray, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::dtype::FieldNames;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

use super::{FusedDistinctRidersExec, ParallelScanProbe};
use crate::oracle::fused::planner::fuse_vortex_plans;
use crate::oracle::fused::top_k_scan::{
    VortexTopKScanExec, merge_worker_iter_into_global_heap, try_drain_sorted_in_batches,
};
use crate::oracle::hash_partition::SubSplitFilter;
use crate::resources::memory::{REGION_MIN, RegionDepot, TrackedReservation};

/// Number of `i64` values per 4 KiB page-aligned backing block (`512 × 8 = 4,096 B`).
const I64S_PER_PAGE_BLOCK: usize = REGION_MIN / size_of::<i64>();

/// Safe-Rust 4 KiB page-aligned backing block for observing genuine runtime
/// heap pointer alignment (`ptr as usize % 4096 == 0`) without `unsafe`.
#[repr(C, align(4096))]
struct PageAlignedI64Block([i64; I64S_PER_PAGE_BLOCK]);

/// Observable outcome from executing Q11 composite grouped `COUNT(DISTINCT)`
/// through the real [`FusedDistinctRidersExec`] planner and scan pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompositeDistinctObservation {
    /// Winning Top-10 rows `(MobilePhone, MobilePhoneModel, count_distinct)`.
    pub rows: Vec<(i32, String, u64)>,
    /// Total composite groups folded across completed prefixes.
    pub groups_folded: usize,
    /// Number of winning string representatives materialized at output.
    pub materialized_strings: usize,
    /// Maximum worker-local compact Top-K heap length observed.
    pub max_worker_heap: usize,
    /// Maximum final compact Top-K heap length observed.
    pub max_final_heap: usize,
    /// Arena payload bytes copied across all workers.
    pub arena_copied_bytes: usize,
    /// Peak governed memory pool bytes observed during Q11 execution.
    pub governed_peak_bytes: usize,
    /// Query memory pool bytes still reserved after dropping query state.
    pub reserved_after_drop: usize,
}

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

/// Shared one-time initialized Vortex fixtures and runtime reused across
/// differential oracle calls.
struct SharedFixtureRuntime {
    /// Single-threaded Tokio runtime driving async DataFusion/Vortex fixtures.
    rt: tokio::runtime::Runtime,
    /// Paired [`RegionDepot`] observing peak governed reservations on `q11_pool`.
    q11_depot: Arc<RegionDepot>,
    /// Governed reclaiming [`MemoryPool`] bound to `q11_runtime`.
    q11_pool: Arc<dyn MemoryPool>,
    /// DataFusion runtime hosting the in-memory Q11 Vortex object store.
    q11_runtime: Arc<RuntimeEnv>,
    /// Unfused Q11 physical plan passed into [`fuse_vortex_plans`].
    q11_unfused_plan: Arc<dyn ExecutionPlan>,
    /// Session configuration for executing Q11 tasks.
    q11_config: SessionConfig,
    /// Unfused `ORDER BY k LIMIT 10001` physical plan for Top-K decline tests.
    topk_10001_plan: Arc<dyn ExecutionPlan>,
}

/// Builds the in-memory 4-file Q11 Vortex fixture, reclaiming memory pool,
/// runtime environment, and unfused physical plan.
///
/// # Errors
///
/// Returns [`DataFusionError`] if writing the in-memory Vortex fixture,
/// building the [`RuntimeEnv`], registering the listing table, or planning Q11
/// fails.
async fn build_q11_fixture_plan(
    vx_session: vortex::session::VortexSession,
) -> DataFusionResult<(
    Arc<RegionDepot>,
    Arc<dyn MemoryPool>,
    Arc<RuntimeEnv>,
    Arc<dyn ExecutionPlan>,
    SessionConfig,
)> {
    let q11_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    write_q11_fixture(&q11_store).await?;
    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let (q11_depot, q11_pool) = RegionDepot::for_pool(raw_pool);
    let q11_runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&q11_pool))
        .build_arc()?;
    let store_url =
        Url::parse("memory://q11-diff/").map_err(|e| DataFusionError::External(Box::new(e)))?;
    q11_runtime.register_object_store(&store_url, Arc::clone(&q11_store));
    let q11_config = SessionConfig::new().with_target_partitions(1);
    let q11_ctx = SessionContext::new_with_config_rt(q11_config.clone(), Arc::clone(&q11_runtime));
    let q11_schema = Arc::new(Schema::new(vec![
        Field::new("MobilePhone", DataType::Int32, true),
        Field::new("MobilePhoneModel", DataType::Utf8, true),
        Field::new("UserID", DataType::Int64, true),
    ]));
    let q11_url = ListingTableUrl::parse("memory://q11-diff/q11/")?;
    let q11_tbl_cfg = ListingTableConfig::new(q11_url)
        .with_listing_options(ListingOptions::new(Arc::new(VortexFormat::new(vx_session))))
        .with_schema(q11_schema);
    q11_ctx.register_table("hits", Arc::new(ListingTable::try_new(q11_tbl_cfg)?))?;
    let q11_sql = r#"
        SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "UserID") AS u
        FROM hits
        WHERE "MobilePhoneModel" <> ''
        GROUP BY "MobilePhone", "MobilePhoneModel"
        ORDER BY u DESC
        LIMIT 10
    "#;
    let q11_unfused_plan = q11_ctx.sql(q11_sql).await?.create_physical_plan().await?;
    Ok((
        q11_depot,
        q11_pool,
        q11_runtime,
        q11_unfused_plan,
        q11_config,
    ))
}

/// Builds a minimal in-memory Vortex fixture and unfused `LIMIT 10001` plan for
/// verifying [`VortexTopKScanExec`] high-limit decline.
///
/// # Errors
///
/// Returns [`DataFusionError`] if writing the Vortex fixture, building the
/// [`RuntimeEnv`], registering the table, or planning the query fails.
async fn build_topk_10001_fixture_plan(
    vx_session: vortex::session::VortexSession,
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let topk_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let struct_arr = VortexStructArray::try_new(
        FieldNames::from(["k"]),
        vec![PrimitiveArray::from_iter([1_i64, 2, 3, 4]).into_array()],
        4,
        Validity::NonNullable,
    )
    .map_err(|e| DataFusionError::External(Box::new(e)))?
    .into_array();
    let path = ObjPath::from("topk/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&topk_store), &path)
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    vx_session
        .write_options()
        .write(&mut writer, struct_arr.to_array_stream())
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .map_err(|e| DataFusionError::External(Box::new(e)))?;

    let runtime = RuntimeEnvBuilder::new().build_arc()?;
    let store_url =
        Url::parse("memory://topk-plan/").map_err(|e| DataFusionError::External(Box::new(e)))?;
    runtime.register_object_store(&store_url, Arc::clone(&topk_store));
    let ctx = SessionContext::new_with_config_rt(SessionConfig::new(), runtime);
    let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let url = ListingTableUrl::parse("memory://topk-plan/topk/")?;
    let config = ListingTableConfig::new(url)
        .with_listing_options(ListingOptions::new(Arc::new(VortexFormat::new(vx_session))))
        .with_schema(schema);
    ctx.register_table("t", Arc::new(ListingTable::try_new(config)?))?;
    ctx.sql("SELECT k FROM t ORDER BY k ASC LIMIT 10001")
        .await?
        .create_physical_plan()
        .await
}

/// Lazily initializes and returns the process-wide [`SharedFixtureRuntime`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if building the Tokio runtime or
/// initializing either in-memory Vortex fixture fails.
fn shared_fixture_runtime() -> DataFusionResult<&'static SharedFixtureRuntime> {
    static FIXTURE: OnceLock<Result<SharedFixtureRuntime, String>> = OnceLock::new();
    let res = FIXTURE.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("build current-thread tokio runtime: {e}"))?;
        let (q11_depot, q11_pool, q11_runtime, q11_unfused_plan, q11_config, topk_10001_plan) = rt
            .block_on(async {
                let vx_session = crate::vortex::bifrost_session(
                    vortex::io::runtime::tokio::TokioRuntime::current(),
                );
                let (q11_depot, q11_pool, q11_runtime, q11_unfused_plan, q11_config) =
                    build_q11_fixture_plan(vx_session.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                let topk_plan = build_topk_10001_fixture_plan(vx_session)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>((
                    q11_depot,
                    q11_pool,
                    q11_runtime,
                    q11_unfused_plan,
                    q11_config,
                    topk_plan,
                ))
            })?;
        Ok(SharedFixtureRuntime {
            rt,
            q11_depot,
            q11_pool,
            q11_runtime,
            q11_unfused_plan,
            q11_config,
            topk_10001_plan,
        })
    });
    res.as_ref()
        .map_err(|msg| DataFusionError::Execution(msg.clone()))
}

/// Pre-initializes the shared `OnceLock` Vortex fixtures and Tokio runtime
/// outside metered scenario windows so one-time session setup does not leak
/// into per-scenario retained-byte checks.
///
/// Any setup failure is retained inside the `OnceLock` and surfaced when a
/// metered observer entry point is invoked; this warmup helper never panics.
pub fn warm_composite_distinct_fixtures() {
    let _ = shared_fixture_runtime();
    let _ = observe_composite_distinct_topk();
}

/// Rebinds every [`FusedDistinctRidersExec`] node in `plan` with fresh metrics
/// and attaches `probe`, rebuilding ancestor [`SortExec`] wrappers so each
/// observation runs cleanly on a fresh plan tree.
///
/// # Errors
///
/// Returns [`DataFusionError`] if replacing plan children fails.
fn attach_probe(
    plan: Arc<dyn ExecutionPlan>,
    probe: &Arc<ParallelScanProbe>,
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    use datafusion::physical_plan::sorts::sort::SortExec;

    if let Some(exec) =
        (plan.as_ref() as &dyn std::any::Any).downcast_ref::<FusedDistinctRidersExec>()
    {
        let fresh_src = Arc::new(exec.vortex_source().clone_with_fresh_metrics());
        let rebound = exec.rebind_vortex_source(fresh_src);
        return Ok(rebound.with_scan_probe(Arc::clone(probe)));
    }
    let children = plan
        .children()
        .into_iter()
        .map(|c| attach_probe(Arc::clone(c), probe))
        .collect::<DataFusionResult<Vec<_>>>()?;
    if let Some(sort) = (plan.as_ref() as &dyn std::any::Any).downcast_ref::<SortExec>()
        && let Some(child) = children.first().map(Arc::clone)
    {
        return Ok(Arc::new(
            SortExec::new(sort.expr().clone(), child)
                .with_fetch(sort.fetch())
                .with_preserve_partitioning(sort.preserve_partitioning()),
        ));
    }
    if children.is_empty() {
        return Ok(plan);
    }
    replace_children_if_necessary(plan, children)
}

/// Recursively checks whether `plan` contains any operator of concrete type `T`.
fn plan_contains<T: ExecutionPlan + 'static>(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if (plan.as_ref() as &dyn std::any::Any)
        .downcast_ref::<T>()
        .is_some()
    {
        return true;
    }
    plan.children().iter().any(|c| plan_contains::<T>(c))
}

/// Writes the 4-file, 65,548-row, 65-group dictionary-encoded Q11 Vortex
/// fixture (with reversed dictionary codes on odd files and null-bearing
/// filter/group rows) into `store`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if building Vortex arrays or writing
/// any `.vortex` file to `store` fails.
async fn write_q11_fixture(store: &Arc<dyn ObjectStore>) -> DataFusionResult<()> {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let base_dict_strings: Vec<String> = std::iter::once(String::new())
        .chain((0..8).map(|m| format!("model-{m:02}-long-value")))
        .chain(std::iter::once("unknown-model-long-value".to_owned()))
        .collect();
    let dict_len = base_dict_strings.len();

    for file_idx in 0..4usize {
        let reverse_codes = file_idx % 2 == 1;
        let dict_vals: Vec<&str> = if reverse_codes {
            base_dict_strings.iter().rev().map(String::as_str).collect()
        } else {
            base_dict_strings.iter().map(String::as_str).collect()
        };
        let code_for = |logical_idx: usize| -> u32 {
            let idx = if reverse_codes {
                dict_len - 1 - logical_idx
            } else {
                logical_idx
            };
            u32::try_from(idx).expect("dict code fits u32")
        };

        let total_rows = 64 * 256 + 3;
        let mut phones: Vec<Option<i32>> = Vec::with_capacity(total_rows);
        let mut model_codes: Vec<Option<u32>> = Vec::with_capacity(total_rows);
        let mut user_ids: Vec<Option<i64>> = Vec::with_capacity(total_rows);

        for g in 0..64usize {
            let phone = i32::try_from(g / 8).expect("phone");
            let model_code = code_for(1 + (g % 8));
            for row in 0..256usize {
                phones.push(Some(phone));
                model_codes.push(Some(model_code));
                user_ids.push(Some(i64::try_from(row % (g + 1)).expect("uid")));
            }
        }
        phones.push(Some(0));
        model_codes.push(Some(code_for(0)));
        user_ids.push(Some(1));
        phones.push(Some(0));
        model_codes.push(None);
        user_ids.push(Some(1));
        phones.push(None);
        model_codes.push(Some(code_for(9)));
        user_ids.push(None);

        let struct_arr = VortexStructArray::try_new(
            FieldNames::from(["MobilePhone", "MobilePhoneModel", "UserID"]),
            vec![
                PrimitiveArray::from_option_iter(phones).into_array(),
                DictArray::try_new(
                    PrimitiveArray::from_option_iter(model_codes).into_array(),
                    VarBinViewArray::from_iter_str(dict_vals).into_array(),
                )
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .into_array(),
                PrimitiveArray::from_option_iter(user_ids).into_array(),
            ],
            total_rows,
            Validity::NonNullable,
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .into_array();

        let path = ObjPath::from(format!("q11/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(store), &path)
            .await
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        session
            .write_options()
            .write(&mut writer, struct_arr.to_array_stream())
            .await
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
    }
    Ok(())
}

/// Executes Q11 composite grouped `COUNT(DISTINCT)` through the real planner
/// ([`fuse_vortex_plans`]) and [`FusedDistinctRidersExec`] scan pipeline.
///
/// # Errors
///
/// Returns [`DataFusionError`] if shared fixture initialization, planning, or
/// execution fails.
pub fn observe_composite_distinct_topk() -> DataFusionResult<CompositeDistinctObservation> {
    let fixture = shared_fixture_runtime()?;
    fixture.q11_depot.reset_peak_reserved();
    fixture.rt.block_on(async {
        let task_ctx = Arc::new(TaskContext::new(
            None,
            "q11_diff".to_owned(),
            fixture.q11_config.clone(),
            std::collections::HashMap::default(),
            std::collections::HashMap::default(),
            std::collections::HashMap::default(),
            std::collections::HashMap::default(),
            Arc::clone(&fixture.q11_runtime),
        ));

        let fused = fuse_vortex_plans(Arc::clone(&fixture.q11_unfused_plan));
        if !plan_contains::<FusedDistinctRidersExec>(&fused) {
            return Err(DataFusionError::Plan(
                "Q11 plan did not admit FusedDistinctRidersExec".to_owned(),
            ));
        }

        let probe = Arc::new(ParallelScanProbe::default());
        let probed = attach_probe(fused, &probe)?;
        let batches = collect(probed, task_ctx).await?;
        let mut rows = Vec::new();
        for batch in &batches {
            let p = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .ok_or_else(|| DataFusionError::Internal("expected Int32 col 0".to_owned()))?;
            let m = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| DataFusionError::Internal("expected Utf8 col 1".to_owned()))?;
            let c = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(|| DataFusionError::Internal("expected Int64 col 2".to_owned()))?;
            for i in 0..batch.num_rows() {
                rows.push((
                    p.value(i),
                    m.value(i).to_owned(),
                    u64::try_from(c.value(i)).unwrap_or(0),
                ));
            }
        }
        drop(batches);
        let governed_peak_bytes = fixture.q11_depot.peak_reserved();
        let reserved_after_drop = fixture.q11_pool.reserved();

        Ok(CompositeDistinctObservation {
            rows,
            groups_folded: probe.composite_groups_folded.load(Ordering::Relaxed),
            materialized_strings: probe.composite_winner_strings.load(Ordering::Relaxed),
            max_worker_heap: probe.composite_max_worker_heap_len.load(Ordering::Relaxed),
            max_final_heap: probe.composite_max_final_heap_len.load(Ordering::Relaxed),
            arena_copied_bytes: probe.arena_copied_bytes.load(Ordering::Relaxed),
            governed_peak_bytes,
            reserved_after_drop,
        })
    })
}

/// Runs [`fuse_vortex_plans`] on a real `SELECT k FROM t ORDER BY k ASC LIMIT
/// 10001` Vortex physical plan and reports whether [`VortexTopKScanExec`] was
/// admitted (`false` when declined).
///
/// # Errors
///
/// Returns [`DataFusionError`] if shared fixture initialization fails.
pub fn observe_top_k_scan_plan_admission() -> DataFusionResult<bool> {
    let fixture = shared_fixture_runtime()?;
    let fused = fuse_vortex_plans(Arc::clone(&fixture.topk_10001_plan));
    Ok(plan_contains::<VortexTopKScanExec>(&fused))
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
    use crate::oracle::fused::top_k_scan::TOP_K_DRAIN_BATCH_ROWS;
    use arrow::compute::SortOptions;
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::datasource::physical_plan::FileScanConfig;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use futures_util::StreamExt as _;
    use vortex_datafusion::VortexSource;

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
