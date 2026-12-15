//! Worker scatter and replay accounting tests.

use super::super::super::german_str::HashedGermanStr;
use super::super::RedecodeCtx;
use super::*;

/// Scatter cancellation polls only at physical block rollover boundaries,
/// never on interior burst writes, and aborts before `finish` once cancelled.
#[test]
fn scatter_cancellation_polls_only_at_block_boundaries() {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;

    let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
    assert!(control.total_calls() >= 1);
    assert!(control.allocated_bytes >= 4096);

    assert_non_rle_scatter_cancellation_boundaries();
    assert_rle_scatter_cancellation_boundaries();
}

/// Verifies non-RLE singleton bursts poll cancellation strictly on block
/// rollovers and leave reservations clean on cancellation.
fn assert_non_rle_scatter_cancellation_boundaries() {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = CancellationToken::new();
    let mut worker = WorkerKeyState::<u64>::new_with_plan(
        &[],
        &ScatterSpec::build(&[]),
        Some(&pool),
        PartitionPlan::default_plan(),
    )
    .expect("worker")
    .with_cancel(cancel.clone());

    let block_len = worker.block_records[0];
    assert_eq!(block_len, 4_088);

    SCATTER_CANCEL_POLLS.set(0);
    worker.push_scatter_keys_burst(0, &[0]);
    assert_eq!(SCATTER_CANCEL_POLLS.get(), 1);

    let ((), stats) = count_thread_allocation_stats(|| {
        for k in 1..block_len as u64 {
            worker.push_scatter_keys_burst(0, &[k]);
        }
    });
    assert_eq!(stats.total_calls(), 0);
    assert_eq!(stats.allocated_bytes + stats.reallocated_bytes, 0);
    assert_eq!(SCATTER_CANCEL_POLLS.get(), 1);

    for k in (block_len as u64)..(4 * block_len) as u64 {
        worker.push_scatter_keys_burst(0, &[k]);
    }
    assert_eq!(SCATTER_CANCEL_POLLS.get(), 4);
    assert_eq!(worker.completed_scatter_parts[0].len(), 3);
    assert_eq!(worker.scatter_parts[0].keys.len(), block_len);
    let retained_keys: usize = worker.completed_scatter_parts[0]
        .iter()
        .map(|part| part.keys.len())
        .sum::<usize>()
        + worker.scatter_parts[0].keys.len();
    assert_eq!(retained_keys, 4 * block_len);

    let bytes_before_cancel = worker.allocated_bytes();
    let reserved_before_cancel = pool.reserved();
    cancel.cancel();
    worker.push_scatter_keys_burst(0, &[u64::MAX]);

    assert_eq!(SCATTER_CANCEL_POLLS.get(), 5);
    assert!(
        matches!(
            &worker.oom_err,
            Some(DataFusionError::Execution(msg)) if msg == "query cancelled"
        ),
        "expected query cancelled error, got {:?}",
        worker.oom_err
    );
    assert_eq!(worker.completed_scatter_parts[0].len(), 3);
    assert_eq!(worker.scatter_parts[0].keys.len(), block_len);
    assert_eq!(worker.allocated_bytes(), bytes_before_cancel);
    assert_eq!(pool.reserved(), reserved_before_cancel);

    drop(worker);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies RLE singleton bursts poll cancellation strictly on block rollovers
/// and leave reservations clean on cancellation.
fn assert_rle_scatter_cancellation_boundaries() {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let cancel = CancellationToken::new();
    let mut worker = WorkerKeyState::<u64>::new_with_plan(
        &[],
        &ScatterSpec::build(&[]),
        Some(&pool),
        PartitionPlan::default_plan(),
    )
    .expect("worker")
    .with_cancel(cancel.clone());

    let block_len = worker.block_records[1];
    SCATTER_CANCEL_POLLS.set(0);
    worker.push_scatter_rle_burst(0, &[0], &[3]);
    assert_eq!(SCATTER_CANCEL_POLLS.get(), 1);

    let ((), stats) = count_thread_allocation_stats(|| {
        for k in 1..block_len as u64 {
            worker.push_scatter_rle_burst(0, &[k], &[3]);
        }
    });
    assert_eq!(stats.total_calls(), 0);
    assert_eq!(stats.allocated_bytes + stats.reallocated_bytes, 0);
    assert_eq!(SCATTER_CANCEL_POLLS.get(), 1);

    for k in (block_len as u64)..(2 * block_len) as u64 {
        worker.push_scatter_rle_burst(0, &[k], &[3]);
    }
    assert_eq!(SCATTER_CANCEL_POLLS.get(), 2);
    assert_eq!(worker.completed_scatter_parts[0].len(), 1);
    assert_eq!(worker.scatter_parts[0].keys.len(), block_len);

    let bytes_before_cancel = worker.allocated_bytes();
    let reserved_before_cancel = pool.reserved();
    cancel.cancel();
    worker.push_scatter_rle_burst(0, &[u64::MAX], &[3]);

    assert_eq!(SCATTER_CANCEL_POLLS.get(), 3);
    assert!(
        matches!(
            &worker.oom_err,
            Some(DataFusionError::Execution(msg)) if msg == "query cancelled"
        ),
        "expected query cancelled error, got {:?}",
        worker.oom_err
    );
    assert_eq!(worker.completed_scatter_parts[0].len(), 1);
    assert_eq!(worker.scatter_parts[0].keys.len(), block_len);
    assert_eq!(worker.allocated_bytes(), bytes_before_cancel);
    assert_eq!(pool.reserved(), reserved_before_cancel);

    drop(worker);
    assert_eq!(pool.reserved(), 0);
}

/// Pooled capacity rounding and oversized bursts must not enlarge logical blocks.
#[test]
fn successive_worker_scatter_blocks_preserve_aligned_payload() {
    let plan = PartitionPlan::default_plan();
    let mut worker =
        WorkerKeyState::<u64>::new_with_plan(&[], &ScatterSpec::build(&[]), None, plan)
            .expect("unpooled");
    let records = 32_704 / size_of::<u64>();
    worker.push_scatter_keys_burst(0, &vec![1; records]);
    assert!(worker.completed_scatter_parts[0].is_empty());
    let before = worker.allocated_bytes();
    worker.push_scatter_keys_burst(0, &[2]);
    assert_eq!(worker.completed_scatter_parts[0].len(), 1);
    assert!(worker.allocated_bytes() > before);
    worker.push_scatter_keys_burst(0, &vec![1; 4 * records]);
    let runs = worker.block_records[1];
    worker.push_scatter_rle_burst(1, &[2], &[3]);
    worker.push_scatter_rle_burst(1, &vec![4; runs], &vec![5; runs]);
    let parts = worker.finish(0, &[]).expect("finish");
    let blocks = &parts.scattered[1];
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].keys.len(), runs);
    assert_eq!(blocks[0].run_lens.len(), runs);
    assert_eq!(blocks[0].run_lens[0], 3);
    assert_eq!(blocks[1].keys, [4]);
    assert_eq!(blocks[1].run_lens, [5]);
    let lengths: Vec<_> = parts.scattered[0]
        .iter()
        .map(|block| block.keys.len())
        .collect();
    assert_eq!(lengths, [records, records, records, records, records, 1]);
}

/// The maximum fanout is charged before the first row, even for count only.
#[test]
fn wide_directories_are_admitted_before_allocation() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let plan = PartitionPlan::with_bits(11);
    let bytes =
        2048 * (2 * size_of::<Vec<u8>>() + size_of::<PartitionScatter<u64>>() + size_of::<usize>());
    for limit in [bytes - 1, bytes] {
        let pool: std::sync::Arc<dyn MemoryPool> =
            std::sync::Arc::new(GreedyMemoryPool::new(limit));
        let state =
            WorkerKeyState::<u64>::new_with_plan(&[], &ScatterSpec::build(&[]), Some(&pool), plan);
        if limit < bytes {
            assert!(matches!(state, Err(DataFusionError::ResourcesExhausted(_))));
        } else {
            let worker = state.expect("exact fit");
            assert_eq!(pool.reserved(), bytes);
            assert_eq!(worker.allocated_bytes(), bytes);
        }
        assert_eq!(pool.reserved(), 0);
    }
}

/// A mixed dictionary rebuild may scan directories only a constant number of times.
#[tokio::test]
async fn mixed_dictionary_accounting_is_linear_at_maximum_fanout() {
    let plan = PartitionPlan::with_bits(11);
    ACCOUNTING_VISITS.set(0);
    super::super::super::tests::mixed_dictionary_counts(plan);
    assert!((1..=4 * plan.num_partitions()).contains(&ACCOUNTING_VISITS.get()));
}

/// Assembly keeps live blocks and destination lists while retiring staging and worker lists.
#[test]
fn populated_wide_worker_releases_temporary_backing_before_merge() {
    use super::super::super::{
        assemble_ingest_partitions,
        ingest::WorkerState,
        key_layout::{FixedKeySchema, KeyLayout},
        memory::IngestReservationPool,
        merge::MergeAdmission,
        partitions::IngestPartitions,
    };
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let aggs = [AggKind::CountStar];
    {
        let mut state = WorkerKeyState::<u64>::new_with_plan(
            &aggs,
            &ScatterSpec::build(&aggs),
            Some(&pool),
            plan,
        )
        .expect("worker");
        state.ingest_fixed_count_star_l2(&[9, 9, 10], &aggs);
        state.enter_scatter_mode();
        state.scatter_fixed_count_only_runs(&[1, 1, 2, 2]);
        assert!(state.swwc_heap.is_some());
        let runs = state.block_records[1];
        state.push_scatter_rle_burst(0, &vec![3; runs], &vec![2; runs]);
        state.push_scatter_rle_burst(0, &[4], &[2]);
        let schema =
            FixedKeySchema::try_new(&[(0, arrow::datatypes::DataType::Int64, false)], 64, false)
                .expect("schema");
        let mut worker = WorkerState::FixedU64 {
            schema: schema.clone(),
            state,
        };
        let mut tracked = TrackedReservation::new("worker", &pool);
        worker
            .reconcile_scatter_preadmit(&mut tracked, worker.allocated_bytes(), true)
            .expect("final worker accounting");
        let mut ingest = IngestReservationPool::with_capacity(&pool, 3).expect("directory");
        ingest.push_worker(tracked);
        worker.take_scatter_reservations(&ingest).expect("transfer");
        let mut data = assemble_ingest_partitions(
            vec![worker],
            &KeyLayout::FixedU64(schema),
            &aggs,
            &StrStore::new(&[], &[]),
            plan.num_partitions(),
            &pool,
            &ingest,
        )
        .expect("assembly");
        let IngestPartitions::FixedU64 { parts, .. } = &mut data else {
            panic!("fixed lane")
        };
        let mut live =
            size_of_val(parts.as_ref()) + ingest.capacity() * size_of::<TrackedReservation>();
        assert!(
            parts[0]
                .get_mut()
                .expect("exclusive")
                .as_ref()
                .expect("input")
                .scattered
                .len()
                >= 2
        );
        for slot in parts.iter_mut() {
            let input = slot.get_mut().expect("exclusive").as_ref().expect("input");
            live += input.flushed.capacity() * size_of::<FlushedPart<u64>>();
            live += input
                .flushed
                .iter()
                .map(FlushedPart::allocated_bytes)
                .sum::<usize>();
            live += input.scattered.capacity() * size_of::<PartitionScatter<u64>>();
            for block in &input.scattered {
                live += block.allocated_bytes() + size_of_val(block.cols.as_slice());
            }
        }
        assert_eq!(pool.reserved(), live);
        let admission = MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1).expect("merge");
        assert!(pool.reserved() > live);
        drop(admission);
        assert_eq!(pool.reserved(), live);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Finalized empty directories must not become merge payload.
#[test]
fn consumed_directories_release_their_reservation_at_handoff() {
    let pool: std::sync::Arc<dyn MemoryPool> = std::sync::Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let aggs = [AggKind::CountStar];
    let mut state = WorkerKeyState::<u64>::new_with_plan(
        &aggs,
        &ScatterSpec::build(&aggs),
        Some(&pool),
        PartitionPlan::with_bits(11),
    )
    .expect("directories");
    let transferred = state.take_scatter_reservation();
    assert!(pool.reserved() > 0);
    drop(state.finish(0, &aggs).expect("finish"));
    assert_eq!(pool.reserved(), 0);
    drop(transferred);
}

/// Both flush representations require the entire temporary directory before publishing keys.
#[test]
fn wide_flush_directories_refuse_and_settle() {
    use super::super::dense_u32::DenseU32Table;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let base = WorkerKeyState::<u32>::directory_bytes(2048, spec.cols.len());
    let flush = 2048 * size_of::<FlushedPart<u32>>();
    for dense in [false, true] {
        let destination = size_of::<u32>() + size_of::<AccSlot>() + size_of::<FlushedPart<u32>>();
        for available in [
            flush - 1,
            flush,
            flush + destination - 1,
            flush + destination,
        ] {
            let fits = available == flush + destination;
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + available));
            let mut worker =
                WorkerKeyState::new_with_plan(&aggs, &spec, Some(&pool), plan).expect("worker");
            if dense {
                let mut table = DenseU32Table::try_init(&[42], &aggs).expect("dense");
                table.ingest_count_star(&[42]);
                table.flush_into_parts(&mut worker);
                if !fits {
                    let mut retry =
                        WorkerKeyState::new_with_plan(&aggs, &spec, None, plan).expect("retry");
                    table.flush_into_parts(&mut retry);
                    let part = &retry.flushed_parts[plan.partition_for_hash(42u32.hash_fixed())][0];
                    assert_eq!(part.keys, [42]);
                    assert_eq!(part.accs[0].lo, 1);
                }
            } else {
                worker = worker.with_l2_max_entries(1);
                let arena = StrArena::new();
                let folded = [AccSlot::init(&aggs[0])];
                worker.ingest_pre_resolved_dict_run(
                    (42u32, 42u32.hash_fixed()),
                    (None, 1),
                    &aggs,
                    &[],
                    &[],
                    &arena,
                );
                assert_eq!(worker.l2_keys.is_empty(), fits);
                if !fits {
                    assert!(worker.has_oom_err());
                    let backing = worker.allocated_bytes();
                    for key in 43u32..64 {
                        worker.ingest_pre_resolved_dict_run(
                            (key, key.hash_fixed()),
                            (None, 1),
                            &aggs,
                            &[],
                            &[],
                            &arena,
                        );
                        worker.ingest_pre_folded_accs(
                            key,
                            key.hash_fixed(),
                            &folded,
                            &aggs,
                            &[],
                            &arena,
                        );
                    }
                    assert_eq!(worker.l2_keys, [42]);
                    assert_eq!(worker.l2_hashes, [42u32.hash_fixed()]);
                    assert_eq!(worker.l2_accs.len(), 1);
                    assert_eq!(worker.allocated_bytes(), backing);
                }
            }
            if fits {
                worker.take_oom_err().expect("flush fits");
            } else {
                assert!(matches!(
                    worker.take_oom_err(),
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            assert_eq!(
                worker.flushed_parts.iter().flatten().count(),
                usize::from(fits)
            );
            assert_eq!(pool.reserved(), base + usize::from(fits) * destination);
            drop(worker);
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Builds a compressed key and its decoded destination for replay tests.
///
/// # Panics
/// Panics if the fixture cannot be compressed or registered.
#[cfg(test)]
fn compressed_replay_key(
    plan: PartitionPlan,
    hasher: &datafusion::common::hash_utils::LocalByteHasher,
) -> (
    std::sync::Arc<super::super::super::german_str::SharedBorrowedDicts>,
    HashedGermanStr,
    usize,
) {
    use super::super::super::german_str::{
        CompressedOnPairDict, GermanStr, SharedBorrowedDictRegistry, hash_opt_bytes,
    };
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _, arrays::VarBinViewArray};
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut execution = session.create_execution_ctx();
    let source_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 24));
    let registry = SharedBorrowedDictRegistry::new(&source_pool, true);
    let texts: Vec<_> = (0..256)
        .map(|i| format!("https://example.org/page/{i:06}/detail"))
        .collect();
    let strings = VarBinViewArray::from_iter_str(texts.iter().map(String::as_str)).into_array();
    let compressed =
        vortex_onpair::onpair_compress(&strings, vortex_onpair::Config::default(), &mut execution)
            .expect("compress");
    let (slot, dict) = registry
        .get_or_try_register_compressed(&compressed, || {
            CompressedOnPairDict::try_new(&compressed, &mut execution).map(|v| v.map(Arc::new))
        })
        .expect("register")
        .expect("dictionary");
    let frozen = registry.freeze().expect("freeze");
    let token = dict.token_bytes_at(0);
    let key = HashedGermanStr::new(
        GermanStr::from_compressed_dict_entry(token, slot, 0),
        hash_opt_bytes(hasher, Some(token)),
    );
    let dst = plan.partition_for_hash(hash_opt_bytes(hasher, Some(texts[0].as_bytes())));
    (frozen, key, dst)
}

/// Repartitioning a compressed key must fund the moved null before publishing it.
#[tokio::test]
async fn redecode_refuses_unfunded_validity() {
    use super::super::super::agg_state::{ScatterColKind, TypedScatterCol};
    use super::super::super::german_str::{BYTE_HASHER_SEED, StrOutputDecoder};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(11);
    let (frozen, key, dst) = compressed_replay_key(plan, &hasher);
    let store = StrStore::new(frozen.as_slice(), &[]);
    let mut col = TypedScatterCol::new(ScatterColKind::I64);
    let TypedScatterCol::I64(values) = &mut col else {
        unreachable!()
    };
    values.push_opt(None);
    let mut source = PartitionScatter {
        keys: vec![key],
        run_lens: vec![],
        cols: vec![col],
        depot: None,
    };
    let fixed = 2
        * (4 * size_of::<HashedGermanStr>() + size_of::<TypedScatterCol>() + 4 * size_of::<i64>());
    for extra in [63, 64] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(fixed + extra));
        let mut tracked = TrackedReservation::new("redecode", &pool);
        let mut stage = RedecodeStage::new(plan.num_partitions());
        let result = RedecodeCtx {
            store: &store,
            decoder: &mut StrOutputDecoder::new(),
            arena: &mut StrArena::new(),
            arena_id: 0,
            hasher: &hasher,
        }
        .redecode_scatter_block(dst ^ 1, plan, &mut source, &mut stage, &mut tracked);
        if extra == 63 {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            let moved = stage.slots[dst].as_ref().expect("destination");
            assert_eq!(moved.cols[0].allocated_bytes(), 4 * size_of::<i64>());
            assert_eq!(tracked.reserved(), fixed);
            assert_eq!(source.keys.len(), 1);
            assert!(source.keys[0].str.is_compressed_ref());
            assert!(!source.cols[0].is_valid(0));
        } else {
            result.expect("validity fits");
            assert_eq!(source.allocated_bytes(), 0);
            assert_eq!(source.cols.len(), 1);
            let (route, block) = stage.drain().next().expect("moved row");
            assert_eq!(route, dst);
            assert!(!block.cols[0].is_valid(0));
            assert_eq!(block.cols[0].allocated_bytes(), 4 * size_of::<i64>() + 64);
            assert_eq!(tracked.reserved(), fixed + 64);
        }
        drop((stage, tracked));
        assert_eq!(pool.reserved(), 0);
    }
}

/// A fully moved active run leaves only the destination, arena and directories.
#[tokio::test]
async fn compressed_active_run_settles_before_merge() {
    use super::super::super::german_str::{BYTE_HASHER_SEED, StrOutputDecoder};
    use super::super::super::{
        assemble_ingest_partitions,
        ingest::WorkerState,
        key_layout::{KeyLayout, StrKeySchema},
        memory::IngestReservationPool,
        merge::MergeAdmission,
        partitions::IngestPartitions,
    };
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(11);
    let (frozen, key, dst) = compressed_replay_key(plan, &hasher);
    let store = StrStore::new(frozen.as_slice(), &[]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    {
        let layout = KeyLayout::GermanStr(StrKeySchema {
            proj_col: 0,
            data_type: arrow::datatypes::DataType::Utf8,
            nullable: false,
        });
        let aggs = [AggKind::CountStar];
        let mut worker = WorkerState::new_with_plan(
            &layout,
            &aggs,
            &ScatterSpec::build(&aggs),
            None,
            Some(&pool),
            plan,
        )
        .expect("string worker");
        let WorkerState::GermanStr { state, .. } = &mut worker else {
            unreachable!()
        };
        let src = plan.partition_for_hash(key.hash);
        assert_ne!(src, dst);
        state.enter_scatter_mode();
        state.push_scatter_rle_burst(src, &[key], &[7]);
        let mut tracked = TrackedReservation::new("replay", &pool);
        let mut arena = StrArena::new();
        worker
            .redecode_compressed(
                &store,
                &mut StrOutputDecoder::new(),
                &mut arena,
                0,
                &hasher,
                &mut tracked,
            )
            .expect("move run");
        let mut ingest = IngestReservationPool::with_capacity(&pool, 3).expect("directory");
        ingest.push_worker(tracked);
        worker.take_scatter_reservations(&ingest).expect("transfer");
        let mut data = assemble_ingest_partitions(
            vec![worker],
            &layout,
            &aggs,
            &store,
            plan.num_partitions(),
            &pool,
            &ingest,
        )
        .expect("assembly");
        let IngestPartitions::GermanStr { parts, .. } = &mut data else {
            unreachable!()
        };
        let mut live = arena.allocated_bytes()
            + size_of_val(parts.as_ref())
            + ingest.capacity() * size_of::<TrackedReservation>();
        for (route, slot) in parts.iter_mut().enumerate() {
            let input = slot.get_mut().expect("exclusive").as_ref().expect("input");
            assert!(input.flushed.is_empty());
            assert_eq!(input.scattered.len(), usize::from(route == dst));
            live += input.flushed.capacity() * size_of::<FlushedPart<HashedGermanStr>>()
                + input.scattered.capacity() * size_of::<PartitionScatter<HashedGermanStr>>();
            for block in &input.scattered {
                assert_eq!(block.run_lens, [7]);
                live += block.allocated_bytes() + size_of_val(block.cols.as_slice());
            }
        }
        assert_eq!(pool.reserved(), live);
        let admission = MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1).expect("merge");
        assert!(pool.reserved() > live);
        drop(admission);
        assert_eq!(pool.reserved(), live);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Growing Arrow validity at row 513 needs the old and new buffers together.
#[test]
fn redecode_bitmap_growth_requires_overlap() {
    use super::super::super::agg_state::{ScatterColKind, TypedScatterCol};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let mut source = TypedScatterCol::new(ScatterColKind::I64);
    let TypedScatterCol::I64(values) = &mut source else {
        unreachable!()
    };
    values.push_opt(None);
    values.push_opt(Some(42));
    let payload = 513 * size_of::<i64>();
    for available in [128, 192] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(payload + available));
        let mut tracked = TrackedReservation::new("bitmap growth", &pool);
        let mut dest = source.new_empty_like();
        dest.reserve_redecode(513, &mut tracked)
            .expect("values fit");
        for row in 0..512 {
            dest.push_row_from(&source, usize::from(row != 0), &mut tracked)
                .expect("initial bitmap");
        }
        assert_eq!(tracked.reserved(), payload + 64);
        let result = dest.push_row_from(&source, 1, &mut tracked);
        if available == 128 {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(dest.allocated_bytes(), payload + 64);
        } else {
            result.expect("replacement fits");
            assert_eq!(dest.allocated_bytes(), payload + 128);
            assert!(dest.is_valid(512));
        }
        assert_eq!(tracked.reserved(), dest.allocated_bytes());
        assert!(!dest.is_valid(0));
        assert!(dest.is_valid(511));
        drop((dest, tracked));
        assert_eq!(pool.reserved(), 0);
    }
}

/// A fresh wide block reuses its directory descriptors and admits the first null.
#[test]
fn wide_first_payload_admits_validity_before_scatter() {
    use super::super::super::agg_state::ResolvedScatterCol;
    use arrow::datatypes::DataType;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: true,
    }];
    let spec = ScatterSpec::build(&aggs);
    let base = WorkerKeyState::<u64>::directory_bytes(2048, 1);
    let routes = 2048 * size_of::<usize>() + size_of::<u8>() + size_of::<u16>() + size_of::<u32>();
    let block = 2 * (size_of::<u64>() + size_of::<i64>()) + 4 * size_of::<PartitionScatter<u64>>();
    for (nullable, available) in [
        (false, block - 1),
        (true, block + 63),
        (false, block),
        (true, block + 64),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + routes + available));
        let mut worker = WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan)
            .expect("directories");
        worker.block_records[0] = 2;
        let mut work = SegmentWorkBufs::default();
        let cols = [ResolvedScatterCol::I64 {
            vals: vec![42],
            valid: vec![u8::from(!nullable)],
            has_nulls: nullable,
        }];
        let p = plan.partition_for_hash(1u64.hash_fixed());
        let original = worker.scatter_parts[p].cols.as_ptr();
        worker.scatter_fixed_slice_with_cols(
            &[1],
            RowSelection::Dense,
            0,
            ResolvedSegment {
                cols: &cols,
                agg_to_col: &spec.agg_to_col,
            },
            &mut work,
        );
        let result = worker.take_oom_err();
        let part = &worker.scatter_parts[p];
        if available < block + 64 * usize::from(nullable) {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(part.allocated_bytes(), 0);
            assert_eq!(worker.completed_scatter_parts[p].capacity(), 0);
            assert_eq!(pool.reserved(), base + routes);
        } else {
            result.expect("exact fit");
            assert_eq!(part.keys, [1]);
            assert_eq!(part.cols[0].is_valid(0), !nullable);
            assert_eq!(
                pool.reserved(),
                worker.allocated_bytes() + work.allocated_bytes()
            );
        }
        assert_eq!(part.cols.as_ptr(), original);
        assert_eq!(cols[0].is_valid(0), !nullable);
        drop((worker, work));
        assert_eq!(pool.reserved(), 0);
    }
}

/// Wide bank selection must admit replacement storage while old routes remain live.
#[test]
fn wide_scatter_scratch_refuses_before_bank_replacement() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    let plan = PartitionPlan::with_bits(11);
    let spec = ScatterSpec::build(&[]);
    let base = WorkerKeyState::<u32>::directory_bytes(2048, 0);
    let limit = base + 2048 * size_of::<usize>() + 16 * 7;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let mut worker =
        WorkerKeyState::<u32>::new_with_plan(&[], &spec, Some(&pool), plan).expect("worker");
    let mut work = SegmentWorkBufs::default();
    assert!(worker.prepare_scatter_routes(&mut work, 8));
    assert!(!worker.prepare_scatter_routes(&mut work, 16));
    assert_eq!(work.bank_rows.capacity(), 8);
    assert_eq!(pool.reserved(), base + work.allocated_bytes());
    assert!(matches!(
        worker.take_oom_err(),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(work);
    drop(worker);
    assert_eq!(pool.reserved(), 0);
}

/// Scatters one 3-row empty-string `SUM` segment into `worker`'s wide
/// `FixedPlusStr` empty-string lane and verifies segment accounting.
fn run_wide_empty_string_scatter_ingest(
    worker: &mut super::super::WorkerState,
    tracked: &mut TrackedReservation,
    aggs: &[AggKind],
    spec: &ScatterSpec,
    pool: &Arc<dyn MemoryPool>,
    plan: PartitionPlan,
) {
    use super::super::super::{
        german_str::{BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry},
        ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState},
        vector::{DecodedSegment, DictValuesCache, VortexColumn},
    };
    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::{
        array::{arrays::PrimitiveArray, validity::Validity},
        buffer::Buffer,
    };

    let WorkerState::FixedPlusStr(fps) = worker else {
        panic!("composite worker")
    };
    let FixedPlusStrLane::U64 { empty_str, .. } = &mut fps.lane else {
        panic!("narrow lane")
    };
    WorkerKeyState::empty_lane(empty_str, aggs, spec, Some(pool), plan)
        .expect("empty lane")
        .enter_scatter_mode();
    let mut bufs = SegmentScratchBufs {
        u64_keys: vec![1, 2, 3],
        str_keys: vec![(GermanStr::from_inline(b""), 0); 3],
        ..Default::default()
    };
    let seg = DecodedSegment {
        columns: vec![VortexColumn::Primitive {
            array: PrimitiveArray::new(Buffer::from(vec![1_i64, 2, 3]), Validity::NonNullable),
            validity: vortex::mask::Mask::new_true(3),
            offset: 0,
            len: 3,
        }],
        len: 3,
    };
    let mut scratch = WorkerScratch {
        shared_dicts: &SharedBorrowedDictRegistry::new(pool, false),
        local_dicts: &mut Vec::new(),
        arena: &mut StrArena::new(),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        dict_cache: &mut DictValuesCache::default(),
        shared_eval: None,
        ctx: &mut vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty()),
    };
    fps.ingest_batched(&seg, aggs, spec, &mut scratch, &mut bufs)
        .expect("payload scatter");
    worker.take_oom_err().expect("scatter admitted");
    let retained = worker.allocated_bytes();
    worker
        .reconcile_scatter_preadmit(tracked, retained + bufs.unreserved_bytes(), false)
        .expect("segment accounting");
    assert_eq!(pool.reserved(), retained + bufs.allocated_bytes());
}

/// Transfers `worker` into merge partitions and verifies exact live backing
/// and merge-admission reservation accounting.
fn assert_wide_empty_string_merge_transfer(
    mut worker: super::super::WorkerState,
    mut tracked: TrackedReservation,
    layout: &super::super::super::key_layout::KeyLayout,
    aggs: &[AggKind],
    pool: &Arc<dyn MemoryPool>,
    (plan, limit): (PartitionPlan, usize),
) {
    use super::super::super::{
        assemble_ingest_partitions,
        memory::IngestReservationPool,
        merge::MergeAdmission,
        partitions::{FixedPlusStrPartitions, IngestPartitions},
    };

    worker
        .reconcile_scatter_preadmit(&mut tracked, worker.allocated_bytes(), true)
        .expect("final worker accounting");
    let mut ingest = IngestReservationPool::with_capacity(pool, 4).expect("directory");
    ingest.push_worker(tracked);
    worker.take_scatter_reservations(&ingest).expect("transfer");
    let mut data = assemble_ingest_partitions(
        vec![worker],
        layout,
        aggs,
        &StrStore::new(&[], &[]),
        plan.num_partitions(),
        pool,
        &ingest,
    )
    .expect("assembly");
    let IngestPartitions::FixedPlusStr {
        lanes: FixedPlusStrPartitions::U64 { main, empty_str },
        ..
    } = &mut data
    else {
        panic!("narrow partitions")
    };
    let mut live = size_of_val(main.as_ref())
        + size_of_val(empty_str.as_ref())
        + ingest.capacity() * size_of::<TrackedReservation>();
    let mut rows = 0;
    for slot in empty_str.iter_mut() {
        let input = slot.get_mut().expect("exclusive").as_ref().expect("input");
        live += input.scattered.capacity() * size_of::<PartitionScatter<u64>>();
        for block in &input.scattered {
            rows += block.keys.len();
            live += block.allocated_bytes() + size_of_val(block.cols.as_slice());
        }
    }
    assert_eq!(rows, 3);
    assert_eq!(pool.reserved(), live);
    // Leave exactly 1 KiB so the grant takes half the remaining headroom.
    let peer = MemoryConsumer::new("peer").register(pool);
    peer.try_grow(limit - live - 1024).expect("peer allocation");
    let admission = MergeAdmission::acquire(&mut data, aggs, None, pool, 1).expect("merge");
    assert_eq!(pool.reserved(), limit - 512);
    drop((admission, peer));
    assert_eq!(pool.reserved(), live);
}

/// Empty strings route SUM payloads through a separate lane whose scratch
/// must retire before its blocks and the two slot directories enter merge.
#[test]
fn wide_empty_string_scatter_transfers_only_live_backing() {
    use super::super::super::{ingest::WorkerState, key_layout::KeyLayout};
    use arrow::datatypes::{DataType, Field};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(11);
    let limit = 16 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let layout = KeyLayout::choose(&[
        (0, Arc::new(Field::new("id", DataType::Int64, false))),
        (1, Arc::new(Field::new("key", DataType::Utf8, false))),
    ]);
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let spec = ScatterSpec::build(&aggs);
    let mut worker =
        WorkerState::new_with_plan(&layout, &aggs, &spec, None, Some(&pool), plan).expect("worker");
    let mut tracked = TrackedReservation::new("worker", &pool);
    run_wide_empty_string_scatter_ingest(&mut worker, &mut tracked, &aggs, &spec, &pool, plan);
    assert_wide_empty_string_merge_transfer(worker, tracked, &layout, &aggs, &pool, (plan, limit));
    assert_eq!(pool.reserved(), 0);
}

/// Wide-fanout scatter keeps initial per-worker allocation bounded to ~2 MiB
/// across 2,048 partitions and doubles progressively up to the full block cap.
#[test]
fn wide_progressive_scatter_blocks_bound_initial_footprint_and_ramp_to_full() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(11);
    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw_pool);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let mut worker = WorkerKeyState::<u64>::new_with_plan_and_depot(
        &aggs,
        &spec,
        Some(&pool),
        Some(Arc::clone(&depot)),
        plan,
    )
    .expect("wide worker")
    .with_l2_max_entries(0);

    let dir_bytes = worker.allocated_bytes();
    let mut stage = IngestSwwcRunStage::from_state(&mut worker).expect("swwc stage");
    for p in 0..plan.num_partitions() {
        stage.push_run(p as u64, p as u64, 1, &mut worker);
    }
    stage.flush(&mut worker);
    worker.take_oom_err().expect("flush admitted");
    assert_eq!(worker.scatter_credit, 0);
    assert_eq!(pool.reserved(), worker.allocated_bytes());

    // Initial active scatter payload across all 2,048 partitions stays near ~2 MiB
    // (vs ~72 MiB if every partition eagerly allocated a 36 KiB block).
    let active_payload = worker.allocated_bytes() - dir_bytes;
    assert!(
        active_payload <= (4 << 20),
        "wide 2,048-partition first-touch footprint must stay compact, got {active_payload} B"
    );

    // Pushing runs into partition 0 ramps block capacities monotonically up to full cap.
    let full_cap = worker.block_records[1];
    let total_runs = full_cap * 3;
    let keys: Vec<u64> = (0..total_runs as u64).collect();
    let lens = vec![1u16; total_runs];
    worker.push_scatter_rle_burst(0, &keys, &lens);
    worker.take_oom_err().expect("ramp admitted");
    assert_eq!(worker.scatter_credit, 0);
    assert_eq!(pool.reserved(), worker.allocated_bytes());

    let caps: Vec<usize> = worker.completed_scatter_parts[0]
        .iter()
        .map(|b| b.keys.len())
        .collect();
    assert!(
        caps.len() >= 6,
        "expected geometric ramp blocks, got {caps:?}"
    );
    assert!(caps[0] < full_cap);
    assert_eq!(*caps.last().expect("non-empty"), full_cap);
    for pair in caps.windows(2) {
        assert!(
            pair[0] <= pair[1],
            "block sizes must be monotonic: {caps:?}"
        );
    }

    drop(worker);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

/// Batched payload scatter and SWWC flush leave zero leaked credit on normal
/// completion and immediately release remaining credit on cancellation.
#[test]
fn batched_scatter_rollover_settles_credit_on_completion_and_cancel() {
    use super::super::super::agg_state::ResolvedScatterCol;
    use arrow::datatypes::DataType;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(11);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: true,
    }];
    let spec = ScatterSpec::build(&aggs);
    let cancel = CancellationToken::new();
    let mut worker = WorkerKeyState::<u128>::new_with_plan(&aggs, &spec, Some(&pool), plan)
        .expect("worker")
        .with_cancel(cancel.clone())
        .with_l2_max_entries(0);

    let rows = 4_096usize;
    let keys: Vec<u128> = (0..rows as u128).collect();
    let cols = [ResolvedScatterCol::I64 {
        vals: (0..i64::try_from(rows).expect("rows fits i64")).collect(),
        valid: (0..rows).map(|i| u8::from(i % 7 != 0)).collect(),
        has_nulls: true,
    }];
    let mut work = SegmentWorkBufs::default();
    let hashes = worker.scatter_fixed_slice_with_cols(
        &keys,
        RowSelection::Dense,
        0,
        ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        },
        &mut work,
    );
    assert_eq!(hashes, rows);
    worker.take_oom_err().expect("single-pass wide scatter");
    assert_eq!(worker.scatter_credit, 0);
    assert_eq!(
        pool.reserved(),
        worker.allocated_bytes() + work.allocated_bytes()
    );

    // Cancelling before a rollover batch releases all pre-admitted credit immediately.
    let reserved_before = pool.reserved();
    cancel.cancel();
    let extra_keys: Vec<u128> = (rows as u128..(rows * 2) as u128).collect();
    let _ = worker.scatter_fixed_slice_with_cols(
        &extra_keys,
        RowSelection::Dense,
        0,
        ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        },
        &mut work,
    );
    assert_eq!(worker.scatter_credit, 0);
    assert_eq!(pool.reserved(), reserved_before);
    assert!(matches!(
        worker.take_oom_err(),
        Err(DataFusionError::Execution(msg)) if msg == "query cancelled"
    ));

    drop((work, worker));
    assert_eq!(pool.reserved(), 0);
}

/// Sums all streamed counts across every partition of `finished`.
fn total_streamed_counts<K: GroupKey>(
    finished: &FinishedWorkerParts<K>,
    num_parts: usize,
    aggs: &[AggKind],
) -> u64 {
    let mut total = 0u64;
    for p in 0..num_parts {
        finished
            .stream_partition_counts(p, aggs, None, |_, c| total += c)
            .expect("stream counts");
    }
    total
}

/// Ingests one primitive-code `FixedPlusStr` test segment into `(main, empty_str)`.
fn ingest_test_fps_dict_segment(
    main: &mut WorkerKeyState<super::super::super::key_layout::CompactFixed64StrKey>,
    empty_str: &mut Option<Box<WorkerKeyState<u64>>>,
    pool: &Arc<dyn MemoryPool>,
    (aggs, spec): (&[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    (values, codes, fixed): (&vortex::array::ArrayRef, Vec<u32>, &[u64]),
) {
    use super::super::super::vector::DictCodes;
    use super::super::fixed::{DictSlice, LazyEmptyLane, ingest_fixed_plus_str_dict_count_only};
    use vortex::array::{arrays::PrimitiveArray, validity::Validity};
    use vortex::buffer::Buffer;

    let len = codes.len();
    let dict_codes = DictCodes::Primitive(PrimitiveArray::new(
        Buffer::from(codes),
        Validity::NonNullable,
    ));
    ingest_fixed_plus_str_dict_count_only(
        main,
        LazyEmptyLane {
            state: empty_str,
            pool: Some(pool),
            scatter_spec: spec,
        },
        DictSlice {
            codes: &dict_codes,
            codes_validity: &vortex::mask::Mask::new_true(len),
            values,
            offset: 0,
            len,
        },
        aggs,
        scratch,
        fixed,
    )
    .expect("dict ingest");
}

/// `FixedPlusStr` count-only dictionary ingestion keeps `empty_str` unallocated
/// when no `""` rows occur, uses SWWC for scattered `main`, collapses repeated
/// `(fixed, code)` runs, and shares `main`'s depot once `""` rows arrive.
#[test]
fn fixed_plus_str_count_only_keeps_empty_lane_lazy_and_collapses_code_runs() {
    use super::super::super::{
        german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry},
        key_layout::CompactFixed64StrKey,
        vector::DictValuesCache,
    };
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    use vortex::array::{IntoArray as _, arrays::VarBinViewArray};

    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (depot, pool) = RegionDepot::for_pool(raw_pool);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let plan = PartitionPlan::with_bits(4);
    let mut main = WorkerKeyState::<CompactFixed64StrKey>::new_with_plan_and_depot(
        &aggs,
        &spec,
        Some(&pool),
        Some(Arc::clone(&depot)),
        plan,
    )
    .expect("main lane")
    .with_l2_max_entries(0);
    let mut empty_str: Option<Box<WorkerKeyState<u64>>> = None;

    let values = VarBinViewArray::from_iter_str(["", "alpha", "beta"]).into_array();
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut dict_cache = DictValuesCache::new(&pool);
    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    {
        let mut scratch = WorkerScratch {
            shared_dicts: &shared_dicts,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            dict_cache: &mut dict_cache,
            shared_eval: None,
            ctx: &mut ctx,
        };
        ingest_test_fps_dict_segment(
            &mut main,
            &mut empty_str,
            &pool,
            (&aggs, &spec),
            &mut scratch,
            (&values, vec![1, 1, 1, 2, 2, 1], &[10, 10, 10, 10, 10, 20]),
        );
        assert!(empty_str.is_none());
        assert_eq!(main.total_scattered_entries(), 3);

        ingest_test_fps_dict_segment(
            &mut main,
            &mut empty_str,
            &pool,
            (&aggs, &spec),
            &mut scratch,
            (&values, vec![0, 0, 0, 1], &[42, 42, 42, 20]),
        );
    }
    let es = empty_str.as_ref().expect("empty_str initialized lazily");
    assert!(Arc::ptr_eq(
        es.depot.as_ref().expect("es depot"),
        main.depot.as_ref().expect("main depot")
    ));
    let finished_main = main.finish(0, &aggs).expect("finish main");
    let finished_es = empty_str.expect("es").finish(0, &aggs).expect("finish es");
    assert_eq!(
        total_streamed_counts(&finished_main, plan.num_partitions(), &aggs),
        7
    );
    assert_eq!(
        total_streamed_counts(&finished_es, plan.num_partitions(), &aggs),
        3
    );
    drop((finished_main, finished_es, shared_dicts, dict_cache));
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

/// Collects `count` distinct `u64` keys whose `hash_fixed()` routes to `target_part`.
fn keys_for_partition(plan: PartitionPlan, target_part: usize, count: usize) -> Vec<u64> {
    let mut keys = Vec::with_capacity(count);
    let mut candidate = 0u64;
    while keys.len() < count {
        if plan.partition_for_hash(candidate.hash_fixed()) == target_part {
            keys.push(candidate);
        }
        candidate += 1;
    }
    keys
}

/// Cross-partition spill drains `completed_scatter_parts` across all partitions
/// while retaining active second-stage blocks; subsequent distinct scalar appends
/// must honor the preserved admitted logical limit, never grow backing vectors
/// without reservation, and settle all charges to `0` on cancellation/drop.
#[test]
fn cross_partition_spill_preserves_active_block_limit_and_scalar_admission() {
    use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let dir_bytes = WorkerKeyState::<u64>::directory_bytes(plan.num_partitions(), spec.cols.len());
    let pool_limit = dir_bytes
        + crate::oracle::vortex_engine::ingest::spill::spill_store_base_bytes(
            plan.num_partitions(),
        )
        + (5 << 20);
    let raw_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
    let (depot, pool) = RegionDepot::for_pool(raw_pool);
    let disk_manager = DiskManagerBuilder::default()
        .with_mode(DiskManagerMode::OsTmpDirectory)
        .build()
        .expect("disk manager");
    let cancel = CancellationToken::new();
    let mut worker = WorkerKeyState::<u64>::new_with_plan_and_depot(
        &aggs,
        &spec,
        Some(&pool),
        Some(Arc::clone(&depot)),
        plan,
    )
    .expect("wide worker")
    .with_disk_manager(Arc::new(disk_manager))
    .with_cancel(cancel.clone())
    .with_l2_max_entries(0);

    let (p0, p1) = (0usize, 1usize);
    let stage0_limit = worker.block_records_for_index(0, true);
    let stage1_limit = worker.block_records_for_index(1, true);
    assert!(stage1_limit > stage0_limit);

    let p0_keys = keys_for_partition(plan, p0, stage0_limit + stage1_limit + 8);
    let arena = StrArena::new();
    let store = StrStore::single(&[], arena.as_slice());
    let partial_stage1 = stage0_limit + 10;
    for &k in &p0_keys[..stage0_limit + partial_stage1] {
        worker.scatter_count_only_row(k, k.hash_fixed(), &store);
    }
    worker.take_oom_err().expect("p0 stage1 setup");
    assert_eq!(worker.completed_scatter_parts[p0].len(), 1);
    assert_eq!(worker.active_block_limit(p0, true), stage1_limit);

    let mut next_p1 = 1u64;
    while worker.spilled_records() == 0 {
        let burst: Vec<u64> = (next_p1..next_p1 + 32).collect();
        next_p1 += 32;
        worker.push_scatter_rle_burst(p1, &burst, &[1u16; 32]);
        worker.take_oom_err().expect("p1 spill burst");
    }
    assert!(worker.completed_scatter_parts[p0].is_empty());
    assert_eq!(worker.scatter_parts[p0].keys.len(), partial_stage1);
    assert_eq!(worker.active_block_limit(p0, true), stage1_limit);

    assert_post_spill_scalar_appends_and_cancel(
        &mut worker,
        (&p0_keys, stage0_limit, partial_stage1, stage1_limit),
        (&aggs, &arena, &store),
        (&pool, pool_limit, &cancel),
    );
    drop(worker);
    depot.trim();
    assert_eq!(pool.reserved(), 0);
}

/// Verifies distinct scalar appends after cross-partition spill stay within the
/// admitted backing capacity, roll cleanly at `stage1_limit`, and honor cancel.
fn assert_post_spill_scalar_appends_and_cancel(
    worker: &mut WorkerKeyState<u64>,
    (p0_keys, stage0_limit, partial_stage1, stage1_limit): (&[u64], usize, usize, usize),
    (aggs, arena, store): (&[AggKind], &StrArena, &StrStore<'_>),
    (pool, pool_limit, cancel): (&Arc<dyn MemoryPool>, usize, &CancellationToken),
) {
    let p0 = 0usize;
    let keys_cap_before = worker.scatter_parts[p0].keys.capacity();
    let rle_cap_before = worker.scatter_parts[p0].run_lens.capacity();
    let cursor = stage0_limit + partial_stage1;
    for (i, &k) in p0_keys[cursor..stage0_limit + stage1_limit]
        .iter()
        .enumerate()
    {
        match i % 3 {
            0 => worker.scatter_count_only_row(k, k.hash_fixed(), store),
            1 => worker.ingest_count_only_run(k, k.hash_fixed(), 2, aggs, &[], arena),
            _ => worker.ingest_count_run(k, k.hash_fixed(), 3, aggs, &[], arena),
        }
    }
    worker.take_oom_err().expect("fill remaining stage1 slots");
    assert_eq!(worker.scatter_parts[p0].keys.len(), stage1_limit);
    assert_eq!(worker.scatter_parts[p0].keys.capacity(), keys_cap_before);
    assert_eq!(worker.scatter_parts[p0].run_lens.capacity(), rle_cap_before);

    let rollover_key = p0_keys[stage0_limit + stage1_limit];
    worker.scatter_count_only_row(rollover_key, rollover_key.hash_fixed(), store);
    worker.take_oom_err().expect("post-spill rollover admitted");
    assert_eq!(worker.scatter_parts[p0].keys.len(), 1);
    assert!(worker.scatter_parts[p0].keys.len() <= worker.scatter_parts[p0].keys.capacity());
    assert!(
        worker.scatter_parts[p0].run_lens.len() <= worker.scatter_parts[p0].run_lens.capacity()
    );
    assert!(pool.reserved() <= pool_limit);

    let next_limit = worker.active_block_limit(p0, true);
    let cancel_keys = keys_for_partition(worker.partition_plan(), p0, next_limit + 2);
    for &k in &cancel_keys[1..next_limit] {
        worker.scatter_count_only_row(k, k.hash_fixed(), store);
    }
    worker.take_oom_err().expect("fill before cancel");
    assert_eq!(worker.scatter_parts[p0].keys.len(), next_limit);
    let cap_at_cancel = worker.scatter_parts[p0].keys.capacity();
    let reserved_before_cancel = pool.reserved();

    cancel.cancel();
    let blocked_key = cancel_keys[next_limit];
    worker.ingest_count_run(blocked_key, blocked_key.hash_fixed(), 1, aggs, &[], arena);
    assert_eq!(worker.scatter_parts[p0].keys.len(), next_limit);
    assert_eq!(worker.scatter_parts[p0].keys.capacity(), cap_at_cancel);
    assert_eq!(pool.reserved(), reserved_before_cancel);
    assert!(matches!(
        worker.take_oom_err(),
        Err(DataFusionError::Execution(msg)) if msg == "query cancelled"
    ));
}

/// Failed wide-route speculation must not retain partial scratch or reservation
/// bytes that starve the smaller `block_records`-sized fallback.
#[test]
fn speculative_wide_route_refusal_does_not_starve_fallback() {
    use arrow::datatypes::DataType;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let spec = ScatterSpec::build(&aggs);
    let base = WorkerKeyState::<u128>::directory_bytes(plan.num_partitions(), spec.cols.len());
    let grant_over_base = 26_000usize;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(base + grant_over_base));
    let mut worker = WorkerKeyState::<u128>::new_with_plan(&aggs, &spec, Some(&pool), plan)
        .expect("worker")
        .with_l2_max_entries(0);
    let records = worker.block_records[0];
    assert_eq!(records, 1_362);

    let mut work = SegmentWorkBufs::default();
    assert!(!worker.try_prepare_wide_routes(&mut work, 8_192));
    assert_eq!(work.allocated_bytes(), 0);
    assert_eq!(pool.reserved(), base);
    assert!(worker.take_oom_err().is_ok());

    let expected_fallback_bytes = plan.num_partitions() * size_of::<usize>() + records * 7;
    assert_eq!(expected_fallback_bytes, 25_918);
    assert!(worker.prepare_scatter_routes(&mut work, records));
    assert_eq!(work.allocated_bytes(), expected_fallback_bytes);
    assert_eq!(pool.reserved(), base + expected_fallback_bytes);
    worker.take_oom_err().expect("fallback routes fit cleanly");
    drop((work, worker));
    assert_eq!(pool.reserved(), 0);

    assert_e2e_wide_fallback_under_tight_grant(plan, &aggs, &spec, grant_over_base, 25_918);
}

/// Verifies `scatter_fixed_slice_with_cols` succeeds on 8,192 rows across
/// 2,048 warmed partitions when only 26,000 B of pool headroom remains.
fn assert_e2e_wide_fallback_under_tight_grant(
    plan: PartitionPlan,
    aggs: &[AggKind],
    spec: &ScatterSpec,
    grant_bytes: usize,
    expected_fallback_bytes: usize,
) {
    use super::super::super::agg_state::ResolvedScatterCol;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let e2e_limit = 16 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(e2e_limit));
    let mut worker = WorkerKeyState::<u128>::new_with_plan(aggs, spec, Some(&pool), plan)
        .expect("e2e worker")
        .with_l2_max_entries(0);

    let mut per_part = vec![None::<u128>; plan.num_partitions()];
    let (mut found, mut cand) = (0usize, 0u128);
    while found < plan.num_partitions() {
        let p = plan.partition_for_hash(cand.hash_fixed());
        if per_part[p].is_none() {
            per_part[p] = Some(cand);
            found += 1;
        }
        cand += 1;
    }
    let warm_keys: Vec<u128> = per_part.into_iter().map(Option::unwrap).collect();
    let warm_cols = [ResolvedScatterCol::I64 {
        vals: vec![1i64; warm_keys.len()],
        valid: Vec::new(),
        has_nulls: false,
    }];
    let mut warm_work = SegmentWorkBufs::default();
    let _ = worker.scatter_fixed_slice_with_cols(
        &warm_keys,
        RowSelection::Dense,
        0,
        ResolvedSegment {
            cols: &warm_cols,
            agg_to_col: &spec.agg_to_col,
        },
        &mut warm_work,
    );
    worker.take_oom_err().expect("warm scatter");
    drop(warm_work);

    let sibling = MemoryConsumer::new("sibling_pin").register(&pool);
    let pin_bytes = e2e_limit - pool.reserved() - grant_bytes;
    sibling.try_grow(pin_bytes).expect("pin headroom");
    assert_eq!(e2e_limit - pool.reserved(), grant_bytes);

    let mut keys_8192 = Vec::with_capacity(8_192);
    for _ in 0..4 {
        keys_8192.extend_from_slice(&warm_keys);
    }
    let cols_8192 = [ResolvedScatterCol::I64 {
        vals: vec![5i64; 8_192],
        valid: Vec::new(),
        has_nulls: false,
    }];
    let mut fresh_work = SegmentWorkBufs::default();
    let hashes = worker.scatter_fixed_slice_with_cols(
        &keys_8192,
        RowSelection::Dense,
        0,
        ResolvedSegment {
            cols: &cols_8192,
            agg_to_col: &spec.agg_to_col,
        },
        &mut fresh_work,
    );
    assert_eq!(hashes, 8_192);
    worker.take_oom_err().expect("fallback scatter must fit");
    assert_eq!(worker.total_scattered_entries(), warm_keys.len() + 8_192);
    assert_eq!(fresh_work.allocated_bytes(), expected_fallback_bytes);
    assert_eq!(
        pool.reserved(),
        pin_bytes + worker.allocated_bytes() + fresh_work.allocated_bytes()
    );
    drop((fresh_work, worker, sibling));
    assert_eq!(pool.reserved(), 0);
}

/// Skewed wide-fanout segments (`max_cnt > block_records`) reuse their
/// single-pass precomputed partition indices across chunks without re-hashing.
#[test]
fn wide_skew_scatter_reuses_single_pass_routes_without_rehashing() {
    use arrow::datatypes::DataType;

    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let spec = ScatterSpec::build(&aggs);

    let hot_k0 = 0u128;
    let hot_part = plan.partition_for_hash(hot_k0.hash_fixed());
    let hot_k1 = (1u128..1_000_000)
        .find(|&k| plan.partition_for_hash(k.hash_fixed()) == hot_part)
        .expect("second hot key");
    let cold_k = (1u128..1_000_000)
        .find(|&k| plan.partition_for_hash(k.hash_fixed()) != hot_part)
        .expect("cold key");

    for use_selected in [false, true] {
        assert_wide_skew_scatter_mode(plan, &aggs, &spec, (hot_k0, hot_k1, cold_k), use_selected);
    }
}

/// Exercises skewed wide-fanout scatter under either dense or selected rows and
/// verifies single-pass route reuse, exact payload sums, and zero settlement.
fn assert_wide_skew_scatter_mode(
    plan: PartitionPlan,
    aggs: &[AggKind],
    spec: &ScatterSpec,
    (hot_k0, hot_k1, cold_k): (u128, u128, u128),
    use_selected: bool,
) {
    use super::super::super::agg_state::{ResolvedScatterCol, TypedScatterCol};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut worker = WorkerKeyState::<u128>::new_with_plan(aggs, spec, Some(&pool), plan)
        .expect("worker")
        .with_l2_max_entries(0);
    let rows = worker.block_records[0] * 2 + 123;
    let keys: Vec<u128> = (0..rows)
        .map(|i| match (i % 5 == 0, i % 2 == 0) {
            (true, _) => cold_k,
            (false, true) => hot_k0,
            (false, false) => hot_k1,
        })
        .collect();
    let selected: Vec<u32> = (0..rows)
        .map(|i| u32::try_from(i * 2 + 1).expect("row fits u32"))
        .collect();
    let col_len = if use_selected { rows * 2 + 2 } else { rows };
    let vals: Vec<i64> = (0..col_len)
        .map(|i| i64::try_from(i + 1).expect("val fits i64"))
        .collect();
    let cols = [ResolvedScatterCol::I64 {
        vals: vals.clone(),
        valid: Vec::new(),
        has_nulls: false,
    }];
    let selection = if use_selected {
        RowSelection::Selected(&selected)
    } else {
        RowSelection::Dense
    };

    let mut work = SegmentWorkBufs::default();
    let hashes = worker.scatter_fixed_slice_with_cols(
        &keys,
        selection,
        0,
        ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        },
        &mut work,
    );
    worker.take_oom_err().expect("skew wide scatter");
    assert_eq!(hashes, rows);
    assert_eq!(work.part_indices_u16.len(), rows);
    assert_eq!(worker.total_scattered_entries(), rows);
    assert_eq!(
        pool.reserved(),
        worker.allocated_bytes() + work.allocated_bytes()
    );

    let expected_sum: i64 = (0..rows)
        .map(|i| {
            vals[if use_selected {
                selected[i] as usize
            } else {
                i
            }]
        })
        .sum();
    let finished = worker.finish(0, aggs).expect("finish");
    let (mut actual_rows, mut actual_sum) = (0usize, 0i64);
    for block in finished.scattered.iter().flatten() {
        actual_rows += block.keys.len();
        assert!(
            matches!(block.cols[0], TypedScatterCol::I64(_)),
            "expected i64 scatter col"
        );
        actual_sum += (0..block.cols[0].len())
            .map(|row| {
                block.cols[0]
                    .get_i64(row)
                    .expect("non-null i64 scatter value")
            })
            .sum::<i64>();
    }
    assert_eq!(actual_rows, rows);
    assert_eq!(actual_sum, expected_sum);
    drop((finished, work));
    assert_eq!(pool.reserved(), 0);
}

impl<K: super::GroupKey> WorkerKeyState<K> {
    /// Exhaustive `O(num_partitions)` heap-byte walk used solely as a
    /// `debug_assert_eq!` oracle verifying [`Self::allocated_bytes`].
    pub(super) fn exhaustive_allocated_bytes(&self) -> usize {
        let l2 = self.l2_table.allocation_size()
            + self.l2_keys.capacity() * size_of::<K>()
            + self.l2_hashes.capacity() * size_of::<u64>()
            + self.l2_accs.capacity() * size_of::<AccSlot>();
        let flushed: usize = self
            .flushed_parts
            .iter()
            .map(|v| {
                v.capacity() * size_of::<FlushedPart<K>>()
                    + v.iter().map(FlushedPart::allocated_bytes).sum::<usize>()
            })
            .sum();
        let completed_scatter: usize = self
            .completed_scatter_parts
            .iter()
            .map(|v| {
                v.capacity() * size_of::<PartitionScatter<K>>()
                    + v.iter()
                        .map(|block| block.allocated_bytes() + size_of_val(block.cols.as_slice()))
                        .sum::<usize>()
            })
            .sum();
        let active_scatter: usize = self
            .scatter_parts
            .iter()
            .map(PartitionScatter::allocated_bytes)
            .sum();
        let swwc_heap_bytes = self
            .swwc_heap
            .as_ref()
            .map_or(0, super::SwwcHeapScratch::allocated_bytes);
        let count_front_bytes = self.count_front.as_ref().map_or(
            0,
            super::super::super::key_layout::CountFront::allocated_bytes,
        );
        let null_side = self
            .null_acc
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<AccSlot>());
        l2.saturating_add(Self::directory_bytes(
            self.scatter_parts.capacity(),
            self.scatter_parts[0].cols.len(),
        ))
        .saturating_add(flushed)
        .saturating_add(completed_scatter)
        .saturating_add(active_scatter)
        .saturating_add(swwc_heap_bytes)
        .saturating_add(count_front_bytes)
        .saturating_add(null_side)
    }
}

/// Verifies `create_worker_execution_session` attaches an isolated worker-local
/// `PcoScratchPool` under a generous query pool, releases 100% of pooled
/// workspaces and reservation bytes on drop, leaves the base session untouched,
/// and falls back to an unpooled session without error when the pool is tight.
#[test]
fn worker_execution_session_attaches_and_releases_pco_scratch_pool() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;
    use vortex::array::VortexSessionExecute as _;
    use vortex::encodings::pco::PcoScratchPool;
    use vortex::session::SessionExt as _;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let _enter = rt.enter();
    let base = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    assert!(
        base.get_opt::<PcoScratchPool>().is_none(),
        "base session must never hold a process-global PcoScratchPool"
    );

    let generous: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let (res, worker_session) =
        super::super::create_worker_execution_session(&base, &generous, "test_worker_pco_generous");
    assert!(res.is_some());
    assert!(generous.reserved() > 0);
    assert!(base.get_opt::<PcoScratchPool>().is_none());
    let weak = worker_session
        .get_opt::<PcoScratchPool>()
        .expect("generous pool must attach worker-local PcoScratchPool")
        .downgrade();
    let ctx = worker_session.create_execution_ctx();
    drop(worker_session);
    assert!(
        weak.upgrade().is_some(),
        "ExecutionCtx keeps worker-local PcoScratchPool live"
    );
    drop(ctx);
    assert!(
        weak.upgrade().is_none(),
        "dropping worker ExecutionCtx must release 100% of PcoScratchPool"
    );
    drop(res);
    assert_eq!(generous.reserved(), 0);

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let (tight_res, tight_session) =
        super::super::create_worker_execution_session(&base, &tight, "test_worker_pco_tight");
    assert!(tight_res.is_none());
    assert!(tight_session.get_opt::<PcoScratchPool>().is_none());
    assert_eq!(tight.reserved(), 0);
}

/// Verifies `WorkerKeyState::allocated_bytes` runs in `O(1)` (zero directory
/// visits) and stays bit-exact with `exhaustive_allocated_bytes` across L2
/// flush, scatter rollovers, nullable validity initialization, and disk spill.
#[test]
fn worker_incremental_allocated_bytes_matches_exhaustive_across_mutations() {
    use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(11);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let dm = Arc::new(
        DiskManagerBuilder::default()
            .with_mode(DiskManagerMode::OsTmpDirectory)
            .build()
            .expect("disk manager"),
    );
    let mut worker = WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan)
        .expect("worker")
        .with_disk_manager(dm);

    ACCOUNTING_VISITS.set(0);
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );
    assert_eq!(ACCOUNTING_VISITS.get(), 0);

    worker.ingest_fixed_count_star_l2(&[10, 20, 30, 10, 40], &aggs);
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );

    worker.enter_scatter_mode();
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );

    let runs = worker.block_records[1];
    worker.push_scatter_rle_burst(0, &vec![7; runs], &vec![1; runs]);
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );
    worker.push_scatter_rle_burst(0, &[8, 9], &[2, 3]);
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );
    worker.push_scatter_keys_burst(5, &[100, 101, 102]);
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );

    let freed = worker.spill_completed_blocks();
    assert!(freed > 0);
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );
    assert_eq!(
        ACCOUNTING_VISITS.get(),
        0,
        "O(1) allocated_bytes must never walk the 2,048-partition directories"
    );
}

/// Ingests `keys` through the production fixed-width count-only entry point.
fn ingest_u64_count_keys_for_test(
    worker: &mut WorkerKeyState<u64>,
    keys: &[u64],
    aggs: &[AggKind],
    spec: &ScatterSpec,
    pool: &Arc<dyn MemoryPool>,
) {
    use super::super::super::{
        agg_state::RowSelection,
        german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry},
        ingest::SegmentScratchBufs,
        vector::{DecodedSegment, DictValuesCache},
    };
    use datafusion::common::hash_utils::LocalByteHasher;

    let seg = DecodedSegment {
        columns: Vec::new(),
        len: keys.len(),
    };
    let mut bufs = SegmentScratchBufs::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut dict_cache = DictValuesCache::default();
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, false);
    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let mut scratch = WorkerScratch {
        shared_dicts: &shared_dicts,
        local_dicts: &mut local_dicts,
        arena: &mut arena,
        hasher: &hasher,
        dict_cache: &mut dict_cache,
        shared_eval: None,
        ctx: &mut ctx,
    };
    super::super::fixed::ingest_fixed_slice_into_worker(
        worker,
        keys,
        RowSelection::Dense,
        (&seg, aggs, spec),
        &mut scratch,
        &mut bufs,
    )
    .expect("ingest fixed slice");
}

/// Verifies `CountFront` folds repeated non-contiguous keys on both the direct
/// (`<= 256` partitions) and wide heap-SWWC (`> 256` partitions) scatter paths,
/// preserving exact group counts and O(1) `allocated_bytes` accounting.
#[test]
fn count_front_folds_repeated_keys_and_matches_exact_accounting() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::collections::HashMap;
    use std::sync::Arc;

    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);

    for bits in [6u8, 10u8] {
        let plan = PartitionPlan::with_bits(bits);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let mut worker =
            WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan).expect("worker");
        worker.enter_scatter_mode();

        // Interleave 64 hot keys across 200 rounds so consecutive RLE cannot
        // collapse them, exercising `CountFront` two-home pre-aggregation.
        let mut keys = Vec::with_capacity(64 * 200);
        for _ in 0..200 {
            for k in 1u64..=64 {
                keys.push(k);
            }
        }
        ingest_u64_count_keys_for_test(&mut worker, &keys, &aggs, &spec, &pool);
        assert_eq!(
            worker.allocated_bytes(),
            worker.exhaustive_allocated_bytes()
        );
        worker.take_oom_err().expect("scatter admitted");

        assert!(
            worker
                .count_front
                .as_ref()
                .is_some_and(|f| f.allocated_bytes() > 0)
        );

        worker.flush_l2_to_parts(false);
        assert_eq!(
            worker.allocated_bytes(),
            worker.exhaustive_allocated_bytes()
        );
        worker.take_oom_err().expect("drain admitted");
        assert!(
            worker.total_scattered_entries() <= 128,
            "12,800 interleaved rows must collapse via CountFront (bits={bits}, got {})",
            worker.total_scattered_entries()
        );
        assert_eq!(
            worker.count_front.as_ref().map_or(
                0,
                super::super::super::key_layout::CountFront::allocated_bytes
            ),
            0,
            "CountFront slot array must be released on drain"
        );

        let finished = worker.finish(0, &aggs).expect("finish");
        let mut totals: HashMap<u64, u64> = HashMap::new();
        for part in finished.scattered {
            for block in part {
                for (&k, &rl) in block.keys.iter().zip(block.run_lens.iter()) {
                    *totals.entry(k).or_insert(0) += u64::from(rl);
                }
            }
        }
        assert_eq!(totals.len(), 64);
        for k in 1u64..=64 {
            assert_eq!(totals.get(&k).copied(), Some(200));
        }
    }
}

/// Verifies `CountFront` switches to adaptive bypass on a high-cardinality
/// unique stream, releases its slot array back to `scatter_res`, and preserves
/// every single key across evictions, drain, and bypassed emissions.
#[test]
fn count_front_switches_to_bypass_on_unique_stream_and_releases_memory() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::collections::HashSet;
    use std::sync::Arc;

    let plan = PartitionPlan::with_bits(6);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut worker =
        WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan).expect("worker");
    worker.enter_scatter_mode();

    let total_keys = 32_768usize;
    let keys: Vec<u64> = (1..=total_keys as u64).collect();
    ingest_u64_count_keys_for_test(&mut worker, &keys, &aggs, &spec, &pool);
    worker.take_oom_err().expect("unique scatter admitted");
    assert_eq!(
        worker.allocated_bytes(),
        worker.exhaustive_allocated_bytes()
    );
    assert_eq!(
        worker.count_front.as_ref().map_or(
            0,
            super::super::super::key_layout::CountFront::allocated_bytes
        ),
        0,
        "unique stream must trigger adaptive bypass and release CountFront memory"
    );

    let finished = worker.finish(0, &aggs).expect("finish");
    let mut seen = HashSet::with_capacity(total_keys);
    let mut total_count = 0u64;
    for part in finished.scattered {
        for block in part {
            for (&k, &rl) in block.keys.iter().zip(block.run_lens.iter()) {
                assert!(seen.insert(k), "duplicate key {k} emitted for unique input");
                total_count += u64::from(rl);
            }
        }
    }
    assert_eq!(seen.len(), total_keys);
    assert_eq!(total_count, total_keys as u64);
}

/// Verifies `CountFront` bypasses compressed `OnPair` keys so re-decoding never
/// misses them, and silently falls back to bypass under tight memory headroom.
#[test]
fn count_front_bypasses_compressed_keys_and_tight_memory() {
    use super::super::super::german_str::{
        GermanStr, HashedGermanStr, StrComparisonScratch, StrStore,
    };
    use super::super::super::key_layout::{CountFront, CountFrontOutcome};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::sync::Arc;

    let mut front = CountFront::<HashedGermanStr>::with_capacity(64);
    let store = StrStore::single(&[], &[]);
    let mut cmp = StrComparisonScratch::default();
    let compressed = HashedGermanStr {
        str: GermanStr::from_compressed_dict_entry(b"compressed_tok", 0, 0),
        hash: 0x1234_5678_9abc_def0,
    };
    let outcome = front
        .probe_or_evict(compressed, compressed.hash, 1, &store, &mut cmp)
        .expect("compressed key probe");
    assert!(
        matches!(outcome, CountFrontOutcome::Bypass),
        "compressed OnPair keys must bypass CountFront so redecode sees every instance"
    );

    // Tight memory pool: enough for worker directory + 1 scatter block, too small
    // for `CountFront` (`avail / 4` < minimum 64 slots) — must bypass without OOM.
    let plan = PartitionPlan::with_bits(4);
    let aggs = [AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let dir_probe = WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, None, plan).expect("probe");
    let tight_limit = dir_probe.allocated_bytes() + 8192;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
    let mut worker =
        WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan).expect("worker");
    worker.enter_scatter_mode();
    ingest_u64_count_keys_for_test(&mut worker, &[1, 2, 3, 1, 2], &aggs, &spec, &pool);
    worker.take_oom_err().expect("tight memory bypass succeeds");
    assert_eq!(
        worker
            .count_front
            .as_ref()
            .map_or(0, CountFront::allocated_bytes),
        0
    );
    let finished = worker.finish(0, &aggs).expect("finish");
    let count: u64 = finished
        .scattered
        .iter()
        .flatten()
        .flat_map(|b| &b.run_lens)
        .copied()
        .map(u64::from)
        .sum();
    assert_eq!(count, 5);
}

mod batch3b_regressions {
    use super::super::super::super::{
        AggregateOutputMode,
        german_str::{BYTE_HASHER_SEED, BorrowedDict, GermanStr, SharedBorrowedDictRegistry},
        key_layout::{CompactFixed64StrKey, CountFront, FixedKeySchema, StrKeySchema},
        memory::IngestReservationPool,
        merge::{
            MergeAdmission, MergeContext, MergeRunRequest, aggregate_output_partition,
            execute_merge_partition_with_max_groups,
        },
        partitions::{IngestOutput, IngestPartitions, PartitionInput},
        top_k::{BorrowedSortVal, TopKSortCol, TopKSpec},
    };
    use super::super::super::spill::{
        FRAME_INDEX_INIT_CAP, SPILL_IO_BUF_BYTES, spill_store_base_bytes,
    };
    use super::*;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use vortex::array::{IntoArray as _, arrays::VarBinViewArray};

    /// Creates a `CountStar` worker with a 64-slot `CountFront` budget and optional disk manager.
    fn new_front_worker(
        plan: PartitionPlan,
        limit: usize,
        with_disk: bool,
    ) -> (
        Arc<dyn MemoryPool>,
        WorkerKeyState<u64>,
        [AggKind; 1],
        ScatterSpec,
    ) {
        let aggs = [AggKind::CountStar];
        let spec = ScatterSpec::build(&aggs);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let mut worker =
            WorkerKeyState::<u64>::new_with_plan(&aggs, &spec, Some(&pool), plan).expect("worker");
        if with_disk {
            let dm = DiskManagerBuilder::default()
                .with_mode(DiskManagerMode::OsTmpDirectory)
                .build()
                .expect("disk manager");
            worker = worker.with_disk_manager(Arc::new(dm));
        }
        worker.l2_budget_bytes = CountFront::<u64>::required_bytes(64) * 2;
        assert!(worker.l2_max_entries > 0);
        (pool, worker, aggs, spec)
    }

    /// Returns the live `CountFront` byte allocation on `worker`.
    fn front_bytes(worker: &WorkerKeyState<u64>) -> usize {
        worker
            .count_front
            .as_ref()
            .map_or(0, CountFront::allocated_bytes)
    }

    /// Seeds `blocks` full RLE scatter blocks into `part` and returns total seeded rows.
    fn seed_rle_blocks(
        worker: &mut WorkerKeyState<u64>,
        plan: PartitionPlan,
        part: usize,
        blocks: usize,
    ) -> usize {
        worker.enter_scatter_mode();
        let cap = worker.block_records[1];
        let seed = vec![keys_for_partition(plan, part, 1)[0]; cap];
        let ones = vec![1u16; cap];
        for _ in 0..blocks {
            worker.push_scatter_rle_burst(part, &seed, &ones);
        }
        worker.take_oom_err().expect("seed blocks");
        blocks * cap
    }

    /// Asserts exact pre-seal, post-seal, streamed count, and post-drop zero reservations.
    fn assert_spill_settled(
        worker: WorkerKeyState<u64>,
        pool: &Arc<dyn MemoryPool>,
        pressure: TrackedReservation,
        aggs: &[AggKind],
        expected_spill: usize,
        expected_rows: u64,
    ) {
        let plan = worker.partition_plan();
        assert_eq!(front_bytes(&worker), 0);
        assert_eq!(
            worker.scatter_preadmit_bytes(),
            worker.allocated_bytes() + expected_spill
        );
        assert_eq!(
            pool.reserved(),
            pressure.reserved() + worker.scatter_preadmit_bytes()
        );
        let finished = worker.finish(0, aggs).expect("finish");
        assert!(finished.spill.is_some());
        assert_eq!(
            pool.reserved(),
            pressure.reserved() + (expected_spill - SPILL_IO_BUF_BYTES)
        );
        assert_eq!(
            total_streamed_counts(&finished, plan.num_partitions(), aggs),
            expected_rows
        );
        drop((finished, pressure));
        assert_eq!(pool.reserved(), 0);
    }

    /// Forces first spill during `drain_count_front` and checks exact reservations.
    fn assert_first_spill_during_drain() {
        let (plan, limit) = (PartitionPlan::with_bits(6), 4 << 20);
        let (pool, mut worker, aggs, spec) = new_front_worker(plan, limit, true);
        let seeded = seed_rle_blocks(&mut worker, plan, 0, 7);
        assert_eq!(worker.spilled_records(), 0);
        let front_keys: Vec<u64> = (1..=4usize)
            .flat_map(|p| std::iter::repeat_n(keys_for_partition(plan, p, 1)[0], 4))
            .collect();
        ingest_u64_count_keys_for_test(&mut worker, &front_keys, &aggs, &spec, &pool);
        worker.take_oom_err().expect("front ingest");
        assert_eq!(worker.spilled_records(), 0);
        assert_eq!(front_bytes(&worker), CountFront::<u64>::required_bytes(64));

        let expected_spill = spill_store_base_bytes(plan.num_partitions())
            + FRAME_INDEX_INIT_CAP * size_of::<(u64, u32)>();
        let mut pressure = TrackedReservation::new("sibling", &pool);
        pressure
            .sync_exact(limit - pool.reserved() - (expected_spill + 40_000))
            .expect("pressure");
        worker.drain_count_front();
        worker.take_oom_err().expect("drain spill admitted");
        assert!(worker.spilled_records() > 0);
        assert_spill_settled(
            worker,
            &pool,
            pressure,
            &aggs,
            expected_spill,
            (seeded + front_keys.len()) as u64,
        );
    }

    /// Forces `frame_index` growth (`128 -> 256`) during adaptive bypass drain.
    fn assert_frame_index_growth_during_bypass() {
        let (plan, limit) = (PartitionPlan::with_bits(8), 8 << 20);
        let (pool, mut worker, aggs, spec) = new_front_worker(plan, limit, true);
        let seed_128: Vec<u64> = (0..FRAME_INDEX_INIT_CAP)
            .map(|p| keys_for_partition(plan, p, 1)[0])
            .collect();
        worker.ingest_fixed_count_star_l2(&seed_128, &aggs);
        worker.flush_l2_to_parts(true);
        assert!(worker.spill_completed_blocks() > 0);
        let growth = FRAME_INDEX_INIT_CAP * size_of::<(u64, u32)>();
        assert_eq!(
            worker
                .spill_store
                .as_ref()
                .expect("spill")
                .next_offset_growth_bytes(0),
            growth
        );

        let seeded = seed_rle_blocks(&mut worker, plan, 1, 32);
        let spilled_before = worker.spilled_records();
        let mut pressure = TrackedReservation::new("sibling", &pool);
        pressure
            .sync_exact(limit - pool.reserved() - 32_000)
            .expect("pressure");

        let mut stream: Vec<u64> = (2..64usize)
            .map(|slot| {
                (0u64..10_000_000)
                    .find(|&k| {
                        let h = k.hash_fixed();
                        plan.partition_for_hash(h) == slot && (h >> 58) as usize == slot
                    })
                    .expect("slot key")
            })
            .collect();
        stream.extend(
            (0u64..10_000_000)
                .filter(|&k| {
                    let h = k.hash_fixed();
                    plan.partition_for_hash(h) == 0 && (h >> 58) == 0
                })
                .take(130),
        );
        ingest_u64_count_keys_for_test(&mut worker, &stream, &aggs, &spec, &pool);
        worker.take_oom_err().expect("bypass drain admitted");
        assert!(worker.spilled_records() > spilled_before);
        assert_eq!(
            worker
                .spill_store
                .as_ref()
                .expect("spill")
                .next_offset_growth_bytes(0),
            0
        );
        let expected_spill = spill_store_base_bytes(plan.num_partitions()) + growth * 2;
        assert_spill_settled(
            worker,
            &pool,
            pressure,
            &aggs,
            expected_spill,
            (seed_128.len() + seeded + stream.len()) as u64,
        );
    }

    /// Regression for P1 #1: `drain_count_front` preserves spill reservations
    /// across first spill, bypass frame-index growth, cancellation, and OOM.
    #[test]
    fn count_front_drain_preserves_spill_reservations() {
        assert_first_spill_during_drain();
        assert_frame_index_growth_during_bypass();
        let plan = PartitionPlan::with_bits(4);
        let drain_keys: Vec<u64> = (0..8usize)
            .map(|p| keys_for_partition(plan, p, 1)[0])
            .collect();
        for is_cancel in [true, false] {
            let limit = 1 << 20;
            let (pool, worker, aggs, spec) = new_front_worker(plan, limit, false);
            let cancel = CancellationToken::new();
            let mut worker = worker.with_cancel(cancel.clone());
            worker.enter_scatter_mode();
            ingest_u64_count_keys_for_test(&mut worker, &drain_keys, &aggs, &spec, &pool);
            assert!(front_bytes(&worker) > 0);
            let mut pressure = TrackedReservation::new("sibling", &pool);
            if is_cancel {
                cancel.cancel();
            } else {
                pressure
                    .sync_exact(limit - pool.reserved() - 1024)
                    .expect("pressure");
            }
            worker.drain_count_front();
            let Err(err) = worker.finish(0, &aggs) else {
                panic!("expected drain error");
            };
            if is_cancel {
                assert!(matches!(err, DataFusionError::Execution(m) if m == "query cancelled"));
            } else {
                assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            }
            drop(pressure);
            assert_eq!(pool.reserved(), 0);
        }
    }

    /// Collects `(string_key, count)` pairs from `batches` into a sorted map.
    fn collect_str_counts(batches: &[arrow::record_batch::RecordBatch]) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        for b in batches {
            let strs = b
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("s");
            let cnts = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("n");
            for r in 0..b.num_rows() {
                out.insert(strs.value(r).to_owned(), cnts.value(r));
            }
        }
        out
    }

    /// Runs worker L2/scatter ingest and final merge for one colliding 128-bit
    /// fingerprint key triplet `(a0, b1, a1)` and asserts exact separation.
    fn assert_fp128_worker_and_merge_separates<K: GroupKey>(
        (a0, b1, a1): (K, K, K),
        dicts: &[BorrowedDict],
        ctx: &MergeContext<'_>,
        pool: &Arc<dyn MemoryPool>,
    ) {
        let (plan, arena) = (PartitionPlan::with_bits(4), StrArena::new());
        let h = a0.hash_key(ctx.store, ctx.hasher);
        assert_eq!(b1.hash_key(ctx.store, ctx.hasher), h);
        assert_eq!(a1.hash_key(ctx.store, ctx.hasher), h);
        let mut w =
            WorkerKeyState::<K>::new_with_plan(ctx.aggs, ctx.scatter_spec, Some(pool), plan)
                .expect("collision worker");
        w.ingest_count_run(a0, h, 3, ctx.aggs, dicts, &arena);
        w.ingest_count_run(b1, h, 5, ctx.aggs, dicts, &arena);
        w.enter_scatter_mode();
        w.ingest_count_run(a1, h, 7, ctx.aggs, dicts, &arena);
        w.ingest_count_run(b1, h, 2, ctx.aggs, dicts, &arena);
        let mut fin = w.finish(0, ctx.aggs).expect("finish");
        let p = plan.partition_for_hash(h);
        let inp = PartitionInput {
            flushed: std::mem::take(&mut fin.flushed[p]),
            scattered: std::mem::take(&mut fin.scattered[p]),
            ..Default::default()
        };
        let s_schema = StrKeySchema {
            proj_col: 0,
            data_type: DataType::Utf8,
            nullable: true,
        };
        let to_str = |k: Option<K>| {
            k.and_then(GroupKey::output_string)
                .unwrap_or(GermanStr::NULL)
        };
        let mut tracked = TrackedReservation::new("fp128_collision_merge", pool);
        let batches = execute_merge_partition_with_max_groups(
            inp,
            ctx,
            &mut tracked,
            64,
            &|k, _| BorrowedSortVal::German(to_str(k)),
            &|ks| {
                let raw: Vec<_> = ks.iter().copied().map(to_str).collect();
                Ok(vec![s_schema.decode_keys(&raw, ctx.store)?])
            },
        )
        .expect("final merge");
        let got = collect_str_counts(&batches);
        assert_eq!(got.len(), 2);
        assert_eq!(got.get("alpha_merge_collision"), Some(&10));
        assert_eq!(got.get("bravo_merge_collision"), Some(&7));
        drop((batches, tracked, fin));
    }

    /// Verifies exact group separation across worker scatter and final merge
    /// for `HashedGermanStr`, `CompactFixed64StrKey`, and `(u128, HashedGermanStr)`
    /// when unequal strings across two dictionaries share identical 128-bit fps.
    #[test]
    fn fp128_cross_dict_collision_separates_groups_in_worker_and_final_merge() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let reg = SharedBorrowedDictRegistry::new(&pool, false);
        let mut vx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let d0 = VarBinViewArray::from_iter_str(["alpha_merge_collision"]).into_array();
        let d1 = VarBinViewArray::from_iter_str(["bravo_merge_collision", "alpha_merge_collision"])
            .into_array();
        let (slot0, _) = reg.get_or_decode_varbinview(&d0, &mut vx).expect("d0");
        let (slot1, _) = reg.get_or_decode_varbinview(&d1, &mut vx).expect("d1");
        let frozen = reg.freeze().expect("freeze");
        let d = frozen.as_slice();
        let (store, aggs) = (StrStore::new(d, &[]), [AggKind::CountStar]);
        let (spec, hasher) = (
            ScatterSpec::build(&aggs),
            LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        );
        let ingest_res = IngestReservationPool::default();
        let schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, true),
            Field::new("n", DataType::Int64, false),
        ]));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &schema,
            ingest_res: &ingest_res,
        };
        let (fp_lo, fp_hi) = (0xfeed_face_dead_beef_u64, 0x9988_7766_5544_3322_u64);
        let a0 = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot0, 0, fp_hi), fp_lo);
        let b1 = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot1, 0, fp_hi), fp_lo);
        let a1 = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot1, 1, fp_hi), fp_lo);
        let c64 = |h: HashedGermanStr| CompactFixed64StrKey::new(42, h.str, h.hash);
        let wide = ((42u128, a0), (42u128, b1), (42u128, a1));
        assert_fp128_worker_and_merge_separates((a0, b1, a1), d, &ctx, &pool);
        assert_fp128_worker_and_merge_separates((c64(a0), c64(b1), c64(a1)), d, &ctx, &pool);
        assert_fp128_worker_and_merge_separates(wide, d, &ctx, &pool);
        drop(frozen);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies `run_merge_parts` shares ONE stripe-wide `StreamingTopK` heap
    /// across multiple packed merge batches in one stripe.
    #[test]
    fn stripe_wide_streaming_topk_reuses_one_heap_across_multiple_batches() {
        let (plan, aggs) = (PartitionPlan::with_bits(3), [AggKind::CountStar]);
        let spec = ScatterSpec::build(&aggs);
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("n", DataType::Int64, false),
        ]));
        let top_k = TopKSpec {
            limit: 3,
            sort_cols: Arc::from([
                TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: false,
                },
            ]),
        };
        let parts: Box<[_]> = (0..plan.num_partitions())
            .map(|p| {
                let keys = keys_for_partition(plan, p, 250);
                let accs = (0..keys.len())
                    .map(|i| AccSlot {
                        lo: (p as u64 + 1) * 1_000 + i as u64,
                        hi: 0,
                    })
                    .collect();
                Mutex::new(Some(PartitionInput {
                    flushed: vec![FlushedPart {
                        keys,
                        accs,
                        depot: None,
                    }],
                    ..Default::default()
                }))
            })
            .collect();
        let mut data = IngestPartitions::FixedU64 {
            schema: FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("k"),
            parts,
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 10));
        let merge_grant =
            MergeAdmission::acquire(&mut data, &aggs, Some(&top_k), &pool, 1).expect("admission");
        assert!(merge_grant.batch_count() >= 3);
        let ingest = IngestOutput {
            borrowed_dicts: SharedBorrowedDictRegistry::new(&pool, false)
                .freeze()
                .expect("dicts"),
            worker_arenas: Vec::new(),
            partition_plan: plan,
            data,
            total_rows: 2_000,
            ingest_reservations: IngestReservationPool::default(),
            merge_grant,
        };
        let batches = aggregate_output_partition(MergeRunRequest {
            out_part: 0,
            num_out_parts: 1,
            ingest: &ingest,
            aggs: &aggs,
            scatter_spec: &spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: Some(&top_k),
            output_schema: &schema,
            memory_pool: &pool,
        })
        .expect("merge");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].num_rows(), 3);
        let cnts = batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        assert_eq!(cnts.values(), &[8_249, 8_248, 8_247]);
        drop((batches, ingest));
        assert_eq!(pool.reserved(), 0);
    }
}
