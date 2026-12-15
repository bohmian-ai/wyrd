const WAVE_S4_MATRIX_N: usize = 1_048_576;
const WAVE_S4_SEG_LEN: usize = 16_384;
const WAVE_S4_DISTINCT_KEYS: usize = 262_144;
const WAVE_S4_ROWS_PER_KEY: i64 = 4;
const WAVE_S4_TOP_K_LIMIT: usize = 25;

/// Builds one narrow `(Int64, Dict<Utf8>)` non-RLE segment with 4 interleaved
/// repetitions per key for Wave S4.
fn build_wave_s4_u64_segment(
    base_row: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
) -> crate::oracle::vortex_engine::vector::DecodedSegment {
    use crate::oracle::vortex_engine::vector::{DecodedSegment, DictCodes, VortexColumn};
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let mut uids = Vec::with_capacity(WAVE_S4_SEG_LEN);
    let mut codes = Vec::with_capacity(WAVE_S4_SEG_LEN);
    for r in 0..WAVE_S4_SEG_LEN {
        let key_id = (base_row + r) % WAVE_S4_DISTINCT_KEYS;
        uids.push(i64::try_from(key_id).expect("fits i64"));
        codes.push(u32::try_from((key_id * 37) % dict_len).expect("u32"));
    }
    DecodedSegment {
        columns: vec![
            VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(uids), Validity::NonNullable),
                validity: Mask::new_true(WAVE_S4_SEG_LEN),
                offset: 0,
                len: WAVE_S4_SEG_LEN,
            },
            VortexColumn::Dict {
                codes: DictCodes::Primitive(PrimitiveArray::new(
                    Buffer::from(codes),
                    Validity::NonNullable,
                )),
                codes_validity: Mask::new_true(WAVE_S4_SEG_LEN),
                values: dict_values.clone(),
                compacted: None,
                offset: 0,
                len: WAVE_S4_SEG_LEN,
            },
        ],
        len: WAVE_S4_SEG_LEN,
    }
}

/// Builds one wide `(nullable Int64, Int32, Dict<Utf8>)` non-RLE segment with
/// 4 interleaved repetitions per key for Wave S4.
fn build_wave_s4_u128_segment(
    base_row: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
) -> crate::oracle::vortex_engine::vector::DecodedSegment {
    use crate::oracle::vortex_engine::vector::{DecodedSegment, DictCodes, VortexColumn};
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let mut uids = Vec::with_capacity(WAVE_S4_SEG_LEN);
    let mut regions = Vec::with_capacity(WAVE_S4_SEG_LEN);
    let mut codes = Vec::with_capacity(WAVE_S4_SEG_LEN);
    for r in 0..WAVE_S4_SEG_LEN {
        let key_id = (base_row + r) % WAVE_S4_DISTINCT_KEYS;
        uids.push(i64::try_from(key_id).expect("fits i64"));
        regions.push(i32::try_from(key_id % 1024).expect("fits i32"));
        codes.push(u32::try_from((key_id * 37) % dict_len).expect("u32"));
    }
    DecodedSegment {
        columns: vec![
            VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(uids), Validity::AllValid),
                validity: Mask::new_true(WAVE_S4_SEG_LEN),
                offset: 0,
                len: WAVE_S4_SEG_LEN,
            },
            VortexColumn::Primitive {
                array: PrimitiveArray::new(Buffer::from(regions), Validity::NonNullable),
                validity: Mask::new_true(WAVE_S4_SEG_LEN),
                offset: 0,
                len: WAVE_S4_SEG_LEN,
            },
            VortexColumn::Dict {
                codes: DictCodes::Primitive(PrimitiveArray::new(
                    Buffer::from(codes),
                    Validity::NonNullable,
                )),
                codes_validity: Mask::new_true(WAVE_S4_SEG_LEN),
                values: dict_values.clone(),
                compacted: None,
                offset: 0,
                len: WAVE_S4_SEG_LEN,
            },
        ],
        len: WAVE_S4_SEG_LEN,
    }
}

/// Runs multi-worker narrow `u64` Wave S4 ingest, asserting zero arena bytes copied.
///
/// # Panics
///
/// Panics if ingest fails or any worker copies bytes into its string arena.
fn run_wave_s4_u64_ingest(
    label: &str,
    workers: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    u64_layout: &KeyLayout,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
) -> (
    Vec<PartitionSlot<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>>,
    Vec<Vec<u8>>,
) {
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::vector::{DictValuesCache, WorkerScratch};

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let segs_per_worker = (WAVE_S4_MATRIX_N / WAVE_S4_SEG_LEN) / workers;
    let worker_results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref) = (&aggs, &scatter_spec);
                let dict_vals = dict_values.clone();
                scope.spawn(move || {
                    let mut ws = WorkerState::new_with_pool(
                        u64_layout,
                        aggs_ref,
                        scatter_ref,
                        None,
                        Some(&pool),
                    );
                    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
                        Vec::new(),
                        StrArena::new(),
                        DictValuesCache::default(),
                        SegmentScratchBufs::default(),
                    );
                    let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let mut vx_ctx =
                        vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                    {
                        let mut scratch = WorkerScratch {
                            shared_dicts,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &worker_hasher,
                            dict_cache: &mut dict_cache,
                            shared_eval: None,
                            ctx: &mut vx_ctx,
                        };
                        for ls in 0..segs_per_worker {
                            let base_row = (w * segs_per_worker + ls) * WAVE_S4_SEG_LEN;
                            let seg = build_wave_s4_u64_segment(base_row, &dict_vals, dict_len);
                            ws.ingest_segment(&seg, aggs_ref, scatter_ref, &mut scratch, &mut bufs)
                                .expect("s4 u64 ingest");
                        }
                    }
                    ws.flush_l2();
                    let WorkerState::FixedPlusStr(fps) = ws else {
                        panic!("expected FixedPlusStr");
                    };
                    let FixedPlusStrLane::U64 { main, .. } = fps.lane else {
                        panic!("expected U64 lane");
                    };
                    let finished = main
                        .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                        .expect("finish");
                    let arena_vec = arena.into_vec();
                    assert!(
                        arena_vec.is_empty(),
                        "{label}: dict-encoded FixedPlusStr must copy 0 bytes to worker arena"
                    );
                    (finished, arena_vec)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    collect_worker_partitions::<CompactFixed64StrKey>(worker_results)
}

/// Validates Wave S4 narrow `u64` output batches and maintains a local Top-K
/// candidate vector, returning `(group_count, row_sum)`.
///
/// # Panics
///
/// Panics if any string payload or group count disagrees with expected truth.
fn verify_wave_s4_u64_batches(
    label: &str,
    batches: &[RecordBatch],
    dict_strings: &[String],
    limit: usize,
    local_top_k: &mut Vec<(i64, String, i64)>,
) -> (usize, i64) {
    use arrow::array::StringArray;

    let mut groups = 0usize;
    let mut rows = 0i64;
    for b in batches {
        let uids = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid col");
        let strs = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("str col");
        let cnts = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt col");
        groups += b.num_rows();
        for r in 0..b.num_rows() {
            let uid = uids.value(r);
            let expected_str =
                &dict_strings[(usize::try_from(uid).expect("uid") * 37) % dict_strings.len()];
            assert_eq!(
                strs.value(r),
                expected_str.as_str(),
                "{label}: output string mismatch for uid={uid}"
            );
            assert_eq!(
                cnts.value(r),
                WAVE_S4_ROWS_PER_KEY,
                "{label}: exact group count mismatch for uid={uid}"
            );
            rows += cnts.value(r);
            if local_top_k.len() < limit
                || (strs.value(r), uid)
                    < (local_top_k[limit - 1].1.as_str(), local_top_k[limit - 1].0)
            {
                local_top_k.push((uid, strs.value(r).to_owned(), cnts.value(r)));
                local_top_k.sort_by(|a, b| {
                    b.2.cmp(&a.2)
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.0.cmp(&b.0))
                });
                local_top_k.truncate(limit);
            }
        }
    }
    (groups, rows)
}

/// Runs one worker's slice of narrow `u64` Wave S4 partitions and returns
/// `(local_groups, local_rows, local_top_k)`.
///
/// # Panics
///
/// Panics if merge fails, `MergeTable::hashes` allocates, or batch verification fails.
fn merge_wave_s4_u64_worker_slice(
    label: &str,
    ctx: &MergeContext<'_>,
    u64_fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    part_slots: &[PartitionSlot<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>],
    dict_strings: &[String],
    pool: &Arc<dyn MemoryPool>,
) -> (usize, i64, Vec<(i64, String, i64)>) {
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;

    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut table = MergeTable::<CompactFixed64StrKey>::new(ctx.aggs);
    let mut tracked = TrackedReservation::new(label, pool);
    let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
        ctx.aggs,
        OwnerRegionShare::from_pool_headroom(pool, 1, 0).bytes(),
        None,
    )
    .expect("pool fits");
    let (mut local_groups, mut local_rows, mut local_top_k) = (0usize, 0i64, Vec::new());
    for slot in part_slots {
        let inp = slot
            .lock()
            .expect("slot lock")
            .take()
            .expect("partition present");
        let batches = execute_merge_partition_inner(
            inp,
            ctx,
            &mut tracked,
            MergeWorkerState {
                output: None,
                scratch: &mut scratch,
                reusable_table: &mut table,
                max_groups,
                radix_shift: PartitionPlan::default_plan().radix_shift(),
                cancel: None,
            },
            (
                &|k_opt, ci| compact_fps_sort_val(u64_fps_schema, k_opt, ci),
                &|ks| compact_fps_decode_keys(u64_fps_schema, ks, ctx.store),
            ),
        )
        .expect("s4 u64 merge");
        assert_eq!(table.hashes.capacity(), 0);
        let (g, r) = verify_wave_s4_u64_batches(
            label,
            &batches,
            dict_strings,
            WAVE_S4_TOP_K_LIMIT,
            &mut local_top_k,
        );
        local_groups += g;
        local_rows += r;
    }
    drop((table, scratch, tracked));
    (local_groups, local_rows, local_top_k)
}

/// Runs multi-worker narrow `u64` Wave S4 merge and returns
/// `(total_groups, total_rows, top_k_candidates)`.
///
/// # Panics
///
/// Panics if merge fails, `MergeTable::hashes` allocates, or row parity fails.
fn run_wave_s4_u64_merge(
    label: &str,
    workers: usize,
    u64_fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    part_slots: &[PartitionSlot<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>],
    store: &StrStore<'_>,
    dict_strings: &[String],
    pool: &Arc<dyn MemoryPool>,
) -> (usize, i64, Vec<(i64, String, i64)>) {
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let ingest_res = IngestReservationPool::default();
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let parts_per_worker = part_slots.len() / workers;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref, ingest_ref, schema_ref) =
                    (&aggs, &scatter_spec, &ingest_res, &output_schema);
                let slice = &part_slots[w * parts_per_worker..(w + 1) * parts_per_worker];
                scope.spawn(move || {
                    let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let ctx = MergeContext {
                        aggs: aggs_ref,
                        scatter_spec: scatter_ref,
                        mode: AggregateOutputMode::Final,
                        having: &[],
                        top_k: None,
                        num_key_cols: 2,
                        arrow_rows: false,
                        store,
                        hasher: &merge_hasher,
                        output_schema: schema_ref,
                        ingest_res: ingest_ref,
                    };
                    merge_wave_s4_u64_worker_slice(
                        &format!("wave_s4_{label}_m{w}"),
                        &ctx,
                        u64_fps_schema,
                        slice,
                        dict_strings,
                        &pool,
                    )
                })
            })
            .collect();
        let (mut g, mut r, mut top) = (0usize, 0i64, Vec::new());
        for h in handles {
            let (lg, lr, mut lt) = h.join().expect("s4 u64 merge join");
            g += lg;
            r += lr;
            top.append(&mut lt);
        }
        (g, r, top)
    })
}

/// Runs one narrow `u64` Wave S4 matrix case and verifies zero `StrStore::eq`,
/// zero hashing, zero arena copies, Top-K lexical tie-break, and pool drain.
///
/// # Panics
///
/// Panics if any invariant fails.
fn assert_wave_s4_u64_case(
    label: &str,
    dict_values: &vortex::array::ArrayRef,
    workers: usize,
    u64_layout: &KeyLayout,
    dict_strings: &[String],
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    let KeyLayout::FixedPlusStr(u64_fps_schema) = u64_layout else {
        panic!("expected narrow FixedPlusStr layout");
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    reset_merge_scatter_metrics();
    let (part_slots, worker_arenas) = run_wave_s4_u64_ingest(
        label,
        workers,
        dict_values,
        dict_strings.len(),
        u64_layout,
        &shared_dicts,
        &pool,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u64 dicts");
    let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
    let (total_groups, total_rows, mut top_k_candidates) = run_wave_s4_u64_merge(
        label,
        workers,
        u64_fps_schema,
        &part_slots,
        &store,
        dict_strings,
        &pool,
    );
    top_k_candidates.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    top_k_candidates.truncate(WAVE_S4_TOP_K_LIMIT);
    assert_eq!(top_k_candidates.len(), WAVE_S4_TOP_K_LIMIT);
    assert_eq!(top_k_candidates[0].1, dict_strings[0], "{label}: top-K tie");
    let snap = merge_scatter_metrics_snapshot();
    assert_eq!(total_groups, WAVE_S4_DISTINCT_KEYS, "{label}: groups");
    assert_eq!(usize::try_from(total_rows).expect("fits"), WAVE_S4_MATRIX_N);
    assert_eq!(snap.str_store_eq_calls, 0, "{label}: 0 StrStore::eq");
    assert_eq!(snap.merge_string_bytes_hashed, 0, "{label}: 0 hashed");
    assert_eq!(snap.string_arena_bytes_copied, 0, "{label}: 0 arena copy");
    drop(frozen_dicts);
    assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
}

/// Runs multi-worker wide `u128` Wave S4 ingest, asserting zero arena bytes copied.
///
/// # Panics
///
/// Partition slots and worker string arenas produced by wide `u128` +
/// `HashedGermanStr` ingest tests.
type WaveS4U128IngestOutput = (
    Vec<
        PartitionSlot<(
            u128,
            crate::oracle::vortex_engine::german_str::HashedGermanStr,
        )>,
    >,
    Vec<Vec<u8>>,
);

/// Panics if ingest fails or any worker copies bytes into its string arena.
fn run_wave_s4_u128_ingest(
    label: &str,
    workers: usize,
    dict_values: &vortex::array::ArrayRef,
    dict_len: usize,
    wide_layout: &KeyLayout,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
) -> WaveS4U128IngestOutput {
    use crate::oracle::vortex_engine::german_str::{HashedGermanStr, StrArena};
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::vector::{DictValuesCache, WorkerScratch};

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let segs_per_worker = (WAVE_S4_MATRIX_N / WAVE_S4_SEG_LEN) / workers;
    let worker_results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref) = (&aggs, &scatter_spec);
                let dict_vals = dict_values.clone();
                scope.spawn(move || {
                    let mut ws = WorkerState::new_with_pool(
                        wide_layout,
                        aggs_ref,
                        scatter_ref,
                        None,
                        Some(&pool),
                    );
                    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
                        Vec::new(),
                        StrArena::new(),
                        DictValuesCache::default(),
                        SegmentScratchBufs::default(),
                    );
                    let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let mut vx_ctx =
                        vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                    {
                        let mut scratch = WorkerScratch {
                            shared_dicts,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &worker_hasher,
                            dict_cache: &mut dict_cache,
                            shared_eval: None,
                            ctx: &mut vx_ctx,
                        };
                        for ls in 0..segs_per_worker {
                            let base_row = (w * segs_per_worker + ls) * WAVE_S4_SEG_LEN;
                            let seg = build_wave_s4_u128_segment(base_row, &dict_vals, dict_len);
                            ws.ingest_segment(&seg, aggs_ref, scatter_ref, &mut scratch, &mut bufs)
                                .expect("s4 u128 ingest");
                        }
                    }
                    ws.flush_l2();
                    let WorkerState::FixedPlusStr(fps) = ws else {
                        panic!("expected FixedPlusStr");
                    };
                    let FixedPlusStrLane::U128 { main, .. } = fps.lane else {
                        panic!("expected U128 lane");
                    };
                    let finished = main
                        .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                        .expect("finish");
                    let arena_vec = arena.into_vec();
                    assert!(
                        arena_vec.is_empty(),
                        "{label}: dict-encoded wide FixedPlusStr must copy 0 bytes to worker arena"
                    );
                    (finished, arena_vec)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    collect_worker_partitions::<(u128, HashedGermanStr)>(worker_results)
}

/// Validates Wave S4 wide `u128` output batches, returning `(group_count, row_sum)`.
///
/// # Panics
///
/// Panics if region, string payload, or group count disagrees with expected truth.
fn verify_wave_s4_u128_batches(
    label: &str,
    batches: &[RecordBatch],
    dict_strings: &[String],
) -> (usize, i64) {
    use arrow::array::{Int32Array, StringArray};

    let mut groups = 0usize;
    let mut rows = 0i64;
    for b in batches {
        let uids = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid col");
        let regs = b
            .column(1)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("region col");
        let strs = b
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("str col");
        let cnts = b
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt col");
        groups += b.num_rows();
        for r in 0..b.num_rows() {
            let uid = uids.value(r);
            let key_id = usize::try_from(uid).expect("uid");
            assert_eq!(regs.value(r), i32::try_from(key_id % 1024).expect("i32"));
            let expected_str = &dict_strings[(key_id * 37) % dict_strings.len()];
            assert_eq!(
                strs.value(r),
                expected_str.as_str(),
                "{label}: output string mismatch for uid={uid}"
            );
            assert_eq!(
                cnts.value(r),
                WAVE_S4_ROWS_PER_KEY,
                "{label}: exact group count mismatch for uid={uid}"
            );
            rows += cnts.value(r);
        }
    }
    (groups, rows)
}

/// Runs multi-worker wide `u128` Wave S4 merge and returns `(total_groups, total_rows)`.
///
/// # Panics
///
/// Panics if merge fails, `MergeTable::hashes` allocates, or row parity fails.
fn run_wave_s4_u128_merge(
    label: &str,
    workers: usize,
    wide_fps_schema: &crate::oracle::vortex_engine::key_layout::FixedPlusStrSchema,
    part_slots: &[PartitionSlot<(
        u128,
        crate::oracle::vortex_engine::german_str::HashedGermanStr,
    )>],
    store: &StrStore<'_>,
    dict_strings: &[String],
    pool: &Arc<dyn MemoryPool>,
) -> (usize, i64) {
    use crate::oracle::vortex_engine::german_str::HashedGermanStr;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let ingest_res = IngestReservationPool::default();
    let wide_output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("region_id", DataType::Int32, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let parts_per_worker = part_slots.len() / workers;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|w| {
                let pool = Arc::clone(pool);
                let (aggs_ref, scatter_ref, ingest_ref, schema_ref) =
                    (&aggs, &scatter_spec, &ingest_res, &wide_output_schema);
                scope.spawn(move || {
                    let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let ctx = MergeContext {
                        aggs: aggs_ref,
                        scatter_spec: scatter_ref,
                        mode: AggregateOutputMode::Final,
                        having: &[],
                        top_k: None,
                        num_key_cols: 3,
                        arrow_rows: false,
                        store,
                        hasher: &merge_hasher,
                        output_schema: schema_ref,
                        ingest_res: ingest_ref,
                    };
                    let mut scratch = MergeScratch::new(aggs_ref.len());
                    let mut table = MergeTable::<(u128, HashedGermanStr)>::new(aggs_ref);
                    let mut tracked =
                        TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                    let max_groups = owner_region_max_groups::<(u128, HashedGermanStr)>(
                        ctx.aggs,
                        OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                        None,
                    )
                    .expect("pool fits");
                    let (mut local_groups, mut local_rows) = (0usize, 0i64);
                    for lp in 0..parts_per_worker {
                        let inp = part_slots[w * parts_per_worker + lp]
                            .lock()
                            .expect("slot lock")
                            .take()
                            .expect("partition present");
                        let batches = execute_merge_partition_inner(
                            inp,
                            &ctx,
                            &mut tracked,
                            MergeWorkerState {
                                output: None,
                                scratch: &mut scratch,
                                reusable_table: &mut table,
                                max_groups,
                                radix_shift: PartitionPlan::default_plan().radix_shift(),
                                cancel: None,
                            },
                            (
                                &|k_opt, ci| wide_fps_sort_val(wide_fps_schema, k_opt, ci),
                                &|ks| wide_fps_decode_keys(wide_fps_schema, ks, store),
                            ),
                        )
                        .expect("s4 u128 merge");
                        assert_eq!(table.hashes.capacity(), 0);
                        let (g, r) = verify_wave_s4_u128_batches(label, &batches, dict_strings);
                        local_groups += g;
                        local_rows += r;
                    }
                    drop((table, scratch, tracked));
                    (local_groups, local_rows)
                })
            })
            .collect();
        let (mut g, mut r) = (0usize, 0i64);
        for h in handles {
            let (lg, lr) = h.join().expect("s4 u128 merge join");
            g += lg;
            r += lr;
        }
        (g, r)
    })
}

/// Runs one wide `u128` Wave S4 matrix case and verifies zero `StrStore::eq`,
/// zero hashing, zero arena copies, exact counts, and pool drain.
///
/// # Panics
///
/// Panics if any invariant fails.
fn assert_wave_s4_u128_case(
    label: &str,
    dict_values: &vortex::array::ArrayRef,
    workers: usize,
    wide_layout: &KeyLayout,
    dict_strings: &[String],
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    let KeyLayout::FixedPlusStr(wide_fps_schema) = wide_layout else {
        panic!("expected wide FixedPlusStr layout");
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    reset_merge_scatter_metrics();
    let (part_slots, worker_arenas) = run_wave_s4_u128_ingest(
        label,
        workers,
        dict_values,
        dict_strings.len(),
        wide_layout,
        &shared_dicts,
        &pool,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u128 dicts");
    let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
    let (total_groups, total_rows) = run_wave_s4_u128_merge(
        label,
        workers,
        wide_fps_schema,
        &part_slots,
        &store,
        dict_strings,
        &pool,
    );
    let snap = merge_scatter_metrics_snapshot();
    assert_eq!(total_groups, WAVE_S4_DISTINCT_KEYS, "{label}: groups");
    assert_eq!(usize::try_from(total_rows).expect("fits"), WAVE_S4_MATRIX_N);
    assert_eq!(snap.str_store_eq_calls, 0, "{label}: 0 StrStore::eq");
    assert_eq!(snap.merge_string_bytes_hashed, 0, "{label}: 0 hashed");
    assert_eq!(snap.string_arena_bytes_copied, 0, "{label}: 0 arena copy");
    drop(frozen_dicts);
    assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
}

/// Ingests the same 64 `(uid, dict_str)` keys across `flat_dict_arr` and
/// `front_coded_dict_arr` into a single combined `PartitionInput`.
fn ingest_wave_s4_cross_dict_pair(
    u64_layout: &KeyLayout,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
    flat_dict_arr: vortex::array::ArrayRef,
    front_coded_dict_arr: vortex::array::ArrayRef,
) -> (
    PartitionInput<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>,
    Vec<u8>,
) {
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::vector::{
        DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
    };
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut ws = WorkerState::new_with_pool(u64_layout, &aggs, &scatter_spec, None, Some(pool));
    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
        Vec::new(),
        StrArena::new(),
        DictValuesCache::default(),
        SegmentScratchBufs::default(),
    );
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut vx_ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    {
        let mut scratch = WorkerScratch {
            shared_dicts,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            dict_cache: &mut dict_cache,
            shared_eval: None,
            ctx: &mut vx_ctx,
        };
        for dict_vals in [flat_dict_arr, front_coded_dict_arr] {
            let seg_len = 64usize;
            let uids: Vec<i64> = (0..seg_len)
                .map(|i| i64::try_from(i).expect("i64"))
                .collect();
            let codes: Vec<u32> = (0..seg_len)
                .map(|i| u32::try_from(i).expect("u32"))
                .collect();
            let seg = DecodedSegment {
                columns: vec![
                    VortexColumn::Primitive {
                        array: PrimitiveArray::new(Buffer::from(uids), Validity::NonNullable),
                        validity: Mask::new_true(seg_len),
                        offset: 0,
                        len: seg_len,
                    },
                    VortexColumn::Dict {
                        codes: DictCodes::Primitive(PrimitiveArray::new(
                            Buffer::from(codes),
                            Validity::NonNullable,
                        )),
                        codes_validity: Mask::new_true(seg_len),
                        values: dict_vals,
                        compacted: None,
                        offset: 0,
                        len: seg_len,
                    },
                ],
                len: seg_len,
            };
            ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("cross-dict ingest");
        }
    }
    ws.flush_l2();
    let WorkerState::FixedPlusStr(fps) = ws else {
        panic!("expected FixedPlusStr");
    };
    let FixedPlusStrLane::U64 { main, .. } = fps.lane else {
        panic!("expected U64 lane");
    };
    let mut finished = main.finish(0, &aggs).expect("finish");
    let mut single_part = PartitionInput::<CompactFixed64StrKey>::default();
    for p in 0..finished.flushed.len() {
        single_part.flushed.append(&mut finished.flushed[p]);
        single_part.scattered.append(&mut finished.scattered[p]);
    }
    (single_part, arena.into_vec())
}

/// Verifies cross-dictionary `Fp128` exact merge (flat + front-coded dicts)
/// with exact `StrStore::eq` verification on matching cross-dictionary
/// fingerprints, zero merge hashing/arena copies, and `StreamingTopK` lexical
/// tie-breaking.
///
/// # Panics
///
/// Panics if cross-dictionary keys fail to merge, Top-K order mismatches,
/// exact verification / zero-copy counters mismatch, or pool reservations leak.
fn assert_wave_s4_cross_dict_topk(
    u64_layout: &KeyLayout,
    u64_output_schema: &Arc<Schema>,
    u64_top_k: &TopKSpec,
    dict_strings: &[String],
    flat_dict_arr: vortex::array::ArrayRef,
    front_coded_dict_arr: vortex::array::ArrayRef,
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };
    use arrow::array::StringArray;

    let KeyLayout::FixedPlusStr(u64_fps_schema) = u64_layout else {
        panic!("expected narrow FixedPlusStr layout");
    };
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    reset_merge_scatter_metrics();
    let (single_part, arena_vec) = ingest_wave_s4_cross_dict_pair(
        u64_layout,
        &shared_dicts,
        &pool,
        flat_dict_arr,
        front_coded_dict_arr,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze cross dicts");
    let worker_arenas = vec![arena_vec];
    let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: Some(u64_top_k),
        num_key_cols: 2,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: u64_output_schema,
        ingest_res: &ingest_res,
    };
    let mut tracked = TrackedReservation::new("wave_s4_cross_dict_topk", &pool);
    let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
        ctx.aggs,
        OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
        None,
    )
    .expect("pool fits");
    let batches = execute_merge_partitions_for_test(
        vec![single_part],
        &ctx,
        &mut tracked,
        max_groups,
        &|k_opt, ci| compact_fps_sort_val(u64_fps_schema, k_opt, ci),
        &|ks| compact_fps_decode_keys(u64_fps_schema, ks, &store),
    )
    .expect("cross-dict topk merge");
    let mut emitted: Vec<(i64, String, i64)> = Vec::new();
    for b in &batches {
        let uids = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let strs = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("str");
        let cnts = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        for r in 0..b.num_rows() {
            emitted.push((uids.value(r), strs.value(r).to_owned(), cnts.value(r)));
        }
    }
    assert_eq!(emitted.len(), WAVE_S4_TOP_K_LIMIT);
    for (rank, (uid, phrase, cnt)) in emitted.iter().enumerate() {
        assert_eq!(*uid, i64::try_from(rank).expect("i64"));
        assert_eq!(phrase.as_str(), dict_strings[rank].as_str());
        assert_eq!(*cnt, 2);
    }
    let snap = merge_scatter_metrics_snapshot();
    assert_eq!(snap.str_store_eq_calls, 64);
    assert_eq!(snap.merge_string_bytes_hashed, 0);
    assert_eq!(snap.string_arena_bytes_copied, 0);
    drop((tracked, frozen_dicts));
    assert_eq!(pool.reserved(), 0);
}

/// Runs positive controls proving `StrStore::eq` and `StrArena` counters are non-vacuous.
///
/// # Panics
///
/// Panics if either counter fails to increment as expected.
fn assert_wave_s4_positive_controls() {
    use crate::oracle::vortex_engine::german_str::{StrArena, StrComparisonScratch};
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };

    reset_merge_scatter_metrics();
    let mut arena = StrArena::new();
    let payload_a = b"wave_s4_positive_control_arena_string_alpha";
    let payload_b = b"wave_s4_positive_control_arena_string_bravo";
    let gs_a = GermanStr::from_bytes_in_arena(payload_a, &mut arena);
    let gs_b = GermanStr::from_bytes_in_arena(payload_b, &mut arena);
    let expected_copied = (payload_a.len() + payload_b.len()) as u64;
    assert_eq!(
        merge_scatter_metrics_snapshot().string_arena_bytes_copied,
        expected_copied,
        "positive control: StrArena copy must increment string_arena_bytes_copied"
    );
    let worker_arenas = vec![arena.into_vec()];
    let store = StrStore::new(&[], &worker_arenas);
    let mut cmp_scratch = StrComparisonScratch::default();
    assert!(
        store
            .try_eq_with_scratch(gs_a, gs_a, &mut cmp_scratch.left, &mut cmp_scratch.right)
            .expect("eq")
    );
    assert!(
        !store
            .try_eq_with_scratch(gs_a, gs_b, &mut cmp_scratch.left, &mut cmp_scratch.right)
            .expect("eq")
    );
    assert_eq!(
        merge_scatter_metrics_snapshot().str_store_eq_calls,
        2,
        "positive control: StrStore::eq must increment str_store_eq_calls"
    );
}

/// Verifies single-flight concurrent `Fp128` build and tight-pool admission refusal.
///
/// # Panics
///
/// Panics if concurrent workers build more than once, tight-pool refusal fails,
/// or reservations leak.
fn assert_wave_s4_single_flight_and_tight_pool() {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use std::sync::Barrier;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let sf_strings: Vec<String> = (0..1024usize)
        .map(|i| format!("wyrd_single_flight_fp128_entry_{i:04}"))
        .collect();
    let sf_arr = VarBinViewArray::from_iter_str(sf_strings.iter().map(String::as_str)).into_array();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);
    let mut vx_ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let (slot, decoded) = reg
        .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
        .expect("register decoded dict");
    let before_fp_reserved = pool.reserved();
    let expected_fp_bytes = sf_strings.len() * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

    let barrier = Barrier::new(4);
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (reg_ref, dec_ref, bar_ref) = (&reg, &decoded, &barrier);
                scope.spawn(move || {
                    bar_ref.wait();
                    reg_ref
                        .entry_fp128_for_decoded(slot, dec_ref)
                        .expect("single-flight entry_fp128_for_decoded")
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(reg.fp128_build_count(), 1);
    for r in &results[1..] {
        assert!(Arc::ptr_eq(&results[0], r));
    }
    assert_eq!(results[0].len(), sf_strings.len());
    assert_eq!(results[0].capacity(), sf_strings.len());
    assert_eq!(pool.reserved() - before_fp_reserved, expected_fp_bytes);
    drop((results, decoded, reg));
    assert_eq!(pool.reserved(), 0);

    let dict_bytes_only = {
        let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let probe_reg = SharedBorrowedDictRegistry::new(&probe_pool, false);
        let _ = probe_reg
            .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
            .expect("probe dict");
        let used = probe_pool.reserved();
        drop(probe_reg);
        assert_eq!(probe_pool.reserved(), 0);
        used
    };
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        dict_bytes_only + expected_fp_bytes.saturating_sub(1),
    ));
    let tight_reg = SharedBorrowedDictRegistry::new(&tight_pool, false);
    let (tight_slot, tight_decoded) = tight_reg
        .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
        .expect("register dict inside tight pool");
    let err = tight_reg
        .entry_fp128_for_decoded(tight_slot, &tight_decoded)
        .expect_err("tight pool must refuse Fp128 allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_reg.fp128_build_count(), 0);
    drop((tight_decoded, tight_reg));
    assert_eq!(tight_pool.reserved(), 0);
}

/// Builds the dict-encoded and plain-Arrow segments for `(long_str, "", NULL)`.
fn build_wave_s4_mixed_segment_pair(
    long_str: &str,
) -> (
    crate::oracle::vortex_engine::vector::DecodedSegment,
    crate::oracle::vortex_engine::vector::DecodedSegment,
) {
    use crate::oracle::vortex_engine::vector::{DecodedSegment, DictCodes, VortexColumn};
    use arrow::array::StringArray;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    let dict_vals =
        VarBinViewArray::from_iter_nullable_str([Some(long_str), Some(""), None]).into_array();
    let plain_arrow: ArrayRef = Arc::new(StringArray::from(vec![Some(long_str), Some(""), None]));
    let fixed_col = || VortexColumn::Primitive {
        array: PrimitiveArray::new(Buffer::from(vec![7i64; 3]), Validity::NonNullable),
        validity: Mask::new_true(3),
        offset: 0,
        len: 3,
    };
    let seg_dict = DecodedSegment {
        columns: vec![
            fixed_col(),
            VortexColumn::Dict {
                codes: DictCodes::Primitive(PrimitiveArray::new(
                    Buffer::from(vec![0u32, 1u32, 2u32]),
                    Validity::NonNullable,
                )),
                codes_validity: Mask::from_iter([true, true, false]),
                values: dict_vals,
                compacted: None,
                offset: 0,
                len: 3,
            },
        ],
        len: 3,
    };
    let seg_plain = DecodedSegment {
        columns: vec![
            fixed_col(),
            VortexColumn::ArrowFallback {
                array: plain_arrow,
                offset: 0,
                len: 3,
            },
        ],
        len: 3,
    };
    (seg_dict, seg_plain)
}

/// Ingests one dict-encoded segment and one plain Arrow segment containing
/// `(long_str, "", NULL)` into the `FixedPlusStr` `u64` lane, returning the
/// main partitions, empty-string partitions, and worker arena bytes.
fn ingest_wave_s4_mixed_segments(
    u64_layout: &KeyLayout,
    long_str: &str,
    shared_dicts: &crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry,
    pool: &Arc<dyn MemoryPool>,
) -> (
    Vec<PartitionInput<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey>>,
    Vec<PartitionInput<u64>>,
    Vec<u8>,
) {
    use crate::oracle::vortex_engine::german_str::StrArena;
    use crate::oracle::vortex_engine::ingest::{FixedPlusStrLane, SegmentScratchBufs, WorkerState};
    use crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey;
    use crate::oracle::vortex_engine::vector::{DictValuesCache, WorkerScratch};

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut ws = WorkerState::new_with_pool(u64_layout, &aggs, &scatter_spec, None, Some(pool));
    let (mut local_dicts, mut arena, mut dict_cache, mut bufs) = (
        Vec::new(),
        StrArena::new(),
        DictValuesCache::default(),
        SegmentScratchBufs::default(),
    );
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut vx_ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let (seg_dict, seg_plain) = build_wave_s4_mixed_segment_pair(long_str);
    {
        let mut scratch = WorkerScratch {
            shared_dicts,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            dict_cache: &mut dict_cache,
            shared_eval: None,
            ctx: &mut vx_ctx,
        };
        ws.ingest_segment(&seg_dict, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest dict seg");
        ws.ingest_segment(&seg_plain, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest plain seg");
    }
    ws.flush_l2();
    let WorkerState::FixedPlusStr(fps) = ws else {
        panic!("expected FixedPlusStr");
    };
    let FixedPlusStrLane::U64 { main, empty_str } = fps.lane else {
        panic!("expected U64 lane");
    };
    let mut fin_main = main.finish(0, &aggs).expect("finish");
    let mut fin_empty = empty_str
        .expect("empty_str")
        .finish(0, &aggs)
        .expect("finish");
    let main_inputs: Vec<PartitionInput<CompactFixed64StrKey>> = (0..fin_main.flushed.len())
        .map(|p| PartitionInput {
            flushed: std::mem::take(&mut fin_main.flushed[p]),
            scattered: std::mem::take(&mut fin_main.scattered[p]),
            ..Default::default()
        })
        .collect();
    let empty_inputs: Vec<PartitionInput<u64>> = (0..fin_empty.flushed.len())
        .map(|p| PartitionInput {
            flushed: std::mem::take(&mut fin_empty.flushed[p]),
            scattered: std::mem::take(&mut fin_empty.scattered[p]),
            ..Default::default()
        })
        .collect();
    (main_inputs, empty_inputs, arena.into_vec())
}

/// Collects sorted `(uid, Option<phrase>, count)` tuples from merged batches.
fn collect_wave_s4_mixed_rows(batches: &[RecordBatch]) -> Vec<(i64, Option<String>, i64)> {
    use arrow::array::StringArray;

    let mut rows: Vec<(i64, Option<String>, i64)> = batches
        .iter()
        .flat_map(|b| {
            let uids = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("uid");
            let strs = b
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("str");
            let cnts = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt");
            (0..b.num_rows())
                .map(|r| {
                    let s = (!strs.is_null(r)).then(|| strs.value(r).to_owned());
                    (uids.value(r), s, cnts.value(r))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    rows.sort();
    rows
}

/// Verifies mixed dictionary (`Fp128`) + plain Arrow (`VarBinView`) keys and
/// exact `NULL` vs `""` separation in the narrow `u64` `FixedPlusStr` lane.
///
/// # Panics
///
/// Panics if identical strings/NULLs fail to merge, `NULL` collides with `""`,
/// or pool reservations leak.
fn assert_wave_s4_mixed_dict_plain_null_empty(
    u64_layout: &KeyLayout,
    u64_output_schema: &Arc<Schema>,
) {
    use crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry;
    use crate::oracle::vortex_engine::key_layout::{CompactFixed64StrKey, FixedPlusStrOutputSlot};

    let KeyLayout::FixedPlusStr(u64_fps_schema) = u64_layout else {
        panic!("expected narrow FixedPlusStr layout");
    };
    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let long_str = "wyrd_mixed_dict_and_plain_long_string_payload";
    let (main_inputs, empty_inputs, arena_vec) =
        ingest_wave_s4_mixed_segments(u64_layout, long_str, &shared_dicts, &pool);
    let frozen = shared_dicts.freeze().expect("freeze mix dicts");
    let arenas = vec![arena_vec];
    let store = StrStore::new(frozen.as_slice(), &arenas);
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 2,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: u64_output_schema,
        ingest_res: &ingest_res,
    };
    let mut tracked = TrackedReservation::new("wave_s4_mixed_merge", &pool);
    let headroom = OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes();
    let mut batches = execute_merge_partitions_for_test(
        main_inputs,
        &ctx,
        &mut tracked,
        owner_region_max_groups::<CompactFixed64StrKey>(ctx.aggs, headroom, None)
            .expect("pool fits"),
        &|k_opt, ci| compact_fps_sort_val(u64_fps_schema, k_opt, ci),
        &|ks| compact_fps_decode_keys(u64_fps_schema, ks, &store),
    )
    .expect("mixed main merge");
    let mut empty_batches = execute_merge_partitions_for_test(
        empty_inputs,
        &ctx,
        &mut tracked,
        owner_region_max_groups::<u64>(ctx.aggs, headroom, None).expect("pool fits"),
        &|k_opt, ci| {
            let fixed = u128::from(k_opt.expect("non-null"));
            match u64_fps_schema.output_order[ci] {
                FixedPlusStrOutputSlot::Fixed(fi) => {
                    u64_fps_schema.fixed_schema.borrowed_sort_val(fixed, fi)
                }
                FixedPlusStrOutputSlot::Str => BorrowedSortVal::Slice(Some(b"")),
            }
        },
        &|ks| {
            let fk: Vec<u128> = ks
                .iter()
                .map(|k| u128::from(k.expect("non-null")))
                .collect();
            let sk = vec![GermanStr::EMPTY; fk.len()];
            u64_fps_schema.decode_keys(&fk, &sk, &store)
        },
    )
    .expect("mixed empty_str merge");
    batches.append(&mut empty_batches);
    assert_eq!(
        collect_wave_s4_mixed_rows(&batches),
        vec![
            (7, None, 2),
            (7, Some(String::new()), 2),
            (7, Some(long_str.to_owned()), 2),
        ]
    );
    drop((tracked, frozen));
    assert_eq!(pool.reserved(), 0, "mixed pool must drain to 0");
}

/// Runs both the narrow `u64` and wide `u128` 1M-row Wave S4 matrices across
/// flat and front-coded dictionaries and worker counts `{1, 4}`.
///
/// # Panics
///
/// Panics if any matrix case fails layout or invariant checks.
fn assert_wave_s4_u64_and_u128_matrices(
    u64_layout: &KeyLayout,
    flat_dict_arr: &vortex::array::ArrayRef,
    front_coded_dict_arr: &vortex::array::ArrayRef,
    dict_strings: &[String],
) {
    for (label, dict_values, workers) in [
        ("u64_flat_w1", flat_dict_arr, 1usize),
        ("u64_flat_w4", flat_dict_arr, 4usize),
        ("u64_front_coded_w1", front_coded_dict_arr, 1usize),
        ("u64_front_coded_w4", front_coded_dict_arr, 4usize),
    ] {
        assert_wave_s4_u64_case(label, dict_values, workers, u64_layout, dict_strings);
    }

    let wide_layout = KeyLayout::choose(&[
        (
            0usize,
            Arc::new(Field::new("user_id", DataType::Int64, true)),
        ),
        (
            1usize,
            Arc::new(Field::new("region_id", DataType::Int32, false)),
        ),
        (
            2usize,
            Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
        ),
    ]);
    let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
        panic!("expected wide FixedPlusStr layout");
    };
    assert!(!wide_fps_schema.is_narrow_fixed());
    for (label, dict_values, workers) in [
        ("u128_flat_w1", flat_dict_arr, 1usize),
        ("u128_flat_w4", flat_dict_arr, 4usize),
        ("u128_front_coded_w1", front_coded_dict_arr, 1usize),
        ("u128_front_coded_w4", front_coded_dict_arr, 4usize),
    ] {
        assert_wave_s4_u128_case(label, dict_values, workers, &wide_layout, dict_strings);
    }
}

/// Wave S4 realistic-scale regression test for keyed 128-bit `Fp128`
/// (`[u64; 2]`, `exact: true`) dictionary-encoded `FixedPlusStr` composite
/// grouping:
/// - exercises `N = 1,048,576` raw non-RLE rows with repeated keys across
///   `u64` (`CompactFixed64StrKey`, 32 B) and `u128` (`(u128, HashedGermanStr)`,
///   48 B) fixed widths, flat (`VarBinViewArray`) and front-coded
///   (`RetainedFlatDict`) dictionaries, and workers `{1, 4}`;
/// - asserts `str_store_eq_calls == 0`, `merge_string_bytes_hashed == 0`,
///   `source_hash_scratch_bytes == 0`, `string_arena_bytes_copied == 0`,
///   exact group counts, exact output string parity (including Top-K
///   `ORDER BY count DESC, search_phrase ASC LIMIT 25` lexical tie-break),
///   cross-dictionary `Fp128` merge parity, and `pool.reserved() == 0`;
/// - runs non-vacuous positive controls proving `StrStore::eq` increments
///   `str_store_eq_calls` and `StrArena` copies increment
///   `string_arena_bytes_copied`.
#[test]
fn test_wave_s4_fixed_plus_str_fp128_zero_byte_eq_and_zero_arena_copy() {
    use crate::oracle::vortex_engine::german_str::HashedGermanStr;
    use crate::oracle::vortex_engine::key_layout::{CompactFixed64StrKey, GroupKey};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    const { assert!(WAVE_S4_MATRIX_N == WAVE_S4_DISTINCT_KEYS * 4) };
    const { assert!(size_of::<CompactFixed64StrKey>() == 32) };
    const { assert!(<CompactFixed64StrKey as GroupKey>::CHEAP_REHASH) };
    const { assert!(!<CompactFixed64StrKey as GroupKey>::STORES_HASH) };
    const { assert!(<(u128, HashedGermanStr) as GroupKey>::CHEAP_REHASH) };
    const { assert!(!<(u128, HashedGermanStr) as GroupKey>::STORES_HASH) };

    let dict_strings: Vec<String> = (0..256usize)
        .map(|i| format!("wyrd_fp128_composite_search_phrase_entry_{i:04}"))
        .collect();
    let flat_dict_arr =
        VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();
    let front_coded_dict_arr =
        build_wave_r2_cached_flat_dict(&dict_strings, "test/wave_s4_front_coded.vortex", 1);

    let u64_layout = KeyLayout::choose(&[
        (
            0usize,
            Arc::new(Field::new("user_id", DataType::Int64, false)),
        ),
        (
            1usize,
            Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
        ),
    ]);
    let KeyLayout::FixedPlusStr(u64_fps_schema) = &u64_layout else {
        panic!("expected narrow FixedPlusStr layout");
    };
    assert!(u64_fps_schema.is_narrow_fixed());
    let u64_output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let u64_top_k = TopKSpec {
        sort_cols: Arc::from([
            TopKSortCol {
                output_col: 2,
                descending: true,
                nulls_first: false,
            },
            TopKSortCol {
                output_col: 1,
                descending: false,
                nulls_first: false,
            },
            TopKSortCol {
                output_col: 0,
                descending: false,
                nulls_first: false,
            },
        ]),
        limit: WAVE_S4_TOP_K_LIMIT,
    };

    assert_wave_s4_u64_and_u128_matrices(
        &u64_layout,
        &flat_dict_arr,
        &front_coded_dict_arr,
        &dict_strings,
    );
    assert_wave_s4_cross_dict_topk(
        &u64_layout,
        &u64_output_schema,
        &u64_top_k,
        &dict_strings,
        flat_dict_arr,
        front_coded_dict_arr,
    );
    assert_wave_s4_positive_controls();
    assert_wave_s4_single_flight_and_tight_pool();
    assert_wave_s4_mixed_dict_plain_null_empty(&u64_layout, &u64_output_schema);
}
