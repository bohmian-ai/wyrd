//! Oracle engine contracts over the shared memory depot: governed depot
//! trimming, dense `u32` ingest, spill recovery, merge layout fit, and parked
//! `T1`/slab charging on the governed root.

use std::sync::Arc;

use arrow::array::{Int64Array, RecordBatch};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use crate::resources::memory::{MergePhaseGrant, PooledVec, RegionDepot, TrackedReservation};

/// Verifies governed depot trimming under merge-grant pressure and dense `u32`
/// table eligibility, ingestion, and sparse outlier rejection.
///
/// # Panics
///
/// Panics if pressure trim, sub-1 MiB shrink, or dense `u32` checks fail.
fn assert_governed_depot_pressure_trim_and_dense_u32() {
    use crate::oracle::vortex_engine::agg_state::AggKind;
    use crate::oracle::vortex_engine::ingest::DenseU32Table;

    // 1. Governed depot shrinks under admission and allocation pressure and settles to 0.
    let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw);
    let parked = depot.take(8 << 20);
    depot.put(parked);
    assert_eq!(depot.entries(), 1);
    let mut active = TrackedReservation::new("active", &pool);
    active.sync(44 << 20).expect("active reservation");
    let grant = MergePhaseGrant::acquire(&pool, "merge", 2, 0, Some(16 << 20))
        .expect("pressure trim admits merge grant");
    assert_eq!(
        depot.entries(),
        0,
        "depot must trim under admission pressure"
    );
    assert_eq!(grant.reserved_bytes(), 16 << 20);
    // Immediate sub-1 MiB shrink reconciliation.
    active.sync((44 << 20) - 4096).expect("sub-1MiB shrink");
    assert_eq!(pool.reserved(), (44 << 20) - 4096 + (16 << 20));
    drop(grant);
    drop(active);
    depot.trim();
    assert_eq!(pool.reserved(), 0);

    // 2. Dense u32 eligibility rejects sparse wide spans, accepts dense grant-fitting
    //    spans, ingests rows directly, and rejects sparse outlying growth.
    let aggs = [AggKind::CountStar];
    let sparse = [0u32, 10_000_000];
    assert!(DenseU32Table::try_init_with_grant(&sparse, &aggs, 2 << 20).is_none());
    let dense: Vec<u32> = (0..4_096u32).collect();
    let mut dense_tbl =
        DenseU32Table::try_init_with_grant(&dense, &aggs, 2 << 20).expect("dense init");
    assert_eq!(dense_tbl.ingest_count_star(&dense), dense.len());
    assert_eq!(dense_tbl.count_star_total(), dense.len() as u64);
    let outlier = [1_000_000u32];
    assert_eq!(
        dense_tbl.ingest_count_star(&outlier),
        0,
        "sparse outlying key must trigger hash fallback rather than allocating sparse table"
    );
}

/// Inserts `(count, sum)` pairs from `batches` with schema `(UInt32, Int64,
/// Int64)` into `out`.
///
/// # Panics
///
/// Panics if the batch columns do not match `(UInt32, Int64, Int64)`.
fn collect_u32_count_sum_batches(
    batches: &[RecordBatch],
    out: &mut std::collections::HashMap<u32, (i64, i64)>,
) {
    use arrow::array::UInt32Array;

    for batch in batches {
        let ks = batch
            .column(0)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("k");
        let cs = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let ss = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        for i in 0..batch.num_rows() {
            out.insert(ks.value(i), (cs.value(i), ss.value(i)));
        }
    }
}

/// Shared constrained-grant spill harness owning the scratch directory,
/// byte ledger, disk manager, region depot, and memory pool.
struct SpillContractEnv {
    /// Scratch directory kept alive for spill files.
    _scratch_dir: tempfile::TempDir,
    /// Lazy disk guard returned by `charged_spill_factory`.
    _lazy_disk: crate::resources::spill::LazySpillDisk,
    /// Process scratch byte ledger verifying spill cleanup.
    scratch_ledger: wyrd_runtime::resources::ByteLedger,
    /// Configured `DiskManager` backed by the charged spill factory.
    disk_manager: Arc<datafusion::execution::disk_manager::DiskManager>,
    /// Governed depot bound to `spill_pool`.
    spill_depot: Arc<RegionDepot>,
    /// Constrained 64 KiB memory pool forcing active disk spill.
    spill_pool: Arc<dyn MemoryPool>,
    /// Shared 8-partition plan (`bits = 3`).
    plan: crate::oracle::hash_partition::PartitionPlan,
}

/// Finished inline-key worker parts, sealed spill run, and expected per-key
/// `(count, sum)` totals.
type InlineKeySpillFixture = (
    crate::oracle::vortex_engine::ingest::FinishedWorkerParts<u128>,
    Arc<crate::oracle::vortex_engine::ingest::spill::SealedSpillRun<u128>>,
    std::collections::HashMap<u32, (i64, i64)>,
);

/// Sealed typed-scatter spill run and expected per-key `(count, sum)` totals.
type TypedScatterSpillFixture = (
    Arc<crate::oracle::vortex_engine::ingest::spill::SealedSpillRun<u32>>,
    std::collections::HashMap<u32, (i64, i64)>,
);

impl SpillContractEnv {
    /// Constructs a 64 KiB constrained-grant spill test environment.
    ///
    /// # Panics
    ///
    /// Panics if the tempdir, spill factory, or disk manager cannot be built.
    fn new() -> Self {
        let spill_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
        let (spill_depot, spill_pool) = RegionDepot::for_pool(spill_raw);
        let scratch_dir = tempfile::tempdir().expect("scratch dir");
        let scratch_ledger = wyrd_runtime::resources::ByteLedger::new(16 << 20);
        let (spill_factory, lazy_disk) = crate::resources::spill::charged_spill_factory(
            scratch_dir.path(),
            8 << 20,
            &scratch_ledger,
        )
        .expect("charged spill factory");
        let disk_manager = Arc::new(
            datafusion::execution::disk_manager::DiskManagerBuilder::default()
                .with_temp_file_factory(spill_factory)
                .build()
                .expect("disk manager"),
        );
        Self {
            _scratch_dir: scratch_dir,
            _lazy_disk: lazy_disk,
            scratch_ledger,
            disk_manager,
            spill_depot,
            spill_pool,
            plan: crate::oracle::hash_partition::PartitionPlan::with_bits(3),
        }
    }

    /// Drives constrained-grant `COUNT(*)` ingest into disk spill and returns
    /// the finished worker parts, sealed spill run, and expected counts.
    ///
    /// # Panics
    ///
    /// Panics if ingest exceeds the 64 KiB pool, fails to spill, or fails to
    /// finish.
    fn ingest_count_star_spill(
        &self,
        aggs: &[crate::oracle::vortex_engine::agg_state::AggKind],
        scatter: &crate::oracle::vortex_engine::partitions::ScatterSpec,
    ) -> (
        crate::oracle::vortex_engine::ingest::FinishedWorkerParts<u32>,
        Arc<crate::oracle::vortex_engine::ingest::spill::SealedSpillRun<u32>>,
        std::collections::HashMap<u32, u64>,
    ) {
        use crate::oracle::vortex_engine::german_str::StrArena;
        use crate::oracle::vortex_engine::ingest::WorkerKeyState;

        let arena = StrArena::default();
        let mut state = WorkerKeyState::<u32>::new_with_plan_and_depot(
            aggs,
            scatter,
            Some(&self.spill_pool),
            Some(Arc::clone(&self.spill_depot)),
            self.plan,
        )
        .expect("pooled worker state")
        .with_disk_manager(Arc::clone(&self.disk_manager));
        let mut expected_counts = std::collections::HashMap::<u32, u64>::new();
        for row in 0..20_000u64 {
            let k = (row % 6_000) as u32;
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            state.ingest_count_only_row(k, h, aggs, &[], &arena);
            *expected_counts.entry(k).or_insert(0) += 1;
            assert!(self.spill_pool.reserved() <= 64 << 10);
        }
        assert!(
            state.spilled_bytes() > 0 && state.spilled_records() > 0,
            "constrained-grant ingest must spill blocks to disk"
        );
        assert!(
            self.scratch_ledger.used() > 0,
            "spill must charge the process scratch ledger"
        );
        let mut finished = state.finish(0, aggs).expect("production finish");
        let spill = finished.spill.take().expect("sealed spill run");
        (finished, spill, expected_counts)
    }

    /// Drives spilled `COUNT(*)` recovery through production merge refill with
    /// bounded group capacity and verifies exact per-key counts and full
    /// resource settlement.
    ///
    /// # Panics
    ///
    /// Panics if recovered counts differ or pool/scratch bytes remain non-zero.
    fn assert_spilled_count_star_recovery(&self) {
        use arrow::array::{ArrayRef, UInt32Array};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode};
        use crate::oracle::vortex_engine::german_str::StrStore;
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, ScatterSpec};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
        use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

        let aggs = [AggKind::CountStar];
        let scatter = ScatterSpec::build(&aggs);
        let (mut finished, spill, expected_counts) = self.ingest_count_star_spill(&aggs, &scatter);

        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_count_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::UInt32, false),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let ingest_res = IngestReservationPool::default();
        let merge_ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            output_schema: &output_schema,
            store: &store,
            hasher: &hasher,
            ingest_res: &ingest_res,
        };
        let mut recovered = std::collections::HashMap::<u32, u64>::new();
        for p in 0..self.plan.num_partitions() {
            let inp = PartitionInput::<u32> {
                flushed: std::mem::take(&mut finished.flushed[p]),
                scattered: std::mem::take(&mut finished.scattered[p]),
                spills: vec![Arc::clone(&spill)],
                null_acc: None,
            };
            let batches = execute_merge_partition_at_with_max_groups(
                (p, self.plan.radix_shift()),
                inp,
                &merge_ctx,
                &mut tracked,
                256,
                &|k_opt, _| BorrowedSortVal::U64(Some(u64::from(k_opt.expect("non-null")))),
                &|ks| {
                    let vals: Vec<u32> = ks.iter().map(|k| k.expect("non-null")).collect();
                    Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
                },
            )
            .expect("production merge refill for COUNT(*)");
            for batch in &batches {
                let keys = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .expect("u32 key");
                let cnts = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count");
                for i in 0..batch.num_rows() {
                    let c = u64::try_from(cnts.value(i)).expect("non-negative");
                    *recovered.entry(keys.value(i)).or_insert(0) += c;
                }
            }
        }
        assert_eq!(
            recovered, expected_counts,
            "production merge spill/refill must recover exact per-key counts"
        );
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        drop(spill);
        drop(finished);
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }

    /// Drives inline-in-key `COUNT(*) + SUM(i64)` scatter bursts into spill and
    /// returns the finished parts, sealed spill run, and expected per-key
    /// `(count, sum)` pairs.
    ///
    /// # Panics
    ///
    /// Panics if worker initialization, spilling, or finish fails.
    fn ingest_inline_key_spill(
        &self,
        sum_aggs: &[crate::oracle::vortex_engine::agg_state::AggKind],
        inline_scatter: &crate::oracle::vortex_engine::partitions::ScatterSpec,
        sum_shift: u32,
        hasher: &datafusion::common::hash_utils::LocalByteHasher,
    ) -> InlineKeySpillFixture {
        use crate::oracle::vortex_engine::german_str::StrStore;
        use crate::oracle::vortex_engine::ingest::WorkerKeyState;
        use crate::oracle::vortex_engine::key_layout::GroupKey;

        let mut inline_state = WorkerKeyState::<u128>::new_with_plan_and_depot(
            sum_aggs,
            inline_scatter,
            Some(&self.spill_pool),
            Some(Arc::clone(&self.spill_depot)),
            self.plan,
        )
        .expect("inline worker")
        .with_disk_manager(Arc::clone(&self.disk_manager));
        let mut expected_inline = std::collections::HashMap::<u32, (i64, i64)>::new();
        let mut part_bufs: Vec<Vec<u128>> = vec![Vec::new(); self.plan.num_partitions()];
        let empty_store = StrStore::single(&[], &[]);
        for row in 0..6_000u64 {
            let k = (row % 500) as u32;
            let val = i64::try_from((row % 53) + 1).expect("fits") - 20;
            let pure_k = u128::from(k);
            let h = pure_k.hash_key(&empty_store, hasher);
            let p = self.plan.partition_for_hash(h);
            part_bufs[p].push(pure_k | (u128::from(val.cast_unsigned()) << sum_shift));
            let entry = expected_inline.entry(k).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += val;
            if part_bufs[p].len() >= 16 {
                inline_state.push_scatter_keys_burst(p, &part_bufs[p]);
                part_bufs[p].clear();
            }
        }
        for (p, buf) in part_bufs.iter_mut().enumerate() {
            if !buf.is_empty() {
                inline_state.push_scatter_keys_burst(p, buf);
                buf.clear();
            }
        }
        assert!(inline_state.spilled_bytes() > 0);
        let mut inline_fin = inline_state.finish(0, sum_aggs).expect("inline finish");
        let inline_spill = inline_fin.spill.take().expect("inline spill");
        (inline_fin, inline_spill, expected_inline)
    }
}

/// Returns the `[COUNT(*), SUM(Int64)]` aggregate descriptor pair used by
/// inline-key and typed-scatter spill recovery tests.
fn count_sum_aggs() -> [crate::oracle::vortex_engine::agg_state::AggKind; 2] {
    use crate::oracle::vortex_engine::agg_state::AggKind;

    [
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ]
}

/// Returns the `(k: UInt32, cnt: Int64, sum: Int64?)` output schema for
/// `COUNT(*) + SUM(i64)` spill-merge tests.
fn count_sum_output_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt32, false),
        Field::new("cnt", DataType::Int64, false),
        Field::new("sum", DataType::Int64, true),
    ]))
}

impl SpillContractEnv {
    /// Writes a 512-row typed `I64` scatter spill run and returns the sealed
    /// run together with expected per-key `(count, sum)` totals.
    ///
    /// # Panics
    ///
    /// Panics if the spill store cannot be created, written, or sealed.
    fn write_typed_scatter_spill(&self) -> TypedScatterSpillFixture {
        use crate::oracle::vortex_engine::agg_state::{NullableVec, TypedScatterCol};
        use crate::oracle::vortex_engine::partitions::PartitionScatter;

        let mut typed_store = crate::oracle::vortex_engine::ingest::spill::SpillStore::<u32>::new(
            &self.disk_manager,
            1,
            None,
        )
        .expect("typed spill store");
        let mut expected_typed = std::collections::HashMap::<u32, (i64, i64)>::new();
        let mut tk = Vec::new();
        let mut tv = Vec::new();
        for row in 0..512u64 {
            let k = (row % 64) as u32;
            let v = i64::try_from((row % 31) + 1).expect("fits") - 10;
            tk.push(k);
            tv.push(v);
            let e = expected_typed.entry(k).or_insert((0, 0));
            e.0 += 1;
            e.1 += v;
        }
        typed_store
            .write_scatter(
                0,
                &PartitionScatter {
                    keys: tk,
                    run_lens: Vec::new(),
                    cols: vec![TypedScatterCol::I64(NullableVec::from_parts(tv, None))],
                    depot: None,
                },
                None,
                None,
            )
            .expect("write typed scatter");
        let typed_sealed = Arc::new(
            typed_store
                .finish_writing(0, None, None)
                .expect("seal typed"),
        );
        (typed_sealed, expected_typed)
    }

    /// Drives spilled inline-in-key `COUNT(*) + SUM(i64)` through production
    /// merge refill and verifies exact recovery.
    ///
    /// # Panics
    ///
    /// Panics if inline payload activation, merge recovery, or cleanup fails.
    fn assert_inline_key_spill_recovery(&self) {
        use arrow::array::{ArrayRef, UInt32Array};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::AggregateOutputMode;
        use crate::oracle::vortex_engine::german_str::StrStore;
        use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, ScatterSpec};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
        use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

        let sum_aggs = count_sum_aggs();
        let key_cols = [(0usize, Arc::new(Field::new("k", DataType::UInt32, false)))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::UInt32, false)], 64, false).expect("schema"),
        );
        let inline_scatter =
            ScatterSpec::build_with_inline(&sum_aggs, &[None, None], &key_cols, &mut layout);
        let sum_shift = inline_scatter
            .inline_payload
            .as_ref()
            .expect("inline payload active")
            .cols[0]
            .fixed_col
            .bit_offset;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let (mut inline_fin, inline_spill, expected_inline) =
            self.ingest_inline_key_spill(&sum_aggs, &inline_scatter, u32::from(sum_shift), &hasher);

        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_inline_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let out_schema = count_sum_output_schema();
        let ingest_res = IngestReservationPool::default();
        let merge_ctx = MergeContext {
            aggs: &sum_aggs,
            scatter_spec: &inline_scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            output_schema: &out_schema,
            store: &store,
            hasher: &hasher,
            ingest_res: &ingest_res,
        };
        let mut actual_inline = std::collections::HashMap::<u32, (i64, i64)>::new();
        for p in 0..self.plan.num_partitions() {
            let inp = PartitionInput::<u128> {
                flushed: std::mem::take(&mut inline_fin.flushed[p]),
                scattered: std::mem::take(&mut inline_fin.scattered[p]),
                spills: vec![Arc::clone(&inline_spill)],
                null_acc: None,
            };
            let batches = execute_merge_partition_at_with_max_groups(
                (p, self.plan.radix_shift()),
                inp,
                &merge_ctx,
                &mut tracked,
                64,
                &|k_opt, _| {
                    BorrowedSortVal::U64(Some(u64::from(
                        u32::try_from(k_opt.expect("non-null") & 0xffff_ffff).expect("u32"),
                    )))
                },
                &|ks| {
                    let vals: Vec<u32> = ks
                        .iter()
                        .map(|k| u32::try_from(k.expect("non-null") & 0xffff_ffff).expect("u32"))
                        .collect();
                    Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
                },
            )
            .expect("inline merge");
            collect_u32_count_sum_batches(&batches, &mut actual_inline);
        }
        assert_eq!(actual_inline, expected_inline);
        drop(inline_spill);
        drop(inline_fin);
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }

    /// Drives typed scatter columns (`TAG_SCATTER_COLS`) through spill and
    /// production merge refill and verifies exact recovery and cleanup.
    ///
    /// # Panics
    ///
    /// Panics if typed scatter spill write, merge refill, or cleanup fails.
    fn assert_typed_scatter_spill_recovery(&self) {
        use arrow::array::{ArrayRef, UInt32Array};
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::vortex_engine::agg_state::AggregateOutputMode;
        use crate::oracle::vortex_engine::german_str::StrStore;
        use crate::oracle::vortex_engine::memory::IngestReservationPool;
        use crate::oracle::vortex_engine::merge::{
            MergeContext, execute_merge_partition_at_with_max_groups,
        };
        use crate::oracle::vortex_engine::partitions::{PartitionInput, ScatterSpec};
        use crate::oracle::vortex_engine::top_k::BorrowedSortVal;
        use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

        let sum_aggs = count_sum_aggs();
        let typed_scatter = ScatterSpec::build(&sum_aggs);
        assert!(!typed_scatter.cols.is_empty());
        let (typed_sealed, expected_typed) = self.write_typed_scatter_spill();

        let merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let mut tracked = TrackedReservation::new("contract_typed_merge", &merge_pool);
        let store = StrStore::single(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let out_schema = count_sum_output_schema();
        let ingest_res = IngestReservationPool::default();
        let typed_ctx = MergeContext {
            aggs: &sum_aggs,
            scatter_spec: &typed_scatter,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            output_schema: &out_schema,
            store: &store,
            hasher: &hasher,
            ingest_res: &ingest_res,
        };
        let typed_batches = execute_merge_partition_at_with_max_groups(
            (0, self.plan.radix_shift()),
            PartitionInput {
                spills: vec![typed_sealed],
                ..Default::default()
            },
            &typed_ctx,
            &mut tracked,
            32,
            &|k_opt, _| BorrowedSortVal::U64(Some(u64::from(k_opt.expect("non-null")))),
            &|ks| {
                let vals: Vec<u32> = ks.iter().map(|k| k.expect("non-null")).collect();
                Ok(vec![Arc::new(UInt32Array::from(vals)) as ArrayRef])
            },
        )
        .expect("typed scatter merge");
        let mut actual_typed = std::collections::HashMap::<u32, (i64, i64)>::new();
        collect_u32_count_sum_batches(&typed_batches, &mut actual_typed);
        assert_eq!(actual_typed, expected_typed);
        drop(tracked);
        assert_eq!(merge_pool.reserved(), 0);
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }

    /// Verifies that cancelling a `CancellationToken` mid-spill aborts ingest,
    /// deletes spill files, and returns pool and scratch bytes to zero.
    ///
    /// # Panics
    ///
    /// Panics if ingest does not spill before cancel, cancellation error is
    /// not propagated, or memory/scratch leaks remain.
    fn assert_cancel_mid_spill_cleanup(&self) {
        use crate::oracle::vortex_engine::agg_state::AggKind;
        use crate::oracle::vortex_engine::german_str::StrArena;
        use crate::oracle::vortex_engine::ingest::WorkerKeyState;
        use crate::oracle::vortex_engine::partitions::ScatterSpec;

        let aggs = [AggKind::CountStar];
        let scatter = ScatterSpec::build(&aggs);
        let arena = StrArena::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut cancel_state = WorkerKeyState::<u32>::new_with_plan_and_depot(
            &aggs,
            &scatter,
            Some(&self.spill_pool),
            Some(Arc::clone(&self.spill_depot)),
            self.plan,
        )
        .expect("cancel worker state")
        .with_disk_manager(Arc::clone(&self.disk_manager))
        .with_cancel(cancel.clone());
        for row in 0..16_000u64 {
            let k = (row % 5_000) as u32;
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            cancel_state.ingest_count_only_row(k, h, &aggs, &[], &arena);
            assert!(self.spill_pool.reserved() <= 64 << 10);
        }
        assert!(
            cancel_state.spilled_bytes() > 0,
            "cancellation test must reach active disk spill before cancel"
        );
        cancel.cancel();
        for row in 16_000..17_000u64 {
            let k = (row % 5_000) as u32;
            let h = u64::from(k).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            cancel_state.ingest_count_only_row(k, h, &aggs, &[], &arena);
        }
        let cancel_err = cancel_state
            .finish(0, &aggs)
            .err()
            .expect("cancelled spill must propagate error");
        assert!(
            matches!(
                cancel_err,
                datafusion::error::DataFusionError::Execution(ref msg) if msg.contains("cancelled")
            ),
            "expected cancellation error, got {cancel_err}"
        );
        self.spill_depot.trim();
        assert_eq!(self.spill_pool.reserved(), 0);
        assert_eq!(self.scratch_ledger.used(), 0);
    }
}

/// Verifies continuous checkout ownership, merge layout fit with stepped OOM
/// floor refusal, and partition batch packing with sub-split routing.
///
/// # Panics
///
/// Panics if checkout reservations, leader region shares, OOM floor refusal,
/// or partition packing deviate from budget bounds.
fn assert_continuous_checkout_and_merge_layout_fit() {
    use crate::oracle::hash_partition::{
        SubSplitFilter, batch_region_bytes, pack_partitions_within_budget,
    };

    // 5. Continuous checkout ownership: checking out a parked buffer admits
    //    its actual backing capacity BEFORE releasing the depot reservation.
    let checkout_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let (checkout_depot, checkout_pool) = RegionDepot::for_pool(checkout_raw);
    checkout_depot.put_vec(Vec::<u64>::with_capacity(2048)); // 16 KiB parked
    assert_eq!(checkout_depot.parked_bytes(), 16 << 10);
    let checked = PooledVec::<u64>::try_take(
        &checkout_depot,
        1024, // asks for 8 KiB, hits 16 KiB covering buffer
        "continuous_checkout",
        &checkout_pool,
    )
    .expect("checkout hits parked buffer");
    assert!(checked.reserved_bytes() >= checked.capacity() * size_of::<u64>());
    drop(checked);
    checkout_depot.trim();
    assert_eq!(checkout_pool.reserved(), 0);

    // 6. Merge layout fit (real page-aligned leader region acquisition) and
    //    stepped OOM refusal.
    let fit_raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let (fit_depot, fit_pool) = RegionDepot::for_pool(fit_raw);
    let leader_grant = Arc::new(
        MergePhaseGrant::acquire(&fit_pool, "leader_fit", 3, 0, Some(100 << 20)).expect("grant"),
    );
    let share = leader_grant.owner_share();
    assert!(
        RegionDepot::region_bytes(share.bytes()).saturating_mul(3) <= leader_grant.reserved_bytes()
    );
    let mut leader_regions = Vec::new();
    for _ in 0..3 {
        let mut reg_res = TrackedReservation::within_grant(Arc::clone(&leader_grant));
        let buf = fit_depot
            .try_take_admitting(share.bytes(), &mut reg_res)
            .expect("leader region fits within grant share");
        assert!(buf.capacity() >= share.bytes());
        leader_regions.push((buf, reg_res));
    }
    drop(leader_regions);
    drop(leader_grant);
    let mut hog = TrackedReservation::new("hog", &fit_pool);
    hog.sync(220 << 20).expect("hog");
    assert!(
        MergePhaseGrant::acquire_with_floor(
            &fit_pool,
            "floor_oom",
            1,
            0,
            Some(128 << 20),
            64 << 20,
        )
        .is_err()
    );
    assert_eq!(fit_pool.reserved(), 220 << 20);
    drop(hog);
    fit_depot.trim();
    assert_eq!(fit_pool.reserved(), 0);

    // Partition batch packing and sub-split routing stay within budget.
    let two = batch_region_bytes(3200, 16, 0);
    let mut packed = Vec::new();
    pack_partitions_within_budget(&[1600, 1600, 1600, 1600], 16, 0, two, &mut packed);
    assert_eq!(packed.len(), 2);
    let root = SubSplitFilter::root_with_limit(11, 64);
    assert!(root.can_refine());
}

/// Realistic-scale contract covering byte-governed memory reclaim, depot
/// pressure trim, layout-aware engine ingest sizing, dense u32 eligibility,
/// and partition budget packing.
#[test]
fn byte_governed_memory_depot_and_engine_ingest_contract() {
    use crate::oracle::hash_partition::{PARTITION_SLICE_BYTES, t1_open_bytes_with_default};
    use crate::oracle::vortex_engine::ingest::l2_max_entries_for_budget;

    assert_governed_depot_pressure_trim_and_dense_u32();
    assert!(l2_max_entries_for_budget(4, 1, 16, 16 << 20) > 16_384);
    assert!(t1_open_bytes_with_default(512 << 10, 30_000, 32) <= PARTITION_SLICE_BYTES);

    let env = SpillContractEnv::new();
    env.assert_spilled_count_star_recovery();
    env.assert_inline_key_spill_recovery();
    env.assert_typed_scatter_spill_recovery();
    env.assert_cancel_mid_spill_cleanup();
    assert_continuous_checkout_and_merge_layout_fit();
}

/// Production `T1` and [`SlabDepot`] parking lands in the governed Oracle
/// root's one depot, including through a [`RegionDepot::for_pool`] handle,
/// and the parked bytes stay charged on the root after every query
/// reservation settles to zero.
///
/// [`SlabDepot`]: crate::oracle::engine::block_store::SlabDepot
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn governed_root_keeps_parked_t1_and_slabs_charged_after_queries_settle() {
    use crate::oracle::engine::block_store::SlabDepot;
    let (root, pool) = crate::resources::GovernedMemoryRoot::view_for_test(64 << 20);
    let depot = root.region_depot();
    let (_, wrapped) = RegionDepot::for_pool(Arc::clone(&pool));
    assert!(Arc::ptr_eq(&RegionDepot::governing(&pool), depot));
    assert!(Arc::ptr_eq(&RegionDepot::governing(&wrapped), depot));
    let t1 = crate::resources::memory::PooledInitializedU64::try_take(
        RegionDepot::governing(&pool),
        64 << 10,
        "t1",
        &pool,
    )
    .expect("t1 lease");
    let t1_bytes = t1.buf.capacity() * 8;
    drop(t1);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(depot.parked_bytes(), t1_bytes);
    assert_eq!(
        root.reserved(),
        t1_bytes,
        "parked T1 stays charged on the root"
    );
    let slabs = SlabDepot::new(&pool);
    let (scratch, res) = slabs
        .checkout_scratch(128 << 10, "scratch", &pool)
        .expect("scratch");
    let scratch_bytes = scratch.capacity() * 8;
    slabs.checkin(scratch, res);
    drop(slabs);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(depot.parked_bytes(), t1_bytes + scratch_bytes);
    assert_eq!(root.reserved(), depot.parked_bytes());
    assert_eq!(depot.trim(), t1_bytes + scratch_bytes);
    assert_eq!(root.reserved(), 0);
}
