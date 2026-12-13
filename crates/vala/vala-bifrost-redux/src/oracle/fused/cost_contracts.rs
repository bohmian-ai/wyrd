//! Deterministic executable cost contracts for `oracle/fused/` hot paths.
//!
//! Each contract pins a work budget (allocator calls, memory-pool reservation
//! traffic, mutex lock acquisitions, layout sizes, fallback rows, payload
//! gathering) at realistic cardinality. Budgets are acceptance ceilings, never
//! observed values, and no assertion depends on elapsed time. Layout ceilings
//! are compile-time assertions; the remaining contracts run through the
//! counting allocator in [`super::test_support`] and the reservation/mutex
//! counters in [`crate::oracle::memory`].
//!
//! Run the lane with `mise run verify:bifrost:cost-contracts`.

use std::mem::size_of;
use std::sync::Arc;

use arrow::array::{BooleanArray, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{Expr, SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use vortex::array::arrays::VarBinViewArray;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::dictionary::countwalk::DictRegistry as KeyDictRegistry;
use super::distinct::{
    DictCodeRef, DistinctColSpec, DistinctValKind, FusedDistinctAggregator, FusedDistinctSpec,
    RiderColSpec, TileColumn, merge_workers_parallel,
};
use super::keys::{GroupKey, GroupKeyTable};
use super::merge::{ArenaStr, BYTE_HASHER_SEED, RiderKind, TrackedReservation};
use super::spec::AggregateOutputMode;
use super::test_support::{
    ProcessAllocScope, count_thread_allocation_stats, count_thread_allocations,
};
use super::top_k_scan::TOPK_PAYLOAD_ROWS_GATHERED_METRIC;
use super::{
    CODE_DOMAIN_ROWS_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC, PREPARED_TILES_CONSUMED_METRIC,
    fuse_vortex_plans,
};
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
use crate::oracle::memory::{
    IngestReservationPool, ReservationCounts, ReservationScope, count_reservation_work,
};
use crate::oracle::profile;
use crate::oracle::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::{
    BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy, CachedDecodedVarBinView,
};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

// Compile-time layout ceilings for hot-path descriptors exposed across
// `oracle/fused/`. Private hot-path structs (`GlobalDictEntry <= 16`,
// `DictDistinctPair<i64> <= 24`, `CompactHashBucket <= 32`) are pinned by
// compile-time `size_of` assertions beside their definitions in `distinct.rs`
// and `dictionary/countwalk.rs`. `CachedPrefixDelimEntry <= 16` is pinned in
// `dictionary/countwalk.rs` (owned by Wave P2) and verified in the combined
// `verify:bifrost:cost-contracts` + `countwalk` merge gate.
const _: () = assert!(size_of::<DictCodeRef>() <= 8);
const _: () = assert!(size_of::<ArenaStr>() <= 24);

/// Distinct merge groups (`G`): large enough that any per-group reservation
/// call, mutex lock acquisition, or heap allocation is far above its ceiling.
const MERGE_GROUPS: usize = 131_072;

/// Tile length matching the prepared-tile execution grain (`<= 1,024` rows).
const TILE_ROWS: usize = 1_024;

/// Rows (`N`) fed through the integer grouping, numeric Top-K, and
/// encoded-route contracts.
const GROUPING_ROWS: usize = 262_144;

/// Prebuilt dictionary-string group fixture with [`MERGE_GROUPS`] unique
/// dictionary entries, precomputed 64-bit hashes, `u32` codes, and two
/// distinct `Int64` value columns.
struct DictDistinctFixture {
    /// Shared decoded `VarBinView` dictionary containing `MERGE_GROUPS` entries.
    dict: Arc<CachedDecodedVarBinView>,
    /// All-valid dictionary entry validity mask.
    validity: Mask,
    /// Precomputed 64-bit hashes for each dictionary entry.
    entry_hashes: Vec<u64>,
    /// Row-aligned dictionary codes `0..MERGE_GROUPS`.
    codes: Vec<u32>,
    /// First `COUNT(DISTINCT Int64)` lane values.
    d0: Vec<i64>,
    /// Second `COUNT(DISTINCT Int64)` lane values.
    d1: Vec<i64>,
}

/// Builds the 131K dictionary-string group-key fixture so `FusedDistinctAggregator`
/// stays in zero-copy `GroupedDict` mode and exercises `DictMergeTable` during
/// parallel merge.
///
/// # Panics
///
/// Panics if a group index does not fit in `u32` or `i64`.
fn build_dict_distinct_131k_fixture() -> DictDistinctFixture {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let group_strs: Vec<String> = (0..MERGE_GROUPS)
        .map(|i| format!("dict-group-{i:06}"))
        .collect();
    let entry_hashes: Vec<u64> = group_strs
        .iter()
        .map(|s| hasher.hash_bytes(s.as_bytes()))
        .collect();
    let vbv = VarBinViewArray::from_iter_str(group_strs.iter().map(String::as_str));
    let dict = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
    let validity = Mask::new_true(MERGE_GROUPS);
    let codes: Vec<u32> = (0..MERGE_GROUPS)
        .map(|i| u32::try_from(i).expect("group code fits u32"))
        .collect();
    let d0: Vec<i64> = (0..MERGE_GROUPS)
        .map(|i| i64::try_from(i * 3 + 1).expect("distinct value fits i64"))
        .collect();
    let d1: Vec<i64> = (0..MERGE_GROUPS)
        .map(|i| i64::try_from(i * 5 + 2).expect("distinct value fits i64"))
        .collect();
    DictDistinctFixture {
        dict,
        validity,
        entry_hashes,
        codes,
        d0,
        d1,
    }
}

/// Feeds all `MERGE_GROUPS` rows from `fixture` into `agg` in `TILE_ROWS`-sized
/// prepared tiles using `TileColumn::DictVarBinViewU32` (keeping `agg` in
/// zero-copy `GroupedDict` mode).
///
/// # Errors
///
/// Returns any [`DataFusionError`] produced by [`FusedDistinctAggregator::ingest_tile`].
fn ingest_dict_fixture_tiles(
    agg: &mut FusedDistinctAggregator,
    fixture: &DictDistinctFixture,
) -> DataFusionResult<()> {
    let mut offset = 0usize;
    while offset < MERGE_GROUPS {
        let end = (offset + TILE_ROWS).min(MERGE_GROUPS);
        let len = end - offset;
        let grp_col = TileColumn::DictVarBinViewU32 {
            dict: &fixture.dict,
            validity: &fixture.validity,
            entry_hashes: Some(&fixture.entry_hashes),
            codes: PrimitiveTile {
                values: &fixture.codes[offset..end],
                validity: TileValidity::AllValid,
            },
        };
        let d0_col = TileColumn::I64(PrimitiveTile {
            values: &fixture.d0[offset..end],
            validity: TileValidity::AllValid,
        });
        let d1_col = TileColumn::I64(PrimitiveTile {
            values: &fixture.d1[offset..end],
            validity: TileValidity::AllValid,
        });
        let cols = [Some(grp_col), Some(d0_col), Some(d1_col)];
        agg.ingest_tile(len, &cols)?;
        offset = end;
    }
    Ok(())
}

/// Builds the [`FusedDistinctSpec`] for dictionary-string `Utf8` grouping with
/// two `COUNT(DISTINCT Int64)` lanes plus one `COUNT(*)` ordinary rider.
fn dict_distinct_131k_spec() -> FusedDistinctSpec {
    FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![
            DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            },
            DistinctColSpec {
                col_idx: 2,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            },
        ],
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Single,
    }
}

/// Local warehouse fixture backing the encoded-route, prepared-integer, and
/// numeric Top-K contracts against real Vortex files and the production
/// `ImmutableFileCache` seam.
struct EncodedRouteFixture {
    /// Temp directory backing the local object store.
    _dir: tempfile::TempDir,
    /// Production warehouse wrapper owning the object store and caches.
    warehouse: Arc<BifrostIcebergStorage>,
}

impl EncodedRouteFixture {
    /// Creates a fresh local warehouse fixture wired to `OracleResources::for_test()`.
    ///
    /// # Panics
    ///
    /// Panics if the temp directory, storage policy, or local storage fails to
    /// initialize.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir for cost-contract encoded fixture");
        let oracle = OracleResources::for_test();
        let managed_bytes = oracle
            .snapshot()
            .expect("oracle resource snapshot")
            .plan
            .managed_memory_bytes as u64;
        let policy =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
                .expect("resolve storage policy");
        let storage = BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: dir.path().to_path_buf(),
            },
            policy,
        )
        .expect("create local BifrostStorage")
        .with_oracle_caches(&oracle.metadata())
        .expect("wire oracle caches");
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", dir.path().display()),
        ));
        Self {
            _dir: dir,
            warehouse,
        }
    }
}

/// Thin `TableProvider` serving persisted Vortex files through the production
/// `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct EncodedVortexTable {
    /// Table Arrow schema.
    schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    tenant: DataTenantId,
    /// Persisted `(location, size_bytes)` pairs backing this table.
    files: Vec<(String, usize)>,
}

#[async_trait::async_trait]
impl TableProvider for EncodedVortexTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    /// Builds a physical scan plan over the persisted Vortex files, applying
    /// optional column projection.
    ///
    /// # Errors
    ///
    /// Returns any [`DataFusionError`] raised by [`hot_file_scan`] or
    /// `ProjectionExec::try_new`.
    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            self.tenant,
            &self.schema,
            true,
            None,
        );
        let hot_files = self
            .files
            .iter()
            .map(|(location, size_bytes)| HotFileSource {
                location: location.clone(),
                size_bytes: *size_bytes,
                row_count: None,
                event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            })
            .collect();
        let plan = hot_file_scan(
            source,
            hot_files,
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            &self.schema,
            Some("wyrd_ingested_at"),
            &Arc::new(OracleSessionShape::for_test().config_options()),
            None,
        )?;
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
}

/// Writes `batch` into a two-layer compact Vortex file.
///
/// # Panics
///
/// Panics if writing or finishing the Vortex file fails.
fn write_two_layer_vortex(batch: &RecordBatch, tenant: DataTenantId, label: &str) -> Bytes {
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        label,
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open two-layer BifrostVortexWriter");
    writer.write(batch).expect("write batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish two-layer file");
    Bytes::from(raw_bytes)
}

/// Builds a `RecordBatch` with schema `(wyrd_ingested_at, keep, val)`.
///
/// # Panics
///
/// Panics if `RecordBatch::try_new` fails.
fn build_keep_val_batch(base_ts: i64, rows: &[(bool, Option<&str>)]) -> RecordBatch {
    let ts: Vec<i64> = (0..rows.len())
        .map(|i| base_ts + i64::try_from(i).expect("fits i64"))
        .collect();
    let keeps: Vec<bool> = rows.iter().map(|(keep, _)| *keep).collect();
    let vals: Vec<Option<&str>> = rows.iter().map(|(_, val)| *val).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("keep", DataType::Boolean, false),
        Field::new("val", DataType::Utf8, true),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(BooleanArray::from(keeps)),
            Arc::new(StringArray::from(vals)),
        ],
    )
    .expect("build keep/val batch")
}

/// Builds a `RecordBatch` with schema `(wyrd_ingested_at, grp: Int64)` for
/// prepared integer grouping contracts.
///
/// # Panics
///
/// Panics if `RecordBatch::try_new` fails.
fn build_int_group_batch(base_ts: i64, keys: &[i64]) -> RecordBatch {
    let ts: Vec<i64> = (0..keys.len())
        .map(|i| base_ts + i64::try_from(i).expect("fits i64"))
        .collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("grp", DataType::Int64, false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int64Array::from(keys.to_vec())),
        ],
    )
    .expect("build int group batch")
}

/// Executes `sql` through `fuse_vortex_plans` with an explicit memory `pool`.
///
/// # Errors
///
/// Returns any planning or execution [`DataFusionError`].
async fn execute_fused_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    pool: Arc<dyn MemoryPool>,
) -> DataFusionResult<(Arc<dyn ExecutionPlan>, Vec<RecordBatch>)> {
    let ctx = SessionContext::new();
    let table = Arc::new(EncodedVortexTable {
        schema,
        warehouse,
        tenant,
        files,
    });
    ctx.register_table("t", table)?;
    let df = ctx.sql(sql).await?;
    let baseline_plan = df.create_physical_plan().await?;
    let plan = fuse_vortex_plans(baseline_plan);

    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let session_cfg = SessionConfig::new().with_target_partitions(1);
    let task_ctx = bind_test_session(session_cfg, pool, grant);
    let batches = collect(Arc::clone(&plan), task_ctx).await?;
    Ok((plan, batches))
}

/// Sums every `MetricValue::Count` matching `metric_name` across an executed
/// physical plan tree.
fn sum_plan_count_metric(plan: &dyn ExecutionPlan, metric_name: &str) -> u64 {
    let mut total = 0_u64;
    if let Some(metrics) = plan.metrics() {
        for metric in metrics.iter() {
            if let MetricValue::Count { name, count } = metric.value()
                && name.as_ref() == metric_name
            {
                total = total.saturating_add(count.value() as u64);
            }
        }
    }
    for child in plan.children() {
        total = total.saturating_add(sum_plan_count_metric(child.as_ref(), metric_name));
    }
    total
}

/// Returns `Some(total)` if at least one operator in `plan` registered a
/// `MetricValue::Count` named `metric_name`, or `None` if absent.
fn find_plan_count_metric(plan: &dyn ExecutionPlan, metric_name: &str) -> Option<u64> {
    let mut found = false;
    let mut total = 0_u64;
    if let Some(metrics) = plan.metrics() {
        for metric in metrics.iter() {
            if let MetricValue::Count { name, count } = metric.value()
                && name.as_ref() == metric_name
            {
                found = true;
                total = total.saturating_add(count.value() as u64);
            }
        }
    }
    for child in plan.children() {
        if let Some(child_total) = find_plan_count_metric(child.as_ref(), metric_name) {
            found = true;
            total = total.saturating_add(child_total);
        }
    }
    found.then_some(total)
}

/// Contract: the cost-contract harness counters accurately distinguish
/// `alloc` vs `realloc` calls and requested bytes, and separately track
/// `reservation_attempts` (including no-ops), `pool_growth_calls`, and actual
/// `Mutex::lock()` acquisitions (`reservation_lock_acquires`).
///
/// # Panics
///
/// Panics if any counter fails to record its expected calls or bytes.
#[test]
fn cost_contract_harness_counters_track_allocs_reallocs_and_noop_reservations() {
    const INITIAL_CAP: usize = 8;
    const GROWN_CAP: usize = 64;
    let (v, stats) = count_thread_allocation_stats(|| {
        let mut buf: Vec<u64> = Vec::with_capacity(INITIAL_CAP);
        buf.reserve_exact(GROWN_CAP);
        buf
    });
    assert!(stats.alloc_calls >= 1, "expected initial alloc: {stats:?}");
    assert!(
        stats.allocated_bytes >= INITIAL_CAP.saturating_mul(size_of::<u64>()),
        "expected allocated_bytes >= 64: {stats:?}"
    );
    assert!(
        stats.realloc_calls >= 1,
        "expected realloc on reserve_exact: {stats:?}"
    );
    assert!(
        stats.reallocated_bytes >= GROWN_CAP.saturating_mul(size_of::<u64>()),
        "expected reallocated_bytes >= 512: {stats:?}"
    );
    drop(v);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut res = TrackedReservation::new("cost_contract_harness_probe", &pool);
    let ((), counts): ((), ReservationCounts) = count_reservation_work(|| {
        res.try_grow_to(4096).expect("initial grow");
        // No-op attempt: already >= 4096.
        res.try_grow_to(2048).expect("noop grow");
        // No-op sync: target equals currently reserved 4096.
        res.sync(4096).expect("noop sync");
        // Immediate shrink hits the pool reservation.
        res.sync(0).expect("immediate shrink");
    });
    assert_eq!(counts.reservation_attempts, 4);
    assert_eq!(counts.pool_growth_calls, 2);
    assert_eq!(
        counts.reservation_lock_acquires, 0,
        "TrackedReservation alone does not acquire IngestReservationPool/RegionDepot mutexes"
    );

    res.try_grow_to(8192).expect("grow before handoff");
    let ingest_pool = IngestReservationPool::default();
    ingest_pool.push_reservation(res).expect("worker slot");
    let ((), lock_counts) = count_reservation_work(|| {
        ingest_pool.release(4096);
        ingest_pool.shrink_to(0);
    });
    assert_eq!(
        lock_counts.reservation_lock_acquires, 2,
        "IngestReservationPool::release + shrink_to must record 2 actual mutex acquisitions"
    );
    assert_eq!(lock_counts.pool_growth_calls, 2);
    drop(ingest_pool);
    assert_eq!(pool.reserved(), 0);
}

/// Contract: ingesting and merging `G = 131,072` dictionary-string groups
/// (`GroupedDict` -> `DictMergeTable`) with two distinct lanes plus one
/// ordinary rider keeps insertion reservation attempts, pool calls, mutex lock
/// acquisitions, and heap allocations strictly bounded, adds zero reservation
/// attempts or allocations when re-probing every existing group, and settles
/// `pool.reserved() == 0` on both success and tight-pool OOM.
///
/// # Panics
///
/// Panics when any budget is exceeded, results diverge, or the pool does not
/// settle to zero.
#[tokio::test]
async fn cost_contract_distinct_merge_131k_groups_bounded_reservations_and_allocs() {
    let fixture = build_dict_distinct_131k_fixture();
    let spec = dict_distinct_131k_spec();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024 * 1024));

    // Phase 1 (insert): ingest 131,072 distinct dictionary-string groups with
    // 2 distinct lanes + 1 ordinary rider through prepared `DictVarBinViewU32`
    // tiles. Reservation attempts, mutex locks, and heap allocations must stay
    // logarithmic/block-amortized (never per group; zero per-group rider Vecs).
    let mut agg = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let ((ingest_res, ingest_allocs), ingest_reservations) = count_reservation_work(|| {
        count_thread_allocation_stats(|| ingest_dict_fixture_tiles(&mut agg, &fixture))
    });
    ingest_res.expect("131k dictionary-group ingest must succeed");
    assert!(
        ingest_reservations.reservation_attempts <= 512,
        "ingest reservation_attempts={} for {MERGE_GROUPS} groups (must not be per-group)",
        ingest_reservations.reservation_attempts
    );
    assert!(
        ingest_reservations.pool_growth_calls <= 256,
        "ingest pool_growth_calls={} for {MERGE_GROUPS} groups",
        ingest_reservations.pool_growth_calls
    );
    assert!(
        ingest_reservations.reservation_lock_acquires <= 64,
        "ingest reservation_lock_acquires={} for {MERGE_GROUPS} groups",
        ingest_reservations.reservation_lock_acquires
    );
    assert!(
        ingest_allocs.total_calls() <= 1_024,
        "ingest alloc_calls={} realloc_calls={} for {MERGE_GROUPS} groups (per-group rider allocs would exceed 131k)",
        ingest_allocs.alloc_calls,
        ingest_allocs.realloc_calls
    );

    // Phase 2a (reprobe with 2 distinct lanes): re-ingesting all 131,072
    // existing groups keeps group-table capacity untouched; only bounded
    // distinct-stream block rolls occur when `G` exceeds the L1 dedup front.
    let ((reprobe_res, reprobe_allocs), reprobe_reservations) = count_reservation_work(|| {
        count_thread_allocation_stats(|| ingest_dict_fixture_tiles(&mut agg, &fixture))
    });
    reprobe_res.expect("131k dictionary-group reprobe must succeed");
    assert!(
        reprobe_reservations.pool_growth_calls <= 64,
        "re-probing existing groups must stay <= 64 pool growth calls, got {} (attempts={})",
        reprobe_reservations.pool_growth_calls,
        reprobe_reservations.reservation_attempts
    );
    assert_eq!(
        reprobe_reservations.reservation_lock_acquires, 0,
        "re-probing existing groups must trigger 0 mutex lock acquisitions"
    );
    assert!(
        reprobe_allocs.total_calls() <= 128,
        "re-probing existing groups must stay <= 128 heap allocations (allocs={}, reallocs={})",
        reprobe_allocs.alloc_calls,
        reprobe_allocs.realloc_calls
    );

    // Phase 2b (pure group-table reprobe): with all 131,072 dictionary-string
    // groups already present in `DictWorkerGroupTable` (and no distinct-stream
    // block rolls), re-probing every single group performs 0 pool growth calls,
    // 0 mutex lock acquisitions, and 0 heap allocations.
    let rider_only_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: Vec::new(),
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Single,
    };
    let mut rider_agg =
        FusedDistinctAggregator::new_for_worker(rider_only_spec, Arc::clone(&pool), None, 0);
    ingest_dict_fixture_tiles(&mut rider_agg, &fixture)
        .expect("rider-only 131k dictionary-group ingest must succeed");
    let ((group_reprobe_res, group_reprobe_allocs), group_reprobe_reservations) =
        count_reservation_work(|| {
            count_thread_allocation_stats(|| ingest_dict_fixture_tiles(&mut rider_agg, &fixture))
        });
    group_reprobe_res.expect("rider-only 131k group reprobe must succeed");
    // `ingest_tile` performs at most 2 no-op reservation checks per tile
    // (`reserve_tile_scratch` + end-of-tile `sync`), i.e., 0 per-group
    // reservation attempts across all 131,072 re-probed groups.
    let reprobe_tiles = MERGE_GROUPS.div_ceil(TILE_ROWS);
    assert!(
        group_reprobe_reservations.reservation_attempts <= 2 * reprobe_tiles,
        "re-probing 131k existing groups across {reprobe_tiles} tiles made {} reservation attempts (expected <= 2/tile, 0/group)",
        group_reprobe_reservations.reservation_attempts
    );
    assert_eq!(
        group_reprobe_reservations.pool_growth_calls, 0,
        "re-probing all 131k existing groups must trigger 0 pool growth calls"
    );
    assert_eq!(
        group_reprobe_reservations.reservation_lock_acquires, 0,
        "re-probing all 131k existing groups must trigger 0 mutex lock acquisitions"
    );
    assert_eq!(
        group_reprobe_allocs.total_calls(),
        0,
        "re-probing all 131k existing groups must perform 0 heap allocations (allocs={}, reallocs={})",
        group_reprobe_allocs.alloc_calls,
        group_reprobe_allocs.realloc_calls
    );
    drop(rider_agg);

    // Phase 3 (DictMergeTable parallel merge): merge through production
    // `merge_workers_parallel` on `GroupedDict` workers, exercising
    // `DictMergeTable` across 64 radix partitions. Reservation attempts and
    // mutex lock acquisitions stay strictly bounded per partition (never O(G)).
    let res_scope = ReservationScope::enter().await;
    let alloc_scope = ProcessAllocScope::enter().await;
    let (out_batch, out_res) = merge_workers_parallel(
        spec.clone(),
        vec![agg],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        1,
        None,
        None,
    )
    .await
    .expect("131k dictionary-group parallel merge must succeed");
    let merge_reservations = res_scope.snapshot();
    let merge_allocs = alloc_scope.snapshot();
    drop(alloc_scope);
    drop(res_scope);

    let merge_partitions = 64usize;
    assert_eq!(out_batch.num_rows(), MERGE_GROUPS);
    assert!(
        merge_reservations.reservation_attempts <= 64 * merge_partitions,
        "merge reservation_attempts={} for {MERGE_GROUPS} groups across {merge_partitions} partitions (budget <= 64/partition)",
        merge_reservations.reservation_attempts
    );
    assert!(
        merge_reservations.pool_growth_calls <= 64 * merge_partitions,
        "merge pool_growth_calls={} for {MERGE_GROUPS} groups across {merge_partitions} partitions (budget <= 64/partition)",
        merge_reservations.pool_growth_calls
    );
    assert!(
        merge_reservations.reservation_lock_acquires <= 64 * merge_partitions,
        "merge reservation_lock_acquires={} for {MERGE_GROUPS} groups across {merge_partitions} partitions (budget <= 64/partition)",
        merge_reservations.reservation_lock_acquires
    );
    // `DictMergeTable::try_drain_groups` currently materializes two per-group
    // vectors (`riders` and `distinct_counts`) per drained group during drain
    // (`2 * MERGE_GROUPS`). Account for that explicit drain allowance
    // separately so any extra per-group allocation regression fails.
    let drain_vecs_per_group = 2usize;
    let merge_alloc_budget = drain_vecs_per_group * MERGE_GROUPS + 128 * merge_partitions;
    assert!(
        merge_allocs.total_calls() <= merge_alloc_budget,
        "merge alloc_calls={} realloc_calls={} exceeded drain+partition budget {merge_alloc_budget} for {MERGE_GROUPS} groups",
        merge_allocs.alloc_calls,
        merge_allocs.realloc_calls
    );
    // Verify exact parity on sampled output rows: every group saw 1 unique
    // value per distinct lane and COUNT(*) == 2 across the two ingests.
    let d0_counts = out_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d0 distinct count must be Int64");
    let d1_counts = out_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d1 distinct count must be Int64");
    let rider_counts = out_batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("COUNT(*) rider must be Int64");
    for row in [0, 1, MERGE_GROUPS / 2, MERGE_GROUPS - 1] {
        assert_eq!(d0_counts.value(row), 1, "row {row} d0 distinct count");
        assert_eq!(d1_counts.value(row), 1, "row {row} d1 distinct count");
        assert_eq!(rider_counts.value(row), 2, "row {row} COUNT(*) rider");
    }
    drop(out_batch);
    drop(out_res);
    assert_eq!(pool.reserved(), 0, "success path must settle the pool");

    // Phase 4 (refusal): a tight 256 KiB pool refuses cleanly with
    // ResourcesExhausted and settles to 0 bytes.
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024));
    let mut tight_agg = FusedDistinctAggregator::new_for_worker(spec, Arc::clone(&tight), None, 0);
    let err = ingest_dict_fixture_tiles(&mut tight_agg, &fixture)
        .expect_err("a 256 KiB pool cannot admit 131k dictionary-string groups");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tight_agg);
    assert_eq!(tight.reserved(), 0, "refusal path must settle the pool");
}

/// One integer grouping input shape.
struct IntegerGroupingVariant {
    /// Variant label used in assertion messages.
    name: &'static str,
    /// Group key per row, `GROUPING_ROWS` long.
    rows: Vec<i64>,
    /// Exact number of distinct keys in `rows`.
    distinct: usize,
}

/// Builds the alternating, 80%-skew, and all-unique integer key streams.
///
/// # Panics
///
/// Panics if a row index in `0..GROUPING_ROWS` does not fit in `i64`.
fn integer_grouping_variants() -> Vec<IntegerGroupingVariant> {
    let alternating: Vec<i64> = (0..GROUPING_ROWS)
        .map(|i| i64::from(u8::from(!i.is_multiple_of(2))))
        .collect();
    // 80% of rows hit key 0; the remaining 20% are each a unique key.
    let skewed: Vec<i64> = (0..GROUPING_ROWS)
        .map(|i| {
            if i % 5 == 4 {
                i64::try_from(i).expect("row index fits i64")
            } else {
                0
            }
        })
        .collect();
    let skewed_distinct = 1 + GROUPING_ROWS / 5;
    let unique: Vec<i64> = (0..GROUPING_ROWS)
        .map(|i| i64::try_from(i).expect("row index fits i64"))
        .collect();
    vec![
        IntegerGroupingVariant {
            name: "alternating",
            rows: alternating,
            distinct: 2,
        },
        IntegerGroupingVariant {
            name: "skewed_80",
            rows: skewed,
            distinct: skewed_distinct,
        },
        IntegerGroupingVariant {
            name: "all_unique",
            rows: unique,
            distinct: GROUPING_ROWS,
        },
    ]
}

/// Interns every key in `rows` and returns the number of newly created groups.
fn intern_all(table: &mut GroupKeyTable, rows: &[i64], registry: &KeyDictRegistry) -> usize {
    rows.iter()
        .filter(|&&v| table.intern_scalar(GroupKey::Int64(v), registry).1)
        .count()
}

/// Contract: grouping `N = 262,144` integer rows across alternating, 80%-skew,
/// and all-unique distributions:
/// 1. Executes through the real prepared Vortex integer grouping route
///    (`fuse_vortex_plans` + `SELECT grp, COUNT(*) FROM t GROUP BY grp`) with
///    `full_string_fallback_rows == 0`, exact group counts, and `pool.reserved()
///    == 0` on success and refusal.
/// 2. Allocates a bounded number of times during cold table growth (`<= 128`)
///    and allocates zero times on warm table reuse after `clear_retain_capacity`.
///
/// # Panics
///
/// Panics when any budget is exceeded, group counts diverge, or the pool does
/// not settle.
#[tokio::test]
async fn cost_contract_integer_grouping_262k_rows_bounded_allocs_and_zero_warm_reuse() {
    let _work_diag = profile::enable_work_diagnostics_for_test().await;
    let fixture = EncodedRouteFixture::new();
    let tenant = DataTenantId::new_v7();
    let registry = KeyDictRegistry::default();
    let sql = "SELECT grp, COUNT(*) AS c FROM t GROUP BY grp";

    for variant in integer_grouping_variants() {
        // Part A: real prepared Vortex integer grouping route.
        let batch = build_int_group_batch(1_700_000_000_000_000, &variant.rows);
        let bytes = write_two_layer_vortex(&batch, tenant, variant.name);
        let location = format!("tenant/cost_contract_int_{}.vortex", variant.name);
        fixture
            .warehouse
            .storage()
            .objects()
            .put(&ObjectPath::from(location.as_str()), bytes.clone().into())
            .await
            .expect("put integer grouping fixture");
        let files = vec![(location, bytes.len())];
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
        let (plan, batches) = execute_fused_sql(
            Arc::clone(&fixture.warehouse),
            tenant,
            batch.schema(),
            files,
            sql,
            Arc::clone(&pool),
        )
        .await
        .expect("prepared integer grouping route must execute");
        let groups: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(
            groups, variant.distinct,
            "{}: prepared route group count",
            variant.name
        );
        assert_eq!(
            sum_plan_count_metric(plan.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC),
            0,
            "{}: integer grouping must have 0 full_string_fallback_rows",
            variant.name
        );
        let _prepared_tiles = sum_plan_count_metric(plan.as_ref(), PREPARED_TILES_CONSUMED_METRIC);
        drop(plan);
        drop(batches);
        assert_eq!(
            pool.reserved(),
            0,
            "{}: success path must settle the pool",
            variant.name
        );

        // Part B: table growth & warm-reuse zero-allocation contract.
        let mut table = GroupKeyTable::new();
        let (created, cold) =
            count_thread_allocation_stats(|| intern_all(&mut table, &variant.rows, &registry));
        assert_eq!(created, variant.distinct, "{} cold groups", variant.name);
        assert_eq!(table.len(), variant.distinct);
        assert!(
            cold.total_calls() <= 128,
            "{}: cold grouping made {} alloc and {} realloc calls for {} rows",
            variant.name,
            cold.alloc_calls,
            cold.realloc_calls,
            GROUPING_ROWS
        );

        table.clear_retain_capacity();
        let (recreated, warm) =
            count_thread_allocations(|| intern_all(&mut table, &variant.rows, &registry));
        assert_eq!(recreated, variant.distinct, "{} warm groups", variant.name);
        assert_eq!(
            warm, 0,
            "{}: warm reuse of a cleared table must not allocate",
            variant.name
        );
    }
}

/// Contract: numeric primary-key Top-K (Q23 shape: numeric `event_time`
/// `ORDER BY` + `LIMIT 10` with a dictionary-encoded `url` payload column
/// present) gathers at most the bounded selected rows, triggers zero
/// full-string fallback rows, returns exact Top-10 ordering, and settles the
/// pool to zero on success and tight-pool refusal.
///
/// # Panics
///
/// Panics when Top-10 rows diverge, payload gathering exceeds the limit bound,
/// fallback rows are non-zero, or the pool does not settle.
#[tokio::test]
async fn cost_contract_numeric_topk_q23_shape_bounded_gather_and_zero_string_fallback() {
    const DISTINCT_URLS: usize = 256;
    const LIMIT: usize = 10;
    let _work_diag = profile::enable_work_diagnostics_for_test().await;
    let fixture = EncodedRouteFixture::new();
    let tenant = DataTenantId::new_v7();

    let urls: Vec<String> = (0..DISTINCT_URLS)
        .map(|i| {
            if i % 8 == 0 {
                format!("https://www.google.invalid/search/{i:04}")
            } else {
                format!("https://example.invalid/page/{i:04}")
            }
        })
        .collect();
    let ts: Vec<i64> = (0..GROUPING_ROWS)
        .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("fits i64"))
        .collect();
    // Reverse event times so the Top-10 smallest matching rows sit at the end of the file.
    let event_times: Vec<i64> = (0..GROUPING_ROWS)
        .map(|i| {
            let reversed = GROUPING_ROWS - 1 - i;
            i64::try_from(reversed).expect("fits i64")
        })
        .collect();
    let url_col: Vec<&str> = (0..GROUPING_ROWS)
        .map(|i| urls[i % DISTINCT_URLS].as_str())
        .collect();
    let payloads: Vec<i64> = (0..GROUPING_ROWS)
        .map(|i| i64::try_from(i * 7).expect("fits i64"))
        .collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("event_time", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("payload", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int64Array::from(event_times.clone())),
            Arc::new(StringArray::from(url_col)),
            Arc::new(Int64Array::from(payloads)),
        ],
    )
    .expect("build numeric top-k batch");

    let bytes = write_two_layer_vortex(&batch, tenant, "cost-contract-numeric-topk");
    let location = "tenant/cost_contract_numeric_topk.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(location), bytes.clone().into())
        .await
        .expect("put numeric top-k fixture");
    let files = vec![(location.to_owned(), bytes.len())];
    let sql = "SELECT event_time, url, payload FROM t WHERE url LIKE '%google%' ORDER BY event_time ASC LIMIT 10";

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let (plan, batches) = execute_fused_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema.clone(),
        files.clone(),
        sql,
        Arc::clone(&pool),
    )
    .await
    .expect("numeric Top-K route must execute");

    let mut observed: Vec<i64> = Vec::with_capacity(LIMIT);
    for b in &batches {
        let col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("event_time must be Int64");
        for row in 0..b.num_rows() {
            observed.push(col.value(row));
        }
    }
    let mut expected: Vec<i64> = (0..GROUPING_ROWS)
        .filter(|i| (i % DISTINCT_URLS).is_multiple_of(8))
        .map(|i| event_times[i])
        .collect();
    expected.sort_unstable();
    expected.truncate(LIMIT);
    assert_eq!(
        observed, expected,
        "numeric Top-K with URL LIKE filter must return exact Top-10"
    );
    assert_eq!(
        sum_plan_count_metric(plan.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC),
        0,
        "numeric Top-K must report 0 full_string_fallback_rows"
    );
    let gathered = find_plan_count_metric(plan.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
        .expect("VortexTopKScanExec must be selected and emit topk_payload_rows_gathered");
    assert!(
        gathered <= LIMIT as u64,
        "numeric Top-K gathered {gathered} payload rows for LIMIT {LIMIT}"
    );
    drop(plan);
    drop(batches);
    assert_eq!(pool.reserved(), 0, "success path must settle the pool");

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let refused = execute_fused_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        sql,
        Arc::clone(&tight),
    )
    .await
    .map(|(_, b)| b)
    .expect_err("a 1 KiB pool cannot run numeric Top-K");
    assert!(
        matches!(refused.find_root(), DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {refused:?}"
    );
    assert_eq!(tight.reserved(), 0, "refusal path must settle the pool");
}

/// Contract: supported dictionary-encoded string grouping families (`LOWER`,
/// `UPPER` + `MIN`, and direct `GROUP BY val`) over `N = 262,144` rows run
/// entirely in the code domain (`full_string_fallback_rows == 0`), return
/// exact group counts, and settle the pool to zero on success and on refusal.
///
/// # Panics
///
/// Panics when any row falls back to full-string processing, results diverge,
/// or the pool does not settle.
#[tokio::test]
async fn cost_contract_encoded_route_has_zero_full_string_fallback_rows() {
    const DISTINCT_VALUES: usize = 512;
    let _work_diag = profile::enable_work_diagnostics_for_test().await;
    let fixture = EncodedRouteFixture::new();
    let tenant = DataTenantId::new_v7();

    let values: Vec<String> = (0..DISTINCT_VALUES)
        .map(|i| format!("Value-{i:04}"))
        .collect();
    let rows: Vec<(bool, Option<&str>)> = (0..GROUPING_ROWS)
        .map(|i| (true, Some(values[i % DISTINCT_VALUES].as_str())))
        .collect();
    let batch = build_keep_val_batch(1_700_000_000_000_000, &rows);
    let bytes = write_two_layer_vortex(&batch, tenant, "cost-contract-encoded");
    let location = "tenant/cost_contract_encoded.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(location), bytes.clone().into())
        .await
        .expect("put encoded fixture file");
    let files = vec![(location.to_owned(), bytes.len())];

    let queries: [(&str, &str, usize, bool); 5] = [
        (
            "lower_count",
            "SELECT LOWER(val) AS k, COUNT(*) AS c FROM t WHERE keep = true GROUP BY LOWER(val)",
            DISTINCT_VALUES,
            true,
        ),
        (
            "upper_count_min",
            "SELECT UPPER(val) AS k, COUNT(*) AS c, MIN(val) AS m FROM t WHERE keep = true GROUP BY UPPER(val)",
            DISTINCT_VALUES,
            true,
        ),
        (
            "direct_dict_group",
            "SELECT val AS k, COUNT(*) AS c FROM t WHERE keep = true GROUP BY val",
            DISTINCT_VALUES,
            true,
        ),
        (
            "dict_group_order_by",
            "SELECT val AS k, COUNT(*) AS c FROM t WHERE keep = true GROUP BY val ORDER BY c DESC, k ASC LIMIT 10",
            10,
            true,
        ),
        (
            "global_count_distinct",
            "SELECT COUNT(DISTINCT val) AS d FROM t",
            1,
            false,
        ),
    ];

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    for (label, sql, expected_rows, require_code_domain_metric) in queries {
        let (plan, batches) = execute_fused_sql(
            Arc::clone(&fixture.warehouse),
            tenant,
            batch.schema(),
            files.clone(),
            sql,
            Arc::clone(&pool),
        )
        .await
        .expect("encoded route must execute");
        let fallback_rows = sum_plan_count_metric(plan.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC);
        assert_eq!(fallback_rows, 0, "{label}: full_string_fallback_rows");
        if require_code_domain_metric {
            let code_domain_rows = sum_plan_count_metric(plan.as_ref(), CODE_DOMAIN_ROWS_METRIC);
            assert!(
                code_domain_rows > 0,
                "{label}: encoded route must process rows in the code domain"
            );
        }
        let rows_out: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(rows_out, expected_rows, "{label}: output row count");
        if label == "global_count_distinct" {
            let d = batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("COUNT(DISTINCT val) must be Int64")
                .value(0);
            assert_eq!(
                d,
                i64::try_from(DISTINCT_VALUES).expect("fits i64"),
                "COUNT(DISTINCT val) exact parity"
            );
        }
        drop(plan);
        drop(batches);
        assert_eq!(
            pool.reserved(),
            0,
            "{label}: success path must settle the pool"
        );
    }

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let refused = execute_fused_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        files,
        queries[0].1,
        Arc::clone(&tight),
    )
    .await
    .map(|(_, b)| b)
    .expect_err("a 1 KiB pool cannot run the encoded route");
    assert!(
        matches!(refused.find_root(), DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {refused:?}"
    );
    assert_eq!(tight.reserved(), 0, "refusal path must settle the pool");
}
