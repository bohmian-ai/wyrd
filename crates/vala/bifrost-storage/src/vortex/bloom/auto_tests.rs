//! Revert-sensitive unit tests for P1.2a (hash reuse, deferred construction,
//! full-lifecycle staging memory bounds including finalization and large byte
//! values) and P1.2b (per-granule encoded-extent Bloom pricing).

use super::*;
use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
use vortex::array::dtype::Nullability;
use vortex::io::runtime::BlockingRuntime as _;

/// P1.2a witness: repeated dictionary entries and repeated raw strings
/// reuse cached hashes (`hashes_computed` bounded by distinct values)
/// while producing bit-identical `WAB1` Blooms and `Hll10` registers, and
/// deferred SBBF construction builds zero bitsets on rejected granules.
#[test]
fn auto_bloom_reuses_hashes_for_dict_and_repeated_strings_with_identical_output() {
    let session = crate::vortex::bifrost_session(
        vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
    );
    let mut exec = session.create_execution_ctx();
    let distinct: Vec<String> = (0..64)
        .map(|i| format!("https://example.invalid/repeated-path/segment-{i:03}/index.html"))
        .collect();
    let codes_u32: Vec<u32> = (0..AUTO_BLOOM_GRANULE_ROWS)
        .map(|i| u32::try_from((i * 17 + 3) % distinct.len()).expect("u32"))
        .collect();
    let raw_rows: Vec<&str> = codes_u32
        .iter()
        .map(|&c| distinct[c as usize].as_str())
        .collect();

    let raw_arr = VarBinViewArray::from_iter_str(raw_rows.iter().copied()).into_array();
    let dict_vals =
        VarBinViewArray::from_iter_str(distinct.iter().map(String::as_str)).into_array();
    let dict_codes = PrimitiveArray::from_iter(codes_u32).into_array();
    let dict_arr = DictArray::try_new(dict_codes, dict_vals)
        .expect("dict")
        .into_array();

    let mut acc_raw = AutoBloomAccumulator::new(BloomType::Utf8, BLOOM_V2_MAX_PACKED_BYTES);
    acc_raw.push_chunk(&raw_arr, &mut exec).expect("push raw");
    acc_raw.finish_granule();

    let mut acc_dict = AutoBloomAccumulator::new(BloomType::Utf8, BLOOM_V2_MAX_PACKED_BYTES);
    acc_dict
        .push_chunk(&dict_arr, &mut exec)
        .expect("push dict");
    acc_dict.finish_granule();

    assert!(
        acc_raw.hashes_computed <= 128,
        "raw repeated strings must reuse stack hash cache, got {} hashes",
        acc_raw.hashes_computed
    );
    assert!(
        acc_dict.hashes_computed <= 64,
        "dict chunks must hash each dictionary entry at most once, got {} hashes",
        acc_dict.hashes_computed
    );
    assert_eq!(acc_raw.file_hll, acc_dict.file_hll);

    let bloom_raw = acc_raw
        .finish(&[250_000])
        .expect("finish raw bloom")
        .expect("bloom admitted");
    let bloom_dict = acc_dict
        .finish(&[250_000])
        .expect("finish dict bloom")
        .expect("bloom admitted");
    assert_eq!(
        bloom_raw.segment_bytes.as_slice(),
        bloom_dict.segment_bytes.as_slice()
    );
    assert_eq!(bloom_raw.bitsets_built, 1);

    // Verify in-place `write_sbbf_bitset_from_hashes` matches reference `Sbbf`.
    let mut ref_sbbf = Sbbf::new_with_num_of_bytes(bloom_raw.block_bytes);
    let mut hashes = Vec::with_capacity(distinct.len());
    for s in &distinct {
        ref_sbbf.insert(&s.as_str());
        hashes.push(XxHash64::oneshot(0, s.as_bytes()));
    }
    let built = sbbf_bitset_from_hashes(&hashes, bloom_raw.block_bytes).expect("direct bitset");
    let mut expected_bytes = Vec::new();
    ref_sbbf
        .write_bitset(&mut expected_bytes)
        .expect("write_bitset");
    assert_eq!(built, expected_bytes);

    // Deferred construction proof: a high-NDV granule (4,096 distinct values,
    // own_bytes >= 8 KiB) with tiny encoded extent (2,000 B) is rejected by
    // the cost model and constructs ZERO SBBF bitsets.
    let high_ndv_arr = PrimitiveArray::from_iter(
        (0..AUTO_BLOOM_GRANULE_ROWS).map(|i| i64::try_from((i * 1_009) % 4_096).expect("i64")),
    )
    .into_array();
    let mut acc_reject = AutoBloomAccumulator::new(BloomType::Int64, BLOOM_V2_MAX_PACKED_BYTES);
    acc_reject
        .push_chunk(&high_ndv_arr, &mut exec)
        .expect("push high ndv");
    assert_eq!(
        acc_reject.bitsets_built, 0,
        "finish_granule must defer SBBF bitset construction until admission"
    );
    assert!(
        acc_reject.finish(&[2_000]).expect("finish").is_none(),
        "high-NDV tiny-extent granule must reject Bloom without constructing bitsets"
    );
}

/// P1.2a witness: peak staging memory stays within `max_packed_bytes` across
/// ingestion, sparse large dictionaries, giant byte strings (`LastGranuleValue::Bytes`),
/// and winning finalization (where staged hashes and the packed WAB1 output are
/// simultaneously live).
#[test]
fn auto_bloom_bounds_peak_live_memory_through_finalization_and_large_bytes() {
    let session = crate::vortex::bifrost_session(
        vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
    );
    let mut exec = session.create_execution_ctx();

    // 1. Constrained staging budget + large sparsely referenced dictionary
    //    (20,000 entries, only 8 codes referenced): stack code cache keeps
    //    hashes_computed <= 8, preserves exact HLL, admits the Bloom, and keeps
    //    peak staging <= budget through winning finalization!
    let huge_dict_vals: Vec<String> = (0..20_000).map(|i| format!("val-{i:05}")).collect();
    let sparse_codes: Vec<u32> = (0..AUTO_BLOOM_GRANULE_ROWS)
        .map(|i| u32::try_from((i * 7 % 8) * 1_999).expect("u32"))
        .collect();
    let huge_dict = DictArray::try_new(
        PrimitiveArray::from_iter(sparse_codes).into_array(),
        VarBinViewArray::from_iter_str(huge_dict_vals.iter().map(String::as_str)).into_array(),
    )
    .expect("sparse dict")
    .into_array();
    let full_chunk_budget = 80 * 1024;
    let mut acc_win = AutoBloomAccumulator::new(BloomType::Utf8, full_chunk_budget);
    acc_win.push_chunk(&huge_dict, &mut exec).expect("push");
    assert!(
        acc_win.hashes_computed <= 8,
        "sparse dict must reuse stack code cache, got {} hashes",
        acc_win.hashes_computed
    );
    assert!(acc_win.file_hll.estimate() >= 6 && acc_win.file_hll.estimate() <= 10);
    let finished = acc_win
        .finish(&[250_000])
        .expect("finish")
        .expect("sparse dict candidate admitted");
    assert_eq!(finished.bitsets_built, 1);
    assert!(
        finished.peak_staging_bytes <= full_chunk_budget,
        "peak staging through finalization {} exceeded budget {full_chunk_budget}",
        finished.peak_staging_bytes
    );

    // 2. Finalization peak check refuses admission when `armed_staged_bytes + raw_len`
    //    exceeds `max_packed_bytes` even if `raw_len` alone fits: 100 unique
    //    hashes stage 800 B (fits in 900 B) and `raw_len` (>= 157 B) fits alone,
    //    but combined simultaneous live bytes >= 957 B > 900 B.
    let mut acc_over = AutoBloomAccumulator::new(BloomType::Int64, 900);
    let hundred_vals = PrimitiveArray::from_iter(
        (0..AUTO_BLOOM_GRANULE_ROWS).map(|i| i64::try_from((i * 13) % 100).expect("i64")),
    )
    .into_array();
    let small_chunk = hundred_vals.slice(0..100).expect("slice 100");
    acc_over
        .push_chunk(&small_chunk, &mut exec)
        .expect("push 100");
    assert!(!acc_over.budget_exceeded);
    assert!(
        acc_over.finish(&[250_000]).expect("finish").is_none(),
        "finish() must reject when armed_staged_bytes + raw_len exceeds max_packed_bytes"
    );

    // 3. Giant byte string cannot allocate `LastGranuleValue::Bytes` outside
    //    `max_packed_bytes`, and ascending replacement (220 B -> 300 B under
    //    512 B budget) drops the old buffer BEFORE allocating its replacement.
    let giant = "x".repeat(8_192);
    let giant_arr =
        VarBinViewArray::from_iter_str([giant.as_str(), "a", giant.as_str()]).into_array();
    let tiny_budget = 512_usize;
    let mut acc_giant = AutoBloomAccumulator::new(BloomType::Utf8, tiny_budget);
    acc_giant
        .push_chunk(&giant_arr, &mut exec)
        .expect("push giant");
    assert!(
        acc_giant.peak_staging_bytes <= tiny_budget,
        "LastGranuleValue::Bytes peak {} exceeded budget {tiny_budget}",
        acc_giant.peak_staging_bytes
    );
    assert!(
        acc_giant.cur_last.is_none(),
        "oversized LastGranuleValue::Bytes must not stay retained"
    );

    let s220 = format!("a{}", "m".repeat(219));
    let s300 = format!("b{}", "n".repeat(299));
    let asc_arr = VarBinViewArray::from_iter_str([s220.as_str(), s300.as_str()]).into_array();
    let mut acc_asc = AutoBloomAccumulator::new(BloomType::Utf8, 512);
    acc_asc
        .push_chunk(&asc_arr, &mut exec)
        .expect("push ascending 220 -> 300");
    assert!(
        acc_asc.peak_staging_bytes <= 512,
        "ascending replacement peak {} exceeded 512 B (early drop of old cur_last required)",
        acc_asc.peak_staging_bytes
    );
    assert_eq!(acc_asc.last_bytes_capacity(), 300);

    // 4. First hash insertion into empty `staged_hashes` governs actual `Vec<u64>`
    //    backing capacity (never silently jumping to 4 elements / 32 B when
    //    only 12 B remain under `max_packed_bytes`).
    let s500 = "p".repeat(500);
    let arr500 = VarBinViewArray::from_iter_str([s500.as_str()]).into_array();
    let mut acc_500 = AutoBloomAccumulator::new(BloomType::Utf8, 512);
    acc_500.push_chunk(&arr500, &mut exec).expect("push 500 B");
    assert!(!acc_500.budget_exceeded);
    assert_eq!(acc_500.staged_hashes.capacity(), 1);
    let actual_500_live = acc_500.last_bytes_capacity().saturating_add(
        acc_500
            .staged_hashes
            .capacity()
            .saturating_mul(size_of::<u64>()),
    );
    assert!(
        actual_500_live <= 512,
        "actual Vec capacity live bytes {actual_500_live} exceeded 512 B"
    );

    let s508 = "q".repeat(508);
    let arr508 = VarBinViewArray::from_iter_str([s508.as_str()]).into_array();
    let mut acc_508 = AutoBloomAccumulator::new(BloomType::Utf8, 512);
    acc_508.push_chunk(&arr508, &mut exec).expect("push 508 B");
    assert!(acc_508.budget_exceeded);
    assert_eq!(acc_508.staged_hashes.capacity(), 0);
}

/// P1.2a witness: final Zstd compression overlap uses Vortex's canonical
/// `zstd_wrap_segment_peak_bytes` (64 KiB blocks, `compress_bound` output
/// capacity, offset-table Vec, and caller `raw_buf` live simultaneously):
/// skips wrapping at `peak - 1` and wraps cleanly at `peak`.
#[test]
fn auto_bloom_governs_final_zstd_wrap_simultaneous_peak() {
    let session = crate::vortex::bifrost_session(
        vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
    );
    let mut exec = session.create_execution_ctx();
    let low_trans = PrimitiveArray::from_iter((0..AUTO_BLOOM_GRANULE_ROWS).map(|i| {
        if (i / 2_048).is_multiple_of(2) {
            10_i64
        } else {
            20_i64
        }
    }))
    .into_array();
    let lane_bytes = [250_000_u64; 8];

    // Measure exact raw_len and canonical Vortex WZB1 simultaneous peak bound.
    let mut probe = AutoBloomAccumulator::new(BloomType::Int64, BLOOM_V2_MAX_PACKED_BYTES);
    for _ in 0..8 {
        probe.push_chunk(&low_trans, &mut exec).expect("push probe");
    }
    let fin_probe = probe
        .finish(&lane_bytes)
        .expect("finish probe")
        .expect("admitted probe");
    let raw_len = fin_probe.uncompressed_len;
    let exact_zstd_peak = zstd_wrap_segment_peak_bytes(raw_len);
    assert!(exact_zstd_peak > raw_len * 2);

    // Budget = `exact_zstd_peak - 1`: admits unpacked Bloom but skips Zstd wrap.
    let mut acc_zstd_skip = AutoBloomAccumulator::new(BloomType::Int64, exact_zstd_peak - 1);
    let mut acc_zstd_wrap = AutoBloomAccumulator::new(BloomType::Int64, exact_zstd_peak);
    for _ in 0..8 {
        acc_zstd_skip
            .push_chunk(&low_trans, &mut exec)
            .expect("push skip");
        acc_zstd_wrap
            .push_chunk(&low_trans, &mut exec)
            .expect("push wrap");
    }
    let fin_skip = acc_zstd_skip
        .finish(&lane_bytes)
        .expect("finish skip")
        .expect("admitted without zstd");
    assert!(
        fin_skip.zstd_uncompressed_len.is_none(),
        "zstd wrap must be skipped when canonical peak {exact_zstd_peak} exceeds budget"
    );
    assert!(fin_skip.peak_staging_bytes < exact_zstd_peak);

    // Budget = `exact_zstd_peak`: wraps successfully and records canonical peak.
    let fin_wrap = acc_zstd_wrap
        .finish(&lane_bytes)
        .expect("finish wrap")
        .expect("admitted with zstd");
    assert_eq!(
        fin_wrap.zstd_uncompressed_len,
        Some(raw_len as u64),
        "admitted budget equal to canonical peak must actually Zstd-wrap the payload"
    );
    assert_eq!(fin_wrap.peak_staging_bytes, exact_zstd_peak);
}

/// P1.2a witness: single-loop sketch fusion traverses every row and reads every
/// dictionary code strictly ONCE (even during the 32,768-row reservoir fill!).
#[test]
fn auto_bloom_single_loop_fusion_visits_each_row_and_dict_code_once() {
    let session = crate::vortex::bifrost_session(
        vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
    );
    let mut exec = session.create_execution_ctx();
    let n = 16_384_usize;
    let ints =
        PrimitiveArray::from_iter((0..n).map(|i| i64::try_from((i * 13) % 500).expect("i64")))
            .into_array();
    let mut acc_int = AutoBloomAccumulator::new_with_column(
        BloomType::Int64,
        BLOOM_V2_MAX_PACKED_BYTES,
        Some("i".to_owned()),
    );
    acc_int.push_chunk(&ints, &mut exec).expect("push ints");
    assert_eq!(
        acc_int.row_visits, n as u64,
        "integer loop must visit each row once across Bloom/HLL and reservoir fill"
    );
    let summary_int = acc_int.sketch_feeder.take().expect("feeder").finish();
    assert_eq!(summary_int.total_rows, n as u64);
    assert_eq!(summary_int.ndv, 500);

    let dict_vals: Vec<String> = (0..32).map(|i| format!("dict-val-{i:02}")).collect();
    let dict_codes: Vec<u32> = (0..n)
        .map(|i| u32::try_from(i % 32).expect("u32"))
        .collect();
    let dict_arr = DictArray::try_new(
        PrimitiveArray::from_iter(dict_codes).into_array(),
        VarBinViewArray::from_iter_str(dict_vals.iter().map(String::as_str)).into_array(),
    )
    .expect("dict")
    .into_array();
    let mut acc_dict = AutoBloomAccumulator::new_with_column(
        BloomType::Utf8,
        BLOOM_V2_MAX_PACKED_BYTES,
        Some("d".to_owned()),
    );
    acc_dict
        .push_chunk(&dict_arr, &mut exec)
        .expect("push dict");
    assert_eq!(
        acc_dict.row_visits, n as u64,
        "dict loop must visit each row once across Bloom/HLL and reservoir fill"
    );
    assert_eq!(
        acc_dict.dict_code_reads, n as u64,
        "dict loop must read each code once across Bloom/HLL and reservoir fill"
    );
    let summary_dict = acc_dict.sketch_feeder.take().expect("feeder").finish();
    assert_eq!(summary_dict.total_rows, n as u64);
    assert_eq!(summary_dict.ndv, 32);
}

/// P1.2a witness: nullable dictionary values, nullable codes, and both
/// together are resolved inline inside the single code loop (zero
/// `dict.as_ref().validity()` gather pass) with exact Arrow reference parity.
///
/// Uses an independent Vortex execute-parent kernel on `(Dict, Primitive)`
/// calibrated against a direct `dict_arr.validity()?.execute_mask(...)` call
/// so reintroducing any Vortex validity gather immediately fails this test.
#[test]
fn auto_bloom_nullable_dict_single_loop_matches_arrow_reference() {
    use std::cell::Cell;
    use vortex::array::VTable as _;
    use vortex::array::arrays::{Dict, Primitive};
    use vortex::array::optimizer::kernels::ArrayKernelsExt as _;
    use vortex::array::scalar_fn::ScalarFnVTable as _;
    use vortex::array::scalar_fn::builtin::fill_null::FillNull;

    thread_local! {
        static DICT_GATHER_EXECS: Cell<usize> = const { Cell::new(0) };
    }

    let session = crate::vortex::bifrost_session(
        vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
    );
    let count_dict_exec: vortex::array::optimizer::kernels::ExecuteParentFn =
        |_child, _parent, _child_idx, _ctx| {
            DICT_GATHER_EXECS.with(|c| c.set(c.get() + 1));
            Ok(None)
        };
    session
        .kernels()
        .register_execute_parent(Dict.id(), Primitive.id(), &[count_dict_exec]);
    session
        .kernels()
        .register_execute_parent(Dict.id(), FillNull.id(), &[count_dict_exec]);
    let mut exec = session.create_execution_ctx();
    let cases = [
        ("nullable_values", false, true),
        ("nullable_codes", true, false),
        ("nullable_both", true, true),
    ];
    for (label, null_codes, null_vals) in cases {
        assert_nullable_dict_single_loop_case(
            label,
            null_codes,
            null_vals,
            &mut exec,
            &|| DICT_GATHER_EXECS.with(|c| c.set(0)),
            &|| DICT_GATHER_EXECS.with(Cell::get),
        );
    }
}

fn assert_nullable_dict_single_loop_case(
    label: &str,
    null_codes: bool,
    null_vals: bool,
    exec: &mut ExecutionCtx,
    reset_execs: &dyn Fn(),
    read_execs: &dyn Fn() -> usize,
) {
    let n = 16_384_usize;
    let codes_opt: Vec<Option<u32>> = (0..n)
        .map(|i| {
            if null_codes && i.is_multiple_of(5) {
                None
            } else {
                Some(u32::try_from(i % 32).expect("u32"))
            }
        })
        .collect();
    let vals_opt: Vec<Option<String>> = (0..32)
        .map(|i| {
            if null_vals && i % 4 == 0 {
                None
            } else {
                Some(format!("dict-val-{i:02}"))
            }
        })
        .collect();
    let codes_arr = if null_codes {
        PrimitiveArray::from_option_iter(codes_opt.iter().copied()).into_array()
    } else {
        PrimitiveArray::from_iter(codes_opt.iter().map(|c| c.expect("valid code"))).into_array()
    };
    let vals_arr = if null_vals {
        VarBinViewArray::from_iter_nullable_str(vals_opt.iter().map(|v| v.as_deref())).into_array()
    } else {
        VarBinViewArray::from_iter_str(vals_opt.iter().map(|v| v.as_deref().expect("valid")))
            .into_array()
    };
    let dict_arr = DictArray::try_new(codes_arr, vals_arr)
        .expect("nullable dict")
        .into_array();

    // Self-calibration: prove our Vortex kernel observes the gather when
    // `dict_arr.validity()?.execute_mask(...)` is invoked on nullable values.
    if null_vals {
        reset_execs();
        let _ = dict_arr
            .validity()
            .expect("validity")
            .execute_mask(n, exec)
            .expect("execute_mask");
        assert!(
            read_execs() > 0,
            "{label}: independent kernel must fire on Dict::validity().execute_mask()"
        );
    }

    let expected_codes_non_null = codes_opt.iter().filter(|c| c.is_some()).count() as u64;
    let arrow_vals: Vec<Option<&str>> = codes_opt
        .iter()
        .map(|c| c.and_then(|idx| vals_opt[idx as usize].as_deref()))
        .collect();
    let expected_non_null = arrow_vals.iter().filter(|v| v.is_some()).count() as u64;
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new(label, arrow::datatypes::DataType::Utf8, true),
    ]));
    let batch = arrow::array::RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(arrow::array::StringArray::from(arrow_vals))],
    )
    .expect("arrow batch");
    let mut ref_sketches = crate::vortex::col_stats::TableColumnSketches::new(&schema);
    ref_sketches.observe_batch(&batch);
    let expected_summary = ref_sketches
        .summaries()
        .into_iter()
        .next()
        .expect("ref summary");

    let mut acc = AutoBloomAccumulator::new_with_column(
        BloomType::Utf8,
        BLOOM_V2_MAX_PACKED_BYTES,
        Some(label.to_owned()),
    );
    reset_execs();
    acc.push_chunk(&dict_arr, exec).expect("push nullable dict");
    assert_eq!(
        read_execs(),
        0,
        "{label}: push_dict_chunk must perform zero Vortex Dict gather executions"
    );
    acc.finish_granule();
    assert_eq!(acc.row_visits, n as u64, "{label}: row visits");
    assert_eq!(
        acc.dict_code_reads, expected_codes_non_null,
        "{label}: dict_code_reads must equal non-null code count"
    );
    assert_eq!(acc.total_non_null, expected_non_null, "{label}: non-nulls");
    let got_summary = acc.sketch_feeder.take().expect("feeder").finish();
    assert_eq!(
        got_summary, expected_summary,
        "{label}: fused nullable dict sketch must match Arrow reference exactly"
    );
}

/// P1.2b witness: production `stored_lane_granule_bytes_for_layout`
/// reconciles 100% of stored WZB1 bytes (including header/offset tables)
/// across real `Flat` layouts and drives divergent per-granule admission.
#[test]
fn auto_bloom_prices_granules_by_actual_encoded_extents() {
    let b0 = vec![0x11_u8; 65_536];
    let mut b1 = Vec::with_capacity(65_536);
    let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
    for _ in 0..8_192 {
        rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        b1.extend_from_slice(&rng.to_le_bytes());
    }
    let bufs = [ByteBuffer::from(b0), ByteBuffer::from(b1)];
    let bounds = [65_536, 131_072];
    let (wrapped, _) =
        vortex::layout::layouts::flat::zstd_wrap_segment_with_bounds(&bufs, &bounds, None)
            .expect("wrap")
            .expect("wraps");
    let total_wrapped = wrapped.len() as u64;
    let extent = parse_written_segment_extent(std::slice::from_ref(&wrapped));

    let seg_id = SegmentId::from(0_u32);
    let flat = vortex::layout::layouts::flat::FlatLayout::new(
        (AUTO_BLOOM_GRANULE_ROWS * 2) as u64,
        vortex::array::dtype::DType::Primitive(
            vortex::array::dtype::PType::I64,
            Nullability::NonNullable,
        ),
        seg_id,
        vortex::session::registry::ReadContext::new(Arc::from([])),
    )
    .into_layout();
    let mut extents = HashMap::new();
    extents.insert(seg_id, extent);
    let attributed = stored_lane_granule_bytes_for_layout(
        &flat,
        &extents,
        &[AUTO_BLOOM_GRANULE_ROWS, AUTO_BLOOM_GRANULE_ROWS],
    )
    .expect("layout attribution");

    assert_eq!(attributed.len(), 2);
    assert_eq!(
        attributed.iter().sum::<u64>(),
        total_wrapped,
        "attributed per-granule bytes must reconcile 100% of stored WZB1 bytes including header"
    );
    assert!(
        attributed[1] > attributed[0] * 10,
        "high-entropy granule ({}) must be priced far larger than constant granule ({})",
        attributed[1],
        attributed[0]
    );

    let candidates = vec![
        Some(AutoBloomCandidate {
            ndv: 2_000,
            own_bytes: own_sbbf_bytes(2_000),
            lane_bytes: attributed[0],
        }),
        Some(AutoBloomCandidate {
            ndv: 2_000,
            own_bytes: own_sbbf_bytes(2_000),
            lane_bytes: attributed[1],
        }),
    ];
    let (_, armed) = choose_auto_bloom_block_size(&candidates, AUTO_BLOOM_HEADER_BYTES + 1)
        .expect("high-entropy granule wins");
    assert_eq!(armed, vec![false, true]);
}
