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
    let bytes = 2048 * (2 * size_of::<Vec<u8>>() + size_of::<PartitionScatter<u64>>());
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
