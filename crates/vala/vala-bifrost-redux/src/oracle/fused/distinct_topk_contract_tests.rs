//! Clean-room production cost-contract and invariant tests for fused DISTINCT,
//! dictionary countwalk, scalar aggregation, streaming Top-K, and in-memory
//! worker compaction with bounded scatter cancellation polling.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

use super::aggregate::{ScalarAggAccumulator, ScalarAggState};
use super::dictionary::front_light::SliceCodeCounter;
use super::distinct::grouped_stream::DistinctPair;
use super::distinct::owner_fold::{BoundedPairInsert, DistinctDedupScratch};
use super::merge::table::MergeTable;
use super::merge::{BYTE_HASHER_SEED, ByteArena, Int64GroupKey, MergeGroupKey, RiderKind, mix_u64};
use super::spec::ScalarAggKind;
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSortCol, TopKSpec};
use crate::oracle::hash_partition::PartitionPlan;
use crate::oracle::memory::TrackedReservation;
use crate::oracle::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::oracle::vortex_engine::german_str::{StrArena, StrStore};
use crate::oracle::vortex_engine::ingest::WorkerKeyState;
use crate::oracle::vortex_engine::partitions::ScatterSpec;

/// Verifies the integrated cost contract covering:
/// 1. Actual-width sizing and compact-index promotion in [`DistinctDedupScratch`]
///    and [`MergeTable`] (zero growth within admitted bounds and zero-allocation
///    flat accessors).
/// 2. Inline sparse touched-code tracking and dense transition in [`SliceCodeCounter`].
/// 3. Zero-allocation inline [`ScalarAggAccumulator`] states (`<= 6` aggregates)
///    and deterministic multi-worker merge.
/// 4. Flat SoA [`StreamingTopK`] heap with inline sort-column metadata, inline
///    null mask, byte-arena compaction, and reusable `reset_with_cols`/`sort_in_place`.
/// 5. In-memory L2 compaction in [`WorkerKeyState::with_compact_in_memory_budget`]
///    and bounded scatter cancellation polling on block rollover.
fn verify_dedup_scratch_and_merge_table_contract(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) {
    for cap in [0usize, 1, 16, 64, 100, 112, 113, 256, 1024] {
        let est = DistinctDedupScratch::<Int64GroupKey, i64>::estimate_capacity_bytes(cap);
        let actual =
            DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(cap).allocated_bytes();
        assert_eq!(est, actual, "estimate must match actual for cap={cap}");
    }
    let fit_entries = DistinctDedupScratch::<Int64GroupKey, i64>::max_entries_for_bytes(4_224);
    assert!(
        fit_entries >= 100,
        "compact index must fit >=100 pairs in 4224 bytes"
    );
    let mut tracked = TrackedReservation::new("contract_dedup", pool);
    let mut dedup = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(fit_entries);
    tracked
        .sync_exact(dedup.allocated_bytes())
        .expect("reserve dedup");
    for i in 0..fit_entries {
        let i_i64 = i64::try_from(i).expect("index fits i64");
        let key = Int64GroupKey(Some(i_i64 % 16));
        let val = i_i64;
        let gh = key.hash_key(arena, hasher);
        let pair = DistinctPair {
            key,
            val,
            pair_hash: mix_u64(gh ^ mix_u64(val.cast_unsigned())),
        };
        let outcome = dedup
            .try_insert_pair_bounded(pair, fit_entries, arena, &mut tracked, 0)
            .expect("insert within bound");
        assert_eq!(outcome, BoundedPairInsert::Inserted);
    }
    assert!(
        dedup.allocated_bytes() <= 4_224,
        "bounded dedup must remain within budget"
    );
    let overflow_pair = DistinctPair {
        key: Int64GroupKey(Some(999)),
        val: 999,
        pair_hash: mix_u64(999),
    };
    assert_eq!(
        dedup
            .try_insert_pair_bounded(overflow_pair, fit_entries, arena, &mut tracked, 0)
            .expect("bounded overflow"),
        BoundedPairInsert::Overflow
    );
    assert!(
        dedup
            .try_insert_pair(overflow_pair, arena, &mut tracked, 0)
            .expect("promote to flat table")
    );
    assert_eq!(dedup.seen.len(), fit_entries + 1);
    drop(dedup);
    drop(tracked);

    let rider_kinds = [RiderKind::CountStar];
    let max_groups = MergeTable::<Int64GroupKey>::max_groups_for_bytes(8_192, 1, 1, false);
    assert!(max_groups >= 100);
    let mut m_tracked = TrackedReservation::new("contract_merge", pool);
    let mut table = MergeTable::<Int64GroupKey>::with_capacity(max_groups, &rider_kinds, 1, false);
    m_tracked
        .sync_exact(table.allocated_bytes())
        .expect("reserve merge table");
    assert!(table.allocated_bytes() <= 8_192);
    let table_ctx = crate::oracle::fused::merge::PartitionMergeContext::for_table_test(
        &rider_kinds,
        arena,
        hasher,
        pool,
    );
    for g in 0..64i64 {
        let key = Int64GroupKey(Some(g));
        let gh = key.hash_key(arena, hasher);
        let (slot, inserted) = table
            .try_probe_or_insert(key, gh, &table_ctx, &mut m_tracked, 0)
            .expect("insert group");
        assert!(inserted);
        table.add_distinct_count(slot, 0, g.cast_unsigned() + 1);
    }
    assert_eq!(table.keys().len(), 64);
    assert_eq!(table.distinct_count(0, 0), 1);
    assert_eq!(table.riders_for(0).len(), 1);
}

fn verify_countwalk_and_scalar_agg_contract() {
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(256);
    let sparse_codes = [1u32, 3, 5, 7, 1, 3];
    counter
        .consume_tile(PrimitiveTile {
            values: &sparse_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume sparse tile");
    assert!(!counter.is_dense());
    assert_eq!(counter.allocated_bytes(), 256 * size_of::<u32>());
    assert_eq!(counter.touched().len(), 4);
    counter.clear_touched();
    assert!(counter.counts().iter().all(|&c| c == 0));

    let scalar_aggs = [
        ScalarAggKind::CountStar,
        ScalarAggKind::Sum {
            col_idx: 0,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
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
    let mut acc_a = ScalarAggAccumulator::new(&scalar_aggs);
    let mut acc_b = ScalarAggAccumulator::new(&scalar_aggs);
    assert_eq!(acc_a.allocated_bytes(), 0);
    acc_a.states_mut()[0].merge_from(&ScalarAggState::Count(5));
    acc_b.states_mut()[0].merge_from(&ScalarAggState::Count(7));
    acc_a.merge_from(&acc_b);
    assert!(matches!(acc_a.states()[0], ScalarAggState::Count(12)));
}

fn verify_streaming_topk_contract(pool: &Arc<dyn MemoryPool>) {
    let store = StrStore::new(&[], &[]);
    let mut topk_res = TrackedReservation::new("contract_topk", pool);
    let sort_cols = [TopKSortCol {
        output_col: 0,
        descending: false,
        nulls_first: true,
    }];
    let mut topk =
        StreamingTopK::<Option<i64>>::try_new_with_cols(16, &sort_cols, 1, &[], &mut topk_res, 0)
            .expect("create topk");
    for v in [Some(30), None, Some(10), Some(20)] {
        topk.push_candidate(
            v,
            &[],
            |_| BorrowedSortVal::I64(v),
            &store,
            &mut topk_res,
            0,
        )
        .expect("push candidate");
    }
    let sorted = topk.sort_in_place(None).expect("sort in place");
    assert_eq!(sorted, &[None, Some(10), Some(20), Some(30)]);
    topk.reset_with_cols(2, &sort_cols, &mut topk_res, 0)
        .expect("reset topk");
    for v in [Some(50), Some(5), Some(15), Some(1)] {
        topk.push_candidate(
            v,
            &[],
            |_| BorrowedSortVal::I64(v),
            &store,
            &mut topk_res,
            0,
        )
        .expect("push reused");
    }
    assert_eq!(
        topk.sort_in_place(None).expect("sort reused"),
        &[Some(1), Some(5)]
    );
    drop(topk);

    let str_spec = TopKSpec {
        limit: 4,
        sort_cols: vec![TopKSortCol {
            output_col: 0,
            descending: false,
            nulls_first: false,
        }],
    };
    let mut str_topk =
        StreamingTopK::<usize>::try_new(&str_spec, 1, &[AggKind::CountStar], &mut topk_res, 0)
            .expect("create string topk");
    for i in (0..500usize).rev() {
        let s = format!("key_{i:04}_{}", "x".repeat(48));
        str_topk
            .push_candidate(
                i,
                &[AccSlot { lo: 1, hi: 0 }],
                |_| BorrowedSortVal::Slice(Some(s.as_bytes())),
                &store,
                &mut topk_res,
                0,
            )
            .expect("push string candidate");
    }
    assert!(
        str_topk.allocated_bytes() < 16_384,
        "compacted byte arena must stay bounded, got {}",
        str_topk.allocated_bytes()
    );
    let (str_keys, _) = str_topk
        .finish_cancellable(&mut topk_res, 0, None)
        .expect("finish string topk");
    assert_eq!(str_keys, vec![0, 1, 2, 3]);
}

fn verify_worker_compaction_and_cancel_contract(pool: &Arc<dyn MemoryPool>) {
    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let mut worker = WorkerKeyState::<u64>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("create worker")
    .with_l2_max_entries(64)
    .with_compact_in_memory_budget(65_536);
    worker.reserve_l2(64);
    let str_arena = StrArena::default();
    for i in 0..4096u64 {
        let k = i % 2048;
        worker.ingest_count_only_row(k, mix_u64(k), &aggs, &[], &str_arena);
    }
    let finished = worker.finish(0, &aggs).expect("finish compacted worker");
    assert!(
        finished.scattered.iter().all(Vec::is_empty),
        "in-memory compaction must keep scattered chunks empty when unique groups fit budget"
    );
    let total_rows: u64 = finished
        .flushed
        .iter()
        .flatten()
        .flat_map(|fp| fp.accs.iter())
        .map(|acc| acc.lo)
        .sum();
    assert_eq!(total_rows, 4096);
    drop(finished);

    let cancel = CancellationToken::new();
    let mut cancel_worker = WorkerKeyState::<u64>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("create cancel worker")
    .with_l2_max_entries(16)
    .with_cancel(cancel.clone());
    cancel_worker.reserve_l2(16);
    for i in 0..512u64 {
        if i == 128 {
            cancel.cancel();
        }
        cancel_worker.ingest_count_only_row(i, mix_u64(i), &aggs, &[], &str_arena);
    }
    assert!(
        cancel_worker.finish(0, &aggs).is_err(),
        "cancelled scatter worker must return cancellation error"
    );
}

#[test]
fn distinct_countwalk_topk_and_scalar_agg_contract() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    verify_dedup_scratch_and_merge_table_contract(&pool, &arena, &hasher);
    verify_countwalk_and_scalar_agg_contract();
    verify_streaming_topk_contract(&pool);
    verify_worker_compaction_and_cancel_contract(&pool);

    assert_eq!(pool.reserved(), 0, "all reservations must settle to zero");
}
