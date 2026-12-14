use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::array::{Array, BinaryViewArray, StringViewArray};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;
use vortex::array::IntoArray as _;
use vortex::array::arrays::VarBinViewArray;

use crate::oracle::fused::distinct::dict_merge::{CompositeCountTopKHeap, CompositeCountWinner};
use crate::oracle::fused::distinct::output::{
    emit_dict_merged_batch, estimate_dict_merged_batch_bytes,
};
use crate::oracle::fused::distinct::registry::{CompositeIdentity, CompositePart};
use crate::oracle::fused::distinct::{
    AggregateOutputMode, BYTE_HASHER_SEED, BorrowedCompositePart, ByteArena, CompositeInternState,
    DataType, DedupContext, DictCodeRef, DictComparisonScratch, DictDedupScratch, DictDistinctPair,
    DictMergedGroup, DictRegistry, DictWorkerGroupTable, DistinctColSpec, DistinctOwnerFilter,
    DistinctTopKOrderBy, DistinctTopKSpec, DistinctValKind, FusedDistinctSpec, IngestBudget,
    PairScratch, PartitionPlan, TrackedReservation, combine_pair_hash, dedup_dict_partition_counts,
    dict_merged_groups_bytes, flat_tag_table_next_growth_peak, test_owner_share,
    vec_growth_bytes_for,
};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::vortex_engine::agg_state::AggKind;
use crate::oracle::vortex_engine::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
    fp128_opt_lo,
};
use crate::oracle::vortex_engine::ingest::WorkerKeyState;
use crate::oracle::vortex_engine::key_layout::{CompactFixed64StrKey, GroupKey};
use crate::oracle::vortex_engine::merge::MergeTable;
use crate::oracle::vortex_engine::partitions::ScatterSpec;
use crate::oracle::vortex_scan::{
    CachedFrontCodedFingerprintsEntry, FrontCodedResolveScratch, fp128_bytes,
    reset_front_coded_resolve_metrics, snapshot_front_coded_resolve_metrics,
};
use crate::storage::CachedDecodedVarBinView;
use crate::storage::file_cache::DictFingerprintTable;

/// Builds a front-coded dictionary test entry where restart-block base entries
/// (`idx % FRONT_CODE_BLOCK_SIZE == 0`) store raw bytes and subsequent entries
/// store varint-prefixed suffixes, with explicit fingerprints and optional `pool`.
fn make_front_coded_entry(
    raw_entries: &[&[u8]],
    fingerprints: Vec<[u64; 2]>,
    pool: Option<Arc<dyn MemoryPool>>,
) -> Arc<CachedFrontCodedFingerprintsEntry> {
    let raw_arr = VarBinViewArray::from_iter_bin(raw_entries.iter().copied()).into_array();
    let table = DictFingerprintTable {
        fingerprints: fingerprints.into_boxed_slice(),
        validity: None,
    };
    let entry = CachedFrontCodedFingerprintsEntry::new_for_test(table, raw_arr);
    Arc::new(match pool {
        Some(p) => entry.with_pool_for_test(p),
        None => entry,
    })
}

/// Verifies corrupt front-coded restart blocks surface `DataFusionError::External`
/// with zero retained memory.
///
/// # Panics
///
/// Panics if dictionary registration fails, the corrupt lookup does not return
/// `DataFusionError::External`, or the test memory pool retains bytes on drop.
fn assert_front_coded_corrupt_block_returns_external() {
    let corrupt_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let corrupt_entry = make_front_coded_entry(
        &[b"\x00abc", b"\x7fcorrupt-prefix-len"],
        vec![[0xBBBB, 1], [0xBBBB, 2]],
        Some(Arc::clone(&corrupt_pool)),
    );
    let mut creg = DictRegistry::for_worker(0);
    let mut cres = FusedReservation::new("p1_01_corrupt", &corrupt_pool);
    let mut cbudget = IngestBudget::new(&mut cres, 0);
    let cd = creg
        .register_front_coded(&corrupt_entry, &mut cbudget)
        .expect("reg corrupt");
    let mut cmp_scratch = DictComparisonScratch::new();
    let corrupt_res = creg.try_eq_ref(
        DictCodeRef::new(cd, 0),
        DictCodeRef::new(cd, 1),
        &mut cmp_scratch,
    );
    assert!(
        matches!(corrupt_res, Err(DataFusionError::External(_))),
        "corrupt restart block must surface DataFusionError::External, got {corrupt_res:?}"
    );
    drop(cmp_scratch);
    drop(cres);
    drop(creg);
    assert_eq!(corrupt_pool.reserved(), 0);
}

/// Verifies owner-fold cross-dictionary equality refuses under a zero-byte
/// front-coded pool and leaves both pools at zero reserved bytes.
///
/// # Panics
///
/// Panics if the owner-fold does not return `ResourcesExhausted` or either pool
/// retains reserved bytes after cleanup.
fn assert_front_coded_owner_fold_oom_refusal(
    owner_pool: &Arc<dyn MemoryPool>,
    zero_pool: &Arc<dyn MemoryPool>,
    reg: &DictRegistry,
    k0: DictCodeRef,
    k1: DictCodeRef,
) {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let arena = ByteArena::new();
    let ph = combine_pair_hash(0x1234_5678_u64, 42);
    let chunks = vec![vec![
        DictDistinctPair::new(k0, 1_i64, ph),
        DictDistinctPair::new(k1, 1_i64, ph),
    ]];
    let mut scratch = PairScratch::<DictDedupScratch<i64>>::new(16, 64 * 1024);
    let share = test_owner_share(owner_pool, 1);
    let ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: owner_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: PartitionPlan::with_bits(5),
        owner_share: share,
        phase_grant: None,
        workers_probe: None,
    };
    let fold_res = dedup_dict_partition_counts(
        &chunks,
        DistinctOwnerFilter::root(5),
        &mut scratch,
        reg,
        &ctx,
        |_, _, _| Ok(()),
    );
    assert!(matches!(
        fold_res,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(scratch);
    assert_eq!(owner_pool.reserved(), 0);
    assert_eq!(zero_pool.reserved(), 0);
}

/// Verifies equal-count Top-K tie-breaking refuses under a zero-byte
/// front-coded pool and leaves both pools at zero reserved bytes.
///
/// # Panics
///
/// Panics if heap construction or first offer fails, the tie-break does not
/// return `ResourcesExhausted`, or either pool retains reserved bytes.
fn assert_front_coded_topk_tie_break_oom_refusal(
    owner_pool: &Arc<dyn MemoryPool>,
    zero_pool: &Arc<dyn MemoryPool>,
    reg: &DictRegistry,
    k0: DictCodeRef,
    k1: DictCodeRef,
) {
    let spec = DistinctTopKSpec {
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
        limit: 1,
        offset: 0,
    };
    let mut heap_res = TrackedReservation::new("p1_01_topk", owner_pool);
    let mut heap = CompositeCountTopKHeap::try_new(spec, reg, &mut heap_res).expect("heap");
    heap.try_offer(CompositeCountWinner { key: k0, count: 5 }, &mut heap_res)
        .expect("first winner");
    let tie_res = heap.try_offer(CompositeCountWinner { key: k1, count: 5 }, &mut heap_res);
    assert!(matches!(
        tie_res,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(heap);
    drop(heap_res);
    assert_eq!(owner_pool.reserved(), 0);
    assert_eq!(zero_pool.reserved(), 0);
}

/// P1-01: Front-coded OOM refusal in owner-fold equality and equal-count Top-K
/// ordering, plus corrupt restart-block propagation with zero retained pool.
#[test]
fn front_coded_owner_fold_topk_refusal_and_corrupt_block() {
    let owner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let zero_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(0));

    let entry_a = make_front_coded_entry(
        &[b"\x00shared-front-coded-value"],
        vec![[0xAAAA, 1]],
        Some(Arc::clone(&zero_pool)),
    );
    let entry_b = make_front_coded_entry(
        &[b"\x00shared-front-coded-value"],
        vec![[0xAAAA, 2]],
        Some(Arc::clone(&zero_pool)),
    );

    let mut reg = DictRegistry::for_worker(0);
    let mut init_res = FusedReservation::new("p1_01_init", &owner_pool);
    let mut budget = IngestBudget::new(&mut init_res, 0);
    let d0 = reg
        .register_front_coded(&entry_a, &mut budget)
        .expect("reg d0");
    let d1 = reg
        .register_front_coded(&entry_b, &mut budget)
        .expect("reg d1");
    drop(init_res);

    let k0 = DictCodeRef::new(d0, 0);
    let k1 = DictCodeRef::new(d1, 0);
    assert_front_coded_owner_fold_oom_refusal(&owner_pool, &zero_pool, &reg, k0, k1);
    assert_front_coded_topk_tie_break_oom_refusal(&owner_pool, &zero_pool, &reg, k0, k1);
    assert_front_coded_corrupt_block_returns_external();
}

/// Runs one composite-interning funding case with the requested byte
/// `shortfall` below exact growth admission.
///
/// # Errors
///
/// Returns `DataFusionError::ResourcesExhausted` when `shortfall > 0` or if
/// registry/group memory admission fails.
///
/// # Panics
///
/// Panics if accounting, group length, repeat-intern deduplication, or pool
/// cleanup assertions fail.
fn run_composite_intern_funding_case(shortfall: usize) -> Result<(), DataFusionError> {
    let mut reg = DictRegistry::for_worker(0);
    let init_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let mut init_res = FusedReservation::new("p1_02_setup", &init_pool);
    let mut init_budget = IngestBudget::new(&mut init_res, 0);
    let comp_id = reg.register_composite(&mut init_budget)?;
    drop(init_res);

    let mut groups = DictWorkerGroupTable::new(&[]);
    let expected_growth = reg
        .composite_growth_bytes_for_one(comp_id)
        .saturating_add(flat_tag_table_next_growth_peak(&groups.table))
        .saturating_add(vec_growth_bytes_for(&groups.keys, 1))
        .saturating_add(vec_growth_bytes_for(&groups.hashes, 1));
    let limit = expected_growth.saturating_sub(shortfall);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let mut res = FusedReservation::new("p1_02_case", &pool);
    let mut budget = IngestBudget::new(&mut res, 0);
    let before = budget.accounted;
    let mut owned_id = None;
    let mut cmp_scratch = DictComparisonScratch::new();
    let parts = [
        BorrowedCompositePart::Resolved(CompositePart::Signed(7)),
        BorrowedCompositePart::Resolved(CompositePart::Unsigned(99)),
    ];
    let mut state = CompositeInternState {
        registry: &mut reg,
        composite_dict_id: comp_id,
        owned_bytes_dict_id: &mut owned_id,
        scratch: &mut cmp_scratch,
    };
    let first = groups.try_intern_composite(parts, 0xCAFE, &mut state, &mut budget);
    if shortfall > 0 {
        assert!(matches!(first, Err(DataFusionError::ResourcesExhausted(_))));
        assert_eq!(groups.len(), 0);
        drop(res);
        assert_eq!(pool.reserved(), 0);
        return Err(first.unwrap_err());
    }
    let (first_key, first_slot) = first?;
    assert_eq!(budget.accounted - before, expected_growth);
    assert_eq!(groups.len(), 1);
    let after_first = budget.accounted;

    let (second_key, second_slot) =
        groups.try_intern_composite(parts, 0xCAFE, &mut state, &mut budget)?;
    assert_eq!(second_key, first_key);
    assert_eq!(second_slot, first_slot);
    assert_eq!(budget.accounted, after_first);
    drop(res);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// P1-02: Composite identity growth is admitted once in `try_intern_composite`;
/// exact funding succeeds, repeat interning adds zero charge, and 1 byte short
/// fails with `ResourcesExhausted` before mutating groups or registry.
#[test]
fn composite_intern_exact_funding_and_one_byte_short() {
    run_composite_intern_funding_case(0).expect("exact funding must succeed");
    assert!(matches!(
        run_composite_intern_funding_case(1),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
}

/// P1-03: Final Top-K materialization pre-admits `retained + output` peak,
/// refuses 1 byte short without materializing winner vectors, cancels cleanly,
/// and emits exact-capacity output batches for empty/1B/16B/4096B strings.
fn build_composite_test_winners() -> (DictRegistry, Vec<CompositeCountWinner>) {
    let setup_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let mut reg = DictRegistry::for_worker(0);
    let mut setup_res = FusedReservation::new("p1_03_setup", &setup_pool);
    let mut setup_budget = IngestBudget::new(&mut setup_res, 0);
    let comp_id = reg.register_composite(&mut setup_budget).expect("comp");
    let owned_id = reg
        .register_owned_bytes_dict(&mut setup_budget)
        .expect("owned");

    let long_4k = "x".repeat(4_096);
    let payloads: [&str; 10] = [
        "",
        "a",
        "0123456789abcdef",
        &long_4k,
        "b",
        "fedcba9876543210",
        &long_4k,
        "",
        "z",
        "short-string-16!",
    ];
    let mut winners = Vec::with_capacity(10);
    for (i, payload) in payloads.iter().enumerate() {
        let code_ref = reg
            .try_register_owned_bytes(owned_id, payload.as_bytes(), &mut setup_budget)
            .expect("register bytes");
        let growth = reg.composite_growth_bytes_for_one(comp_id);
        setup_budget.pre_admit(growth).expect("admit comp");
        let key = reg
            .try_push_composite(
                comp_id,
                CompositeIdentity {
                    parts: [
                        CompositePart::Signed(i64::try_from(i).expect("i")),
                        CompositePart::Bytes(code_ref),
                    ],
                    hash: (i as u64).wrapping_add(1),
                },
            )
            .expect("push comp");
        winners.push(CompositeCountWinner {
            key,
            count: u64::try_from(100 - i).expect("count"),
        });
    }
    drop(setup_res);
    (reg, winners)
}

fn assert_topk_final_groups_underfunded_and_cancelled(
    reg: &DictRegistry,
    winners: &[CompositeCountWinner],
    spec: DistinctTopKSpec,
    exact_peak: usize,
) {
    let short_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_peak - 1));
    let mut short_res = TrackedReservation::new("p1_03_short", &short_pool);
    let short_counter = Arc::new(AtomicUsize::new(0));
    let mut heap = CompositeCountTopKHeap::try_new(spec, reg, &mut short_res)
        .expect("heap")
        .with_materialization_counter(Arc::clone(&short_counter));
    for &w in winners {
        heap.try_offer(w, &mut short_res).expect("offer");
    }
    let short_err = heap.try_into_final_groups(&mut short_res, None);
    assert!(matches!(
        short_err,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(short_counter.load(Ordering::Relaxed), 0);
    drop(short_res);
    assert_eq!(short_pool.reserved(), 0);

    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_peak));
    let mut cancel_res = TrackedReservation::new("p1_03_cancel", &cancel_pool);
    let cancel_counter = Arc::new(AtomicUsize::new(0));
    let mut heap = CompositeCountTopKHeap::try_new(spec, reg, &mut cancel_res)
        .expect("heap")
        .with_materialization_counter(Arc::clone(&cancel_counter));
    for &w in winners {
        heap.try_offer(w, &mut cancel_res).expect("offer");
    }
    let token = CancellationToken::new();
    token.cancel();
    let cancel_err = heap.try_into_final_groups(&mut cancel_res, Some(&token));
    assert!(matches!(cancel_err, Err(DataFusionError::Execution(_))));
    assert_eq!(cancel_counter.load(Ordering::Relaxed), 0);
    drop(cancel_res);
    assert_eq!(cancel_pool.reserved(), 0);
}

#[test]
fn compact_topk_final_groups_exact_funding_refusal_and_cancel() {
    let (reg, winners) = build_composite_test_winners();
    let spec = DistinctTopKSpec {
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
        limit: 10,
        offset: 0,
    };
    let retained = 10 * size_of::<CompositeCountWinner>();
    let output = 10 * (size_of::<DictMergedGroup>() + size_of::<u64>());
    let exact_peak = retained + output;

    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_peak));
    let mut exact_res = TrackedReservation::new("p1_03_exact", &exact_pool);
    let funded_counter = Arc::new(AtomicUsize::new(0));
    let mut heap = CompositeCountTopKHeap::try_new(spec, &reg, &mut exact_res)
        .expect("heap")
        .with_materialization_counter(Arc::clone(&funded_counter));
    for &w in &winners {
        heap.try_offer(w, &mut exact_res).expect("offer");
    }
    let groups = heap
        .try_into_final_groups(&mut exact_res, None)
        .expect("exact funding succeeds");
    assert_eq!(groups.len(), 10);
    assert_eq!(funded_counter.load(Ordering::Relaxed), 10);
    assert_eq!(
        exact_res.reserved_bytes(),
        dict_merged_groups_bytes(&groups)
    );

    for dt in [
        DataType::Utf8,
        DataType::LargeUtf8,
        DataType::Utf8View,
        DataType::BinaryView,
    ] {
        let out_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let out_spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Int32), (1, dt)],
            distincts: vec![DistinctColSpec {
                col_idx: 2,
                val_kind: DistinctValKind::I64,
                data_type: DataType::Int64,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        let (batch, batch_res) = emit_dict_merged_batch(
            &out_spec,
            AggregateOutputMode::Single,
            &reg,
            &groups,
            &out_pool,
            None,
            None,
        )
        .expect("emit batch");
        assert_eq!(batch.num_rows(), 10);
        drop(batch_res);
        assert_eq!(out_pool.reserved(), 0);
    }
    drop(groups);
    drop(exact_res);
    assert_eq!(exact_pool.reserved(), 0);

    assert_topk_final_groups_underfunded_and_cancelled(&reg, &winners, spec, exact_peak);
}

/// Verifies emitted view-array rows match `payloads` for `Utf8View` or
/// `BinaryView`.
///
/// # Panics
///
/// Panics if `dt` is not `Utf8View`/`BinaryView`, the downcast fails, or any
/// row's bytes differ from `payloads`.
fn assert_view_column_payloads(dt: &DataType, col: &dyn Array, payloads: &[Vec<u8>]) {
    match dt {
        DataType::Utf8View => {
            let col = col
                .as_any()
                .downcast_ref::<StringViewArray>()
                .expect("utf8view");
            for (i, expected) in payloads.iter().enumerate() {
                assert_eq!(col.value(i).as_bytes(), expected.as_slice());
            }
        }
        DataType::BinaryView => {
            let col = col
                .as_any()
                .downcast_ref::<BinaryViewArray>()
                .expect("binaryview");
            for (i, expected) in payloads.iter().enumerate() {
                assert_eq!(col.value(i), expected.as_slice());
            }
        }
        _ => unreachable!(),
    }
}

/// Verifies exact-budget emission and one-byte-short refusal for a single
/// Arrow view data type (`Utf8View` or `BinaryView`).
///
/// # Panics
///
/// Panics if size estimation or exact-budget emission fails, one-byte-short
/// emission does not return `ResourcesExhausted`, emitted bytes exceed the
/// estimate, payloads mismatch, or pools retain bytes after drop.
fn assert_view_counterexample_for_type(
    dt: &DataType,
    reg: &DictRegistry,
    groups: &[DictMergedGroup],
    payloads: &[Vec<u8>],
) {
    let out_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32), (1, dt.clone())],
        distincts: vec![DistinctColSpec {
            col_idx: 2,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let est =
        estimate_dict_merged_batch_bytes(&out_spec, AggregateOutputMode::Single, reg, groups, None)
            .expect("estimate");

    let short_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est - 1));
    let short_res = emit_dict_merged_batch(
        &out_spec,
        AggregateOutputMode::Single,
        reg,
        groups,
        &short_pool,
        None,
        None,
    );
    assert!(matches!(
        short_res,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(short_pool.reserved(), 0);

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est));
    let (batch, batch_res) = emit_dict_merged_batch(
        &out_spec,
        AggregateOutputMode::Single,
        reg,
        groups,
        &ok_pool,
        None,
        None,
    )
    .expect("exact view funding succeeds");
    assert!(
        batch.get_array_memory_size() <= est,
        "actual {} must not exceed admitted {est} for {dt:?}",
        batch.get_array_memory_size()
    );
    assert_eq!(batch_res.reserved_bytes(), batch.get_array_memory_size());
    assert_view_column_payloads(dt, batch.column(1).as_ref(), payloads);
    drop(batch_res);
    assert_eq!(ok_pool.reserved(), 0);
}

/// P1-03: Ordered `[40 KiB, 16 KiB, 24 KiB, 44 KiB]` View backing admission
/// succeeds under exact admitted budget, refuses 1 byte short before building,
/// emits exact output for both `Utf8View` and `BinaryView`, and leaves 0 retained.
#[test]
fn view_backing_counterexample_admits_exact_and_refuses_shortfall() {
    let setup_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let mut reg = DictRegistry::for_worker(0);
    let mut setup_res = FusedReservation::new("p1_03_view_setup", &setup_pool);
    let mut setup_budget = IngestBudget::new(&mut setup_res, 0);
    let comp_id = reg.register_composite(&mut setup_budget).expect("comp");
    let owned_id = reg
        .register_owned_bytes_dict(&mut setup_budget)
        .expect("owned");

    let sizes = [40 * 1024, 16 * 1024, 24 * 1024, 44 * 1024];
    let payloads: Vec<Vec<u8>> = sizes
        .iter()
        .enumerate()
        .map(|(i, &sz)| vec![b'a' + u8::try_from(i).expect("idx"); sz])
        .collect();
    let mut groups = Vec::with_capacity(4);
    for (i, payload) in payloads.iter().enumerate() {
        let code_ref = reg
            .try_register_owned_bytes(owned_id, payload, &mut setup_budget)
            .expect("reg bytes");
        let growth = reg.composite_growth_bytes_for_one(comp_id);
        setup_budget.pre_admit(growth).expect("admit comp");
        let key = reg
            .try_push_composite(
                comp_id,
                CompositeIdentity {
                    parts: [
                        CompositePart::Signed(i64::try_from(i).expect("i")),
                        CompositePart::Bytes(code_ref),
                    ],
                    hash: (i as u64).wrapping_add(1),
                },
            )
            .expect("push comp");
        groups.push(DictMergedGroup {
            key,
            distinct_counts: vec![1],
            distinct_values: Vec::new(),
            riders: Vec::new(),
        });
    }
    drop(setup_res);

    for dt in [DataType::Utf8View, DataType::BinaryView] {
        assert_view_counterexample_for_type(&dt, &reg, &groups, &payloads);
    }
}

/// Verifies both [`WorkerKeyState`] and [`MergeTable`] propagate
/// `ResourcesExhausted` without inserting duplicates or leaking reservations
/// when a mixed front-coded comparison lacks lazy scratch funding.
fn assert_vortex_engine_mixed_front_coded_oom(
    ok_pool: &Arc<dyn MemoryPool>,
    payload: &[u8],
    fp: [u64; 2],
    k_fc: CompactFixed64StrKey,
    k_ord: CompactFixed64StrKey,
    h: u64,
    arena: &StrArena,
) {
    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let zero_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(0));
    let oom_entry = make_front_coded_entry(&[payload], vec![fp], Some(Arc::clone(&zero_pool)));
    let oom_dicts = [BorrowedDict::FrontCodedFingerprints(oom_entry)];
    let oom_store = StrStore::single(&oom_dicts, arena.as_slice());

    let mut oom_worker = WorkerKeyState::<CompactFixed64StrKey>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(ok_pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("oom worker");
    oom_worker.reserve_l2(16);
    oom_worker.ingest_count_only_row(k_fc, h, &aggs, &oom_dicts, arena);
    oom_worker.ingest_count_only_row(k_ord, h, &aggs, &oom_dicts, arena);
    assert!(matches!(
        oom_worker.finish(0, &aggs),
        Err(DataFusionError::ResourcesExhausted(_))
    ));

    let mut m_oom_res = TrackedReservation::new("p1_01_merge_oom", ok_pool);
    let mut m_oom = MergeTable::<CompactFixed64StrKey>::new(&aggs);
    let _ = m_oom
        .try_probe_or_insert(k_fc, h, &aggs, &oom_store, &hasher, (&mut m_oom_res, 0))
        .expect("first insert");
    let oom_merge_res =
        m_oom.try_probe_or_insert(k_ord, h, &aggs, &oom_store, &hasher, (&mut m_oom_res, 0));
    assert!(matches!(
        oom_merge_res,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(m_oom.keys.len(), 1);
    drop(m_oom);
    drop(m_oom_res);
    assert_eq!(zero_pool.reserved(), 0);
    assert_eq!(ok_pool.reserved(), 0);
}

/// Verifies both [`WorkerKeyState`] and [`MergeTable`] propagate `External`
/// without panicking, inserting duplicates, or leaking reservations when a
/// mixed front-coded dictionary block has a corrupt prefix length.
fn assert_vortex_engine_mixed_front_coded_corruption(
    ok_pool: &Arc<dyn MemoryPool>,
    fp: [u64; 2],
    k_ord: CompactFixed64StrKey,
    h: u64,
    arena: &StrArena,
) {
    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let bad = make_front_coded_entry(
        &[b"\x00abc", b"\x7fcorrupt-prefix-len"],
        vec![[1, 1], fp],
        Some(Arc::clone(ok_pool)),
    );
    let dicts = [BorrowedDict::FrontCodedFingerprints(bad)];
    let store = StrStore::single(&dicts, arena.as_slice());
    let k_bad = CompactFixed64StrKey::new(7, GermanStr::from_fp128_dict_entry(0, 1, fp[1]), fp[0]);

    let mut w = WorkerKeyState::<CompactFixed64StrKey>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(ok_pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("corrupt worker");
    w.reserve_l2(16);
    w.ingest_count_only_row(k_bad, h, &aggs, &dicts, arena);
    w.ingest_count_only_row(k_ord, h, &aggs, &dicts, arena);
    assert!(matches!(
        w.finish(0, &aggs),
        Err(DataFusionError::External(_))
    ));

    let mut res = TrackedReservation::new("p1_01_merge_corrupt", ok_pool);
    let mut m = MergeTable::<CompactFixed64StrKey>::new(&aggs);
    let _ = m
        .try_probe_or_insert(k_bad, h, &aggs, &store, &hasher, (&mut res, 0))
        .expect("insert corrupt key");
    let err = m.try_probe_or_insert(k_ord, h, &aggs, &store, &hasher, (&mut res, 0));
    assert!(matches!(err, Err(DataFusionError::External(_))));
    assert_eq!(m.keys.len(), 1);
    drop(m);
    drop(res);
    assert_eq!(ok_pool.reserved(), 0);
}

/// Verifies equal mixed front-coded and ordinary `(u128, HashedGermanStr)`
/// keys coalesce into one [`MergeTable`] slot and release all reservations.
///
/// # Panics
///
/// Panics if either probe fails, the second key inserts a duplicate slot, or
/// `ok_pool` retains bytes after dropping the merge table.
fn assert_vortex_engine_mixed_front_coded_merge_table(
    ok_pool: &Arc<dyn MemoryPool>,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    fc_gs: GermanStr,
    ordinary_gs: GermanStr,
    sh: u64,
) {
    let aggs = [AggKind::CountStar];
    let mut m_res = TrackedReservation::new("p1_01_merge_ok", ok_pool);
    let mut table = MergeTable::<(u128, HashedGermanStr)>::new(&aggs);
    let w_fc = (99_u128, HashedGermanStr::new(fc_gs, sh));
    let w_ord = (99_u128, HashedGermanStr::new(ordinary_gs, sh));
    let wh = w_fc.hash_key(store, hasher);
    let (s0, ins0) = table
        .try_probe_or_insert(w_fc, wh, &aggs, store, hasher, (&mut m_res, 0))
        .expect("insert fc");
    let (s1, ins1) = table
        .try_probe_or_insert(w_ord, wh, &aggs, store, hasher, (&mut m_res, 0))
        .expect("probe ord");
    assert!(ins0 && !ins1 && s0 == s1);
    drop(table);
    drop(m_res);
    assert_eq!(ok_pool.reserved(), 0);
}

/// P1-01 + P2-01 (`vortex_engine`): Equal mixed front-coded and ordinary
/// `FixedPlusStr` keys coalesce through actual ingest (`WorkerKeyState`) and
/// merge (`MergeTable`) probes, repeat 4,096 mixed comparisons with 2 scratch
/// constructions and 0 warm allocs/reallocs, and propagate `ResourcesExhausted`
/// and `External` without panicking or retaining reservations.
#[test]
fn vortex_engine_mixed_front_coded_ingest_merge_scratch_and_errors() {
    let payload = b"shared-mixed-front-coded-ordinary-value";
    let fp = fp128_bytes(payload);
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let ok_entry = make_front_coded_entry(&[payload], vec![fp], Some(Arc::clone(&ok_pool)));
    let dicts = [BorrowedDict::FrontCodedFingerprints(Arc::clone(&ok_entry))];
    let mut arena = StrArena::new();
    let ordinary_gs = GermanStr::from_bytes_in_arena(payload, &mut arena);
    let fc_gs = GermanStr::from_fp128_dict_entry(0, 0, fp[1]);
    let sh = fp128_opt_lo(Some(payload));
    assert_eq!(sh, fp[0]);

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let store = StrStore::single(&dicts, arena.as_slice());

    let k_fc = CompactFixed64StrKey::new(7, fc_gs, sh);
    let k_ord = CompactFixed64StrKey::new(7, ordinary_gs, sh);
    let h = k_fc.hash_key(&store, &hasher);
    assert_eq!(h, k_ord.hash_key(&store, &hasher));

    let mut worker = WorkerKeyState::<CompactFixed64StrKey>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(&ok_pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("worker");
    worker.reserve_l2(16);
    reset_front_coded_resolve_metrics();
    for i in 0..4_096usize {
        let k = if i % 2 == 0 { k_fc } else { k_ord };
        worker.ingest_count_only_row(k, h, &aggs, &dicts, &arena);
    }
    let metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(metrics.scratch_constructions, 2);
    assert_eq!(metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(metrics.warm_resolution_realloc_calls, 0);
    let finished = worker.finish(0, &aggs).expect("mixed ingest succeeds");
    let count_sum: u64 = finished
        .flushed
        .iter()
        .flatten()
        .flat_map(|fp| fp.accs.iter())
        .map(|a| a.lo)
        .sum();
    let total_groups: usize = finished
        .flushed
        .iter()
        .flatten()
        .map(|fp| fp.keys.len())
        .sum();
    assert_eq!(total_groups, 1);
    assert_eq!(count_sum, 4_096);
    drop(finished);

    assert_vortex_engine_mixed_front_coded_merge_table(
        &ok_pool,
        &store,
        &hasher,
        fc_gs,
        ordinary_gs,
        sh,
    );
    assert_vortex_engine_mixed_front_coded_oom(&ok_pool, payload, fp, k_fc, k_ord, h, &arena);
    assert_vortex_engine_mixed_front_coded_corruption(&ok_pool, fp, k_ord, h, &arena);
}

fn assert_evolving_snapshot_refusal_before_mutation(
    payload: &[u8],
    fp: [u64; 2],
    ordinary_gs: GermanStr,
    arena: &StrArena,
) {
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let zero_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(0));
    let reg = SharedBorrowedDictRegistry::new(&ok_pool, false);
    let resident_vbv = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_bin([payload]),
    ));
    let res_slot = reg
        .register_owned_decoded(resident_vbv)
        .expect("register resident dict");
    let dicts_v1 = reg.snapshot();
    let store_v1 = StrStore::single(&dicts_v1, arena.as_slice());

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let res_gs = GermanStr::from_fp128_dict_entry(res_slot, 0, fp[1]);
    let k_res = CompactFixed64StrKey::new(7, res_gs, fp[0]);
    let k_ord = CompactFixed64StrKey::new(7, ordinary_gs, fp[0]);
    let h = k_res.hash_key(&store_v1, &hasher);
    assert_eq!(h, k_ord.hash_key(&store_v1, &hasher));

    let mut worker = WorkerKeyState::<CompactFixed64StrKey>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(&ok_pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("evolving worker");
    worker.reserve_l2(16);
    worker.ingest_count_only_row(k_res, h, &aggs, &dicts_v1, arena);
    worker.ingest_count_only_row(k_ord, h, &aggs, &dicts_v1, arena);
    assert_eq!(worker.l2_accs_mut().len(), 1);
    assert_eq!(worker.l2_accs_mut()[0].lo, 2);

    let oom_entry = make_front_coded_entry(&[payload], vec![fp], Some(Arc::clone(&zero_pool)));
    let src_arr = VarBinViewArray::from_iter_bin([payload]).into_array();
    let fc_slot = reg
        .register_front_coded_fingerprints(
            &src_arr,
            oom_entry,
            &vortex::session::VortexSession::empty(),
        )
        .expect("register lazy front-coded dict");
    let dicts_v2 = reg.snapshot();
    let store_v2 = StrStore::single(&dicts_v2, arena.as_slice());
    let fc_gs = GermanStr::from_fp128_dict_entry(fc_slot, 0, fp[1]);
    let k_fc = CompactFixed64StrKey::new(7, fc_gs, fp[0]);

    worker.ingest_count_only_row(k_fc, h, &aggs, &dicts_v2, arena);
    assert!(worker.has_oom_err());
    assert_eq!(worker.l2_accs_mut().len(), 1);
    assert_eq!(worker.l2_accs_mut()[0].lo, 2);
    assert!(matches!(
        worker.finish(0, &aggs),
        Err(DataFusionError::ResourcesExhausted(_))
    ));

    let (mut left_sc, mut right_sc) = (None, None);
    assert_eq!(
        store_v1
            .try_cmp_non_null_with_scratch(res_gs, ordinary_gs, &mut left_sc, &mut right_sc)
            .expect("resident ordering"),
        std::cmp::Ordering::Equal
    );
    assert!(matches!(
        store_v2.try_cmp_non_null_with_scratch(fc_gs, ordinary_gs, &mut left_sc, &mut right_sc),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop((left_sc, right_sc, dicts_v1, dicts_v2, reg));
    assert_eq!(zero_pool.reserved(), 0);
    assert_eq!(ok_pool.reserved(), 0);
}

fn assert_evolving_snapshot_funded_ingest(
    payload: &[u8],
    fp: [u64; 2],
    ordinary_gs: GermanStr,
    arena: &StrArena,
) {
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&ok_pool, false);
    let resident_vbv = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_bin([payload]),
    ));
    let res_slot = reg
        .register_owned_decoded(resident_vbv)
        .expect("register resident dict");
    let dicts_v1 = reg.snapshot();
    let store_v1 = StrStore::single(&dicts_v1, arena.as_slice());

    let aggs = [AggKind::CountStar];
    let scatter = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let res_gs = GermanStr::from_fp128_dict_entry(res_slot, 0, fp[1]);
    let k_res = CompactFixed64StrKey::new(7, res_gs, fp[0]);
    let k_ord = CompactFixed64StrKey::new(7, ordinary_gs, fp[0]);
    let h = k_res.hash_key(&store_v1, &hasher);

    let mut worker = WorkerKeyState::<CompactFixed64StrKey>::new_with_plan_and_depot(
        &aggs,
        &scatter,
        Some(&ok_pool),
        None,
        PartitionPlan::with_bits(3),
    )
    .expect("funded worker");
    worker.reserve_l2(16);
    worker.ingest_count_only_row(k_res, h, &aggs, &dicts_v1, arena);
    worker.ingest_count_only_row(k_ord, h, &aggs, &dicts_v1, arena);

    let ok_entry = make_front_coded_entry(&[payload], vec![fp], Some(Arc::clone(&ok_pool)));
    let src_arr = VarBinViewArray::from_iter_bin([payload]).into_array();
    let session = vortex::session::VortexSession::empty();
    let fc_slot = reg
        .register_front_coded_fingerprints(&src_arr, ok_entry, &session)
        .expect("register funded front-coded dict");
    let dicts_v2 = reg.snapshot();
    let k_fc = CompactFixed64StrKey::new(
        7,
        GermanStr::from_fp128_dict_entry(fc_slot, 0, fp[1]),
        fp[0],
    );

    reset_front_coded_resolve_metrics();
    for i in 0..4_096usize {
        let k = if i % 2 == 0 { k_fc } else { k_ord };
        worker.ingest_count_only_row(k, h, &aggs, &dicts_v2, arena);
    }
    let metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(metrics.scratch_constructions, 2);
    assert_eq!(metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(metrics.warm_resolution_realloc_calls, 0);
    let finished = worker.finish(0, &aggs).expect("funded evolving finish");
    let count_sum: u64 = finished
        .flushed
        .iter()
        .flatten()
        .flat_map(|fp| fp.accs.iter())
        .map(|a| a.lo)
        .sum();
    assert_eq!(count_sum, 4_098);
    drop((finished, dicts_v1, dicts_v2, reg));
    assert_eq!(ok_pool.reserved(), 0);
}

/// Registers a corrupt front-coded dictionary into an evolving snapshot and
/// verifies comparison surfaces `DataFusionError::External` while reusing the
/// caller's resolve scratches.
///
/// # Panics
///
/// Panics if dictionary registration fails or the corrupt comparison does not
/// return `DataFusionError::External`.
fn assert_evolving_snapshot_corrupt_block_external(
    ok_pool: &Arc<dyn MemoryPool>,
    reg: &SharedBorrowedDictRegistry,
    arena: &StrArena,
    fp: [u64; 2],
    ordinary_gs: GermanStr,
    left_sc: &mut Option<FrontCodedResolveScratch>,
    right_sc: &mut Option<FrontCodedResolveScratch>,
) {
    let session = vortex::session::VortexSession::empty();
    let corrupt_entry = make_front_coded_entry(
        &[b"\x00abc", b"\x7fcorrupt-prefix-len"],
        vec![[1, 1], fp],
        Some(Arc::clone(ok_pool)),
    );
    let corrupt_src = VarBinViewArray::from_iter_bin([b"corrupt".as_slice()]).into_array();
    let corrupt_slot = reg
        .register_front_coded_fingerprints(&corrupt_src, corrupt_entry, &session)
        .expect("register corrupt dict");
    let dicts_v3 = reg.snapshot();
    let store_v3 = StrStore::single(&dicts_v3, arena.as_slice());
    let corrupt_gs = GermanStr::from_fp128_dict_entry(corrupt_slot, 1, fp[1]);
    assert!(matches!(
        store_v3.try_cmp_non_null_with_scratch(corrupt_gs, ordinary_gs, left_sc, right_sc),
        Err(DataFusionError::External(_))
    ));
}

/// Verifies resident-vs-ordinary and funded front-coded ordering across
/// evolving snapshots, then checks corrupt-block `External` error propagation
/// with zero retained pool.
///
/// # Panics
///
/// Panics if dictionary registration fails, ordering comparisons disagree, the
/// corrupt lookup does not return `External`, or `ok_pool` retains bytes.
fn assert_evolving_snapshot_ordering_and_corrupt(
    payload: &[u8],
    fp: [u64; 2],
    ordinary_gs: GermanStr,
    arena: &StrArena,
) {
    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&ok_pool, false);
    let resident_vbv = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_bin([payload]),
    ));
    let res_slot = reg
        .register_owned_decoded(resident_vbv)
        .expect("register resident dict");
    let dicts_v1 = reg.snapshot();
    let store_v1 = StrStore::single(&dicts_v1, arena.as_slice());
    let res_gs = GermanStr::from_fp128_dict_entry(res_slot, 0, fp[1]);

    let larger = b"zzz-larger-front-coded-value";
    let fp_larger = fp128_bytes(larger);
    let ok_entry = make_front_coded_entry(
        &[payload, b"\x00zzz-larger-front-coded-value"],
        vec![fp, fp_larger],
        Some(Arc::clone(&ok_pool)),
    );
    let src_arr = VarBinViewArray::from_iter_bin([payload, larger.as_slice()]).into_array();
    let session = vortex::session::VortexSession::empty();
    let fc_slot = reg
        .register_front_coded_fingerprints(&src_arr, ok_entry, &session)
        .expect("register funded front-coded dict");
    let dicts_v2 = reg.snapshot();
    let store_v2 = StrStore::single(&dicts_v2, arena.as_slice());
    let fc_gs = GermanStr::from_fp128_dict_entry(fc_slot, 0, fp[1]);
    let fc_larger_gs = GermanStr::from_fp128_dict_entry(fc_slot, 1, fp_larger[1]);

    let (mut left_sc, mut right_sc) = (None, None);
    assert_eq!(
        store_v1
            .try_cmp_non_null_with_scratch(res_gs, ordinary_gs, &mut left_sc, &mut right_sc)
            .expect("v1 cmp"),
        std::cmp::Ordering::Equal
    );
    assert_eq!(
        store_v2
            .try_cmp_non_null_with_scratch(fc_gs, ordinary_gs, &mut left_sc, &mut right_sc)
            .expect("v2 eq cmp"),
        std::cmp::Ordering::Equal
    );
    assert_eq!(
        store_v2
            .try_cmp_non_null_with_scratch(ordinary_gs, fc_larger_gs, &mut left_sc, &mut right_sc)
            .expect("v2 lt cmp"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        store_v2
            .try_cmp_non_null_with_scratch(fc_larger_gs, ordinary_gs, &mut left_sc, &mut right_sc)
            .expect("v2 gt cmp"),
        std::cmp::Ordering::Greater
    );

    assert_evolving_snapshot_corrupt_block_external(
        &ok_pool,
        &reg,
        arena,
        fp,
        ordinary_gs,
        &mut left_sc,
        &mut right_sc,
    );
    drop((left_sc, right_sc, dicts_v1, dicts_v2, reg));
    assert_eq!(ok_pool.reserved(), 0);
}

/// P1-01 + P2-01 (`vortex_engine`): Comparing a resident fingerprint key against
/// an equal ordinary key BEFORE registering a lazy front-coded dictionary in the
/// same worker's evolving snapshot must not install unpooled scratch; lazy
/// resolution still enforces `ResourcesExhausted` before insertion/mutation,
/// succeeds with 2 reusable scratch slots and 0 warm allocations when funded,
/// preserves ordering, and returns `External` on corrupt blocks.
#[test]
fn vortex_engine_evolving_snapshot_preserves_front_coded_admission_and_order() {
    let payload = b"shared-evolving-snapshot-front-coded-value";
    let fp = fp128_bytes(payload);
    let mut arena = StrArena::new();
    let ordinary_gs = GermanStr::from_bytes_in_arena(payload, &mut arena);

    assert_evolving_snapshot_refusal_before_mutation(payload, fp, ordinary_gs, &arena);
    assert_evolving_snapshot_funded_ingest(payload, fp, ordinary_gs, &arena);
    assert_evolving_snapshot_ordering_and_corrupt(payload, fp, ordinary_gs, &arena);
}

/// P2-01: 4,096 repeated cross-dictionary equalities reuse one comparison
/// scratch pair (2 constructions total, 0 warm allocations/reallocations).
#[test]
fn repeated_cross_dict_equality_reuses_comparison_scratch() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
    let entry_a = make_front_coded_entry(
        &[b"shared-front-coded-model-value"],
        vec![[0xDEAD_BEEF, 1]],
        Some(Arc::clone(&pool)),
    );
    let entry_b = make_front_coded_entry(
        &[b"other-prefix", b"\x00shared-front-coded-model-value"],
        vec![[0x1111, 1], [0xDEAD_BEEF, 2]],
        Some(Arc::clone(&pool)),
    );

    let mut reg = DictRegistry::for_worker(0);
    let mut res = FusedReservation::new("p2_01", &pool);
    let mut budget = IngestBudget::new(&mut res, 0);
    let d0 = reg
        .register_front_coded(&entry_a, &mut budget)
        .expect("reg d0");
    let d1 = reg
        .register_front_coded(&entry_b, &mut budget)
        .expect("reg d1");
    let comp_id = reg.register_composite(&mut budget).expect("reg comp");

    let mut groups = DictWorkerGroupTable::new(&[]);
    let mut owned_id = None;
    let mut cmp_scratch = DictComparisonScratch::new();
    let mut state = CompositeInternState {
        registry: &mut reg,
        composite_dict_id: comp_id,
        owned_bytes_dict_id: &mut owned_id,
        scratch: &mut cmp_scratch,
    };

    reset_front_coded_resolve_metrics();
    for i in 0..4_096usize {
        let code_ref = if i % 2 == 0 {
            DictCodeRef::new(d0, 0)
        } else {
            DictCodeRef::new(d1, 1)
        };
        let parts = [
            BorrowedCompositePart::Resolved(CompositePart::Signed(1)),
            BorrowedCompositePart::Resolved(CompositePart::Bytes(code_ref)),
        ];
        let _ = groups
            .try_intern_composite(parts, 0x9999_u64, &mut state, &mut budget)
            .expect("intern");
    }
    let metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(groups.len(), 1);
    assert_eq!(metrics.scratch_constructions, 2);
    assert_eq!(metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(metrics.warm_resolution_realloc_calls, 0);
    drop(cmp_scratch);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`CompositeCountTopKHeap`] caps initial pre-admission at
/// `INITIAL_PREALLOC_CAP` for large `LIMIT`s (avoiding upfront OOM on sparse
/// inputs) and pre-admits lazy geometric growth before reallocation.
#[test]
fn compact_topk_large_limit_caps_initial_prealloc_and_grows_lazily() {
    let reg = DictRegistry::for_worker(0);
    let spec = DistinctTopKSpec {
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
        limit: 1_000_000,
        offset: 0,
    };
    let init_bytes =
        CompositeCountTopKHeap::INITIAL_PREALLOC_CAP * size_of::<CompositeCountWinner>();
    let next_bytes = init_bytes * 2;
    let growth_peak = init_bytes + next_bytes;

    // 1. Tight pool sized below growth peak accepts initial 1,024 winners and
    //    refuses the 1,025th before reallocating.
    let short_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(growth_peak - 1));
    let mut short_res = TrackedReservation::new("lazy_short", &short_pool);
    let mut short_heap = CompositeCountTopKHeap::try_new(spec, &reg, &mut short_res)
        .expect("large LIMIT must cap initial pre-admission");
    assert_eq!(short_res.reserved_bytes(), init_bytes);
    for i in 0..CompositeCountTopKHeap::INITIAL_PREALLOC_CAP {
        short_heap
            .try_offer(
                CompositeCountWinner {
                    key: DictCodeRef::NULL,
                    count: u64::try_from(i).expect("fits"),
                },
                &mut short_res,
            )
            .expect("initial capacity fits");
    }
    let err = short_heap.try_offer(
        CompositeCountWinner {
            key: DictCodeRef::NULL,
            count: 9_999,
        },
        &mut short_res,
    );
    assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(
        short_heap.len(),
        CompositeCountTopKHeap::INITIAL_PREALLOC_CAP
    );
    assert_eq!(short_res.reserved_bytes(), init_bytes);
    drop(short_heap);
    drop(short_res);
    assert_eq!(short_pool.reserved(), 0);

    // 2. Exact growth-peak pool grows lazily past 1,024 and settles reservation
    //    back to retained capacity (2,048 * 16 bytes) after reallocation.
    let grow_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(growth_peak));
    let mut grow_res = TrackedReservation::new("lazy_grow", &grow_pool);
    let mut grow_heap =
        CompositeCountTopKHeap::try_new(spec, &reg, &mut grow_res).expect("init heap");
    for i in 0..(CompositeCountTopKHeap::INITIAL_PREALLOC_CAP + 250) {
        grow_heap
            .try_offer(
                CompositeCountWinner {
                    key: DictCodeRef::NULL,
                    count: u64::try_from(i).expect("fits"),
                },
                &mut grow_res,
            )
            .expect("lazy growth succeeds");
    }
    assert_eq!(
        grow_heap.len(),
        CompositeCountTopKHeap::INITIAL_PREALLOC_CAP + 250
    );
    assert_eq!(grow_res.reserved_bytes(), next_bytes);
    drop(grow_heap);
    drop(grow_res);
    assert_eq!(grow_pool.reserved(), 0);
}
