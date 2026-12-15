use std::sync::Arc;

use arrow::array::{Array as _, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::VarBinViewArray;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

use super::{DictGroupAccumulator, DictGroupAggKind, DictTopKSpec, DictValuesSlice};
use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
use crate::oracle::fused::spec::AggregateOutputMode;

mod expressions;

/// Builds the anchored URL host extraction `regexp_replace` physical
/// expression targeting column `0` named `col_name`.
fn make_host_regex_expr(
    col_name: &str,
    out_type: DataType,
) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    use datafusion::functions::regex::regexp_replace;
    use datafusion::physical_expr::ScalarFunctionExpr;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::scalar::ScalarValue;

    Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new(col_name, 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("k", out_type, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ))
}

/// Builds a [`DictValuesSlice::VarBinView`] from an iterator of nullable
/// strings using `vx_ctx`.
fn make_vbv_slice<'a>(
    entries: impl IntoIterator<Item = Option<&'a str>>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) -> DictValuesSlice {
    let vbv = VarBinViewArray::from_iter_nullable_str(entries);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), vx_ctx))
        .expect("mask");
    DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    }
}

/// Builds a [`SliceCodeCounter`] populated with `tile_codes` (all valid) for a
/// dictionary of length `dict_len`.
fn make_all_valid_counter(dict_len: usize, tile_codes: &[u32]) -> SliceCodeCounter {
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(dict_len);
    counter
        .consume_tile(PrimitiveTile {
            values: tile_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");
    counter
}

/// Extracts `(key -> count)` from a 2-column `(Utf8, Int64)` batch.
fn extract_key_count_map(
    batch: &arrow::record_batch::RecordBatch,
) -> std::collections::BTreeMap<Option<String>, i64> {
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("counts");
    let mut map = std::collections::BTreeMap::new();
    for row in 0..batch.num_rows() {
        let k = (!keys.is_null(row)).then(|| keys.value(row).to_owned());
        map.insert(k, counts.value(row));
    }
    map
}

/// Extracts `(key -> (avg_bits, count, min_str))` from a 4-column
/// `(Utf8, Float64, Int64, Utf8)` batch, optionally filtering `count > min_count`.
fn extract_host_avg_count_min_map(
    batch: &arrow::record_batch::RecordBatch,
    having_floor: Option<i64>,
) -> std::collections::HashMap<Option<String>, (Option<u64>, i64, Option<String>)> {
    use arrow::array::Float64Array;

    let ks = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("k");
    let ls = batch
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("l");
    let cs = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("c");
    let mns = batch
        .column(3)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("mn");
    let mut map = std::collections::HashMap::new();
    for i in 0..batch.num_rows() {
        let c = cs.value(i);
        if having_floor.is_some_and(|floor| c <= floor) {
            continue;
        }
        map.insert(
            (!ks.is_null(i)).then(|| ks.value(i).to_owned()),
            (
                (!ls.is_null(i)).then(|| ls.value(i).to_bits()),
                c,
                (!mns.is_null(i)).then(|| mns.value(i).to_owned()),
            ),
        );
    }
    map
}

/// Builds deterministic shuffled dictionaries of URLs plus edge cases (`""`,
/// `"not-a-url"`, `NULL`) and returns `(slices_and_counters, flat_rows)`.
fn build_shuffled_url_dicts(
    dicts: usize,
    urls_per_dict: usize,
    hosts: usize,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) -> (
    Vec<(DictValuesSlice, SliceCodeCounter)>,
    Vec<Option<String>>,
) {
    let mut flat_rows: Vec<Option<String>> = Vec::new();
    let mut slices: Vec<(DictValuesSlice, SliceCodeCounter)> = Vec::new();
    for d in 0..dicts {
        let mut entries: Vec<Option<String>> = Vec::new();
        for i in 0..urls_per_dict {
            let h = (i * 7 + d) % hosts;
            let host = if h == 0 {
                format!("caf\u{00e9}{d}.example")
            } else {
                format!("host{h}.example.com")
            };
            let scheme = if i % 2 == 0 { "http" } else { "https" };
            let www = if i % 5 == 0 { "www." } else { "" };
            entries.push(Some(format!("{scheme}://{www}{host}/p/{i}/\u{00fc}?q={d}")));
        }
        entries.push(Some(String::new()));
        entries.push(Some("not-a-url".to_owned()));
        entries.push(None);
        let n = entries.len();
        let mut state = 0x9E37_79B9_u64 + d as u64;
        for i in (1..n).rev() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let j = usize::try_from(state >> 33).expect("fits") % (i + 1);
            entries.swap(i, j);
        }
        let dict_slice = make_vbv_slice(entries.iter().map(|e| e.as_deref()), vx_ctx);
        let mut tile_codes: Vec<u32> = Vec::new();
        for (code, entry) in entries.iter().enumerate() {
            let freq = 1 + code % 3;
            for _ in 0..freq {
                tile_codes.push(u32::try_from(code).expect("code fits"));
                flat_rows.push(entry.clone());
            }
        }
        let counter = make_all_valid_counter(entries.len(), &tile_codes);
        assert!(counter.is_dense());
        slices.push((dict_slice, counter));
    }
    (slices, flat_rows)
}

/// Verifies that a 64-byte tight pool rejects derived-key admission cleanly
/// with `ResourcesExhausted` and settles both the tight pool and cache pool to
/// zero reserved bytes.
///
/// # Panics
/// Panics if admission unexpectedly succeeds or reservations fail to settle.
fn assert_tight_pool_derived_admission_rejected(
    aggs: &[DictGroupAggKind],
    dict_slice: DictValuesSlice,
    counter: &SliceCodeCounter,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    cache_pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::DerivedDictKeyCache;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut tight_acc = DictGroupAccumulator::new(aggs);
    tight_acc.set_derived_key_cache(Some(Arc::new(DerivedDictKeyCache::new(Arc::clone(
        cache_pool,
    )))));
    let mut tight_res = FusedReservation::new("canon_tight", &tight_pool);
    let err = tight_acc
        .consume_live_codes_with_reservation(
            dict_slice,
            counter,
            flush_ctx,
            Some((&mut tight_res, 0)),
        )
        .expect_err("tight pool must reject derived-key admission");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    tight_acc.clear_derived_key_cache();
    drop((tight_acc, tight_res));
    assert_eq!(tight_pool.reserved(), 0);
    assert_eq!(cache_pool.reserved(), 0);
}

/// - `pool.reserved() == 0` after success and after a tight-pool rejection.
#[test]
fn derived_dict_cache_canonical_id_and_cached_orig_lengths_skip_source_refetch() {
    use super::{DerivedDictKeyCache, LengthMetric};
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::{ArrayRef, StringViewArray};
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    const DICTS: usize = 3;
    const URLS_PER_DICT: usize = 1_500;
    const HOSTS: usize = 40;
    const HAVING_FLOOR: i64 = 40;

    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
    let regex_expr = make_host_regex_expr("referer", DataType::Utf8View);
    let aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::CountStar,
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
    ];

    let (slices, flat_rows) = build_shuffled_url_dicts(DICTS, URLS_PER_DICT, HOSTS, &mut vx_ctx);
    let shared_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
    let mut acc = DictGroupAccumulator::new(&aggs);
    acc.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
    let mut acc_res = FusedReservation::new("canon_acc", &pool);
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&regex_expr),
        work_diag: None,
        cancel: None,
    };
    for (dict_slice, counter) in &slices {
        acc.consume_live_codes_with_reservation(
            dict_slice.clone(),
            counter,
            &flush_ctx,
            Some((&mut acc_res, 0)),
        )
        .expect("flush");
    }
    assert_eq!(acc.native_derived_flushes(), DICTS);
    assert_eq!(shared_cache.hit_miss_counts(), (0, 0));
    let total_urls = DICTS * URLS_PER_DICT;
    let interns = acc.derived_key_interns();
    assert!(
        interns <= DICTS * (HOSTS + 2) * super::NATIVE_DERIVED_RUN_BATCH
            && interns * 4 < total_urls,
        "interns {interns} must be bounded by unique hosts, not {total_urls} URLs"
    );

    let arrow_arr: ArrayRef = Arc::new(StringViewArray::from(flat_rows));
    let mut expected_acc = DictGroupAccumulator::new(&aggs);
    expected_acc
        .consume_fallback_arrow(&arrow_arr, None, &source_field, Some(&regex_expr), None)
        .expect("fallback");
    assert_eq!(acc.len(), expected_acc.len());

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("l", DataType::Float64, true),
        Field::new("c", DataType::Int64, false),
        Field::new("mn", DataType::Utf8, true),
    ]));
    let got_batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    let want_batch = expected_acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    let got = extract_host_avg_count_min_map(&got_batch, Some(HAVING_FLOOR));
    let want = extract_host_avg_count_min_map(&want_batch, Some(HAVING_FLOOR));
    assert!(!want.is_empty() && got == want);

    acc.clear_derived_key_cache();
    drop((shared_cache, acc, acc_res));
    assert_eq!(pool.reserved(), 0);

    let (dict_slice, counter) = &slices[0];
    assert_tight_pool_derived_admission_rejected(
        &aggs,
        dict_slice.clone(),
        counter,
        &flush_ctx,
        &pool,
    );
}

/// Generates synthetic URL strings mapping `dict_len` codes across `hosts`.
fn generate_synthetic_urls(dict_len: usize, hosts: usize, tag: usize) -> Vec<String> {
    (0..dict_len)
        .map(|i| format!("http://host{}.example.com/p/{i}/{tag}", i % hosts))
        .collect()
}

/// Builds a counter repeating each code in `codes` `freq` times.
fn make_repeated_code_counter(dict_len: usize, codes: &[u32], freq: usize) -> SliceCodeCounter {
    let mut tile_codes = Vec::with_capacity(codes.len() * freq);
    for &code in codes {
        tile_codes.extend(std::iter::repeat_n(code, freq));
    }
    make_all_valid_counter(dict_len, &tile_codes)
}

/// Verifies byte-only and multi-dictionary derived countwalk bounds over `D`
/// entries mapping to `L` hosts.
fn assert_byte_only_and_multi_dict_bounds(
    slice: &DictValuesSlice,
    counter: &SliceCodeCounter,
    shared_cache: &Arc<super::DerivedDictKeyCache>,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use super::LengthMetric;
    use crate::oracle::fused::memory::FusedReservation;

    const D: usize = 65_536;
    const L: usize = 256;
    const N: usize = D * 4;

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("l", DataType::Float64, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let byte_aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
        DictGroupAggKind::CountStar,
    ];
    let counts_of = |batch: &arrow::record_batch::RecordBatch| -> (usize, i64) {
        let cs = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        (batch.num_rows(), cs.iter().flatten().sum())
    };

    let mut byte_acc = DictGroupAccumulator::new(&byte_aggs);
    byte_acc.set_derived_key_cache(Some(Arc::clone(shared_cache)));
    let mut byte_res = FusedReservation::new("byte_only", pool);
    byte_acc
        .consume_live_codes_with_reservation(
            slice.clone(),
            counter,
            flush_ctx,
            Some((&mut byte_res, 0)),
        )
        .expect("byte-only flush");
    assert_eq!(
        byte_acc.char_len_evals, 0,
        "byte-only demand must not scan UTF-8 character lengths"
    );
    assert_eq!(
        shared_cache.hit_miss_counts(),
        (0, 0),
        "direct single-pass fold must not allocate a dict-wide derived cache"
    );
    let batch = byte_acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    assert_eq!(counts_of(&batch), (L, i64::try_from(N).expect("N fits")));

    let mut multi_acc = DictGroupAccumulator::new(&byte_aggs);
    multi_acc.set_derived_key_cache(Some(Arc::clone(shared_cache)));
    let mut multi_res = FusedReservation::new("multi", pool);
    for tag in 1..=3 {
        let urls = generate_synthetic_urls(D, L, tag);
        let s = make_vbv_slice(urls.iter().map(|u| Some(u.as_str())), vx_ctx);
        multi_acc
            .consume_live_codes_with_reservation(s, counter, flush_ctx, Some((&mut multi_res, 0)))
            .expect("multi-dict flush");
    }
    assert_eq!(multi_acc.char_len_evals, 0);
    let batch = multi_acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    assert_eq!(
        counts_of(&batch),
        (L, i64::try_from(3 * N).expect("3N fits"))
    );
    byte_acc.clear_derived_key_cache();
    multi_acc.clear_derived_key_cache();
}

/// Verifies sparse character-length demand evaluates at most one UTF-8 scan
/// per live code (`<= L`) and emits positive average lengths.
///
/// # Panics
/// Panics if flush, cache presence, scan bound, or emitted averages fail.
fn assert_sparse_char_len_demand_bounded(
    shared_cache: &Arc<super::DerivedDictKeyCache>,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    out_schema: &Arc<Schema>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use super::LengthMetric;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::Float64Array;

    const L: usize = 256;
    const FREQ: usize = 4;
    const SPARSE_D: usize = 4_096;
    const SPARSE_STRIDE: usize = 16;

    let char_aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::CountStar,
    ];
    let live: Vec<u32> = (0..L)
        .map(|i| u32::try_from(i * SPARSE_STRIDE).expect("code fits"))
        .collect();
    let sparse_urls = generate_synthetic_urls(SPARSE_D, 64, 9);
    let sparse_slice = make_vbv_slice(sparse_urls.iter().map(|u| Some(u.as_str())), vx_ctx);
    let sparse_counter = make_repeated_code_counter(SPARSE_D, &live, FREQ);
    let mut char_acc = DictGroupAccumulator::new(&char_aggs);
    char_acc.set_derived_key_cache(Some(Arc::clone(shared_cache)));
    let mut char_res = FusedReservation::new("char", pool);
    char_acc
        .consume_live_codes_with_reservation(
            sparse_slice.clone(),
            &sparse_counter,
            flush_ctx,
            Some((&mut char_res, 0)),
        )
        .expect("char-length flush");
    assert_eq!(
        shared_cache.hit_miss_counts(),
        (0, 0),
        "direct single-pass sparse fold must not allocate a dict-wide derived cache"
    );
    assert!(char_acc.char_len_evals > 0 && char_acc.char_len_evals <= L);
    let sparse_interns = char_acc.derived_key_interns();
    assert!(
        sparse_interns > 0 && sparse_interns <= L,
        "sparse derived interns {sparse_interns} must scale with live codes ({L}), not dict len ({SPARSE_D})"
    );
    let batch = char_acc
        .emit_batch(
            out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    let ls = batch
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("l");
    assert!(ls.iter().flatten().all(|v| v > 0.0));
    char_acc.clear_derived_key_cache();
}

/// Work-budget proof for compact demand-driven derived descriptors at
/// realistic dictionary cardinality (`D = 65_536` entries mapping to
/// `L = 256` hosts over `N = 262_144` rows, plus a multi-dictionary scale
/// check). Asserts the descriptor is at most 16 bytes, byte-only queries
/// evaluate zero character lengths, character-length queries evaluate at
/// most one scan per live code (bounded by `L`), descriptor and canonical
/// scratch storage stay within budget and are reused across flushes, and
/// `pool.reserved() == 0` on success and on tight-pool OOM.
#[test]
fn derived_countwalk_96m_rows_requested_lengths_and_canonical_bounds() {
    use super::{DerivedDictKeyCache, LengthMetric};
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    const D: usize = 65_536;
    const L: usize = 256;
    const FREQ: usize = 4;

    assert_eq!(size_of::<[u64; 2]>(), 16);

    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
    let regex_expr = make_host_regex_expr("referer", DataType::Utf8View);
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&regex_expr),
        work_diag: None,
        cancel: None,
    };
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("l", DataType::Float64, true),
        Field::new("c", DataType::Int64, false),
    ]));

    let all_codes: Vec<u32> = (0..u32::try_from(D).expect("D fits")).collect();
    let urls = generate_synthetic_urls(D, L, 0);
    let slice = make_vbv_slice(urls.iter().map(|u| Some(u.as_str())), &mut vx_ctx);
    let counter = make_repeated_code_counter(D, &all_codes, FREQ);
    let shared_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
    assert_byte_only_and_multi_dict_bounds(
        &slice,
        &counter,
        &shared_cache,
        &flush_ctx,
        &pool,
        &mut vx_ctx,
    );
    assert_sparse_char_len_demand_bounded(
        &shared_cache,
        &flush_ctx,
        &out_schema,
        &pool,
        &mut vx_ctx,
    );
    drop(shared_cache);
    assert_eq!(pool.reserved(), 0);

    let byte_aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
        DictGroupAggKind::CountStar,
    ];
    assert_tight_pool_derived_admission_rejected(&byte_aggs, slice, &counter, &flush_ctx, &pool);
}

/// Verifies tight-pool rejection and cooperative cancellation both settle
/// reservations to zero for native prefix-delim countwalk.
fn assert_prefix_delim_oom_and_cancel(
    dict_slice: DictValuesSlice,
    counter: &SliceCodeCounter,
    aggs: &[DictGroupAggKind],
    source_field: &arrow::datatypes::FieldRef,
    regex_expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::DerivedDictKeyCache;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use tokio_util::sync::CancellationToken;

    let flush_ctx = DictFlushCtx {
        source_field,
        key_expr: Some(regex_expr),
        work_diag: None,
        cancel: None,
    };
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut tiny_acc = DictGroupAccumulator::new(aggs);
    tiny_acc.set_derived_key_cache(Some(Arc::new(DerivedDictKeyCache::new(Arc::clone(
        &tiny_pool,
    )))));
    let mut tiny_res = FusedReservation::new("tiny_q28", &tiny_pool);
    let err = tiny_acc
        .consume_live_codes_with_reservation(
            dict_slice.clone(),
            counter,
            &flush_ctx,
            Some((&mut tiny_res, 0)),
        )
        .expect_err("64-byte pool must reject native derived group allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop((tiny_acc, tiny_res));
    assert_eq!(tiny_pool.reserved(), 0);

    let cancel_tok = CancellationToken::new();
    cancel_tok.cancel();
    let cancel_ctx = DictFlushCtx {
        source_field,
        key_expr: Some(regex_expr),
        work_diag: None,
        cancel: Some(&cancel_tok),
    };
    let mut cancel_acc = DictGroupAccumulator::new(aggs);
    let mut cancel_res = FusedReservation::new("cancel_q28", pool);
    let cancel_err = cancel_acc
        .consume_live_codes_with_reservation(
            dict_slice,
            counter,
            &cancel_ctx,
            Some((&mut cancel_res, 0)),
        )
        .expect_err("cancelled token must abort native derived countwalk");
    assert!(matches!(cancel_err, DataFusionError::Execution(_)));
    drop((cancel_acc, cancel_res));
    assert_eq!(pool.reserved(), 0);
}

/// Runs two workers over `dict_slice`, verifying direct single-pass native
/// execution without dict-wide cache build allocations (`(0, 0)`), bit-identical
/// parity against DataFusion fallback evaluation, and zero memory reservation
/// settlement.
///
/// # Panics
/// Panics if flush, cache hit/miss, parity, or settlement assertions fail.
fn assert_native_prefix_delim_two_worker_parity(
    dict_slice: &DictValuesSlice,
    counter: &SliceCodeCounter,
    flat_rows: Vec<Option<&str>>,
    aggs: &[DictGroupAggKind],
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use super::DerivedDictKeyCache;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::{ArrayRef, StringViewArray};

    let shared_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(pool)));
    let mut w0 = DictGroupAccumulator::new(aggs);
    w0.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
    let mut w0_res = FusedReservation::new("w0", pool);
    w0.consume_live_codes_with_reservation(
        dict_slice.clone(),
        counter,
        flush_ctx,
        Some((&mut w0_res, 0)),
    )
    .expect("w0 flush");

    let mut w1 = DictGroupAccumulator::new(aggs);
    w1.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
    let mut w1_res = FusedReservation::new("w1", pool);
    w1.consume_live_codes_with_reservation(
        dict_slice.clone(),
        counter,
        flush_ctx,
        Some((&mut w1_res, 0)),
    )
    .expect("w1 flush");

    assert_eq!(w0.native_derived_flushes(), 1);
    assert_eq!(w1.native_derived_flushes(), 1);
    assert_eq!(shared_cache.hit_miss_counts(), (0, 0));
    w0.clear_derived_key_cache();
    w1.clear_derived_key_cache();
    drop(shared_cache);

    let arrow_arr: ArrayRef = Arc::new(StringViewArray::from(flat_rows));
    let mut expected_acc = DictGroupAccumulator::new(aggs);
    expected_acc
        .consume_fallback_arrow(
            &arrow_arr,
            None,
            flush_ctx.source_field,
            flush_ctx.key_expr,
            None,
        )
        .expect("fallback");

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("l", DataType::Float64, true),
        Field::new("c", DataType::Int64, false),
        Field::new("mn", DataType::Utf8, true),
    ]));
    let w0_batch = w0
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit w0");
    let w1_batch = w1
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit w1");
    let exp_batch = expected_acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit expected");
    let exp_map = extract_host_avg_count_min_map(&exp_batch, None);
    assert_eq!(extract_host_avg_count_min_map(&w0_batch, None), exp_map);
    assert_eq!(extract_host_avg_count_min_map(&w1_batch, None), exp_map);
    drop((w0, w0_res, w1, w1_res));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies native zero-copy `REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1')`
/// + `AVG(LENGTH(referer))` + `COUNT(*)` + `MIN(referer)` countwalk:
/// - executes via the native `PrefixDelimExtract` path (`native_derived_flushes > 0`),
/// - reuses [`DerivedDictKeyCache`] across repeated flushes / workers
///   (`misses == 1, hits >= 1`),
/// - produces bit-identical results to DataFusion `expr.evaluate` fallback
///   across `http://`, `https://`, `www.`, `http://www./path`, non-URLs,
///   empty string `""`, multi-byte UTF-8, trailing newline `\n`, and `NULL`,
/// - settles `pool.reserved() == 0` on success, OOM, and cancel.
#[test]
fn native_prefix_delim_countwalk_cache_reuse_parity_and_pool_bounds() {
    use super::LengthMetric;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let dict_entries: Vec<Option<&str>> = vec![
        Some(""),
        Some("http://example.com/a"),
        Some("http://example.com/b/c"),
        Some("http://www.example.com/index.html"),
        Some("https://www.example.com/caf\u{00e9}"),
        Some("http://www./edge"),
        Some("https://news.ycombinator.com/item?id=1"),
        Some("http://multi.org/line1\nline2"),
        Some("not-a-url"),
        None,
    ];
    let dict_slice = make_vbv_slice(dict_entries.iter().copied(), &mut ctx);
    let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
    let regex_expr = make_host_regex_expr("referer", DataType::Utf8View);
    let aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::CountStar,
        DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        },
    ];

    let code_freqs: &[(u32, usize)] = &[
        (0, 3),
        (1, 5),
        (2, 4),
        (3, 6),
        (4, 2),
        (5, 3),
        (6, 7),
        (7, 2),
        (8, 4),
        (9, 5),
    ];
    let mut tile_codes: Vec<u32> = Vec::new();
    let mut flat_rows: Vec<Option<&str>> = Vec::new();
    for &(code, freq) in code_freqs {
        tile_codes.extend(std::iter::repeat_n(code, freq));
        flat_rows.extend(std::iter::repeat_n(dict_entries[code as usize], freq));
    }
    let counter = make_all_valid_counter(dict_entries.len(), &tile_codes);
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&regex_expr),
        work_diag: None,
        cancel: None,
    };

    assert_native_prefix_delim_two_worker_parity(
        &dict_slice,
        &counter,
        flat_rows,
        &aggs,
        &flush_ctx,
        &pool,
    );
    assert_prefix_delim_oom_and_cancel(
        dict_slice,
        &counter,
        &aggs,
        &source_field,
        &regex_expr,
        &pool,
    );
}

/// Verifies single-flight coordination and full memory accounting in
/// [`DerivedDictKeyCache::get_or_build_prefix_delim`]:
/// - 8 concurrent threads missing on the same dictionary identity serialize
///   through the per-key slot so the derived table is built strictly once
///   (`misses == 1`, `hits == 7`) and all threads receive the exact same
///   `Arc` instance;
/// - the cache reservation charges pinned `DictValuesSlice::owned_heap_bytes()`
///   plus entry/map storage while retained, and settles to `pool.reserved() == 0`
///   on drop.
#[test]
fn derived_dict_key_cache_single_flight_concurrent_misses_build_once() {
    use std::sync::Barrier;

    use super::DerivedDictKeyCache;
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let entries: Vec<Option<String>> = (0..512_usize)
        .map(|i| Some(format!("https://www.host-{:02}.example/path/{i}", i % 16)))
        .collect();
    let refs: Vec<Option<&str>> = entries.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(refs);
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
        .expect("mask");
    let dict_slice = DictValuesSlice::VarBinView {
        values: vbv,
        validity,
    };
    let pinned_heap = dict_slice.owned_heap_bytes();
    assert!(
        pinned_heap > 0,
        "VarBinView dict must report non-zero owned_heap_bytes"
    );

    let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
    let threads = 8_usize;
    let barrier = Arc::new(Barrier::new(threads));
    let pattern = PrefixDelimPattern { strip_www: true };

    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let cache_t = Arc::clone(&cache);
            let barrier_t = Arc::clone(&barrier);
            let slice_t = dict_slice.clone();
            std::thread::spawn(move || {
                barrier_t.wait();
                cache_t
                    .get_or_build_prefix_delim(&slice_t, pattern, None)
                    .expect("get_or_build")
                    .expect("cached entry")
            })
        })
        .collect();

    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("thread join"))
        .collect();
    for res in &results[1..] {
        assert!(
            Arc::ptr_eq(&results[0], res),
            "all concurrent misses must share the exact same Arc"
        );
    }
    assert_eq!(
        cache.hit_miss_counts(),
        (threads - 1, 1),
        "single-flight slot must build once (1 miss, {} hits)",
        threads - 1
    );
    assert!(
        pool.reserved() >= pinned_heap + 512 * size_of::<[u64; 2]>(),
        "cache reservation ({}) must include pinned dict heap ({pinned_heap}) + 16B/code fingerprints",
        pool.reserved()
    );

    drop(results);
    drop(cache);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies that repeated rejected misses on [`DerivedDictKeyCache`] under
/// a tight `MemoryPool` stay strictly bounded by the pool (never leaving
/// uncharged map/slot allocations) and settle to `pool.reserved() == 0` on
/// drop.
#[test]
fn derived_dict_key_cache_repeated_rejected_misses_stay_bounded_and_settle_to_zero() {
    use super::DerivedDictKeyCache;
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let pattern = PrefixDelimPattern { strip_www: true };

    // Budget large enough for a few map slots (~1 KiB) but far too small
    // for any 256-entry dictionary cache table (> 4 KiB).
    let tight_budget = 1_024_usize;
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_budget));
    let cache = DerivedDictKeyCache::new(Arc::clone(&tight_pool));

    for d in 0..32_usize {
        let entries: Vec<Option<String>> = (0..256_usize)
            .map(|i| Some(format!("https://www.d{d}-host-{i}.example/p/{i}")))
            .collect();
        let refs: Vec<Option<&str>> = entries.iter().map(|s| s.as_deref()).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let dict_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };
        let res = cache
            .get_or_build_prefix_delim(&dict_slice, pattern, None)
            .expect("rejected cache miss must degrade gracefully to Ok(None)");
        assert!(res.is_none());
        assert!(
            tight_pool.reserved() <= tight_budget,
            "reserved {} exceeded tight budget {tight_budget}",
            tight_pool.reserved()
        );
    }

    assert_eq!(cache.hit_miss_counts(), (0, 0));
    drop(cache);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Asserts Partial-mode 2-column `[UInt64, Float64]` emission for
/// `AvgLengthSameCol` along with `Sum`/`Min`/`Max` length riders.
fn assert_length_riders_partial_batch(acc1: &DictGroupAccumulator) {
    use arrow::array::{Float64Array, Int32Array, UInt64Array};

    let partial_schema = Arc::new(Schema::new(vec![
        Field::new("s", DataType::Utf8, true),
        Field::new("avg_c_cnt", DataType::UInt64, true),
        Field::new("avg_c_sum", DataType::Float64, true),
        Field::new("avg_b_cnt", DataType::UInt64, true),
        Field::new("avg_b_sum", DataType::Float64, true),
        Field::new("sum_c", DataType::Int64, true),
        Field::new("min_c", DataType::Int32, true),
        Field::new("max_b", DataType::Int64, true),
        Field::new("cnt", DataType::Int64, false),
    ]));
    let partial_batch = acc1
        .emit_batch(
            &partial_schema,
            &DataType::Utf8,
            AggregateOutputMode::Partial,
            None,
            None,
        )
        .expect("emit partial");
    assert_eq!(partial_batch.num_columns(), 9);
    assert_eq!(partial_batch.num_rows(), 4);

    let keys = partial_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let avg_c_cnt = partial_batch
        .column(1)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .expect("avg_c_cnt");
    let avg_c_sum = partial_batch
        .column(2)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avg_c_sum");
    let avg_b_cnt = partial_batch
        .column(3)
        .as_any()
        .downcast_ref::<UInt64Array>()
        .expect("avg_b_cnt");
    let avg_b_sum = partial_batch
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avg_b_sum");
    let sum_c = partial_batch
        .column(5)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum_c");
    let min_c = partial_batch
        .column(6)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("min_c");
    let max_b = partial_batch
        .column(7)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("max_b");
    let cnt = partial_batch
        .column(8)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");

    for r in 0..partial_batch.num_rows() {
        if keys.is_null(r) {
            assert!(avg_c_cnt.is_null(r) && avg_c_sum.is_null(r));
            assert!(avg_b_cnt.is_null(r) && avg_b_sum.is_null(r));
            assert!(sum_c.is_null(r) && min_c.is_null(r) && max_b.is_null(r));
            assert_eq!(cnt.value(r), 3);
        } else if keys.value(r) == "café" {
            assert_eq!(avg_c_cnt.value(r), 3);
            assert!((avg_c_sum.value(r) - 12.0).abs() < 1e-12);
            assert_eq!(avg_b_cnt.value(r), 3);
            assert!((avg_b_sum.value(r) - 15.0).abs() < 1e-12);
            assert_eq!(sum_c.value(r), 12);
            assert_eq!(min_c.value(r), 4);
            assert_eq!(max_b.value(r), 5);
            assert_eq!(cnt.value(r), 3);
        }
    }
}

/// Comparable row of final length-rider aggregate outputs for one group key.
#[derive(Debug, PartialEq, Eq)]
struct LengthRidersRow {
    /// Bit-encoded `AVG(char_length)` value.
    avg_c_bits: Option<u64>,
    /// Bit-encoded `AVG(octet_length)` value.
    avg_b_bits: Option<u64>,
    /// `SUM(char_length)` value.
    sum_c: Option<i64>,
    /// `MIN(char_length)` value.
    min_c: Option<i32>,
    /// `MAX(octet_length)` value.
    max_b: Option<i64>,
    /// `COUNT(*)` value.
    cnt: i64,
}

/// Extracts final length-rider columns into a comparable map by group key.
fn extract_length_riders_final_map(
    b: &arrow::record_batch::RecordBatch,
) -> std::collections::HashMap<Option<String>, LengthRidersRow> {
    use arrow::array::{Float64Array, Int32Array};

    let k = b.column(0).as_any().downcast_ref::<StringArray>().unwrap();
    let ac = b.column(1).as_any().downcast_ref::<Float64Array>().unwrap();
    let ab = b.column(2).as_any().downcast_ref::<Float64Array>().unwrap();
    let sc = b.column(3).as_any().downcast_ref::<Int64Array>().unwrap();
    let mc = b.column(4).as_any().downcast_ref::<Int32Array>().unwrap();
    let xb = b.column(5).as_any().downcast_ref::<Int64Array>().unwrap();
    let c = b.column(6).as_any().downcast_ref::<Int64Array>().unwrap();
    let mut m = std::collections::HashMap::new();
    for r in 0..b.num_rows() {
        m.insert(
            (!k.is_null(r)).then(|| k.value(r).to_owned()),
            LengthRidersRow {
                avg_c_bits: (!ac.is_null(r)).then(|| ac.value(r).to_bits()),
                avg_b_bits: (!ab.is_null(r)).then(|| ab.value(r).to_bits()),
                sum_c: (!sc.is_null(r)).then(|| sc.value(r)),
                min_c: (!mc.is_null(r)).then(|| mc.value(r)),
                max_b: (!xb.is_null(r)).then(|| xb.value(r)),
                cnt: c.value(r),
            },
        );
    }
    m
}

/// Verifies `AvgLengthSameCol`, `SumLengthSameCol`, `MinLengthSameCol`, and
/// `MaxLengthSameCol` across:
/// Returns the 6-aggregate suite used to test length riders (`AVG`, `SUM`,
/// `MIN`, `MAX` over char/byte lengths plus `COUNT(*)`).
fn length_rider_test_aggs() -> Vec<DictGroupAggKind> {
    use super::LengthMetric;
    vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::CharLength,
        },
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
        DictGroupAggKind::SumLengthSameCol {
            metric: LengthMetric::CharLength,
            output_type: DataType::Int64,
        },
        DictGroupAggKind::MinLengthSameCol {
            metric: LengthMetric::CharLength,
            output_type: DataType::Int32,
        },
        DictGroupAggKind::MaxLengthSameCol {
            metric: LengthMetric::ByteLength,
            output_type: DataType::Int64,
        },
        DictGroupAggKind::CountStar,
    ]
}

/// - dictionary code-domain folding (multi-byte UTF-8, empty string, NULL),
/// - `AggregateOutputMode::Partial` 2-column `[UInt64, Float64]` emission
///   (including `(NULL, NULL)` for all-NULL groups),
/// - cross-accumulator `merge_from` and `merge_selected_from`, and
/// - non-dictionary `StringViewArray` fallback parity.
#[test]
fn dict_length_riders_partial_merge_and_fallback_parity() {
    use arrow::array::{ArrayRef, StringViewArray};
    use arrow::datatypes::FieldRef;

    let vx_session = vortex::session::VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();
    let source_field: FieldRef = Arc::new(Field::new("s", DataType::Utf8, true));
    let aggs = length_rider_test_aggs();

    let dict_slice = make_vbv_slice([Some("café"), Some("🚀"), Some(""), None], &mut ctx);
    let mut counter1 = make_all_valid_counter(4, &[0u32, 0, 0, 1, 2, 3]);
    counter1
        .consume_tile(PrimitiveTile {
            values: &[0u32, 0],
            validity: TileValidity::AllNull,
        })
        .expect("consume null tile");

    let mut acc1 = DictGroupAccumulator::new(&aggs);
    acc1.consume_live_codes(
        dict_slice.clone(),
        &counter1,
        &source_field,
        None,
        None,
        None,
    )
    .expect("consume acc1");
    assert_length_riders_partial_batch(&acc1);

    let mut fallback_acc = DictGroupAccumulator::new(&aggs);
    let fallback_arr: ArrayRef = Arc::new(StringViewArray::from(vec![
        Some("café"),
        Some("café"),
        Some("café"),
        Some("🚀"),
        Some(""),
        None,
        None,
        None,
    ]));
    fallback_acc
        .consume_fallback_arrow(&fallback_arr, None, &source_field, None, None)
        .expect("consume fallback");

    let final_schema = Arc::new(Schema::new(vec![
        Field::new("s", DataType::Utf8, true),
        Field::new("avg_c", DataType::Float64, true),
        Field::new("avg_b", DataType::Float64, true),
        Field::new("sum_c", DataType::Int64, true),
        Field::new("min_c", DataType::Int32, true),
        Field::new("max_b", DataType::Int64, true),
        Field::new("cnt", DataType::Int64, false),
    ]));

    let mut acc2 = DictGroupAccumulator::new(&aggs);
    acc2.consume_live_codes(dict_slice, &counter1, &source_field, None, None, None)
        .expect("consume acc2");
    acc1.merge_from(acc2).expect("merge_from");
    fallback_acc
        .consume_fallback_arrow(&fallback_arr, None, &source_field, None, None)
        .expect("consume fallback 2");

    let dict_final = acc1
        .emit_batch(
            &final_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit dict final");
    let fb_final = fallback_acc
        .emit_batch(
            &final_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit fallback final");
    assert_eq!(
        extract_length_riders_final_map(&dict_final),
        extract_length_riders_final_map(&fb_final)
    );
}

/// Builds a nullable front-coded [`CachedFrontCodedFingerprintsEntry`] from
/// `raw_entries` backed by `pool`.
fn build_nullable_front_coded_entry(
    raw_entries: &[Option<&str>],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry> {
    use vortex::array::IntoArray as _;

    let dict_len = raw_entries.len();
    let mut fc_encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(dict_len);
    let mut prev_plain: &[u8] = &[];
    let mut val_bits = vortex::buffer::BitBufferMut::new_set(dict_len);
    for (idx, opt) in raw_entries.iter().enumerate() {
        match opt {
            None => {
                val_bits.unset(idx);
                fc_encoded.push(None);
                prev_plain = &[];
            }
            Some(s) => {
                let bytes = s.as_bytes();
                if idx % 32 == 0 {
                    fc_encoded.push(Some(bytes.to_vec()));
                } else {
                    let shared = prev_plain
                        .iter()
                        .zip(bytes.iter())
                        .take_while(|(a, b)| a == b)
                        .count()
                        .min(127);
                    let mut enc = Vec::with_capacity(1 + bytes.len() - shared);
                    enc.push(u8::try_from(shared).expect("shared fits u7"));
                    enc.extend_from_slice(&bytes[shared..]);
                    fc_encoded.push(Some(enc));
                }
                prev_plain = bytes;
            }
        }
    }
    let fc_arr = vortex::array::arrays::VarBinArray::from_iter(
        fc_encoded.iter().map(|opt| opt.as_deref()),
        vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::Nullable),
    )
    .into_array();
    Arc::new(
        crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0_u64, 0_u64]; dict_len].into_boxed_slice(),
                validity: Some(val_bits.freeze()),
            },
            fc_arr,
        )
        .with_pool_for_test(Arc::clone(pool)),
    )
}

/// Verifies that a deliberate 64-bit primary hash collision across distinct
/// derived keys separates into distinct derived groups via the production
/// [`super::DerivedFpGroupKeys::intern_derived_bytes_fast`] path.
fn assert_derived_forced_64bit_collision(
    out_schema: &Arc<Schema>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use super::derived_cache::{DERIVED_FP128_SECONDARY_SEED, FastDerivedKey};
    use super::{DerivedFpGroupKeys, DerivedFpRep, DerivedRepResolveScratch};
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use datafusion::common::hash_utils::LocalByteHasher;

    let coll_slice = make_vbv_slice(
        [
            Some("http://coll-a.example/1"),
            Some("http://coll-b.example/2"),
        ],
        vx_ctx,
    );
    let mut coll_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    let slot = coll_acc.registry.register(coll_slice);
    let mut keys = DerivedFpGroupKeys::new(PrefixDelimPattern { strip_www: true });
    let secondary = LocalByteHasher::with_seed(DERIVED_FP128_SECONDARY_SEED);
    let mut scratch = DerivedRepResolveScratch::default();
    let forced_lo = 0xDEAD_BEEF_u64;
    for (code, derived) in [
        (0_u32, b"coll-a.example".as_slice()),
        (1_u32, b"coll-b.example".as_slice()),
    ] {
        let (gid, is_new) = keys
            .intern_derived_bytes_fast(
                FastDerivedKey {
                    fp_lo: forced_lo,
                    bytes: derived,
                    rep: DerivedFpRep::DictCode { slot, code },
                },
                &secondary,
                &coll_acc.registry,
                &mut scratch,
                true,
            )
            .expect("intern colliding 64-bit derived key");
        if is_new {
            coll_acc.push_new_group();
        }
        coll_acc.count_lanes[0][gid] = coll_acc.count_lanes[0][gid].saturating_add(1);
    }
    coll_acc.derived_fp_keys = Some(keys);
    let coll_batch = coll_acc
        .emit_batch(
            out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit coll");
    assert_eq!(
        coll_batch.num_rows(),
        2,
        "forced 64-bit hash collision must separate into 2 distinct groups"
    );
}

/// Verifies NULL-first flush followed by non-null flush interns SQL `NULL` at
/// group 0 without colliding with subsequent derived keys, returning the
/// populated accumulator for radix-merge verification.
fn build_and_assert_null_first_derived_acc(
    dict_slice: &DictValuesSlice,
    dict_len: usize,
    cache: &Arc<super::DerivedDictKeyCache>,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    out_schema: &Arc<Schema>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DictGroupAccumulator {
    use crate::oracle::fused::memory::FusedReservation;

    let mut null_first_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    null_first_acc.set_derived_key_cache(Some(Arc::clone(cache)));
    let mut null_first_res = FusedReservation::new("null_first_res", pool);
    let mut null_only_counter = SliceCodeCounter::default();
    null_only_counter.prepare_for_dict(dict_len);
    null_only_counter
        .consume_tile(PrimitiveTile {
            values: &[0_u32, 0_u32, 0_u32],
            validity: TileValidity::AllNull,
        })
        .expect("null-only tile");
    null_first_acc
        .consume_live_codes_with_reservation(
            dict_slice.clone(),
            &null_only_counter,
            flush_ctx,
            Some((&mut null_first_res, 0)),
        )
        .expect("NULL-first flush");
    assert_eq!(null_first_acc.len(), 1);
    assert!(null_first_acc.derived_fp_keys.is_some());

    let non_null_counter = make_all_valid_counter(dict_len, &[0_u32, 0_u32, 4_u32]);
    null_first_acc
        .consume_live_codes_with_reservation(
            dict_slice.clone(),
            &non_null_counter,
            flush_ctx,
            Some((&mut null_first_res, 0)),
        )
        .expect("subsequent non-null flush");
    assert_eq!(null_first_acc.len(), 3);
    let nf_batch = null_first_acc
        .emit_batch(
            out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit null-first batch");
    let nf_actual = extract_key_count_map(&nf_batch);
    assert_eq!(nf_actual.get(&None), Some(&3));
    assert_eq!(nf_actual.get(&Some("alpha.example".to_owned())), Some(&2));
    assert_eq!(nf_actual.get(&Some("beta.example".to_owned())), Some(&1));
    null_first_acc
}

/// Verifies Top-K compaction, governed emit, and radix `merge_selected_from`
/// across two `derived_fp_keys` accumulators.
fn assert_derived_top_k_and_radix_merge(
    acc: DictGroupAccumulator,
    null_first_acc: DictGroupAccumulator,
    out_schema: &Arc<Schema>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::oracle::fused::memory::FusedReservation;

    let top_k_spec = DictTopKSpec {
        count_agg_idx: 0,
        limit: 3,
        key_tie_break: Some((false, false)),
    };
    let mut compact_res = FusedReservation::new("topk_compact_res", pool);
    let compacted = acc
        .compact_to_top_k(top_k_spec, None, Some(pool), &mut compact_res)
        .expect("compact_to_top_k on derived_fp_keys");
    assert_eq!(compacted.len(), 3);
    let mut out_res = FusedReservation::new("topk_out_res", pool);
    let topk_batch = compacted
        .emit_batch_with_reservation(
            &super::EmitBatchOpts {
                output_schema: out_schema,
                key_output_type: &DataType::Utf8,
                output_mode: AggregateOutputMode::Single,
                top_k: Some(top_k_spec),
                having_count_floor: None,
                work_diag: None,
            },
            Some(pool),
            Some((&mut out_res, 0)),
        )
        .expect("governed Top-K emit on derived_fp_keys");
    assert_eq!(topk_batch.num_rows(), 3);
    let topk_keys = topk_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("topk keys");
    let topk_counts = topk_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("topk counts");
    assert_eq!(
        (topk_keys.value(0), topk_counts.value(0)),
        ("alpha.example", 5)
    );
    assert_eq!(
        (topk_keys.value(1), topk_counts.value(1)),
        ("beta.example", 2)
    );
    assert_eq!(
        (topk_keys.value(2), topk_counts.value(2)),
        ("caf\u{00e9}.example", 2)
    );

    let sources = [acc, null_first_acc];
    let mut selected: Vec<(u32, u32)> = Vec::new();
    for (src_idx, src) in sources.iter().enumerate() {
        for grp_idx in 0..src.len() {
            let _ = src.group_hash(grp_idx);
            selected.push((
                u32::try_from(src_idx).expect("src_idx"),
                u32::try_from(grp_idx).expect("grp_idx"),
            ));
        }
    }
    let mut merged_radix = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    merged_radix
        .merge_selected_from(&sources, &selected)
        .expect("radix merge_selected_from on derived_fp_keys");
    let merged_batch = merged_radix
        .emit_batch(
            out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit radix-merged derived_fp_keys");
    let merged_map = extract_key_count_map(&merged_batch);
    assert_eq!(merged_map.get(&Some("alpha.example".to_owned())), Some(&7));
    assert_eq!(merged_map.get(&Some("beta.example".to_owned())), Some(&3));
    assert_eq!(merged_map.get(&None), Some(&5));
}

/// Verifies exact derived-key counts from the 15-entry one-pass fixture and
/// confirms a 64-byte pool refuses streamed rolling-buffer allocation.
///
/// # Panics
/// Panics if any count assertion or tight-pool refusal check fails.
fn assert_derived_one_pass_counts_and_stream_oom(
    actual: &std::collections::BTreeMap<Option<String>, i64>,
    fp_entry: &crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
) {
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let expected: &[(Option<&str>, i64)] = &[
        (Some("alpha.example"), 5),
        (Some("beta.example"), 2),
        (Some("https://beta.example/z\nnewline"), 1),
        (Some("no-scheme-literal"), 1),
        (Some("http://no-slash-host"), 1),
        (Some(""), 1),
        (Some("caf\u{00e9}.example"), 2),
        (None, 2),
    ];
    for &(k, cnt) in expected {
        assert_eq!(actual.get(&k.map(str::to_owned)), Some(&cnt));
    }
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let tight_err = fp_entry
        .visit_entries_streamed(Some(&tight_pool), None, |_, _| Ok(()))
        .expect_err("64-byte pool must refuse streamed front-coded rolling buffer");
    assert!(matches!(tight_err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies that derived dictionary keys build `16 B/code` `Fp128` key
/// images in one dictionary sweep with adjacent-value fingerprint reuse,
/// delimiter edge cases, NULLs, collision resolution, and lazy
/// representative rendering without intermediary canonicalization hash
/// tables.
#[test]
fn derived_dictionary_keys_build_images_in_one_pass() {
    use super::DerivedDictKeyCache;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let pattern = PrefixDelimPattern { strip_www: true };

    let raw_entries: Vec<Option<&str>> = vec![
        Some("http://alpha.example/a/1"),
        Some("http://alpha.example/a/2"),
        Some("http://alpha.example/a/3"),
        Some("https://www.alpha.example/b/1"),
        Some("https://www.beta.example/x"),
        Some("https://beta.example/y"),
        None,
        Some("https://beta.example/z\nnewline"),
        Some("no-scheme-literal"),
        Some("http://no-slash-host"),
        Some(""),
        Some("https://caf\u{00e9}.example/1"),
        Some("https://www.caf\u{00e9}.example/2"),
        None,
        Some("http://alpha.example/revisit"),
    ];
    let dict_len = raw_entries.len();
    let fp_entry = build_nullable_front_coded_entry(&raw_entries, &pool);
    let dict_slice = DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry));

    let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
    let built = cache
        .get_or_build_prefix_delim(&dict_slice, pattern, None)
        .expect("build derived key image directly from front-coded stream")
        .expect("cached entry");
    assert_eq!(built.len(), dict_len);
    assert_eq!(built.entries_visited(), dict_len);
    assert_eq!(fp_entry.streamed_entries_visited(), dict_len);
    assert!(built.fingerprints.capacity() * size_of::<[u64; 2]>() <= 16 * dict_len);
    assert!(built.adjacent_reuses() >= 4);
    assert!(built.fp128(6).is_none() && built.fp128(13).is_none());
    assert_eq!(built.fp128(0), built.fp128(3));
    assert_eq!(built.fp128(0), built.fp128(14));
    assert_ne!(built.fp128(5), built.fp128(7));
    assert!(built.fp128(10).is_some() && built.fp128(11) == built.fp128(12));

    let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
    let regex_expr = make_host_regex_expr("referer", DataType::Utf8View);
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&regex_expr),
        work_diag: None,
        cancel: None,
    };
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let tile_codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits")).collect();
    let counter = make_all_valid_counter(dict_len, &tile_codes);

    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    acc.set_derived_key_cache(Some(Arc::clone(&cache)));
    let mut res = FusedReservation::new("derived_one_pass", &pool);
    acc.consume_live_codes_with_reservation(
        dict_slice.clone(),
        &counter,
        &flush_ctx,
        Some((&mut res, 0)),
    )
    .expect("flush derived one-pass");
    assert_eq!(acc.keys().arena().slab_bytes(), 0);
    let resolves_before_emit = fp_entry.resolve_block_calls();

    let batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit batch");
    assert!(fp_entry.resolve_block_calls() > resolves_before_emit);
    assert_derived_one_pass_counts_and_stream_oom(&extract_key_count_map(&batch), &fp_entry);

    assert_derived_forced_64bit_collision(&out_schema, &mut vx_ctx);
    let null_first_acc = build_and_assert_null_first_derived_acc(
        &dict_slice,
        dict_len,
        &cache,
        &flush_ctx,
        &out_schema,
        &pool,
    );
    assert_derived_top_k_and_radix_merge(acc, null_first_acc, &out_schema, &pool);

    drop((built, res, cache));
    assert_eq!(pool.reserved(), 0, "all reservations must settle to 0");
}

/// Extracts `(key -> (count, avg_length))` from a 3-column `[Utf8, Int64, Float64]` batch.
///
/// # Panics
/// Panics if column types do not match `[StringArray, Int64Array, Float64Array]`.
fn extract_key_count_avg_map(
    batch: &arrow::record_batch::RecordBatch,
) -> std::collections::BTreeMap<Option<String>, (i64, Option<f64>)> {
    use datafusion::arrow::array::Float64Array;

    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let cnts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnts");
    let avgs = batch
        .column(2)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avgs");
    let mut got = std::collections::BTreeMap::new();
    for r in 0..batch.num_rows() {
        let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
        let a = (!avgs.is_null(r)).then(|| avgs.value(r));
        got.insert(k, (cnts.value(r), a));
    }
    got
}

#[test]
fn derived_fp_keys_mixed_dict_and_fallback_arrow_preserves_counts_and_avg_length() {
    use arrow::array::ArrayRef;

    use super::LengthMetric;
    use crate::oracle::vortex_engine::dict_eval::{
        NativeKernel, PrefixDelimPattern, detect_native_kernel,
    };

    let pattern = PrefixDelimPattern { strip_www: true };
    let aggs = [
        DictGroupAggKind::CountStar,
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
    ];
    let key_expr = make_host_regex_expr("Referer", DataType::Utf8);
    let source_field = Arc::new(Field::new("Referer", DataType::Utf8, true));
    let input_schema = Arc::new(Schema::new(vec![Arc::clone(&source_field)]));
    assert_eq!(
        detect_native_kernel(&key_expr, &input_schema),
        Some(NativeKernel::PrefixDelimExtract(pattern))
    );

    let dict_slice = DictValuesSlice::VarBinView {
        values: VarBinViewArray::from_iter_str([
            "http://alpha.example/short",
            "https://www.beta.example/path/12345",
        ]),
        validity: vortex::mask::Mask::new_true(2),
    };
    let flush_ctx = super::super::DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };

    let mut acc1 = DictGroupAccumulator::new(&aggs);
    let counter = make_all_valid_counter(2, &[0, 0, 1]);
    acc1.consume_live_codes_with_reservation(dict_slice, &counter, &flush_ctx, None)
        .expect("native prefix delim dict flush");

    let fallback_rows: ArrayRef = Arc::new(StringArray::from(vec![
        Some("http://gamma.example/long/fallback/url/payload"),
        Some("https://beta.example/x"),
        None,
    ]));
    acc1.consume_fallback_arrow(&fallback_rows, None, &source_field, Some(&key_expr), None)
        .expect("mixed fallback arrow flush on derived_fp_keys accumulator");

    let mut acc2 = DictGroupAccumulator::new(&aggs);
    let fallback_only: ArrayRef = Arc::new(StringArray::from(vec![
        Some("http://alpha.example/extra/url"),
        Some("http://gamma.example/g2"),
    ]));
    acc2.consume_fallback_arrow(&fallback_only, None, &source_field, Some(&key_expr), None)
        .expect("fallback-only arrow flush must initialize derived_fp_keys");
    assert!(acc2.derived_fp_keys.is_some());

    acc1.merge_from(acc2)
        .expect("merge_from across mixed dict+fallback and fallback-only");

    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
        Field::new("avg_len", DataType::Float64, true),
    ]));
    let batch = acc1
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit merged batch");
    let got = extract_key_count_avg_map(&batch);

    let (a_cnt, a_avg) = got[&Some("alpha.example".to_owned())];
    assert_eq!(a_cnt, 3);
    assert!((a_avg.expect("avg") - (82.0 / 3.0)).abs() < 1e-12);
    let (b_cnt, b_avg) = got[&Some("beta.example".to_owned())];
    assert_eq!(b_cnt, 2);
    assert!((b_avg.expect("avg") - 28.5).abs() < 1e-12);
    let (g_cnt, g_avg) = got[&Some("gamma.example".to_owned())];
    assert_eq!(g_cnt, 2);
    assert!((g_avg.expect("avg") - 34.5).abs() < 1e-12);
    assert_eq!(got[&None], (1, None));
}

/// Front-coded grouping, memo-hit lookups, output sizing/decoding, and pool
fn encode_front_coded_test_strings(entries: &[String]) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinArray;

    let mut fc_encoded: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    let mut prev_plain: &[u8] = &[];
    for (idx, s) in entries.iter().enumerate() {
        let bytes = s.as_bytes();
        if idx % 32 == 0 {
            fc_encoded.push(bytes.to_vec());
        } else {
            let shared = prev_plain
                .iter()
                .zip(bytes.iter())
                .take_while(|(a, b)| a == b)
                .count()
                .min(127);
            let mut enc = Vec::with_capacity(1 + bytes.len() - shared);
            enc.push(u8::try_from(shared).expect("shared fits u7"));
            enc.extend_from_slice(&bytes[shared..]);
            fc_encoded.push(enc);
        }
        prev_plain = bytes;
    }
    VarBinArray::from_iter(
        fc_encoded.iter().map(|v| Some(v.as_slice())),
        vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable),
    )
    .into_array()
}

fn assert_uncached_miss_scratch_reuse(
    fp_entry: &Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    n: usize,
) {
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::vortex_scan::{
        reset_front_coded_resolve_metrics, snapshot_front_coded_resolve_metrics,
    };
    use arrow::array::{Array as _, Int64Array, StringArray};
    use std::collections::HashMap;

    let aggs = vec![DictGroupAggKind::CountStar];
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let mut counter = SliceCodeCounter::default();
    counter.prepare_for_dict(n);
    let tile_codes: Vec<u32> = (0..u32::try_from(n).expect("fits")).collect();
    counter
        .consume_tile(PrimitiveTile {
            values: &tile_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume tile");

    let mut acc = DictGroupAccumulator::new(&aggs);
    let mut res = FusedReservation::new("uncached_front_coded_flush", pool);
    reset_front_coded_resolve_metrics();
    acc.consume_live_codes_with_reservation(
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(fp_entry)),
        &counter,
        flush_ctx,
        Some((&mut res, 0)),
    )
    .expect("uncached front-coded flush");
    let dense_metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(dense_metrics.valid_misses, 0);
    assert_eq!(dense_metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(dense_metrics.warm_resolution_realloc_calls, 0);
    assert_eq!(dense_metrics.warm_resolution_allocated_bytes, 0);
    assert_eq!(acc.keys().arena().slab_bytes(), 0);

    // Sparse uncached flush (`live * 32 < dict_len`) exercises per-code
    // `FrontCodedStringResolver` scratch reuse with zero warm allocs.
    let sparse_n = (n / 64).max(1);
    let mut sparse_counter = SliceCodeCounter::default();
    sparse_counter.prepare_for_dict(n);
    let sparse_codes: Vec<u32> = (0..u32::try_from(sparse_n).expect("fits"))
        .map(|i| i * 64)
        .collect();
    sparse_counter
        .consume_tile(PrimitiveTile {
            values: &sparse_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume sparse tile");
    let mut sparse_acc = DictGroupAccumulator::new(&aggs);
    let mut sparse_res = FusedReservation::new("uncached_sparse_fc_flush", pool);
    reset_front_coded_resolve_metrics();
    sparse_acc
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(fp_entry)),
            &sparse_counter,
            flush_ctx,
            Some((&mut sparse_res, 0)),
        )
        .expect("sparse uncached front-coded flush");
    let miss_metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(miss_metrics.valid_misses, sparse_n);
    assert_eq!(miss_metrics.memo_hits, 0);
    assert_eq!(miss_metrics.scratch_constructions, 1);
    assert_eq!(miss_metrics.consumer_registrations, 1);
    assert!(miss_metrics.scratch_growths <= 1);
    assert_eq!(miss_metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(miss_metrics.warm_resolution_realloc_calls, 0);
    assert_eq!(miss_metrics.warm_resolution_allocated_bytes, 0);
    assert_eq!(sparse_acc.len(), sparse_n);
    drop((sparse_acc, sparse_res));

    let batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit batch");
    let keys_col = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 key column");
    let counts_col = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count column");
    assert_eq!(batch.num_rows(), n);
    let mut host_counts = HashMap::with_capacity(n);
    for row in 0..batch.num_rows() {
        assert!(!keys_col.is_null(row));
        host_counts.insert(keys_col.value(row).to_owned(), counts_col.value(row));
    }
    assert_eq!(host_counts.len(), n);
    for i in 0..n {
        let host = format!("h{i:04}.example");
        assert_eq!(host_counts.get(&host).copied(), Some(1), "missing {host}");
    }
}

/// Compresses front-coded string entries into a Pco-wrapped OnPair Vortex array.
///
/// # Panics
/// Panics if OnPair or Pco compression fails.
fn compress_front_coded_onpair_pco(entries: &[String]) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::encodings::pco::Pco;
    use vortex_onpair::{OnPair, OnPairArrayExt as _, OnPairArraySlotsExt as _};

    let fc_arr = encode_front_coded_test_strings(entries);
    let mut build_ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let onpair_raw =
        vortex_onpair::onpair_compress(&fc_arr, vortex_onpair::DEFAULT_CONFIG, &mut build_ctx)
            .expect("onpair compress");
    let op = onpair_raw.as_opt::<OnPair>().expect("onpair array");
    let codes_prim = op
        .codes()
        .clone()
        .execute::<PrimitiveArray>(&mut build_ctx)
        .expect("codes");
    let offsets_prim = op
        .codes_offsets()
        .clone()
        .execute::<PrimitiveArray>(&mut build_ctx)
        .expect("offsets");
    let lengths_prim = op
        .uncompressed_lengths()
        .clone()
        .execute::<PrimitiveArray>(&mut build_ctx)
        .expect("lengths");
    OnPair::try_new(
        op.dtype().clone(),
        op.dict_bytes_handle().clone(),
        op.dict_offsets().clone(),
        Pco::from_primitive(codes_prim.as_view(), 3, 256, &mut build_ctx)
            .expect("pco codes")
            .into_array(),
        Pco::from_primitive(offsets_prim.as_view(), 3, 256, &mut build_ctx)
            .expect("pco offsets")
            .into_array(),
        Pco::from_primitive(lengths_prim.as_view(), 3, 256, &mut build_ctx)
            .expect("pco lengths")
            .into_array(),
        op.array_validity().clone(),
    )
    .expect("onpair pco")
    .into_array()
}

/// Verifies primed memo-hit front-coded lookups perform zero compressed decodes
/// and zero allocations.
///
/// # Panics
/// Panics if memo-hit resolution or allocation counter assertions fail.
fn assert_memo_hit_scratch_reuse(
    raw_entries: &[String],
    fp_table: &[[u64; 2]],
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::oracle::fused::memory::FusedReservation;
    use crate::oracle::vortex_scan::{
        CachedFrontCodedFingerprintsEntry, reset_front_coded_resolve_metrics,
        snapshot_front_coded_resolve_metrics,
    };

    const MEMO_N: usize = 1_024;
    const SPARSE_MEMO_N: usize = 16;
    let compressed_arr = compress_front_coded_onpair_pco(&raw_entries[..MEMO_N]);
    let compressed_entry = Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: fp_table[..MEMO_N].to_vec().into_boxed_slice(),
                validity: None,
            },
            compressed_arr,
        )
        .with_pool_for_test(Arc::clone(pool)),
    );
    {
        let mut prime_scratch = compressed_entry.resolution_scratch();
        for blk in 0..32_u32 {
            compressed_entry
                .with_resolved_entry_bytes(blk * 32, &mut prime_scratch, |opt| {
                    assert!(opt.is_some());
                })
                .expect("prime restart block");
        }
    }
    let views_before = compressed_entry.decoded_compressed_views();
    assert!(views_before > 0);

    let memo_codes: Vec<u32> = (0..u32::try_from(MEMO_N).expect("fits")).collect();
    let memo_counter = make_all_valid_counter(MEMO_N, &memo_codes);
    let aggs = vec![DictGroupAggKind::CountStar];
    let mut memo_acc = DictGroupAccumulator::new(&aggs);
    let mut memo_res = FusedReservation::new("memo_hit_front_coded_flush", pool);
    reset_front_coded_resolve_metrics();
    memo_acc
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&compressed_entry)),
            &memo_counter,
            flush_ctx,
            Some((&mut memo_res, 0)),
        )
        .expect("memo hit flush");
    let dense_hit_metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(dense_hit_metrics.valid_misses, 0);
    assert_eq!(dense_hit_metrics.memo_hit_alloc_calls, 0);
    assert_eq!(dense_hit_metrics.memo_hit_realloc_calls, 0);
    assert_eq!(dense_hit_metrics.memo_hit_allocated_bytes, 0);
    assert_eq!(memo_acc.len(), MEMO_N);

    // Sparse flush (`live * 32 < MEMO_N`) exercises per-code memo-hit lookup
    // with zero block re-decodes and zero allocations.
    let mut sparse_memo_counter = SliceCodeCounter::default();
    sparse_memo_counter.prepare_for_dict(MEMO_N);
    let sparse_memo_codes: Vec<u32> = (0..u32::try_from(SPARSE_MEMO_N).expect("fits"))
        .map(|i| i * 64)
        .collect();
    sparse_memo_counter
        .consume_tile(PrimitiveTile {
            values: &sparse_memo_codes,
            validity: TileValidity::AllValid,
        })
        .expect("consume sparse memo codes");
    let mut sparse_memo_acc = DictGroupAccumulator::new(&aggs);
    let mut sparse_memo_res = FusedReservation::new("sparse_memo_hit_flush", pool);
    reset_front_coded_resolve_metrics();
    sparse_memo_acc
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&compressed_entry)),
            &sparse_memo_counter,
            flush_ctx,
            Some((&mut sparse_memo_res, 0)),
        )
        .expect("sparse memo hit flush");
    let hit_metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(hit_metrics.memo_hits, SPARSE_MEMO_N);
    assert_eq!(hit_metrics.valid_misses, 0);
    assert_eq!(compressed_entry.decoded_compressed_views(), views_before);
    assert_eq!(hit_metrics.scratch_growths, 0);
    assert_eq!(hit_metrics.memo_hit_alloc_calls, 0);
    assert_eq!(hit_metrics.memo_hit_realloc_calls, 0);
    assert_eq!(hit_metrics.memo_hit_allocated_bytes, 0);
    assert_eq!(sparse_memo_acc.len(), SPARSE_MEMO_N);
}

fn assert_decode_and_tight_pool_refusal(
    raw_entries: &[String],
    fp_table: &[[u64; 2]],
    fp_entry: &Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
    fc_arr: vortex::array::ArrayRef,
) {
    use crate::oracle::vortex_engine::german_str::{BorrowedDict, GermanStr, StrStore};
    use crate::oracle::vortex_engine::key_layout::decode_german_str_array;
    use crate::oracle::vortex_scan::{
        CachedFrontCodedFingerprintsEntry, reset_front_coded_resolve_metrics,
        snapshot_front_coded_resolve_metrics,
    };
    use arrow::array::{Array as _, StringArray};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let n = raw_entries.len();
    let dicts = [BorrowedDict::FrontCodedFingerprints(Arc::clone(fp_entry))];
    let store = StrStore::new(&dicts, &[]);
    let german_keys: Vec<GermanStr> = (0..n)
        .map(|i| {
            GermanStr::from_fp128_dict_entry(0, u32::try_from(i).expect("u32"), fp_table[i][0])
        })
        .collect();
    reset_front_coded_resolve_metrics();
    let decoded_arr =
        decode_german_str_array(&DataType::Utf8, &german_keys, &store).expect("decode array");
    let decode_metrics = snapshot_front_coded_resolve_metrics();
    assert_eq!(decode_metrics.valid_misses, n);
    assert_eq!(decode_metrics.scratch_constructions, 1);
    assert_eq!(decode_metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(decode_metrics.warm_resolution_realloc_calls, 0);
    assert_eq!(decode_metrics.warm_resolution_allocated_bytes, 0);
    let decoded_utf8 = decoded_arr
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("decoded utf8");
    assert_eq!(decoded_utf8.len(), n);
    for (i, expected) in raw_entries.iter().enumerate() {
        assert_eq!(decoded_utf8.value(i), expected.as_str());
    }

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8));
    let tight_entry = CachedFrontCodedFingerprintsEntry::new_for_test(
        crate::storage::file_cache::DictFingerprintTable {
            fingerprints: fp_table[..1].to_vec().into_boxed_slice(),
            validity: None,
        },
        fc_arr,
    )
    .with_pool_for_test(Arc::clone(&tight_pool));
    let mut tight_scratch = tight_entry.resolution_scratch();
    let err = tight_entry
        .with_resolved_entry_bytes(0, &mut tight_scratch, |_| ())
        .expect_err("8-byte pool must refuse first decoded entry");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_scratch.allocated_bytes(), 0);
    drop(tight_scratch);
    drop(tight_entry);
    assert_eq!(tight_pool.reserved(), 0);
}

/// refusal reuse one caller-owned resolution scratch with zero warm per-entry
/// allocations.
#[test]
fn grouping_reuses_resolution_scratch_on_hits_and_misses() {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::functions::regex::regexp_replace;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;

    const N: usize = 4_096;
    let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
    assert!(control.total_calls() >= 1);
    assert!(control.allocated_bytes >= 4096);

    let raw_entries: Vec<String> = (0..N)
        .map(|i| format!("http://h{i:04}.example/a"))
        .collect();
    let fc_arr = encode_front_coded_test_strings(&raw_entries);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let fp_table: Vec<[u64; 2]> = raw_entries
        .iter()
        .map(|s| crate::oracle::vortex_scan::fp128_bytes(s.as_bytes()))
        .collect();
    let fp_entry = Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: fp_table.clone().into_boxed_slice(),
                validity: None,
            },
            fc_arr.clone(),
        )
        .with_pool_for_test(Arc::clone(&pool)),
    );

    let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
    let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        regexp_replace(),
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("k", DataType::Utf8View, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&regex_expr),
        work_diag: None,
        cancel: None,
    };

    assert_uncached_miss_scratch_reuse(&fp_entry, &flush_ctx, &pool, N);
    assert_memo_hit_scratch_reuse(&raw_entries, &fp_table, &flush_ctx, &pool);
    assert_decode_and_tight_pool_refusal(&raw_entries, &fp_table, &fp_entry, fc_arr);
}

/// Verifies derived live-code countwalk across two distinct dictionaries,
/// sparse touched codes, multi-byte UTF-8, many-to-one derived values, SQL
/// NULL groups, forced 128-bit fingerprint collisions in
/// [`DerivedFpGroupKeys::intern_rep`], deferred output bytes, and bounded
/// compact table reuse (`clear_retain_capacity`,
/// `try_ingest_partition_bounded`, `fold_partition_bounded`).
#[test]
fn g4_derived_live_code_fold() {
    super::derived_fold_tests::run_derived_live_code_fold_suite();
}
