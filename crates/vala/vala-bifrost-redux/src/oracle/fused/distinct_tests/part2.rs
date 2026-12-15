/// Proves Arrow dictionary `COUNT(col)` riders resolve logical dictionary
/// value validity (not just key nullness) and never overcount valid keys
/// pointing to `NULL` dictionary values.
#[test]
fn arrow_dictionary_count_rider_skips_null_dictionary_values() {
    use arrow::array::{DictionaryArray, UInt32Array};
    use arrow::datatypes::UInt32Type;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    // Dictionary values: index 0 = "a", index 1 = NULL, index 2 = "b".
    // Keys are ALL non-null, but rows 1 and 4 reference NULL value index 1!
    let keys = UInt32Array::from(vec![Some(0), Some(1), Some(0), Some(2), Some(1)]);
    let values = Arc::new(StringArray::from(vec![Some("a"), None, Some("b")]));
    let dict_arr = DictionaryArray::<UInt32Type>::try_new(keys, values).expect("valid dict array");
    let grp_arr = Int64Array::from(vec![1_i64, 1, 1, 2, 2]);
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, false),
        Field::new(
            "d",
            DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)),
            true,
        ),
    ]));
    let batch =
        RecordBatch::try_new(schema, vec![Arc::new(grp_arr), Arc::new(dict_arr)]).expect("batch");

    // Grouped: group 1 has ["a", NULL, "a"] -> COUNT(DISTINCT d)=1, COUNT(d)=2, COUNT(*)=3;
    //          group 2 has ["b", NULL]      -> COUNT(DISTINCT d)=1, COUNT(d)=1, COUNT(*)=2.
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: Some(1),
                kind: RiderKind::Count {
                    input_type: DataType::Utf8,
                },
            },
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest dict batch");
    let out = agg.finish_final().expect("finish");
    let g = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("grp");
    let d = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("dist");
    let c = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(col)");
    let cs = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(*)");
    let mut by_grp = HashMap::new();
    for r in 0..out.num_rows() {
        by_grp.insert(g.value(r), (d.value(r), c.value(r), cs.value(r)));
    }
    assert_eq!(by_grp.get(&1), Some(&(1, 2, 3)));
    assert_eq!(by_grp.get(&2), Some(&(1, 1, 2)));
    assert_eq!(pool.reserved(), 0);
}

/// Proves [`ArenaStr`] retains its compact 24-byte layout with 64-bit
/// offsets (no 4 GiB per-worker offset ceiling).
#[test]
fn arena_str_uses_64_bit_offsets_without_size_regression() {
    use crate::oracle::fused::merge::ArenaStr;
    assert_eq!(size_of::<ArenaStr>(), 24);
    let s = ArenaStr {
        offset: u64::from(u32::MAX) + 128,
        hash: 42,
        len: 5,
        arena_id: 0,
    };
    assert!(s.offset > u64::from(u32::MAX));
}

/// Expected `(group, distinct_count, rider_sum, count_star)` row for fused
/// Top-K distinct-fold tests.
type TopKFoldExpectedRow = (Option<String>, i64, Option<i64>, i64);

/// Builds the `num_groups + 1` Top-K distinct-fold input batch, spec, and
/// exact expected rows (including ties and a NULL group).
fn build_topk_distinct_fold_fixture(
    num_groups: usize,
) -> (RecordBatch, FusedDistinctSpec, Vec<TopKFoldExpectedRow>) {
    use arrow::array::{ArrayRef, StringViewArray};

    let pad = "x".repeat(2_048);
    let mut grp_vals: Vec<Option<String>> = Vec::with_capacity(num_groups * 4 + 2);
    let mut dist_vals: Vec<Option<i64>> = Vec::with_capacity(num_groups * 4 + 2);
    let mut rider_vals: Vec<Option<i64>> = Vec::with_capacity(num_groups * 4 + 2);
    for d in 0..3_i64 {
        grp_vals.push(None);
        dist_vals.push(Some(d));
        rider_vals.push(None);
    }
    let mut expected_all: Vec<TopKFoldExpectedRow> = Vec::with_capacity(num_groups + 1);
    expected_all.push((None, 3, None, 3));
    for g in 0..num_groups {
        let name = format!("grp-{g:05}-{pad}");
        let uniq = i64::try_from((g % 11) + 1).expect("fits");
        let (mut sum, mut cnt) = (0_i64, 0_i64);
        for d in 0..uniq {
            grp_vals.push(Some(name.clone()));
            dist_vals.push(Some(d));
            let rv = i64::try_from((g % 7) + 1).expect("fits");
            rider_vals.push(Some(rv));
            sum += rv;
            cnt += 1;
        }
        grp_vals.push(Some(name.clone()));
        dist_vals.push(Some(0));
        rider_vals.push(Some(10));
        expected_all.push((Some(name), uniq, Some(sum + 10), cnt + 1));
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8View, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringViewArray::from(
                grp_vals.iter().map(Option::as_deref).collect::<Vec<_>>(),
            )) as ArrayRef,
            Arc::new(Int64Array::from(dist_vals)) as ArrayRef,
            Arc::new(Int64Array::from(rider_vals)) as ArrayRef,
        ],
    )
    .expect("batch");
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8View)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    (batch, spec, expected_all)
}

/// Runs 2-worker parallel merge over `batch` with `top_k` and `mode`, asserting
/// zero pool settlement and returning `(output_batch, merge_peak_bytes)`.
async fn run_topk_distinct_fold(
    batch: &RecordBatch,
    spec: &FusedDistinctSpec,
    top_k: Option<crate::oracle::fused::merge::DistinctTopKSpec>,
    mode: AggregateOutputMode,
) -> (RecordBatch, usize) {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let ingest_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let merge_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let merge_tracker = Arc::new(PeakTrackingPool::new(merge_inner));
    let merge_pool: Arc<dyn MemoryPool> = merge_tracker.clone();
    let chunk = batch.num_rows().div_ceil(2);
    let mut workers = Vec::with_capacity(2);
    for w in 0..2 {
        let start = (w * chunk).min(batch.num_rows());
        let len = batch.num_rows().saturating_sub(start).min(chunk);
        let mut agg = FusedDistinctAggregator::new_for_worker(
            spec.clone(),
            Arc::clone(&ingest_pool),
            None,
            u32::try_from(w).expect("fits"),
        );
        if len > 0 {
            agg.ingest_batch(&batch.slice(start, len)).expect("ingest");
        }
        workers.push(agg);
    }
    let (out, out_res) = merge_workers_parallel(
        spec.clone(),
        workers,
        mode,
        Arc::clone(&merge_pool),
        2,
        None,
        top_k,
    )
    .await
    .expect("merge");
    assert_eq!(ingest_pool.reserved(), 0);
    assert_eq!(out_res.reserved(), out.get_array_memory_size());
    drop(out_res);
    assert_eq!(merge_pool.reserved(), 0);
    (out, merge_tracker.peak_reserved())
}

/// Asserts that `out` rows match `expected` exactly in order.
fn assert_topk_fold_rows(out: &RecordBatch, expected: &[TopKFoldExpectedRow]) {
    use arrow::array::StringViewArray;

    assert_eq!(out.num_rows(), expected.len());
    let g_col = out
        .column(0)
        .as_any()
        .downcast_ref::<StringViewArray>()
        .expect("grp");
    let d_col = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let s_col = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let c_col = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    for (r, exp) in expected.iter().enumerate() {
        let actual_g = (!g_col.is_null(r)).then(|| g_col.value(r).to_owned());
        let actual_s = (!s_col.is_null(r)).then(|| s_col.value(r));
        assert_eq!((actual_g, d_col.value(r), actual_s, c_col.value(r)), *exp);
    }
}

/// Proves fused Top-K distinct-fold merge emits `output_rows == limit` in
/// exact primary + key tie-break order (covering `DESC`, `ASC`, `OFFSET`,
/// `NULLS FIRST`, distinct-count and rider ordering), ignores `top_k` in
/// `Partial` mode, and strictly reduces peak memory vs unbounded full-batch
/// string emission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fused_top_k_distinct_fold_emits_exact_limit_ordering_tiebreak_and_bounded_memory() {
    use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};

    let num_groups = 1_500usize;
    let (batch, spec, expected_all) = build_topk_distinct_fold_fixture(num_groups);

    let tk_desc = DistinctTopKSpec {
        limit: 10,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let (out_topk, peak_topk) =
        run_topk_distinct_fold(&batch, &spec, Some(tk_desc), AggregateOutputMode::Single).await;
    let mut exp_desc = expected_all.clone();
    exp_desc.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => x.cmp(y),
        })
    });
    assert_topk_fold_rows(&out_topk, &exp_desc[..10]);

    let tk_rider = DistinctTopKSpec {
        limit: 7,
        offset: 4,
        order_by: DistinctTopKOrderBy::Rider(0),
        descending: false,
        nulls_first: true,
        key_tie_break: Some((true, false)),
    };
    let (out_rider, _) =
        run_topk_distinct_fold(&batch, &spec, Some(tk_rider), AggregateOutputMode::Final).await;
    let mut exp_rider = expected_all;
    exp_rider.sort_by(|a, b| {
        let ord_s = match (a.2, b.2) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => x.cmp(&y),
        };
        ord_s.then_with(|| match (&a.0, &b.0) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => y.cmp(x),
        })
    });
    assert_topk_fold_rows(&out_rider, &exp_rider[4..11]);

    let (out_full, peak_full) =
        run_topk_distinct_fold(&batch, &spec, None, AggregateOutputMode::Single).await;
    assert_eq!(out_full.num_rows(), num_groups + 1);
    assert!(peak_topk < peak_full);

    let (out_partial, _) =
        run_topk_distinct_fold(&batch, &spec, Some(tk_desc), AggregateOutputMode::Partial).await;
    assert_eq!(out_partial.num_rows(), num_groups + 1);
}

/// Verifies fixed-capacity direct-mapped overwrite behavior above
/// `LOCAL_DEDUP_DIRECT_SLOTS` still absorbs hot repeats and preserves exact
/// distinct counts and rider totals.
fn assert_local_dedup_front_high_card_overwrite(
    pool: &Arc<dyn MemoryPool>,
    schema: Arc<Schema>,
    spec: FusedDistinctSpec,
) {
    use arrow::array::ArrayRef;

    let big_n = super::LOCAL_DEDUP_DIRECT_SLOTS + 4_000;
    let hot_repeats = 2_000usize;
    let mut big_grps: Vec<i64> = (0..big_n)
        .map(|i| i64::try_from(i % 10).expect("fits"))
        .collect();
    let mut big_vals: Vec<i64> = (0..big_n)
        .map(|i| i64::try_from(i).expect("fits"))
        .collect();
    let mut big_riders = vec![1_i64; big_n];
    for rep in 0..hot_repeats {
        let idx = rep % 16;
        big_grps.push(i64::try_from(idx % 10).expect("fits"));
        big_vals.push(i64::try_from(idx).expect("fits"));
        big_riders.push(1_i64);
    }
    let big_batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(big_grps)) as ArrayRef,
            Arc::new(Int64Array::from(big_vals)) as ArrayRef,
            Arc::new(Int64Array::from(big_riders)) as ArrayRef,
        ],
    )
    .expect("big batch");
    let mut big_agg = FusedDistinctAggregator::new(spec, Arc::clone(pool), None);
    big_agg.ingest_batch(&big_batch).expect("ingest high-card");
    assert!(big_agg.max_dedup_front_len() <= super::LOCAL_DEDUP_DIRECT_SLOTS);
    assert_eq!(
        big_agg.max_dedup_front_capacity(),
        super::LOCAL_DEDUP_DIRECT_SLOTS
    );
    assert!(big_agg.total_dedup_front_evictions() > 0);
    assert!(big_agg.total_dedup_front_hits() >= hot_repeats / 2);
    let big_out = big_agg.finish_final().expect("finish high-card");
    let big_d = big_out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let big_c = big_out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(*)");
    let sum_distincts: i64 = (0..big_out.num_rows()).map(|r| big_d.value(r)).sum();
    let sum_counts: i64 = (0..big_out.num_rows()).map(|r| big_c.value(r)).sum();
    assert_eq!(usize::try_from(sum_distincts).expect("non-negative"), big_n);
    assert_eq!(
        usize::try_from(sum_counts).expect("non-negative"),
        big_n + hot_repeats
    );
    assert_eq!(pool.reserved(), 0);
}

/// Proves the bounded worker-local [`LocalDedupFront`] suppresses
/// non-adjacent duplicate `(group_key, distinct_val)` pairs BEFORE SWWC
/// scatter (asserting exact scatter count reduction) while preserving exact
/// rider multiplicity and exact counts after front saturation/bypass.
#[test]
fn bounded_local_dedup_front_suppresses_non_adjacent_duplicates_before_scatter() {
    use arrow::array::ArrayRef;

    use crate::oracle::fused::test_support::PeakTrackingPool;

    let inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let tracker = Arc::new(PeakTrackingPool::new(inner));
    let pool: Arc<dyn MemoryPool> = tracker.clone();

    let unique_pairs = 500usize;
    let repeats = 20usize;
    let total_rows = unique_pairs * repeats;
    let mut grps = Vec::with_capacity(total_rows);
    let mut vals = Vec::with_capacity(total_rows);
    let mut riders = Vec::with_capacity(total_rows);
    for _ in 0..repeats {
        for p in 0..unique_pairs {
            grps.push(i64::try_from(p % 50).expect("fits"));
            vals.push(i64::try_from(p).expect("fits"));
            riders.push(3_i64);
        }
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(grps)) as ArrayRef,
            Arc::new(Int64Array::from(vals)) as ArrayRef,
            Arc::new(Int64Array::from(riders)) as ArrayRef,
        ],
    )
    .expect("batch");
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };

    let mut agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest interleaved");
    assert!(agg.total_dedup_front_hits() > (total_rows - unique_pairs) * 9 / 10);
    assert!(agg.total_scattered_pairs() < total_rows / 5);

    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 50);
    let d_col = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let c_col = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(*)");
    let s_col = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    for r in 0..50 {
        assert_eq!(d_col.value(r), 10);
        assert_eq!(c_col.value(r), 200);
        assert_eq!(s_col.value(r), 600);
    }
    assert!(tracker.peak_reserved() > 0);
    assert_eq!(pool.reserved(), 0);

    assert_local_dedup_front_high_card_overwrite(&pool, schema, spec);
}

/// Proves content-interned string fallback probes [`BoundedStringInterner`]
/// BEFORE copying bytes into [`ByteArena`], copying each unique fallback
/// string exactly once (asserting strict `arena.allocated_bytes()` bound).
#[test]
fn content_interned_string_fallback_copies_each_unique_string_once() {
    use arrow::array::{ArrayRef, StringViewArray};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let unique_groups = 50usize;
    let rows_per_group = 200usize;
    let total_rows = unique_groups * rows_per_group;

    // Each unique group string is exactly 100 bytes -> 5,000 unique bytes vs
    // 1,000,000 total row bytes without content interning.
    let unique_strs: Vec<String> = (0..unique_groups)
        .map(|g| format!("fallback-group-{g:05}-{}", "z".repeat(79)))
        .collect();
    for s in &unique_strs {
        assert_eq!(s.len(), 100);
    }

    let mut grp_col = Vec::with_capacity(total_rows);
    let mut dist_col = Vec::with_capacity(total_rows);
    for r in 0..total_rows {
        grp_col.push(unique_strs[r % unique_groups].as_str());
        dist_col.push(i64::try_from((r / unique_groups) % 7).expect("fits"));
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8View, false),
        Field::new("uid", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringViewArray::from(grp_col)) as ArrayRef,
            Arc::new(Int64Array::from(dist_col)) as ArrayRef,
        ],
    )
    .expect("batch");

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8View)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Single,
    };

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest fallback strings");

    assert_eq!(
        agg.str_interner_hits(),
        total_rows - unique_groups,
        "every repeated fallback string must hit BoundedStringInterner"
    );
    assert_eq!(
        agg.arena_len_bytes(),
        unique_groups * 100,
        "ByteArena must copy each unique fallback string exactly once"
    );
    assert!(
        agg.arena_allocated_bytes() <= 16_384,
        "arena allocated bytes ({}) must stay tightly bounded to unique strings, not 1,000,000 row bytes",
        agg.arena_allocated_bytes()
    );

    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), unique_groups);
    let d = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let c = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(*)");
    for r in 0..unique_groups {
        assert_eq!(d.value(r), 7);
        assert_eq!(c.value(r), i64::try_from(rows_per_group).expect("fits"));
    }
    assert_eq!(pool.reserved(), 0);
}

/// Proves [`DistinctDedupScratch::estimate_capacity_bytes`] matches actual
/// `DistinctDedupScratch::with_capacity(cap).allocated_bytes()` at
/// power-of-two and load-factor boundaries (`0, 1, 13, 12_289, 16_384`).
#[test]
fn distinct_dedup_scratch_estimate_capacity_matches_actual_boundaries() {
    use super::{ArenaStr, DistinctDedupScratch, Int64GroupKey};

    for cap in [0_usize, 1, 13, 12_289, 16_384] {
        let est_i64 = DistinctDedupScratch::<Int64GroupKey, i64>::estimate_capacity_bytes(cap);
        let act_i64 =
            DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(cap).allocated_bytes();
        assert_eq!(
            est_i64, act_i64,
            "DistinctDedupScratch::<Int64GroupKey, i64> estimate must match actual at cap={cap}"
        );

        let est_str = DistinctDedupScratch::<FusedGroupKey, ArenaStr>::estimate_capacity_bytes(cap);
        let act_str =
            DistinctDedupScratch::<FusedGroupKey, ArenaStr>::with_capacity(cap).allocated_bytes();
        assert_eq!(
            est_str, act_str,
            "DistinctDedupScratch::<FusedGroupKey, ArenaStr> estimate must match actual at cap={cap}"
        );
    }
}

/// Proves dropping an active [`run_bounded_merge_workers`] future (without
/// cancelling any external parent token) fires its [`CancelOnDropGuard`],
/// cancels `spawn_blocking` workers that synchronized at a [`std::sync::Barrier`],
/// and settles all live memory reservations back to `0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_bounded_merge_workers_active_drop_cancels_blocking_workers_and_settles_memory() {
    use std::sync::Barrier;
    use std::time::Duration;
    use tokio::sync::Notify;

    use super::{CancelOnDropGuard, TrackedReservation, run_bounded_merge_workers_sync};

    struct ActiveGuard(Arc<AtomicUsize>);
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let barrier = Arc::new(Barrier::new(2));
    let active_workers = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    let all_parked = Arc::new(Notify::new());

    let pool_w = Arc::clone(&pool);
    let barrier_w = Arc::clone(&barrier);
    let active_w = Arc::clone(&active_workers);
    let entered_w = Arc::clone(&entered);
    let parked_w = Arc::clone(&all_parked);

    let handle = tokio::spawn(async move {
        let cancel_token = CancellationToken::new();
        let _guard = CancelOnDropGuard(cancel_token.clone());
        let cancel_for_task = cancel_token.clone();
        tokio::task::spawn_blocking(move || {
            let mut queue = super::MergeQueue::new(&pool_w, 2)?;
            queue.push(0_usize)?;
            queue.push(1_usize)?;
            run_bounded_merge_workers_sync(
                queue,
                2,
                Some(&cancel_for_task),
                "active drop merge test",
                move |_queue, cancel_c| -> DataFusionResult<()> {
                    active_w.fetch_add(1, Ordering::SeqCst);
                    let _active_guard = ActiveGuard(Arc::clone(&active_w));

                    let mut res = TrackedReservation::new("active_drop_blocking_worker", &pool_w);
                    res.try_grow_to(64 * 1024)?;

                    // Synchronize both blocking workers so both are
                    // provably concurrently active holding live reservations.
                    barrier_w.wait();
                    if entered_w.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                        parked_w.notify_one();
                    }

                    // Cooperatively wait for `CancelOnDropGuard` to cancel `cancel_c`.
                    while !cancel_c.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(DataFusionError::Execution("query cancelled".to_owned()))
                },
            )
        })
        .await
    });

    tokio::time::timeout(Duration::from_secs(5), all_parked.notified())
        .await
        .expect("both spawn_blocking merge workers must reach the barrier");
    assert_eq!(
        active_workers.load(Ordering::SeqCst),
        2,
        "both spawn_blocking merge workers must be concurrently active before drop"
    );
    assert!(
        pool.reserved() >= 128 * 1024,
        "both parked merge workers must hold live reservations before drop"
    );

    // Drop the running merge future directly with NO external parent token.
    handle.abort();
    let _ = handle.await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (active_workers.load(Ordering::SeqCst) > 0 || pool.reserved() > 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        active_workers.load(Ordering::SeqCst),
        0,
        "active drop must cancel and drain all spawn_blocking merge workers to 0"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "active drop must settle memory pool reservations to 0"
    );
}

/// Allocation-ordering OOM test for
/// [`super::convert_int64_merged_groups_admitted`]: proves that when
/// pre-admission of the destination `Vec<MergedGroup<FusedGroupKey>>` spine
/// fails with `ResourcesExhausted`, destination allocation does NOT occur
/// (`int64_conversion_dst_allocs() == 0`) and all reservations settle to 0.
#[test]
fn convert_int64_merged_groups_admitted_refuses_before_destination_allocation() {
    use super::super::merge::{Int64GroupKey, MergedGroup, TrackedReservation};

    let n = 4_096usize;
    let build_groups = || -> Vec<MergedGroup<Int64GroupKey>> {
        (0..n)
            .map(|i| MergedGroup {
                key: Int64GroupKey(Some(i64::try_from(i).expect("fits"))),
                distinct_counts: vec![1],
                distinct_values: Vec::new(),
                riders: Vec::new(),
            })
            .collect()
    };

    let sample = build_groups();
    let int_spine_bytes = sample
        .capacity()
        .saturating_mul(size_of::<MergedGroup<Int64GroupKey>>());
    let fused_spine_bytes = sample
        .len()
        .saturating_mul(size_of::<MergedGroup<FusedGroupKey>>());
    assert!(fused_spine_bytes > 0);

    // 1. Generous pool: succeeds and increments the destination-allocation
    //    counter (proving the counter is non-vacuous).
    let gen_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        (int_spine_bytes + fused_spine_bytes) * 4,
    ));
    let mut src_res = TrackedReservation::new("test_src_int_groups", &gen_pool);
    src_res
        .sync_exact(int_spine_bytes)
        .expect("source spine fits");
    super::reset_int64_conversion_dst_allocs();
    let (fused, res_out) = super::convert_int_merged_groups_admitted(
        sample,
        super::GroupReservations::single(&gen_pool, src_res).expect("source directory"),
        &gen_pool,
    )
    .expect("generous pool conversion succeeds");
    assert_eq!(
        super::int64_conversion_dst_allocs(),
        1,
        "succeeding conversion must record destination spine allocation"
    );
    assert_eq!(fused.len(), n);
    drop((fused, res_out));
    assert_eq!(gen_pool.reserved(), 0);

    // 2. Tight pool: fits source spine + (fused_spine_bytes - 1), so
    //    pre-admission MUST fail strictly BEFORE destination allocation.
    let tight_limit = int_spine_bytes + size_of::<TrackedReservation>() + fused_spine_bytes - 1;
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
    let tight_groups = build_groups();
    let mut tight_src_res = TrackedReservation::new("test_tight_src_int_groups", &tight_pool);
    tight_src_res
        .sync_exact(int_spine_bytes)
        .expect("source spine fits in tight pool");

    super::reset_int64_conversion_dst_allocs();
    let Err(err) = super::convert_int_merged_groups_admitted(
        tight_groups,
        super::GroupReservations::single(&tight_pool, tight_src_res).expect("source directory"),
        &tight_pool,
    ) else {
        panic!("tight pool below source + destination spine must return ResourcesExhausted");
    };
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(
        super::int64_conversion_dst_allocs(),
        0,
        "destination Vec::with_capacity must NOT occur when pre-admission refuses"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "all reservations must settle to 0 on refused conversion"
    );
}

/// Two-slice overlapping-dictionary fixture for Q13 memoization tests.
struct Q13DictMemoFixture {
    /// First dictionary (`["", "shoes", "laptop", "camera"]`).
    dict1: RetainedFlatDict,
    /// Second dictionary (`["camera", "phone", "shoes"]`).
    dict2: RetainedFlatDict,
    /// Slice 1 dictionary codes.
    s1_codes: Vec<u32>,
    /// Slice 1 distinct `UserID` values.
    s1_uids: Vec<i64>,
    /// Slice 1 rider values.
    s1_vals: Vec<i64>,
    /// Slice 2 dictionary codes.
    s2_codes: Vec<u32>,
    /// Slice 2 distinct `UserID` values.
    s2_uids: Vec<i64>,
    /// Slice 2 rider values.
    s2_vals: Vec<i64>,
    /// Expected distinct user sets per group string.
    ref_distinct: std::collections::HashMap<&'static str, std::collections::HashSet<i64>>,
    /// Expected `COUNT(*)` per group string.
    ref_count: std::collections::HashMap<&'static str, i64>,
    /// Expected `SUM(val)` per group string.
    ref_sum: std::collections::HashMap<&'static str, i64>,
}

impl Q13DictMemoFixture {
    /// Constructs the two-slice fixture and computes exact reference maps.
    fn build() -> Self {
        use std::collections::{HashMap, HashSet};

        use crate::storage::file_cache::UncachedFlatDictReservation;
        use vortex::buffer::Buffer;

        let dict1 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter([0u32, 0, 5, 11, 17]),
                bytes: b"shoeslaptopcamera".to_vec(),
                is_binary: false,
                is_sorted: false,
                empty_code: Some(0),
            },
            reservation: None,
        }));
        let dict2 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter([0u32, 6, 11, 16]),
                bytes: b"cameraphoneshoes".to_vec(),
                is_binary: false,
                is_sorted: false,
                empty_code: None,
            },
            reservation: None,
        }));
        let s1_codes: Vec<u32> = (0..600)
            .map(|i| 1 + u32::try_from(i % 3).expect("fits"))
            .collect();
        let s1_uids: Vec<i64> = (0..600).map(|i| i64::from(i % 15)).collect();
        let s1_vals: Vec<i64> = (0..600).map(|i| i64::from((i % 7) + 1)).collect();
        let s2_codes: Vec<u32> = (0..450)
            .map(|i| u32::try_from(i % 3).expect("fits"))
            .collect();
        let s2_uids: Vec<i64> = (0..450).map(|i| i64::from((i % 20) + 5)).collect();
        let s2_vals: Vec<i64> = (0..450).map(|i| i64::from((i % 5) + 2)).collect();

        let mut ref_distinct: HashMap<&'static str, HashSet<i64>> = HashMap::new();
        let mut ref_count: HashMap<&'static str, i64> = HashMap::new();
        let mut ref_sum: HashMap<&'static str, i64> = HashMap::new();
        let d1_names = ["", "shoes", "laptop", "camera"];
        let d2_names = ["camera", "phone", "shoes"];
        for i in 0..s1_codes.len() {
            let k = d1_names[s1_codes[i] as usize];
            ref_distinct.entry(k).or_default().insert(s1_uids[i]);
            *ref_count.entry(k).or_default() += 1;
            *ref_sum.entry(k).or_default() += s1_vals[i];
        }
        for i in 0..s2_codes.len() {
            let k = d2_names[s2_codes[i] as usize];
            ref_distinct.entry(k).or_default().insert(s2_uids[i]);
            *ref_count.entry(k).or_default() += 1;
            *ref_sum.entry(k).or_default() += s2_vals[i];
        }
        Self {
            dict1,
            dict2,
            s1_codes,
            s1_uids,
            s1_vals,
            s2_codes,
            s2_uids,
            s2_vals,
            ref_distinct,
            ref_count,
            ref_sum,
        }
    }

    /// Verifies pure Q13 dict-grouped distinct (0 riders) memoizes codes cleanly.
    fn assert_pure_q13(&self, pool: &Arc<dyn MemoryPool>) {
        let q13_spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Utf8)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let mut q13_agg = FusedDistinctAggregator::new(q13_spec, Arc::clone(pool), None);
        for (dict, codes, uids) in [
            (&self.dict1, &self.s1_codes, &self.s1_uids),
            (&self.dict2, &self.s2_codes, &self.s2_uids),
        ] {
            q13_agg
                .ingest_tile(
                    codes.len(),
                    &[
                        Some(TileColumn::DictFlatU32 {
                            dict,
                            codes: PrimitiveTile {
                                values: codes,
                                validity: TileValidity::AllValid,
                            },
                        }),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: uids,
                            validity: TileValidity::AllValid,
                        })),
                    ],
                )
                .expect("ingest q13 slice");
        }
        assert_eq!(
            q13_agg.dict_code_dedup_skips(),
            (self.s1_codes.len() - 3) + (self.s2_codes.len() - 3)
        );
        let q13_out = q13_agg.finish_final().expect("finish q13");
        let keys = q13_out
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let cnts = q13_out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("distincts");
        assert_eq!(q13_out.num_rows(), self.ref_distinct.len());
        for r in 0..q13_out.num_rows() {
            assert_eq!(
                cnts.value(r),
                i64::try_from(self.ref_distinct[keys.value(r)].len()).expect("fits")
            );
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies dict-grouped distinct with `COUNT(*)` + `SUM` riders reuses
    /// memoized `code -> (ArenaStr, group_slot)` across slices.
    fn assert_with_riders(&self, pool: &Arc<dyn MemoryPool>) {
        let rider_spec = FusedDistinctSpec {
            group_cols: vec![(0, DataType::Utf8)],
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![
                RiderColSpec {
                    col_idx: None,
                    kind: RiderKind::CountStar,
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Sum {
                        input_type: DataType::Int64,
                        output_type: DataType::Int64,
                    },
                },
            ],
            output_mode: AggregateOutputMode::Single,
        };
        let mut r_agg = FusedDistinctAggregator::new(rider_spec, Arc::clone(pool), None);
        for (dict, codes, uids, vals) in [
            (&self.dict1, &self.s1_codes, &self.s1_uids, &self.s1_vals),
            (&self.dict2, &self.s2_codes, &self.s2_uids, &self.s2_vals),
        ] {
            r_agg
                .ingest_tile(
                    codes.len(),
                    &[
                        Some(TileColumn::DictFlatU32 {
                            dict,
                            codes: PrimitiveTile {
                                values: codes,
                                validity: TileValidity::AllValid,
                            },
                        }),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: uids,
                            validity: TileValidity::AllValid,
                        })),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: vals,
                            validity: TileValidity::AllValid,
                        })),
                    ],
                )
                .expect("ingest rider slice");
        }
        assert_eq!(
            r_agg.dict_code_dedup_skips(),
            (self.s1_codes.len() - 3) + (self.s2_codes.len() - 3)
        );
        let r_out = r_agg.finish_final().expect("finish dict riders");
        let r_keys = r_out
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let r_dist = r_out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("dist");
        let r_cnt = r_out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let r_sum = r_out
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        assert_eq!(r_out.num_rows(), self.ref_distinct.len());
        for r in 0..r_out.num_rows() {
            let k = r_keys.value(r);
            assert_eq!(
                r_dist.value(r),
                i64::try_from(self.ref_distinct[k].len()).expect("fits")
            );
            assert_eq!(r_cnt.value(r), self.ref_count[k]);
            assert_eq!(r_sum.value(r), self.ref_sum[k]);
        }
        assert_eq!(pool.reserved(), 0);
    }
}

/// Proves `Q13`-style string-grouped `COUNT(DISTINCT UserID)` memoizes
/// `code -> ArenaStr` (and `code -> group_slot` when riders are present)
/// across multiple overlapping dictionary slices with `SearchPhrase <> ''`
/// filtered rows, duplicate `(SearchPhrase, UserID)` pairs, and `NULL`
/// distinct values.
#[test]
fn q13_dict_grouped_distinct_memoizes_codes_and_slots_across_slices() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let fixture = Q13DictMemoFixture::build();
    fixture.assert_pure_q13(&pool);
    fixture.assert_with_riders(&pool);
}

/// Asserts exact distinct count, `COUNT(*)`, `SUM`, and `AVG` rider parity for
/// every group in `out`.
fn assert_q08_q09_rider_output(
    out: &RecordBatch,
    ref_dist: &std::collections::HashMap<i64, std::collections::HashSet<i64>>,
    ref_cnt: &std::collections::HashMap<i64, i64>,
    ref_sum: &std::collections::HashMap<i64, i64>,
) {
    use arrow::array::Float64Array;

    let g_col = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("g");
    let d_col = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d");
    let c_col = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c");
    let s_col = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("s");
    let a_col = out
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("a");
    assert_eq!(out.num_rows(), ref_dist.len());
    for r in 0..out.num_rows() {
        let g = g_col.value(r);
        assert_eq!(
            d_col.value(r),
            i64::try_from(ref_dist[&g].len()).expect("fits")
        );
        assert_eq!(c_col.value(r), ref_cnt[&g]);
        assert_eq!(s_col.value(r), ref_sum[&g]);
        let expected_avg = (ref_sum[&g] as f64) / (ref_cnt[&g] as f64);
        assert!((a_col.value(r) - expected_avg).abs() < 1e-9);
    }
}

/// Proves `Q08`/`Q09` direct-mapped local pair dedup and dense small-int
/// group slot lookup preserve exact `SUM`/`COUNT`/`AVG` rider totals across
/// every row (including locally deduplicated repeats) and exact distinct
/// counts across high-skew and high-cardinality inputs.
#[test]
fn q08_q09_direct_mapped_dedup_and_dense_int_groups_preserve_riders_and_exact_counts() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::ArrayRef;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Avg {
                    input_type: DataType::Int64,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };

    let (mut grps, mut uids, mut vals) = (Vec::new(), Vec::new(), Vec::new());
    let high_card = super::LOCAL_DEDUP_DIRECT_SLOTS + 2_048;
    for i in 0..high_card {
        let g = if i % 17 == 0 {
            50_000 + i64::try_from(i % 4).expect("fits")
        } else {
            i64::try_from(i % 64).expect("fits")
        };
        grps.push(g);
        uids.push(i64::try_from(i).expect("fits"));
        vals.push(i64::try_from((i % 10) + 1).expect("fits"));
    }
    for rep in 0..4_096usize {
        grps.push(i64::try_from(rep % 8).expect("fits"));
        uids.push(i64::try_from(rep % 32).expect("fits"));
        vals.push(4_i64);
    }

    let mut ref_dist: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut ref_cnt: HashMap<i64, i64> = HashMap::new();
    let mut ref_sum: HashMap<i64, i64> = HashMap::new();
    for i in 0..grps.len() {
        ref_dist.entry(grps[i]).or_default().insert(uids[i]);
        *ref_cnt.entry(grps[i]).or_default() += 1;
        *ref_sum.entry(grps[i]).or_default() += vals[i];
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("region_id", DataType::Int64, false),
        Field::new("user_id", DataType::Int64, false),
        Field::new("metric", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(grps)) as ArrayRef,
            Arc::new(Int64Array::from(uids)) as ArrayRef,
            Arc::new(Int64Array::from(vals)) as ArrayRef,
        ],
    )
    .expect("batch");

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest q08/q09");
    assert!(agg.total_dedup_front_hits() >= 3_000);
    let out = agg.finish_final().expect("finish q08/q09");
    assert_q08_q09_rider_output(&out, &ref_dist, &ref_cnt, &ref_sum);
    assert_eq!(pool.reserved(), 0);
}

/// Proves tight `MemoryPool` pre-allocation checks reject direct-mapped
/// [`LocalDedupFront`] and per-slice [`DictCodeCache`] allocations cleanly
/// with [`DataFusionError::ResourcesExhausted`] and settle `pool.reserved()`
/// back to `0` on drop.
#[test]
fn tight_memory_pool_pre_admits_direct_dedup_front_and_dict_cache_before_alloc() {
    use crate::storage::file_cache::UncachedFlatDictReservation;
    use vortex::buffer::Buffer;

    // 1. Pool large enough for 1-row scratch, too small for direct-mapped
    //    LocalDedupFront (`16_384 * size_of::<DirectDedupSlot<Int64GroupKey, i64>>()`).
    let dedup_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
    let int_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut agg = FusedDistinctAggregator::new(int_spec, Arc::clone(&dedup_pool), None);
    let one_g = [1_i64];
    let one_v = [99_i64];
    let err = agg
        .ingest_tile(
            1,
            &[
                Some(TileColumn::I64(PrimitiveTile {
                    values: &one_g,
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &one_v,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect_err("16 KiB pool must reject direct-mapped LocalDedupFront allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(agg.max_dedup_front_capacity(), 0);
    drop(agg);
    assert_eq!(dedup_pool.reserved(), 0);

    // 2. Pool large enough for 1-row scratch, too small for DictCodeCache
    //    `seen_gen + cached + cached_slot` on a 4,096-entry dictionary (~96 KiB).
    let dict_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let dict_entries = 4_096usize;
    let mut offsets = Vec::with_capacity(dict_entries + 1);
    let mut bytes = Vec::with_capacity(dict_entries);
    for i in 0..dict_entries {
        offsets.push(u32::try_from(bytes.len()).expect("fits"));
        bytes.push(b'a' + u8::try_from(i % 26).expect("fits"));
    }
    offsets.push(u32::try_from(bytes.len()).expect("fits"));
    let big_dict = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter(offsets),
            bytes,
            is_binary: false,
            is_sorted: false,
            empty_code: None,
        },
        reservation: None,
    }));
    let dict_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Single,
    };
    let mut d_agg = FusedDistinctAggregator::new(dict_spec, Arc::clone(&dict_pool), None);
    let one_code = [0_u32];
    let err = d_agg
        .ingest_tile(
            1,
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &big_dict,
                    codes: PrimitiveTile {
                        values: &one_code,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &one_v,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect_err("4 KiB pool must reject DictCodeCache pre-admission");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(d_agg);
    assert_eq!(dict_pool.reserved(), 0);
}

/// Proves [`LocalDedupFront`] enters adaptive bypass after consecutive misses
/// on a high-cardinality non-repeating stream (skipping table probes), then
/// automatically re-engages via periodic re-probing when a subsequent skewed
/// run arrives, while preserving exact distinct counts and zero leaked memory.
#[test]
fn local_dedup_front_adaptive_bypass_skips_thrashing_and_reengages_on_skew() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::ArrayRef;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int64, false),
        Field::new("v", DataType::Int64, false),
    ]));

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    let mut expected: HashMap<i64, HashSet<i64>> = HashMap::new();

    // Phase 1: 20,000 unique non-repeating pairs -> must trigger adaptive bypass.
    let high_card_n = 20_000usize;
    let hc_grps: Vec<i64> = (0..high_card_n)
        .map(|i| i64::try_from(i % 16).expect("fits"))
        .collect();
    let hc_vals: Vec<i64> = (0..high_card_n)
        .map(|i| i64::try_from(i).expect("fits"))
        .collect();
    for (&g, &v) in hc_grps.iter().zip(hc_vals.iter()) {
        expected.entry(g).or_default().insert(v);
    }
    let hc_batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(hc_grps)) as ArrayRef,
            Arc::new(Int64Array::from(hc_vals)) as ArrayRef,
        ],
    )
    .expect("hc batch");
    agg.ingest_batch(&hc_batch).expect("ingest high-card phase");

    let skipped_after_hc = agg.total_dedup_front_probes_skipped();
    assert!(
        skipped_after_hc > high_card_n * 8 / 10,
        "adaptive bypass must skip >80% of probes on non-repeating pairs (skipped={skipped_after_hc}/{high_card_n})"
    );
    assert_eq!(
        agg.total_dedup_front_hits(),
        0,
        "non-repeating stream must produce zero dedup front hits"
    );

    // Phase 2: skewed run of brand-new repeating pairs (interleaved so the
    // 1-register consecutive-run cache misses and only LocalDedupFront can absorb).
    let skew_n = 6_000usize;
    let skew_grps: Vec<i64> = (0..skew_n)
        .map(|i| i64::try_from(i % 8).expect("fits"))
        .collect();
    let skew_vals: Vec<i64> = (0..skew_n)
        .map(|i| 1_000_000 + i64::try_from(i % 16).expect("fits"))
        .collect();
    for (&g, &v) in skew_grps.iter().zip(skew_vals.iter()) {
        expected.entry(g).or_default().insert(v);
    }
    let skew_batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(skew_grps)) as ArrayRef,
            Arc::new(Int64Array::from(skew_vals)) as ArrayRef,
        ],
    )
    .expect("skew batch");
    agg.ingest_batch(&skew_batch).expect("ingest skewed phase");

    let hits_after_skew = agg.total_dedup_front_hits();
    assert!(
        hits_after_skew
            >= skew_n - usize::try_from(super::LOCAL_DEDUP_REPROBE_INTERVAL).expect("fits") - 64,
        "periodic re-probing must re-engage local dedup on returning skew (hits={hits_after_skew})"
    );

    let out = agg.finish_final().expect("finish");
    let g_col = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("g");
    let d_col = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d");
    assert_eq!(out.num_rows(), expected.len());
    for r in 0..out.num_rows() {
        let g = g_col.value(r);
        assert_eq!(
            d_col.value(r),
            i64::try_from(expected[&g].len()).expect("fits"),
            "exact distinct count mismatch for group {g}"
        );
    }
    assert_eq!(pool.reserved(), 0);
}

/// Ground-truth group accumulator for Section D hash-reuse parity tests.
#[derive(Default)]
struct SectionDExpectedGroup {
    /// Expected distinct `i64` values for domain 0.
    d0: std::collections::HashSet<i64>,
    /// Expected distinct string values for domain 1.
    d1: std::collections::HashSet<String>,
    /// Accumulated rider `SUM`.
    sum: i64,
    /// Whether at least one non-null rider value contributed to `sum`.
    has_sum: bool,
    /// Accumulated `COUNT(*)`.
    count_star: i64,
    /// Accumulated non-null `COUNT(r)`.
    count_val: i64,
}

/// Extracted output row `(d0_cnt, d1_cnt, sum, count_star, count_val)`.
type SectionDResultRow = (i64, i64, Option<i64>, i64, i64);

/// Builds the 3-worker batches for Section D grouped distinct parity and
/// populates `expected`.
fn build_section_d_worker_batches(
    expected: &mut std::collections::HashMap<Option<String>, SectionDExpectedGroup>,
) -> Vec<Vec<RecordBatch>> {
    use arrow::array::ArrayRef;

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("d0", DataType::Int64, true),
        Field::new("d1", DataType::Utf8, true),
        Field::new("r", DataType::Int64, true),
    ]));
    let mut worker_batches: Vec<Vec<RecordBatch>> = vec![Vec::new(), Vec::new(), Vec::new()];
    for (w, w_batches) in worker_batches.iter_mut().enumerate() {
        let (mut grps, mut d0s, mut d1s, mut rs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let skew_rows: usize = if w < 2 { 20_000 } else { 10_000 };
        for i in 0..skew_rows {
            grps.push(Some("skew_hot".to_owned()));
            d0s.push(
                (!i.is_multiple_of(11))
                    .then(|| i64::try_from((i + w * 500) % 9_000).expect("fits")),
            );
            d1s.push((!i.is_multiple_of(13)).then(|| format!("val_{}", (i + w * 300) % 4_500)));
            rs.push((!i.is_multiple_of(17)).then_some(3));
        }
        for g in 0..250usize {
            for j in 0..8usize {
                grps.push(Some(format!("g_{g:03}")));
                d0s.push(Some(i64::try_from((g * 10 + j + w) % 12).expect("fits")));
                d1s.push(Some(format!("s_{}", (j + w) % 5)));
                rs.push(Some(5));
            }
        }
        for _ in 0..10 {
            grps.push(Some("all_null_grp".to_owned()));
            d0s.push(None);
            d1s.push(None);
            rs.push(Some(7));
        }
        for j in 0..6 {
            grps.push(None);
            d0s.push((j % 2 == 0).then_some(42));
            d1s.push((j % 3 == 0).then(|| "null_grp_val".to_owned()));
            rs.push(Some(11));
        }
        for idx in 0..grps.len() {
            let e = expected.entry(grps[idx].clone()).or_default();
            if let Some(v) = d0s[idx] {
                e.d0.insert(v);
            }
            if let Some(ref s) = d1s[idx] {
                e.d1.insert(s.clone());
            }
            e.count_star += 1;
            if let Some(rv) = rs[idx] {
                e.sum += rv;
                e.has_sum = true;
                e.count_val += 1;
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(d0s)) as ArrayRef,
                Arc::new(StringArray::from(d1s)) as ArrayRef,
                Arc::new(Int64Array::from(rs)) as ArrayRef,
            ],
        )
        .expect("worker batch");
        w_batches.push(batch);
    }
    worker_batches
}

/// Builds a two-dictionary cross-dict tile pair (`flat_a`, `flat_b`) and
/// records its expected contributions into `expected`.
fn build_section_d_cross_dicts(
    expected: &mut std::collections::HashMap<Option<String>, SectionDExpectedGroup>,
) -> (RetainedFlatDict, RetainedFlatDict) {
    let dict_a_strs = ["skew_hot", "all_null_grp", "cross_dict_a", "cross_dict_b"];
    let dict_b_strs = ["cross_dict_b", "cross_dict_a", "all_null_grp", "skew_hot"];
    let flat_a = make_test_flat_dict(&dict_a_strs);
    let flat_b = make_test_flat_dict(&dict_b_strs);
    let dict_codes_a: [u32; 8] = [0, 1, 2, 3, 2, 3, 0, 1];
    let dict_codes_b: [u32; 8] = [3, 2, 1, 0, 1, 0, 3, 2];
    let dict_d0: [i64; 8] = [101, 0, 202, 303, 202, 304, 101, 0];
    let dict_d0_valid: [bool; 8] = [true, false, true, true, true, true, true, false];
    let dict_d1_strs: [Option<&str>; 8] = [
        Some("dict_x"),
        None,
        Some("dict_y"),
        Some("dict_z"),
        Some("dict_y"),
        Some("dict_w"),
        Some("dict_x"),
        None,
    ];
    let dict_r: [i64; 8] = [10, 20, 30, 40, 50, 60, 70, 80];
    for (strs, codes) in [(&dict_a_strs, &dict_codes_a), (&dict_b_strs, &dict_codes_b)] {
        for r in 0..codes.len() {
            let e = expected
                .entry(Some(strs[codes[r] as usize].to_owned()))
                .or_default();
            if dict_d0_valid[r] {
                e.d0.insert(dict_d0[r]);
            }
            if let Some(s) = dict_d1_strs[r] {
                e.d1.insert(s.to_owned());
            }
            e.count_star += 1;
            e.sum += dict_r[r];
            e.has_sum = true;
            e.count_val += 1;
        }
    }
    (flat_a, flat_b)
}

/// Ingests one 8-row cross-dictionary tile into `agg`.
fn ingest_section_d_dict_tile(
    agg: &mut FusedDistinctAggregator,
    flat: &RetainedFlatDict,
    codes: &[u32],
) {
    use arrow::array::ArrayRef;

    let dict_d0 = [101_i64, 0, 202, 303, 202, 304, 101, 0];
    let dict_d0_valid = [true, false, true, true, true, true, true, false];
    let dict_d1_strs: Vec<Option<&str>> = vec![
        Some("dict_x"),
        None,
        Some("dict_y"),
        Some("dict_z"),
        Some("dict_y"),
        Some("dict_w"),
        Some("dict_x"),
        None,
    ];
    let dict_r = [10_i64, 20, 30, 40, 50, 60, 70, 80];
    let d1_arr: ArrayRef = Arc::new(StringArray::from(dict_d1_strs));
    let lanes = [
        Some(super::TileColumn::DictFlatU32 {
            dict: flat,
            codes: PrimitiveTile {
                values: codes,
                validity: TileValidity::AllValid,
            },
        }),
        Some(super::TileColumn::I64(PrimitiveTile {
            values: &dict_d0,
            validity: TileValidity::Mask(&dict_d0_valid),
        })),
        Some(super::TileColumn::Arrow {
            array: d1_arr.as_ref(),
            offset: 0,
            mask_offset: 0,
            ancestor_mask: None,
        }),
        Some(super::TileColumn::I64(PrimitiveTile {
            values: &dict_r,
            validity: TileValidity::AllValid,
        })),
    ];
    agg.ingest_tile(codes.len(), &lanes)
        .expect("ingest cross-dict tile");
}

/// Extracts `group -> (d0, d1, sum, count_star, count_val)` from a Section D
/// output batch, asserting unique group keys.
fn extract_section_d_rows(
    batch: &RecordBatch,
) -> std::collections::HashMap<Option<String>, SectionDResultRow> {
    let grps = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("grp");
    let d0 = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d0");
    let d1 = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d1");
    let sum = batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let c_star = batch
        .column(4)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c_star");
    let c_val = batch
        .column(5)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c_val");
    let mut m = HashMap::new();
    for r in 0..batch.num_rows() {
        let k = (!grps.is_null(r)).then(|| grps.value(r).to_owned());
        let s = (!sum.is_null(r)).then(|| sum.value(r));
        let prev = m.insert(
            k.clone(),
            (d0.value(r), d1.value(r), s, c_star.value(r), c_val.value(r)),
        );
        assert!(prev.is_none(), "duplicate output group {k:?}");
    }
    m
}

/// Section D end-to-end invariant matrix under carried pair-hash reuse:
/// covers one heavily skewed group (`> DISTINCT_DIRECT_THRESHOLD` pairs
/// exercising 64-sub-bucket scatter + `dedup_bucket_with`), many groups,
/// repeated pairs across 3 workers, all-NULL distinct groups surviving with
/// `COUNT(DISTINCT) = 0`, riders (`SUM`, `COUNT(*)`, `COUNT(col)`) counted
/// exactly once per selected row including duplicate and NULL-distinct rows,
/// two independent distinct domains (`I64` + `Bytes`), cross-dictionary
/// string groups (`FlatDict` A vs `FlatDict` B with different code
/// assignments for the same semantic strings), and exact `Single` vs
/// `Partial -> Final` equivalence with `pool.reserved() == 0`.
/// Builds the Section D grouped distinct + riders specification for `mode`.
fn build_section_d_spec(mode: AggregateOutputMode) -> FusedDistinctSpec {
    FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![
            DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            },
            DistinctColSpec {
                col_idx: 2,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            },
        ],
        riders: vec![
            RiderColSpec {
                col_idx: Some(3),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(3),
                kind: RiderKind::Count {
                    input_type: DataType::Int64,
                },
            },
        ],
        output_mode: mode,
    }
}

#[tokio::test]
async fn section_d_hash_reuse_grouped_distinct_invariants_and_partial_final_parity() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let single_spec = build_section_d_spec(AggregateOutputMode::Single);
    let partial_spec = build_section_d_spec(AggregateOutputMode::Partial);
    let final_spec = build_section_d_spec(AggregateOutputMode::Final);

    let mut expected = HashMap::new();
    let worker_batches = build_section_d_worker_batches(&mut expected);
    let (flat_a, flat_b) = build_section_d_cross_dicts(&mut expected);
    let dict_codes_a = [0u32, 1, 2, 3, 2, 3, 0, 1];
    let dict_codes_b = [3u32, 2, 1, 0, 1, 0, 3, 2];

    let mut single_workers: Vec<_> = (0..3u32)
        .map(|id| {
            FusedDistinctAggregator::new_for_worker(
                single_spec.clone(),
                Arc::clone(&pool),
                None,
                id,
            )
        })
        .collect();
    for (w, batches) in worker_batches.iter().enumerate() {
        for b in batches {
            single_workers[w].ingest_batch(b).expect("single ingest");
        }
    }
    ingest_section_d_dict_tile(&mut single_workers[0], &flat_a, &dict_codes_a);
    ingest_section_d_dict_tile(&mut single_workers[2], &flat_b, &dict_codes_b);
    let (single_out, single_res) = super::merge_workers_parallel(
        single_spec,
        single_workers,
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("single merge");

    let mut final_agg = FusedDistinctAggregator::new(final_spec, Arc::clone(&pool), None);
    for (w, batches) in worker_batches.iter().enumerate() {
        let mut p_agg = FusedDistinctAggregator::new_for_worker(
            partial_spec.clone(),
            Arc::clone(&pool),
            None,
            u32::try_from(w).expect("fits"),
        );
        for b in batches {
            p_agg.ingest_batch(b).expect("partial ingest");
        }
        if w == 0 {
            ingest_section_d_dict_tile(&mut p_agg, &flat_a, &dict_codes_a);
        } else if w == 2 {
            ingest_section_d_dict_tile(&mut p_agg, &flat_b, &dict_codes_b);
        }
        final_agg
            .merge_partial(p_agg.finish_partial().expect("finish partial"))
            .expect("merge partial");
    }
    let final_out = final_agg.finish_final().expect("finish final");

    let single_map = extract_section_d_rows(&single_out);
    assert_eq!(single_map.len(), expected.len());
    assert_eq!(single_map, extract_section_d_rows(&final_out));
    for (k, exp) in &expected {
        assert_eq!(
            single_map[k],
            (
                i64::try_from(exp.d0.len()).expect("fits"),
                i64::try_from(exp.d1.len()).expect("fits"),
                exp.has_sum.then_some(exp.sum),
                exp.count_star,
                exp.count_val,
            )
        );
    }
    let all_null = &single_map[&Some("all_null_grp".to_owned())];
    assert_eq!((all_null.0, all_null.1), (0, 0));
    assert!(all_null.3 > 0);
    drop((single_out, single_res, final_out));
    assert_eq!(pool.reserved(), 0);
}

/// Section D forced 64-bit `pair_hash` collision test: proves that distinct
/// `(key, val)` pairs carrying the EXACT SAME 64-bit `pair_hash` are NEVER
/// falsely merged, while exact duplicates ARE deduplicated, across both
/// direct dedup (`<= DISTINCT_DIRECT_THRESHOLD`) and 64-sub-bucket dedup
/// (`> DISTINCT_DIRECT_THRESHOLD`), in both `dedup_counts` and
/// `dedup_values`, with `pool.reserved() == 0`.
#[test]
fn section_d_carried_pair_hash_forced_collisions_exact_dedup() {
    use std::collections::{HashMap, HashSet};

    use super::super::merge::{BYTE_HASHER_SEED, ByteArena, Int64GroupKey};
    use super::{DedupContext, DistinctPair, DistinctPartitionChunks};

    const COLLIDING_HASH: u64 = 0xDEAD_BEEF_CAFE_BABE;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 2,
        cancel: None,
        partition_plan: PartitionPlan::default_plan(),
        owner_share: test_owner_share(&pool, 1),
        phase_grant: None,
        workers_probe: None,
    };

    // 1. Direct path (<= DISTINCT_DIRECT_THRESHOLD): 200 distinct pairs,
    //    each repeated 3x, ALL sharing COLLIDING_HASH.
    let mut direct_pairs = Vec::with_capacity(600);
    for _dup in 0..3 {
        for g in 0..10_i64 {
            for v in 0..20_i64 {
                direct_pairs.push(DistinctPair::new(Int64GroupKey(Some(g)), v, COLLIDING_HASH));
            }
        }
    }
    let mut direct_counts: HashMap<i64, u64> = HashMap::new();
    DistinctPartitionChunks::I64(vec![direct_pairs.clone()])
        .dedup_counts(&ctx, |k, c| {
            *direct_counts.entry(k.0.expect("some")).or_default() += c;
            Ok(())
        })
        .expect("direct colliding dedup_counts");
    assert_eq!(direct_counts.len(), 10);
    assert!(direct_counts.values().all(|&c| c == 20));

    let mut direct_vals: HashMap<i64, HashSet<i64>> = HashMap::new();
    DistinctPartitionChunks::I64(vec![direct_pairs])
        .dedup_values(&ctx, |k, sc| {
            let super::DistinctScalar::I64(v) = sc else {
                panic!("expected i64");
            };
            assert!(
                direct_vals.entry(k.0.expect("some")).or_default().insert(v),
                "duplicate emitted on direct colliding dedup_values"
            );
            Ok(())
        })
        .expect("direct colliding dedup_values");
    assert_eq!(direct_vals.len(), 10);
    assert!(direct_vals.values().all(|s| s.len() == 20));

    // 2. Bounded owner-region path (> DISTINCT_DIRECT_THRESHOLD): every pair
    //    carries COLLIDING_HASH so all land in the SAME leaf and hammer
    //    DistinctDedupScratch probe + FlatTagTable::grow rehash within the
    //    2 MiB bounded owner-region pair cap.
    let n_unique = 8_000usize;
    let mut sub_pairs = Vec::with_capacity(n_unique * 5);
    for _dup in 0..5 {
        for i in 0..n_unique {
            let g = i64::try_from(i % 8).expect("fits");
            let v = i64::try_from(i / 8).expect("fits");
            sub_pairs.push(DistinctPair::new(Int64GroupKey(Some(g)), v, COLLIDING_HASH));
        }
    }
    let mut sub_counts: HashMap<i64, u64> = HashMap::new();
    DistinctPartitionChunks::I64(vec![sub_pairs.clone()])
        .dedup_counts(&ctx, |k, c| {
            *sub_counts.entry(k.0.expect("some")).or_default() += c;
            Ok(())
        })
        .expect("sub-bucket colliding dedup_counts");
    let total_sub_counts: u64 = sub_counts.values().sum();
    assert_eq!(total_sub_counts, u64::try_from(n_unique).expect("fits"));

    let mut sub_vals_total = 0usize;
    DistinctPartitionChunks::I64(vec![sub_pairs])
        .dedup_values(&ctx, |_k, _sc| {
            sub_vals_total += 1;
            Ok(())
        })
        .expect("sub-bucket colliding dedup_values");
    assert_eq!(sub_vals_total, n_unique);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies sub-bucket bounded owner-region folding under 64 KiB and 1 KiB
/// serial-fallback budgets on `32,768 + 256` pairs.
fn assert_section_d_sub_bucket_budget_fallback(
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    plan: PartitionPlan,
    count_min: usize,
) {
    use super::super::merge::Int64GroupKey;
    use super::{DedupContext, DistinctPair, DistinctPartitionChunks};

    let n_sub = 32_768 + 256;
    let sub_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..n_sub)
        .map(|i| {
            DistinctPair::from_key_val(
                Int64GroupKey(Some(i64::from(i % 32))),
                i64::from(i),
                arena,
                hasher,
            )
        })
        .collect();
    let sb_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    let sb_ctx = DedupContext {
        arena,
        hasher,
        memory_pool: &sb_pool,
        ingest_res: None,
        max_dedup_threads: 2,
        cancel: None,
        partition_plan: plan,
        owner_share: test_owner_share(&sb_pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut sb_total = 0u64;
    DistinctPartitionChunks::I64(vec![sub_pairs.clone()])
        .dedup_counts(&sb_ctx, |_, c| {
            sb_total += c;
            Ok(())
        })
        .expect("bounded owner-region fold must succeed under 64 KiB pool");
    assert_eq!(sb_total, u64::try_from(n_sub).expect("fits"));
    assert_eq!(sb_pool.reserved(), 0);

    let sub_tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let workers = AtomicUsize::new(0);
    let sub_tiny_ctx = DedupContext {
        memory_pool: &sub_tiny_pool,
        owner_share: test_owner_share(&sub_tiny_pool, 1),
        workers_probe: Some(&workers),
        ..sb_ctx
    };
    assert!(sub_tiny_ctx.owner_share.bytes() / 2 < count_min);
    assert!(sub_tiny_ctx.owner_share.bytes() >= count_min);
    let mut counts = [0u64; 32];
    DistinctPartitionChunks::I64(vec![sub_pairs])
        .dedup_counts(&sub_tiny_ctx, |key, delta| {
            let group = usize::try_from(key.0.expect("non-null group")).expect("group");
            counts[group] += delta;
            Ok(())
        })
        .expect("one serial leaf fits at 1 KiB");
    assert_eq!(counts, [1_032; 32]);
    assert_eq!(workers.load(Ordering::SeqCst), 0);
    assert_eq!(sub_tiny_pool.reserved(), 0);
}

/// Refined counts fit a small owner share. Each mode refuses below its own minimum.
#[test]
fn section_d_carried_pair_hash_tight_budget_refusal_settles_zero() {
    use super::super::merge::{BYTE_HASHER_SEED, ByteArena, Int64GroupKey};
    use super::{DedupContext, DistinctPair, DistinctPartitionChunks};

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::default_plan();
    let direct_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..2_000_i64)
        .map(|i| DistinctPair::from_key_val(Int64GroupKey(Some(i % 16)), i, &arena, &hasher))
        .collect();
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
    let tiny_ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &tiny_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: plan,
        owner_share: test_owner_share(&tiny_pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let first_pair = direct_pairs[0];
    let mut counts = [0u64; 16];
    DistinctPartitionChunks::I64(vec![direct_pairs])
        .dedup_counts(&tiny_ctx, |key, count| {
            counts[usize::try_from(key.0.expect("non-null")).expect("group")] += count;
            Ok(())
        })
        .expect("bounded count refinement at 1 KiB");
    assert_eq!(counts, [125; 16]);
    assert_eq!(tiny_pool.reserved(), 0);

    let pair = size_of::<DistinctPair<Int64GroupKey, i64>>();
    let key = size_of::<Int64GroupKey>();
    let count_min = super::owner_region_retained_bytes_for_sizes(1, pair, key, 0);
    let partial_min = super::owner_region_partial_retained_bytes_for_sizes(1, pair, key, 0);
    for (partial, minimum) in [(false, count_min), (true, partial_min)] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(minimum - 1));
        let ctx = DedupContext {
            memory_pool: &pool,
            owner_share: test_owner_share(&pool, 1),
            ..tiny_ctx
        };
        assert!(ctx.owner_share.bytes() < minimum.min(count_min));
        let chunks = DistinctPartitionChunks::I64(vec![vec![first_pair]]);
        let result = if partial {
            chunks.dedup_values(&ctx, |_, _| panic!("partial emitted below minimum"))
        } else {
            chunks.dedup_counts(&ctx, |_, _| panic!("count emitted below minimum"))
        };
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(pool.reserved(), 0);
    }

    assert_section_d_sub_bucket_budget_fallback(&arena, &hasher, plan, count_min);
}

/// Regression: `UInt64`-grouped `COUNT(DISTINCT)` counts both the `N`
/// non-null `UInt64` group-key hashes and the `N` distinct-value hashes
/// (`2 * N` total).
#[test]
fn uint64_grouped_distinct_counts_group_key_and_value_hashes() {
    let n = 128usize;
    let group_arr: arrow::array::ArrayRef = Arc::new(arrow::array::UInt64Array::from_iter_values(
        (0..n).map(|i| u64::try_from(i % 16).expect("fits u64")),
    ));
    let val_arr: arrow::array::ArrayRef = Arc::new(Int64Array::from_iter_values(
        (0..n).map(|i| i64::try_from(i % 64).expect("fits i64")),
    ));
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::UInt64, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(schema, vec![group_arr, val_arr]).expect("batch");
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::UInt64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch)
        .expect("ingest UInt64 grouped batch");
    assert_eq!(
        agg.hashes_computed(),
        2 * n,
        "UInt64 grouped distinct must count N group-key hashes + N distinct-value hashes"
    );
    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 16);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`FusedDistinctAggregator::ingest_global_full_varbinview`] with
/// precomputed `entry_hashes`:
/// 1. Warm reuse (`precomputed_hashes == 0`) computes zero inline hashes
///    while preserving exact `NULL` exclusion;
/// 2. Duplicate entries across slices hit `dedup_front` BEFORE copying bytes
///    into `self.arena` (zero arena growth on repeated slices);
/// 3. Forced hash collisions (distinct strings assigned the exact same
///    precomputed `u64` hash) verify exact byte equality so both survive
///    into the final `COUNT(DISTINCT)`.
#[test]
fn ingest_global_full_varbinview_precomputed_hashes_nulls_dedup_and_collisions() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);

    // Slice 1: mix of inlined (<12B), out-of-line (>12B), and NULL entries.
    let slice_vals = VarBinViewArray::from_iter_nullable_str([
        Some("alpha"),
        None,
        Some("longer-search-phrase-number-one"),
        Some("beta"),
        None,
        Some("longer-search-phrase-number-two"),
    ]);
    let validity = Mask::from_iter([true, false, true, true, false, true]);
    let hasher = LocalByteHasher::with_seed(crate::oracle::fused::keys::strings::BYTE_HASHER_SEED);
    let precomputed: Vec<u64> = (0..slice_vals.len())
        .map(|i| hasher.hash_bytes(slice_vals.bytes_at(i).as_slice()))
        .collect();

    // Warm ingestion: precomputed hashes reused -> 0 hashes computed.
    agg.ingest_global_full_varbinview(0, &slice_vals, &validity, Some(&precomputed), 0, 1_000)
        .expect("first slice ingest");
    assert_eq!(agg.hashes_computed(), 0);
    let arena_after_first = agg.arena.allocated_bytes();

    // Second identical slice: every non-null entry hits dedup_front BEFORE
    // copying into self.arena -> arena bytes must not grow at all!
    agg.ingest_global_full_varbinview(0, &slice_vals, &validity, Some(&precomputed), 0, 1_000)
        .expect("second identical slice ingest");
    assert_eq!(agg.hashes_computed(), 0);
    assert_eq!(
        agg.arena.allocated_bytes(),
        arena_after_first,
        "cross-slice duplicates hitting dedup_front must not copy bytes into arena"
    );
    assert!(
        agg.total_dedup_front_hits() >= 3,
        "expected dedup_front hits on repeated slice, got {}",
        agg.total_dedup_front_hits()
    );

    let out = agg.finish_final().expect("finish");
    assert_eq!(
        out.column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        4,
        "4 distinct non-null strings must be counted, excluding NULLs"
    );
    drop(out);
    assert_eq!(pool.reserved(), 0);

    // Forced hash collision: 3 distinct strings all assigned the exact same u64 hash!
    let mut coll_agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    let colliding = VarBinViewArray::from_iter_str([
        "collision-alpha-payload-1",
        "collision-beta-payload-2",
        "collision-alpha-payload-1",
        "collision-gamma-payload-3",
    ]);
    let forced_same_hash = [0xDEAD_BEEF_CAFE_BABEu64; 4];
    coll_agg
        .ingest_global_full_varbinview(
            0,
            &colliding,
            &Mask::AllTrue(4),
            Some(&forced_same_hash),
            0,
            400,
        )
        .expect("colliding slice ingest");
    let coll_out = coll_agg.finish_final().expect("finish collision");
    assert_eq!(
        coll_out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        3,
        "forced hash collisions must verify byte equality and preserve all 3 distinct strings"
    );
    drop(coll_out);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies retain-until-eviction in [`LocalDedupFront`]: pairs fitting in the
/// 2-way LRU front stay resident during ingest (`total_flushed_scatter_pairs() == 0`)
/// and drain cleanly before merge with exact grouped `COUNT(DISTINCT)` + rider parity.
#[test]
fn retain_until_eviction_cuts_scatter_emissions_with_rider_parity() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::ArrayRef;
    use arrow::datatypes::Int32Type;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let int_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    let (mut gs, mut vs, mut rs) = (Vec::new(), Vec::new(), Vec::new());
    let mut ref_d: HashMap<i32, HashSet<i64>> = HashMap::new();
    let mut ref_c: HashMap<i32, i64> = HashMap::new();
    let mut ref_s: HashMap<i32, i64> = HashMap::new();
    for _ in 0..15 {
        for p in 0..400_i64 {
            let g = i32::try_from(p % 25).expect("fits i32");
            let r_val = (p % 7) + 1;
            gs.push(g);
            vs.push(p);
            rs.push(r_val);
            ref_d.entry(g).or_default().insert(p);
            *ref_c.entry(g).or_default() += 1;
            *ref_s.entry(g).or_default() += r_val;
        }
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("u", DataType::Int64, false),
        Field::new("r", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(arrow::array::PrimitiveArray::<Int32Type>::from(gs)) as ArrayRef,
            Arc::new(Int64Array::from(vs)) as ArrayRef,
            Arc::new(Int64Array::from(rs)) as ArrayRef,
        ],
    )
    .expect("batch");
    let mut agg = FusedDistinctAggregator::new(int_spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest int32+riders");
    assert_eq!(
        agg.total_flushed_scatter_pairs(),
        0,
        "pairs fitting in 2-way LRU front must stay resident without flushing scatter blocks"
    );
    assert_eq!(agg.total_scattered_pairs(), 400);
    let out = agg.finish_final().expect("finish int32+riders");
    assert_eq!(out.num_rows(), 25);
    let out_g = out
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::PrimitiveArray<Int32Type>>()
        .expect("i32");
    let out_d = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let out_c = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count");
    let out_s = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    for row in 0..out.num_rows() {
        let g = out_g.value(row);
        assert_eq!(
            usize::try_from(out_d.value(row)).expect("non-neg"),
            ref_d[&g].len()
        );
        assert_eq!(out_c.value(row), ref_c[&g]);
        assert_eq!(out_s.value(row), ref_s[&g]);
    }
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`DictLocalDedupFront`] retains pairs until 2-way LRU eviction and
/// enforces exact dictionary byte equality under forced hash collisions.
#[test]
fn dict_dedup_front_retains_until_eviction_and_preserves_hash_collisions() {
    use std::collections::HashMap;

    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let dict_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let cached_dict = Arc::new(crate::storage::CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["aaa", "bbb", "ccc"]),
    ));
    let dict_validity = Mask::AllTrue(3);
    let colliding_hashes = [0x1234_5678_9ABC_DEF0_u64; 3];
    let codes = [0_u32, 1, 2, 0, 1, 2, 0, 2];
    let vals = [77_i64, 77, 77, 77, 77, 77, 88, 77];
    let mut dict_agg = FusedDistinctAggregator::new(dict_spec, Arc::clone(&pool), None);
    dict_agg
        .ingest_tile(
            codes.len(),
            &[
                Some(TileColumn::DictVarBinViewU32 {
                    dict: &cached_dict,
                    validity: &dict_validity,
                    entry_hashes: Some(&colliding_hashes),
                    codes: PrimitiveTile {
                        values: &codes,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &vals,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("ingest colliding dict tile");
    assert!(
        dict_agg.total_dedup_front_evictions() > 0,
        "3 colliding keys sharing one 2-way bucket must trigger eviction"
    );
    let dict_out = dict_agg.finish_final().expect("finish colliding dict");
    assert_eq!(dict_out.num_rows(), 3);
    let mut got_dict: HashMap<String, i64> = HashMap::new();
    let k_col = dict_out
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("utf8");
    let d_col = dict_out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64");
    for r in 0..dict_out.num_rows() {
        got_dict.insert(k_col.value(r).to_owned(), d_col.value(r));
    }
    assert_eq!(got_dict.get("aaa"), Some(&2));
    assert_eq!(got_dict.get("bbb"), Some(&1));
    assert_eq!(got_dict.get("ccc"), Some(&1));
    drop(dict_out);
    assert_eq!(pool.reserved(), 0);
}
