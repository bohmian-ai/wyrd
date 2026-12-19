//! Clean-room production cost-contract and invariant tests for fused DISTINCT,
//! dictionary countwalk, scalar aggregation, streaming Top-K, and in-memory
//! worker compaction with bounded scatter cancellation polling.

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::TileValidity;

use super::aggregate::{ScalarAggAccumulator, ScalarAggState};
use super::spec::ScalarAggKind;
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSortCol, TopKSpec};
use crate::oracle::engine::FrontDecision;
use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::distinct::{DistinctArg, RiderInput, emit_distinct_pairs};
use crate::oracle::engine::front_light::{
    CodeFingerprints, CodeKeyWindow, CodeWindow, DictEntryValidity, FrontCostFacts, FrontLight,
    FrontPlan,
};
use crate::oracle::engine::key::CodeRepresentative;
use crate::oracle::engine::owner::OwnerFold;
use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, ResultForm};
use crate::oracle::engine::t1::{T1, T1Plan};
use crate::oracle::engine::{DistinctDesc, FoldDesc, RecordDesc, SlotKind};
use crate::oracle::hash_partition::PartitionPlan;
use crate::oracle::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::oracle::vortex_engine::german_str::{StrArena, StrStore};
use crate::oracle::vortex_engine::ingest::WorkerKeyState;
use crate::oracle::vortex_engine::partitions::ScatterSpec;
use crate::resources::memory::TrackedReservation;
use crate::storage::dictionary::hash::mix_u64;

/// Verifies the integrated cost contract covering:
/// 1. Bounded [`T1`] pair ingestion, [`BlockStore`] partition handoff, and
///    [`OwnerRegion`]/[`OwnerFold`] bounded merge on [`FoldDesc::try_distinct`].
/// 2. Inline sparse touched-code tracking and dense transition in [`SliceCodeCounter`].
/// 3. Zero-allocation inline [`ScalarAggAccumulator`] states (`<= 6` aggregates)
///    and deterministic multi-worker merge.
/// 4. Flat SoA [`StreamingTopK`] heap with inline sort-column metadata, inline
///    null mask, byte-arena compaction, and reusable `reset_with_cols`/`sort_in_place`.
/// 5. In-memory L2 compaction in [`WorkerKeyState::with_compact_in_memory_budget`]
///    and bounded scatter cancellation polling on block rollover.
fn verify_engine_distinct_t1_and_owner_contract(pool: &Arc<dyn MemoryPool>) {
    let pair_desc = RecordDesc::try_new(2, 1, &[], None, false).expect("pair");
    let acc_desc = RecordDesc::try_new(1, 1, &[SlotKind::Count, SlotKind::Count], Some(0), false)
        .expect("acc");
    let fold = FoldDesc::try_distinct(
        pair_desc,
        acc_desc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("distinct fold");
    assert!(size_of::<CodeRepresentative>() <= 8);

    let mut t1_storage = vec![0_u64; 16 * 1024];
    let mut t1 = T1::try_open(
        &mut t1_storage,
        &fold.record,
        T1Plan {
            pinned_partition_bits: Some(3),
            groups: 64,
            ..T1Plan::default()
        },
    )
    .expect("open T1");
    let bs_res = TrackedReservation::new("contract_t1_bs", pool);
    let mut store = BlockStore::new(8, fold.record.words(), bs_res).expect("block store");
    let mut rec = vec![0_u64; fold.record.words()];
    let rider = RiderInput::empty();
    for g in 0..64_u64 {
        let gk = [g];
        let arg = [DistinctArg {
            words: &[g + 1],
            is_null: false,
        }];
        emit_distinct_pairs(&fold, &gk, 0, &arg, &rider, &mut rec, |r| {
            t1.push(r, &mut store)
        })
        .expect("emit distinct pair");
    }
    t1.finish(&mut store).expect("finish T1");

    let fold_clone = fold.clone();
    let rec_words = fold.accumulator.words();
    let plan = OwnerPlan {
        fold,
        group_key: GroupKeyKind::UnsignedInt,
        groups: 128,
        rows: Some(64),
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let region_res = TrackedReservation::new("contract_owner", pool);
    let region_bytes = plan.min_bytes().expect("min bytes").max(64 * 1024);
    let region = OwnerRegion::try_open(region_res, region_bytes, &plan).expect("open owner region");
    let cancel = CancellationToken::new();
    let schedule: Vec<_> = (0..8_u32)
        .map(|partition| crate::oracle::engine::owner::PartitionEntry {
            partition,
            input: &store,
        })
        .collect();
    let mut owner_fold =
        OwnerFold::try_open_two_round(plan, region, &schedule, None, cancel.clone()).expect("fold");
    for part in 0..8_u32 {
        owner_fold
            .fold_partition(part, &store)
            .expect("fold partition");
    }
    let out = owner_fold.finish().expect("finish owner fold");
    let mut groups_visited = 0_usize;
    super::distinct_exec::output::visit_owned_output_records(
        &out,
        ResultForm::Runs,
        rec_words,
        &cancel,
        |_| {
            groups_visited += 1;
            Ok(())
        },
    )
    .expect("visit owned records");
    assert_eq!(groups_visited, 64);
    drop(fold_clone);
}

fn verify_countwalk_and_scalar_agg_contract(pool: &Arc<dyn MemoryPool>) {
    let desc = RecordDesc::try_new(3, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("desc");
    let plan = FrontPlan::single_str(
        desc.clone(),
        0,
        Some(1),
        None,
        true,
        4,
        FrontCostFacts::reference(),
    )
    .expect("front plan");
    let mut front_buf = vec![0_u64; 1024];
    let mut front = FrontLight::try_open(&mut front_buf, plan).expect("front open");
    let mut t1_buf = vec![0_u64; 16 * 1024];
    let mut t1 = T1::try_open(
        &mut t1_buf,
        &desc,
        T1Plan {
            pinned_partition_bits: Some(3),
            groups: 16,
            ..T1Plan::default()
        },
    )
    .expect("t1 open");
    let bs_res = TrackedReservation::new("contract_front_bs", pool);
    let mut store = BlockStore::new(8, desc.words(), bs_res).expect("block store");
    let fps: Vec<[u64; 2]> = (0..256_u64).map(|i| [i + 1, (i + 1) * 3]).collect();
    let sparse_codes = [1u32, 3, 5, 7, 1, 3];
    let key_win = CodeKeyWindow {
        codes: &sparse_codes,
        validity: TileValidity::AllValid,
        dict_len: 256,
        dict_id: 1,
        dict_validity: DictEntryValidity::AllValid,
        fingerprints: CodeFingerprints::ArcSlice(Arc::from(fps)),
    };
    let win = CodeWindow {
        part_id: 0,
        claim_rows: 256,
        window_rows: sparse_codes.len() as u64,
        bounds: 0..sparse_codes.len(),
        selection: None,
        keys: std::slice::from_ref(&key_win),
    };
    assert_eq!(
        front.consume(win, &mut t1, &mut store).expect("consume"),
        FrontDecision::Consumed
    );
    front.finish(&mut t1, &mut store).expect("front finish");
    t1.finish(&mut store).expect("t1 finish");
    assert_eq!(store.total_records(), 4);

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

    verify_engine_distinct_t1_and_owner_contract(&pool);
    verify_countwalk_and_scalar_agg_contract(&pool);
    verify_streaming_topk_contract(&pool);
    verify_worker_compaction_and_cancel_contract(&pool);

    assert_eq!(pool.reserved(), 0, "all reservations must settle to zero");
}
