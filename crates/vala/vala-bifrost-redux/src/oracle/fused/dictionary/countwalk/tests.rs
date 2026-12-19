use std::sync::Arc;

use arrow::array::{Array as _, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::VarBinViewArray;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

use super::{
    CodeCountsView, DictGroupAccumulator, DictGroupAggKind, DictTopKSpec, DictValuesSlice,
};
use crate::oracle::fused::spec::AggregateOutputMode;

mod expressions;

/// Lightweight test replacement for the deleted front-light counter, producing
/// [`CodeCountsView`] slices for Pass-2 accumulator tests.
#[derive(Clone, Debug, Default)]
pub(super) struct OwnedCodeCounts {
    counts: Vec<u32>,
    touched: Vec<u32>,
    live_codes: usize,
    null_count: u64,
}

impl OwnedCodeCounts {
    pub(super) fn prepare_for_dict(&mut self, dict_len: usize) {
        self.counts.clear();
        self.counts.resize(dict_len, 0);
        self.touched.clear();
        self.live_codes = 0;
        self.null_count = 0;
    }

    pub(super) fn consume_tile(
        &mut self,
        tile: PrimitiveTile<'_, u32>,
    ) -> Result<(), &'static str> {
        match tile.validity {
            TileValidity::AllNull => {
                self.null_count += tile.values.len() as u64;
            }
            TileValidity::AllValid => {
                for &code in tile.values {
                    let idx = code as usize;
                    if idx >= self.counts.len() {
                        return Err("dict code exceeds active_dict_len");
                    }
                    if self.counts[idx] == 0 {
                        if !self.is_dense() {
                            self.touched.push(code);
                        }
                        self.live_codes += 1;
                    }
                    self.counts[idx] += 1;
                }
            }
            TileValidity::Mask(mask) => {
                for (&code, &valid) in tile.values.iter().zip(mask.iter()) {
                    if !valid {
                        self.null_count += 1;
                        continue;
                    }
                    let idx = code as usize;
                    if idx >= self.counts.len() {
                        return Err("dict code exceeds active_dict_len");
                    }
                    if self.counts[idx] == 0 {
                        if !self.is_dense() {
                            self.touched.push(code);
                        }
                        self.live_codes += 1;
                    }
                    self.counts[idx] += 1;
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub(super) fn is_dense(&self) -> bool {
        self.live_codes.saturating_mul(3) >= self.counts.len()
    }

    #[must_use]
    pub(super) const fn live_code_count(&self) -> usize {
        self.live_codes
    }

    #[must_use]
    pub(super) const fn active_dict_len(&self) -> usize {
        self.counts.len()
    }

    #[must_use]
    pub(super) fn has_pending(&self) -> bool {
        self.live_codes > 0 || self.null_count > 0
    }

    #[must_use]
    pub(super) fn counts(&self) -> &[u32] {
        &self.counts
    }

    pub(super) fn clear_touched(&mut self) {
        if self.is_dense() {
            self.counts.fill(0);
        } else {
            for &code in &self.touched {
                self.counts[code as usize] = 0;
            }
        }
        self.touched.clear();
        self.live_codes = 0;
        self.null_count = 0;
    }

    #[must_use]
    pub(super) fn touched(&self) -> &[u32] {
        &self.touched
    }

    #[must_use]
    pub(super) fn view(&self) -> CodeCountsView<'_> {
        CodeCountsView::new(
            &self.counts,
            &self.touched,
            self.live_codes,
            self.null_count,
            self.is_dense(),
        )
    }
}

impl<'a> From<&'a OwnedCodeCounts> for CodeCountsView<'a> {
    fn from(value: &'a OwnedCodeCounts) -> Self {
        value.view()
    }
}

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

/// Builds an [`OwnedCodeCounts`] populated with `tile_codes` (all valid) for
/// a dictionary of length `dict_len`.
pub(super) fn make_all_valid_counter(dict_len: usize, tile_codes: &[u32]) -> OwnedCodeCounts {
    let mut counter = OwnedCodeCounts::default();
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
) -> (Vec<(DictValuesSlice, OwnedCodeCounts)>, Vec<Option<String>>) {
    let mut flat_rows: Vec<Option<String>> = Vec::new();
    let mut slices: Vec<(DictValuesSlice, OwnedCodeCounts)> = Vec::new();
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
    counter: &OwnedCodeCounts,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
) {
    use crate::oracle::fused::memory::FusedReservation;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut tight_acc = DictGroupAccumulator::new(aggs);
    let mut tight_res = FusedReservation::new("canon_tight", &tight_pool);
    let err = tight_acc
        .consume_live_codes_with_reservation(
            dict_slice,
            &counter.view(),
            flush_ctx,
            Some((&mut tight_res, 0)),
        )
        .expect_err("tight pool must reject derived-key admission");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop((tight_acc, tight_res));
    assert_eq!(tight_pool.reserved(), 0);
}

/// Runs `derived_dict_canonical_id_and_orig_lengths_match_sql` emission and
/// fallback comparison, asserting exact match and pool release.
fn assert_derived_dict_canonical_parity(
    slices: &[(DictValuesSlice, OwnedCodeCounts)],
    flat_rows: Vec<Option<String>>,
    aggs: &[DictGroupAggKind],
    source_field: &arrow::datatypes::FieldRef,
    regex_expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::{ArrayRef, StringViewArray};

    let mut acc = DictGroupAccumulator::new(aggs);
    let mut acc_res = FusedReservation::new("canon_acc", pool);
    let flush_ctx = DictFlushCtx {
        source_field,
        key_expr: Some(regex_expr),
        work_diag: None,
        cancel: None,
    };
    for (dict_slice, counter) in slices {
        acc.consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter.view(),
            &flush_ctx,
            Some((&mut acc_res, 0)),
        )
        .expect("flush");
    }
    assert_eq!(acc.native_derived_flushes(), slices.len());

    let arrow_arr: ArrayRef = Arc::new(StringViewArray::from(flat_rows));
    let mut expected_acc = DictGroupAccumulator::new(aggs);
    expected_acc
        .consume_fallback_arrow(&arrow_arr, None, source_field, Some(regex_expr), None)
        .expect("fallback");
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
    let got = extract_host_avg_count_min_map(&got_batch, Some(40));
    let want = extract_host_avg_count_min_map(&want_batch, Some(40));
    assert!(!want.is_empty() && got == want);
    drop((acc, acc_res));
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn derived_dict_canonical_id_and_orig_lengths_match_sql() {
    use super::LengthMetric;
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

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
    let (slices, flat_rows) = build_shuffled_url_dicts(3, 1_500, 40, &mut vx_ctx);
    assert_derived_dict_canonical_parity(
        &slices,
        flat_rows,
        &aggs,
        &source_field,
        &regex_expr,
        &pool,
    );

    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&regex_expr),
        work_diag: None,
        cancel: None,
    };
    let (dict_slice, counter) = &slices[0];
    assert_tight_pool_derived_admission_rejected(&aggs, dict_slice.clone(), counter, &flush_ctx);
}

/// Generates synthetic URL strings mapping `dict_len` codes across `hosts`.
fn generate_synthetic_urls(dict_len: usize, hosts: usize, tag: usize) -> Vec<String> {
    (0..dict_len)
        .map(|i| format!("http://host{}.example.com/p/{i}/{tag}", i % hosts))
        .collect()
}

/// Builds a counter repeating each code in `codes` `freq` times.
fn make_repeated_code_counter(dict_len: usize, codes: &[u32], freq: usize) -> OwnedCodeCounts {
    let mut tile_codes = Vec::with_capacity(codes.len() * freq);
    for &code in codes {
        tile_codes.extend(std::iter::repeat_n(code, freq));
    }
    make_all_valid_counter(dict_len, &tile_codes)
}

fn assert_byte_only_and_multi_dict_bounds(
    slice: &DictValuesSlice,
    counter: &OwnedCodeCounts,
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
    let mut byte_res = FusedReservation::new("byte_only", pool);
    byte_acc
        .consume_live_codes_with_reservation(
            slice.clone(),
            &counter.view(),
            flush_ctx,
            Some((&mut byte_res, 0)),
        )
        .expect("byte-only flush");
    assert_eq!(byte_acc.char_len_evals, 0);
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
    let mut multi_res = FusedReservation::new("multi", pool);
    for tag in 1..=3 {
        let urls = generate_synthetic_urls(D, L, tag);
        let s = make_vbv_slice(urls.iter().map(|u| Some(u.as_str())), vx_ctx);
        multi_acc
            .consume_live_codes_with_reservation(
                s,
                &counter.view(),
                flush_ctx,
                Some((&mut multi_res, 0)),
            )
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
}

fn assert_sparse_char_len_demand_bounded(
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
    let mut char_res = FusedReservation::new("char", pool);
    char_acc
        .consume_live_codes_with_reservation(
            sparse_slice,
            &sparse_counter.view(),
            flush_ctx,
            Some((&mut char_res, 0)),
        )
        .expect("char-length flush");
    assert!(char_acc.char_len_evals > 0 && char_acc.char_len_evals <= L);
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
}

#[test]
fn derived_countwalk_96m_rows_requested_lengths_and_canonical_bounds() {
    use super::LengthMetric;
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
    assert_byte_only_and_multi_dict_bounds(&slice, &counter, &flush_ctx, &pool, &mut vx_ctx);
    assert_sparse_char_len_demand_bounded(&flush_ctx, &out_schema, &pool, &mut vx_ctx);
    assert_eq!(pool.reserved(), 0);

    let byte_aggs = vec![
        DictGroupAggKind::AvgLengthSameCol {
            metric: LengthMetric::ByteLength,
        },
        DictGroupAggKind::CountStar,
    ];
    assert_tight_pool_derived_admission_rejected(&byte_aggs, slice, &counter, &flush_ctx);
}

fn assert_prefix_delim_oom_and_cancel(
    dict_slice: DictValuesSlice,
    counter: &OwnedCodeCounts,
    aggs: &[DictGroupAggKind],
    source_field: &arrow::datatypes::FieldRef,
    regex_expr: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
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
    let mut tiny_res = FusedReservation::new("tiny_q28", &tiny_pool);
    let err = tiny_acc
        .consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter.view(),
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
            &counter.view(),
            &cancel_ctx,
            Some((&mut cancel_res, 0)),
        )
        .expect_err("cancelled token must abort native derived countwalk");
    assert!(matches!(cancel_err, DataFusionError::Execution(_)));
    drop((cancel_acc, cancel_res));
    assert_eq!(pool.reserved(), 0);
}

fn assert_native_prefix_delim_two_worker_parity(
    dict_slice: &DictValuesSlice,
    counter: &OwnedCodeCounts,
    flat_rows: Vec<Option<&str>>,
    aggs: &[DictGroupAggKind],
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) {
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::{ArrayRef, StringViewArray};

    let mut w0 = DictGroupAccumulator::new(aggs);
    let mut w0_res = FusedReservation::new("w0", pool);
    w0.consume_live_codes_with_reservation(
        dict_slice.clone(),
        &counter.view(),
        flush_ctx,
        Some((&mut w0_res, 0)),
    )
    .expect("w0 flush");

    let mut w1 = DictGroupAccumulator::new(aggs);
    let mut w1_res = FusedReservation::new("w1", pool);
    w1.consume_live_codes_with_reservation(
        dict_slice.clone(),
        &counter.view(),
        flush_ctx,
        Some((&mut w1_res, 0)),
    )
    .expect("w1 flush");

    assert_eq!(w0.native_derived_flushes(), 1);
    assert_eq!(w1.native_derived_flushes(), 1);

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

/// Builds repeated tile codes and flattened rows for `(code, freq)` pairs.
fn expand_code_freqs<'a>(
    dict_entries: &[Option<&'a str>],
    code_freqs: &[(u32, usize)],
) -> (OwnedCodeCounts, Vec<Option<&'a str>>) {
    let mut tile_codes: Vec<u32> = Vec::new();
    let mut flat_rows: Vec<Option<&'a str>> = Vec::new();
    for &(code, freq) in code_freqs {
        tile_codes.extend(std::iter::repeat_n(code, freq));
        flat_rows.extend(std::iter::repeat_n(dict_entries[code as usize], freq));
    }
    (
        make_all_valid_counter(dict_entries.len(), &tile_codes),
        flat_rows,
    )
}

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
    let code_freqs = [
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
    let (counter, flat_rows) = expand_code_freqs(&dict_entries, &code_freqs);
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

/// Final output schema for length-rider parity assertions.
fn length_riders_final_schema() -> arrow::datatypes::SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("s", DataType::Utf8, true),
        Field::new("avg_c", DataType::Float64, true),
        Field::new("avg_b", DataType::Float64, true),
        Field::new("sum_c", DataType::Int64, true),
        Field::new("min_c", DataType::Int32, true),
        Field::new("max_b", DataType::Int64, true),
        Field::new("cnt", DataType::Int64, false),
    ]))
}

/// Builds a fallback `DictGroupAccumulator` seeded twice with the mixed UTF-8 sample rows.
fn build_length_rider_fallback_acc(
    aggs: &[DictGroupAggKind],
    source_field: &arrow::datatypes::FieldRef,
) -> DictGroupAccumulator {
    use arrow::array::{ArrayRef, StringViewArray};
    let mut acc = DictGroupAccumulator::new(aggs);
    let arr: ArrayRef = Arc::new(StringViewArray::from(vec![
        Some("café"),
        Some("café"),
        Some("café"),
        Some("🚀"),
        Some(""),
        None,
        None,
        None,
    ]));
    for _ in 0..2 {
        acc.consume_fallback_arrow(&arr, None, source_field, None, None)
            .expect("consume fallback");
    }
    acc
}

#[test]
fn dict_length_riders_partial_merge_and_fallback_parity() {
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
        &counter1.view(),
        &source_field,
        None,
        None,
        None,
    )
    .expect("consume acc1");
    assert_length_riders_partial_batch(&acc1);

    let fallback_acc = build_length_rider_fallback_acc(&aggs, &source_field);
    let mut acc2 = DictGroupAccumulator::new(&aggs);
    acc2.consume_live_codes(
        dict_slice,
        &counter1.view(),
        &source_field,
        None,
        None,
        None,
    )
    .expect("consume acc2");
    acc1.merge_from(acc2).expect("merge_from");

    let final_schema = length_riders_final_schema();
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
) -> Arc<crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry> {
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
        crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0_u64, 0_u64]; dict_len].into_boxed_slice(),
                validity: Some(val_bits.freeze()),
            },
            fc_arr,
        )
        .with_pool_for_test(Arc::clone(pool)),
    )
}

/// Verifies forced 64-bit hash collisions (`same fp_lo, distinct fp_hi`)
/// separate into distinct derived groups.
fn assert_derived_forced_64bit_collision(vx_ctx: &mut vortex::array::ExecutionCtx) {
    use super::{DerivedFpGroupKeys, DerivedFpRep, DictRegistry};
    use crate::storage::dictionary::derive::PrefixDelimPattern;

    let coll_slice = make_vbv_slice(
        [
            Some("http://coll-a.example/1"),
            Some("http://coll-b.example/2"),
        ],
        vx_ctx,
    );
    let mut reg = DictRegistry::default();
    let slot = reg.register(coll_slice);
    let mut dfp = DerivedFpGroupKeys::new(PrefixDelimPattern { strip_www: false });
    let (g0, new0) = dfp
        .intern_rep(
            [0xDEAD_BEEF_u64, 1],
            DerivedFpRep::DictCode { slot, code: 0 },
            &reg,
        )
        .expect("g0");
    let (g1, new1) = dfp
        .intern_rep(
            [0xDEAD_BEEF_u64, 2],
            DerivedFpRep::DictCode { slot, code: 1 },
            &reg,
        )
        .expect("g1");
    assert!(new0 && new1 && g0 != g1 && dfp.len() == 2);
}

fn build_and_assert_null_first_derived_acc(
    dict_slice: &DictValuesSlice,
    dict_len: usize,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    out_schema: &Arc<Schema>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DictGroupAccumulator {
    use crate::oracle::fused::memory::FusedReservation;

    let mut null_first_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    let mut null_first_res = FusedReservation::new("null_first_res", pool);
    let mut null_only_counter = OwnedCodeCounts::default();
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
            &null_only_counter.view(),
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
            &non_null_counter.view(),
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
    fp_entry: &crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry,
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

/// Verifies [`DerivedFingerprintTable`] prefix-delim edge cases, NULL bits,
/// and adjacent-entry fingerprint reuse.
fn assert_derived_fp_table_edges(
    raw_entries: &[Option<&str>],
    pattern: crate::storage::dictionary::derive::PrefixDelimPattern,
) {
    use crate::oracle::engine::countwalk::{
        DerivedEval, DerivedFingerprintTable, DictBindingId, ExprBindingKey,
    };
    use crate::storage::dictionary::derive::DerivedLengthMetric;
    use crate::storage::dictionary::derive::extract_prefix_delim_bytes;
    use crate::storage::dictionary::key::FingerprintKeys;

    let built = DerivedFingerprintTable::build(
        DictBindingId {
            dict_id: 1,
            part_id: 0,
            ncodes: u32::try_from(raw_entries.len()).expect("ncodes"),
        },
        ExprBindingKey::prefix_delim(b"/", 1, DerivedLengthMetric::None),
        FingerprintKeys::process(),
        |c| match raw_entries[c as usize] {
            Some(s) => {
                DerivedEval::Value(extract_prefix_delim_bytes(s.as_bytes(), pattern, true).0)
            }
            None => DerivedEval::Null,
        },
    )
    .expect("build derived key image table");
    assert!(built.is_null(6) && built.is_null(13));
    assert_eq!(built.fingerprints()[0], built.fingerprints()[3]);
    assert_eq!(built.fingerprints()[0], built.fingerprints()[14]);
    assert_ne!(built.fingerprints()[5], built.fingerprints()[7]);
    assert!(!built.is_null(10) && built.fingerprints()[11] == built.fingerprints()[12]);
}

/// Verifies that derived dictionary keys build `16 B/code` `Fp128` key
/// images in one dictionary sweep with adjacent-value fingerprint reuse,
/// delimiter edge cases, NULLs, collision resolution, and lazy
/// representative rendering without intermediary canonicalization hash
/// tables.
fn derived_one_pass_sample_entries() -> Vec<Option<&'static str>> {
    vec![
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
    ]
}

#[test]
fn derived_dictionary_keys_build_images_in_one_pass() {
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::oracle::fused::memory::FusedReservation;
    use crate::storage::dictionary::derive::PrefixDelimPattern;
    use arrow::datatypes::FieldRef;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let raw_entries = derived_one_pass_sample_entries();
    assert_derived_fp_table_edges(&raw_entries, PrefixDelimPattern { strip_www: true });
    let dict_len = raw_entries.len();
    let fp_entry = build_nullable_front_coded_entry(&raw_entries, &pool);
    let dict_slice = DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry));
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
    let mut res = FusedReservation::new("derived_one_pass", &pool);
    acc.consume_live_codes_with_reservation(
        dict_slice.clone(),
        &counter.view(),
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

    assert_derived_forced_64bit_collision(&mut vx_ctx);
    let null_first = build_and_assert_null_first_derived_acc(
        &dict_slice,
        dict_len,
        &flush_ctx,
        &out_schema,
        &pool,
    );
    assert_derived_top_k_and_radix_merge(acc, null_first, &out_schema, &pool);
    drop(res);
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

fn assert_mixed_avg_len_batch(acc: DictGroupAccumulator) {
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("cnt", DataType::Int64, false),
        Field::new("avg_len", DataType::Float64, true),
    ]));
    let batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit merged batch");
    let got = extract_key_count_avg_map(&batch);
    assert_eq!(got[&Some("alpha.example".to_owned())].0, 3);
    assert!((got[&Some("alpha.example".to_owned())].1.unwrap() - (82.0 / 3.0)).abs() < 1e-12);
    assert_eq!(got[&Some("beta.example".to_owned())], (2, Some(28.5)));
    assert_eq!(got[&Some("gamma.example".to_owned())], (2, Some(34.5)));
    assert_eq!(got[&None], (1, None));
}

#[test]
fn derived_fp_keys_mixed_dict_and_fallback_arrow_preserves_counts_and_avg_length() {
    use super::LengthMetric;
    use crate::oracle::vortex_engine::dict_eval::{NativeKernel, detect_native_kernel};
    use crate::storage::dictionary::derive::PrefixDelimPattern;
    use arrow::array::ArrayRef;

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
    acc1.consume_live_codes_with_reservation(dict_slice, &counter.view(), &flush_ctx, None)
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
    assert_mixed_avg_len_batch(acc1);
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
    fp_entry: &Arc<crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry>,
    flush_ctx: &crate::oracle::fused::dictionary::DictFlushCtx<'_>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    n: usize,
) {
    use crate::oracle::fused::memory::FusedReservation;
    use arrow::array::{Array as _, Int64Array, StringArray};
    use std::collections::HashMap;

    let aggs = vec![DictGroupAggKind::CountStar];
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let mut counter = OwnedCodeCounts::default();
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
    fp_entry.reset_resolve_metrics();
    acc.consume_live_codes_with_reservation(
        DictValuesSlice::FrontCodedFingerprints(Arc::clone(fp_entry)),
        &counter.view(),
        flush_ctx,
        Some((&mut res, 0)),
    )
    .expect("uncached front-coded flush");
    let miss_metrics = fp_entry.resolve_metrics();
    assert_eq!(miss_metrics.valid_misses, n);
    assert_eq!(miss_metrics.memo_hits, 0);
    assert_eq!(miss_metrics.scratch_constructions, 1);
    assert_eq!(miss_metrics.consumer_registrations, 1);
    assert!(miss_metrics.scratch_growths <= 1);
    assert_eq!(miss_metrics.warm_resolution_alloc_calls, 0);
    assert_eq!(miss_metrics.warm_resolution_realloc_calls, 0);
    assert_eq!(miss_metrics.warm_resolution_allocated_bytes, 0);
    assert_eq!(acc.keys().arena().slab_bytes(), 0);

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
    use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;

    const MEMO_N: usize = 1_024;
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
        let mut prime_scratch =
            crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(&compressed_entry);
        for blk in 0..32_u32 {
            prime_scratch
                .with_entry(&compressed_entry, blk * 32, |opt| {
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
    compressed_entry.reset_resolve_metrics();
    memo_acc
        .consume_live_codes_with_reservation(
            DictValuesSlice::FrontCodedFingerprints(Arc::clone(&compressed_entry)),
            &memo_counter.view(),
            flush_ctx,
            Some((&mut memo_res, 0)),
        )
        .expect("memo hit flush");
    let hit_metrics = compressed_entry.resolve_metrics();
    assert_eq!(hit_metrics.memo_hits, MEMO_N);
    assert_eq!(hit_metrics.valid_misses, 0);
    assert_eq!(compressed_entry.decoded_compressed_views(), views_before);
    assert_eq!(hit_metrics.scratch_growths, 0);
    assert_eq!(hit_metrics.memo_hit_alloc_calls, 0);
    assert_eq!(hit_metrics.memo_hit_realloc_calls, 0);
    assert_eq!(hit_metrics.memo_hit_allocated_bytes, 0);
}

fn assert_decode_and_tight_pool_refusal(
    raw_entries: &[String],
    fp_table: &[[u64; 2]],
    fp_entry: &Arc<crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry>,
    fc_arr: vortex::array::ArrayRef,
) {
    use crate::oracle::vortex_engine::german_str::{BorrowedDict, GermanStr, StrStore};
    use crate::oracle::vortex_engine::key_layout::decode_german_str_array;
    use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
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
    fp_entry.reset_resolve_metrics();
    let decoded_arr =
        decode_german_str_array(&DataType::Utf8, &german_keys, &store).expect("decode array");
    let decode_metrics = fp_entry.resolve_metrics();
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
    let mut tight_scratch =
        crate::oracle::vortex_scan::FrontCodedResolveScratch::for_entry(&tight_entry);
    let err = tight_scratch
        .with_entry(&tight_entry, 0, |_| ())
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
    use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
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
        .map(|s| crate::storage::dictionary::key::fp128_bytes(s.as_bytes()))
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
/// NULL groups, and 128-bit fingerprint identity without representative byte
/// comparisons.
#[test]
fn g4_derived_live_code_fold() {
    use super::{DerivedFpGroupKeys, DerivedFpRep, DictRegistry};
    use crate::oracle::fused::dictionary::DictFlushCtx;
    use crate::storage::dictionary::derive::PrefixDelimPattern;

    let vx_session = vortex::session::VortexSession::empty();
    let mut vx_ctx = vx_session.create_execution_ctx();
    let d0 = make_vbv_slice(
        [
            Some("https://www.büro.example/a"),
            Some("http://büro.example/b"),
            None,
        ],
        &mut vx_ctx,
    );
    let d1 = make_vbv_slice(
        [
            Some("https://東京.example/1"),
            Some("http://www.büro.example/c"),
        ],
        &mut vx_ctx,
    );
    let source_field = Arc::new(Field::new("referer", DataType::Utf8View, true));
    let key_expr = make_host_regex_expr("referer", DataType::Utf8View);
    let flush_ctx = DictFlushCtx {
        source_field: &source_field,
        key_expr: Some(&key_expr),
        work_diag: None,
        cancel: None,
    };

    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
    let c0 = make_all_valid_counter(3, &[0, 1, 2, 0]);
    let c1 = make_all_valid_counter(2, &[0, 1]);
    acc.consume_live_codes_with_reservation(d0.clone(), &c0.view(), &flush_ctx, None)
        .expect("d0");
    acc.consume_live_codes_with_reservation(d1, &c1.view(), &flush_ctx, None)
        .expect("d1");
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let batch = acc
        .emit_batch(
            &out_schema,
            &DataType::Utf8,
            AggregateOutputMode::Single,
            None,
            None,
        )
        .expect("emit");
    let counts = extract_key_count_map(&batch);
    assert_eq!(counts.get(&Some("büro.example".to_owned())), Some(&4));
    assert_eq!(counts.get(&Some("東京.example".to_owned())), Some(&1));
    assert_eq!(counts.get(&None), Some(&1));

    let mut reg = DictRegistry::default();
    let slot = reg.register(d0);
    let mut dfp = DerivedFpGroupKeys::new(PrefixDelimPattern { strip_www: true });
    let (g0, new0) = dfp
        .intern_rep([11, 22], DerivedFpRep::DictCode { slot, code: 0 }, &reg)
        .expect("g0");
    let (g1, new1) = dfp
        .intern_rep([11, 22], DerivedFpRep::DictCode { slot, code: 1 }, &reg)
        .expect("g1");
    assert!(new0 && !new1 && g0 == g1);
}

/// Builds the `REGEXP_REPLACE` host-extraction expression over column `url`.
pub(crate) fn make_prefix_regex_expr() -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    make_host_regex_expr("url", DataType::Utf8View)
}

/// Writes multi-file UTF-8 Vortex fixtures into an in-memory object store.
pub(crate) async fn write_utf8_vortex_fixture(
    files: &[&[&str]],
) -> (
    Arc<dyn object_store::ObjectStore>,
    Vec<datafusion::datasource::physical_plan::FileGroup>,
    arrow::datatypes::SchemaRef,
    vortex::session::VortexSession,
    Vec<arrow::record_batch::RecordBatch>,
) {
    use arrow::array::StringViewArray;
    use arrow::record_batch::RecordBatch;
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new(
        "url",
        DataType::Utf8View,
        true,
    )]));
    let mut file_groups = Vec::new();
    let mut batches = Vec::new();
    for (idx, rows) in files.iter().enumerate() {
        let arr = Arc::new(StringViewArray::from_iter_values(rows.iter().copied()));
        let rb = RecordBatch::try_new(Arc::clone(&schema), vec![arr]).expect("rb");
        batches.push(rb.clone());
        let vx_arr = vx_session
            .arrow()
            .from_arrow_record_batch(rb, &schema)
            .expect("vx");
        let mut buf = Vec::new();
        vx_session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write");
        let len = u64::try_from(buf.len()).expect("len");
        let path = ObjectPath::from(format!("cw_fixture_{idx}.vortex"));
        store.put(&path, buf.into()).await.expect("put");
        file_groups.push(datafusion::datasource::physical_plan::FileGroup::new(vec![
            datafusion::datasource::listing::PartitionedFile::new(path.to_string(), len),
        ]));
    }
    (store, file_groups, schema, vx_session, batches)
}

/// Execution spec tuple `(key_expr, aggs, out_schema, having)` for [`run_fused_cw_exec`].
pub(crate) type FusedCwExecSpec = (
    Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    Vec<DictGroupAggKind>,
    arrow::datatypes::SchemaRef,
    Option<super::DictHavingCountFloor>,
);

/// Executes [`FusedDictGroupExec`] over `file_groups` and returns batches plus
/// `(code_domain_rows, full_string_fallback_rows, deferred_materializations)`.
pub(crate) async fn run_fused_cw_exec(
    store: Arc<dyn object_store::ObjectStore>,
    file_groups: Vec<datafusion::datasource::physical_plan::FileGroup>,
    schema: arrow::datatypes::SchemaRef,
    vx_session: vortex::session::VortexSession,
    spec_parts: FusedCwExecSpec,
) -> (Vec<arrow::record_batch::RecordBatch>, usize, usize, usize) {
    use crate::oracle::fused::grouped_exec::{FusedDictGroupExec, FusedDictGroupSpec};
    use crate::oracle::fused::{
        CODE_DOMAIN_ROWS_METRIC, DEFERRED_MATERIALIZATIONS_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    };
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::physical_plan::{ExecutionPlan as _, collect};
    use datafusion::prelude::SessionContext;
    use vortex_datafusion::VortexSource;

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let (key_expr, aggs, out_schema, having) = spec_parts;
    let vortex_source = Arc::new(VortexSource::new(Arc::clone(&schema).into(), vx_session));
    let store_url = ObjectStoreUrl::parse("memory://cw/").expect("url");
    let file_scan_config = FileScanConfigBuilder::new(
        store_url.clone(),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(file_groups)
    .build();
    let exec = Arc::new(
        FusedDictGroupExec::from_spec(FusedDictGroupSpec {
            file_scan_config,
            vortex_source,
            source_scan_col: 0,
            source_field: Arc::new(schema.field(0).clone()),
            key_expr,
            key_output_type: DataType::Utf8,
            aggs,
            output_mode: AggregateOutputMode::Single,
            output_schema: out_schema,
            has_filter: false,
        })
        .with_having_count_floor(having),
    );
    let ctx = SessionContext::new();
    ctx.runtime_env()
        .register_object_store(store_url.as_ref(), store);
    let out = collect(
        Arc::clone(&exec) as Arc<dyn datafusion::physical_plan::ExecutionPlan>,
        ctx.task_ctx(),
    )
    .await
    .expect("exec");
    let metrics = exec.metrics().expect("metrics");
    let sum_m = |name: &str| -> usize {
        metrics
            .iter()
            .filter(|m| m.value().name() == name)
            .map(|m| m.value().as_usize())
            .sum()
    };
    (
        out,
        sum_m(CODE_DOMAIN_ROWS_METRIC),
        sum_m(FULL_STRING_FALLBACK_ROWS_METRIC),
        sum_m(DEFERRED_MATERIALIZATIONS_METRIC),
    )
}

#[tokio::test]
async fn arrow_fallback_min_text_preserves_lexical_order() {
    use super::LengthMetric;

    let rows = ["http://a/z", "http://a/a", "http://b/z", "http://b/b"];
    let (store, file_groups, schema, vx_session, _) = write_utf8_vortex_fixture(&[&rows]).await;
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Utf8, true),
        Field::new("c", DataType::Int64, false),
        Field::new("bl", DataType::Int64, true),
        Field::new("mn", DataType::Utf8, true),
    ]));
    let (got, code_rows, fallback_rows, _) = run_fused_cw_exec(
        store,
        file_groups,
        schema,
        vx_session,
        (
            Some(make_prefix_regex_expr()),
            vec![
                DictGroupAggKind::CountStar,
                DictGroupAggKind::SumLengthSameCol {
                    metric: LengthMetric::ByteLength,
                    output_type: DataType::Int64,
                },
                DictGroupAggKind::MinSameCol {
                    data_type: DataType::Utf8,
                },
            ],
            out_schema,
            None,
        ),
    )
    .await;
    assert!(fallback_rows > 0 && code_rows == 0);
    let mut mins = std::collections::BTreeMap::new();
    for b in &got {
        let ks = b.column(0).as_any().downcast_ref::<StringArray>().unwrap();
        let mns = b.column(3).as_any().downcast_ref::<StringArray>().unwrap();
        for r in 0..b.num_rows() {
            mins.insert(ks.value(r).to_owned(), mns.value(r).to_owned());
        }
    }
    assert_eq!(mins.get("a").map(String::as_str), Some("http://a/a"));
    assert_eq!(mins.get("b").map(String::as_str), Some("http://b/b"));
}
