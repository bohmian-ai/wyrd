//! Regression witnesses for T3.1–T3.5:
//! - Automatic cost-based per-granule Equality Blooms (`wyrd.auto_bloom.v1`)
//! - Mergeable dense HLL-10 NDV sketches in independently addressable `wyrd.ndv.v1`
//!   segments (`WHL2`) paired with the compact `wyrd.col_stats_dir.v2` directory
//! - Successor edition `WYRD_2026_12_1` (`wyrd.byte_for.v1`, `wyrd.dict.v2`,
//!   `wyrd.verbatim_len.v1`, zero Pco, zero manual Blooms, 100% physical census
//!   reconciliation).

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use arrow::array::{
    ArrayRef as ArrowArrayRef, BooleanArray, Float64Array, Int32Array, Int64Array, StringArray,
    UInt16Array,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use vortex::array::buffer::BufferHandle;
use vortex::array::stream::ArrayStreamExt;
use vortex::buffer::{Alignment, ByteBuffer};
use vortex::error::VortexResult;
use vortex::expr::{and, eq, get_item, lit, or, root};
use vortex::file::{OpenOptionsSessionExt, VortexFile};
use vortex::functions::expr::list_contains;
use vortex::io::VortexReadAt;
use vortex::io::runtime::BlockingRuntime;
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::layout::VTable;
use vortex::layout::layouts::dict::{IndexedDict, VerbatimWithLengths};
use vortex::layout::layouts::flat::Flat;
use wyrd_spec::DataTenantId;

use super::bloom::WyrdAutoBloom;
use super::bloom::auto::{
    AUTO_BLOOM_GRANULE_ROWS, AutoBloomCandidate, choose_auto_bloom_block_size, own_sbbf_bytes,
};
use super::census::census_vortex_buffer;
use super::edition::{CURRENT_WYRD_EDITION, WYRD_2026_12_1};
use super::evidence::{
    auto_bloom_columns, bloom_columns, merged_column_ndv_from_hll, read_column_stats_dir,
};
use super::hll::{
    FieldHllIdentity, HLL_ALGO_DENSE, HLL_HASH_XXH64_V1, HLL_PRECISION, Hll10, KEY_COL_STATS_DIR,
    decode_field_hll_segment, encode_field_hll_segment, merge_decoded_field_hlls,
};
use super::ndv::find_column_ndv_data;
use super::{
    BifrostVortexWriter, VortexCompressionPreset, VortexSeal, VortexWriterOptions, bifrost_session,
};
use crate::tables::fields::PARQUET_FIELD_ID;

fn field_with_id(name: &str, dt: DataType, nullable: bool, id: i32) -> Field {
    let mut meta = HashMap::new();
    meta.insert(PARQUET_FIELD_ID.to_owned(), id.to_string());
    Field::new(name, dt, nullable).with_metadata(meta)
}

fn lcg_next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
    *state
}

fn write_two_layer(
    batch: &RecordBatch,
    declared_blooms: &[String],
    tenant: DataTenantId,
) -> Vec<u8> {
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        "parity-test-obj",
        VortexWriterOptions {
            bloom_columns: declared_blooms,
            two_layer_compact: true,
            compression_preset: Some(VortexCompressionPreset::Balanced),
            ..VortexWriterOptions::default()
        },
    )
    .expect("writer opens");
    writer.write(batch).expect("batch writes");
    writer.finish(tenant, None).expect("writer seals").2
}

fn auto_bloom_fixture_batch() -> RecordBatch {
    let rows = AUTO_BLOOM_GRANULE_ROWS * 2;
    let schema = Arc::new(Schema::new(vec![
        field_with_id("renamed_key", DataType::Int64, true, 101),
        field_with_id("sorted_ts", DataType::Int64, false, 102),
        field_with_id("const_col", DataType::Int32, false, 103),
        field_with_id("all_null_col", DataType::Utf8, true, 104),
        field_with_id("declared_col", DataType::Int64, false, 105),
    ]));
    let mut rng = 0x1234_5678_9ABC_DEF0_u64;
    let mut key_vals = Vec::with_capacity(rows);
    for r in 0..rows {
        if r % 97 == 0 {
            key_vals.push(None);
        } else {
            let bucket = (lcg_next(&mut rng) % 64).cast_signed();
            key_vals.push(Some(bucket * 10_000));
        }
    }
    let rows_i64 = i64::try_from(rows).expect("rows fits i64");
    let sorted_ts: Vec<i64> = (0..rows_i64).collect();
    let const_col = vec![42_i32; rows];
    let all_null: Vec<Option<&str>> = vec![None; rows];
    let declared_vals: Vec<i64> = (0..rows)
        .map(|_| (lcg_next(&mut rng) % 128).cast_signed() * 100)
        .collect();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(key_vals)) as ArrowArrayRef,
            Arc::new(Int64Array::from(sorted_ts)),
            Arc::new(Int32Array::from(const_col)),
            Arc::new(StringArray::from(all_null)),
            Arc::new(Int64Array::from(declared_vals)),
        ],
    )
    .expect("batch")
}

async fn assert_auto_bloom_queries(file: &VortexFile) {
    let absent_filter = eq(get_item("renamed_key", root()), lit(500_001_i64))
        .bind(file.dtype())
        .expect("bind");
    let absent_out = file
        .scan()
        .expect("scan")
        .with_filter(absent_filter)
        .into_array_stream()
        .expect("stream")
        .read_all()
        .await
        .expect("read");
    assert!(absent_out.is_empty());

    let present_filter = eq(get_item("renamed_key", root()), lit(20_000_i64))
        .bind(file.dtype())
        .expect("bind");
    let present_out = file
        .scan()
        .expect("scan")
        .with_filter(present_filter)
        .into_array_stream()
        .expect("stream")
        .read_all()
        .await
        .expect("read");
    assert!(!present_out.is_empty());

    let in_and_or = or(
        and(
            eq(get_item("renamed_key", root()), lit(20_000_i64)),
            eq(get_item("const_col", root()), lit(42_i32)),
        ),
        list_contains(
            lit(vortex::array::scalar::Scalar::list(
                Arc::new(vortex::dtype::DType::Primitive(
                    vortex::dtype::PType::I64,
                    vortex::dtype::Nullability::NonNullable,
                )),
                vec![
                    vortex::array::scalar::Scalar::from(500_001_i64),
                    vortex::array::scalar::Scalar::from(500_002_i64),
                ],
                vortex::dtype::Nullability::NonNullable,
            )),
            get_item("renamed_key", root()),
        ),
    )
    .bind(file.dtype())
    .expect("bind");
    let combo_out = file
        .scan()
        .expect("scan")
        .with_filter(in_and_or)
        .into_array_stream()
        .expect("stream")
        .read_all()
        .await
        .expect("read");
    assert_eq!(combo_out.len(), present_out.len());
}

/// Witness 1 + 2 + 5: Zero declared Blooms arms `wyrd.auto_bloom.v1` on
/// unsorted medium-cardinality granules, suppresses sorted/constant/all-null
/// granules, prunes absent in-range literals, and keeps declared vs automatic
/// coverage strictly disjoint.
#[test]
fn witness_auto_bloom_arming_suppression_pruning_and_declared_precedence() {
    let batch = auto_bloom_fixture_batch();
    let tenant = DataTenantId::new_v7();
    let bytes_auto_only = write_two_layer(&batch, &[], tenant);
    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let file_auto = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes_auto_only))
        .expect("open");
    assert!(bloom_columns(file_auto.footer()).is_empty());
    let auto_cols = auto_bloom_columns(file_auto.footer());
    assert!(auto_cols.contains("renamed_key"));
    assert!(!auto_cols.contains("sorted_ts"));
    assert!(!auto_cols.contains("const_col"));
    assert!(!auto_cols.contains("all_null_col"));

    runtime.block_on(assert_auto_bloom_queries(&file_auto));

    let bytes_mixed = write_two_layer(&batch, &["declared_col".to_owned()], tenant);
    let file_mixed = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes_mixed))
        .expect("open");
    let decl_set = bloom_columns(file_mixed.footer());
    let auto_set = auto_bloom_columns(file_mixed.footer());
    assert!(decl_set.contains("declared_col"));
    assert!(!auto_set.contains("declared_col"));
    assert!(auto_set.contains("renamed_key"));
    assert!(decl_set.is_disjoint(&auto_set));
}

/// Witness 2 (unit cost model): verifies exact cost-based admission and
/// rejection across low-NDV, medium-NDV, and near-unique 8B granules.
#[test]
fn witness_auto_bloom_cost_model_admits_winners_and_rejects_near_unique() {
    let low = AutoBloomCandidate {
        ndv: 32,
        own_bytes: own_sbbf_bytes(32),
        lane_bytes: 65_536,
    };
    let near_unique = AutoBloomCandidate {
        ndv: 8_192,
        own_bytes: own_sbbf_bytes(8_192),
        lane_bytes: 65_536,
    };
    assert!(
        choose_auto_bloom_block_size(&[Some(near_unique), Some(near_unique)], 24).is_none(),
        "near-unique 8B granules must be rejected by cost model"
    );
    let (block_bytes, armed) =
        choose_auto_bloom_block_size(&[Some(low), None, Some(near_unique)], 24)
            .expect("mixed granules must elect low-NDV winner");
    assert_eq!(block_bytes, 64);
    assert_eq!(armed, vec![true, false, false]);
}

fn hll_fixture_batch(schema: &Arc<Schema>, disjoint_base: i64) -> RecordBatch {
    let n = 40_000_usize;
    let n_i64 = i64::try_from(n).expect("n fits i64");
    let overlap: Vec<i64> = (0..n_i64).map(|i| i % 5_000).collect();
    let disjoint: Vec<i64> = (0..n_i64).map(|i| disjoint_base + (i % 5_000)).collect();
    let floats: Vec<Option<f64>> = (0..n)
        .map(|i| match i % 4 {
            0 => Some(-0.0_f64),
            1 => Some(0.0_f64),
            2 => Some(f64::NAN),
            _ => None,
        })
        .collect();
    let strs: Vec<String> = (0..n).map(|i| format!("str-{}", i % 200)).collect();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(overlap)) as ArrowArrayRef,
            Arc::new(Int64Array::from(disjoint)),
            Arc::new(Float64Array::from(floats)),
            Arc::new(StringArray::from(strs)),
        ],
    )
    .expect("batch")
}

/// Witness 4 + 6: Mergeable HLL-10 NDV sketches across overlapping and disjoint
/// files, canonical floats (-0.0 == +0.0, NaN), incompatible union rejection,
/// and lazy per-field metadata open.
#[test]
fn witness_hll10_register_merge_canonical_floats_and_lazy_metadata_reads() {
    let schema = Arc::new(Schema::new(vec![
        field_with_id("overlap_id", DataType::Int64, false, 1),
        field_with_id("disjoint_id", DataType::Int64, false, 2),
        field_with_id("float_col", DataType::Float64, true, 3),
        field_with_id("unrelated_str", DataType::Utf8, false, 4),
    ]));
    let tenant = DataTenantId::new_v7();
    let bytes_a = write_two_layer(&hll_fixture_batch(&schema, 0), &[], tenant);
    let bytes_b = write_two_layer(&hll_fixture_batch(&schema, 100_000), &[], tenant);

    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let file_a = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes_a))
        .expect("open a");
    let file_b = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes_b))
        .expect("open b");

    assert!(file_a.metadata_segment(KEY_COL_STATS_DIR).is_some());
    assert_eq!(file_a.metadata_segments().count(), 4);
    assert!(VortexSeal::read(&file_a, tenant).is_ok());
    assert_eq!(read_column_stats_dir(&file_a).expect("WCD2").len(), 4);

    runtime.block_on(async {
        let merged_overlap = merged_column_ndv_from_hll(&[&file_a, &file_b], "overlap_id")
            .await
            .expect("hll io")
            .expect("merged overlap");
        assert!((4_000..=6_000).contains(&merged_overlap.summary.ndv));
        let merged_disjoint = merged_column_ndv_from_hll(&[&file_a, &file_b], "disjoint_id")
            .await
            .expect("hll io")
            .expect("merged disjoint");
        assert!((8_500..=11_500).contains(&merged_disjoint.summary.ndv));
        let merged_float = merged_column_ndv_from_hll(&[&file_a, &file_b], "float_col")
            .await
            .expect("hll io")
            .expect("merged float");
        assert_eq!(merged_float.summary.ndv, 2);

        // Verify production async multi-file statistics API unions HLL registers.
        let prod_stats = super::evidence::exact_vortex_statistics_and_top_q16_from_files_async(
            &schema,
            &[(&file_a, &schema), (&file_b, &schema)],
        )
        .await
        .expect("prod hll io")
        .expect("prod stats");
        assert!(matches!(
            prod_stats.0.column_statistics[1].distinct_count,
            datafusion::common::stats::Precision::Inexact(n) if (8_500..=11_500).contains(&n)
        ));
    });

    let id1 = FieldHllIdentity {
        algo: HLL_ALGO_DENSE,
        precision: HLL_PRECISION,
        hash_id: HLL_HASH_XXH64_V1,
        type_tag: 5,
        field_id: 1,
    };
    let id2 = FieldHllIdentity {
        type_tag: 19,
        ..id1.clone()
    };
    let mut hll = Hll10::new();
    hll.observe_hash(0xDEAD_BEEF_CAFE_BABE);
    let (b1, u1) = encode_field_hll_segment(&id1, 10, 10, &hll).expect("encode 1");
    let (b2, u2) = encode_field_hll_segment(&id2, 10, 10, &hll).expect("encode 2");
    let d1 = decode_field_hll_segment(b1.as_slice(), u1).expect("decode 1");
    let d2 = decode_field_hll_segment(b2.as_slice(), u2).expect("decode 2");
    assert!(merge_decoded_field_hlls(&[d1.clone(), d2]).is_none());
    assert_eq!(merge_decoded_field_hlls(&[d1.clone(), d1]), Some(hll));

    // Register values > HLL_MAX_RANK (55) must be rejected on decode.
    let mut bad_regs = [0_u8; super::hll::HLL_REGISTERS];
    bad_regs[17] = super::hll::HLL_MAX_RANK + 1;
    assert!(Hll10::try_from_registers(bad_regs).is_none());
    let mut raw_whl2 = Vec::with_capacity(32 + super::hll::HLL_REGISTERS);
    raw_whl2.extend_from_slice(b"WHL2");
    raw_whl2.extend_from_slice(&[HLL_ALGO_DENSE, HLL_PRECISION, HLL_HASH_XXH64_V1, 5]);
    raw_whl2.extend_from_slice(&1_i32.to_le_bytes());
    raw_whl2.extend_from_slice(&10_u64.to_le_bytes());
    raw_whl2.extend_from_slice(&10_u64.to_le_bytes());
    raw_whl2.extend_from_slice(&1024_u32.to_le_bytes());
    raw_whl2.extend_from_slice(&bad_regs);
    assert!(decode_field_hll_segment(&raw_whl2, 0).is_none());
}

/// Test segment source mimicking cache-only / metadata-only optional misses.
struct UnavailableSource;

impl vortex::layout::segments::SegmentSource for UnavailableSource {
    fn request(
        &self,
        id: vortex::layout::segments::SegmentId,
    ) -> vortex::layout::segments::SegmentFuture {
        use futures_util::FutureExt as _;
        std::future::ready(Err(vortex::error::VortexError::external(
            super::evidence::OptionalSegmentUnavailable::not_cached(*id),
        )))
        .boxed()
    }
}

/// Test segment source simulating a genuine storage I/O error.
struct FailingSource;

impl vortex::layout::segments::SegmentSource for FailingSource {
    fn request(
        &self,
        id: vortex::layout::segments::SegmentId,
    ) -> vortex::layout::segments::SegmentFuture {
        use futures_util::FutureExt as _;
        std::future::ready(Err(vortex::error::vortex_err!(
            "simulated I/O failure on segment {}",
            *id
        )))
        .boxed()
    }
}

/// P0.1 witness: cache-only / metadata-only optional HLL unavailability must
/// preserve ALL exact footer statistics (num_rows, min, max, null_count,
/// WCD2 NDV, top_q16), incompatible WHL2 degrades gracefully, and genuine
/// corruption or storage I/O failures still propagate as Err.
#[test]
fn witness_p0_optional_hll_cache_miss_preserves_exact_footer_stats() {
    let schema = Arc::new(Schema::new(vec![
        field_with_id("overlap_id", DataType::Int64, false, 1),
        field_with_id("disjoint_id", DataType::Int64, false, 2),
        field_with_id("float_col", DataType::Float64, true, 3),
        field_with_id("unrelated_str", DataType::Utf8, false, 4),
    ]));
    let tenant = DataTenantId::new_v7();
    let bytes_a = write_two_layer(&hll_fixture_batch(&schema, 0), &[], tenant);
    let bytes_b = write_two_layer(&hll_fixture_batch(&schema, 100_000), &[], tenant);

    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let file_a = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes_a))
        .expect("open a");
    let file_b = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes_b))
        .expect("open b");

    let meta_a = file_a
        .clone()
        .with_segment_source(Arc::new(UnavailableSource));
    let meta_b = file_b.with_segment_source(Arc::new(UnavailableSource));
    let failing_a = file_a.with_segment_source(Arc::new(FailingSource));

    runtime.block_on(async {
        let (stats, top_q16) =
            super::evidence::exact_vortex_statistics_and_top_q16_from_files_async(
                &schema,
                &[(&meta_a, &schema), (&meta_b, &schema)],
            )
            .await
            .expect("optional HLL cache miss must NOT error")
            .expect("exact footer statistics must survive HLL cache miss");
        assert_eq!(
            stats.num_rows,
            datafusion::common::stats::Precision::Exact(80_000)
        );
        assert!(matches!(
            stats.column_statistics[0].min_value,
            datafusion::common::stats::Precision::Exact(_)
        ));
        assert!(matches!(
            stats.column_statistics[0].max_value,
            datafusion::common::stats::Precision::Exact(_)
        ));
        assert!(matches!(
            stats.column_statistics[0].distinct_count,
            datafusion::common::stats::Precision::Inexact(n) if n > 0
        ));
        assert!(!top_q16.is_empty());

        // Genuine storage/I/O error on an HLL read must still propagate.
        assert!(
            super::evidence::exact_vortex_statistics_and_top_q16_from_files_async(
                &schema,
                &[(&failing_a, &schema), (&meta_b, &schema)],
            )
            .await
            .is_err(),
            "genuine storage error on HLL read must propagate"
        );

        // Extrema-only demand (`HllUnionDemand::None`) issues ZERO HLL requests
        // even when a segment source would fail on any HLL read.
        let (extrema_stats, _) =
            super::evidence::exact_vortex_statistics_and_top_q16_from_files_with_demand(
                &schema,
                &[(&failing_a, &schema), (&failing_a, &schema)],
                super::evidence::HllUnionDemand::None,
            )
            .await
            .expect("HllUnionDemand::None must not touch HLL segments")
            .expect("exact footer statistics present");
        assert!(matches!(
            extrema_stats.column_statistics[0].min_value,
            datafusion::common::stats::Precision::Exact(_)
        ));
    });
}

/// P0.1 witness: incompatible `WHL2` / `wyrd.ndv.v1` versions degrade cleanly
/// while corrupt payloads and malformed layout metadata surface explicit errors.
#[test]
fn witness_p0_whl2_and_ndv_layout_metadata_classification() {
    // Incompatible WHL2 algorithm/version degrades gracefully; corrupt payload errors.
    let mut bad_regs = [0_u8; super::hll::HLL_REGISTERS];
    bad_regs[17] = super::hll::HLL_MAX_RANK + 1;
    let mut raw_whl2 = Vec::with_capacity(32 + super::hll::HLL_REGISTERS);
    raw_whl2.extend_from_slice(b"WHL2");
    raw_whl2.extend_from_slice(&[HLL_ALGO_DENSE, HLL_PRECISION, HLL_HASH_XXH64_V1, 5]);
    raw_whl2.extend_from_slice(&1_i32.to_le_bytes());
    raw_whl2.extend_from_slice(&10_u64.to_le_bytes());
    raw_whl2.extend_from_slice(&10_u64.to_le_bytes());
    raw_whl2.extend_from_slice(&1024_u32.to_le_bytes());
    raw_whl2.extend_from_slice(&bad_regs);
    let mut incompat_whl2 = raw_whl2.clone();
    incompat_whl2[4] = 99;
    assert_eq!(
        super::hll::try_decode_field_hll_segment(&incompat_whl2, 0).expect("incompatible degrades"),
        super::hll::FieldHllDecodeOutcome::Incompatible
    );
    assert!(
        super::hll::try_decode_field_hll_segment(&raw_whl2, 0).is_err(),
        "corrupt WHL2 register must return Err"
    );

    // Malformed vs incompatible wyrd.ndv.v1 layout metadata state classification.
    let bad_proto: vortex::error::VortexResult<super::ndv::NdvLayoutMetadata> =
        <super::ndv::NdvMetadata as vortex::array::DeserializeMetadata>::deserialize(&[
            0xFF, 0xFF, 0xFF,
        ])
        .expect("outer deserialize");
    assert!(bad_proto.is_err(), "corrupt protobuf must decode as Err");
    let segs = [vortex::layout::segments::SegmentId::from(0_u32)];
    let incompat_meta = super::ndv::NdvLayoutMetadata::new_for_test(
        99,
        u32::from(HLL_PRECISION),
        u32::from(HLL_HASH_XXH64_V1),
        100,
        100,
    );
    assert_eq!(
        incompat_meta
            .validate(100, &segs)
            .expect("unsupported algo classifies as Incompatible"),
        super::ndv::WyrdNdvLayoutState::Incompatible
    );
    let malformed_meta = super::ndv::NdvLayoutMetadata::new_for_test(
        u32::from(HLL_ALGO_DENSE),
        u32::from(HLL_PRECISION),
        u32::from(HLL_HASH_XXH64_V1),
        200,
        100,
    );
    assert!(
        malformed_meta.validate(100, &segs).is_err(),
        "non_null_rows > total_rows must fail validation as Malformed"
    );
}

#[test]
fn col_stats_round_trip_populates_ndv_and_skew_in_evidence() {
    use crate::vortex::tests::{open, write_sealed};
    use datafusion::common::stats::Precision as DfPrecision;

    let schema = Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 1),
        field_with_id("phrase", DataType::Utf8, true, 2),
    ]));
    let n = 50_000_i64;
    let ids: ArrowArrayRef = Arc::new(Int64Array::from_iter_values(0..n));
    let phrases: ArrowArrayRef = Arc::new(StringArray::from_iter_values((0..n).map(|i| {
        if i < 42_500 {
            String::new()
        } else {
            format!("q-{i}")
        }
    })));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, phrases]).expect("batch");
    let file = open(write_sealed(&batch, &[], DataTenantId::new_v7()));

    let sketches =
        super::evidence::read_column_distribution_stats(&file).expect("col_stats present");
    assert_eq!(sketches.len(), 2);
    let id_err = (sketches[0].ndv as f64 - 50_000.0).abs() / 50_000.0;
    assert!(id_err <= 0.05, "id ndv {} outside 5%", sketches[0].ndv);
    assert!(sketches[0].top_q16 <= 16);
    assert!((55_000..=56_000).contains(&sketches[1].top_q16));

    let stats = super::evidence::exact_vortex_statistics_from_files(&schema, &[(&file, &schema)])
        .expect("exact_vortex_statistics_from_files");
    assert_eq!(
        stats.column_statistics[0].distinct_count,
        DfPrecision::Inexact(usize::try_from(sketches[0].ndv).expect("usize"))
    );
    assert_eq!(
        stats.column_statistics[1].distinct_count,
        DfPrecision::Inexact(usize::try_from(sketches[1].ndv).expect("usize"))
    );
}

#[test]
fn multi_file_col_stats_merge() {
    use crate::vortex::tests::{open, write_sealed};
    use datafusion::common::stats::Precision as DfPrecision;

    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 1),
        field_with_id("tag", DataType::Utf8, false, 2),
    ]));
    let make_file = |start: i64, count: i64| {
        let ids: ArrowArrayRef = Arc::new(Int64Array::from_iter_values(start..(start + count)));
        let cutoff = (count * 85) / 100;
        let tags: ArrowArrayRef = Arc::new(StringArray::from_iter_values((0..count).map(|i| {
            if i < cutoff {
                String::new()
            } else {
                format!("t-{start}-{i}")
            }
        })));
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, tags]).expect("batch");
        open(write_sealed(&batch, &[], tenant))
    };
    let f1 = make_file(0, 10_000);
    let f2 = make_file(10_000, 10_000);

    let merged = super::evidence::merged_column_distribution_stats(&[&f1, &f2]).expect("merged");
    let id_merged = &merged["id"];
    assert!((19_000..=21_000).contains(&id_merged.summary.ndv));
    assert!((55_000..=56_000).contains(&merged["tag"].summary.top_q16));

    let stats = super::evidence::exact_vortex_statistics_from_files(
        &schema,
        &[(&f1, &schema), (&f2, &schema)],
    )
    .expect("merged stats");
    assert!(matches!(
        stats.column_statistics[0].distinct_count,
        DfPrecision::Inexact(n) if (19_000..=21_000).contains(&n)
    ));
}

/// Witness 7 (T3.5): Successor edition `WYRD_2026_12_1` emits `wyrd.byte_for.v1`,
/// `wyrd.dict.v2`, `wyrd.verbatim_len.v1`, zero Pco, zero legacy integer
/// encodings, and passes 100% physical census reconciliation.
#[test]
fn witness_successor_edition_byte_for_indexed_dict_verbatim_lengths_and_census() {
    assert_eq!(CURRENT_WYRD_EDITION, WYRD_2026_12_1);

    let rows = 8_192_usize;
    let rows_i64 = i64::try_from(rows).expect("rows fits i64");
    let schema = Arc::new(Schema::new(vec![
        field_with_id("narrow_i64", DataType::Int64, false, 1),
        field_with_id("medium_i64", DataType::Int64, false, 2),
        field_with_id("u16_col", DataType::UInt16, false, 3),
        field_with_id("dict_url", DataType::Utf8, false, 4),
        field_with_id("verbatim_str", DataType::Utf8, true, 5),
        field_with_id("flag", DataType::Boolean, false, 6),
    ]));

    let narrow_i64: Vec<i64> = (0..rows_i64).map(|i| 1_700_000_000 + (i % 200)).collect();
    let medium_i64: Vec<i64> = (0..rows_i64)
        .map(|i| -500_000 + ((i * 97) % 100_000))
        .collect();
    let u16_col: Vec<u16> = (0..rows)
        .map(|i| u16::try_from(i % 50).expect("fits u16"))
        .collect();
    let dict_url: Vec<String> = (0..rows)
        .map(|i| format!("https://example.org/section/{:03}/page", i % 64))
        .collect();
    let verbatim_str: Vec<Option<String>> = (0..rows)
        .map(|i| (i % 31 != 0).then(|| format!("unique-row-{i:08}-{}", "z".repeat(i % 19))))
        .collect();
    let flag: Vec<bool> = (0..rows).map(|i| i % 3 == 0).collect();

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(narrow_i64)) as ArrowArrayRef,
            Arc::new(Int64Array::from(medium_i64)),
            Arc::new(UInt16Array::from(u16_col)),
            Arc::new(StringArray::from(dict_url)),
            Arc::new(StringArray::from(verbatim_str)),
            Arc::new(BooleanArray::from(flag)),
        ],
    )
    .expect("batch");

    let tenant = DataTenantId::new_v7();
    let bytes = write_two_layer(&batch, &[], tenant);
    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let census = census_vortex_buffer("successor-witness", &bytes, &session).expect("census");

    assert_eq!(census.reconciliation.unexplained_bytes(), 0);
    assert!(!census.has_pco);
    assert!(census.observed_encodings.contains("wyrd.byte_for.v1"));
    for forbidden in [
        "fastlanes.bitpacked",
        "fastlanes.bitpacked.v2",
        "fastlanes.for",
        "fastlanes.for.v2",
        "fastlanes.delta",
        "vortex.runend",
        "vortex.pco",
    ] {
        assert!(!census.observed_encodings.contains(forbidden));
    }

    let url_field = census.fields.get("dict_url").expect("dict_url field");
    assert!(url_field.dict_index_bytes > 0);

    let file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bytes))
        .expect("open");
    let layout_ids: Vec<_> = file
        .footer()
        .layout()
        .depth_first_traversal()
        .map(|n| n.expect("layout node").encoding_id())
        .collect();
    assert!(layout_ids.contains(&IndexedDict.id()));
    assert!(layout_ids.contains(&VerbatimWithLengths.id()));
}

struct TracingReadAt {
    buf: ByteBuffer,
    reads: Arc<Mutex<Vec<Range<u64>>>>,
}

impl VortexReadAt for TracingReadAt {
    fn uri(&self) -> Option<&Arc<str>> {
        None
    }

    fn coalesce_config(&self) -> Option<vortex::io::CoalesceConfig> {
        None
    }

    fn concurrency(&self) -> usize {
        1
    }

    fn size(&self) -> futures_util::future::BoxFuture<'static, VortexResult<u64>> {
        let len = self.buf.len() as u64;
        Box::pin(async move { Ok(len) })
    }

    fn read_at(
        &self,
        offset: u64,
        length: usize,
        alignment: Alignment,
    ) -> futures_util::future::BoxFuture<'static, VortexResult<BufferHandle>> {
        let end = offset.saturating_add(length as u64);
        self.reads.lock().expect("trace lock").push(offset..end);
        let start = usize::try_from(offset).expect("off");
        let end_u = usize::try_from(end).expect("end");
        let aligned = self.buf.slice(start..end_u).aligned(alignment);
        Box::pin(async move { Ok(BufferHandle::new_host(aligned)) })
    }
}

fn wide_trace_fixture(tenant: DataTenantId) -> (usize, Vec<u8>) {
    let rows = AUTO_BLOOM_GRANULE_ROWS * 8;
    let mut fields = Vec::with_capacity(17);
    let mut arrays: Vec<ArrowArrayRef> = Vec::with_capacity(17);
    let mut rng = 0xCAFE_BABE_1234_5678_u64;
    for c in 0..16_usize {
        let id = i32::try_from(c + 1).expect("field id fits i32");
        fields.push(field_with_id(
            &format!("col_{c}"),
            DataType::Int64,
            false,
            id,
        ));
        let vals: Vec<i64> = (0..rows)
            .map(|_| (lcg_next(&mut rng) % 64).cast_signed() * 10_000)
            .collect();
        arrays.push(Arc::new(Int64Array::from(vals)));
    }
    fields.push(field_with_id("tail_pad", DataType::Int64, false, 17));
    let tail_pad: Vec<i64> = (0..rows)
        .map(|_| lcg_next(&mut rng).cast_signed())
        .collect();
    arrays.push(Arc::new(Int64Array::from(tail_pad)));

    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("batch");
    (
        rows,
        write_two_layer(&batch, &["tail_pad".to_owned()], tenant),
    )
}

fn ranges_overlap(reads: &[Range<u64>], target: &Range<u64>) -> bool {
    reads
        .iter()
        .any(|r| r.start < target.end && target.start < r.end)
}

struct Col0TraceRanges {
    ndv_ranges: Vec<(String, Range<u64>)>,
    col0_bloom: Range<u64>,
    col0_flats: Vec<Range<u64>>,
}

fn collect_col0_and_ndv_ranges(file: &VortexFile) -> Col0TraceRanges {
    let seg_map = file.footer().segment_map();
    let seg_range = |id: vortex::layout::segments::SegmentId| {
        let spec = &seg_map[*id as usize];
        spec.offset..spec.offset + u64::from(spec.length)
    };
    let ndv_ranges: Vec<(String, Range<u64>)> = (0..16_usize)
        .map(|c| {
            let name = format!("col_{c}");
            let ndv = find_column_ndv_data(file.footer(), &name).expect("ndv present");
            (name, seg_range(ndv.segment()))
        })
        .collect();
    let col0_layout = file.footer().layout().children().expect("root")[0].clone();
    let mut col0_bloom = None;
    let mut col0_flats = Vec::new();
    for node in col0_layout.depth_first_traversal() {
        let node = node.expect("node");
        if let Some(ab) = node.as_opt::<WyrdAutoBloom>()
            && let Some(data) = Option::as_ref(ab)
        {
            col0_bloom = Some(seg_range(data.segment()));
        }
        if let Some(flat) = node.as_opt::<Flat>()
            && node.row_count() >= AUTO_BLOOM_GRANULE_ROWS as u64
        {
            col0_flats.push(seg_range(flat.segment_id()));
        }
    }
    Col0TraceRanges {
        ndv_ranges,
        col0_bloom: col0_bloom.expect("col_0 auto bloom armed"),
        col0_flats,
    }
}

async fn assert_corrupt_auto_bloom_fails_open(
    session: &vortex::session::VortexSession,
    good_file: &VortexFile,
    bytes: Vec<u8>,
    bloom_range: &Range<u64>,
) {
    let b_start = usize::try_from(bloom_range.start).expect("start");
    let b_end = usize::try_from(bloom_range.end).expect("end");
    let present = eq(get_item("col_0", root()), lit(20_000_i64))
        .bind(good_file.dtype())
        .expect("bind");
    let expected_len = good_file
        .scan()
        .expect("scan")
        .with_filter(present.clone())
        .into_array_stream()
        .expect("stream")
        .read_all()
        .await
        .expect("read")
        .len();
    assert!(expected_len > 0);

    // Case 1: Corrupt entire segment (header + magic).
    let mut full_corrupt = bytes.clone();
    for byte in &mut full_corrupt[b_start..b_end] {
        *byte ^= 0xFF;
    }
    let corrupt_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(full_corrupt))
        .expect("corrupt bloom file opens");
    let actual_len = corrupt_file
        .scan()
        .expect("scan")
        .with_filter(present.clone())
        .into_array_stream()
        .expect("stream")
        .read_all()
        .await
        .expect("corrupt WAB1 must fail open")
        .len();
    assert_eq!(actual_len, expected_len);

    // Case 2: Flip a single bit in the tail filter payload (keeping WAB1 magic,
    // header dimensions, and armed bitmap popcount completely intact).
    // Without BLAKE3 payload integrity verification, clearing filter bits
    // could silently exclude matching rows. Verify fail-open on BOTH V1 and V2.
    let mut bit_corrupt = bytes;
    let tail_byte = b_end - 1;
    bit_corrupt[tail_byte] ^= 0x01;
    let bit_corrupt_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(bit_corrupt))
        .expect("single-bit corrupt bloom file opens");
    let bit_actual_len = bit_corrupt_file
        .scan()
        .expect("scan")
        .with_filter(present.clone())
        .into_array_stream()
        .expect("stream")
        .read_all()
        .await
        .expect("single-bit corrupt WAB1 must fail open via integrity tag (V1)")
        .len();
    assert_eq!(bit_actual_len, expected_len);

    {
        use futures_util::TryStreamExt;
        use vortex::io::session::RuntimeSessionExt;
        use vortex::layout::scan::v2::ScanBuilder as V2ScanBuilder;
        use vortex::scan::execution::driver::ScanDriver;

        let bound_proj = root().bind(bit_corrupt_file.dtype()).expect("proj");
        let v2_builder = V2ScanBuilder::new(session.clone(), bit_corrupt_file.scan_file())
            .with_projection(bound_proj)
            .with_some_filter(Some(present));
        let v2_batches: Vec<vortex::array::ArrayRef> = ScanDriver::new(session.handle(), 1, true)
            .run(v2_builder)
            .try_collect()
            .await
            .expect("single-bit corrupt WAB1 must fail open via integrity tag (V2)");
        let v2_len: usize = v2_batches.iter().map(vortex::array::ArrayRef::len).sum();
        assert_eq!(v2_len, expected_len);
    }
}

/// Witness 3 + 6 (T3.4): Real byte-range trace over a 17-column file proving
/// 4-segment Postscript metadata, zero eager optional reads on open/projection,
/// single-column NDV fetch, zero-data-read auto-Bloom pruning, and corrupt
/// `WAB1` fail-open.
#[test]
fn witness_cold_range_trace_zero_eager_optional_reads_and_corrupt_auto_bloom_fail_open() {
    let tenant = DataTenantId::new_v7();
    let (rows, bytes) = wide_trace_fixture(tenant);

    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let reads = Arc::new(Mutex::new(Vec::<Range<u64>>::new()));
    let reader = TracingReadAt {
        buf: ByteBuffer::copy_from(&bytes),
        reads: Arc::clone(&reads),
    };
    let file = runtime
        .block_on(
            session
                .open_options()
                .include_metadata()
                .open(Arc::new(reader)),
        )
        .expect("open traced");

    assert!(VortexSeal::read(&file, tenant).is_ok());
    assert_eq!(file.metadata_segments().count(), 4);
    assert_eq!(read_column_stats_dir(&file).expect("dir").len(), 17);

    let traced = collect_col0_and_ndv_ranges(&file);
    assert!(!traced.col0_flats.is_empty());

    // 1. Open + seal read ZERO WyrdNdv and ZERO WyrdAutoBloom bytes.
    let open_reads = reads.lock().expect("lock").clone();
    assert!(!ranges_overlap(&open_reads, &traced.col0_bloom));
    assert!(
        traced
            .ndv_ranges
            .iter()
            .all(|(_, r)| !ranges_overlap(&open_reads, r))
    );

    // 2. Projection-only scan of col_1 reads ZERO optional segments.
    reads.lock().expect("lock").clear();
    runtime.block_on(async {
        let proj = vortex::expr::select(["col_1"], root())
            .bind(file.dtype())
            .expect("bind");
        let out = file
            .scan()
            .expect("scan")
            .with_projection(proj)
            .into_array_stream()
            .expect("stream")
            .read_all()
            .await
            .expect("read");
        assert_eq!(out.len(), rows);
    });
    let proj_reads = reads.lock().expect("lock").clone();
    assert!(!ranges_overlap(&proj_reads, &traced.col0_bloom));
    assert!(
        traced
            .ndv_ranges
            .iter()
            .all(|(_, r)| !ranges_overlap(&proj_reads, r))
    );

    // 3. Demanded NDV merge for col_0 reads ONLY col_0's WyrdNdv segment.
    reads.lock().expect("lock").clear();
    runtime.block_on(async {
        let merged = merged_column_ndv_from_hll(&[&file], "col_0")
            .await
            .expect("hll io")
            .expect("merged col_0");
        assert!((50..=80).contains(&merged.summary.ndv));
    });
    let ndv_reads = reads.lock().expect("lock").clone();
    assert!(ranges_overlap(&ndv_reads, &traced.ndv_ranges[0].1));
    assert!(
        traced.ndv_ranges[1..]
            .iter()
            .all(|(_, r)| !ranges_overlap(&ndv_reads, r))
    );

    // 4. Absent equality probe on col_0 reads WyrdAutoBloom and ZERO data segments.
    reads.lock().expect("lock").clear();
    runtime.block_on(async {
        let absent = eq(get_item("col_0", root()), lit(500_001_i64))
            .bind(file.dtype())
            .expect("bind");
        let out = file
            .scan()
            .expect("scan")
            .with_filter(absent)
            .into_array_stream()
            .expect("stream")
            .read_all()
            .await
            .expect("read");
        assert!(out.is_empty());
    });
    let probe_reads = reads.lock().expect("lock").clone();
    assert!(ranges_overlap(&probe_reads, &traced.col0_bloom));
    assert!(
        traced
            .col0_flats
            .iter()
            .all(|r| !ranges_overlap(&probe_reads, r))
    );

    // 5. Corrupt WAB1 bytes fail open cleanly and return exact matching rows.
    runtime.block_on(assert_corrupt_auto_bloom_fails_open(
        &session,
        &file,
        bytes,
        &traced.col0_bloom,
    ));
}

/// Verifies `sbbf_bitset_from_hashes` produces bit-for-bit identical Parquet
/// `Sbbf` bitsets to `Sbbf::insert` + `write_bitset` across sizes and types.
#[test]
fn witness_sbbf_bitset_from_hashes_matches_parquet_sbbf_bit_for_bit() {
    use parquet::bloom_filter::Sbbf;
    use twox_hash::XxHash64;

    use super::bloom::auto::sbbf_bitset_from_hashes;

    let mut raw_values: Vec<Vec<u8>> = Vec::new();
    for v in -500_i64..500 {
        raw_values.push(v.to_le_bytes().to_vec());
    }
    for s in [
        "",
        "a",
        "https://example.com/path?q=1",
        "日本語UTF8",
        "0123456789abcdef0123456789abcdef",
    ] {
        raw_values.push(s.as_bytes().to_vec());
    }
    raw_values.push(vec![0_u8]);
    raw_values.push(vec![1_u8]);

    let hashes: Vec<u64> = raw_values.iter().map(|b| XxHash64::oneshot(0, b)).collect();

    for num_bytes in [64_usize, 128, 512, 2_048, 8_192, 16_384] {
        let mut expected_sbbf = Sbbf::new_with_num_of_bytes(num_bytes);
        for val in &raw_values {
            expected_sbbf.insert(val.as_slice());
        }
        let mut expected_bytes = Vec::new();
        expected_sbbf
            .write_bitset(&mut expected_bytes)
            .expect("write_bitset");
        let actual_bytes = sbbf_bitset_from_hashes(&hashes, num_bytes).expect("direct bitset");
        assert_eq!(
            actual_bytes, expected_bytes,
            "sbbf_bitset_from_hashes diverged from Sbbf::insert at {num_bytes} B"
        );
    }
}

/// Witness (T4): Monotonic timestamp/delta-friendly `Int64` elects
/// `wyrd.delta_for.v1`, disk-only `IntPre` emits `WZB2` and shrinks on-disk
/// bytes, round-trips bit-exactly, and reconciles cleanly with zero Pco.
#[test]
fn witness_t4_delta_for_and_wzb2_intpre_round_trip() {
    let tenant = DataTenantId::new_v7();
    let rows = 32_768_usize;
    let mut rng = 0x1234_5678_9abc_def0_u64;
    // Near-monotonic EventTime-like timestamps spanning ~2 weeks (~1.2M s) with
    // small local steps + occasional negative jitter.
    let mut ts = Vec::with_capacity(rows);
    let mut cur = 1_372_636_800_i64;
    for i in 0..rows {
        let step = if i % 64 == 0 {
            -12_i64
        } else {
            i64::try_from(lcg_next(&mut rng) % 45).expect("step")
        };
        cur += step;
        ts.push(cur);
    }
    // Outlier-heavy 64-bit counter column (95% small deltas in 0..64, 5%
    // wide 32-bit outliers -> ByteFor w=32b, where IntPre PFOR shrinks >3x
    // and beats plain Zstd to emit `wzb2->`).
    let mut scaled_rng = 0x9e37_79b9_7f4a_7c15_u64;
    let scaled_id: Vec<i64> = (0..rows)
        .map(|i| {
            let r = lcg_next(&mut scaled_rng);
            if i % 20 == 0 {
                1_000_000_000_000_i64 + i64::try_from(r % 1_000_000_000).expect("outlier")
            } else {
                1_000_000_000_000_i64 + i64::try_from(r % 64).expect("base")
            }
        })
        .collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("scaled_id", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ts.clone())),
            Arc::new(Int64Array::from(scaled_id.clone())),
        ],
    )
    .expect("batch");
    let bytes = write_two_layer(&batch, &[], tenant);
    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let census = census_vortex_buffer("t4_delta_for.vortex", &bytes, &session).expect("census");
    assert_eq!(census.reconciliation.unexplained_bytes(), 0);
    assert!(!census.has_pco);
    assert!(
        census.observed_encodings.contains("wyrd.delta_for.v1"),
        "expected wyrd.delta_for.v1 in observed encodings: {:?}",
        census.observed_encodings
    );
    let et_field = census.fields.get("event_time").expect("event_time field");
    assert!(
        et_field.values_bytes > 0,
        "census transparent child role must attribute data to values_bytes, not bloom_bytes"
    );
    let scaled_field = census.fields.get("scaled_id").expect("scaled_id field");
    assert!(
        scaled_field
            .representations
            .keys()
            .any(|r| r.contains("wzb2->")),
        "expected IntPre WZB2 disk wrapper on scaled_id, got representations {:?}",
        scaled_field.representations
    );
    assert!(
        et_field.stored_bytes < (rows * 8) as u64 / 3,
        "expected strong compression on event_time, got {} B",
        et_field.stored_bytes
    );

    // Verify exact round-trip readback.
    let file = session
        .open_options()
        .open_buffer(ByteBuffer::copy_from(&bytes))
        .expect("open");
    let (got_ts, got_lin): (Vec<i64>, Vec<i64>) = runtime.block_on(async {
        use vortex::array::VortexSessionExecute;
        use vortex::array::arrays::struct_::StructArrayExt;
        use vortex::array::arrays::{PrimitiveArray, StructArray};

        let arr = file
            .scan()
            .expect("scan")
            .into_array_stream()
            .expect("stream")
            .read_all()
            .await
            .expect("read");
        let mut exec = session.create_execution_ctx();
        let st = arr.execute::<StructArray>(&mut exec).expect("struct");
        let c0 = st
            .unmasked_field(0)
            .clone()
            .execute::<PrimitiveArray>(&mut exec)
            .expect("c0");
        let c1 = st
            .unmasked_field(1)
            .clone()
            .execute::<PrimitiveArray>(&mut exec)
            .expect("c1");
        (c0.as_slice::<i64>().to_vec(), c1.as_slice::<i64>().to_vec())
    });
    assert_eq!(got_ts, ts);
    assert_eq!(got_lin, scaled_id);
}

/// Witness (T4): Auto-Bloom cost admission prices actual stored lane bytes
/// (codes lane for dictionary columns), so a high-NDV long-string dictionary
/// column does NOT arm expensive Bloom filters on raw uncompressed string size.
#[test]
fn witness_auto_bloom_prices_stored_codes_lane_for_dict_strings() {
    let tenant = DataTenantId::new_v7();
    let rows = 32_768_usize;
    // 2,500 distinct long URLs (~120 B each -> ~960 KB raw per 8,192-row
    // granule, but ~16 KB stored codes lane per granule).
    // With raw bytes (960 KB), W = 36,140 -> wrongly arms 4 KiB blooms.
    // With stored codes lane (~16 KB), W = 1,212 -> 4 KiB bloom costs 6,635 >> 1,212 -> ZERO blooms!
    let mut rng = 0xfeed_face_cafe_babe_u64;
    let urls: Vec<String> = (0..rows)
        .map(|_| {
            let id = lcg_next(&mut rng) % 2_500;
            format!(
                "https://www.example-analytics-domain.test/category/subcategory/item/{id:06}/detail?utm_source=bench&ref=clickbench_{id:06}"
            )
        })
        .collect();
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, false)]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(urls))]).expect("b");
    let bytes = write_two_layer(&batch, &[], tenant);
    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let census = census_vortex_buffer("t4_url_auto_bloom.vortex", &bytes, &session).expect("c");
    assert_eq!(census.reconciliation.unexplained_bytes(), 0);
    let url_field = census.fields.get("url").expect("url field");
    assert!(
        url_field.dict_codes_bytes > 0,
        "expected url to be dictionary encoded with dict_codes_bytes > 0"
    );
    assert_eq!(
        url_field.bloom_bytes, 0,
        "high-NDV dict URL must not arm auto-blooms when priced on stored codes lane"
    );
}

fn predecessor_only_session(handle: vortex::io::runtime::Handle) -> vortex::session::VortexSession {
    use vortex::VortexSessionDefault;
    use vortex::editions::EditionSessionExt;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::layout::LayoutPlugin;
    use vortex::layout::session::LayoutSessionExt;
    use vortex::session::VortexSession;

    let session = VortexSession::default().with_handle(handle);
    session
        .layouts()
        .register(&super::bloom::WyrdBloom as &dyn LayoutPlugin);
    session
        .layouts()
        .register(&super::variant::WyrdVariant as &dyn LayoutPlugin);
    session
        .editions()
        .declare_family(&super::edition::FAMILY)
        .expect("family");
    session
        .register_edition(&super::edition::DECLARATION)
        .expect("reg 12.0");
    session
        .enable_edition(super::edition::WYRD_2026_12_0)
        .expect("enable 12.0");
    session
}

/// Witness (P0.2): A real serialized `WYRD_2026_12_1` file (using
/// `wyrd.byte_for.v1`, `wyrd.delta_for.v1`, `wyrd.dict.v2`, `wyrd.ndv.v1`)
/// is REFUSED on read by a session that lacks `WYRD_2026_12_1` layouts
/// (core-only or predecessor `WYRD_2026_12_0`-only), and a writer session
/// without `WYRD_2026_12_1` enabled does not emit `WYRD_2026_12_1` layouts.
#[test]
fn witness_serialized_file_refused_without_required_successor_edition() {
    use vortex::VortexSessionDefault;
    use vortex::file::WriteOptionsSessionExt;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::session::VortexSession;

    let tenant = DataTenantId::new_v7();
    let rows = 4_096_usize;
    let schema = Arc::new(Schema::new(vec![
        field_with_id("ts", DataType::Int64, false, 1),
        field_with_id("url", DataType::Utf8, false, 2),
    ]));
    let ts: Vec<i64> = (0..rows)
        .map(|i| 1_700_000_000_i64 + i64::try_from(i).expect("i") * 2)
        .collect();
    let urls: Vec<String> = (0..rows)
        .map(|i| format!("https://example.org/p/{}", i % 64))
        .collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ts)),
            Arc::new(StringArray::from(urls)),
        ],
    )
    .expect("batch");
    let bytes = write_two_layer(&batch, &[], tenant);
    let runtime = CurrentThreadRuntime::new();

    let scan_or_err = |session: &VortexSession| -> Result<usize, String> {
        runtime.block_on(async {
            let file = session
                .open_options()
                .open_buffer(ByteBuffer::copy_from(&bytes))
                .map_err(|e| e.to_string())?;
            let arr = file
                .scan()
                .map_err(|e| e.to_string())?
                .into_array_stream()
                .map_err(|e| e.to_string())?
                .read_all()
                .await
                .map_err(|e| e.to_string())?;
            Ok(arr.len())
        })
    };

    // 1. Core-only session must refuse to read the WYRD_2026_12_1 file.
    let core_only = VortexSession::default().with_handle(runtime.handle());
    let core_err = scan_or_err(&core_only)
        .expect_err("core-only session must refuse WYRD_2026_12_1 serialized file");
    assert!(core_err.contains("wyrd."), "got: {core_err}");

    // 2. Predecessor WYRD_2026_12_0-only session must refuse to read the file
    //    AND must not emit WYRD_2026_12_1 layouts when writing.
    let old_only = predecessor_only_session(runtime.handle());
    let old_err = scan_or_err(&old_only)
        .expect_err("WYRD_2026_12_0-only session must refuse WYRD_2026_12_1 serialized file");
    assert!(old_err.contains("wyrd."), "got: {old_err}");

    let old_written = runtime.block_on(async {
        use vortex::array::IntoArray;
        use vortex::array::arrays::PrimitiveArray;
        use vortex::buffer::ByteBufferMut;

        let arr = PrimitiveArray::from_iter(0..64_i64).into_array();
        let flat = Arc::new(vortex::layout::layouts::flat::writer::FlatLayoutStrategy::default());
        let ndv = super::edition::ndv_leaf(
            "id".to_owned(),
            FieldHllIdentity {
                algo: HLL_ALGO_DENSE,
                precision: HLL_PRECISION,
                hash_id: HLL_HASH_XXH64_V1,
                type_tag: 5,
                field_id: 1,
            },
            None,
            None,
            flat,
        );
        let mut out = ByteBufferMut::empty();
        old_only
            .write_options()
            .with_strategy(ndv)
            .write(&mut out, arr.to_array_stream())
            .await
            .expect("12.0-gated write falls back cleanly");
        out.freeze()
    });
    let old_reopened = old_only
        .open_options()
        .open_buffer(old_written)
        .expect("12.0 file opens under 12.0 session");
    let old_layout_ids: Vec<_> = old_reopened
        .footer()
        .layout()
        .depth_first_traversal()
        .map(|n| n.expect("node").encoding_id())
        .collect();
    assert!(!old_layout_ids.contains(&VTable::id(&super::ndv::WyrdNdv)));

    // 3. Full Bifrost session (WYRD_2026_12_1 enabled) opens, verifies seal, and reads all rows.
    let full = bifrost_session(runtime.handle());
    let opened = full
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::copy_from(&bytes))
        .expect("WYRD_2026_12_1 session opens serialized file");
    assert!(VortexSeal::read(&opened, tenant).is_ok());
    assert_eq!(scan_or_err(&full).expect("full scan"), rows);
}

/// P0.1 witness: malformed `KEY_COL_STATS_DIR` (`WCD2`) bytes and row-count
/// mismatched `WCD2` directories propagate errors from `try_read_column_stats_dir`,
/// `merged_column_ndv_from_hll`, `exact_vortex_statistics_and_top_q16_from_files_with_demand`,
/// and `VortexSeal::read` instead of silently degrading to `Ok(None)`.
#[tokio::test]
async fn malformed_and_mismatched_wcd2_metadata_propagates_errors() {
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )])),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![10, 20, 30, 40])) as ArrowArrayRef],
    )
    .expect("batch");
    let runtime = CurrentThreadRuntime::new();
    let session = bifrost_session(runtime.handle());
    let array = session
        .arrow()
        .from_arrow_record_batch(batch, &schema)
        .expect("vortex array");

    let write_with_wcd2 = |wcd2: ByteBuffer| {
        let seal = VortexSeal::new(
            &schema,
            "wcd2-corrupt.vortex".to_owned(),
            tenant,
            None,
            VortexCompressionPreset::Balanced,
            wcd2,
        );
        let mut out = vortex::buffer::ByteBufferMut::empty();
        runtime
            .block_on(
                session
                    .write_options()
                    .with_metadata_segments(seal.segments().expect("segments"))
                    .write(&mut out, array.clone().to_array_stream()),
            )
            .expect("write");
        session
            .open_options()
            .include_metadata()
            .open_buffer(out.freeze())
            .expect("open")
    };

    // 1. Corrupt WCD2 bytes.
    let corrupt_file = write_with_wcd2(ByteBuffer::copy_from(b"WCD2-corrupt-bytes"));
    assert!(super::evidence::try_read_column_stats_dir(&corrupt_file).is_err());
    assert!(VortexSeal::read(&corrupt_file, tenant).is_err());
    assert!(
        merged_column_ndv_from_hll(&[&corrupt_file], "k")
            .await
            .is_err()
    );
    assert!(
        super::evidence::exact_vortex_statistics_and_top_q16_from_files_with_demand(
            &schema,
            &[(&corrupt_file, &schema)],
            super::evidence::HllUnionDemand::None,
        )
        .await
        .is_err()
    );

    // 2. Validly encoded WCD2 with wrong total_rows (999 != 4).
    let wrong_rows = super::hll::encode_stats_dir_v2(&[super::hll::ColumnStatsDirEntry {
        summary: super::col_stats::ColumnSketchSummary {
            name: "k".to_owned(),
            ndv: 4,
            top_q16: 16_384,
            non_null_rows: 4,
            total_rows: 999,
        },
        identity: FieldHllIdentity {
            algo: HLL_ALGO_DENSE,
            precision: HLL_PRECISION,
            hash_id: HLL_HASH_XXH64_V1,
            type_tag: 5,
            field_id: 1,
        },
    }])
    .expect("encode wrong rows");
    let mismatched_file = write_with_wcd2(wrong_rows);
    assert!(super::evidence::try_read_column_stats_dir(&mismatched_file).is_err());
    assert!(VortexSeal::read(&mismatched_file, tenant).is_err());
    assert!(
        merged_column_ndv_from_hll(&[&mismatched_file], "k")
            .await
            .is_err()
    );
    assert!(
        super::evidence::exact_vortex_statistics_and_top_q16_from_files_with_demand(
            &schema,
            &[(&mismatched_file, &schema)],
            super::evidence::HllUnionDemand::None,
        )
        .await
        .is_err()
    );
}

fn make_fused_sketch_batch(schema: &Arc<Schema>, offset: usize, len: usize) -> RecordBatch {
    use arrow::array::{
        BinaryArray, BooleanArray, Date32Array, Decimal128Array, DictionaryArray,
        FixedSizeBinaryArray, Float64Array, Int32Array, StringArray,
    };
    use arrow::datatypes::Int32Type;

    let i64s: Vec<Option<i64>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(19)).then_some(i64::try_from((r * 7) % 1_024).expect("i64"))
        })
        .collect();
    let f64s: Vec<Option<f64>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(23)).then_some(if r.is_multiple_of(11) {
                -0.0
            } else {
                ((r % 64) as f64) * 1.25
            })
        })
        .collect();
    let decs: Vec<Option<i128>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(17)).then_some(i128::try_from((r % 300) * 100).expect("i128"))
        })
        .collect();
    let bools: Vec<Option<bool>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(13)).then_some(r.is_multiple_of(3))
        })
        .collect();
    let dates: Vec<i32> = (0..len)
        .map(|i| 15_888 + i32::try_from((offset + i) % 30).expect("i32"))
        .collect();
    let strs: Vec<Option<String>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(29)).then(|| {
                if r.is_multiple_of(5) {
                    "heavy-hitter-url".to_owned()
                } else {
                    format!("url-{}", r % 250)
                }
            })
        })
        .collect();
    let bins: Vec<Option<[u8; 6]>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(31)).then(|| [u8::try_from(r % 50).expect("u8"); 6])
        })
        .collect();
    let fsbs: Vec<Option<[u8; 4]>> = (0..len)
        .map(|i| {
            let r = offset + i;
            (!r.is_multiple_of(37)).then(|| u32::try_from(r % 80).expect("u32").to_le_bytes())
        })
        .collect();
    let dict_vals = StringArray::from(vec!["alpha", "beta", "gamma", "delta"]);
    let dict_keys = Int32Array::from_iter((0..len).map(|i| {
        let r = offset + i;
        (!r.is_multiple_of(41)).then_some(i32::try_from(r % 4).expect("i32"))
    }));
    let dict_arr =
        DictionaryArray::<Int32Type>::try_new(dict_keys, Arc::new(dict_vals)).expect("dict");
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(i64s)) as ArrowArrayRef,
            Arc::new(Float64Array::from(f64s)) as ArrowArrayRef,
            Arc::new(
                Decimal128Array::from(decs)
                    .with_precision_and_scale(18, 2)
                    .expect("dec"),
            ) as ArrowArrayRef,
            Arc::new(BooleanArray::from(bools)) as ArrowArrayRef,
            Arc::new(Date32Array::from(dates)) as ArrowArrayRef,
            Arc::new(StringArray::from_iter(strs.iter().map(|s| s.as_deref()))) as ArrowArrayRef,
            Arc::new(BinaryArray::from_iter(
                bins.iter().map(|b| b.as_ref().map(<[u8; 6]>::as_slice)),
            )) as ArrowArrayRef,
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    fsbs.iter().map(|b| b.as_ref().map(<[u8; 4]>::as_slice)),
                    4,
                )
                .expect("fsb"),
            ) as ArrowArrayRef,
            Arc::new(dict_arr) as ArrowArrayRef,
        ],
    )
    .expect("batch")
}

/// P1.2a witness: `BifrostVortexWriter`'s single-pass fused observation inside
/// `WyrdAutoBloomStrategy` and `WyrdNdvStrategy` produces bit-identical `WCD2`
/// (`ndv`, `top_q16`, `non_null_rows`, `total_rows`) to standalone
/// `TableColumnSketches::observe_batch` across primitives, floats, decimals,
/// booleans, dates, strings, binary, fixed-size binary, dictionaries, nulls,
/// and multi-batch writes past `RESERVOIR_CAP`.
#[test]
fn fused_writer_column_sketches_match_standalone_reference_bit_for_bit() {
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new("i64_col", DataType::Int64, true),
        Field::new("f64_col", DataType::Float64, true),
        Field::new("dec_col", DataType::Decimal128(18, 2), true),
        Field::new("bool_col", DataType::Boolean, true),
        Field::new("date_col", DataType::Date32, false),
        Field::new("str_col", DataType::Utf8, true),
        Field::new("bin_col", DataType::Binary, true),
        Field::new("fsb_col", DataType::FixedSizeBinary(4), true),
        Field::new(
            "dict_col",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        ),
    ]));

    let mut writer =
        BifrostVortexWriter::try_new(Vec::new(), &schema, "fused-sketches.vortex", &[])
            .expect("writer");
    let mut ref_sketches = super::col_stats::TableColumnSketches::new(&schema);
    // Write 40,000 rows across 4 batches (crossing the 32,768 RESERVOIR_CAP boundary).
    for b in 0..4usize {
        let batch = make_fused_sketch_batch(&schema, b * 10_000, 10_000);
        ref_sketches.observe_batch(&batch);
        writer.write(&batch).expect("write batch");
    }
    let (_, seal, bytes) = writer.finish(tenant, None).expect("finish");
    let file = super::tests::open(bytes);
    assert!(VortexSeal::read(&file, tenant).is_ok());

    let actual = super::evidence::read_column_distribution_stats(&file).expect("actual stats");
    let expected = ref_sketches.summaries();
    assert_eq!(
        actual, expected,
        "fused single-pass column sketches must match standalone reference bit-for-bit"
    );
    assert_eq!(
        seal.segments()
            .expect("seal segs")
            .into_iter()
            .find(|(k, _)| k == KEY_COL_STATS_DIR)
            .expect("wcd2 in seal")
            .1
            .as_slice(),
        file.metadata_segment(KEY_COL_STATS_DIR)
            .expect("wcd2 in footer")
            .as_slice()
    );
}
