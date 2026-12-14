/// Ingests `(group_arr, val_arr)` into `worker` in 1,024-row Arrow tiles.
fn ingest_arrow_i32_i64_tiles(
    worker: &mut FusedDistinctAggregator,
    group_arr: &Int32Array,
    val_arr: &Int64Array,
) {
    let mut off = 0usize;
    let total = group_arr.len();
    while off < total {
        let len = (total - off).min(1_024);
        worker
            .ingest_tile(
                len,
                &[
                    Some(TileColumn::Arrow {
                        array: group_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                    Some(TileColumn::Arrow {
                        array: val_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("arrow int32/int64 tile");
        off += len;
    }
}

/// Verifies Q08-shape Arrow-backed `Int32` group + `Int64` distinct bulk-slice
/// resolution (non-null and nullable) with zero scalar fallback and zero pool
/// residual.
async fn assert_q08_arrow_int_bulk_slice_parity(pool: &Arc<dyn MemoryPool>) {
    use std::collections::{HashMap, HashSet};

    use super::{int_key_scalar_fallback_rows, reset_int_key_scalar_fallback_rows};

    let q08_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };

    let n_rows = 16_384_usize;
    let mut g_i32_vals = Vec::with_capacity(n_rows);
    let mut d_i64_vals = Vec::with_capacity(n_rows);
    let mut expected_q08: HashMap<Option<i32>, HashSet<i64>> = HashMap::new();
    for r in 0..n_rows {
        let g = i32::try_from((r * 17) % 128).expect("fits i32");
        let v = i64::try_from((r * 31) % 2_048).expect("fits i64");
        g_i32_vals.push(g);
        d_i64_vals.push(v);
        expected_q08.entry(Some(g)).or_default().insert(v);
    }
    let g_i32_arr = Int32Array::from(g_i32_vals);
    let d_i64_arr = Int64Array::from(d_i64_vals);

    let mut g_nullable_vals: Vec<Option<i32>> = Vec::with_capacity(4_096);
    let mut d_nullable_vals: Vec<Option<i64>> = Vec::with_capacity(4_096);
    for r in 0..4_096_usize {
        let g = (!r.is_multiple_of(19)).then(|| i32::try_from((r * 13) % 128).expect("fits i32"));
        let v = (!r.is_multiple_of(23)).then(|| i64::try_from((r * 29) % 2_048).expect("fits i64"));
        g_nullable_vals.push(g);
        d_nullable_vals.push(v);
        let entry = expected_q08.entry(g).or_default();
        if let Some(val) = v {
            entry.insert(val);
        }
    }
    let g_nullable_arr = Int32Array::from(g_nullable_vals);
    let d_nullable_arr = Int64Array::from(d_nullable_vals);

    reset_int_key_scalar_fallback_rows();
    let mut q08_w0 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(pool), None, 0);
    let mut q08_w1 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(pool), None, 1);
    ingest_arrow_i32_i64_tiles(&mut q08_w0, &g_i32_arr, &d_i64_arr);
    ingest_arrow_i32_i64_tiles(&mut q08_w1, &g_nullable_arr, &d_nullable_arr);
    assert_eq!(
        int_key_scalar_fallback_rows(),
        0,
        "Arrow-backed Int32/Int64 tiles must use once-per-tile typed slice resolution with zero scalar fallback"
    );

    let (q08_batch, q08_res) = merge_workers_parallel(
        q08_spec,
        vec![q08_w0, q08_w1],
        AggregateOutputMode::Single,
        Arc::clone(pool),
        2,
        None,
        None,
    )
    .await
    .expect("q08 merge");
    let q08_keys = q08_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("i32 keys");
    let q08_counts = q08_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 counts");
    assert_eq!(q08_batch.num_rows(), expected_q08.len());
    for row in 0..q08_batch.num_rows() {
        let k = (!q08_keys.is_null(row)).then(|| q08_keys.value(row));
        let expected_cnt = i64::try_from(expected_q08[&k].len()).expect("fits i64");
        assert_eq!(
            q08_counts.value(row),
            expected_cnt,
            "mismatch for key {k:?}"
        );
    }
    drop(q08_batch);
    drop(q08_res);
    assert_eq!(pool.reserved(), 0);
}

/// Ingests one `VarBinView` dictionary slice into `worker` in 1,024-row tiles
/// and records expected distinct values into `expected`.
fn ingest_q13_vbv_dict_slice(
    worker: &mut FusedDistinctAggregator,
    dict_opts: &[Option<String>],
    vbv_dict: &Arc<crate::storage::CachedDecodedVarBinView>,
    validity: &vortex::mask::Mask,
    stride_code: usize,
    stride_val: usize,
    expected: &mut std::collections::HashMap<Option<String>, std::collections::HashSet<i64>>,
) {
    let mut codes = Vec::with_capacity(4_096);
    let mut vals = Vec::with_capacity(4_096);
    for r in 0..4_096_usize {
        let c = u32::try_from((r * stride_code) % dict_opts.len()).expect("fits u32");
        let v = i64::try_from((r * stride_val) % 1_024).expect("fits i64");
        codes.push(c);
        vals.push(v);
        expected
            .entry(dict_opts[c as usize].clone())
            .or_default()
            .insert(v);
    }
    let vals_arr = Int64Array::from(vals);
    for off in (0..4_096).step_by(1_024) {
        worker
            .ingest_tile(
                1_024,
                &[
                    Some(TileColumn::DictVarBinViewU32 {
                        dict: vbv_dict,
                        validity,
                        entry_hashes: None,
                        codes: PrimitiveTile {
                            values: &codes[off..off + 1_024],
                            validity: TileValidity::AllValid,
                        },
                    }),
                    Some(TileColumn::Arrow {
                        array: &vals_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("vbv dict tile");
    }
}

/// Ingests the 8,192-row `FlatDict` slice into `worker` and updates `expected`.
fn ingest_q13_flat_dict_slice(
    worker: &mut FusedDistinctAggregator,
    dict_strings: &[String],
    expected: &mut std::collections::HashMap<Option<String>, std::collections::HashSet<i64>>,
) {
    let dict_refs: Vec<&str> = dict_strings.iter().map(String::as_str).collect();
    let flat_dict = make_test_flat_dict(&dict_refs);
    let mut codes = Vec::with_capacity(8_192);
    let mut vals = Vec::with_capacity(8_192);
    for r in 0..8_192_usize {
        let c = u32::try_from((r * 7) % dict_strings.len()).expect("fits u32");
        let v = i64::try_from((r * 19) % 1_024).expect("fits i64");
        codes.push(c);
        vals.push(v);
        expected
            .entry(Some(dict_strings[c as usize].clone()))
            .or_default()
            .insert(v);
    }
    let vals_arr = Int64Array::from(vals);
    for off in (0..8_192).step_by(1_024) {
        worker
            .ingest_tile(
                1_024,
                &[
                    Some(TileColumn::DictFlatU32 {
                        dict: &flat_dict,
                        codes: PrimitiveTile {
                            values: &codes[off..off + 1_024],
                            validity: TileValidity::AllValid,
                        },
                    }),
                    Some(TileColumn::Arrow {
                        array: &vals_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("w0 flat dict tile");
    }
}

/// Verifies Q13-shape multi-dictionary (`FlatDict` + `CachedDecodedVarBinView`)
/// zero-copy `GroupedDict` execution skips `BoundedStringInterner` and settles
/// all reservations to zero.
async fn assert_q13_dict_string_zero_copy_parity(pool: &Arc<dyn MemoryPool>) {
    use std::collections::{HashMap, HashSet};
    use vortex::array::arrays::VarBinViewArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;

    use crate::storage::CachedDecodedVarBinView;

    let q13_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };

    let dict1_strings: Vec<String> = (0..64).map(|i| format!("search_phrase_{i:03}")).collect();
    let dict2_opts: Vec<Option<String>> = (32..96)
        .map(|i| Some(format!("search_phrase_{i:03}")))
        .collect();
    let vbv_dict_2 = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(dict2_opts.iter().filter_map(|s| s.as_deref())),
    ));
    let vbv_dict_2_mask = Mask::new_true(dict2_opts.len());

    let mut dict3_opts: Vec<Option<String>> = vec![None];
    dict3_opts.extend((0..63).map(|i| Some(format!("search_phrase_{i:03}"))));
    let vbv_dict_3 = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter(
            dict3_opts.iter().map(Option::as_deref),
            DType::Utf8(Nullability::Nullable),
        ),
    ));
    let vbv_dict_3_mask = Mask::from_iter((0..dict3_opts.len()).map(|i| i != 0));

    let mut expected_q13: HashMap<Option<String>, HashSet<i64>> = HashMap::new();
    let mut q13_w0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(pool), None, 0);
    let mut q13_w1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(pool), None, 1);

    ingest_q13_flat_dict_slice(&mut q13_w0, &dict1_strings, &mut expected_q13);
    ingest_q13_vbv_dict_slice(
        &mut q13_w0,
        &dict2_opts,
        &vbv_dict_2,
        &vbv_dict_2_mask,
        11,
        23,
        &mut expected_q13,
    );
    ingest_q13_vbv_dict_slice(
        &mut q13_w1,
        &dict3_opts,
        &vbv_dict_3,
        &vbv_dict_3_mask,
        5,
        37,
        &mut expected_q13,
    );

    assert_eq!(q13_w0.str_interner_calls(), 0);
    assert_eq!(q13_w1.str_interner_calls(), 0);
    assert_eq!(q13_w0.arena_allocated_bytes(), 0);
    assert_eq!(q13_w1.arena_allocated_bytes(), 0);

    let (q13_batch, q13_res) = merge_workers_parallel(
        q13_spec,
        vec![q13_w0, q13_w1],
        AggregateOutputMode::Single,
        Arc::clone(pool),
        2,
        None,
        None,
    )
    .await
    .expect("q13 merge");
    let q13_keys = q13_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 keys");
    let q13_counts = q13_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 counts");
    assert_eq!(q13_batch.num_rows(), expected_q13.len());
    for row in 0..q13_batch.num_rows() {
        let k = (!q13_keys.is_null(row)).then(|| q13_keys.value(row).to_owned());
        let expected_cnt = i64::try_from(expected_q13[&k].len()).expect("fits i64");
        assert_eq!(
            q13_counts.value(row),
            expected_cnt,
            "mismatch for group key {k:?}"
        );
    }
    drop(q13_batch);
    drop(q13_res);
    assert_eq!(pool.reserved(), 0);
}

/// Deterministic realistic-scale regression test proving:
/// 1. Arrow-backed `Int32` and `Int64` group keys paired with Arrow-backed
///    `Int64` distinct values (both non-null and nullable, Q08 shape)
///    resolve to typed slices once per tile with exact parity and zero
///    scalar `extract_i64_value` fallback rows.
/// 2. Dictionary-encoded string group keys (`DictFlatU32` and
///    `DictVarBinViewU32` across multiple dictionaries with overlapping
///    values and NULLs, Q13 shape) stay in zero-copy `GroupedDict` mode
///    with exact parity and zero `BoundedStringInterner::try_intern` calls.
/// 3. All memory reservations release cleanly (`pool.reserved() == 0`).
///
/// # Panics
///
/// Panics if ingestion, merging, parity, fallback counters, or memory
/// pool assertions fail.
#[tokio::test]
async fn distinct_arrow_backed_int_key_uses_bulk_slice_and_dict_key_skips_interner() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    assert_q08_arrow_int_bulk_slice_parity(&pool).await;
    assert_q13_dict_string_zero_copy_parity(&pool).await;
}

/// Verifies `DictMergeTable` flat row-major storage, logarithmic reservation
/// growth, exact count parity across 55,000 groups, and zero residual pool.
fn assert_dict_merge_table_55k_flat_counts(
    pool: &Arc<dyn MemoryPool>,
    hasher: &LocalByteHasher,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
) {
    use vortex::array::arrays::VarBinViewArray;

    use super::{DictCodeRef, DictMergeTable, DictRegistry, IngestBudget};
    use crate::oracle::fused::merge::TrackedReservation;
    use crate::storage::CachedDecodedVarBinView;

    const NUM_GROUPS: usize = 55_000;
    let group_strs: Vec<String> = (0..NUM_GROUPS)
        .map(|i| format!("dict-group-{i:06}"))
        .collect();
    let vbv_groups = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(group_strs.iter().map(String::as_str)),
    ));
    let group_hashes: Vec<u64> = group_strs
        .iter()
        .map(|s| hasher.hash_bytes(s.as_bytes()))
        .collect();

    let mut reg_res = TrackedReservation::new("test_dict_registry", pool);
    let mut dicts = DictRegistry::for_worker(0);
    let dict_id = {
        let mut budget = IngestBudget::new(&mut reg_res, 0);
        dicts
            .register_cached_vbv(&vbv_groups, &mut budget)
            .expect("register group dict")
    };

    let init_cap = 16usize;
    let mut tracked = TrackedReservation::new("test_dict_merge_table", pool);
    let est =
        DictMergeTable::estimate_capacity_bytes(init_cap, rider_kinds.len(), num_distincts, false);
    tracked.sync_exact(est).expect("initial reserve");
    let mut table =
        DictMergeTable::with_capacity(init_cap, rider_kinds.len(), num_distincts, false);
    tracked
        .sync_exact(table.allocated_bytes())
        .expect("sync initial");

    for (i, &group_hash) in group_hashes.iter().enumerate() {
        let code = u32::try_from(i).expect("group code fits in u32");
        let slot = table
            .try_probe_or_insert(
                DictCodeRef::new(dict_id, code),
                group_hash,
                rider_kinds,
                &dicts,
                &mut tracked,
                0,
            )
            .expect("insert group");
        table.add_distinct_count(slot, 0, (i as u64) % 97 + 1);
        table.add_distinct_count(slot, 1, (i as u64) % 13 + 2);
    }
    let grows_after_insert = table.reservation_grows;
    assert!(
        grows_after_insert <= 32,
        "expected logarithmic reservation grows for {NUM_GROUPS} groups, got {grows_after_insert}"
    );

    for (i, &group_hash) in group_hashes.iter().enumerate().take(1_000) {
        let code = u32::try_from(i).expect("group code fits in u32");
        let slot = table
            .try_probe_or_insert(
                DictCodeRef::new(dict_id, code),
                group_hash,
                rider_kinds,
                &dicts,
                &mut tracked,
                0,
            )
            .expect("re-probe existing group");
        table.add_distinct_count(slot, 0, 5);
        table.add_distinct_count(slot, 1, 7);
    }
    assert_eq!(table.reservation_grows, grows_after_insert);

    let drained = table
        .try_drain_groups(&mut tracked, None)
        .expect("drain 55,000 groups");
    assert_eq!(drained.len(), NUM_GROUPS);
    for g in &drained {
        let idx = g.key.code as usize;
        let expected_c0 = (idx as u64) % 97 + 1 + if idx < 1_000 { 5 } else { 0 };
        let expected_c1 = (idx as u64) % 13 + 2 + if idx < 1_000 { 7 } else { 0 };
        assert_eq!(g.distinct_counts, vec![expected_c0, expected_c1]);
        assert_eq!(g.riders.len(), 1);
    }
    drop((drained, tracked, dicts, reg_res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies tight-pool OOM on [`DictMergeTable`] fails with
/// `ResourcesExhausted` and releases all reservations cleanly.
fn assert_dict_merge_table_tight_pool_oom(
    hasher: &LocalByteHasher,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
) {
    use vortex::array::arrays::VarBinViewArray;

    use super::{DictCodeRef, DictMergeTable, DictRegistry, IngestBudget};
    use crate::oracle::fused::merge::TrackedReservation;
    use crate::storage::CachedDecodedVarBinView;

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(192 * 1024));
    let mut tight_reg_res = TrackedReservation::new("test_tight_reg", &tight_pool);
    let mut tight_dicts = DictRegistry::for_worker(0);
    let mut tight_table_res = TrackedReservation::new("test_tight_merge", &tight_pool);
    let tight_dict_id = {
        let mut budget = IngestBudget::new(&mut tight_reg_res, 0);
        let small_vbv = Arc::new(CachedDecodedVarBinView::new_uncached(
            VarBinViewArray::from_iter_str(
                (0..4_096).map(|i| format!("k{i:04}")).collect::<Vec<_>>(),
            ),
        ));
        tight_dicts
            .register_cached_vbv(&small_vbv, &mut budget)
            .expect("register small dict")
    };
    let mut tight_table =
        DictMergeTable::with_capacity(16, rider_kinds.len(), num_distincts, false);
    tight_table_res
        .sync_exact(tight_table.allocated_bytes())
        .expect("sync tight initial");
    let mut saw_oom = false;
    for i in 0..4_096usize {
        let gk = DictCodeRef::new(tight_dict_id, u32::try_from(i).expect("fits u32"));
        let h = hasher.hash_bytes(format!("k{i:04}").as_bytes());
        match tight_table.try_probe_or_insert(
            gk,
            h,
            rider_kinds,
            &tight_dicts,
            &mut tight_table_res,
            0,
        ) {
            Ok(_) => {}
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_oom = true;
                break;
            }
            Err(other) => panic!("unexpected non-OOM error: {other}"),
        }
    }
    assert!(saw_oom);
    drop((tight_table, tight_table_res, tight_dicts, tight_reg_res));
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies global `COUNT(DISTINCT)` on `TileColumn::DictVarBinViewU32` takes
/// the L1 code-bitmap dedup path with zero interner fallback, exact parity,
/// unbinding cleanup, and clean tight-pool OOM refusal.
fn assert_global_varbinview_bitmap_dedup_parity(
    pool: &Arc<dyn MemoryPool>,
    hasher: &LocalByteHasher,
) {
    use std::collections::HashSet;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    use crate::storage::CachedDecodedVarBinView;

    const DICT_LEN: usize = 256;
    const TOTAL_ROWS: usize = 50_000;
    let dict_entries: Vec<Option<String>> = (0..DICT_LEN)
        .map(|i| (!i.is_multiple_of(16)).then(|| format!("url://host.example/path/{}", i % 192)))
        .collect();
    let vbv_arr =
        VarBinViewArray::from_iter_nullable_str(dict_entries.iter().map(Option::as_deref));
    let dict_validity = Mask::from_iter(dict_entries.iter().map(Option::is_some));
    let entry_hashes: Vec<u64> = dict_entries
        .iter()
        .map(|o| o.as_deref().map_or(0, |s| hasher.hash_bytes(s.as_bytes())))
        .collect();
    let cached_vbv = Arc::new(CachedDecodedVarBinView::new_uncached(vbv_arr));
    let global_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };

    let mut agg = FusedDistinctAggregator::new(global_spec.clone(), Arc::clone(pool), None);
    let mut expected_set: HashSet<&str> = HashSet::new();
    let mut codes_buf: Vec<u32> = Vec::with_capacity(1_024);
    let mut mask_buf: Vec<bool> = Vec::with_capacity(1_024);
    let (mut row, mut tile_idx) = (0usize, 0usize);
    while row < TOTAL_ROWS {
        let len = (TOTAL_ROWS - row).min(1_024);
        codes_buf.clear();
        mask_buf.clear();
        let use_mask = tile_idx % 2 == 1;
        for r in 0..len {
            let g_row = row + r;
            let code = u32::try_from((g_row * 37 + 11) % DICT_LEN).expect("fits u32");
            codes_buf.push(code);
            let valid = !use_mask || !g_row.is_multiple_of(5);
            mask_buf.push(valid);
            if valid && let Some(s) = dict_entries[code as usize].as_deref() {
                expected_set.insert(s);
            }
        }
        let validity = if use_mask {
            TileValidity::Mask(&mask_buf)
        } else {
            TileValidity::AllValid
        };
        agg.ingest_tile(
            len,
            &[Some(TileColumn::DictVarBinViewU32 {
                dict: &cached_vbv,
                validity: &dict_validity,
                entry_hashes: Some(&entry_hashes),
                codes: PrimitiveTile {
                    values: &codes_buf,
                    validity,
                },
            })],
        )
        .expect("ingest DictVarBinViewU32 tile");
        row += len;
        tile_idx += 1;
    }

    assert_eq!(agg.str_interner_calls(), 0);
    assert!(agg.dict_code_dedup_skips() > 40_000);
    assert_eq!(Arc::strong_count(&cached_vbv), 2);
    agg.unbind_dict_caches();
    assert_eq!(Arc::strong_count(&cached_vbv), 1);
    let out = agg.finish_final().expect("finish global DictVarBinViewU32");
    let got_cnt = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(
        got_cnt,
        i64::try_from(expected_set.len()).expect("fits i64")
    );
    drop(out);
    assert_eq!(pool.reserved(), 0);

    assert_global_varbinview_tight_pool_oom(
        global_spec,
        &cached_vbv,
        &dict_validity,
        &entry_hashes,
        DICT_LEN,
    );
}

/// Verifies global `DictVarBinViewU32` distinct rejects a 512-byte tight pool
/// with `ResourcesExhausted` and settles all reservations to zero.
fn assert_global_varbinview_tight_pool_oom(
    global_spec: FusedDistinctSpec,
    cached_vbv: &Arc<crate::storage::CachedDecodedVarBinView>,
    dict_validity: &vortex::mask::Mask,
    entry_hashes: &[u64],
    dict_len: usize,
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut tight_agg = FusedDistinctAggregator::new(global_spec, Arc::clone(&tight_pool), None);
    let all_codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
    let res = tight_agg.ingest_tile(
        all_codes.len(),
        &[Some(TileColumn::DictVarBinViewU32 {
            dict: cached_vbv,
            validity: dict_validity,
            entry_hashes: Some(entry_hashes),
            codes: PrimitiveTile {
                values: &all_codes,
                validity: TileValidity::AllValid,
            },
        })],
    );
    assert!(matches!(res, Err(DataFusionError::ResourcesExhausted(_))));
    drop(tight_agg);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Realistic-scale regression test verifying:
/// 1. [`DictMergeTable`] stores rider and distinct-count states in flat
///    row-major vectors so inserting 55,000 distinct dictionary groups triggers
///    governed-memory `try_grow_to` logarithmically (on geometric resizes only,
///    never per group), preserves exact count parity, and returns
///    `pool.reserved() == 0` on both success and tight-pool OOM.
/// 2. [`ingest_global_bytes_distinct`] admits `DictVarBinViewU32` directly on
///    its L1 code-bitmap dedup path (respecting dictionary-entry NULLs, code
///    validity masks, and precomputed `entry_hashes`) with zero fallback to
///    `BoundedStringInterner` / `push_bytes_with_hash`, exact parity, and
///    `pool.reserved() == 0` on both success and tight-pool OOM.
#[test]
fn dict_merge_table_flat_counts_and_global_varbinview_bitmap_dedup_parity() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let rider_kinds = [RiderKind::CountStar];
    assert_dict_merge_table_55k_flat_counts(&pool, &hasher, &rider_kinds, 2);
    assert_dict_merge_table_tight_pool_oom(&hasher, &rider_kinds, 2);
    assert_global_varbinview_bitmap_dedup_parity(&pool, &hasher);
}

/// Grouped `Final`/`Single` count-only dedup across 600,000 pairs (above
/// `DISTINCT_PARALLEL_THRESHOLD`, so parallel sub-bucket workers run) with NULL group keys,
/// repeated pairs, and forced shared hashes must match a `HashSet` oracle
/// exactly, while a tight pool refuses with `ResourcesExhausted` and settles
/// `pool.reserved() == 0`. The scratch fast path that skips per-pair growth
/// arithmetic is also driven through repeated table and vector growth.
///
/// # Panics
///
/// Panics if any dedup result, refusal, or reservation balance deviates from
/// the oracle.
#[test]
fn grouped_distinct_final_count_only_folds_directly_without_retaining_pairs() {
    use std::collections::{HashMap, HashSet};

    use super::super::merge::{BYTE_HASHER_SEED, ByteArena, Int64GroupKey};
    use super::{DedupContext, DistinctDedupScratch, DistinctPair};

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    let n_unique: i64 = 300_000;
    let mut pairs: Vec<DistinctPair<Int64GroupKey, i64>> = Vec::new();
    let mut oracle: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    for dup in 0..2_i64 {
        for i in 0..n_unique {
            let group = if i % 97 == 0 { None } else { Some(i % 61) };
            let val = i / 3;
            let pair = if i % 100 == 0 {
                DistinctPair::new(Int64GroupKey(group), val, 0xABCD_EF01_2345_6789)
            } else {
                DistinctPair::from_key_val(Int64GroupKey(group), val, &arena, &hasher)
            };
            pairs.push(pair);
            if dup == 0 {
                oracle.entry(group).or_default().insert(val);
            }
        }
    }
    // Forced-collision pairs can alias a non-forced pair only by hash, never by
    // (key, val), so the oracle above stays exact.
    let expected: HashMap<Option<i64>, u64> = oracle
        .iter()
        .map(|(g, s)| (*g, u64::try_from(s.len()).expect("fits")))
        .collect();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: None,
        partition_plan: PartitionPlan::default_plan(),
        owner_share: test_owner_share(&pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut got: HashMap<Option<i64>, u64> = HashMap::new();
    DistinctPartitionChunks::I64(vec![pairs.clone()])
        .dedup_counts(&ctx, |k, c| {
            *got.entry(k.0).or_default() += c;
            Ok(())
        })
        .expect("grouped final count dedup");
    assert_eq!(got, expected);
    assert_eq!(pool.reserved(), 0);

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    let tight_ctx = DedupContext {
        memory_pool: &tight,
        owner_share: test_owner_share(&tight, 1),
        phase_grant: None,
        ..ctx
    };
    let err = DistinctPartitionChunks::I64(vec![pairs.clone()])
        .dedup_counts(&tight_ctx, |_, _| Ok(()))
        .expect_err("tight pool must refuse");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight.reserved(), 0);

    let scratch_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let mut tracked = super::super::merge::TrackedReservation::new("scratch", &scratch_pool);
    let mut scratch = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(4);
    let mut accepted: HashSet<(Option<i64>, i64)> = HashSet::new();
    for pair in &pairs {
        let inserted = scratch
            .try_insert_pair(*pair, &arena, &mut tracked, 0)
            .expect("scratch insert");
        assert_eq!(inserted, accepted.insert((pair.key.0, pair.val)));
    }
    let unique: usize = oracle.values().map(HashSet::len).sum();
    assert_eq!(accepted.len(), unique);
}

