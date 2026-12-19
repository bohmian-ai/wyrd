use super::*;
use arrow::datatypes::FieldRef;
use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Extracts `(key -> (c_star, c_col))` from a 3-column `(Utf8, Int64, Int64)`
/// batch.
fn extract_count_pair_map(
    batch: &arrow::record_batch::RecordBatch,
) -> BTreeMap<Option<String>, (i64, i64)> {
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
    let mut got = BTreeMap::new();
    for r in 0..batch.num_rows() {
        let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
        got.insert(k, (c_star.value(r), c_col.value(r)));
    }
    got
}

/// Class C proof: nullable `VarBinView` dictionary checks validity via
/// bitmap (`is_valid`) and borrows zero-copy bytes without reading or
/// copying bytes on null dictionary codes.
fn assert_nullable_dict_acc(
    dict_slice: DictValuesSlice,
    counter: &OwnedCodeCounts,
    source_field: &FieldRef,
    key_expr: Option<&Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
) -> BTreeMap<Option<String>, (i64, i64)> {
    let aggs = [DictGroupAggKind::CountStar, DictGroupAggKind::CountSameCol];
    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, true),
        Field::new("c_star", DataType::Int64, false),
        Field::new("c_col", DataType::Int64, false),
    ]));
    let mut acc = DictGroupAccumulator::new(&aggs);
    acc.consume_live_codes(
        dict_slice,
        &counter.view(),
        source_field,
        key_expr,
        None,
        None,
    )
    .expect("consume live codes");
    let batch = acc
        .emit_batch(
            &schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    extract_count_pair_map(&batch)
}

#[test]
fn nullable_varbinview_dict_validity_and_zero_copy_countwalk() {
    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let entries = [
        Some("https://a.example/long-url-one"),
        None,
        Some("https://b.example/long-url-two"),
        None,
    ];
    let dict_slice = make_vbv_slice(entries, &mut ctx);
    assert!(dict_slice.is_valid(0).expect("v0") && !dict_slice.is_valid(1).expect("n1"));
    assert!(dict_slice.is_valid(2).expect("v2") && !dict_slice.is_valid(3).expect("n3"));
    assert!(dict_slice.get_opt_bytes(1).expect("null bytes").is_none());
    assert_eq!(
        dict_slice.get_opt_bytes(0).expect("valid bytes"),
        Some(b"https://a.example/long-url-one".as_slice())
    );

    let counter = make_all_valid_counter(4, &[0u32, 1, 2, 3, 0, 1]);
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let got = assert_nullable_dict_acc(dict_slice, &counter, &source_field, None);
    assert_eq!(
        got.get(&Some("https://a.example/long-url-one".to_owned())),
        Some(&(2, 2))
    );
    assert_eq!(
        got.get(&Some("https://b.example/long-url-two".to_owned())),
        Some(&(1, 1))
    );
    assert_eq!(got.get(&None), Some(&(3, 0)));

    let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(
        datafusion::physical_expr::expressions::Column::new("url", 0),
    );
    let dict_slice2 = make_vbv_slice(entries, &mut ctx);
    assert_eq!(
        assert_nullable_dict_acc(dict_slice2, &counter, &source_field, Some(&expr)),
        got
    );
}

/// Verifies `estimate_radix_dest_bytes_cancellable` bounds actual
/// `allocated_bytes()` for small dictionary counts (`total_dicts` in `{1, 2}`).
fn assert_radix_dest_bytes_bounds_small_dicts(source_field: &Arc<Field>) {
    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let ext_aggs = [DictGroupAggKind::MinSameCol {
        data_type: DataType::Utf8,
    }];
    let counter = make_all_valid_counter(2, &[0u32, 1]);
    let mut ext_sources = Vec::new();
    for dict_idx in 0..2_usize {
        let vals = [
            format!("https://example.com/dict-{dict_idx}/alpha"),
            format!("https://example.com/dict-{dict_idx}/beta"),
        ];
        let dict_slice = make_vbv_slice(vals.iter().map(|s| Some(s.as_str())), &mut vx_ctx);
        let mut ext_acc = DictGroupAccumulator::new(&ext_aggs);
        ext_acc
            .consume_live_codes(dict_slice, &counter.view(), source_field, None, None, None)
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
    assert_eq!(a.keys().hash_computations(), hashes_before);
    assert_eq!(a.len(), 150);

    let sources = vec![make_acc("radix", 0..80), make_acc("radix", 40..120)];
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
    assert_eq!(part.keys().hash_computations(), 0);
    assert_eq!(part.len(), 120);

    assert_radix_dest_bytes_bounds_small_dicts(&source_field);
}

/// Verifies partitioned radix Top-K emission matches single-accumulator Top-K
/// row-for-row with exact string buffer sizing.
fn assert_partitioned_top_k_parity(
    acc: DictGroupAccumulator,
    aggs: &[DictGroupAggKind],
    schema: &Arc<Schema>,
    asc_spec: DictTopKSpec,
    top_batch: &arrow::record_batch::RecordBatch,
) {
    let mut buckets: Vec<Vec<(u32, u32)>> = (0..4).map(|_| Vec::new()).collect();
    for (g_idx, &h) in acc.keys().hashes().iter().enumerate() {
        buckets[((h >> 56) as usize) & 3]
            .push((0, u32::try_from(g_idx).expect("grp idx fits u32")));
    }
    let sources = vec![acc];
    let mut parts = Vec::new();
    for bucket in buckets {
        let mut p = DictGroupAccumulator::with_capacity(aggs, bucket.len());
        p.merge_selected_from(&sources, &bucket)
            .expect("radix merge");
        parts.push(p);
    }
    let part_top = DictGroupAccumulator::emit_top_k_from_partitions(
        &parts,
        &super::super::EmitBatchOpts {
            output_schema: schema,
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
    let top_keys = top_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let top_counts = top_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("counts");
    let p_keys = part_top
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("p_keys");
    let p_counts = part_top
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("p_counts");
    assert_eq!(p_keys.value_data().len(), top_keys.value_data().len());
    for r in 0..15 {
        assert_eq!(p_keys.value(r), top_keys.value(r));
        assert_eq!(p_counts.value(r), top_counts.value(r));
    }
}

/// Verifies ASC and DESC Top-K tie-breaking and pre-materialization string
/// payload bounds on `acc`, returning the ASC Top-K batch for partition parity.
///
/// # Panics
/// Panics if emission, payload byte bounds, or ordering assertions fail.
fn assert_top_k_asc_and_desc_tie_breaks(
    acc: &DictGroupAccumulator,
    schema: &Arc<Schema>,
    asc_spec: DictTopKSpec,
) -> arrow::record_batch::RecordBatch {
    let top_batch = acc
        .emit_batch(
            schema,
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
    assert_eq!(top_keys.value_data().len(), expected_top_bytes);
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
        assert_eq!(top_counts.value(i), i64::try_from(100 - i).expect("fits"));
    }
    for i in 0..10 {
        assert_eq!(
            top_keys.value(5 + i),
            format!("https://example.com/k_tie_{i:02}")
        );
        assert_eq!(top_counts.value(5 + i), 50);
    }

    let desc_spec = DictTopKSpec {
        limit: 15,
        count_agg_idx: 1,
        key_tie_break: Some((true, true)),
    };
    let desc_batch = acc
        .emit_batch(
            schema,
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
    top_batch
}

/// Class C proof: `top_k_bound` selects winning groups BEFORE materializing
/// output Arrow strings (`emitted_string_rows <= limit + offset`),
/// preserves exact `(count DESC, key ASC)` tie-breaking, NEVER prunes in
/// `Partial` mode, and matches `emit_top_k_from_partitions`.
#[test]
fn top_k_pre_materialization_selects_winning_groups_with_exact_tie_breaking() {
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let mut rows: Vec<String> = Vec::new();
    for i in 0..5 {
        rows.extend(std::iter::repeat_n(
            format!("https://example.com/k_top_{i:02}"),
            100 - i,
        ));
    }
    for i in 0..20 {
        rows.extend(std::iter::repeat_n(
            format!("https://example.com/k_tie_{i:02}"),
            50,
        ));
    }
    for i in 0..475 {
        rows.push(format!("https://example.com/k_low_{i:03}"));
    }

    let arrow_arr: arrow::array::ArrayRef = Arc::new(StringArray::from(rows));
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
    let asc_spec = DictTopKSpec {
        limit: 15,
        count_agg_idx: 1,
        key_tie_break: Some((false, false)),
    };
    let top_batch = assert_top_k_asc_and_desc_tie_breaks(&acc, &schema, asc_spec);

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

    assert_partitioned_top_k_parity(acc, &aggs, &schema, asc_spec, &top_batch);
}

/// Verifies `GroupKeyTable` preserves exact byte equality under forced 64-bit
/// hash collisions across `DictStr` and raw `Str` keys with zero arena bytes
/// for dictionary-only entries.
fn assert_dict_str_forced_hash_collisions(slice0: DictValuesSlice) {
    use super::super::DictRegistry;
    use crate::oracle::fused::keys::GroupKeyTable;
    use vortex::mask::Mask;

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
    assert_ne!(ga, gb);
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

    let (ga_raw, new_a_raw) = col_table.intern_bytes_with_hash(bytes_a, forced_hash, &col_reg);
    assert!(!new_a_raw && ga_raw == ga);
    assert_eq!(col_table.arena().allocated_bytes(), 0);

    let bytes_c = b"https://zero-copy.example.com/raw-fallback/colliding-distinct-string";
    assert_eq!(&bytes_c[..4], &bytes_a[..4]);
    let (gc, new_c) = col_table.intern_bytes_with_hash(bytes_c, forced_hash, &col_reg);
    assert!(new_c && gc != ga && gc != gb);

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

fn build_zero_copy_worker_slices() -> (
    Arc<Field>,
    Arc<Schema>,
    DictValuesSlice,
    DictGroupAccumulator,
    DictGroupAccumulator,
) {
    use vortex::mask::Mask;

    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let out_schema = Arc::new(Schema::new(vec![
        Arc::clone(&source_field),
        Arc::new(Field::new("c", DataType::Int64, false)),
    ]));
    let aggs = vec![DictGroupAggKind::CountStar];
    let dict0_vals: Vec<Option<String>> = (0..64)
        .map(|i| {
            Some(format!(
                "https://zero-copy.example.com/multi-file/path/segment/{i:04}"
            ))
        })
        .collect();
    let dict1_vals: Vec<Option<String>> = dict0_vals.iter().rev().cloned().collect();
    let slice0 = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(dict0_vals),
        validity: Mask::new_true(64),
    };
    let slice1 = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(dict1_vals),
        validity: Mask::new_true(64),
    };
    let codes0: Vec<u32> = (0..64_u32)
        .flat_map(|code| std::iter::repeat_n(code, (code % 7 + 1) as usize))
        .collect();
    let c0 = make_all_valid_counter(64, &codes0);
    let mut w0 = DictGroupAccumulator::new(&aggs);
    w0.consume_live_codes(slice0.clone(), &c0.view(), &source_field, None, None, None)
        .expect("w0 consume");
    let codes1: Vec<u32> = (0..64_u32).flat_map(|code| [code, code]).collect();
    let c1 = make_all_valid_counter(64, &codes1);
    let mut w1 = DictGroupAccumulator::new(&aggs);
    w1.consume_live_codes(slice1, &c1.view(), &source_field, None, None, None)
        .expect("w1 consume");
    assert_eq!(w0.keys().arena().allocated_bytes(), 0);
    assert_eq!(w1.keys().arena().allocated_bytes(), 0);
    (source_field, out_schema, slice0, w0, w1)
}

/// Non-cheatable proof (a): dictionary-origin `GROUP BY` keys (>12 B long
/// URLs) allocate ZERO `StringArena` bytes across multi-file workers,
/// cross-worker radix merge, and Top-K compaction — and preserve exact byte
/// equality under forced identical 64-bit hash collisions.
#[test]
fn zero_copy_dict_keys_allocate_zero_string_arena_bytes_and_survive_forced_hash_collisions() {
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool as _};

    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let (_, out_schema, slice0, w0, w1) = build_zero_copy_worker_slices();
    let sources = vec![w0, w1];
    let selected: Vec<(u32, u32)> = sources
        .iter()
        .enumerate()
        .flat_map(|(s, src)| {
            (0..src.len()).map(move |g| (u32::try_from(s).unwrap(), u32::try_from(g).unwrap()))
        })
        .collect();
    let mut merged = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    merged
        .merge_selected_from(&sources, &selected)
        .expect("merge_selected_from");
    assert_eq!(merged.len(), 64);
    assert_eq!(merged.keys().arena().allocated_bytes(), 0);

    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        16 * 1024 * 1024,
    ))));
    let pool_dyn: Arc<dyn datafusion::execution::memory_pool::MemoryPool> = Arc::clone(&pool) as _;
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
    assert_eq!(compact.keys().arena().allocated_bytes(), 0);
    drop(res);
    assert_eq!(pool.reserved(), 0);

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
    for r in 0..5 {
        assert_eq!(emitted_counts.value(r), 9);
    }

    assert_dict_str_forced_hash_collisions(slice0);
}

/// Minimal deterministic prefix-extracting `PhysicalExpr` (`url[..22]`) used
/// to verify adjacent equal-derived-key run collapse.
#[derive(Debug, PartialEq, Eq, Hash)]
struct Prefix22Expr;

impl std::fmt::Display for Prefix22Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "prefix22(col0)")
    }
}

impl datafusion::physical_expr::PhysicalExpr for Prefix22Expr {
    fn data_type(&self, _input_schema: &Schema) -> datafusion::error::Result<DataType> {
        Ok(DataType::Utf8)
    }

    fn nullable(&self, _input_schema: &Schema) -> datafusion::error::Result<bool> {
        Ok(true)
    }

    fn evaluate(
        &self,
        batch: &arrow::record_batch::RecordBatch,
    ) -> datafusion::error::Result<datafusion::logical_expr::ColumnarValue> {
        let arr = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        let mut builder = arrow::array::StringBuilder::with_capacity(arr.len(), arr.len() * 22);
        for i in 0..arr.len() {
            if arr.is_null(i) {
                builder.append_null();
            } else {
                let s = arr.value(i);
                builder.append_value(&s[..s.len().min(22)]);
            }
        }
        Ok(datafusion::logical_expr::ColumnarValue::Array(Arc::new(
            builder.finish(),
        )))
    }

    fn children(&self) -> Vec<&Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        Vec::new()
    }

    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    ) -> datafusion::error::Result<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        Ok(self)
    }

    fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "prefix22(col0)")
    }
}

/// Verifies emitted `(host, count, min, max)` rows from the 5-host derived-key
/// run-collapse test.
///
/// # Panics
/// Panics if column types or expected counts/extrema fail.
fn assert_derived_host_min_max_batch(batch: &arrow::record_batch::RecordBatch) {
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
        let (cnt, mn, mx) = results
            .get(&format!("https://host-{h:02}.com/pa"))
            .expect("host");
        assert_eq!(*cnt, 64);
        assert_eq!(mn, &format!("https://host-{h:02}.com/path/0000/resource"));
        assert_eq!(mx, &format!("https://host-{h:02}.com/path/0031/resource"));
    }
}

/// Builds a 200-entry host dictionary slice for adaptive dense/sparse walk tests.
fn build_host_dict_slice() -> DictValuesSlice {
    let mut entries = Vec::with_capacity(200);
    for h in 0..5_usize {
        for p in 0..40_usize {
            entries.push(Some(format!(
                "https://host-{h:02}.com/path/{p:04}/resource"
            )));
        }
    }
    DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(entries),
        validity: vortex::mask::Mask::new_true(200),
    }
}

fn assert_dense_derived_walk(
    dict_slice: DictValuesSlice,
    counter: &mut OwnedCodeCounts,
    source_field: &FieldRef,
) {
    let dense_codes: Vec<u32> = (0..5_u32)
        .flat_map(|h| (0..32_u32).flat_map(move |p| [h * 40 + p; 2]))
        .collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &dense_codes,
            validity: TileValidity::AllValid,
        })
        .expect("dense");
    assert!(
        counter.is_dense() && counter.live_code_count() == 160 && counter.touched().len() < 160
    );
    let aggs = [
        DictGroupAggKind::CountStar,
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
        DictGroupAggKind::MaxSameCol {
            data_type: DataType::Utf8,
        },
    ];
    let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(Prefix22Expr);
    let mut derived_acc = DictGroupAccumulator::new(&aggs);
    derived_acc
        .consume_live_codes(
            dict_slice,
            &counter.view(),
            source_field,
            Some(&expr),
            None,
            None,
        )
        .expect("dense derived flush");
    assert_eq!(
        (
            derived_acc.walk_mode_counts(),
            derived_acc.derived_key_interns()
        ),
        ((1, 0), 5)
    );
    counter.clear_touched();
    assert!(!counter.has_pending() && counter.counts().iter().all(|&c| c == 0));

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
        .unwrap();
    assert_derived_host_min_max_batch(&batch);
}

#[test]
fn adaptive_front_light_sparse_vs_dense_walk_and_derived_key_run_collapse() {
    let dict_slice = build_host_dict_slice();
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let sparse_codes: Vec<u32> = (0..10_u32).map(|i| i * 20).collect();
    let mut counter = make_all_valid_counter(200, &sparse_codes);
    assert_eq!(
        (
            counter.active_dict_len(),
            counter.is_dense(),
            counter.touched().len()
        ),
        (200, false, 10)
    );

    let mut direct_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    direct_acc
        .consume_live_codes(
            dict_slice.clone(),
            &counter.view(),
            &source_field,
            None,
            None,
            None,
        )
        .expect("sparse flush");
    assert_eq!(direct_acc.walk_mode_counts(), (0, 1));
    counter.clear_touched();
    assert_dense_derived_walk(dict_slice, &mut counter, &source_field);
}

/// Instrumented [`datafusion::physical_expr::PhysicalExpr`] wrapper tracking
/// evaluation call counts, max batch rows, total rows, and max output bytes.
#[derive(Debug)]
struct EvalProbeExpr {
    /// Wrapped expression.
    inner: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    /// Number of `evaluate` invocations observed.
    eval_calls: Arc<AtomicUsize>,
    /// Maximum batch row count passed to `evaluate`.
    max_batch_rows: Arc<AtomicUsize>,
    /// Cumulative rows evaluated.
    total_evaluated_rows: Arc<AtomicUsize>,
    /// Maximum Arrow output array memory size returned by `evaluate`.
    max_eval_bytes: Arc<AtomicUsize>,
}

impl EvalProbeExpr {
    /// Wraps `inner` in a fresh probe returning `(expr, counters_tuple)`.
    fn wrap(
        inner: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    ) -> (
        Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        EvalProbeCounters,
    ) {
        let counters = EvalProbeCounters::default();
        let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(Self {
            inner,
            eval_calls: Arc::clone(&counters.eval_calls),
            max_batch_rows: Arc::clone(&counters.max_batch_rows),
            total_evaluated_rows: Arc::clone(&counters.total_evaluated_rows),
            max_eval_bytes: Arc::clone(&counters.max_eval_bytes),
        });
        (expr, counters)
    }
}

/// Shared atomic counters recorded by [`EvalProbeExpr`].
#[derive(Default)]
struct EvalProbeCounters {
    /// Number of `evaluate` invocations observed.
    eval_calls: Arc<AtomicUsize>,
    /// Maximum batch row count passed to `evaluate`.
    max_batch_rows: Arc<AtomicUsize>,
    /// Cumulative rows evaluated.
    total_evaluated_rows: Arc<AtomicUsize>,
    /// Maximum Arrow output array memory size returned by `evaluate`.
    max_eval_bytes: Arc<AtomicUsize>,
}

impl std::fmt::Display for EvalProbeExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "probe({})", self.inner)
    }
}

impl PartialEq for EvalProbeExpr {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}
impl Eq for EvalProbeExpr {}

impl std::hash::Hash for EvalProbeExpr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.inner).hash(state);
    }
}

impl datafusion::physical_expr::PhysicalExpr for EvalProbeExpr {
    fn data_type(&self, input_schema: &Schema) -> datafusion::error::Result<DataType> {
        self.inner.data_type(input_schema)
    }

    fn nullable(&self, input_schema: &Schema) -> datafusion::error::Result<bool> {
        self.inner.nullable(input_schema)
    }

    fn evaluate(
        &self,
        batch: &arrow::record_batch::RecordBatch,
    ) -> datafusion::error::Result<datafusion::logical_expr::ColumnarValue> {
        let rows = batch.num_rows();
        self.eval_calls.fetch_add(1, Ordering::Relaxed);
        self.max_batch_rows.fetch_max(rows, Ordering::Relaxed);
        self.total_evaluated_rows.fetch_add(rows, Ordering::Relaxed);
        let out = self.inner.evaluate(batch)?;
        if let datafusion::logical_expr::ColumnarValue::Array(ref arr) = out {
            self.max_eval_bytes
                .fetch_max(arr.get_array_memory_size(), Ordering::Relaxed);
        }
        Ok(out)
    }

    fn children(&self) -> Vec<&Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        vec![&self.inner]
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    ) -> datafusion::error::Result<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        Ok(Arc::new(Self {
            inner: Arc::clone(&children[0]),
            eval_calls: Arc::clone(&self.eval_calls),
            max_batch_rows: Arc::clone(&self.max_batch_rows),
            total_evaluated_rows: Arc::clone(&self.total_evaluated_rows),
            max_eval_bytes: Arc::clone(&self.max_eval_bytes),
        }))
    }

    fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt_sql(f)
    }
}

/// Runs one expanding-concat OOM scenario on either the live-code path
/// (`source_array == None`) or fallback Arrow path (`source_array == Some`)
/// and returns the observed [`EvalProbeCounters`].
fn run_expanding_concat_oom_probe(
    concat_inner: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    source_field: &Arc<Field>,
    total_rows: usize,
    tight_limit: usize,
    external_bytes: usize,
    source_array: Option<&arrow::array::ArrayRef>,
) -> EvalProbeCounters {
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::mask::Mask;

    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;

    let (probe_expr, counters) = EvalProbeExpr::wrap(Arc::clone(concat_inner));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
    {
        let mut res = FusedReservation::new("test-chunked-concat", &pool);
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        let ctx = DictFlushCtx {
            source_field,
            key_expr: Some(&probe_expr),
            work_diag: None,
            cancel: None,
        };
        let err = if let Some(arr) = source_array {
            acc.consume_fallback_arrow_with_reservation(
                arr,
                None,
                &ctx,
                Some((&mut res, external_bytes)),
            )
            .expect_err("concat fallback must hit tight pool")
        } else {
            let dict_vals =
                VarBinViewArray::from_iter_str((0..total_rows).map(|i| format!("{i:04}")));
            let dict_slice = DictValuesSlice::VarBinView {
                values: dict_vals,
                validity: Mask::new_true(total_rows),
            };
            let codes: Vec<u32> = (0..total_rows).map(|i| u32::try_from(i).unwrap()).collect();
            let counter = make_all_valid_counter(total_rows, &codes);
            acc.consume_live_codes_with_reservation(
                dict_slice,
                &counter.view(),
                &ctx,
                Some((&mut res, external_bytes)),
            )
            .expect_err("concat live-code must hit tight pool")
        };
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    }
    assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
    counters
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
    use arrow::array::ArrayRef;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    use super::super::DERIVED_EXPR_CHUNK_ROWS;

    let (total_rows, tight_limit, zero_eval_ext) = (2_048_usize, 2 * 1024 * 1024, 1_536 * 1024);
    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let concat_inner: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "concat",
        datafusion::functions::string::concat(),
        vec![
            Arc::new(Column::new("url", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("x".repeat(64 * 1024))))),
        ],
        Arc::new(Field::new("concat_url", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let source_array: ArrayRef = Arc::new(StringArray::from(
        (0..total_rows)
            .map(|i| format!("{i:04}"))
            .collect::<Vec<_>>(),
    ));

    for arr_opt in [None, Some(&source_array)] {
        let bounded = run_expanding_concat_oom_probe(
            &concat_inner,
            &source_field,
            total_rows,
            tight_limit,
            0,
            arr_opt,
        );
        assert!(bounded.max_batch_rows.load(Ordering::Relaxed) < DERIVED_EXPR_CHUNK_ROWS);
        assert!(bounded.max_eval_bytes.load(Ordering::Relaxed) <= tight_limit);
        assert!(bounded.total_evaluated_rows.load(Ordering::Relaxed) < total_rows);

        let rejected = run_expanding_concat_oom_probe(
            &concat_inner,
            &source_field,
            total_rows,
            tight_limit,
            zero_eval_ext,
            arr_opt,
        );
        assert_eq!(rejected.eval_calls.load(Ordering::Relaxed), 0);
        assert_eq!(rejected.total_evaluated_rows.load(Ordering::Relaxed), 0);
    }
}

/// Verifies `inner` is rejected BEFORE invoking `evaluate` (`eval_calls == 0`)
/// under `pool_limit` on both live-code and fallback Arrow paths.
fn assert_rejects_before_eval_both_paths(
    label: &str,
    inner: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    source_field: &Arc<Field>,
    source_array: &arrow::array::ArrayRef,
    pool_limit: usize,
) {
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::mask::Mask;

    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;

    // Live-code path.
    let (probe_expr, live_c) = EvalProbeExpr::wrap(Arc::clone(inner));
    let dict_slice = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_str(["a", "b"]),
        validity: Mask::new_true(2),
    };
    let counter = make_all_valid_counter(2, &[0_u32, 1_u32]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
    {
        let mut res = FusedReservation::new("test-multibyte-pad-live", &pool);
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        let ctx = DictFlushCtx {
            source_field,
            key_expr: Some(&probe_expr),
            work_diag: None,
            cancel: None,
        };
        let err = acc
            .consume_live_codes_with_reservation(
                dict_slice,
                &counter.view(),
                &ctx,
                Some((&mut res, 0)),
            )
            .expect_err("3 MiB pool must refuse 4 MiB multibyte pad on live-code path");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "{label} live: {err:?}"
        );
    }
    assert_eq!(
        pool.reserved(),
        0,
        "{label} live-code pool must settle to 0"
    );
    assert_eq!(
        live_c.eval_calls.load(Ordering::Relaxed),
        0,
        "{label} live-code must reject before eval"
    );

    // Fallback Arrow path.
    let (probe_expr, fb_c) = EvalProbeExpr::wrap(Arc::clone(inner));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
    {
        let mut res = FusedReservation::new("test-multibyte-pad-fallback", &pool);
        let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        let ctx = DictFlushCtx {
            source_field,
            key_expr: Some(&probe_expr),
            work_diag: None,
            cancel: None,
        };
        let err = acc
            .consume_fallback_arrow_with_reservation(source_array, None, &ctx, Some((&mut res, 0)))
            .expect_err("3 MiB pool must refuse 4 MiB multibyte pad on fallback path");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "{label} fb: {err:?}"
        );
    }
    assert_eq!(pool.reserved(), 0, "{label} fallback pool must settle to 0");
    assert_eq!(
        fb_c.eval_calls.load(Ordering::Relaxed),
        0,
        "{label} fallback must reject before eval"
    );
}

/// Verifies that `expr_static_row_bound` scales `lpad`/`rpad` character
/// target lengths by the fill literal's maximum UTF-8 character byte width
/// (and conservatively `4` bytes/char when the fill argument is
/// non-constant), and that both live-code and fallback paths reject
/// `lpad(col, 1_048_576, '😀')` and `rpad(col, 1_048_576, '😀')` under a
/// 3 MiB pool BEFORE invoking `evaluate` (`eval_calls == 0`).
#[test]
fn multibyte_lpad_and_rpad_reject_before_eval_on_live_code_and_fallback_paths() {
    use arrow::array::ArrayRef;
    use datafusion::logical_expr::ScalarUDF;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    use super::super::expr_static_row_bound;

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

    assert!(expr_static_row_bound(lpad_emoji.as_ref()).1 >= 4 * 1024 * 1024);
    assert!(expr_static_row_bound(rpad_emoji.as_ref()).1 >= 4 * 1024 * 1024);
    assert_eq!(expr_static_row_bound(lpad_ascii.as_ref()).1, 1_048_576);
    assert!(expr_static_row_bound(lpad_dynamic_fill.as_ref()).1 >= 4 * 1024 * 1024);

    let pool_limit = 3 * 1024 * 1024;
    let source_array: ArrayRef = Arc::new(StringArray::from(vec!["a", "b"]));
    for (label, inner) in [
        ("lpad_emoji", lpad_emoji),
        ("rpad_emoji", rpad_emoji),
        ("lpad_dynamic_fill", lpad_dynamic_fill),
    ] {
        assert_rejects_before_eval_both_paths(
            label,
            &inner,
            &source_field,
            &source_array,
            pool_limit,
        );
    }
}

/// Verifies that `consume_null_rows` applies [`DerivedExprChunkEstimator`]
/// pre-evaluation admission BEFORE calling `evaluate` on an all-NULL
/// dictionary with `concat(col, <large literal>)`, rejecting with
/// `ResourcesExhausted` and `eval_calls == 0` while settling the pool to `0`.
#[test]
fn all_null_dictionary_derived_concat_rejects_before_eval() {
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::logical_expr::ScalarUDF;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;
    use vortex::mask::Mask;

    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;

    let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
    let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
    let concat_inner: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "concat",
        concat_udf,
        vec![
            Arc::new(Column::new("url", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                "z".repeat(2 * 1024 * 1024),
            )))),
        ],
        Arc::new(Field::new("concat_url", DataType::Utf8, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let (probe_expr, counters) = EvalProbeExpr::wrap(concat_inner);

    let dict_slice = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str([None::<&str>; 2]),
        validity: Mask::new_false(2),
    };
    let mut counter = OwnedCodeCounts::default();
    counter.prepare_for_dict(2);
    counter
        .consume_tile(PrimitiveTile {
            values: &[0_u32; 16],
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
            .consume_live_codes_with_reservation(
                dict_slice,
                &counter.view(),
                &ctx,
                Some((&mut res, 0)),
            )
            .expect_err("1 MiB pool must refuse 2 MiB concat on all-NULL dictionary");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    }
    assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
    assert_eq!(
        counters.eval_calls.load(Ordering::Relaxed),
        0,
        "consume_null_rows must pre-admit and reject BEFORE invoking evaluate"
    );
}

/// Evaluates `codes` against `slice` and asserts zero key hash recomputations.
fn flush_codes_zero_rehash(
    slice: DictValuesSlice,
    dict_len: usize,
    codes: &[u32],
    source_field: &FieldRef,
) -> usize {
    let mut counter = OwnedCodeCounts::default();
    counter.prepare_for_dict(dict_len);
    counter
        .consume_tile(PrimitiveTile {
            values: codes,
            validity: TileValidity::AllValid,
        })
        .unwrap();
    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    acc.consume_live_codes(slice, &counter.view(), source_field, None, None, None)
        .unwrap();
    assert_eq!(acc.keys().hash_computations(), 0);
    acc.len()
}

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
    let (mut offsets, mut bytes) = (vec![0_u32], Vec::new());
    for i in 0..n {
        bytes.extend_from_slice(format!("https://zero-rehash.example.com/page/{i:04}").as_bytes());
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
    let all_codes: Vec<u32> = (0..n).map(|i| u32::try_from(i).unwrap()).collect();
    assert_eq!(
        flush_codes_zero_rehash(slice.clone(), n, &all_codes, &source_field),
        n
    );
    assert_eq!(
        flush_codes_zero_rehash(slice, n, &[2_u32, 17, 63, 17], &source_field),
        3
    );
}

fn make_vbv_dict_acc(prefix: &str, count: usize, source_field: &FieldRef) -> DictGroupAccumulator {
    let vals: Vec<Option<String>> = (0..count)
        .map(|i| Some(format!("{prefix}-{i:04}-{}", "x".repeat(64))))
        .collect();
    let slice = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_nullable_str(vals),
        validity: vortex::mask::Mask::new_true(count),
    };
    let mut counter = OwnedCodeCounts::default();
    counter.prepare_for_dict(count);
    let codes: Vec<u32> = (0..count).map(|i| u32::try_from(i).unwrap()).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &codes,
            validity: TileValidity::AllValid,
        })
        .unwrap();
    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    acc.consume_live_codes(slice, &counter.view(), source_field, None, None, None)
        .unwrap();
    acc
}

/// Verifies [`MergeSlotRemapScratch`] reuses one flat allocation across
/// multiple partition merges and `estimate_reused_dest_bytes_cancellable`
/// sizes registry footprint from participating dictionaries only.
#[test]
fn merge_slot_remap_scratch_reuses_allocation_and_sizes_participating_dicts_only() {
    use super::super::MergeSlotRemapScratch;

    let sf = Arc::new(Field::new("url", DataType::Utf8, false));
    let (src0, src1) = (
        make_vbv_dict_acc("small", 8, &sf),
        make_vbv_dict_acc("large", 512, &sf),
    );
    let large_dict_bytes = src1.registry().varbinview_bytes();
    assert!(large_dict_bytes > 32_000);
    let sources = [src0, src1];

    let mut scratch = MergeSlotRemapScratch::default();
    scratch.prepare(&sources);
    let (ptr_before, bytes_before) = (scratch.slots.as_ptr(), scratch.allocated_bytes());
    let mut dest = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);

    let part0: Vec<(u32, u32)> = (0..8).map(|g| (0, g)).collect();
    let (est0, _) = dest
        .estimate_reused_dest_bytes_cancellable(&sources, &part0, &mut scratch, None)
        .unwrap();
    assert!(
        est0 < large_dict_bytes,
        "est0={est0} large={large_dict_bytes}"
    );
    dest.merge_selected_from_cancellable_with_scratch(&sources, &part0, &mut scratch, None)
        .unwrap();
    assert_eq!(dest.len(), 8);
    dest.clear_retain_capacity();

    let part1: Vec<(u32, u32)> = (0..8).map(|g| (1, g)).collect();
    let (est1, _) = dest
        .estimate_reused_dest_bytes_cancellable(&sources, &part1, &mut scratch, None)
        .unwrap();
    assert!(
        est1 >= large_dict_bytes,
        "est1={est1} large={large_dict_bytes}"
    );
    dest.merge_selected_from_cancellable_with_scratch(&sources, &part1, &mut scratch, None)
        .unwrap();
    assert_eq!(
        (
            dest.len(),
            scratch.slots.as_ptr(),
            scratch.allocated_bytes()
        ),
        (8, ptr_before, bytes_before)
    );
}

async fn write_custom_dict_vortex_fixture(
    dict_vals: &[&str],
    codes: &[u32],
    file_name: &str,
) -> (
    Arc<dyn object_store::ObjectStore>,
    Vec<datafusion::datasource::physical_plan::FileGroup>,
    arrow::datatypes::SchemaRef,
    vortex::session::VortexSession,
) {
    use arrow::datatypes::Field;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::FileGroup;
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;

    let values = VarBinViewArray::from_iter_str(dict_vals.iter().copied()).into_array();
    let dict = DictArray::try_new(
        PrimitiveArray::new(Buffer::from(codes.to_vec()), Validity::NonNullable).into_array(),
        values,
    )
    .expect("dict")
    .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![dict],
        codes.len(),
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut buf = Vec::new();
    vx_session
        .write_options()
        .write(&mut buf, struct_arr.to_array_stream())
        .await
        .expect("write");
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let path = ObjectPath::from(file_name);
    let file_len = u64::try_from(buf.len()).expect("len");
    store.put(&path, buf.into()).await.expect("put");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "url",
        DataType::Utf8View,
        false,
    )]));
    let fgs = vec![FileGroup::new(vec![PartitionedFile::new(
        path.to_string(),
        file_len,
    )])];
    (store, fgs, schema, vx_session)
}

async fn write_dict_vortex_fixture(
    dict_len: usize,
) -> (
    Arc<dyn object_store::ObjectStore>,
    Vec<datafusion::datasource::physical_plan::FileGroup>,
    arrow::datatypes::SchemaRef,
    vortex::session::VortexSession,
) {
    let dict_owned: Vec<String> = (0..dict_len)
        .map(|i| format!("https://big.test/p/{i:06}"))
        .collect();
    let dict_refs: Vec<&str> = dict_owned.iter().map(String::as_str).collect();
    let codes: Vec<u32> = (0..dict_len)
        .map(|i| u32::try_from(i).expect("u32"))
        .collect();
    write_custom_dict_vortex_fixture(&dict_refs, &codes, "oversized_dict.vortex").await
}

#[tokio::test]
async fn oversized_derived_dict_declines_to_row_fallback() {
    use arrow::datatypes::Field;

    let dict_len = crate::oracle::engine::countwalk::PERCODE_CODE_DOMAIN + 1;
    let (store, file_groups, schema, vx_session) = write_dict_vortex_fixture(dict_len).await;
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let (got, code_rows, fallback_rows, _) = super::run_fused_cw_exec(
        store,
        file_groups,
        schema,
        vx_session,
        (
            Some(super::make_prefix_regex_expr()),
            vec![DictGroupAggKind::CountStar],
            out_schema,
            None,
        ),
    )
    .await;
    assert!(code_rows == 0 && fallback_rows == dict_len);
    let total: i64 = got
        .iter()
        .flat_map(|b| {
            b.column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64")
                .values()
                .iter()
                .copied()
        })
        .sum();
    assert_eq!(total, i64::try_from(dict_len).expect("i64"));
}

#[derive(Debug)]
struct UnsortedFaultExpr(&'static str);
impl PartialEq for UnsortedFaultExpr {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}
impl Eq for UnsortedFaultExpr {}
impl std::hash::Hash for UnsortedFaultExpr {
    fn hash<H: std::hash::Hasher>(&self, s: &mut H) {
        self.0.hash(s);
    }
}
impl std::fmt::Display for UnsortedFaultExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fault({})", self.0)
    }
}
impl datafusion::physical_expr::PhysicalExpr for UnsortedFaultExpr {
    fn data_type(&self, _: &Schema) -> DataFusionResult<DataType> {
        Ok(DataType::Utf8)
    }
    fn nullable(&self, _: &Schema) -> DataFusionResult<bool> {
        Ok(true)
    }
    fn evaluate(
        &self,
        b: &RecordBatch,
    ) -> DataFusionResult<datafusion::logical_expr::ColumnarValue> {
        let col = arrow::compute::cast(b.column(0), &DataType::Utf8)?;
        let strs = col.as_any().downcast_ref::<StringArray>().expect("utf8");
        let mut out = Vec::with_capacity(strs.len());
        for i in 0..strs.len() {
            if strs.is_valid(i) && strs.value(i).contains(self.0) {
                return Err(DataFusionError::Execution("injected unsorted fault".into()));
            }
            out.push(strs.is_valid(i).then_some("g.test"));
        }
        Ok(datafusion::logical_expr::ColumnarValue::Array(Arc::new(
            StringArray::from(out),
        )))
    }
    fn children(&self) -> Vec<&Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        Vec::new()
    }
    fn with_new_children(
        self: Arc<Self>,
        _: Vec<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    ) -> DataFusionResult<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        Ok(self)
    }
    fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fault({})", self.0)
    }
}

async fn run_unsorted_min_fault(
    codes: &[u32],
) -> DataFusionResult<(Vec<RecordBatch>, usize, usize)> {
    use crate::oracle::fused::grouped_exec::{FusedDictGroupExec, FusedDictGroupSpec};
    use crate::oracle::fused::{CODE_DOMAIN_ROWS_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC};
    use datafusion::datasource::physical_plan::{FileScanConfigBuilder, FileSource as _};
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_plan::{ExecutionPlan as _, collect};
    use datafusion::prelude::SessionContext;
    use datafusion::scalar::ScalarValue;
    use vortex_datafusion::VortexSource;

    let dict = [
        "https://g.test/z",
        "https://excl.test/fault",
        "https://g.test/a",
        "https://sel.test/fault",
    ];
    let (store, fgs, schema, vx) =
        write_custom_dict_vortex_fixture(&dict, codes, "unsorted.vortex").await;
    let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Utf8View(Some(
            "https://excl.test/fault".into(),
        )))),
    ));
    let vs = Arc::new(
        VortexSource::new(Arc::clone(&schema).into(), vx)
            .try_pushdown_filters(vec![pred], &datafusion::config::ConfigOptions::default())?
            .updated_node
            .expect("u")
            .downcast_ref::<VortexSource>()
            .expect("vx")
            .clone(),
    );
    let url = ObjectStoreUrl::parse("memory://cw_unsorted/").expect("url");
    let fsc = FileScanConfigBuilder::new(url.clone(), Arc::clone(&vs) as _)
        .with_file_groups(fgs)
        .build();
    let out_s = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("bl", DataType::Int64, true),
        Field::new("mn", DataType::Utf8View, true),
    ]));
    let exec = Arc::new(FusedDictGroupExec::from_spec(FusedDictGroupSpec {
        file_scan_config: fsc,
        vortex_source: vs,
        source_scan_col: 0,
        source_field: Arc::new(schema.field(0).clone()),
        key_expr: Some(Arc::new(UnsortedFaultExpr("fault"))),
        key_output_type: DataType::Utf8,
        aggs: vec![
            DictGroupAggKind::SumLengthSameCol {
                metric: crate::oracle::fused::dictionary::countwalk::LengthMetric::ByteLength,
                output_type: DataType::Int64,
            },
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8View,
            },
        ],
        output_mode: AggregateOutputMode::Single,
        output_schema: out_s,
        has_filter: true,
    }));
    let ctx = SessionContext::new();
    ctx.runtime_env().register_object_store(url.as_ref(), store);
    let batches = collect(Arc::clone(&exec) as _, ctx.task_ctx()).await?;
    let ms = exec.metrics().expect("metrics");
    let sum_m = |n: &str| {
        ms.iter()
            .filter(|m| m.value().name() == n)
            .map(|m| m.value().as_usize())
            .sum()
    };
    Ok((
        batches,
        sum_m(CODE_DOMAIN_ROWS_METRIC),
        sum_m(FULL_STRING_FALLBACK_ROWS_METRIC),
    ))
}

#[tokio::test]
async fn unsorted_dict_min_text_skips_excluded_fault_before_eval() {
    let _diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let ok_codes = [0_u32, 1, 2].repeat(300);
    let (got, code_rows, fb_rows) = run_unsorted_min_fault(&ok_codes)
        .await
        .expect("excluded fault skipped");
    assert_eq!((got.len(), code_rows, fb_rows), (1, 600, 0));
    let bl_col = got[0]
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    let min_col = got[0]
        .column(2)
        .as_any()
        .downcast_ref::<arrow::array::StringViewArray>()
        .unwrap();
    assert_eq!(
        (bl_col.value(0), min_col.value(0)),
        (9_600, "https://g.test/a")
    );

    let sel_codes = [0_u32, 1, 2, 3].repeat(300);
    let err = run_unsorted_min_fault(&sel_codes)
        .await
        .expect_err("selected fault must raise");
    assert!(
        err.to_string().contains("injected unsorted fault"),
        "err={err}"
    );
}

#[test]
fn unsorted_group_initial_insert_refusal_settles_zero() {
    use crate::oracle::fused::grouped_exec::fold_unsorted_group_entry;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::resources::hashmap_bytes::{hashmap_backing_bytes, hashmap_next_backing_bytes};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use std::collections::HashMap;

    type V = (u64, u64, u32, Vec<u8>);
    let init = hashmap_next_backing_bytes::<[u64; 2], V>(0);
    let grow = hashmap_next_backing_bytes::<[u64; 2], V>(3);
    // Exact 1-byte-short refusal on initial allocation.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(init + 128 - 1));
    let mut group_res = FusedReservation::new("cw_unsorted_init_oom", &pool);
    let mut groups: HashMap<[u64; 2], V> = HashMap::new();
    let err = fold_unsorted_group_entry(&mut groups, &mut group_res, [1, 2], 128, 0, &[b'z'; 128])
        .unwrap_err();
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!((groups.len(), groups.capacity()), (0, 0));
    drop(group_res);
    assert_eq!(pool.reserved(), 0);
    // Exact initial funding + 1-byte-short resize-overlap refusal on 4th group.
    let pool2: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(init + grow + 4 - 1));
    let mut res2 = FusedReservation::new("cw_unsorted_grow_oom", &pool2);
    let mut g2: HashMap<[u64; 2], V> = HashMap::new();
    for i in 0_u32..3 {
        let k = u64::from(i);
        fold_unsorted_group_entry(&mut g2, &mut res2, [k, k + 1], 1, i, b"a").unwrap();
    }
    assert_eq!(
        pool2.reserved(),
        hashmap_backing_bytes::<[u64; 2], V>(g2.capacity()) + 3
    );
    let err2 = fold_unsorted_group_entry(&mut g2, &mut res2, [9, 9], 1, 9, b"b").unwrap_err();
    assert!(matches!(err2, DataFusionError::ResourcesExhausted(_)));
    assert_eq!((g2.len(), g2.capacity()), (3, 3));
    drop((g2, res2));
    assert_eq!(pool2.reserved(), 0);
}

#[test]
fn unsorted_group_min_replacement_refusal_settles_zero() {
    use crate::oracle::fused::grouped_exec::fold_unsorted_group_entry;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use std::collections::HashMap;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut group_res = FusedReservation::new("cw_unsorted_min_oom", &pool);
    let mut groups: HashMap<[u64; 2], (u64, u64, u32, Vec<u8>)> = HashMap::new();
    fold_unsorted_group_entry(&mut groups, &mut group_res, [1, 2], 4, 0, b"zzzz").unwrap();
    let used = pool.reserved();
    let rem = 512 - used;
    let bigger_min = vec![b'a'; rem + 64];
    let err = fold_unsorted_group_entry(&mut groups, &mut group_res, [1, 2], 1, 1, &bigger_min)
        .unwrap_err();
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(groups[&[1, 2]].3.as_slice(), b"zzzz");
    assert!(groups[&[1, 2]].3.capacity() < bigger_min.len());
    drop((groups, group_res));
    assert_eq!(pool.reserved(), 0);
}
