use super::*;
use std::collections::BTreeMap;

/// Class C proof: nullable `VarBinView` dictionary checks validity via
/// bitmap (`is_valid`) and borrows zero-copy bytes without reading or
/// copying bytes on null dictionary codes.
#[test]
fn nullable_varbinview_dict_validity_and_zero_copy_countwalk() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let vbv = VarBinViewArray::from_iter_nullable_str([
        Some("https://a.example/long-url-one"),
        None,
        Some("https://b.example/long-url-two"),
        None,
    ]);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("validity mask");
    let dict_slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };

    assert!(dict_slice.is_valid(0).expect("valid 0"));
    assert!(!dict_slice.is_valid(1).expect("null 1"));
    assert!(dict_slice.is_valid(2).expect("valid 2"));
    assert!(!dict_slice.is_valid(3).expect("null 3"));
    assert!(dict_slice.get_opt_bytes(1).expect("null bytes").is_none());
    assert_eq!(
        dict_slice.get_opt_bytes(0).expect("valid bytes"),
        Some(b"https://a.example/long-url-one".as_slice())
    );

    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(4);
    let codes = [0u32, 1, 2, 3, 0, 1];
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");

    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let mut acc =
        DictGroupAccumulator::new(&[DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol]);
    acc.consume_live_codes(dict_slice, &counter, &source_field, None, None, None)
        .expect("consume live codes");

    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c_star", DataType::Int64, false),
        Field::new("c_col", DataType::Int64, false),
    ]));
    let batch = acc
        .emit_batch(
            &schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let c_star = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c_star");
    let c_col = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c_col");

    let mut got: BTreeMap<Option<String>, (i64, i64)> = BTreeMap::new();
    for r in 0..batch.num_rows() {
        let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
        got.insert(k, (c_star.value(r), c_col.value(r)));
    }
    assert_eq!(
        got.get(&Some("https://a.example/long-url-one".to_owned())),
        Some(&(2, 2))
    );
    assert_eq!(
        got.get(&Some("https://b.example/long-url-two".to_owned())),
        Some(&(1, 1))
    );
    assert_eq!(got.get(&None), Some(&(3, 0)));

    // Also exercise the `key_expr = Some(...)` bitmap-filtering path on the
    // same nullable VarBinView dictionary (using Column(0) physical expr).
    let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(
        datafusion::physical_expr::expressions::Column::new("url", 0),
    );
    let vbv2 = VarBinViewArray::from_iter_nullable_str([
        Some("https://a.example/long-url-one"),
        None,
        Some("https://b.example/long-url-two"),
        None,
    ]);
    let validity2 = vbv2
        .validity()
        .and_then(|v| v.execute_mask(vbv2.len(), &mut ctx))
        .expect("validity mask");
    let dict_slice2 = DictValuesSlice::VarBinView {
        values: vbv2,
        validity: validity2,
    };
    let mut expr_acc =
        DictGroupAccumulator::new(&[DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol]);
    expr_acc
        .consume_live_codes(
            dict_slice2,
            &counter,
            &source_field,
            Some(&expr),
            None,
            None,
        )
        .expect("consume live codes with key_expr");
    let expr_batch = expr_acc
        .emit_batch(
            &schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit expr");
    let e_keys = expr_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("e_keys");
    let e_star = expr_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("e_star");
    let e_col = expr_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("e_col");
    let mut expr_got: BTreeMap<Option<String>, (i64, i64)> = BTreeMap::new();
    for r in 0..expr_batch.num_rows() {
        let k = (!e_keys.is_null(r)).then(|| e_keys.value(r).to_owned());
        expr_got.insert(k, (e_star.value(r), e_col.value(r)));
    }
    assert_eq!(expr_got, got);
}

/// Class C proof: `DictGroupAccumulator::merge_from` and
/// `merge_selected_from` reuse precomputed 64-bit hashes with ZERO
/// re-hashing (`merge_rehash_count == 0`).
#[test]
fn cached_hash_accumulator_merge_zero_rehashes() {
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let make_acc = |prefix: &str, range: std::ops::Range<usize>| {
        let values: Vec<String> = range
            .map(|i| format!("https://example.com/{prefix}/item/{i:05}"))
            .collect();
        let arrow_arr: arrow::array::ArrayRef = Arc::new(StringArray::from(values));
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        acc.consume_fallback_arrow(&arrow_arr, None, &source_field, None, None)
            .expect("consume");
        acc
    };

    let mut a = make_acc("shared", 0..100);
    let b = make_acc("shared", 50..150);
    let hashes_before = a.keys().hash_computations();
    a.merge_from(b).expect("merge_from");
    assert_eq!(
        a.keys().hash_computations(),
        hashes_before,
        "merge_from must perform zero re-hashes"
    );
    assert_eq!(a.len(), 150);

    // Also verify radix-partitioned merge_selected_from performs zero re-hashes.
    let src0 = make_acc("radix", 0..80);
    let src1 = make_acc("radix", 40..120);
    let sources = vec![src0, src1];
    let mut selected = Vec::new();
    for (s_idx, src) in sources.iter().enumerate() {
        for g_idx in 0..src.len() {
            selected.push((
                u32::try_from(s_idx).expect("src idx fits u32"),
                u32::try_from(g_idx).expect("grp idx fits u32"),
            ));
        }
    }
    let mut part = DictGroupAccumulator::with_capacity(&[DictGroupAggKind::CountStar], 120);
    part.merge_selected_from(&sources, &selected)
        .expect("merge_selected_from");
    assert_eq!(
        part.keys().hash_computations(),
        0,
        "merge_selected_from must perform zero re-hashes"
    );
    assert_eq!(part.len(), 120);

    // Verify `estimate_radix_dest_bytes` bounds actual `allocated_bytes()`
    // even when `total_dicts` is 1 or 2 (covering `Vec` min_non_zero_cap = 4).
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let ext_aggs = [DictGroupAggKind::MinSameCol {
        data_type: DataType::Utf8,
    }];
    let mut ext_sources = Vec::new();
    for dict_idx in 0..2_usize {
        let vbv = VarBinViewArray::from_iter_str([
            format!("https://example.com/dict-{dict_idx}/alpha"),
            format!("https://example.com/dict-{dict_idx}/beta"),
        ]);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut vx_ctx))
            .expect("validity");
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(2);
        counter
            .consume_tile(PrimitiveTile {
                values: &[0u32, 1],
                validity: TileValidity::AllValid,
            })
            .expect("tile");
        let mut ext_acc = DictGroupAccumulator::new(&ext_aggs);
        ext_acc
            .consume_live_codes(
                DictValuesSlice::VarBinView {
                    values: vbv,
                    validity,
                },
                &counter,
                &source_field,
                None,
                None,
                None,
            )
            .expect("live codes");
        ext_sources.push(ext_acc);
    }
    for count in [1_usize, 2] {
        let slice = &ext_sources[..count];
        let sel: Vec<(u32, u32)> = slice
            .iter()
            .enumerate()
            .flat_map(|(s, a)| {
                (0..a.len()).map(move |g| {
                    (
                        u32::try_from(s).expect("s fits u32"),
                        u32::try_from(g).expect("g fits u32"),
                    )
                })
            })
            .collect();
        let (est, arena_hint) = DictGroupAccumulator::estimate_radix_dest_bytes_cancellable(
            slice, &sel, &ext_aggs, None,
        )
        .expect("estimate");
        let mut dst =
            DictGroupAccumulator::with_capacity_and_arena(&ext_aggs, sel.len(), arena_hint);
        dst.merge_selected_from(slice, &sel).expect("merge ext");
        assert!(
            est >= dst.allocated_bytes(),
            "estimate_radix_dest_bytes ({est}) must cover actual allocated_bytes ({}) for total_dicts={count}",
            dst.allocated_bytes()
        );
    }
}

/// Class C proof: `top_k_bound` selects winning groups BEFORE materializing
/// output Arrow strings (`emitted_string_rows <= limit + offset`),
/// preserves exact `(count DESC, key ASC)` tie-breaking, NEVER prunes in
/// `Partial` mode, and matches `emit_top_k_from_partitions`.
#[test]
fn top_k_pre_materialization_selects_winning_groups_with_exact_tie_breaking() {
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let mut rows: Vec<String> = Vec::new();
    // 500 distinct keys:
    // - "k_top_00" .. "k_top_04": count = 100 - i (100, 99, 98, 97, 96)
    // - "k_tie_00" .. "k_tie_19": all tied at count = 50
    // - "k_low_000" .. "k_low_474": count = 1
    for i in 0..5 {
        for _ in 0..(100 - i) {
            rows.push(format!("https://example.com/k_top_{i:02}"));
        }
    }
    for i in 0..20 {
        for _ in 0..50 {
            rows.push(format!("https://example.com/k_tie_{i:02}"));
        }
    }
    for i in 0..475 {
        rows.push(format!("https://example.com/k_low_{i:03}"));
    }

    let arrow_arr: arrow::array::ArrayRef = Arc::new(StringArray::from(rows));
    // Put COUNT(*) at agg_idx = 1 (after MIN) to prove `count_agg_idx` is honored.
    let aggs = vec![
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
        DictGroupAggKind::CountStar,
    ];
    let mut acc = DictGroupAccumulator::new(&aggs);
    acc.consume_fallback_arrow(&arrow_arr, None, &source_field, None, None)
        .expect("consume");
    assert_eq!(acc.len(), 500);

    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("min_url", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));

    // Single mode with top_k limit = 15 (e.g. LIMIT 10 OFFSET 5),
    // count_agg_idx = 1, key ASC NULLS LAST:
    // must materialize and emit ONLY 15 string rows (5 top + 10 smallest ties).
    let asc_spec = DictTopKSpec {
        limit: 15,
        count_agg_idx: 1,
        key_tie_break: Some((false, false)),
    };
    let top_batch = acc
        .emit_batch(
            &schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            Some(asc_spec),
            None,
        )
        .expect("emit top-k");
    assert_eq!(top_batch.num_rows(), 15);
    let top_keys = top_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let expected_top_bytes: usize = (0..15).map(|i| top_keys.value(i).len()).sum();
    assert_eq!(
        top_keys.value_data().len(),
        expected_top_bytes,
        "Arrow string buffer must contain ONLY the 15 winning strings (pre-materialization Top-K)"
    );
    let top_counts = top_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("counts");

    for i in 0..5 {
        assert_eq!(
            top_keys.value(i),
            format!("https://example.com/k_top_{i:02}")
        );
        assert_eq!(
            top_counts.value(i),
            i64::try_from(100 - i).expect("count fits i64")
        );
    }
    for i in 0..10 {
        assert_eq!(
            top_keys.value(5 + i),
            format!("https://example.com/k_tie_{i:02}")
        );
        assert_eq!(top_counts.value(5 + i), 50);
    }

    // Verify DESC tie-breaking (`key_tie_break = Some((true, true))`) picks
    // the 10 lexicographically LARGEST ties (`k_tie_19` down to `k_tie_10`).
    let desc_spec = DictTopKSpec {
        limit: 15,
        count_agg_idx: 1,
        key_tie_break: Some((true, true)),
    };
    let desc_batch = acc
        .emit_batch(
            &schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            Some(desc_spec),
            None,
        )
        .expect("emit top-k desc");
    let desc_keys = desc_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("desc_keys");
    let expected_desc_bytes: usize = (0..15).map(|i| desc_keys.value(i).len()).sum();
    assert_eq!(desc_keys.value_data().len(), expected_desc_bytes);
    for i in 0..10 {
        assert_eq!(
            desc_keys.value(5 + i),
            format!("https://example.com/k_tie_{:02}", 19 - i)
        );
    }

    // Partial mode MUST NOT prune groups even when top_k is Some.
    let partial_batch = acc
        .emit_batch(
            &schema,
            &DataType::Utf8,
            AggregateOutputMode::Partial,
            Some(asc_spec),
            None,
        )
        .expect("emit partial");
    assert_eq!(partial_batch.num_rows(), 500);

    // Partitioned radix merge Top-K must match single-accumulator Top-K exactly.
    let mut buckets: Vec<Vec<(u32, u32)>> = (0..4).map(|_| Vec::new()).collect();
    for (g_idx, &h) in acc.keys().hashes().iter().enumerate() {
        buckets[((h >> 56) as usize) & 3]
            .push((0, u32::try_from(g_idx).expect("grp idx fits u32")));
    }
    let sources = vec![acc];
    let mut parts = Vec::new();
    for bucket in buckets {
        let mut p = DictGroupAccumulator::with_capacity(&aggs, bucket.len());
        p.merge_selected_from(&sources, &bucket)
            .expect("radix merge");
        parts.push(p);
    }
    let part_top = DictGroupAccumulator::emit_top_k_from_partitions(
        &parts,
        &super::super::EmitBatchOpts {
            output_schema: &schema,
            key_output_type: &DataType::Utf8,
            output_mode: AggregateOutputMode::Final,
            top_k: Some(asc_spec),
            having_count_floor: None,
            work_diag: None,
        },
        None,
        None,
    )
    .expect("emit_top_k_from_partitions");
    assert_eq!(part_top.num_rows(), 15);
    let p_keys = part_top
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("p_keys");
    assert_eq!(p_keys.value_data().len(), expected_top_bytes);
    let p_counts = part_top
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("p_counts");
    for r in 0..15 {
        assert_eq!(p_keys.value(r), top_keys.value(r));
        assert_eq!(p_counts.value(r), top_counts.value(r));
    }
}

/// Non-cheatable proof (a): dictionary-origin `GROUP BY` keys (>12 B long
/// URLs) allocate ZERO `StringArena` bytes across multi-file workers,
/// cross-worker radix merge, and Top-K compaction — and preserve exact byte
/// equality under forced identical 64-bit hash collisions.
#[test]
fn zero_copy_dict_keys_allocate_zero_string_arena_bytes_and_survive_forced_hash_collisions() {
    use arrow::datatypes::Field;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool as _};
    use vortex::array::arrays::VarBinViewArray;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
    use vortex::mask::Mask;

    use super::super::DictRegistry;
    use crate::oracle::fused::keys::GroupKeyTable;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let out_schema = Arc::new(Schema::new(vec![
        Arc::clone(&source_field),
        Arc::new(Field::new("c", DataType::Int64, false)),
    ]));
    let aggs = vec![DictGroupAggKind::CountStar];

    // File 0 and File 1 carry long (>12 B) URLs with DIFFERENT local codes
    // for the same URL strings.
    let dict0_vals: Vec<Option<String>> = (0..64)
        .map(|i| {
            Some(format!(
                "https://zero-copy.example.com/multi-file/path/segment/{i:04}"
            ))
        })
        .collect();
    let dict1_vals: Vec<Option<String>> = (0..64)
        .rev()
        .map(|i| {
            Some(format!(
                "https://zero-copy.example.com/multi-file/path/segment/{i:04}"
            ))
        })
        .collect();
    let slice0 = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(dict0_vals),
        validity: Mask::new_true(64),
    };
    let slice1 = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(dict1_vals),
        validity: Mask::new_true(64),
    };

    // Worker 0 counts codes 0..64 (1 + code rows each).
    let mut c0 = SliceCodeCounter::default();
    c0.prepare_for_dict(64);
    let mut codes0: Vec<u32> = Vec::new();
    for code in 0..64_u32 {
        for _ in 0..=(code % 7) {
            codes0.push(code);
        }
    }
    c0.consume_tile(PrimitiveTile {
        values: &codes0,
        validity: TileValidity::AllValid,
    })
    .expect("consume c0");
    let mut w0 = DictGroupAccumulator::new(&aggs);
    w0.consume_live_codes(slice0.clone(), &c0, &source_field, None, None, None)
        .expect("w0 consume");
    assert_eq!(
        w0.keys().arena().allocated_bytes(),
        0,
        "worker 0 must allocate ZERO StringArena bytes for dictionary-origin long keys"
    );

    // Worker 1 counts reversed dictionary codes (so code `63 - i` is URL `i`).
    let mut c1 = SliceCodeCounter::default();
    c1.prepare_for_dict(64);
    let mut codes1: Vec<u32> = Vec::new();
    for code in 0..64_u32 {
        for _ in 0..2 {
            codes1.push(code);
        }
    }
    c1.consume_tile(PrimitiveTile {
        values: &codes1,
        validity: TileValidity::AllValid,
    })
    .expect("consume c1");
    let mut w1 = DictGroupAccumulator::new(&aggs);
    w1.consume_live_codes(slice1.clone(), &c1, &source_field, None, None, None)
        .expect("w1 consume");
    assert_eq!(
        w1.keys().arena().allocated_bytes(),
        0,
        "worker 1 must allocate ZERO StringArena bytes for dictionary-origin long keys"
    );

    // Cross-worker radix merge into `merged`: still ZERO StringArena bytes!
    let sources = vec![w0, w1];
    let mut selected: Vec<(u32, u32)> = Vec::new();
    for (s_idx, src) in sources.iter().enumerate() {
        for g in 0..src.len() {
            selected.push((
                u32::try_from(s_idx).expect("s_idx"),
                u32::try_from(g).expect("g"),
            ));
        }
    }
    let mut merged = DictGroupAccumulator::new(&aggs);
    merged
        .merge_selected_from(&sources, &selected)
        .expect("merge_selected_from");
    assert_eq!(merged.len(), 64, "cross-file identical URLs must coalesce");
    assert_eq!(
        merged.keys().arena().allocated_bytes(),
        0,
        "merge destination must allocate ZERO StringArena bytes for dictionary-origin long keys"
    );

    // Top-K compaction: still ZERO StringArena bytes!
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        16 * 1024 * 1024,
    ))));
    let pool_dyn: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        Arc::clone(&pool) as Arc<_>;
    let mut res = FusedReservation::new("test_compact", &pool_dyn);
    let tk = DictTopKSpec {
        limit: 5,
        count_agg_idx: 0,
        key_tie_break: Some((false, false)),
    };
    let compact = merged
        .compact_to_top_k(tk, None, Some(&pool_dyn), &mut res)
        .expect("compact_to_top_k");
    assert_eq!(compact.len(), 5);
    assert_eq!(
        compact.keys().arena().allocated_bytes(),
        0,
        "Top-K compacted accumulator must allocate ZERO StringArena bytes"
    );
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // Emit only winning 5 strings and verify exact URLs and counts.
    let batch = compact
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            Some(tk),
            None,
        )
        .expect("emit batch");
    assert_eq!(batch.num_rows(), 5);
    let emitted_counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("counts");
    // Top URLs had `(code % 7 == 6) => 7` rows in w0 + `2` rows in w1 = 9.
    for r in 0..5 {
        assert_eq!(emitted_counts.value(r), 9);
    }

    // Forced identical 64-bit hash collision on two distinct >12 B dict
    // strings sharing the same 4-byte prefix must stay distinct with 0
    // StringArena bytes!
    let mut col_reg = DictRegistry::default();
    let col_slot = col_reg.register(slice0);
    let mut col_table = GroupKeyTable::new();
    let forced_hash = 0xDEAD_BEEF_CAFE_BABE_u64;
    let bytes_a = col_reg.bytes_of(col_slot, 10);
    let bytes_b = col_reg.bytes_of(col_slot, 11);
    assert_ne!(bytes_a, bytes_b);
    assert_eq!(&bytes_a[..4], &bytes_b[..4]);
    let (ga, new_a) =
        col_table.intern_dict_str_with_hash_lazy(bytes_a, forced_hash, 10, &col_reg, || col_slot);
    let (gb, new_b) =
        col_table.intern_dict_str_with_hash_lazy(bytes_b, forced_hash, 11, &col_reg, || col_slot);
    let (ga2, new_a2) =
        col_table.intern_dict_str_with_hash_lazy(bytes_a, forced_hash, 10, &col_reg, || col_slot);
    assert!(new_a && new_b && !new_a2);
    assert_ne!(
        ga, gb,
        "forced hash collision must never merge distinct dict keys"
    );
    assert_eq!(ga, ga2);
    assert_eq!(col_table.arena().allocated_bytes(), 0);
    let emitted_col = col_table
        .emit_arrow_column_selected(&DataType::Utf8, &[ga, gb], &col_reg)
        .expect("emit colliding dict keys");
    let emitted_str = emitted_col
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("StringArray");
    assert_eq!(emitted_str.value(0).as_bytes(), bytes_a);
    assert_eq!(emitted_str.value(1).as_bytes(), bytes_b);

    // Mixed DictStr vs Str forced hash collisions:
    // 1. Probing an existing DictStr with identical bytes as raw Str
    //    coalesces without allocating StringArena bytes.
    let (ga_raw, new_a_raw) = col_table.intern_bytes_with_hash(bytes_a, forced_hash, &col_reg);
    assert!(!new_a_raw && ga_raw == ga);
    assert_eq!(col_table.arena().allocated_bytes(), 0);
    // 2. Probing an existing DictStr with DIFFERENT bytes sharing the same
    //    forced hash inserts a distinct Str without coalescing.
    let bytes_c = b"https://zero-copy.example.com/raw-fallback/colliding-distinct-string";
    assert_eq!(&bytes_c[..4], &bytes_a[..4]);
    let (gc, new_c) = col_table.intern_bytes_with_hash(bytes_c, forced_hash, &col_reg);
    assert!(new_c && gc != ga && gc != gb);
    // 3. Probing an existing Str with identical bytes as DictStr coalesces.
    let dict_c_slice = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str([Some(
            std::str::from_utf8(bytes_c).expect("utf8"),
        )]),
        validity: Mask::new_true(1),
    };
    let slot_c = col_reg.register(dict_c_slice);
    let (gc_dict, new_c_dict) =
        col_table.intern_dict_str_with_hash_lazy(bytes_c, forced_hash, 0, &col_reg, || slot_c);
    assert!(!new_c_dict && gc_dict == gc);
    assert_eq!(col_table.len(), 3);
}

/// Non-cheatable proof (c): adaptive `front_light` chooses sparse vs dense
/// ordered walk by touched density (`>= 25%`), and `countwalk` collapses
/// adjacent equal derived-expression keys into single hash-table interns
/// while preserving exact counts and deferred `MIN`/`MAX`.
#[test]
fn adaptive_front_light_sparse_vs_dense_walk_and_derived_key_run_collapse() {
    use std::collections::BTreeMap;

    use arrow::array::StringBuilder;
    use arrow::datatypes::Field;
    use arrow::record_batch::RecordBatch;
    use datafusion::error::Result as DataFusionResult;
    use datafusion::logical_expr::ColumnarValue;
    use datafusion::physical_expr::PhysicalExpr;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
    use vortex::mask::Mask;

    /// Minimal deterministic prefix-extracting `PhysicalExpr` (`url[..22]`)
    /// to test adjacent equal-derived-key run collapse cleanly.
    #[derive(Debug, PartialEq, Eq, Hash)]
    struct Prefix22Expr;

    impl std::fmt::Display for Prefix22Expr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "prefix22(col0)")
        }
    }

    impl PhysicalExpr for Prefix22Expr {
        fn data_type(&self, _input_schema: &Schema) -> DataFusionResult<DataType> {
            Ok(DataType::Utf8)
        }

        fn nullable(&self, _input_schema: &Schema) -> DataFusionResult<bool> {
            Ok(true)
        }

        fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
            let arr = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("StringArray");
            let mut builder = StringBuilder::with_capacity(arr.len(), arr.len() * 22);
            for i in 0..arr.len() {
                if arr.is_null(i) {
                    builder.append_null();
                } else {
                    let s = arr.value(i);
                    builder.append_value(&s[..s.len().min(22)]);
                }
            }
            Ok(ColumnarValue::Array(Arc::new(builder.finish())))
        }

        fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
            Vec::new()
        }

        fn with_new_children(
            self: Arc<Self>,
            _children: Vec<Arc<dyn PhysicalExpr>>,
        ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
            Ok(self)
        }

        fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "prefix22(col0)")
        }
    }

    // Build a sorted 200-entry dictionary: 5 hosts × 40 paths each.
    // Every URL under host `h` shares the exact 22-byte prefix
    // `"https://host-0{h}.com/"`.
    let mut entries: Vec<Option<String>> = Vec::with_capacity(200);
    for h in 0..5_usize {
        for p in 0..40_usize {
            entries.push(Some(format!(
                "https://host-{h:02}.com/path/{p:04}/resource"
            )));
        }
    }
    let dict_slice = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(entries),
        validity: Mask::new_true(200),
    };
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let aggs = vec![
        DictGroupAggKind::CountStar,
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
        DictGroupAggKind::MaxSameCol {
            data_type: DataType::Utf8,
        },
    ];

    // 1. Sparse pass: touch only 10 of 200 codes (5% < 25%).
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(200);
    let sparse_codes: Vec<u32> = (0..10_u32).map(|i| i * 20).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &sparse_codes,
            validity: TileValidity::AllValid,
        })
        .expect("sparse consume");
    assert_eq!(counter.active_dict_len(), 200);
    assert!(!counter.is_dense(), "5% density must stay in sparse mode");
    assert_eq!(counter.touched().len(), 10);

    let mut direct_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    direct_acc
        .consume_live_codes(
            dict_slice.clone(),
            &counter,
            &source_field,
            None,
            None,
            None,
        )
        .expect("sparse flush");
    assert_eq!(direct_acc.walk_mode_counts(), (0, 1));
    counter.clear_touched();

    // 2. Dense pass with derived `Prefix22Expr`: touch 160 of 200 codes
    // (80% >= 25%, 32 codes per host). Dense ordered walk visits codes in
    // sorted order, so all 32 codes per host collapse into 1 run -> 5
    // total hash-table interns instead of 160!
    let mut dense_codes: Vec<u32> = Vec::new();
    for h in 0..5_u32 {
        for p in 0..32_u32 {
            let code = h * 40 + p;
            dense_codes.push(code);
            dense_codes.push(code); // 2 rows per live code
        }
    }
    counter
        .consume_tile(PrimitiveTile {
            values: &dense_codes,
            validity: TileValidity::AllValid,
        })
        .expect("dense consume");
    assert!(counter.is_dense(), "80% density must activate dense mode");
    assert_eq!(counter.live_code_count(), 160);
    assert!(
        counter.touched().len() < 160,
        "dense mode must stop pushing to touched list once threshold is crossed"
    );

    let expr: Arc<dyn PhysicalExpr> = Arc::new(Prefix22Expr);
    let mut derived_acc = DictGroupAccumulator::new(&aggs);
    derived_acc
        .consume_live_codes(dict_slice, &counter, &source_field, Some(&expr), None, None)
        .expect("dense derived flush");
    assert_eq!(derived_acc.walk_mode_counts(), (1, 0));
    assert_eq!(
        derived_acc.derived_key_interns(),
        5,
        "160 live codes across 5 contiguous host prefixes must collapse to exactly 5 hash-table interns"
    );
    counter.clear_touched();
    assert!(!counter.has_pending());
    // Verify dense clear zeroed every slot cleanly.
    assert!(counter.counts().iter().all(|&c| c == 0));

    // Verify exact counts and deferred MIN/MAX per host group.
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("host", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
        Field::new("mn", DataType::Utf8, true),
        Field::new("mx", DataType::Utf8, true),
    ]));
    let batch = derived_acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit derived");
    assert_eq!(batch.num_rows(), 5);
    let host_col = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("host");
    let cnt_col = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    let min_col = batch
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("min");
    let max_col = batch
        .column(3)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("max");
    let mut results: BTreeMap<String, (i64, String, String)> = BTreeMap::new();
    for r in 0..batch.num_rows() {
        results.insert(
            host_col.value(r).to_owned(),
            (
                cnt_col.value(r),
                min_col.value(r).to_owned(),
                max_col.value(r).to_owned(),
            ),
        );
    }
    for h in 0..5_usize {
        let prefix = format!("https://host-{h:02}.com/pa");
        let (cnt, mn, mx) = results.get(&prefix).expect("host group present");
        assert_eq!(*cnt, 64);
        assert_eq!(mn, &format!("https://host-{h:02}.com/path/0000/resource"));
        assert_eq!(mx, &format!("https://host-{h:02}.com/path/0031/resource"));
    }
}

/// Proves that both `consume_live_codes_with_reservation` and
/// `consume_fallback_arrow_with_reservation` use expression-aware
/// [`DerivedExprChunkEstimator`] on `concat(col, <64 KiB literal>)` under a
/// 2 MiB pool to:
/// 1. Dynamically bound `chunk_rows` so every `evaluate` call stays
///    strictly within the 2 MiB pool (`max_eval_bytes <= 2 MiB`,
///    `max_batch_rows < DERIVED_EXPR_CHUNK_ROWS`) rather than overrunning
///    with a 256-row (16 MiB) chunk 0; and
/// 2. Reject with `ResourcesExhausted` BEFORE `evaluate` is ever invoked
///    (`eval_calls == 0`) when remaining pool headroom cannot admit even a
///    single 64 KiB expanded row + arena slab, settling `pool.reserved()`
///    to `0`.
#[test]
fn expanding_derived_concat_evaluates_in_bounded_chunks_and_rejects_before_unbounded_eval() {
    use std::fmt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arrow::array::ArrayRef;
    use arrow::record_batch::RecordBatch;
    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;
    use vortex::mask::Mask;

    use super::super::DERIVED_EXPR_CHUNK_ROWS;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;

    #[derive(Debug)]
    struct BoundedEvalProbeExpr {
        inner: Arc<dyn PhysicalExpr>,
        eval_calls: Arc<AtomicUsize>,
        max_batch_rows: Arc<AtomicUsize>,
        total_evaluated_rows: Arc<AtomicUsize>,
        max_eval_bytes: Arc<AtomicUsize>,
    }

    impl fmt::Display for BoundedEvalProbeExpr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "probe({})", self.inner)
        }
    }

    impl PartialEq for BoundedEvalProbeExpr {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.inner, &other.inner)
        }
    }
    impl Eq for BoundedEvalProbeExpr {}
    impl std::hash::Hash for BoundedEvalProbeExpr {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            Arc::as_ptr(&self.inner).hash(state);
        }
    }

    impl PhysicalExpr for BoundedEvalProbeExpr {
        fn data_type(&self, input_schema: &Schema) -> DataFusionResult<DataType> {
            self.inner.data_type(input_schema)
        }

        fn nullable(&self, input_schema: &Schema) -> DataFusionResult<bool> {
            self.inner.nullable(input_schema)
        }

        fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
            let rows = batch.num_rows();
            self.eval_calls.fetch_add(1, Ordering::Relaxed);
            self.max_batch_rows.fetch_max(rows, Ordering::Relaxed);
            self.total_evaluated_rows.fetch_add(rows, Ordering::Relaxed);
            let out = self.inner.evaluate(batch)?;
            if let ColumnarValue::Array(ref arr) = out {
                self.max_eval_bytes
                    .fetch_max(arr.get_array_memory_size(), Ordering::Relaxed);
            }
            Ok(out)
        }

        fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
            vec![&self.inner]
        }

        fn with_new_children(
            self: Arc<Self>,
            children: Vec<Arc<dyn PhysicalExpr>>,
        ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
            Ok(Arc::new(Self {
                inner: Arc::clone(&children[0]),
                eval_calls: Arc::clone(&self.eval_calls),
                max_batch_rows: Arc::clone(&self.max_batch_rows),
                total_evaluated_rows: Arc::clone(&self.total_evaluated_rows),
                max_eval_bytes: Arc::clone(&self.max_eval_bytes),
            }))
        }

        fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.inner.fmt_sql(f)
        }
    }

    let total_rows = 2_048_usize;
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    // 64 KiB literal suffix: an expression-unaware 256-row chunk 0 would
    // allocate ~16 MiB in a single `evaluate` call under a 2 MiB pool.
    let suffix = "x".repeat(64 * 1024);
    let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
    let concat_inner: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "concat",
        concat_udf,
        vec![
            Arc::new(Column::new("url", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(suffix)))),
        ],
        Arc::new(Field::new("concat_url", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));

    let tight_limit = 2 * 1024 * 1024;
    // Leaves 512 KiB of headroom in the 2 MiB pool: enough for an
    // expression-unaware estimator (~7 KiB) to erroneously invoke
    // `evaluate`, while expression-aware pre-admission knows >= 64 KiB/row
    // + initial arena slab exceeds headroom even for 1 row (`eval_calls == 0`).
    let zero_eval_external_bytes = 1_536 * 1024;

    let make_dict_fixture = || {
        let dict_vals = VarBinViewArray::from_iter_str((0..total_rows).map(|i| format!("{i:04}")));
        let dict_slice = DictValuesSlice::VarBinView {
            values: dict_vals,
            validity: Mask::new_true(total_rows),
        };
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(total_rows);
        let codes: Vec<u32> = (0..total_rows)
            .map(|i| u32::try_from(i).expect("code fits u32"))
            .collect();
        counter
            .consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");
        (dict_slice, counter)
    };

    let source_array: ArrayRef = Arc::new(StringArray::from(
        (0..total_rows)
            .map(|i| format!("{i:04}"))
            .collect::<Vec<_>>(),
    ));

    // 1a. Dictionary live-code path under 2 MiB pool (zero overrun).
    {
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let max_rows = Arc::new(AtomicUsize::new(0));
        let eval_rows = Arc::new(AtomicUsize::new(0));
        let max_eval_bytes = Arc::new(AtomicUsize::new(0));
        let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
            inner: Arc::clone(&concat_inner),
            eval_calls: Arc::clone(&eval_calls),
            max_batch_rows: Arc::clone(&max_rows),
            total_evaluated_rows: Arc::clone(&eval_rows),
            max_eval_bytes: Arc::clone(&max_eval_bytes),
        });
        let (dict_slice, counter) = make_dict_fixture();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        {
            let mut res = FusedReservation::new("test-chunked-dict-concat-64k", &pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let ctx = DictFlushCtx {
                source_field: &source_field,
                key_expr: Some(&probe_expr),
                work_diag: None,
                cancel: None,
            };
            let err = acc
                .consume_live_codes_with_reservation(
                    dict_slice,
                    &counter,
                    &ctx,
                    Some((&mut res, 0)),
                )
                .expect_err("64 KiB concat over 2,048 live codes must hit 2 MiB pool");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        assert!(
            max_rows.load(Ordering::Relaxed) < DERIVED_EXPR_CHUNK_ROWS,
            "expression-aware dynamic chunking must shrink chunk_rows below {DERIVED_EXPR_CHUNK_ROWS}, got {}",
            max_rows.load(Ordering::Relaxed)
        );
        assert!(
            max_eval_bytes.load(Ordering::Relaxed) <= tight_limit,
            "single live-code evaluate output ({}) exceeded 2 MiB pool ({tight_limit})",
            max_eval_bytes.load(Ordering::Relaxed)
        );
        assert!(
            eval_rows.load(Ordering::Relaxed) < total_rows,
            "pre-eval chunk admission must stop before evaluating all {total_rows} live codes (evaluated={})",
            eval_rows.load(Ordering::Relaxed)
        );
    }

    // 1b. Dictionary live-code path: chunk-0 pre-admission rejects BEFORE
    // `evaluate` is ever invoked (`eval_calls == 0`).
    {
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let max_rows = Arc::new(AtomicUsize::new(0));
        let eval_rows = Arc::new(AtomicUsize::new(0));
        let max_eval_bytes = Arc::new(AtomicUsize::new(0));
        let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
            inner: Arc::clone(&concat_inner),
            eval_calls: Arc::clone(&eval_calls),
            max_batch_rows: Arc::clone(&max_rows),
            total_evaluated_rows: Arc::clone(&eval_rows),
            max_eval_bytes: Arc::clone(&max_eval_bytes),
        });
        let (dict_slice, counter) = make_dict_fixture();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        {
            let mut res = FusedReservation::new("test-chunk0-reject-dict-64k", &pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let ctx = DictFlushCtx {
                source_field: &source_field,
                key_expr: Some(&probe_expr),
                work_diag: None,
                cancel: None,
            };
            let err = acc
                .consume_live_codes_with_reservation(
                    dict_slice,
                    &counter,
                    &ctx,
                    Some((&mut res, zero_eval_external_bytes)),
                )
                .expect_err("tight headroom must reject chunk 0 before evaluate");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        assert_eq!(
            eval_calls.load(Ordering::Relaxed),
            0,
            "live-code chunk-0 pre-admission must fire BEFORE evaluate is invoked"
        );
        assert_eq!(eval_rows.load(Ordering::Relaxed), 0);
    }

    // 2a. Fallback Arrow path under 2 MiB pool (zero overrun).
    {
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let max_rows = Arc::new(AtomicUsize::new(0));
        let eval_rows = Arc::new(AtomicUsize::new(0));
        let max_eval_bytes = Arc::new(AtomicUsize::new(0));
        let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
            inner: Arc::clone(&concat_inner),
            eval_calls: Arc::clone(&eval_calls),
            max_batch_rows: Arc::clone(&max_rows),
            total_evaluated_rows: Arc::clone(&eval_rows),
            max_eval_bytes: Arc::clone(&max_eval_bytes),
        });
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        {
            let mut res = FusedReservation::new("test-chunked-fallback-concat-64k", &pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let ctx = DictFlushCtx {
                source_field: &source_field,
                key_expr: Some(&probe_expr),
                work_diag: None,
                cancel: None,
            };
            let err = acc
                .consume_fallback_arrow_with_reservation(
                    &source_array,
                    None,
                    &ctx,
                    Some((&mut res, 0)),
                )
                .expect_err("64 KiB concat over 2,048 fallback rows must hit 2 MiB pool");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        assert!(
            max_rows.load(Ordering::Relaxed) < DERIVED_EXPR_CHUNK_ROWS,
            "expression-aware dynamic chunking must shrink fallback chunk_rows below {DERIVED_EXPR_CHUNK_ROWS}, got {}",
            max_rows.load(Ordering::Relaxed)
        );
        assert!(
            max_eval_bytes.load(Ordering::Relaxed) <= tight_limit,
            "single fallback evaluate output ({}) exceeded 2 MiB pool ({tight_limit})",
            max_eval_bytes.load(Ordering::Relaxed)
        );
        assert!(
            eval_rows.load(Ordering::Relaxed) < total_rows,
            "pre-eval chunk admission must stop before evaluating all {total_rows} fallback rows (evaluated={})",
            eval_rows.load(Ordering::Relaxed)
        );
    }

    // 2b. Fallback Arrow path: chunk-0 pre-admission rejects BEFORE
    // `evaluate` is ever invoked (`eval_calls == 0`).
    {
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let max_rows = Arc::new(AtomicUsize::new(0));
        let eval_rows = Arc::new(AtomicUsize::new(0));
        let max_eval_bytes = Arc::new(AtomicUsize::new(0));
        let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
            inner: Arc::clone(&concat_inner),
            eval_calls: Arc::clone(&eval_calls),
            max_batch_rows: Arc::clone(&max_rows),
            total_evaluated_rows: Arc::clone(&eval_rows),
            max_eval_bytes: Arc::clone(&max_eval_bytes),
        });
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
        {
            let mut res = FusedReservation::new("test-chunk0-reject-fallback-64k", &pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let ctx = DictFlushCtx {
                source_field: &source_field,
                key_expr: Some(&probe_expr),
                work_diag: None,
                cancel: None,
            };
            let err = acc
                .consume_fallback_arrow_with_reservation(
                    &source_array,
                    None,
                    &ctx,
                    Some((&mut res, zero_eval_external_bytes)),
                )
                .expect_err("tight headroom must reject fallback chunk 0 before evaluate");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        assert_eq!(
            eval_calls.load(Ordering::Relaxed),
            0,
            "fallback chunk-0 pre-admission must fire BEFORE evaluate is invoked"
        );
        assert_eq!(eval_rows.load(Ordering::Relaxed), 0);
    }
}

/// Verifies that `expr_static_row_bound` scales `lpad`/`rpad` character
/// target lengths by the fill literal's maximum UTF-8 character byte width
/// (and conservatively `4` bytes/char when the fill argument is
/// non-constant), and that both live-code and fallback paths reject
/// `lpad(col, 1_048_576, '😀')` and `rpad(col, 1_048_576, '😀')` under a
/// 3 MiB pool BEFORE invoking `evaluate` (`eval_calls == 0`).
#[test]
fn multibyte_lpad_and_rpad_reject_before_eval_on_live_code_and_fallback_paths() {
    use std::fmt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arrow::array::ArrayRef;
    use arrow::record_batch::RecordBatch;
    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;
    use vortex::mask::Mask;

    use super::super::expr_static_row_bound;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;

    #[derive(Debug)]
    struct EvalCountProbeExpr {
        inner: Arc<dyn PhysicalExpr>,
        eval_calls: Arc<AtomicUsize>,
    }

    impl fmt::Display for EvalCountProbeExpr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "probe({})", self.inner)
        }
    }

    impl PartialEq for EvalCountProbeExpr {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.inner, &other.inner)
        }
    }
    impl Eq for EvalCountProbeExpr {}
    impl std::hash::Hash for EvalCountProbeExpr {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            Arc::as_ptr(&self.inner).hash(state);
        }
    }

    impl PhysicalExpr for EvalCountProbeExpr {
        fn data_type(&self, input_schema: &Schema) -> DataFusionResult<DataType> {
            self.inner.data_type(input_schema)
        }

        fn nullable(&self, input_schema: &Schema) -> DataFusionResult<bool> {
            self.inner.nullable(input_schema)
        }

        fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
            self.eval_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.evaluate(batch)
        }

        fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
            vec![&self.inner]
        }

        fn with_new_children(
            self: Arc<Self>,
            children: Vec<Arc<dyn PhysicalExpr>>,
        ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
            Ok(Arc::new(Self {
                inner: Arc::clone(&children[0]),
                eval_calls: Arc::clone(&self.eval_calls),
            }))
        }

        fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.inner.fmt_sql(f)
        }
    }

    let target_chars: i64 = 1_048_576;
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));

    let build_pad_expr =
        |name: &str, udf: Arc<ScalarUDF>, fill: Arc<dyn PhysicalExpr>| -> Arc<dyn PhysicalExpr> {
            Arc::new(ScalarFunctionExpr::new(
                name,
                udf,
                vec![
                    Arc::new(Column::new("url", 0)),
                    Arc::new(Literal::new(ScalarValue::Int64(Some(target_chars)))),
                    fill,
                ],
                Arc::new(Field::new(name, DataType::Utf8, true)),
                Arc::new(datafusion::config::ConfigOptions::default()),
            ))
        };

    let lpad_emoji = build_pad_expr(
        "lpad",
        datafusion::functions::unicode::lpad(),
        Arc::new(Literal::new(ScalarValue::Utf8(Some("😀".to_owned())))),
    );
    let rpad_emoji = build_pad_expr(
        "rpad",
        datafusion::functions::unicode::rpad(),
        Arc::new(Literal::new(ScalarValue::Utf8(Some("😀".to_owned())))),
    );
    let lpad_ascii = build_pad_expr(
        "lpad",
        datafusion::functions::unicode::lpad(),
        Arc::new(Literal::new(ScalarValue::Utf8(Some("x".to_owned())))),
    );
    let lpad_dynamic_fill = build_pad_expr(
        "lpad",
        datafusion::functions::unicode::lpad(),
        Arc::new(Column::new("url", 0)),
    );

    let (_, emoji_lpad_const) = expr_static_row_bound(lpad_emoji.as_ref());
    let (_, emoji_rpad_const) = expr_static_row_bound(rpad_emoji.as_ref());
    let (_, ascii_lpad_const) = expr_static_row_bound(lpad_ascii.as_ref());
    let (_, dynamic_lpad_const) = expr_static_row_bound(lpad_dynamic_fill.as_ref());
    assert!(
        emoji_lpad_const >= 4 * 1024 * 1024,
        "lpad(col, 1_048_576, '😀') must estimate >= 4 MiB, got {emoji_lpad_const}"
    );
    assert!(
        emoji_rpad_const >= 4 * 1024 * 1024,
        "rpad(col, 1_048_576, '😀') must estimate >= 4 MiB, got {emoji_rpad_const}"
    );
    assert_eq!(
        ascii_lpad_const, 1_048_576,
        "ASCII fill lpad(col, 1_048_576, 'x') must stay exact at 1 MiB"
    );
    assert!(
        dynamic_lpad_const >= 4 * 1024 * 1024,
        "non-constant fill lpad(col, 1_048_576, col) must conservatively estimate >= 4 MiB, got {dynamic_lpad_const}"
    );

    // 3 MiB pool sits strictly above the naive 1 MiB ASCII char-count bound
    // and strictly below the actual 4 MiB UTF-8 byte expansion.
    let pool_limit = 3 * 1024 * 1024;
    let source_array: ArrayRef = Arc::new(StringArray::from(vec!["a", "b"]));

    for (label, inner) in [
        ("lpad_emoji", lpad_emoji),
        ("rpad_emoji", rpad_emoji),
        ("lpad_dynamic_fill", lpad_dynamic_fill),
    ] {
        // Live-code path: must refuse BEFORE invoking `evaluate`.
        {
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(EvalCountProbeExpr {
                inner: Arc::clone(&inner),
                eval_calls: Arc::clone(&eval_calls),
            });
            let dict_vals = VarBinViewArray::from_iter_str(["a", "b"]);
            let dict_slice = DictValuesSlice::VarBinView {
                values: dict_vals,
                validity: Mask::new_true(2),
            };
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(2);
            let codes = [0_u32, 1_u32];
            counter
                .consume_tile(PrimitiveTile {
                    values: &codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume tile");

            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
            {
                let mut res = FusedReservation::new("test-multibyte-pad-live", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let ctx = DictFlushCtx {
                    source_field: &source_field,
                    key_expr: Some(&probe_expr),
                    work_diag: None,
                    cancel: None,
                };
                let err = acc
                    .consume_live_codes_with_reservation(
                        dict_slice,
                        &counter,
                        &ctx,
                        Some((&mut res, 0)),
                    )
                    .expect_err("3 MiB pool must refuse 4 MiB multibyte pad on live-code path");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "{label} live-code: expected ResourcesExhausted, got {err:?}"
                );
            }
            assert_eq!(
                pool.reserved(),
                0,
                "{label} live-code pool must settle to 0"
            );
            assert_eq!(
                eval_calls.load(Ordering::Relaxed),
                0,
                "{label} live-code must reject BEFORE invoking evaluate"
            );
        }

        // Fallback Arrow path: must refuse BEFORE invoking `evaluate`.
        {
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(EvalCountProbeExpr {
                inner: Arc::clone(&inner),
                eval_calls: Arc::clone(&eval_calls),
            });
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
            {
                let mut res = FusedReservation::new("test-multibyte-pad-fallback", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let ctx = DictFlushCtx {
                    source_field: &source_field,
                    key_expr: Some(&probe_expr),
                    work_diag: None,
                    cancel: None,
                };
                let err = acc
                    .consume_fallback_arrow_with_reservation(
                        &source_array,
                        None,
                        &ctx,
                        Some((&mut res, 0)),
                    )
                    .expect_err("3 MiB pool must refuse 4 MiB multibyte pad on fallback path");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "{label} fallback: expected ResourcesExhausted, got {err:?}"
                );
            }
            assert_eq!(pool.reserved(), 0, "{label} fallback pool must settle to 0");
            assert_eq!(
                eval_calls.load(Ordering::Relaxed),
                0,
                "{label} fallback must reject BEFORE invoking evaluate"
            );
        }
    }
}

/// Verifies that `consume_null_rows` applies [`DerivedExprChunkEstimator`]
/// pre-evaluation admission BEFORE calling `evaluate` on an all-NULL
/// dictionary with `concat(col, <large literal>)`, rejecting with
/// `ResourcesExhausted` and `eval_calls == 0` while settling the pool to `0`.
#[test]
fn all_null_dictionary_derived_concat_rejects_before_eval() {
    use std::fmt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arrow::record_batch::RecordBatch;
    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;
    use vortex::mask::Mask;

    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;

    #[derive(Debug)]
    struct NullEvalProbeExpr {
        inner: Arc<dyn PhysicalExpr>,
        eval_calls: Arc<AtomicUsize>,
    }

    impl fmt::Display for NullEvalProbeExpr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "probe({})", self.inner)
        }
    }

    impl PartialEq for NullEvalProbeExpr {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.inner, &other.inner)
        }
    }
    impl Eq for NullEvalProbeExpr {}
    impl std::hash::Hash for NullEvalProbeExpr {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            Arc::as_ptr(&self.inner).hash(state);
        }
    }

    impl PhysicalExpr for NullEvalProbeExpr {
        fn data_type(&self, input_schema: &Schema) -> DataFusionResult<DataType> {
            self.inner.data_type(input_schema)
        }

        fn nullable(&self, input_schema: &Schema) -> DataFusionResult<bool> {
            self.inner.nullable(input_schema)
        }

        fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
            self.eval_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.evaluate(batch)
        }

        fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
            vec![&self.inner]
        }

        fn with_new_children(
            self: Arc<Self>,
            children: Vec<Arc<dyn PhysicalExpr>>,
        ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
            Ok(Arc::new(Self {
                inner: Arc::clone(&children[0]),
                eval_calls: Arc::clone(&self.eval_calls),
            }))
        }

        fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.inner.fmt_sql(f)
        }
    }

    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    // 2 MiB literal suffix: `concat(NULL, <2 MiB literal>)` returns the
    // 2 MiB literal, so evaluating before pre-admission would allocate 2 MiB
    // past the 1 MiB pool.
    let large_literal = "z".repeat(2 * 1024 * 1024);
    let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
    let concat_inner: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "concat",
        concat_udf,
        vec![
            Arc::new(Column::new("url", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(large_literal)))),
        ],
        Arc::new(Field::new("concat_url", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));

    let eval_calls = Arc::new(AtomicUsize::new(0));
    let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(NullEvalProbeExpr {
        inner: concat_inner,
        eval_calls: Arc::clone(&eval_calls),
    });

    // All-NULL dictionary slice: 0 live non-null codes, 16 NULL rows.
    let dict_vals = VarBinViewArray::from_iter_nullable_str([None::<&str>; 2]);
    let dict_slice = DictValuesSlice::VarBinView {
        values: dict_vals,
        validity: Mask::new_false(2),
    };
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(2);
    let codes = [0_u32; 16];
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllNull,
        })
        .expect("consume all-null tile");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    {
        let mut res = FusedReservation::new("test-all-null-dict-concat", &pool);
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        let ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&probe_expr),
            work_diag: None,
            cancel: None,
        };
        let err = acc
            .consume_live_codes_with_reservation(dict_slice, &counter, &ctx, Some((&mut res, 0)))
            .expect_err("1 MiB pool must refuse 2 MiB concat on all-NULL dictionary");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
    }
    assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
    assert_eq!(
        eval_calls.load(Ordering::Relaxed),
        0,
        "consume_null_rows must pre-admit and reject BEFORE invoking evaluate"
    );
}

/// Verifies dense and sparse live-code flushes over a cache-resident
/// `RetainedFlatDict::Cached` reuse cached `entry_hashes()` with ZERO
/// `GroupKeyTable::hash_computations()` while producing exact group counts.
#[test]
fn cached_flat_dict_reuses_entry_hashes_with_zero_rehash_dense_and_sparse() {
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
    };

    let cache = ImmutableFileCache::new(4 << 20, None);
    let key = FlatDictKey {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        object: ObjectIdentity::from_path("warehouse/hits/rehash_test.vortex", None),
        col_id: 7,
        dict_slice_id: 0,
    };
    let n = 64_usize;
    let strings: Vec<String> = (0..n)
        .map(|i| format!("https://zero-rehash.example.com/page/{i:04}"))
        .collect();
    let mut offsets = vec![0_u32];
    let mut bytes = Vec::new();
    for s in &strings {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict_cancellable(key, 8192, None, || {
            Ok::<_, ()>(FlatDict {
                offsets: vortex::buffer::Buffer::from(offsets),
                bytes,
                is_sorted: true,
                empty_code: None,
                is_binary: false,
            })
        })
        .expect("cache flat dict")
    else {
        panic!("expected cached FlatDict");
    };
    let slice = DictValuesSlice::Flat(RetainedFlatDict::Cached(entry));
    let source_field = Arc::new(Field::new("url", DataType::Utf8, false));

    // 1. Dense flush (all 64 codes touched -> dense path).
    let mut dense_counter = SliceCodeCounter::default();
    dense_counter.prepare_for_dict(n);
    let all_codes: Vec<u32> = (0..n)
        .map(|i| u32::try_from(i).expect("code fits u32"))
        .collect();
    dense_counter
        .consume_tile(PrimitiveTile {
            values: &all_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume dense tile");
    let mut dense_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    dense_acc
        .consume_live_codes(
            slice.clone(),
            &dense_counter,
            &source_field,
            None,
            None,
            None,
        )
        .expect("dense flush");
    assert_eq!(dense_acc.len(), n);
    assert_eq!(
        dense_acc.keys().hash_computations(),
        0,
        "dense flush over cached FlatDict must perform zero per-query re-hashes"
    );

    // 2. Sparse flush (only 3 codes touched -> sparse path).
    let mut sparse_counter = SliceCodeCounter::default();
    sparse_counter.prepare_for_dict(n);
    let sparse_codes = [2_u32, 17, 63, 17];
    sparse_counter
        .consume_tile(PrimitiveTile {
            values: &sparse_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume sparse tile");
    let mut sparse_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    sparse_acc
        .consume_live_codes(slice, &sparse_counter, &source_field, None, None, None)
        .expect("sparse flush");
    assert_eq!(sparse_acc.len(), 3);
    assert_eq!(
        sparse_acc.keys().hash_computations(),
        0,
        "sparse flush over cached FlatDict must perform zero per-query re-hashes"
    );
}

/// Verifies [`MergeSlotRemapScratch`] reuses one flat allocation across
/// multiple partition merges and `estimate_reused_dest_bytes_cancellable`
/// sizes registry footprint from participating dictionaries only.
#[test]
fn merge_slot_remap_scratch_reuses_allocation_and_sizes_participating_dicts_only() {
    use vortex::mask::Mask;

    use super::super::MergeSlotRemapScratch;

    let source_field = Arc::new(Field::new("url", DataType::Utf8, false));
    let make_dict_acc = |prefix: &str, count: usize| {
        let vals: Vec<Option<String>> = (0..count)
            .map(|i| Some(format!("{prefix}-{i:04}-{}", "x".repeat(64))))
            .collect();
        let slice = DictValuesSlice::VarBinView {
            values: VarBinViewArray::from_iter_nullable_str(vals),
            validity: Mask::new_true(count),
        };
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(count);
        let codes: Vec<u32> = (0..count)
            .map(|i| u32::try_from(i).expect("code fits u32"))
            .collect();
        counter
            .consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume codes");
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        acc.consume_live_codes(slice, &counter, &source_field, None, None, None)
            .expect("consume live codes");
        acc
    };

    // Two sources: source 0 has a small dict (8 entries), source 1 has a
    // much larger VarBinView dict (512 entries).
    let src0 = make_dict_acc("small", 8);
    let src1 = make_dict_acc("large", 512);
    let large_dict_bytes = src1.registry().varbinview_bytes();
    assert!(large_dict_bytes > 32_000);
    let sources = [src0, src1];

    let mut scratch = MergeSlotRemapScratch::default();
    scratch.prepare(&sources);
    let scratch_ptr_before = scratch.slots.as_ptr();
    let scratch_bytes_before = scratch.allocated_bytes();

    let mut dest = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);

    // Partition 1 touches ONLY source 0 -> estimate must NOT charge source 1's large dict.
    let part0: Vec<(u32, u32)> = (0..8).map(|g| (0, g)).collect();
    let (est_part0, _) = dest
        .estimate_reused_dest_bytes_cancellable(&sources, &part0, &mut scratch, None)
        .expect("estimate part0");
    assert!(
        est_part0 < large_dict_bytes,
        "partition touching only src0 ({est_part0} B) must not charge src1's unreferenced dict ({large_dict_bytes} B)"
    );
    dest.merge_selected_from_cancellable_with_scratch(&sources, &part0, &mut scratch, None)
        .expect("merge part0");
    assert_eq!(dest.len(), 8);
    dest.clear_retain_capacity();

    // Partition 2 touches source 1 -> reuses exact same scratch buffer.
    let part1: Vec<(u32, u32)> = (0..8).map(|g| (1, g)).collect();
    let (est_part1, _) = dest
        .estimate_reused_dest_bytes_cancellable(&sources, &part1, &mut scratch, None)
        .expect("estimate part1");
    assert!(
        est_part1 >= large_dict_bytes,
        "partition touching src1 ({est_part1} B) must include src1's participating dict ({large_dict_bytes} B)"
    );
    dest.merge_selected_from_cancellable_with_scratch(&sources, &part1, &mut scratch, None)
        .expect("merge part1");
    assert_eq!(dest.len(), 8);

    assert_eq!(
        scratch.slots.as_ptr(),
        scratch_ptr_before,
        "MergeSlotRemapScratch must reuse its single flat allocation across partitions"
    );
    assert_eq!(scratch.allocated_bytes(), scratch_bytes_before);
}
