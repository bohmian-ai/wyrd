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
    use std::sync::Arc;

    use arrow::array::{Int32Array, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::dtype::{DType, Nullability};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::german_str::{
        BYTE_HASHER_SEED, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry, StrArena,
        StrStore,
    };
    use crate::oracle::vortex_engine::ingest::{
        FixedPlusStrLane, SegmentScratchBufs, WorkerState,
    };
    use crate::oracle::vortex_engine::key_layout::{
        CompactFixed64StrKey, FixedPlusStrOutputSlot, GroupKey, KeyLayout,
    };
    use crate::oracle::vortex_engine::memory::{IngestReservationPool, TrackedReservation};
    use crate::oracle::vortex_engine::partitions::{
        PartitionInput, PartitionSlot, merge_scatter_metrics_snapshot,
        reset_merge_scatter_metrics,
    };
    use crate::oracle::vortex_engine::top_k::{BorrowedSortVal, TopKSortCol, TopKSpec};
    use crate::oracle::vortex_engine::vector::{
        DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
    };
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
        RetainedFlatDict, varbin_array_from_retained_flat_dict,
    };
    use wyrd_spec::DataTenantId;

    const MATRIX_N: usize = 1_048_576;
    const SEG_LEN: usize = 16_384;
    // 262,144 distinct composite keys (4 rows per key), strictly exceeding
    // `INGEST_L2_MAX_ENTRIES` so workers overflow L2 into scatter and merge
    // probes hit `GroupKey::eq_key` on every repeated key without RLE.
    const DISTINCT_KEYS: usize = 262_144;
    const ROWS_PER_KEY: i64 = 4;
    const TOP_K_LIMIT: usize = 25;

    const { assert!(MATRIX_N == DISTINCT_KEYS * 4) };

    const { assert!(size_of::<CompactFixed64StrKey>() == 32) };
    const { assert!(<CompactFixed64StrKey as GroupKey>::CHEAP_REHASH) };
    const { assert!(!<CompactFixed64StrKey as GroupKey>::STORES_HASH) };
    const { assert!(<(u128, HashedGermanStr) as GroupKey>::CHEAP_REHASH) };
    const { assert!(!<(u128, HashedGermanStr) as GroupKey>::STORES_HASH) };

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);

    // 256 long (>12 B) distinct dictionary strings so every non-empty
    // string would require out-of-line handling if not keyed by Fp128.
    let dict_strings: Vec<String> = (0..256usize)
        .map(|i| format!("wyrd_fp128_composite_search_phrase_entry_{i:04}"))
        .collect();

    let flat_dict_arr =
        VarBinViewArray::from_iter_str(dict_strings.iter().map(String::as_str)).into_array();

    let mut fc_bytes = Vec::new();
    let mut fc_offsets = Vec::with_capacity(dict_strings.len() + 1);
    fc_offsets.push(0u32);
    for s in &dict_strings {
        fc_bytes.extend_from_slice(s.as_bytes());
        fc_offsets.push(u32::try_from(fc_bytes.len()).expect("offsets fit u32"));
    }
    let flat_dict = FlatDict {
        offsets: Buffer::from(fc_offsets),
        bytes: fc_bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let flat_dict_key = FlatDictKey {
        tenant_id: DataTenantId::new(uuid::Uuid::now_v7()).expect("valid tenant id"),
        object: ObjectIdentity::from_path("test/wave_s4_front_coded.vortex", None),
        col_id: 1,
        dict_slice_id: 0,
    };
    let CacheOutcome::Cached(cached_flat) = file_cache
        .get_or_insert_flat_dict(flat_dict_key, flat_dict.retained_bytes(), || {
            Ok::<_, ()>(flat_dict)
        })
        .expect("cache admits front-coded dict")
    else {
        panic!("expected cached FlatDict");
    };
    let front_coded_dict_arr = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(cached_flat),
        DType::Utf8(Nullability::NonNullable),
    );

    // --- 1. Narrow `u64` (`CompactFixed64StrKey`, 32 B) matrix ---
    let u64_key_cols = vec![
        (
            0usize,
            Arc::new(Field::new("user_id", DataType::Int64, false)),
        ),
        (
            1usize,
            Arc::new(Field::new("search_phrase", DataType::Utf8, true)),
        ),
    ];
    let u64_layout = KeyLayout::choose(&u64_key_cols);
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
        limit: TOP_K_LIMIT,
    };

    for (label, dict_values, workers) in [
        ("u64_flat_w1", flat_dict_arr.clone(), 1usize),
        ("u64_flat_w4", flat_dict_arr.clone(), 4usize),
        ("u64_front_coded_w1", front_coded_dict_arr.clone(), 1usize),
        ("u64_front_coded_w4", front_coded_dict_arr.clone(), 4usize),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let total_segs = MATRIX_N / SEG_LEN;
        let segs_per_worker = total_segs / workers;

        reset_merge_scatter_metrics();

        let worker_results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for w in 0..workers {
                let pool = Arc::clone(&pool);
                let shared_dicts_ref = &shared_dicts;
                let layout_ref = &u64_layout;
                let aggs_ref = &aggs;
                let scatter_spec_ref = &scatter_spec;
                let dict_vals = dict_values.clone();
                let dict_len = dict_strings.len();
                handles.push(scope.spawn(move || {
                    let mut ws = WorkerState::new_with_pool(
                        layout_ref,
                        aggs_ref,
                        scatter_spec_ref,
                        None,
                        Some(&pool),
                    );
                    let mut local_dicts = Vec::new();
                    let mut arena = StrArena::new();
                    let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let mut dict_cache = DictValuesCache::default();
                    let mut vx_ctx = vortex::array::ExecutionCtx::new(
                        vortex::session::VortexSession::empty(),
                    );
                    let mut bufs = SegmentScratchBufs::default();
                    {
                        let mut scratch = WorkerScratch {
                            shared_dicts: shared_dicts_ref,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &worker_hasher,
                            dict_cache: &mut dict_cache,
                            shared_eval: None,
                            ctx: &mut vx_ctx,
                        };
                        for ls in 0..segs_per_worker {
                            let seg_idx = w * segs_per_worker + ls;
                            let base_row = seg_idx * SEG_LEN;
                            let mut uids = Vec::with_capacity(SEG_LEN);
                            let mut codes = Vec::with_capacity(SEG_LEN);
                            for r in 0..SEG_LEN {
                                let g = base_row + r;
                                // Non-RLE interleaved key across all 4 repetitions.
                                let key_id = g % DISTINCT_KEYS;
                                uids.push(i64::try_from(key_id).expect("fits i64"));
                                codes.push(
                                    u32::try_from((key_id * 37) % dict_len).expect("u32"),
                                );
                            }
                            let seg = DecodedSegment {
                                columns: vec![
                                    VortexColumn::Primitive {
                                        array: PrimitiveArray::new(
                                            Buffer::from(uids),
                                            Validity::NonNullable,
                                        ),
                                        validity: Mask::new_true(SEG_LEN),
                                        offset: 0,
                                        len: SEG_LEN,
                                    },
                                    VortexColumn::Dict {
                                        codes: DictCodes::Primitive(PrimitiveArray::new(
                                            Buffer::from(codes),
                                            Validity::NonNullable,
                                        )),
                                        codes_validity: Mask::new_true(SEG_LEN),
                                        values: dict_vals.clone(),
                                        compacted: None,
                                        offset: 0,
                                        len: SEG_LEN,
                                    },
                                ],
                                len: SEG_LEN,
                            };
                            ws.ingest_segment(
                                &seg,
                                aggs_ref,
                                scatter_spec_ref,
                                &mut scratch,
                                &mut bufs,
                            )
                            .expect("s4 u64 ingest");
                        }
                    }
                    ws.flush_l2();
                    let finished = match ws {
                        WorkerState::FixedPlusStr(fps) => match fps.lane {
                            FixedPlusStrLane::U64 { main, .. } => main
                                .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                .expect("finish"),
                            FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
                        },
                        _ => panic!("expected FixedPlusStr"),
                    };
                    (finished, arena.into_vec())
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("s4 u64 ingest join"))
                .collect()
        });

        let num_parts = worker_results[0].0.flushed.len();
        let mut part_inputs: Vec<PartitionInput<CompactFixed64StrKey>> =
            (0..num_parts).map(|_| PartitionInput::default()).collect();
        let mut worker_arenas = Vec::with_capacity(workers);
        for (mut finished, arena_vec) in worker_results {
            assert!(
                arena_vec.is_empty(),
                "{label}: dict-encoded FixedPlusStr must copy 0 bytes to worker arena"
            );
            worker_arenas.push(arena_vec);
            for (p, inp) in part_inputs.iter_mut().enumerate() {
                inp.flushed.append(&mut finished.flushed[p]);
                inp.scattered.append(&mut finished.scattered[p]);
            }
        }
        let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u64 dicts");
        let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
        let ingest_res = IngestReservationPool::default();
        let part_slots: Vec<PartitionSlot<CompactFixed64StrKey>> = part_inputs
            .into_iter()
            .map(|p| Mutex::new(Some(p)))
            .collect();
        let parts_per_worker = num_parts / workers;

        let (total_groups, total_rows, mut top_k_candidates): (
            usize,
            i64,
            Vec<(i64, String, i64)>,
        ) = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for w in 0..workers {
                let pool = Arc::clone(&pool);
                let store_ref = &store;
                let aggs_ref = &aggs;
                let scatter_spec_ref = &scatter_spec;
                let output_schema_ref = &u64_output_schema;
                let ingest_res_ref = &ingest_res;
                let part_slots_ref = &part_slots;
                let dict_strings_ref = &dict_strings;
                let top_k_ref = &u64_top_k;
                handles.push(scope.spawn(move || {
                    let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let ctx = MergeContext {
                        aggs: aggs_ref,
                        scatter_spec: scatter_spec_ref,
                        mode: AggregateOutputMode::Final,
                        having: &[],
                        top_k: None,
                        num_key_cols: 2,
                        arrow_rows: false,
                        store: store_ref,
                        hasher: &merge_hasher,
                        output_schema: output_schema_ref,
                        ingest_res: ingest_res_ref,
                    };
                    let mut scratch = MergeScratch::new(aggs_ref.len());
                    let mut table = MergeTable::<CompactFixed64StrKey>::new(aggs_ref);
                    let mut tracked =
                        TrackedReservation::new(format!("wave_s4_{label}_m{w}"), &pool);
                    let max_groups = owner_region_max_groups::<CompactFixed64StrKey>(
                        ctx.aggs,
                        OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                        None,
                    )
                    .expect("pool fits");
                    let mut local_groups = 0usize;
                    let mut local_rows = 0i64;
                    let mut local_top_k: Vec<(i64, String, i64)> = Vec::new();
                    for lp in 0..parts_per_worker {
                        let p = w * parts_per_worker + lp;
                        let inp = part_slots_ref[p]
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
                                &|k_opt, ci| {
                                    let k = k_opt.expect("non-null");
                                    match u64_fps_schema.output_order[ci] {
                                        FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                                            .fixed_schema
                                            .borrowed_sort_val(u128::from(k.fixed), fi),
                                        FixedPlusStrOutputSlot::Str => {
                                            BorrowedSortVal::German(k.str)
                                        }
                                    }
                                },
                                &|ks| {
                                    let fk: Vec<u128> = ks
                                        .iter()
                                        .map(|k| u128::from(k.expect("non-null").fixed))
                                        .collect();
                                    let sk: Vec<GermanStr> =
                                        ks.iter().map(|k| k.expect("non-null").str).collect();
                                    u64_fps_schema.decode_keys(&fk, &sk, store_ref)
                                },
                            ),
                        )
                        .expect("s4 u64 merge");
                        assert_eq!(table.hashes.capacity(), 0);
                        for b in &batches {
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
                            local_groups += b.num_rows();
                            for r in 0..b.num_rows() {
                                let uid = uids.value(r);
                                let expected_str = &dict_strings_ref[(usize::try_from(uid)
                                    .expect("uid")
                                    * 37)
                                    % dict_strings_ref.len()];
                                assert_eq!(
                                    strs.value(r),
                                    expected_str.as_str(),
                                    "{label}: output string mismatch for uid={uid}"
                                );
                                assert_eq!(
                                    cnts.value(r),
                                    ROWS_PER_KEY,
                                    "{label}: exact group count mismatch for uid={uid}"
                                );
                                local_rows += cnts.value(r);
                                if local_top_k.len() < top_k_ref.limit
                                    || (strs.value(r), uid)
                                        < (
                                            local_top_k[top_k_ref.limit - 1].1.as_str(),
                                            local_top_k[top_k_ref.limit - 1].0,
                                        )
                                {
                                    local_top_k.push((
                                        uid,
                                        strs.value(r).to_owned(),
                                        cnts.value(r),
                                    ));
                                    local_top_k.sort_by(|a, b| {
                                        b.2.cmp(&a.2)
                                            .then_with(|| a.1.cmp(&b.1))
                                            .then_with(|| a.0.cmp(&b.0))
                                    });
                                    local_top_k.truncate(top_k_ref.limit);
                                }
                            }
                        }
                    }
                    drop(table);
                    drop(scratch);
                    drop(tracked);
                    (local_groups, local_rows, local_top_k)
                }));
            }
            let mut g = 0usize;
            let mut r = 0i64;
            let mut top = Vec::new();
            for h in handles {
                let (lg, lr, mut lt) = h.join().expect("s4 u64 merge join");
                g += lg;
                r += lr;
                top.append(&mut lt);
            }
            (g, r, top)
        });

        top_k_candidates.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        top_k_candidates.truncate(TOP_K_LIMIT);
        assert_eq!(top_k_candidates.len(), TOP_K_LIMIT);
        assert_eq!(
            top_k_candidates[0].1, dict_strings[0],
            "{label}: top-K lexical tie-break must resolve dictionary entry 0 first"
        );

        let snap = merge_scatter_metrics_snapshot();
        assert_eq!(
            total_groups, DISTINCT_KEYS,
            "{label}: exact distinct group count"
        );
        assert_eq!(
            usize::try_from(total_rows).expect("fits"),
            MATRIX_N,
            "{label}: exact 1,048,576 row conservation"
        );
        assert_eq!(
            snap.str_store_eq_calls, 0,
            "{label}: Fp128 exact keying must invoke 0 StrStore::eq calls"
        );
        assert_eq!(
            snap.merge_string_bytes_hashed, 0,
            "{label}: merge_string_bytes_hashed must be 0"
        );
        assert_eq!(
            snap.string_arena_bytes_copied, 0,
            "{label}: string_arena_bytes_copied must be 0"
        );
        drop(frozen_dicts);
        assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
    }

    // --- 2. Wide `u128` (`(u128, HashedGermanStr)`, 48 B) matrix ---
    let wide_key_cols = vec![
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
    ];
    let wide_layout = KeyLayout::choose(&wide_key_cols);
    let KeyLayout::FixedPlusStr(wide_fps_schema) = &wide_layout else {
        panic!("expected wide FixedPlusStr layout");
    };
    assert!(!wide_fps_schema.is_narrow_fixed());
    let wide_output_schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("region_id", DataType::Int32, false),
        Field::new("search_phrase", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));

    for (label, dict_values, workers) in [
        ("u128_flat_w1", flat_dict_arr.clone(), 1usize),
        ("u128_flat_w4", flat_dict_arr.clone(), 4usize),
        ("u128_front_coded_w1", front_coded_dict_arr.clone(), 1usize),
        ("u128_front_coded_w4", front_coded_dict_arr.clone(), 4usize),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let total_segs = MATRIX_N / SEG_LEN;
        let segs_per_worker = total_segs / workers;

        reset_merge_scatter_metrics();

        let worker_results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for w in 0..workers {
                let pool = Arc::clone(&pool);
                let shared_dicts_ref = &shared_dicts;
                let layout_ref = &wide_layout;
                let aggs_ref = &aggs;
                let scatter_spec_ref = &scatter_spec;
                let dict_vals = dict_values.clone();
                let dict_len = dict_strings.len();
                handles.push(scope.spawn(move || {
                    let mut ws = WorkerState::new_with_pool(
                        layout_ref,
                        aggs_ref,
                        scatter_spec_ref,
                        None,
                        Some(&pool),
                    );
                    let mut local_dicts = Vec::new();
                    let mut arena = StrArena::new();
                    let worker_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let mut dict_cache = DictValuesCache::default();
                    let mut vx_ctx = vortex::array::ExecutionCtx::new(
                        vortex::session::VortexSession::empty(),
                    );
                    let mut bufs = SegmentScratchBufs::default();
                    {
                        let mut scratch = WorkerScratch {
                            shared_dicts: shared_dicts_ref,
                            local_dicts: &mut local_dicts,
                            arena: &mut arena,
                            hasher: &worker_hasher,
                            dict_cache: &mut dict_cache,
                            shared_eval: None,
                            ctx: &mut vx_ctx,
                        };
                        for ls in 0..segs_per_worker {
                            let seg_idx = w * segs_per_worker + ls;
                            let base_row = seg_idx * SEG_LEN;
                            let mut uids = Vec::with_capacity(SEG_LEN);
                            let mut regions = Vec::with_capacity(SEG_LEN);
                            let mut codes = Vec::with_capacity(SEG_LEN);
                            for r in 0..SEG_LEN {
                                let g = base_row + r;
                                let key_id = g % DISTINCT_KEYS;
                                uids.push(i64::try_from(key_id).expect("fits i64"));
                                regions.push(i32::try_from(key_id % 1024).expect("fits i32"));
                                codes.push(
                                    u32::try_from((key_id * 37) % dict_len).expect("u32"),
                                );
                            }
                            let seg = DecodedSegment {
                                columns: vec![
                                    VortexColumn::Primitive {
                                        array: PrimitiveArray::new(
                                            Buffer::from(uids),
                                            Validity::AllValid,
                                        ),
                                        validity: Mask::new_true(SEG_LEN),
                                        offset: 0,
                                        len: SEG_LEN,
                                    },
                                    VortexColumn::Primitive {
                                        array: PrimitiveArray::new(
                                            Buffer::from(regions),
                                            Validity::NonNullable,
                                        ),
                                        validity: Mask::new_true(SEG_LEN),
                                        offset: 0,
                                        len: SEG_LEN,
                                    },
                                    VortexColumn::Dict {
                                        codes: DictCodes::Primitive(PrimitiveArray::new(
                                            Buffer::from(codes),
                                            Validity::NonNullable,
                                        )),
                                        codes_validity: Mask::new_true(SEG_LEN),
                                        values: dict_vals.clone(),
                                        compacted: None,
                                        offset: 0,
                                        len: SEG_LEN,
                                    },
                                ],
                                len: SEG_LEN,
                            };
                            ws.ingest_segment(
                                &seg,
                                aggs_ref,
                                scatter_spec_ref,
                                &mut scratch,
                                &mut bufs,
                            )
                            .expect("s4 u128 ingest");
                        }
                    }
                    ws.flush_l2();
                    let finished = match ws {
                        WorkerState::FixedPlusStr(fps) => match fps.lane {
                            FixedPlusStrLane::U128 { main, .. } => main
                                .finish(u16::try_from(w).expect("w fits u16"), aggs_ref)
                                .expect("finish"),
                            FixedPlusStrLane::U64 { .. } => panic!("expected U128 lane"),
                        },
                        _ => panic!("expected FixedPlusStr"),
                    };
                    (finished, arena.into_vec())
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("s4 u128 ingest join"))
                .collect()
        });

        let num_parts = worker_results[0].0.flushed.len();
        let mut part_inputs: Vec<PartitionInput<(u128, HashedGermanStr)>> =
            (0..num_parts).map(|_| PartitionInput::default()).collect();
        let mut worker_arenas = Vec::with_capacity(workers);
        for (mut finished, arena_vec) in worker_results {
            assert!(
                arena_vec.is_empty(),
                "{label}: dict-encoded wide FixedPlusStr must copy 0 bytes to worker arena"
            );
            worker_arenas.push(arena_vec);
            for (p, inp) in part_inputs.iter_mut().enumerate() {
                inp.flushed.append(&mut finished.flushed[p]);
                inp.scattered.append(&mut finished.scattered[p]);
            }
        }
        let frozen_dicts = shared_dicts.freeze().expect("freeze s4 u128 dicts");
        let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
        let ingest_res = IngestReservationPool::default();
        let part_slots: Vec<PartitionSlot<(u128, HashedGermanStr)>> = part_inputs
            .into_iter()
            .map(|p| Mutex::new(Some(p)))
            .collect();
        let parts_per_worker = num_parts / workers;

        let (total_groups, total_rows): (usize, i64) = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for w in 0..workers {
                let pool = Arc::clone(&pool);
                let store_ref = &store;
                let aggs_ref = &aggs;
                let scatter_spec_ref = &scatter_spec;
                let output_schema_ref = &wide_output_schema;
                let ingest_res_ref = &ingest_res;
                let part_slots_ref = &part_slots;
                let dict_strings_ref = &dict_strings;
                handles.push(scope.spawn(move || {
                    let merge_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                    let ctx = MergeContext {
                        aggs: aggs_ref,
                        scatter_spec: scatter_spec_ref,
                        mode: AggregateOutputMode::Final,
                        having: &[],
                        top_k: None,
                        num_key_cols: 3,
                        arrow_rows: false,
                        store: store_ref,
                        hasher: &merge_hasher,
                        output_schema: output_schema_ref,
                        ingest_res: ingest_res_ref,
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
                    let mut local_groups = 0usize;
                    let mut local_rows = 0i64;
                    for lp in 0..parts_per_worker {
                        let p = w * parts_per_worker + lp;
                        let inp = part_slots_ref[p]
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
                                &|k_opt, ci| {
                                    let (fixed, hgs) = k_opt.expect("non-null");
                                    match wide_fps_schema.output_order[ci] {
                                        FixedPlusStrOutputSlot::Fixed(fi) => wide_fps_schema
                                            .fixed_schema
                                            .borrowed_sort_val(fixed, fi),
                                        FixedPlusStrOutputSlot::Str => {
                                            BorrowedSortVal::German(hgs.str)
                                        }
                                    }
                                },
                                &|ks| {
                                    let fk: Vec<u128> =
                                        ks.iter().map(|k| k.expect("non-null").0).collect();
                                    let sk: Vec<GermanStr> =
                                        ks.iter().map(|k| k.expect("non-null").1.str).collect();
                                    wide_fps_schema.decode_keys(&fk, &sk, store_ref)
                                },
                            ),
                        )
                        .expect("s4 u128 merge");
                        assert_eq!(table.hashes.capacity(), 0);
                        for b in &batches {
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
                            local_groups += b.num_rows();
                            for r in 0..b.num_rows() {
                                let uid = uids.value(r);
                                let key_id = usize::try_from(uid).expect("uid");
                                assert_eq!(
                                    regs.value(r),
                                    i32::try_from(key_id % 1024).expect("fits i32")
                                );
                                let expected_str =
                                    &dict_strings_ref[(key_id * 37) % dict_strings_ref.len()];
                                assert_eq!(
                                    strs.value(r),
                                    expected_str.as_str(),
                                    "{label}: output string mismatch for uid={uid}"
                                );
                                assert_eq!(
                                    cnts.value(r),
                                    ROWS_PER_KEY,
                                    "{label}: exact group count mismatch for uid={uid}"
                                );
                                local_rows += cnts.value(r);
                            }
                        }
                    }
                    drop(table);
                    drop(scratch);
                    drop(tracked);
                    (local_groups, local_rows)
                }));
            }
            let mut g = 0usize;
            let mut r = 0i64;
            for h in handles {
                let (lg, lr) = h.join().expect("s4 u128 merge join");
                g += lg;
                r += lr;
            }
            (g, r)
        });

        let snap = merge_scatter_metrics_snapshot();
        assert_eq!(
            total_groups, DISTINCT_KEYS,
            "{label}: exact distinct group count"
        );
        assert_eq!(
            usize::try_from(total_rows).expect("fits"),
            MATRIX_N,
            "{label}: exact 1,048,576 row conservation"
        );
        assert_eq!(
            snap.str_store_eq_calls, 0,
            "{label}: Fp128 exact keying must invoke 0 StrStore::eq calls"
        );
        assert_eq!(
            snap.merge_string_bytes_hashed, 0,
            "{label}: merge_string_bytes_hashed must be 0"
        );
        assert_eq!(
            snap.string_arena_bytes_copied, 0,
            "{label}: string_arena_bytes_copied must be 0"
        );
        drop(frozen_dicts);
        assert_eq!(pool.reserved(), 0, "{label}: pool must drain to 0");
    }

    // --- 3. Cross-dictionary Fp128 exact merge + StreamingTopK ORDER BY parity ---
    {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut ws =
            WorkerState::new_with_pool(&u64_layout, &aggs, &scatter_spec, None, Some(&pool));
        let mut local_dicts = Vec::new();
        let mut arena = StrArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut dict_cache = DictValuesCache::default();
        let mut vx_ctx =
            vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let mut bufs = SegmentScratchBufs::default();

        reset_merge_scatter_metrics();
        {
            let mut scratch = WorkerScratch {
                shared_dicts: &shared_dicts,
                local_dicts: &mut local_dicts,
                arena: &mut arena,
                hasher: &hasher,
                dict_cache: &mut dict_cache,
                shared_eval: None,
                ctx: &mut vx_ctx,
            };
            // Ingest 64 keys from flat dict, then the exact same 64 keys
            // from front-coded dict (distinct dict_slot, identical strings).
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
                            array: PrimitiveArray::new(
                                Buffer::from(uids),
                                Validity::NonNullable,
                            ),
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
        let mut finished = match ws {
            WorkerState::FixedPlusStr(fps) => match fps.lane {
                FixedPlusStrLane::U64 { main, .. } => main.finish(0, &aggs).expect("finish"),
                FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
            },
            _ => panic!("expected FixedPlusStr"),
        };
        let frozen_dicts = shared_dicts.freeze().expect("freeze cross dicts");
        let worker_arenas = vec![arena.into_vec()];
        let store = StrStore::new(frozen_dicts.as_slice(), &worker_arenas);
        let ingest_res = IngestReservationPool::default();
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: Some(&u64_top_k),
            num_key_cols: 2,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &u64_output_schema,
            ingest_res: &ingest_res,
        };
        // Combine all 64 keys into one partition so `StreamingTopK` trims
        // 64 -> 25 using `BorrowedSortVal::German` lexical tie-breaking.
        let mut single_part = PartitionInput::<CompactFixed64StrKey>::default();
        for p in 0..finished.flushed.len() {
            single_part.flushed.append(&mut finished.flushed[p]);
            single_part.scattered.append(&mut finished.scattered[p]);
        }
        let part_inputs = vec![single_part];
        let mut tracked = TrackedReservation::new("wave_s4_cross_dict_topk", &pool);
        let batches = execute_merge_partitions_for_test(
            part_inputs,
            &ctx,
            &mut tracked,
            owner_region_max_groups::<CompactFixed64StrKey>(
                ctx.aggs,
                OwnerRegionShare::from_pool_headroom(&pool, 1, 0).bytes(),
                None,
            )
            .expect("pool fits"),
            &|k_opt, ci| {
                let k = k_opt.expect("non-null");
                match u64_fps_schema.output_order[ci] {
                    FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                        .fixed_schema
                        .borrowed_sort_val(u128::from(k.fixed), fi),
                    FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                }
            },
            &|ks| {
                let fk: Vec<u128> = ks
                    .iter()
                    .map(|k| u128::from(k.expect("non-null").fixed))
                    .collect();
                let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                u64_fps_schema.decode_keys(&fk, &sk, &store)
            },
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
        assert_eq!(
            emitted.len(),
            TOP_K_LIMIT,
            "Top-K must emit exactly 25 rows"
        );
        for (rank, (uid, phrase, cnt)) in emitted.iter().enumerate() {
            assert_eq!(*uid, i64::try_from(rank).expect("i64"));
            assert_eq!(phrase.as_str(), dict_strings[rank].as_str());
            assert_eq!(
                *cnt, 2,
                "cross-dictionary equal strings must merge to count 2"
            );
        }
        let snap = merge_scatter_metrics_snapshot();
        assert_eq!(snap.str_store_eq_calls, 0);
        assert_eq!(snap.merge_string_bytes_hashed, 0);
        assert_eq!(snap.string_arena_bytes_copied, 0);
        drop(tracked);
        drop(finished);
        drop(local_dicts);
        drop(frozen_dicts);
        assert_eq!(pool.reserved(), 0);
    }

    // --- 4. Positive controls proving counters are non-vacuous ---
    {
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
        let mut cmp_scratch =
            crate::oracle::vortex_engine::german_str::StrComparisonScratch::default();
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

    // --- 5. Single-flight concurrent Fp128 build, tight-pool refusal, and
    //        mixed dict + plain keys with NULL vs "" separation ---
    {
        use std::sync::Barrier;

        // 5a. Concurrent single-flight build: 4 threads racing on the same
        //     dictionary slot must execute strictly 1 Fp128 table build and
        //     return identical `Arc<Vec<[u64; 2]>>` pointers with exact
        //     single-allocation memory reservation.
        let sf_strings: Vec<String> = (0..1024usize)
            .map(|i| format!("wyrd_single_flight_fp128_entry_{i:04}"))
            .collect();
        let sf_arr =
            VarBinViewArray::from_iter_str(sf_strings.iter().map(String::as_str)).into_array();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let reg = SharedBorrowedDictRegistry::new(&pool, false);
        let mut vx_ctx =
            vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let (slot, decoded) = reg
            .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
            .expect("register decoded dict");
        let before_fp_reserved = pool.reserved();
        let expected_fp_bytes =
            sf_strings.len() * size_of::<[u64; 2]>() + size_of::<Vec<[u64; 2]>>();

        let barrier = Barrier::new(4);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(4);
            for _ in 0..4 {
                let reg_ref = &reg;
                let dec_ref = &decoded;
                let bar_ref = &barrier;
                handles.push(scope.spawn(move || {
                    bar_ref.wait();
                    reg_ref
                        .entry_fp128_for_decoded(slot, dec_ref)
                        .expect("single-flight entry_fp128_for_decoded")
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().expect("single-flight worker join"))
                .collect()
        });
        assert_eq!(
            reg.fp128_build_count(),
            1,
            "4 concurrent workers on same slot must build Fp128 table strictly once"
        );
        for r in &results[1..] {
            assert!(
                Arc::ptr_eq(&results[0], r),
                "all concurrent workers must share the exact same Arc<Vec<[u64; 2]>>"
            );
        }
        assert_eq!(results[0].len(), sf_strings.len());
        assert_eq!(results[0].capacity(), sf_strings.len());
        assert_eq!(
            pool.reserved() - before_fp_reserved,
            expected_fp_bytes,
            "single-flight Fp128 reservation must match exact Vec bytes with zero 2x peak"
        );
        drop(results);
        drop(decoded);
        drop(reg);
        assert_eq!(pool.reserved(), 0, "single-flight pool must drain to 0");

        // 5b. Tight-pool admission refusal: pool with headroom smaller than
        //     `expected_fp_bytes` must fail with `ResourcesExhausted`, perform
        //     0 builds, and drain back to 0 on drop.
        let dict_bytes_only = {
            let probe_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let probe_reg = SharedBorrowedDictRegistry::new(&probe_pool, false);
            let _ = probe_reg
                .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
                .expect("probe dict");
            let used = probe_pool.reserved();
            drop(probe_reg);
            assert_eq!(probe_pool.reserved(), 0);
            used
        };
        let tight_limit = dict_bytes_only + expected_fp_bytes.saturating_sub(1);
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        let tight_reg = SharedBorrowedDictRegistry::new(&tight_pool, false);
        let (tight_slot, tight_decoded) = tight_reg
            .get_or_decode_varbinview(&sf_arr, &mut vx_ctx)
            .expect("register dict inside tight pool");
        let err = tight_reg
            .entry_fp128_for_decoded(tight_slot, &tight_decoded)
            .expect_err("tight pool must refuse Fp128 allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            tight_reg.fp128_build_count(),
            0,
            "refused Fp128 reservation must perform 0 builds"
        );
        drop(tight_decoded);
        drop(tight_reg);
        assert_eq!(tight_pool.reserved(), 0, "tight pool must drain to 0");

        // 5c. Mixed dict (Fp128) + plain (VarBinView) keys AND NULL vs ""
        //     separation in FixedPlusStr (`u64` lane).
        let mix_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let mix_shared_dicts = SharedBorrowedDictRegistry::new(&mix_pool, false);
        let mut mix_ws = WorkerState::new_with_pool(
            &u64_layout,
            &aggs,
            &scatter_spec,
            None,
            Some(&mix_pool),
        );
        let mut mix_local_dicts = Vec::new();
        let mut mix_arena = StrArena::new();
        let mix_hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut mix_dict_cache = DictValuesCache::default();
        let mut mix_bufs = SegmentScratchBufs::default();

        let long_str = "wyrd_mixed_dict_and_plain_long_string_payload";
        let mix_dict_vals =
            VarBinViewArray::from_iter_nullable_str([Some(long_str), Some(""), None])
                .into_array();
        let plain_arrow: ArrayRef =
            Arc::new(StringArray::from(vec![Some(long_str), Some(""), None]));

        {
            let mut scratch = WorkerScratch {
                shared_dicts: &mix_shared_dicts,
                local_dicts: &mut mix_local_dicts,
                arena: &mut mix_arena,
                hasher: &mix_hasher,
                dict_cache: &mut mix_dict_cache,
                shared_eval: None,
                ctx: &mut vx_ctx,
            };
            // Segment 0: Dict-encoded (Fp128 + FP128_NULL + empty_str).
            let seg_dict = DecodedSegment {
                columns: vec![
                    VortexColumn::Primitive {
                        array: PrimitiveArray::new(
                            Buffer::from(vec![7i64, 7i64, 7i64]),
                            Validity::NonNullable,
                        ),
                        validity: Mask::new_true(3),
                        offset: 0,
                        len: 3,
                    },
                    VortexColumn::Dict {
                        codes: DictCodes::Primitive(PrimitiveArray::new(
                            Buffer::from(vec![0u32, 1u32, 2u32]),
                            Validity::NonNullable,
                        )),
                        codes_validity: Mask::from_iter([true, true, false]),
                        values: mix_dict_vals,
                        compacted: None,
                        offset: 0,
                        len: 3,
                    },
                ],
                len: 3,
            };
            // Segment 1: Plain Arrow StringArray (arena GermanStr + GermanStr::NULL + empty_str).
            let seg_plain = DecodedSegment {
                columns: vec![
                    VortexColumn::Primitive {
                        array: PrimitiveArray::new(
                            Buffer::from(vec![7i64, 7i64, 7i64]),
                            Validity::NonNullable,
                        ),
                        validity: Mask::new_true(3),
                        offset: 0,
                        len: 3,
                    },
                    VortexColumn::ArrowFallback {
                        array: plain_arrow,
                        offset: 0,
                        len: 3,
                    },
                ],
                len: 3,
            };
            mix_ws
                .ingest_segment(&seg_dict, &aggs, &scatter_spec, &mut scratch, &mut mix_bufs)
                .expect("ingest dict seg");
            mix_ws
                .ingest_segment(
                    &seg_plain,
                    &aggs,
                    &scatter_spec,
                    &mut scratch,
                    &mut mix_bufs,
                )
                .expect("ingest plain seg");
        }
        mix_ws.flush_l2();
        let (mut fin_main, mut fin_empty) = match mix_ws {
            WorkerState::FixedPlusStr(fps) => match fps.lane {
                FixedPlusStrLane::U64 { main, empty_str } => (
                    main.finish(0, &aggs).expect("finish"),
                    empty_str
                        .expect("empty_str must be populated")
                        .finish(0, &aggs)
                        .expect("finish"),
                ),
                FixedPlusStrLane::U128 { .. } => panic!("expected U64 lane"),
            },
            _ => panic!("expected FixedPlusStr"),
        };
        let mix_frozen = mix_shared_dicts.freeze().expect("freeze mix dicts");
        let mix_arenas = vec![mix_arena.into_vec()];
        let mix_store = StrStore::new(mix_frozen.as_slice(), &mix_arenas);
        let mix_ingest_res = IngestReservationPool::default();
        let mix_ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 2,
            arrow_rows: false,
            store: &mix_store,
            hasher: &mix_hasher,
            output_schema: &u64_output_schema,
            ingest_res: &mix_ingest_res,
        };
        let main_inputs: Vec<PartitionInput<CompactFixed64StrKey>> =
            (0..fin_main.flushed.len())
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

        let mut mix_tracked = TrackedReservation::new("wave_s4_mixed_merge", &mix_pool);
        let mut main_batches = execute_merge_partitions_for_test(
            main_inputs,
            &mix_ctx,
            &mut mix_tracked,
            owner_region_max_groups::<CompactFixed64StrKey>(
                mix_ctx.aggs,
                OwnerRegionShare::from_pool_headroom(&mix_pool, 1, 0).bytes(),
                None,
            )
            .expect("pool fits"),
            &|k_opt, ci| {
                let k = k_opt.expect("non-null");
                match u64_fps_schema.output_order[ci] {
                    FixedPlusStrOutputSlot::Fixed(fi) => u64_fps_schema
                        .fixed_schema
                        .borrowed_sort_val(u128::from(k.fixed), fi),
                    FixedPlusStrOutputSlot::Str => BorrowedSortVal::German(k.str),
                }
            },
            &|ks| {
                let fk: Vec<u128> = ks
                    .iter()
                    .map(|k| u128::from(k.expect("non-null").fixed))
                    .collect();
                let sk: Vec<GermanStr> = ks.iter().map(|k| k.expect("non-null").str).collect();
                u64_fps_schema.decode_keys(&fk, &sk, &mix_store)
            },
        )
        .expect("mixed main merge");
        let mut empty_batches = execute_merge_partitions_for_test(
            empty_inputs,
            &mix_ctx,
            &mut mix_tracked,
            owner_region_max_groups::<u64>(
                mix_ctx.aggs,
                OwnerRegionShare::from_pool_headroom(&mix_pool, 1, 0).bytes(),
                None,
            )
            .expect("pool fits"),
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
                u64_fps_schema.decode_keys(&fk, &sk, &mix_store)
            },
        )
        .expect("mixed empty_str merge");
        main_batches.append(&mut empty_batches);

        let mut rows: Vec<(i64, Option<String>, i64)> = Vec::new();
        for b in &main_batches {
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
                let s = if strs.is_null(r) {
                    None
                } else {
                    Some(strs.value(r).to_owned())
                };
                rows.push((uids.value(r), s, cnts.value(r)));
            }
        }
        rows.sort();
        assert_eq!(
            rows,
            vec![
                (7, None, 2),
                (7, Some(String::new()), 2),
                (7, Some(long_str.to_owned()), 2),
            ],
            "mixed dict + plain keys must merge identical strings, merge NULLs, and separate NULL from empty string"
        );
        drop(mix_tracked);
        drop(fin_main);
        drop(fin_empty);
        drop(mix_local_dicts);
        drop(mix_frozen);
        assert_eq!(mix_pool.reserved(), 0, "mixed pool must drain to 0");
    }
}

