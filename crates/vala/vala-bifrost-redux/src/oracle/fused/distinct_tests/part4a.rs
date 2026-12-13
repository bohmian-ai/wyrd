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
    use std::collections::{HashMap, HashSet};
    use vortex::array::arrays::VarBinViewArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;

    use super::{int_key_scalar_fallback_rows, reset_int_key_scalar_fallback_rows};
    use crate::storage::CachedDecodedVarBinView;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));

    // ---------------------------------------------------------------------
    // 1. Q08 shape: Arrow-backed Int32 + Int64 group keys with Int64
    //    distinct values (non-null and nullable) — zero scalar fallback.
    // ---------------------------------------------------------------------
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
        let g = if r % 19 == 0 {
            None
        } else {
            Some(i32::try_from((r * 13) % 128).expect("fits i32"))
        };
        let v = if r % 23 == 0 {
            None
        } else {
            Some(i64::try_from((r * 29) % 2_048).expect("fits i64"))
        };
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
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q08_w1 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 1);

    // Ingest non-null Arrow Int32 group + Arrow Int64 distinct in 1,024-row tiles.
    let mut off = 0usize;
    while off < n_rows {
        let len = (n_rows - off).min(1_024);
        q08_w0
            .ingest_tile(
                len,
                &[
                    Some(TileColumn::Arrow {
                        array: &g_i32_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                    Some(TileColumn::Arrow {
                        array: &d_i64_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("non-null arrow int32 tile");
        off += len;
    }
    // Ingest nullable Arrow Int32 group + Arrow Int64 distinct on worker 1.
    let mut null_off = 0usize;
    while null_off < 4_096 {
        let len = (4_096 - null_off).min(1_024);
        q08_w1
            .ingest_tile(
                len,
                &[
                    Some(TileColumn::Arrow {
                        array: &g_nullable_arr,
                        offset: null_off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                    Some(TileColumn::Arrow {
                        array: &d_nullable_arr,
                        offset: null_off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("nullable arrow int32 tile");
        null_off += len;
    }
    assert_eq!(
        int_key_scalar_fallback_rows(),
        0,
        "Arrow-backed Int32/Int64 tiles must use once-per-tile typed slice resolution with zero scalar fallback"
    );

    let (q08_batch, q08_res) = merge_workers_parallel(
        q08_spec,
        vec![q08_w0, q08_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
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

    // ---------------------------------------------------------------------
    // 2. Q13 shape: dictionary-encoded string group keys across multiple
    //    dictionaries (FlatDict + CachedDecodedVarBinView) paired with
    //    Arrow-backed Int64 distinct values — zero BoundedStringInterner.
    // ---------------------------------------------------------------------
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
    let dict1_refs: Vec<&str> = dict1_strings.iter().map(String::as_str).collect();
    let flat_dict_1 = make_test_flat_dict(&dict1_refs);

    // Second dictionary overlaps half of dict1 strings (at different code
    // positions) and adds 32 new strings, backed by CachedDecodedVarBinView.
    let dict2_strings: Vec<String> = (32..96).map(|i| format!("search_phrase_{i:03}")).collect();
    let vbv_dict_2 = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(dict2_strings.iter().map(String::as_str)),
    ));
    let vbv_dict_2_mask = Mask::new_true(dict2_strings.len());

    // Third dictionary with a NULL entry at code 0, backed by CachedDecodedVarBinView.
    let mut dict3_opts: Vec<Option<String>> = vec![None];
    for i in 0..63 {
        dict3_opts.push(Some(format!("search_phrase_{i:03}")));
    }
    let vbv_dict_3 = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter(
            dict3_opts.iter().map(|s| s.as_deref()),
            DType::Utf8(Nullability::Nullable),
        ),
    ));
    let vbv_dict_3_mask = Mask::from_iter((0..dict3_opts.len()).map(|i| i != 0));

    let mut expected_q13: HashMap<Option<String>, HashSet<i64>> = HashMap::new();
    let mut q13_w0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q13_w1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);

    // Worker 0, slice A: FlatDict (8,192 rows).
    let mut codes_a = Vec::with_capacity(8_192);
    let mut vals_a = Vec::with_capacity(8_192);
    for r in 0..8_192_usize {
        let c = u32::try_from((r * 7) % dict1_strings.len()).expect("fits u32");
        let v = i64::try_from((r * 19) % 1_024).expect("fits i64");
        codes_a.push(c);
        vals_a.push(v);
        expected_q13
            .entry(Some(dict1_strings[c as usize].clone()))
            .or_default()
            .insert(v);
    }
    let vals_a_arr = Int64Array::from(vals_a);
    for off in (0..8_192).step_by(1_024) {
        q13_w0
            .ingest_tile(
                1_024,
                &[
                    Some(TileColumn::DictFlatU32 {
                        dict: &flat_dict_1,
                        codes: PrimitiveTile {
                            values: &codes_a[off..off + 1_024],
                            validity: TileValidity::AllValid,
                        },
                    }),
                    Some(TileColumn::Arrow {
                        array: &vals_a_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("w0 flat dict tile");
    }

    // Worker 0, slice B: VarBinView dict (4,096 rows).
    let mut codes_b = Vec::with_capacity(4_096);
    let mut vals_b = Vec::with_capacity(4_096);
    for r in 0..4_096_usize {
        let c = u32::try_from((r * 11) % dict2_strings.len()).expect("fits u32");
        let v = i64::try_from((r * 23) % 1_024).expect("fits i64");
        codes_b.push(c);
        vals_b.push(v);
        expected_q13
            .entry(Some(dict2_strings[c as usize].clone()))
            .or_default()
            .insert(v);
    }
    let vals_b_arr = Int64Array::from(vals_b);
    for off in (0..4_096).step_by(1_024) {
        q13_w0
            .ingest_tile(
                1_024,
                &[
                    Some(TileColumn::DictVarBinViewU32 {
                        dict: &vbv_dict_2,
                        validity: &vbv_dict_2_mask,
                        entry_hashes: None,
                        codes: PrimitiveTile {
                            values: &codes_b[off..off + 1_024],
                            validity: TileValidity::AllValid,
                        },
                    }),
                    Some(TileColumn::Arrow {
                        array: &vals_b_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("w0 vbv dict tile");
    }

    // Worker 1: VarBinView dict with nullable value at code 0 (4,096 rows).
    let mut codes_c = Vec::with_capacity(4_096);
    let mut vals_c = Vec::with_capacity(4_096);
    for r in 0..4_096_usize {
        let c = u32::try_from((r * 5) % dict3_opts.len()).expect("fits u32");
        let v = i64::try_from((r * 37) % 1_024).expect("fits i64");
        codes_c.push(c);
        vals_c.push(v);
        expected_q13
            .entry(dict3_opts[c as usize].clone())
            .or_default()
            .insert(v);
    }
    let vals_c_arr = Int64Array::from(vals_c);
    for off in (0..4_096).step_by(1_024) {
        q13_w1
            .ingest_tile(
                1_024,
                &[
                    Some(TileColumn::DictVarBinViewU32 {
                        dict: &vbv_dict_3,
                        validity: &vbv_dict_3_mask,
                        entry_hashes: None,
                        codes: PrimitiveTile {
                            values: &codes_c[off..off + 1_024],
                            validity: TileValidity::AllValid,
                        },
                    }),
                    Some(TileColumn::Arrow {
                        array: &vals_c_arr,
                        offset: off,
                        mask_offset: 0,
                        ancestor_mask: None,
                    }),
                ],
            )
            .expect("w1 nullable vbv dict tile");
    }

    assert_eq!(
        q13_w0.str_interner_calls(),
        0,
        "FlatDict + VarBinView dict keys must skip BoundedStringInterner::try_intern"
    );
    assert_eq!(
        q13_w1.str_interner_calls(),
        0,
        "nullable VarBinView dict keys must skip BoundedStringInterner::try_intern"
    );
    assert_eq!(
        q13_w0.arena_allocated_bytes(),
        0,
        "zero-copy GroupedDict worker 0 must not allocate ByteArena bytes"
    );
    assert_eq!(
        q13_w1.arena_allocated_bytes(),
        0,
        "zero-copy GroupedDict worker 1 must not allocate ByteArena bytes"
    );

    let (q13_batch, q13_res) = merge_workers_parallel(
        q13_spec,
        vec![q13_w0, q13_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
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
    use std::collections::HashSet;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    use super::{DictCodeRef, DictMergeTable, DictRegistry, IngestBudget};
    use crate::oracle::fused::merge::TrackedReservation;
    use crate::storage::CachedDecodedVarBinView;

    // -------------------------------------------------------------------------
    // Part 1: DictMergeTable flat storage, logarithmic reservation growth, and
    // exact parity + OOM cleanup across 55,000 distinct dictionary groups.
    // -------------------------------------------------------------------------
    const NUM_GROUPS: usize = 55_000;
    const DICT_LEN: usize = 256;
    const TOTAL_ROWS: usize = 50_000;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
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

    let mut reg_res = TrackedReservation::new("test_dict_registry", &pool);
    let mut dicts = DictRegistry::for_worker(0);
    let dict_id = {
        let mut budget = IngestBudget::new(&mut reg_res, 0);
        dicts
            .register_cached_vbv(&vbv_groups, &mut budget)
            .expect("register group dict")
    };

    let rider_kinds = vec![RiderKind::CountStar];
    let num_distincts = 2usize;
    let init_cap = 16usize;
    let mut tracked = TrackedReservation::new("test_dict_merge_table", &pool);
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
        let gk = DictCodeRef::new(dict_id, code);
        let slot = table
            .try_probe_or_insert(gk, group_hash, &rider_kinds, &dicts, &mut tracked, 0)
            .expect("insert group");
        table.add_distinct_count(slot, 0, (i as u64) % 97 + 1);
        table.add_distinct_count(slot, 1, (i as u64) % 13 + 2);
    }
    let grows_after_insert = table.reservation_grows;
    assert!(
        grows_after_insert <= 32,
        "expected logarithmic reservation grows for {NUM_GROUPS} groups, got {grows_after_insert}"
    );

    // Re-probe 1,000 existing groups: must add zero reservation grows and
    // accumulate distinct counts onto existing slots.
    for (i, &group_hash) in group_hashes.iter().enumerate().take(1_000) {
        let code = u32::try_from(i).expect("group code fits in u32");
        let gk = DictCodeRef::new(dict_id, code);
        let slot = table
            .try_probe_or_insert(gk, group_hash, &rider_kinds, &dicts, &mut tracked, 0)
            .expect("re-probe existing group");
        table.add_distinct_count(slot, 0, 5);
        table.add_distinct_count(slot, 1, 7);
    }
    assert_eq!(
        table.reservation_grows, grows_after_insert,
        "re-probing existing groups must not trigger reservation growth"
    );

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
    drop(drained);
    drop(tracked);
    drop(dicts);
    drop(reg_res);
    assert_eq!(
        pool.reserved(),
        0,
        "pool must return to 0 after DictMergeTable success path"
    );

    // Tight-pool OOM check on DictMergeTable: must fail cleanly with
    // ResourcesExhausted and release all reservations on drop.
    {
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
                &rider_kinds,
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
        assert!(
            saw_oom,
            "tight pool must trigger ResourcesExhausted during DictMergeTable growth"
        );
        drop(tight_table);
        drop(tight_table_res);
        drop(tight_dicts);
        drop(tight_reg_res);
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool must return to 0 after DictMergeTable OOM"
        );
    }

    // -------------------------------------------------------------------------
    // Part 2: Global COUNT(DISTINCT) on TileColumn::DictVarBinViewU32 with
    // NULL dictionary entries, NULL code masks, precomputed entry_hashes, and
    // heavy duplicates -> zero fallback to BoundedStringInterner, exact parity,
    // and pool.reserved() == 0 on success and OOM.
    // -------------------------------------------------------------------------
    let dict_entries: Vec<Option<String>> = (0..DICT_LEN)
        .map(|i| {
            if i % 16 == 0 {
                None
            } else {
                // Intentionally map 128..256 back onto a subset of strings to
                // verify cross-code string deduplication as well.
                Some(format!("url://host.example/path/{}", i % 192))
            }
        })
        .collect();
    let vbv_arr =
        VarBinViewArray::from_iter_nullable_str(dict_entries.iter().map(|o| o.as_deref()));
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

    let mut agg = FusedDistinctAggregator::new(global_spec.clone(), Arc::clone(&pool), None);
    let mut expected_set: HashSet<&str> = HashSet::new();
    let mut codes_buf: Vec<u32> = Vec::with_capacity(1_024);
    let mut mask_buf: Vec<bool> = Vec::with_capacity(1_024);

    let mut row = 0usize;
    let mut tile_idx = 0usize;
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

    assert_eq!(
        agg.str_interner_calls(),
        0,
        "DictVarBinViewU32 global distinct must never fall back to BoundedStringInterner"
    );
    assert!(
        agg.dict_code_dedup_skips() > 40_000,
        "expected >40,000 bitmap dedup skips across 50,000 rows, got {}",
        agg.dict_code_dedup_skips()
    );
    // Unbinding dict caches before dropping scan scratch must immediately
    // release the uncached Arc<CachedDecodedVarBinView> so it never outlives
    // scan scratch uncharged.
    assert_eq!(Arc::strong_count(&cached_vbv), 2);
    agg.unbind_dict_caches();
    assert_eq!(
        Arc::strong_count(&cached_vbv),
        1,
        "unbind_dict_caches must release bound uncached CachedDecodedVarBinView before scan scratch drops"
    );
    let out = agg.finish_final().expect("finish global DictVarBinViewU32");
    let got_cnt = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(
        got_cnt,
        i64::try_from(expected_set.len()).expect("fits i64"),
        "exact distinct count parity with NULL dict entries and NULL code masks"
    );
    drop(out);
    assert_eq!(
        pool.reserved(),
        0,
        "pool must return to 0 after global DictVarBinViewU32 distinct"
    );

    // Tight-pool OOM check for DictVarBinViewU32 global bitmap dedup path.
    {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
        let mut tight_agg =
            FusedDistinctAggregator::new(global_spec, Arc::clone(&tight_pool), None);
        let all_codes: Vec<u32> = (0..u32::try_from(DICT_LEN).expect("fits u32")).collect();
        let res = tight_agg.ingest_tile(
            all_codes.len(),
            &[Some(TileColumn::DictVarBinViewU32 {
                dict: &cached_vbv,
                validity: &dict_validity,
                entry_hashes: Some(&entry_hashes),
                codes: PrimitiveTile {
                    values: &all_codes,
                    validity: TileValidity::AllValid,
                },
            })],
        );
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted under tight 512B pool, got {res:?}"
        );
        drop(tight_agg);
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool must return to 0 after global DictVarBinViewU32 OOM"
        );
    }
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

