//! Exhaustive parametric contract test harness for all 6 `oracle/fused/`
//! physical operators.
//!
//! Registers every fused [`ExecutionPlan`] in a single exhaustive table
//! ([`FUSED_OPERATOR_CONTRACTS`]) and runs the exact same 4 parametric
//! invariant proofs against every registered operator using real multi-file
//! Vortex fixtures, [`ControlledObjectStore`], [`PeakTrackingPool`], and
//! [`WorkerAllocScope`]:
//! 1. Stepped OOM boundary sweep (`ResourcesExhausted`, `peak_reserved <= limit`,
//!    and `pool.reserved() == 0` on drop).
//! 2. Active-stream-drop cancellation with `ControlledObjectStore` `Barrier(2)`
//!    + closed park gate and no external parent `CancellationToken`.
//! 3. Live output-batch reservation retention while the stream is still alive
//!    and zero-byte settlement on drain/drop.
//! 4. Worker-scoped zero-alloc prepared-tile hot-loop proof across spawned
//!    worker threads.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use futures_util::StreamExt as _;
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use tokio::sync::{Notify, RwLock, watch};
use url::Url;
use vortex::array::IntoArray as _;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

use super::planner::fuse_vortex_plans;
use super::test_support::{ControlledObjectStore, PeakTrackingPool, WorkerAllocScope};
use super::{
    FusedDictGroupExec, FusedDistinctRidersExec, FusedScalarAggregateExec, FusedTwoPassTopKExec,
    FusedUnorderedLimitExec, VortexTopKScanExec,
};

/// Object-store URL authority shared by the contract fixture and execution
/// contexts.
const CONTRACT_STORE_URL: &str = "memory://fused-contract/";

/// Prefix under [`CONTRACT_STORE_URL`] where multi-file Vortex parts are stored.
const CONTRACT_TABLE_URL: &str = "memory://fused-contract/parts/";

/// Number of Vortex files written into the shared multi-file contract fixture.
const FIXTURE_FILES: usize = 4;

/// Number of rows written into each Vortex file (2 full 1,024-row FastLanes
/// tiles per file).
const ROWS_PER_FILE: usize = 2_048;

/// Generous memory pool budget (64 MiB) used for baseline runs and non-OOM
/// contract proofs.
const GENEROUS_POOL_BYTES: usize = 64 * 1024 * 1024;

/// Process-local reader/writer lock isolating the global [`WorkerAllocScope`]
/// test from concurrent in-process `cargo test` runs (especially OOM/cancel
/// tests whose workers allocate error strings while unwinding). Under
/// `cargo nextest` each test runs in its own process, so this lock is
/// uncontended.
static ZERO_ALLOC_ISOLATION: RwLock<()> = RwLock::const_new(());

/// Shared multi-file Vortex fixture used across all 6 registered operators.
struct ContractFixture {
    /// Backing in-memory object store holding the 4 Vortex files.
    raw_store: Arc<dyn ObjectStore>,
    /// Shared [`SessionContext`] bound to `raw_store` for planning only so
    /// footer reads during planning never trip [`ControlledObjectStore`]'s
    /// execution barrier or park gate.
    plan_ctx: SessionContext,
}

impl ContractFixture {
    /// Writes [`FIXTURE_FILES`] real Vortex files (each with [`ROWS_PER_FILE`]
    /// rows covering FastLanes-compressible integer columns, low-cardinality
    /// dictionary strings, and wider payload strings) and registers table `t`
    /// on `plan_ctx`.
    async fn build() -> Self {
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("event_time", DataType::Int64, false),
            Field::new("val", DataType::Int64, false),
            Field::new("grp", DataType::Utf8, false),
            Field::new("url", DataType::Utf8, false),
            Field::new("phrase", DataType::Utf8, false),
            Field::new("payload_a", DataType::Utf8, false),
            Field::new("payload_b", DataType::Utf8, false),
        ]));

        for file_idx in 0..FIXTURE_FILES {
            let mut user_ids = Vec::with_capacity(ROWS_PER_FILE);
            let mut event_times = Vec::with_capacity(ROWS_PER_FILE);
            let mut vals = Vec::with_capacity(ROWS_PER_FILE);
            let mut grps = Vec::with_capacity(ROWS_PER_FILE);
            let mut urls = Vec::with_capacity(ROWS_PER_FILE);
            let mut phrases = Vec::with_capacity(ROWS_PER_FILE);
            let mut payload_a = Vec::with_capacity(ROWS_PER_FILE);
            let mut payload_b = Vec::with_capacity(ROWS_PER_FILE);

            for row in 0..ROWS_PER_FILE {
                let jittered_row = file_idx * ROWS_PER_FILE + ((row * 37) % ROWS_PER_FILE);
                // Keep overlapping `user_id` values across files so Phase-B
                // `user_id IN (...)` pushdown legitimately scans all parts.
                user_ids.push(i64::try_from(row % 64).expect("fits i64"));
                event_times
                    .push(1_700_000_000_i64 + i64::try_from(jittered_row).expect("fits i64"));
                vals.push(i64::try_from(row % 97).expect("fits i64"));
                grps.push(format!("grp-{:02}", row % 16));
                urls.push(format!(
                    "https://example.invalid/path/{:04}/item/{:02}",
                    (file_idx * 32 + row) % 128,
                    row % 16
                ));
                phrases.push(format!("search-phrase-{:03}-seg-{file_idx}", row % 48));
                payload_a.push(format!(
                    "payload-a-{file_idx:02}-{row:05}-padding-0123456789abcdef"
                ));
                payload_b.push(format!(
                    "payload-b-{file_idx:02}-{row:05}-padding-fedcba9876543210"
                ));
            }

            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(user_ids)) as ArrayRef,
                    Arc::new(Int64Array::from(event_times)) as ArrayRef,
                    Arc::new(Int64Array::from(vals)) as ArrayRef,
                    Arc::new(StringArray::from(grps)) as ArrayRef,
                    Arc::new(StringArray::from(urls)) as ArrayRef,
                    Arc::new(StringArray::from(phrases)) as ArrayRef,
                    Arc::new(StringArray::from(payload_a)) as ArrayRef,
                    Arc::new(StringArray::from(payload_b)) as ArrayRef,
                ],
            )
            .expect("build contract fixture RecordBatch");

            let vx_arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("convert fixture batch to Vortex");
            let path = ObjectPath::from(format!("parts/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&raw_store), &path)
                .await
                .expect("open Vortex object-store writer");
            session
                .write_options()
                .write(&mut writer, vx_arr.into_array().to_array_stream())
                .await
                .expect("write Vortex fixture file");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown Vortex fixture writer");
        }

        let plan_rt = RuntimeEnvBuilder::new()
            .build_arc()
            .expect("build planning RuntimeEnv");
        plan_rt.register_object_store(
            &Url::parse(CONTRACT_STORE_URL).expect("parse store url"),
            Arc::clone(&raw_store),
        );
        let plan_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(FIXTURE_FILES),
            plan_rt,
        );
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(
                    ListingTableUrl::parse(CONTRACT_TABLE_URL).expect("parse table url"),
                )
                .with_listing_options(
                    ListingOptions::new(Arc::new(VortexFormat::new(session)))
                        .with_file_extension(".vortex"),
                )
                .with_schema(schema),
            )
            .expect("create ListingTable"),
        );
        plan_ctx
            .register_table("t", table)
            .expect("register contract table");

        Self {
            raw_store,
            plan_ctx,
        }
    }

    /// Builds a fresh execution [`SessionContext`] wired to `store` and `pool`
    /// with `target_partitions = FIXTURE_FILES` and NO external parent
    /// `CancellationToken`.
    fn exec_context(store: Arc<dyn ObjectStore>, pool: Arc<dyn MemoryPool>) -> SessionContext {
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(pool)
            .build_arc()
            .expect("build execution RuntimeEnv");
        rt.register_object_store(
            &Url::parse(CONTRACT_STORE_URL).expect("parse store url"),
            store,
        );
        SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(FIXTURE_FILES),
            rt,
        )
    }

    /// Plans `sql` against `raw_store`, runs [`fuse_vortex_plans`], and
    /// extracts the exact fused operator node matched by `extract`.
    async fn plan_fused_operator(
        &self,
        contract: &FusedOperatorContract,
    ) -> Arc<dyn ExecutionPlan> {
        let plan = self
            .plan_ctx
            .sql(contract.sql)
            .await
            .unwrap_or_else(|e| panic!("{}: sql failed: {e}", contract.name))
            .create_physical_plan()
            .await
            .unwrap_or_else(|e| panic!("{}: physical planning failed: {e}", contract.name));
        let fused = fuse_vortex_plans(plan);
        (contract.extract)(&fused).unwrap_or_else(|| {
            panic!(
                "{}: fuse_vortex_plans did not produce expected operator for SQL `{}`.\nPlan:\n{}",
                contract.name,
                contract.sql,
                datafusion::physical_plan::displayable(fused.as_ref()).indent(true)
            )
        })
    }
}

/// Depth-first search returning the first node in `plan` whose concrete type
/// downcasts to `T`.
fn find_operator<T: ExecutionPlan + 'static>(
    plan: &Arc<dyn ExecutionPlan>,
) -> Option<Arc<dyn ExecutionPlan>> {
    if plan.downcast_ref::<T>().is_some() {
        return Some(Arc::clone(plan));
    }
    for child in plan.children() {
        if let Some(found) = find_operator::<T>(child) {
            return Some(found);
        }
    }
    None
}

/// Function pointer extracting a concrete fused [`ExecutionPlan`] node from a
/// rewritten physical plan tree.
type OperatorExtractor = fn(&Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>>;

/// Parametric contract specification for one fused [`ExecutionPlan`] in
/// `oracle/fused/`.
struct FusedOperatorContract {
    /// Human-readable operator name for assertion diagnostics.
    name: &'static str,
    /// SQL query against the shared multi-file fixture table `t` that fuses
    /// into this operator.
    sql: &'static str,
    /// Extractor verifying that [`fuse_vortex_plans`] produced the exact
    /// concrete fused [`ExecutionPlan`] type and returning that node.
    extract: OperatorExtractor,
    /// Whether this operator exercises prepared-tile scanning hot loops
    /// instrumented for [`WorkerAllocScope`] zero-alloc verification.
    exercises_prepared_tile_hot_loop: bool,
    /// Optional sequential Phase A pilot object path bypassed around
    /// [`ControlledObjectStore`]'s barrier/park gate so parallel Phase B
    /// workers can reach the barrier concurrently.
    bypass_pilot_path: Option<&'static str>,
}

/// Exhaustive registry of all 6 fused physical operators in `oracle/fused/`.
const FUSED_OPERATOR_CONTRACTS: &[FusedOperatorContract] = &[
    FusedOperatorContract {
        name: "FusedScalarAggregateExec",
        sql: "SELECT COUNT(*), SUM(val), MIN(val), MAX(val) FROM t WHERE val IS NULL OR val <> 999999",
        extract: find_operator::<FusedScalarAggregateExec>,
        exercises_prepared_tile_hot_loop: true,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedDictGroupExec",
        sql: "SELECT grp, COUNT(*) FROM t GROUP BY grp",
        extract: find_operator::<FusedDictGroupExec>,
        exercises_prepared_tile_hot_loop: false,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedDistinctRidersExec",
        sql: "SELECT grp, COUNT(DISTINCT user_id), SUM(val) FROM t GROUP BY grp",
        extract: find_operator::<FusedDistinctRidersExec>,
        exercises_prepared_tile_hot_loop: true,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedTwoPassTopKExec",
        sql: "SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC LIMIT 8",
        extract: find_operator::<FusedTwoPassTopKExec>,
        exercises_prepared_tile_hot_loop: false,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "VortexTopKScanExec",
        sql: "SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8",
        extract: find_operator::<VortexTopKScanExec>,
        exercises_prepared_tile_hot_loop: true,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedUnorderedLimitExec",
        sql: "SELECT user_id, phrase, COUNT(*) FROM t GROUP BY user_id, phrase LIMIT 2",
        extract: find_operator::<FusedUnorderedLimitExec>,
        exercises_prepared_tile_hot_loop: true,
        bypass_pilot_path: Some("parts/part-0.vortex"),
    },
];

/// Wraps `raw_store` in a [`ControlledObjectStore`] with `overlap_width` and
/// applies `contract.bypass_pilot_path` when present.
fn controlled_store_for(
    raw_store: Arc<dyn ObjectStore>,
    overlap_width: usize,
    contract: &FusedOperatorContract,
) -> ControlledObjectStore {
    let store = ControlledObjectStore::with_overlap_barrier(raw_store, overlap_width);
    match contract.bypass_pilot_path {
        Some(path) => store.with_bypass_path(path),
        None => store,
    }
}

/// Returns `true` when `err` (or its root cause) is
/// [`DataFusionError::ResourcesExhausted`].
fn is_resources_exhausted(err: &DataFusionError) -> bool {
    matches!(err.find_root(), DataFusionError::ResourcesExhausted(_))
}

/// Polls until both `controlled.current_active() == 0` and
/// `pool.reserved() == 0` or panics after 5 seconds.
async fn wait_for_zero_settlement(
    op_name: &str,
    phase: &str,
    controlled: &ControlledObjectStore,
    pool: &PeakTrackingPool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while controlled.current_active() != 0 || pool.reserved() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{op_name} ({phase}): did not settle to zero within 5s (current_active={}, reserved={})",
            controlled.current_active(),
            pool.reserved()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        controlled.current_active(),
        0,
        "{op_name} ({phase}): current_active must settle to 0"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "{op_name} ({phase}): pool.reserved() must settle to 0"
    );
}

/// Parametric contract proof (a): stepped OOM boundary sweep across every
/// registered fused operator.
///
/// Runs each operator once under a generous [`PeakTrackingPool`] to observe
/// real `peak_reserved`, then sweeps stepped tight budgets (`0`, `peak / 8`,
/// `peak / 4`, `peak / 2`, `(peak * 3) / 4`, `peak - 1`), asserting that every
/// failing budget returns [`DataFusionError::ResourcesExhausted`], never
/// exceeds `limit`, and settles to `pool.reserved() == 0` on drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_operator_contract_stepped_oom_boundary_sweep() {
    let _iso = ZERO_ALLOC_ISOLATION.read().await;
    let unique_names: HashSet<&str> = FUSED_OPERATOR_CONTRACTS.iter().map(|c| c.name).collect();
    assert_eq!(
        FUSED_OPERATOR_CONTRACTS.len(),
        6,
        "exhaustive contract table must cover all 6 fused operators"
    );
    assert_eq!(
        unique_names.len(),
        6,
        "exhaustive contract table must contain 6 unique fused operator names, got {unique_names:?}"
    );
    let fixture = ContractFixture::build().await;

    for contract in FUSED_OPERATOR_CONTRACTS {
        let exec = fixture.plan_fused_operator(contract).await;

        // 1. Baseline run under a generous pool to observe true peak_reserved.
        let baseline_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            GENEROUS_POOL_BYTES,
        ))));
        let baseline_store = Arc::new(controlled_store_for(
            Arc::clone(&fixture.raw_store),
            2,
            contract,
        ));
        let baseline_ctx = ContractFixture::exec_context(
            Arc::clone(&baseline_store) as Arc<dyn ObjectStore>,
            Arc::clone(&baseline_pool) as Arc<dyn MemoryPool>,
        );
        let batches = collect(Arc::clone(&exec), baseline_ctx.task_ctx())
            .await
            .unwrap_or_else(|e| panic!("{}: baseline run failed: {e}", contract.name));
        let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert!(
            total_rows > 0,
            "{}: baseline run must emit > 0 rows",
            contract.name
        );
        drop(batches);
        wait_for_zero_settlement(contract.name, "baseline", &baseline_store, &baseline_pool).await;

        let peak = baseline_pool.peak_reserved();
        assert!(
            peak > 0,
            "{}: baseline run must record peak_reserved > 0",
            contract.name
        );
        assert!(
            baseline_store.peak_active() >= 2,
            "{}: baseline run must overlap >= 2 concurrent workers, got {}",
            contract.name,
            baseline_store.peak_active()
        );

        // 2. Stepped tight-budget OOM sweep.
        let mut budgets = vec![
            0_usize,
            peak / 8,
            peak / 4,
            peak / 2,
            (peak.saturating_mul(3)) / 4,
            peak.saturating_sub(1),
        ];
        budgets.sort_unstable();
        budgets.dedup();
        budgets.retain(|&b| b < peak);

        let mut observed_oom_count = 0_usize;
        for limit in budgets {
            let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
                limit,
            ))));
            // Disable overlap barrier during OOM sweep so early worker OOM
            // never blocks a sibling worker on a barrier timeout.
            let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&fixture.raw_store),
                0,
            ));
            let ctx = ContractFixture::exec_context(
                Arc::clone(&store) as Arc<dyn ObjectStore>,
                Arc::clone(&pool) as Arc<dyn MemoryPool>,
            );

            let run_result = collect(Arc::clone(&exec), ctx.task_ctx()).await;
            match run_result {
                Ok(out) => {
                    assert!(
                        limit > 0,
                        "{}: limit=0 must fail with ResourcesExhausted, but succeeded",
                        contract.name
                    );
                    drop(out);
                }
                Err(err) => {
                    assert!(
                        is_resources_exhausted(&err),
                        "{}: budget={limit} (peak={peak}) must fail with ResourcesExhausted, got: {err}",
                        contract.name
                    );
                    observed_oom_count += 1;
                }
            }
            assert!(
                pool.peak_reserved() <= limit,
                "{}: peak_reserved ({}) exceeded budget limit ({limit})",
                contract.name,
                pool.peak_reserved()
            );
            wait_for_zero_settlement(contract.name, &format!("oom limit={limit}"), &store, &pool)
                .await;
        }
        assert!(
            observed_oom_count >= 1,
            "{}: stepped OOM sweep must observe at least one ResourcesExhausted failure",
            contract.name
        );
    }
}

/// Parametric contract proof (b): active-stream-drop cancellation across every
/// registered fused operator.
///
/// Parks `>= 2` workers at [`ControlledObjectStore`]'s `Barrier(2)` with the
/// park gate permanently CLOSED and NO external parent `CancellationToken`,
/// verifies live `pool.reserved() > 0` and `peak_active >= 2`, then drops the
/// live stream directly without opening the gate and asserts both
/// `current_active == 0` and `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_operator_contract_active_stream_drop_cancellation() {
    let _iso = ZERO_ALLOC_ISOLATION.read().await;
    let fixture = ContractFixture::build().await;

    for contract in FUSED_OPERATOR_CONTRACTS {
        let exec = fixture.plan_fused_operator(contract).await;

        let park_ready = Arc::new(Notify::new());
        // Keep `_release_tx` alive and `false` for the entire test so the
        // park gate stays CLOSED.
        let (_release_tx, release_rx) = watch::channel(false);
        let controlled = Arc::new(
            controlled_store_for(Arc::clone(&fixture.raw_store), 2, contract).with_park_gate(
                2,
                Arc::clone(&park_ready),
                release_rx,
            ),
        );
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            GENEROUS_POOL_BYTES,
        ))));
        let ctx = ContractFixture::exec_context(
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
            Arc::clone(&pool) as Arc<dyn MemoryPool>,
        );

        let mut stream = exec
            .execute(0, ctx.task_ctx())
            .unwrap_or_else(|e| panic!("{}: execute(0) failed: {e}", contract.name));

        {
            let notified = park_ready.notified();
            tokio::pin!(notified);
            let next_fut = stream.next();
            tokio::pin!(next_fut);
            tokio::select! {
                biased;
                res = tokio::time::timeout(Duration::from_secs(5), &mut notified) => {
                    res.unwrap_or_else(|_| {
                        panic!(
                            "{}: >= 2 workers did not overlap and park inside ControlledObjectStore within 5s",
                            contract.name
                        )
                    });
                }
                item = &mut next_fut => {
                    panic!(
                        "{}: stream resolved unexpectedly while park gate remained closed: {item:?}",
                        contract.name
                    );
                }
            }
        }

        assert!(
            controlled.peak_active() >= 2,
            "{}: expected peak_active >= 2 while parked, got {}",
            contract.name,
            controlled.peak_active()
        );
        assert!(
            controlled.current_active() >= 2,
            "{}: expected current_active >= 2 while parked, got {}",
            contract.name,
            controlled.current_active()
        );
        assert!(
            pool.reserved() > 0,
            "{}: parked workers must hold live memory reservation > 0 before drop(stream)",
            contract.name
        );

        // Drop the live stream directly without opening the park gate or
        // cancelling any external parent CancellationToken.
        drop(stream);

        wait_for_zero_settlement(contract.name, "active-stream-drop", &controlled, &pool).await;
    }
}

/// Parametric contract proof (c): live output-batch reservation retention
/// across every registered fused operator.
///
/// Polls `stream.next().await` to receive `Some(Ok(batch))`, asserts
/// `pool.reserved() >= batch.get_array_memory_size()` (and `> 0` when
/// `batch.num_rows() > 0`) while the stream is still alive, then drains the
/// stream to `None` (and drops it) and asserts `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_operator_contract_live_output_batch_reservation_retention() {
    let _iso = ZERO_ALLOC_ISOLATION.read().await;
    let fixture = ContractFixture::build().await;

    for contract in FUSED_OPERATOR_CONTRACTS {
        let exec = fixture.plan_fused_operator(contract).await;

        let controlled = Arc::new(controlled_store_for(
            Arc::clone(&fixture.raw_store),
            2,
            contract,
        ));
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            GENEROUS_POOL_BYTES,
        ))));
        let ctx = ContractFixture::exec_context(
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
            Arc::clone(&pool) as Arc<dyn MemoryPool>,
        );

        let mut stream = exec
            .execute(0, ctx.task_ctx())
            .unwrap_or_else(|e| panic!("{}: execute(0) failed: {e}", contract.name));

        let mut first_non_empty: Option<RecordBatch> = None;
        while let Some(item) = stream.next().await {
            let batch = item.unwrap_or_else(|e| panic!("{}: stream error: {e}", contract.name));
            if batch.num_rows() > 0 {
                first_non_empty = Some(batch);
                break;
            }
        }
        let batch = first_non_empty.unwrap_or_else(|| {
            panic!("{}: stream yielded no non-empty RecordBatch", contract.name)
        });
        let batch_bytes = batch.get_array_memory_size();
        assert!(
            batch_bytes > 0,
            "{}: non-empty output batch must have > 0 array memory bytes",
            contract.name
        );
        assert!(
            pool.reserved() >= batch_bytes,
            "{}: while stream is still alive after yielding batch ({} rows, {batch_bytes} B), pool.reserved() ({}) must be >= {batch_bytes}",
            contract.name,
            batch.num_rows(),
            pool.reserved()
        );

        // Drain the rest of the stream to EOF and drop it.
        while let Some(item) = stream.next().await {
            item.unwrap_or_else(|e| panic!("{}: trailing stream error: {e}", contract.name));
        }
        drop(stream);
        drop(batch);

        wait_for_zero_settlement(
            contract.name,
            "output-reservation-drain",
            &controlled,
            &pool,
        )
        .await;
    }
}

/// Parametric contract proof (d): worker-scoped zero-alloc prepared-tile
/// hot-loop proof across operators exercising prepared-tile scanning
/// (`FusedScalarAggregateExec`, `FusedDistinctRidersExec`, `VortexTopKScanExec`,
/// and `FusedUnorderedLimitExec`).
///
/// Runs each operator end-to-end via [`ExecutionPlan::execute`] on a
/// multi-threaded Tokio runtime inside [`WorkerAllocScope`], asserting that
/// spawned worker threads entered the instrumented prepared-tile hot loops
/// (`observed_spans > 0`) with zero heap allocations (`observed_allocs == 0`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_operator_contract_worker_scoped_zero_alloc_hot_loop() {
    let _iso = ZERO_ALLOC_ISOLATION.write().await;
    let fixture = ContractFixture::build().await;

    let mut tested_ops = 0_usize;
    for contract in FUSED_OPERATOR_CONTRACTS
        .iter()
        .filter(|c| c.exercises_prepared_tile_hot_loop)
    {
        let exec = fixture.plan_fused_operator(contract).await;

        let controlled = Arc::new(controlled_store_for(
            Arc::clone(&fixture.raw_store),
            2,
            contract,
        ));
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            GENEROUS_POOL_BYTES,
        ))));
        let ctx = ContractFixture::exec_context(
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
            Arc::clone(&pool) as Arc<dyn MemoryPool>,
        );

        let scope = WorkerAllocScope::enter().await;
        let batches = collect(Arc::clone(&exec), ctx.task_ctx())
            .await
            .unwrap_or_else(|e| panic!("{}: execution failed: {e}", contract.name));
        let observed_spans = scope.observed_spans();
        let observed_allocs = scope.observed_allocs();
        drop(scope);

        let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert!(
            total_rows > 0,
            "{}: zero-alloc hot-loop run must emit > 0 rows",
            contract.name
        );
        assert!(
            observed_spans > 0,
            "{}: expected spawned workers to execute prepared-tile hot loops (observed_spans=0)",
            contract.name
        );
        assert_eq!(
            observed_allocs, 0,
            "{}: steady-state prepared-tile hot loops across spawned workers must perform 0 heap allocations (observed_spans={observed_spans}, observed_allocs={observed_allocs})",
            contract.name
        );

        drop(batches);
        wait_for_zero_settlement(contract.name, "zero-alloc-hot-loop", &controlled, &pool).await;
        tested_ops += 1;
    }

    assert_eq!(
        tested_ops, 4,
        "expected FusedScalarAggregateExec, FusedDistinctRidersExec, VortexTopKScanExec, and FusedUnorderedLimitExec to run worker-scoped zero-alloc hot-loop proof"
    );
}
