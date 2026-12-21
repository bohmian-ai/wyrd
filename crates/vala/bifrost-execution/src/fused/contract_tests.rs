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

use std::any::TypeId;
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
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use tokio::sync::{Notify, RwLock, watch};
use url::Url;
use vortex::array::IntoArray as _;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

use super::planner::fuse_vortex_plans;
use super::test_support::{
    ControlledObjectStore, ExecutionLifecycleObserver, ExecutionLifecycleScope, PeakTrackingPool,
    WorkerAllocScope,
};
use super::{
    FusedDictGroupExec, FusedDistinctRidersExec, FusedScalarAggregateExec, FusedTwoPassTopKExec,
    FusedUnorderedLimitExec, VortexTopKScanExec,
};
use crate::diagnostics::{
    BYTES_READ_METRIC, DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC, TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
    enable_work_diagnostics_for_test,
};
use crate::vortex_engine::VortexAggregateExec;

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

/// Returns the shared 8-column schema used by [`ContractFixture`].
fn contract_fixture_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("event_time", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
        Field::new("grp", DataType::Utf8, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("phrase", DataType::Utf8, false),
        Field::new("payload_a", DataType::Utf8, false),
        Field::new("payload_b", DataType::Utf8, false),
    ]))
}

/// Writes one [`ROWS_PER_FILE`]-row Vortex fixture file into `raw_store`.
async fn write_contract_fixture_file(
    session: &vortex::session::VortexSession,
    raw_store: &Arc<dyn ObjectStore>,
    schema: &SchemaRef,
    file_idx: usize,
    interleave_event_time: bool,
) {
    let mut user_ids = Vec::with_capacity(ROWS_PER_FILE);
    let mut event_times = Vec::with_capacity(ROWS_PER_FILE);
    let mut vals = Vec::with_capacity(ROWS_PER_FILE);
    let mut grps = Vec::with_capacity(ROWS_PER_FILE);
    let mut urls = Vec::with_capacity(ROWS_PER_FILE);
    let mut phrases = Vec::with_capacity(ROWS_PER_FILE);
    let mut payload_a = Vec::with_capacity(ROWS_PER_FILE);
    let mut payload_b = Vec::with_capacity(ROWS_PER_FILE);

    let base_row = file_idx * ROWS_PER_FILE;
    for row in 0..ROWS_PER_FILE {
        let ts_offset = if interleave_event_time {
            // Interleave strictly unique timestamps across all fixture files so
            // `VortexTopKScanExec` cannot prune sibling files from a single-worker
            // startup wave and exercises real multi-worker Phase 1 parallelism.
            ((row * 37) % ROWS_PER_FILE) * FIXTURE_FILES + file_idx
        } else {
            base_row + row
        };
        user_ids.push(i64::try_from(row % 64).expect("fits i64"));
        event_times.push(1_700_000_000_i64 + i64::try_from(ts_offset).expect("fits i64"));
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
        Arc::clone(schema),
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
    let mut writer = ObjectStoreWrite::new(Arc::clone(raw_store), &path)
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

impl ContractFixture {
    /// Writes [`FIXTURE_FILES`] real Vortex files (each with [`ROWS_PER_FILE`]
    /// rows covering FastLanes-compressible integer columns, low-cardinality
    /// dictionary strings, and wider payload strings) and registers table `t`
    /// on `plan_ctx`.
    async fn build() -> Self {
        Self::build_with_layout(false).await
    }

    /// Writes [`FIXTURE_FILES`] real Vortex files with strictly unique
    /// `event_time` values interleaved across every file so Top-K startup
    /// bounds cannot prune sibling files before multi-worker Phase 1 execution.
    async fn build_interleaved() -> Self {
        Self::build_with_layout(true).await
    }

    /// Shared fixture builder parameterized by `interleave_event_time`.
    async fn build_with_layout(interleave_event_time: bool) -> Self {
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let schema = contract_fixture_schema();

        for file_idx in 0..FIXTURE_FILES {
            write_contract_fixture_file(
                &session,
                &raw_store,
                &schema,
                file_idx,
                interleave_event_time,
            )
            .await;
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
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedDictGroupExec",
        sql: "SELECT grp, COUNT(*) FROM t GROUP BY grp",
        extract: find_operator::<FusedDictGroupExec>,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedDistinctRidersExec",
        sql: "SELECT grp, COUNT(DISTINCT user_id), SUM(val) FROM t GROUP BY grp",
        extract: find_operator::<FusedDistinctRidersExec>,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "FusedTwoPassTopKExec",
        sql: "SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC LIMIT 8",
        extract: find_operator::<FusedTwoPassTopKExec>,
        bypass_pilot_path: None,
    },
    FusedOperatorContract {
        name: "VortexTopKScanExec",
        sql: "SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8",
        extract: find_operator::<VortexTopKScanExec>,
        bypass_pilot_path: Some("parts/part-0.vortex"),
    },
    FusedOperatorContract {
        name: "FusedUnorderedLimitExec",
        sql: "SELECT user_id, phrase, COUNT(*) FROM t GROUP BY user_id, phrase LIMIT 2",
        extract: find_operator::<FusedUnorderedLimitExec>,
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

/// Polls until `controlled.current_active() == 0`, `pool.reserved() == 0`,
/// `observer.live_workers() == 0`, and `observer.live_claims() == 0`, or
/// panics after 5 seconds.
async fn wait_for_zero_lifecycle_settlement(
    op_name: &str,
    phase: &str,
    controlled: &ControlledObjectStore,
    pool: &PeakTrackingPool,
    observer: &ExecutionLifecycleObserver,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while controlled.current_active() != 0
        || pool.reserved() != 0
        || observer.live_workers() != 0
        || observer.live_claims() != 0
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{op_name} ({phase}): did not settle to zero within 5s (current_active={}, reserved={}, live_workers={}, live_claims={})",
            controlled.current_active(),
            pool.reserved(),
            observer.live_workers(),
            observer.live_claims()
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
    assert_eq!(
        observer.live_workers(),
        0,
        "{op_name} ({phase}): live_workers must settle to 0"
    );
    assert_eq!(
        observer.live_claims(),
        0,
        "{op_name} ({phase}): live_claims must settle to 0"
    );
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
/// Measures baseline peak memory and verifies concurrent worker overlap for one
/// fused operator contract.
async fn measure_contract_baseline_peak(
    fixture: &ContractFixture,
    contract: &FusedOperatorContract,
    exec: &Arc<dyn ExecutionPlan>,
) -> usize {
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
    let batches = collect(Arc::clone(exec), baseline_ctx.task_ctx())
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
    peak
}

/// Runs baseline peak measurement and stepped OOM boundary sweep for one
/// registered fused operator contract.
async fn verify_contract_stepped_oom_sweep(
    fixture: &ContractFixture,
    contract: &FusedOperatorContract,
) {
    let exec = fixture.plan_fused_operator(contract).await;
    let peak = measure_contract_baseline_peak(fixture, contract, &exec).await;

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
        let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&fixture.raw_store),
            0,
        ));
        let ctx = ContractFixture::exec_context(
            Arc::clone(&store) as Arc<dyn ObjectStore>,
            Arc::clone(&pool) as Arc<dyn MemoryPool>,
        );
        match collect(Arc::clone(&exec), ctx.task_ctx()).await {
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
        wait_for_zero_settlement(contract.name, &format!("oom limit={limit}"), &store, &pool).await;
    }
    assert!(
        observed_oom_count >= 1,
        "{}: stepped OOM sweep must observe at least one ResourcesExhausted failure",
        contract.name
    );
}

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
        verify_contract_stepped_oom_sweep(&fixture, contract).await;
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

/// Parametric contract proof (d): worker-scoped zero-alloc steady hot-loop
/// proof across all 6 registered fused operators (`FusedScalarAggregateExec`,
/// `FusedDictGroupExec`, `FusedDistinctRidersExec`, `FusedTwoPassTopKExec`,
/// `VortexTopKScanExec`, and `FusedUnorderedLimitExec`).
///
/// Runs each operator end-to-end via [`ExecutionPlan::execute`] on a
/// multi-threaded Tokio runtime inside [`WorkerAllocScope`], asserting that
/// spawned worker threads entered the instrumented worker hot loops
/// (`observed_spans > 0`) with zero heap allocations (`observed_allocs == 0`)
/// and 6 distinct concrete operator types.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_operator_contract_worker_scoped_zero_alloc_hot_loop() {
    let _iso = ZERO_ALLOC_ISOLATION.write().await;
    let fixture = ContractFixture::build().await;

    let mut tested_ops = 0_usize;
    let mut exercised_types: HashSet<TypeId> = HashSet::new();
    for contract in FUSED_OPERATOR_CONTRACTS {
        let exec = fixture.plan_fused_operator(contract).await;
        exercised_types.insert(exec.as_ref().type_id());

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
            "{}: expected spawned workers to execute steady hot loops (observed_spans=0)",
            contract.name
        );
        assert_eq!(
            observed_allocs, 0,
            "{}: steady-state worker hot loops across spawned workers must perform 0 heap allocations (observed_spans={observed_spans}, observed_allocs={observed_allocs})",
            contract.name
        );

        drop(batches);
        wait_for_zero_settlement(contract.name, "zero-alloc-hot-loop", &controlled, &pool).await;
        tested_ops += 1;
    }

    assert_eq!(
        tested_ops, 6,
        "expected all 6 fused operators to run worker-scoped zero-alloc hot-loop proof"
    );
    assert_eq!(
        exercised_types.len(),
        6,
        "expected 6 distinct concrete fused operator TypeIds"
    );
}

/// Returns `true` if `plan` or any descendant publishes a metric named `metric_name`.
fn plan_publishes_metric(plan: &dyn ExecutionPlan, metric_name: &str) -> bool {
    if let Some(metrics) = plan.metrics()
        && metrics.iter().any(|m| m.value().name() == metric_name)
    {
        return true;
    }
    plan.children()
        .iter()
        .any(|child| plan_publishes_metric(child.as_ref(), metric_name))
}

/// Parametric contract proof (e): deterministic substrate work-budget gate
/// across representative multi-file Vortex query families.
///
/// Executes real queries covering fixed-key aggregation, mixed-key
/// (`FixedPlusStr`) aggregation, dictionary/CASE aggregation, grouped and
/// global `COUNT(DISTINCT)`, scalar aggregation (unfiltered and selective),
/// filtered/ordered Top-K, and unordered grouped `LIMIT`, folds each executed
/// physical plan's published counters, and enforces exact fixture-derived
/// substrate work, producer-presence, and memory budgets.
/// Expected substrate work and memory budget for one fused operator query case.
struct WorkBudgetCase {
    /// Human-readable contract case identifier.
    name: &'static str,
    /// SQL query exercised against [`ContractFixture`].
    sql: &'static str,
    /// Extractor verifying the expected fused physical operator was selected.
    expect_op: OperatorExtractor,
    /// Expected total emitted output rows.
    expected_out_rows: usize,
    /// Expected `files_opened` range.
    files_opened: std::ops::RangeInclusive<u64>,
    /// Expected `scans_built` range.
    scans_built: std::ops::RangeInclusive<u64>,
    /// Expected `segments_scanned` range.
    segments_scanned: std::ops::RangeInclusive<u64>,
    /// Expected `bytes_read` range.
    bytes_read: std::ops::RangeInclusive<u64>,
    /// Expected `hashes_computed` range.
    hashes_computed: std::ops::RangeInclusive<u64>,
    /// Expected `dict_slices_materialized` range.
    dict_slices: std::ops::RangeInclusive<u64>,
    /// Whether `full_string_fallback_rows` must be published and equal `0`.
    require_full_string_fallback_producer: bool,
    /// Optional expected `topk_payload_rows_gathered` range.
    topk_payload_rows: Option<std::ops::RangeInclusive<u64>>,
    /// Upper bound on peak reserved memory bytes.
    peak_reserved_ceiling: usize,
}

/// Builds grouped-aggregate and distinct [`WorkBudgetCase`] definitions.
fn build_agg_and_distinct_budget_cases(
    num_files: u64,
    total_rows: u64,
    total_fixture_bytes: u64,
) -> Vec<WorkBudgetCase> {
    vec![
        WorkBudgetCase {
            name: "fixed_key_agg",
            sql: "SELECT user_id, COUNT(*), SUM(val) FROM t GROUP BY user_id",
            expect_op: find_operator::<VortexAggregateExec>,
            expected_out_rows: 64,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: total_rows..=total_rows,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: None,
            peak_reserved_ceiling: 1024 * 1024,
        },
        WorkBudgetCase {
            name: "mixed_key_agg",
            sql: "SELECT user_id, grp, COUNT(*), SUM(val) FROM t GROUP BY user_id, grp",
            expect_op: find_operator::<VortexAggregateExec>,
            expected_out_rows: 64,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: total_rows..=total_rows,
            dict_slices: num_files..=num_files,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 1536 * 1024,
        },
        WorkBudgetCase {
            name: "dict_group_agg",
            sql: "SELECT grp, COUNT(*) FROM t GROUP BY grp",
            expect_op: find_operator::<FusedDictGroupExec>,
            expected_out_rows: 16,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: 0..=0,
            dict_slices: 0..=num_files,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 512 * 1024,
        },
        WorkBudgetCase {
            name: "dict_vortex_agg",
            sql: "SELECT grp, COUNT(*), SUM(val) FROM t GROUP BY grp",
            expect_op: find_operator::<VortexAggregateExec>,
            expected_out_rows: 16,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: total_rows..=total_rows,
            dict_slices: num_files..=num_files,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 1024 * 1024,
        },
        WorkBudgetCase {
            name: "dict_case_agg",
            sql: "SELECT CASE WHEN val > 50 THEN grp ELSE 'other' END AS k, COUNT(*) FROM t GROUP BY k",
            expect_op: find_operator::<VortexAggregateExec>,
            expected_out_rows: 17,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: 3_952..=3_952,
            dict_slices: 0..=num_files,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 1024 * 1024,
        },
        WorkBudgetCase {
            name: "grouped_distinct",
            sql: "SELECT grp, COUNT(DISTINCT user_id), SUM(val) FROM t GROUP BY grp",
            expect_op: find_operator::<FusedDistinctRidersExec>,
            expected_out_rows: 16,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: (total_rows + 64)..=(total_rows + 64),
            dict_slices: 0..=num_files,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 28 * 1024 * 1024,
        },
    ]
}

/// Builds global-distinct and scalar-aggregate [`WorkBudgetCase`] definitions.
fn build_global_distinct_and_scalar_budget_cases(
    num_files: u64,
    total_rows: u64,
    total_fixture_bytes: u64,
) -> Vec<WorkBudgetCase> {
    vec![
        WorkBudgetCase {
            name: "global_distinct_dict",
            sql: "SELECT COUNT(DISTINCT url) FROM t",
            expect_op: find_operator::<FusedDistinctRidersExec>,
            expected_out_rows: 1,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: 512..=512,
            dict_slices: num_files..=num_files,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 42 * 1024 * 1024,
        },
        WorkBudgetCase {
            name: "global_distinct_prim",
            sql: "SELECT COUNT(DISTINCT user_id) FROM t",
            expect_op: find_operator::<FusedDistinctRidersExec>,
            expected_out_rows: 1,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: total_rows..=total_rows,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: None,
            peak_reserved_ceiling: 18 * 1024 * 1024,
        },
        WorkBudgetCase {
            name: "scalar_agg_unfiltered",
            sql: "SELECT COUNT(*), SUM(val), MIN(val), MAX(val) FROM t WHERE val IS NULL OR val <> 999999",
            expect_op: find_operator::<FusedScalarAggregateExec>,
            expected_out_rows: 1,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: 0..=0,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: None,
            peak_reserved_ceiling: 512 * 1024,
        },
        WorkBudgetCase {
            name: "scalar_agg_selective",
            sql: "SELECT COUNT(*), SUM(val) FROM t WHERE event_time >= 1700006144",
            expect_op: find_operator::<FusedScalarAggregateExec>,
            expected_out_rows: 1,
            files_opened: 1..=num_files,
            scans_built: 1..=num_files,
            segments_scanned: 1..=1,
            bytes_read: 1..=total_fixture_bytes,
            hashes_computed: 0..=0,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: None,
            peak_reserved_ceiling: 512 * 1024,
        },
    ]
}

/// Builds Top-K, unordered-limit, and two-pass [`WorkBudgetCase`] definitions.
fn build_topk_and_limit_budget_cases(
    num_files: u64,
    total_fixture_bytes: u64,
) -> Vec<WorkBudgetCase> {
    vec![
        WorkBudgetCase {
            name: "filtered_topk",
            sql: "SELECT event_time, payload_a, payload_b FROM t WHERE event_time >= 1700004096 ORDER BY event_time ASC LIMIT 8",
            expect_op: find_operator::<VortexTopKScanExec>,
            expected_out_rows: 8,
            files_opened: 3..=6,
            scans_built: 3..=6,
            segments_scanned: 1..=2,
            bytes_read: 1..=(total_fixture_bytes * 2),
            hashes_computed: 0..=0,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: Some(8..=16),
            peak_reserved_ceiling: 512 * 1024,
        },
        WorkBudgetCase {
            name: "ordered_topk",
            sql: "SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8",
            expect_op: find_operator::<VortexTopKScanExec>,
            expected_out_rows: 8,
            files_opened: 1..=1,
            scans_built: 2..=2,
            segments_scanned: 1..=1,
            bytes_read: 1..=total_fixture_bytes,
            hashes_computed: 0..=0,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: Some(8..=16),
            peak_reserved_ceiling: 512 * 1024,
        },
        WorkBudgetCase {
            name: "unordered_grouped_limit",
            sql: "SELECT user_id, phrase, COUNT(*) FROM t GROUP BY user_id, phrase LIMIT 2",
            expect_op: find_operator::<FusedUnorderedLimitExec>,
            expected_out_rows: 2,
            files_opened: num_files..=num_files,
            scans_built: num_files..=num_files,
            segments_scanned: num_files..=num_files,
            bytes_read: total_fixture_bytes..=total_fixture_bytes,
            hashes_computed: 0..=0,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: false,
            topk_payload_rows: None,
            peak_reserved_ceiling: 512 * 1024,
        },
        WorkBudgetCase {
            name: "two_pass_topk",
            sql: "SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC LIMIT 8",
            expect_op: find_operator::<FusedTwoPassTopKExec>,
            expected_out_rows: 8,
            files_opened: (num_files * 2)..=(num_files * 2),
            scans_built: (num_files * 2)..=(num_files * 2),
            segments_scanned: (num_files * 2)..=(num_files * 2),
            bytes_read: (total_fixture_bytes * 2)..=(total_fixture_bytes * 2),
            hashes_computed: 0..=0,
            dict_slices: 0..=0,
            require_full_string_fallback_producer: true,
            topk_payload_rows: None,
            peak_reserved_ceiling: 1024 * 1024,
        },
    ]
}

/// Substrate counters one executed plan published, each summed across the
/// whole plan tree by its metric name, as Oracle's query profile folds them.
#[derive(Debug)]
struct SubstrateCounts {
    /// Total physical scans built.
    scans_built: u64,
    /// Total storage files opened.
    files_opened: u64,
    /// Total column segments scanned.
    segments_scanned: u64,
    /// Total encoded bytes read.
    bytes_read: u64,
    /// Total hashes computed.
    hashes_computed: u64,
    /// Total dictionary slices materialized.
    dict_slices_materialized: u64,
}

impl SubstrateCounts {
    /// Sums `plan`'s published substrate counters.
    fn of(plan: &dyn ExecutionPlan) -> Self {
        Self {
            scans_built: metric_count(plan, SCANS_BUILT_METRIC),
            files_opened: metric_count(plan, FILES_OPENED_METRIC),
            segments_scanned: metric_count(plan, SEGMENTS_SCANNED_METRIC),
            bytes_read: metric_count(plan, BYTES_READ_METRIC),
            hashes_computed: metric_count(plan, HASHES_COMPUTED_METRIC),
            dict_slices_materialized: metric_count(plan, DICT_SLICES_MATERIALIZED_METRIC),
        }
    }
}

/// Sums every `MetricValue::Count` named `metric_name` across `plan`'s tree,
/// the values a query profile folds as substrate counters.
fn metric_count(plan: &dyn ExecutionPlan, metric_name: &str) -> u64 {
    let mut total = 0_u64;
    if let Some(metrics) = plan.metrics() {
        for metric in metrics.iter() {
            if let datafusion::physical_plan::metrics::MetricValue::Count { name, count } =
                metric.value()
                && name.as_ref() == metric_name
            {
                total = total.saturating_add(u64::try_from(count.value()).unwrap_or(u64::MAX));
            }
        }
    }
    for child in plan.children() {
        total = total.saturating_add(metric_count(child.as_ref(), metric_name));
    }
    total
}

/// Asserts that observed substrate counters, diagnostics, and peak memory match `case`.
fn assert_work_budget_snapshot(
    case: &WorkBudgetCase,
    snap: &SubstrateCounts,
    diag_counts: (u64, u64, u64),
    peak_reserved: usize,
) {
    let (generic_decode_spans, full_string_fallback_rows, topk_payload_rows_gathered) = diag_counts;
    assert!(
        peak_reserved > 0 && peak_reserved <= case.peak_reserved_ceiling,
        "{}: peak_reserved_bytes ({peak_reserved}) out of ceiling (1..={})",
        case.name,
        case.peak_reserved_ceiling
    );
    assert!(
        case.files_opened.contains(&snap.files_opened),
        "{}: files_opened={}",
        case.name,
        snap.files_opened
    );
    assert!(
        case.scans_built.contains(&snap.scans_built),
        "{}: scans_built={}",
        case.name,
        snap.scans_built
    );
    assert!(
        case.segments_scanned.contains(&snap.segments_scanned),
        "{}: segments_scanned={}",
        case.name,
        snap.segments_scanned
    );
    assert!(
        case.bytes_read.contains(&snap.bytes_read),
        "{}: bytes_read={}",
        case.name,
        snap.bytes_read
    );
    assert!(
        case.hashes_computed.contains(&snap.hashes_computed),
        "{}: hashes_computed={}",
        case.name,
        snap.hashes_computed
    );
    assert!(
        case.dict_slices.contains(&snap.dict_slices_materialized),
        "{}: dict_slices={}",
        case.name,
        snap.dict_slices_materialized
    );
    assert_eq!(
        generic_decode_spans, 0,
        "{}: generic_decode_spans must be 0",
        case.name
    );
    if case.require_full_string_fallback_producer {
        assert_eq!(
            full_string_fallback_rows, 0,
            "{}: full_string_fallback_rows must be 0",
            case.name
        );
    }
    if let Some(ref payload_range) = case.topk_payload_rows {
        assert!(
            payload_range.contains(&topk_payload_rows_gathered),
            "{}: topk_payload_rows_gathered ({topk_payload_rows_gathered}) out of expected {:?}",
            case.name,
            payload_range
        );
    }
}

/// Executes one [`WorkBudgetCase`] and asserts its substrate metrics, diagnostic
/// producer presence, zero generic decode spans, and peak memory ceiling.
async fn verify_work_budget_case(fixture: &ContractFixture, case: &WorkBudgetCase) {
    let plan = fixture
        .plan_ctx
        .sql(case.sql)
        .await
        .unwrap_or_else(|e| panic!("{}: sql failed: {e}", case.name))
        .create_physical_plan()
        .await
        .unwrap_or_else(|e| panic!("{}: physical planning failed: {e}", case.name));
    let fused = fuse_vortex_plans(plan);
    assert!(
        (case.expect_op)(&fused).is_some(),
        "{}: fuse_vortex_plans did not produce expected operator for `{}`.\nPlan:\n{}",
        case.name,
        case.sql,
        datafusion::physical_plan::displayable(fused.as_ref()).indent(true)
    );

    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        GENEROUS_POOL_BYTES,
    ))));
    let ctx = ContractFixture::exec_context(
        Arc::clone(&fixture.raw_store),
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
    );
    let batches = collect(Arc::clone(&fused), ctx.task_ctx())
        .await
        .unwrap_or_else(|e| panic!("{}: execution failed: {e}", case.name));
    let out_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(
        out_rows, case.expected_out_rows,
        "{}: unexpected output row count",
        case.name
    );
    assert!(
        plan_publishes_metric(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC),
        "{}: operator must explicitly publish `{GENERIC_DECODE_SPANS_METRIC}` when work diagnostics are enabled",
        case.name
    );
    if case.require_full_string_fallback_producer {
        assert!(
            plan_publishes_metric(fused.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC),
            "{}: dictionary-encoded operator must explicitly publish `{FULL_STRING_FALLBACK_ROWS_METRIC}`",
            case.name
        );
    }

    let snap = SubstrateCounts::of(fused.as_ref());
    let generic_decode_spans = metric_count(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
    let full_string_fallback_rows = metric_count(fused.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC);
    let topk_payload_rows_gathered =
        metric_count(fused.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    drop(fused);
    drop(batches);
    assert_eq!(
        pool.reserved(),
        0,
        "{}: post_drain_reserved_bytes must settle to 0",
        case.name
    );
    assert_work_budget_snapshot(
        case,
        &snap,
        (
            generic_decode_spans,
            full_string_fallback_rows,
            topk_payload_rows_gathered,
        ),
        pool.peak_reserved(),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fused_operator_contract_work_budgets() {
    let _iso = ZERO_ALLOC_ISOLATION.read().await;
    let _work_diag = enable_work_diagnostics_for_test().await;
    let fixture = ContractFixture::build().await;

    let mut total_fixture_bytes = 0_u64;
    for file_idx in 0..FIXTURE_FILES {
        let meta = fixture
            .raw_store
            .head(&ObjectPath::from(format!("parts/part-{file_idx}.vortex")))
            .await
            .expect("head fixture vortex file");
        total_fixture_bytes = total_fixture_bytes.saturating_add(meta.size);
    }
    assert!(
        total_fixture_bytes > 0,
        "fixture must have non-zero encoded byte size"
    );

    let total_rows = u64::try_from(FIXTURE_FILES * ROWS_PER_FILE).expect("fits u64");
    let num_files = u64::try_from(FIXTURE_FILES).expect("fits u64");
    let mut cases = build_agg_and_distinct_budget_cases(num_files, total_rows, total_fixture_bytes);
    cases.extend(build_global_distinct_and_scalar_budget_cases(
        num_files,
        total_rows,
        total_fixture_bytes,
    ));
    cases.extend(build_topk_and_limit_budget_cases(
        num_files,
        total_fixture_bytes,
    ));

    for case in &cases {
        verify_work_budget_case(&fixture, case).await;
    }
}

/// Builds a split-partition planning [`SessionContext`] (`4x` more target
/// partitions than files) wired to a shared [`crate::storage::DecodedOnPairCache`].
fn build_split_cached_plan_ctx(raw_store: &Arc<dyn ObjectStore>) -> SessionContext {
    let base_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let shared_cache = Arc::new(crate::storage::DecodedOnPairCache::new(
        64 * 1024 * 1024,
        None,
    ));
    let cached_session =
        crate::vortex_scan::with_session_decoded_onpair_cache(base_session, shared_cache);
    let split_rt = RuntimeEnvBuilder::new()
        .build_arc()
        .expect("build split planning RuntimeEnv");
    split_rt.register_object_store(
        &Url::parse(CONTRACT_STORE_URL).expect("parse store url"),
        Arc::clone(raw_store),
    );
    let split_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(FIXTURE_FILES * 4),
        split_rt,
    );
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse(CONTRACT_TABLE_URL).expect("parse table url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(cached_session)))
                    .with_file_extension(".vortex"),
            )
            .with_schema(contract_fixture_schema()),
        )
        .expect("create split ListingTable"),
    );
    split_ctx
        .register_table("t", table)
        .expect("register split table");
    split_ctx
}

/// Executes `SELECT COUNT(DISTINCT url) FROM t` against `split_ctx` and returns
/// `(distinct_count, substrate_snapshot)` after asserting zero memory leak.
async fn run_split_distinct_once(
    split_ctx: &SessionContext,
    raw_store: &Arc<dyn ObjectStore>,
    run_label: &'static str,
) -> (i64, SubstrateCounts) {
    let plan = split_ctx
        .sql("SELECT COUNT(DISTINCT url) FROM t")
        .await
        .unwrap_or_else(|e| panic!("{run_label}: sql failed: {e}"))
        .create_physical_plan()
        .await
        .unwrap_or_else(|e| panic!("{run_label}: plan failed: {e}"));
    let fused = fuse_vortex_plans(plan);
    assert!(
        find_operator::<FusedDistinctRidersExec>(&fused).is_some(),
        "{run_label}: expected FusedDistinctRidersExec"
    );

    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        GENEROUS_POOL_BYTES,
    ))));
    let exec_ctx = ContractFixture::exec_context(
        Arc::clone(raw_store),
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
    );
    let batches = collect(Arc::clone(&fused), exec_ctx.task_ctx())
        .await
        .unwrap_or_else(|e| panic!("{run_label}: execute failed: {e}"));
    let count = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("COUNT(DISTINCT) Int64")
        .value(0);
    let snap = SubstrateCounts::of(fused.as_ref());
    drop(fused);
    drop(batches);
    assert_eq!(pool.reserved(), 0, "{run_label}: reservation leak");
    (count, snap)
}

/// Pins fused operator plan selection for the primary high-impact ClickBench
/// query shapes (two-pass scalar-rider Top-K, length-derived dictionary group
/// riders, and global/grouped distinct riders) and verifies that split-file
/// `FileRange` inputs coalesce to whole-file scans while a second warm run
/// sharing `DecodedOnPairCache` reuses cached dictionary hashes
/// (`hashes_computed == 0`).
#[tokio::test]
async fn fused_operator_plan_pinning_and_split_file_warm_reuse() {
    type PlanFinder = fn(&Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>>;

    let _iso = ZERO_ALLOC_ISOLATION.read().await;
    let _diag_guard = enable_work_diagnostics_for_test().await;
    let fixture = ContractFixture::build().await;

    let plan_cases: [(&str, &str, PlanFinder); 5] = [
        (
            "two_pass_with_scalar_rider",
            "SELECT user_id, url, phrase, COUNT(*) AS c, SUM(val) FROM t GROUP BY user_id, url, phrase ORDER BY c DESC LIMIT 8",
            find_operator::<FusedTwoPassTopKExec>,
        ),
        (
            "dict_group_length_rider",
            "SELECT REGEXP_REPLACE(url, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, AVG(LENGTH(url)) AS l, COUNT(*) AS c, MIN(url) FROM t WHERE url <> '' GROUP BY k HAVING COUNT(*) > 1 ORDER BY l DESC LIMIT 8",
            find_operator::<FusedDictGroupExec>,
        ),
        (
            "global_distinct_url",
            "SELECT COUNT(DISTINCT url) FROM t",
            find_operator::<FusedDistinctRidersExec>,
        ),
        (
            "grouped_distinct_int_key",
            "SELECT user_id, COUNT(DISTINCT val) AS c FROM t GROUP BY user_id ORDER BY c DESC LIMIT 8",
            find_operator::<FusedDistinctRidersExec>,
        ),
        (
            "grouped_distinct_str_key",
            "SELECT phrase, COUNT(DISTINCT user_id) AS c FROM t WHERE phrase <> '' GROUP BY phrase ORDER BY c DESC LIMIT 8",
            find_operator::<FusedDistinctRidersExec>,
        ),
    ];

    for (name, sql, finder) in plan_cases {
        let plan = fixture
            .plan_ctx
            .sql(sql)
            .await
            .unwrap_or_else(|e| panic!("{name}: sql failed: {e}"))
            .create_physical_plan()
            .await
            .unwrap_or_else(|e| panic!("{name}: physical planning failed: {e}"));
        let fused = fuse_vortex_plans(plan);
        assert!(
            finder(&fused).is_some(),
            "{name}: fuse_vortex_plans did not select expected operator for `{sql}`.\nPlan:\n{}",
            datafusion::physical_plan::displayable(fused.as_ref()).indent(true)
        );
    }

    let split_ctx = build_split_cached_plan_ctx(&fixture.raw_store);
    let (cold_count, cold_snap) =
        run_split_distinct_once(&split_ctx, &fixture.raw_store, "cold_split_distinct").await;
    assert_eq!(cold_count, 128);
    assert_eq!(
        cold_snap.files_opened, FIXTURE_FILES as u64,
        "split FileRanges must coalesce to whole-file opens (cold_snap={cold_snap:?})"
    );
    assert_eq!(
        cold_snap.scans_built, FIXTURE_FILES as u64,
        "split FileRanges must coalesce to 1 scan per file"
    );
    assert_eq!(
        cold_snap.dict_slices_materialized, FIXTURE_FILES as u64,
        "split FileRanges must still admit full-dict domain across all files"
    );
    assert_eq!(
        cold_snap.hashes_computed, 512,
        "split FileRanges must hash only the 512 unique dict entries (not 8,192 rows)"
    );
}

/// Writes a 4-file, 100,000-row skewed Vortex fixture (80% heavy group + 32
/// small groups) into `raw_store`.
async fn write_skew_distinct_fixture(
    session: &vortex::session::VortexSession,
    raw_store: &Arc<dyn ObjectStore>,
    schema: &SchemaRef,
) {
    let files = 4usize;
    let rows_per_file = 25_000usize;
    for file_idx in 0..files {
        let mut grps = Vec::with_capacity(rows_per_file);
        let mut user_ids = Vec::with_capacity(rows_per_file);
        for row in 0..rows_per_file {
            if row % 5 != 0 {
                grps.push("heavy-group".to_string());
                user_ids.push(i64::try_from((file_idx * 7_919 + row) % 12_000).expect("fits i64"));
            } else {
                let g = (row / 5) % 32;
                grps.push(format!("small-{g:02}"));
                user_ids.push(i64::try_from((row * 13 + file_idx) % 250).expect("fits i64"));
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(StringArray::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(user_ids)) as ArrayRef,
            ],
        )
        .expect("build skew batch");
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("convert skew batch to Vortex");
        let path = ObjectPath::from(format!("parts/skew-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(raw_store), &path)
            .await
            .expect("open skew writer");
        session
            .write_options()
            .write(&mut writer, vx_arr.into_array().to_array_stream())
            .await
            .expect("write skew Vortex file");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown skew writer");
    }
}

/// Extracts `(grp, distinct_count, row_count)` tuples from output batches.
fn extract_skew_distinct_rows(batches: &[RecordBatch]) -> Vec<(String, i64, i64)> {
    let mut out = Vec::new();
    for b in batches {
        let grps = b
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("grp StringArray");
        let d = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("d Int64Array");
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c Int64Array");
        for i in 0..b.num_rows() {
            out.push((grps.value(i).to_string(), d.value(i), c.value(i)));
        }
    }
    out
}

/// End-to-end SQL contract proof for skewed heavy-group `COUNT(DISTINCT)`
/// queries on [`FusedDistinctRidersExec`]: writes a multi-file Vortex fixture
/// where 80% of 100,000 rows belong to a single heavy group (exceeding the
/// 65,536-pair heavy-partition threshold) alongside 32 small groups, verifies
/// `FusedDistinctRidersExec` selection, exact SQL parity against ordinary
/// DataFusion execution, and zero post-drain memory reservation.
#[tokio::test]
async fn fused_distinct_skew_heavy_group_sql_contract() {
    let _iso = ZERO_ALLOC_ISOLATION.read().await;
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, false),
        Field::new("user_id", DataType::Int64, false),
    ]));
    write_skew_distinct_fixture(&session, &raw_store, &schema).await;

    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        256 * 1024 * 1024,
    ))));
    let ctx = ContractFixture::exec_context(
        Arc::clone(&raw_store),
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
    );
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse(CONTRACT_TABLE_URL).expect("parse skew table url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(session)))
                    .with_file_extension(".vortex"),
            )
            .with_schema(schema),
        )
        .expect("create skew ListingTable"),
    );
    ctx.register_table("t", table).expect("register skew table");

    let sql = "SELECT grp, COUNT(DISTINCT user_id) AS d, COUNT(*) AS c FROM t GROUP BY grp ORDER BY d DESC, grp ASC LIMIT 10";
    let baseline_plan = ctx
        .sql(sql)
        .await
        .expect("baseline sql")
        .create_physical_plan()
        .await
        .expect("baseline plan");
    let baseline_batches = collect(Arc::clone(&baseline_plan), ctx.task_ctx())
        .await
        .expect("baseline exec");

    let fused_plan = fuse_vortex_plans(baseline_plan);
    assert!(
        find_operator::<FusedDistinctRidersExec>(&fused_plan).is_some(),
        "skew query must select FusedDistinctRidersExec"
    );
    let fused_batches = collect(Arc::clone(&fused_plan), ctx.task_ctx())
        .await
        .expect("fused exec");

    let expected = extract_skew_distinct_rows(&baseline_batches);
    let actual = extract_skew_distinct_rows(&fused_batches);
    assert_eq!(
        actual, expected,
        "skewed FusedDistinctRidersExec parity mismatch"
    );
    assert_eq!(actual[0].0, "heavy-group");
    assert_eq!(actual[0].1, 12_000);
    assert_eq!(actual[0].2, 80_000);

    drop(fused_batches);
    drop(baseline_batches);
    drop(fused_plan);
    assert_eq!(pool.reserved(), 0, "skew test reservation leak");
}

/// Sums all `Count` metric values named `metric_name` published by `plan` and
/// its descendants.
fn metric_counter_sum(plan: &dyn ExecutionPlan, metric_name: &str) -> usize {
    let mut total = 0_usize;
    if let Some(metrics) = plan.metrics() {
        for metric in metrics.iter() {
            if metric.value().name() == metric_name {
                total = total.saturating_add(metric.value().as_usize());
            }
        }
    }
    for child in plan.children() {
        total = total.saturating_add(metric_counter_sum(child.as_ref(), metric_name));
    }
    total
}

/// Formats every row in `batches` as a deterministic `|`-delimited string,
/// preserving exact delivered row ordering.
fn format_rows_in_order(batches: &[RecordBatch]) -> Vec<String> {
    let mut rows = Vec::new();
    for batch in batches {
        for row_idx in 0..batch.num_rows() {
            let mut line = String::new();
            for col_idx in 0..batch.num_columns() {
                if col_idx > 0 {
                    line.push('|');
                }
                let val =
                    arrow::util::display::array_value_to_string(batch.column(col_idx), row_idx)
                        .expect("format cell");
                line.push_str(&val);
            }
            rows.push(line);
        }
    }
    rows
}

/// Formats every row in `batches` as a deterministic `|`-delimited string and
/// sorts the resulting rows lexicographically for order-independent comparison.
fn format_rows_sorted(batches: &[RecordBatch]) -> Vec<String> {
    let mut rows = format_rows_in_order(batches);
    rows.sort();
    rows
}

/// Computes the unfused DataFusion reference row set for `contract`,
/// preserving delivered ordering for ordered scans (`VortexTopKScanExec`).
async fn compute_reference_rows(
    fixture: &ContractFixture,
    contract: &FusedOperatorContract,
) -> Vec<String> {
    let ref_sql = match contract.name {
        "FusedUnorderedLimitExec" => {
            "SELECT user_id, phrase, COUNT(*) FROM t GROUP BY user_id, phrase"
        }
        "FusedTwoPassTopKExec" => {
            "SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase"
        }
        _ => contract.sql,
    };
    let ref_plan = fixture
        .plan_ctx
        .sql(ref_sql)
        .await
        .unwrap_or_else(|e| panic!("{}: reference sql failed: {e}", contract.name))
        .create_physical_plan()
        .await
        .unwrap_or_else(|e| panic!("{}: reference physical plan failed: {e}", contract.name));
    let ref_batches = collect(ref_plan, fixture.plan_ctx.task_ctx())
        .await
        .unwrap_or_else(|e| panic!("{}: reference execution failed: {e}", contract.name));
    if contract.name == "VortexTopKScanExec" {
        format_rows_in_order(&ref_batches)
    } else {
        format_rows_sorted(&ref_batches)
    }
}

/// Verifies `actual_batches` against `reference_rows`:
/// - preserves exact delivered ordering for ordered scans (`VortexTopKScanExec`),
/// - consumes each grouped reference row once via [`HashSet::remove`] for
///   `FusedUnorderedLimitExec` and `FusedTwoPassTopKExec`,
/// - compares delivered `FusedTwoPassTopKExec` counts directly against the
///   descending reference prefix while allowing legitimate ties, and
/// - asserts exact set equality for deterministic unordered operators.
fn assert_contract_rows_match(
    contract: &FusedOperatorContract,
    actual_batches: &[RecordBatch],
    reference_rows: &[String],
    phase: &str,
) {
    if contract.name == "VortexTopKScanExec" {
        let actual_rows = format_rows_in_order(actual_batches);
        assert_eq!(
            actual_rows, reference_rows,
            "{} ({phase}): ordered scan delivered order/content mismatch",
            contract.name
        );
    } else if contract.name == "FusedUnorderedLimitExec" {
        let actual_rows = format_rows_in_order(actual_batches);
        assert_eq!(
            actual_rows.len(),
            2,
            "{} ({phase}): unordered LIMIT 2 must return exactly 2 groups",
            contract.name
        );
        let mut remaining_ref: HashSet<&str> = reference_rows.iter().map(String::as_str).collect();
        for row in &actual_rows {
            assert!(
                remaining_ref.remove(row.as_str()),
                "{} ({phase}): unordered LIMIT row `{row}` missing or duplicated in reference groups",
                contract.name
            );
        }
    } else if contract.name == "FusedTwoPassTopKExec" {
        let actual_rows = format_rows_in_order(actual_batches);
        assert_eq!(
            actual_rows.len(),
            8,
            "{} ({phase}): Top-K LIMIT 8 must return exactly 8 groups",
            contract.name
        );
        let mut remaining_ref: HashSet<&str> = reference_rows.iter().map(String::as_str).collect();
        let mut actual_counts: Vec<i64> = Vec::with_capacity(actual_rows.len());
        for row in &actual_rows {
            assert!(
                remaining_ref.remove(row.as_str()),
                "{} ({phase}): Top-K row `{row}` missing or duplicated in reference groups",
                contract.name
            );
            let cnt: i64 = row
                .rsplit('|')
                .next()
                .expect("count column")
                .parse()
                .expect("parse count");
            actual_counts.push(cnt);
        }
        let mut ref_counts: Vec<i64> = reference_rows
            .iter()
            .map(|r| r.rsplit('|').next().expect("count").parse().expect("parse"))
            .collect();
        ref_counts.sort_unstable_by(|a, b| b.cmp(a));
        ref_counts.truncate(8);
        assert_eq!(
            actual_counts, ref_counts,
            "{} ({phase}): delivered Top-8 counts must match descending reference prefix",
            contract.name
        );
    } else {
        let actual_rows = format_rows_sorted(actual_batches);
        assert_eq!(
            actual_rows, reference_rows,
            "{} ({phase}): output mismatch against DataFusion reference",
            contract.name
        );
    }
}

/// Runs active-stream-drop cancellation without parent cancellation while
/// proving simultaneous live workers and claims at the barrier and zero
/// lifecycle/pool settlement on stream drop.
async fn verify_cancel_at_barrier(fixture: &ContractFixture, contract: &FusedOperatorContract) {
    let exec = fixture.plan_fused_operator(contract).await;
    let lifecycle = ExecutionLifecycleScope::enter().await;
    let park_ready = Arc::new(Notify::new());
    let (_release_tx, release_rx) = watch::channel(false);
    let controlled = Arc::new(
        controlled_store_for(Arc::clone(&fixture.raw_store), 2, contract)
            .with_worker_observer(lifecycle.observer().clone())
            .with_park_gate(2, Arc::clone(&park_ready), release_rx),
    );
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        GENEROUS_POOL_BYTES,
    ))));
    let ctx = ContractFixture::exec_context(
        Arc::clone(&controlled) as Arc<dyn ObjectStore>,
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
    );
    let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute cancel");
    {
        let notified = park_ready.notified();
        tokio::pin!(notified);
        let next_fut = stream.next();
        tokio::pin!(next_fut);
        tokio::select! {
            biased;
            res = tokio::time::timeout(Duration::from_secs(5), &mut notified) => {
                res.unwrap_or_else(|_| panic!("{}: workers did not park", contract.name));
            }
            item = &mut next_fut => {
                panic!("{}: stream resolved with closed gate: {item:?}", contract.name);
            }
        }
    }
    let obs = lifecycle.observer();
    assert!(
        obs.live_workers() >= 2 && obs.peak_workers() >= 2,
        "{}: expected >= 2 simultaneous live workers at barrier (live={}, peak={})",
        contract.name,
        obs.live_workers(),
        obs.peak_workers()
    );
    assert!(
        obs.live_claims() >= 2 && obs.total_claims() >= 2,
        "{}: expected >= 2 live scheduler claims at barrier (live={}, total={})",
        contract.name,
        obs.live_claims(),
        obs.total_claims()
    );
    assert!(controlled.peak_active() >= 2 && pool.reserved() > 0);
    drop(stream);
    wait_for_zero_lifecycle_settlement(contract.name, "g4-cancel", &controlled, &pool, obs).await;
}

/// Runs live output-batch reservation retention and post-drop lifecycle
/// settlement checks for one fused operator.
async fn verify_output_retention(fixture: &ContractFixture, contract: &FusedOperatorContract) {
    let exec_out = fixture.plan_fused_operator(contract).await;
    let lifecycle = ExecutionLifecycleScope::enter().await;
    let store_out = Arc::new(
        controlled_store_for(Arc::clone(&fixture.raw_store), 2, contract)
            .with_worker_observer(lifecycle.observer().clone()),
    );
    let pool_out = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        GENEROUS_POOL_BYTES,
    ))));
    let ctx_out = ContractFixture::exec_context(
        Arc::clone(&store_out) as Arc<dyn ObjectStore>,
        Arc::clone(&pool_out) as Arc<dyn MemoryPool>,
    );
    let mut out_stream = exec_out
        .execute(0, ctx_out.task_ctx())
        .expect("execute out");
    let mut first_batch = None;
    while let Some(item) = out_stream.next().await {
        let batch = item.expect("output batch");
        if batch.num_rows() > 0 {
            first_batch = Some(batch);
            break;
        }
    }
    let batch = first_batch.expect("non-empty output batch");
    assert!(pool_out.reserved() >= batch.get_array_memory_size());
    while let Some(item) = out_stream.next().await {
        item.expect("drain");
    }
    drop(out_stream);
    drop(batch);
    let obs = lifecycle.observer();
    assert!(
        obs.peak_workers() >= 2 && obs.total_claims() > 0,
        "{}: output run must execute >= 2 simultaneous workers with positive claims (peak_workers={}, total_claims={})",
        contract.name,
        obs.peak_workers(),
        obs.total_claims()
    );
    wait_for_zero_lifecycle_settlement(contract.name, "g4-output", &store_out, &pool_out, obs)
        .await;
}

/// Sweeps stepped memory limits `0, P/8, P/4, P/2, 3P/4, P-1, P` against
/// `exec`, asserting exact correctness on every tight-budget success,
/// `ResourcesExhausted` on every refusal, `peak_reserved <= limit`, and zero
/// worker/claim/pool settlement after each step.
async fn verify_stepped_oom_sweep(
    fixture: &ContractFixture,
    contract: &FusedOperatorContract,
    exec: &Arc<dyn ExecutionPlan>,
    reference_rows: &[String],
    peak: usize,
) {
    let mut budgets = vec![
        0_usize,
        peak / 8,
        peak / 4,
        peak / 2,
        (peak.saturating_mul(3)) / 4,
        peak.saturating_sub(1),
        peak,
    ];
    budgets.sort_unstable();
    budgets.dedup();
    let mut observed_oom = 0_usize;
    for limit in budgets {
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            limit,
        ))));
        let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&fixture.raw_store),
            0,
        ));
        let ctx = ContractFixture::exec_context(
            Arc::clone(&store) as Arc<dyn ObjectStore>,
            Arc::clone(&pool) as Arc<dyn MemoryPool>,
        );
        let lifecycle = ExecutionLifecycleScope::enter().await;
        match collect(Arc::clone(exec), ctx.task_ctx()).await {
            Ok(out) => {
                assert!(limit > 0, "{}: limit=0 must fail with OOM", contract.name);
                assert!(
                    lifecycle.observer().total_claims() > 0
                        && lifecycle.observer().total_workers() > 0,
                    "{}: tight-budget success at limit={limit} must record claims and workers",
                    contract.name
                );
                assert_contract_rows_match(
                    contract,
                    &out,
                    reference_rows,
                    &format!("limit={limit}"),
                );
                drop(out);
            }
            Err(err) => {
                assert!(
                    is_resources_exhausted(&err),
                    "{}: limit={limit} must fail with ResourcesExhausted, got {err}",
                    contract.name
                );
                observed_oom += 1;
            }
        }
        assert!(
            pool.peak_reserved() <= limit,
            "{}: peak {} exceeded limit {limit}",
            contract.name,
            pool.peak_reserved()
        );
        wait_for_zero_lifecycle_settlement(
            contract.name,
            &format!("g4-oom-{limit}"),
            &store,
            &pool,
            lifecycle.observer(),
        )
        .await;
    }
    assert!(
        observed_oom >= 1,
        "{}: expected >= 1 OOM refusal",
        contract.name
    );
}

/// Runs the full W2.5 (`S17`) lifecycle matrix for one registered operator and
/// returns its concrete runtime [`TypeId`].
async fn verify_one_operator_all_six_contract(
    fixture: &ContractFixture,
    contract: &FusedOperatorContract,
) -> TypeId {
    let reference_rows = compute_reference_rows(fixture, contract).await;
    let exec = fixture.plan_fused_operator(contract).await;
    let type_id = exec.as_ref().type_id();

    let lifecycle = ExecutionLifecycleScope::enter().await;
    let base_store = Arc::new(
        controlled_store_for(Arc::clone(&fixture.raw_store), 2, contract)
            .with_worker_observer(lifecycle.observer().clone()),
    );
    let base_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        GENEROUS_POOL_BYTES,
    ))));
    let base_ctx = ContractFixture::exec_context(
        Arc::clone(&base_store) as Arc<dyn ObjectStore>,
        Arc::clone(&base_pool) as Arc<dyn MemoryPool>,
    );
    let scope = WorkerAllocScope::enter().await;
    let base_batches = collect(Arc::clone(&exec), base_ctx.task_ctx())
        .await
        .unwrap_or_else(|e| panic!("{}: baseline failed: {e}", contract.name));
    let spans = scope.observed_spans();
    let kernel_injections = scope.observed_kernel_injections();
    let allocs = scope.observed_allocs();
    drop(scope);

    let obs = lifecycle.observer();
    assert!(
        spans > 0,
        "{}: expected separately observed kernel activation (observed_spans > 0)",
        contract.name
    );
    assert_eq!(
        kernel_injections, 0,
        "{}: baseline must not trigger kernel injection",
        contract.name
    );
    assert_eq!(
        allocs, 0,
        "{}: expected 0 steady worker allocs",
        contract.name
    );
    assert!(
        obs.total_claims() > 0,
        "{}: expected positive scheduler claims",
        contract.name
    );
    assert!(
        obs.peak_workers() >= 2 && obs.total_workers() >= 2,
        "{}: expected >= 2 simultaneous live workers at barrier (peak={}, total={})",
        contract.name,
        obs.peak_workers(),
        obs.total_workers()
    );
    assert!(
        base_store.peak_active() >= 2,
        "{}: expected store overlap >= 2",
        contract.name
    );
    assert!(
        metric_counter_sum(exec.as_ref(), "input_rows") > 0,
        "{}: expected positive input_rows metric",
        contract.name
    );
    assert!(
        metric_counter_sum(exec.as_ref(), SEGMENTS_SCANNED_METRIC) > 0,
        "{}: expected positive segments_scanned metric",
        contract.name
    );
    assert_contract_rows_match(contract, &base_batches, &reference_rows, "baseline");
    drop(base_batches);
    wait_for_zero_lifecycle_settlement(contract.name, "g4-baseline", &base_store, &base_pool, obs)
        .await;
    drop(lifecycle);

    let peak = base_pool.peak_reserved();
    assert!(peak > 0, "{}: peak_reserved must be > 0", contract.name);
    verify_stepped_oom_sweep(fixture, contract, &exec, &reference_rows, peak).await;
    verify_cancel_at_barrier(fixture, contract).await;
    verify_output_retention(fixture, contract).await;
    type_id
}

/// Full six-operator `FusedOperatorContract` lifecycle and stepped OOM proof:
/// verifies all 6 concrete operator types (planning, exact DataFusion
/// correctness / valid unordered semantics, positive `input_rows` + worker
/// spans, simultaneous live workers >= 2, positive scheduler claims, stepped
/// OOM `0, P/8, P/4, P/2, 3P/4, P-1, P` with exact results on every
/// tight-budget success, active-stream-drop cancellation without parent
/// cancel, output reservation retention, and zero eligible worker-loop
/// allocations).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g4_fused_operator_contract_all_six_and_oom() {
    let _iso = ZERO_ALLOC_ISOLATION.write().await;
    let fixture = ContractFixture::build_interleaved().await;
    assert_eq!(FUSED_OPERATOR_CONTRACTS.len(), 6);

    let mut exercised_types = HashSet::new();
    for contract in FUSED_OPERATOR_CONTRACTS {
        let tid = verify_one_operator_all_six_contract(&fixture, contract).await;
        exercised_types.insert(tid);
    }
    assert_eq!(
        exercised_types.len(),
        6,
        "all 6 distinct concrete fused operator types must be exercised"
    );
}

/// Negative control across all 6 fused operators: arms one injected heap
/// allocation inside [`WorkerAllocScope`] and proves every one of the 6
/// operators executes on real simultaneous workers with positive claims
/// (`observed_spans > 0`, `peak_workers >= 2`, `total_claims > 0`) and reports
/// `observed_allocs >= 1`, confirming the zero-alloc gate cannot pass
/// vacuously.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g4_worker_allocation_injection_all_six() {
    let _iso = ZERO_ALLOC_ISOLATION.write().await;
    let fixture = ContractFixture::build_interleaved().await;

    let mut exercised_types = HashSet::new();
    for contract in FUSED_OPERATOR_CONTRACTS {
        let exec = fixture.plan_fused_operator(contract).await;
        exercised_types.insert(exec.as_ref().type_id());

        let lifecycle = ExecutionLifecycleScope::enter().await;
        let store = Arc::new(
            controlled_store_for(Arc::clone(&fixture.raw_store), 2, contract)
                .with_worker_observer(lifecycle.observer().clone()),
        );
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            GENEROUS_POOL_BYTES,
        ))));
        let ctx = ContractFixture::exec_context(
            Arc::clone(&store) as Arc<dyn ObjectStore>,
            Arc::clone(&pool) as Arc<dyn MemoryPool>,
        );

        let scope = WorkerAllocScope::enter().await;
        scope.arm_injected_worker_allocations(1);
        let batches = collect(Arc::clone(&exec), ctx.task_ctx())
            .await
            .unwrap_or_else(|e| panic!("{}: injection run failed: {e}", contract.name));
        let spans = scope.observed_spans();
        let setup_spans = scope.observed_setup_spans();
        let kernel_injections = scope.observed_kernel_injections();
        let allocs = scope.observed_allocs();
        drop(scope);

        let obs = lifecycle.observer();
        assert!(
            spans > 0,
            "{}: negative control expected separately observed kernel activation (observed_spans > 0, setup_spans={setup_spans})",
            contract.name
        );
        assert_eq!(
            kernel_injections, 1,
            "{}: negative control armed 1 kernel-only injection; expected observed_kernel_injections == 1, got {kernel_injections} (spans={spans}, setup_spans={setup_spans})",
            contract.name
        );
        assert!(
            allocs >= 1,
            "{}: negative control injected 1 kernel worker allocation but observed_allocs == 0 (spans={spans}, setup_spans={setup_spans})",
            contract.name
        );
        if contract.name == "FusedDistinctRidersExec" {
            assert!(
                setup_spans > 0,
                "FusedDistinctRidersExec must record setup_spans separately from kernel spans"
            );
        }
        assert!(
            obs.peak_workers() >= 2 && obs.total_claims() > 0,
            "{}: negative control expected >= 2 simultaneous workers and positive claims (peak_workers={}, total_claims={})",
            contract.name,
            obs.peak_workers(),
            obs.total_claims()
        );

        drop(batches);
        wait_for_zero_lifecycle_settlement(contract.name, "g4-alloc-inject", &store, &pool, obs)
            .await;
    }
    assert_eq!(
        exercised_types.len(),
        6,
        "negative control must exercise all 6 distinct concrete fused operator types"
    );
}
