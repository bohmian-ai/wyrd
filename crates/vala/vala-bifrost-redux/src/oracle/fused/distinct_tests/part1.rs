use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::array::{
    Array as _, DictionaryArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
};
use arrow::datatypes::{DataType, Field, Int32Type, Schema};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

use super::{
    DistinctColSpec, DistinctPartitionChunks, DistinctValKind, FUSED_DISTINCT_RIDER_ROWS_METRIC,
    FusedDistinctAggregator, FusedDistinctSpec, PartitionPlan, RiderColSpec, TileColumn,
    merge_workers_parallel, test_owner_share,
};
use crate::oracle::fused::merge::{BYTE_HASHER_SEED, ByteArena, FusedGroupKey, RiderKind};
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict};

fn make_acceptance_batches() -> (RecordBatch, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("key", DataType::Utf8, true),
        Field::new("val", DataType::Int64, true),
    ]));
    // Input 1: (a, x, 10), (a, x, 20)
    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec![Some("a"), Some("a")])),
            Arc::new(StringArray::from(vec![Some("x"), Some("x")])),
            Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
        ],
    )
    .expect("batch1 valid");
    // Input 2: (a, y, 30), (a, NULL, 40), (b, NULL, 5)
    let batch2 = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec![Some("a"), Some("a"), Some("b")])),
            Arc::new(StringArray::from(vec![Some("y"), None, None])),
            Arc::new(Int64Array::from(vec![Some(30), Some(40), Some(5)])),
        ],
    )
    .expect("batch2 valid");
    (batch1, batch2)
}

fn make_acceptance_spec(mode: AggregateOutputMode) -> FusedDistinctSpec {
    FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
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
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Avg {
                    input_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Count {
                    input_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Min {
                    data_type: DataType::Int64,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Max {
                    data_type: DataType::Int64,
                },
            },
        ],
        output_mode: mode,
    }
}

type AcceptanceRow = (i64, i64, i64, f64, i64, i64, i64);

fn collect_acceptance_results(batch: &RecordBatch) -> HashMap<String, AcceptanceRow> {
    let grps = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("grp string col");
    let dists = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count distinct col");
    let sums = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum col");
    let cnt_stars = batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(*) col");
    let avgs = batch
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avg col");
    let cnt_vals = batch
        .column(5)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count(val) col");
    let mins = batch
        .column(6)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("min col");
    let maxs = batch
        .column(7)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("max col");

    let mut map = HashMap::new();
    for r in 0..batch.num_rows() {
        map.insert(
            grps.value(r).to_owned(),
            (
                dists.value(r),
                sums.value(r),
                cnt_stars.value(r),
                avgs.value(r),
                cnt_vals.value(r),
                mins.value(r),
                maxs.value(r),
            ),
        );
    }
    map
}

#[test]
fn acceptance_3_4_single_and_partial_final() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let (batch1, batch2) = make_acceptance_batches();

    // 1. Single-stage execution over both inputs.
    let diag = Count::new();
    let mut single = FusedDistinctAggregator::new(
        make_acceptance_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        Some(diag.clone()),
    );
    single.ingest_batch(&batch1).expect("ingest batch1");
    single.ingest_batch(&batch2).expect("ingest batch2");
    assert_eq!(single.consumed_rows(), 5);
    assert_eq!(diag.value(), 5);
    assert_eq!(
        FUSED_DISTINCT_RIDER_ROWS_METRIC,
        "fused_distinct_rider_rows"
    );

    let single_batch = single.finish_final().expect("finish single");
    let single_map = collect_acceptance_results(&single_batch);
    assert_eq!(single_map.len(), 2);
    // (a, 2, 100, 4, 25.0) + COUNT(val)=4, MIN=10, MAX=40
    assert_eq!(single_map.get("a"), Some(&(2, 100, 4, 25.0, 4, 10, 40)));
    // (b, 0, 5, 1, 5.0) + COUNT(val)=1, MIN=5, MAX=5
    assert_eq!(single_map.get("b"), Some(&(0, 5, 1, 5.0, 1, 5, 5)));
    assert_eq!(pool.reserved(), 0, "Single mode releases all reservations");

    // 2. Partial -> Final execution across two independent partial workers.
    let mut p1 = FusedDistinctAggregator::new(
        make_acceptance_spec(AggregateOutputMode::Partial),
        Arc::clone(&pool),
        None,
    );
    p1.ingest_batch(&batch1).expect("partial 1 ingest");
    let state1 = p1.finish_partial().expect("partial 1 finish");

    let mut p2 = FusedDistinctAggregator::new(
        make_acceptance_spec(AggregateOutputMode::Partial),
        Arc::clone(&pool),
        None,
    );
    p2.ingest_batch(&batch2).expect("partial 2 ingest");
    let state2 = p2.finish_partial().expect("partial 2 finish");

    let mut final_agg = FusedDistinctAggregator::new(
        make_acceptance_spec(AggregateOutputMode::Final),
        Arc::clone(&pool),
        None,
    );
    final_agg.merge_partial(state1).expect("merge partial 1");
    final_agg.merge_partial(state2).expect("merge partial 2");
    let final_batch = final_agg.finish_final().expect("finish final");
    let final_map = collect_acceptance_results(&final_batch);

    assert_eq!(final_map.len(), 2);
    assert_eq!(final_map.get("a"), Some(&(2, 100, 4, 25.0, 4, 10, 40)));
    assert_eq!(final_map.get("b"), Some(&(0, 5, 1, 5.0, 1, 5, 5)));
    assert_eq!(
        pool.reserved(),
        0,
        "Partial -> Final releases all reservations"
    );
}

/// Builds two dictionary-encoded `(grp, key, val)` batches whose dictionary
/// code assignments are reversed across batches.
fn build_reversed_dict_batches(dict_dt: &DataType) -> (RecordBatch, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", dict_dt.clone(), true),
        Field::new("key", dict_dt.clone(), true),
        Field::new("val", DataType::Int64, true),
    ]));
    let b1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    Int32Array::from(vec![Some(0), Some(0)]),
                    Arc::new(StringArray::from(vec!["a", "b"])),
                )
                .expect("dict grp1"),
            ),
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    Int32Array::from(vec![Some(0), Some(0)]),
                    Arc::new(StringArray::from(vec!["x", "y"])),
                )
                .expect("dict key1"),
            ),
            Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
        ],
    )
    .expect("b1");
    let b2 = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    Int32Array::from(vec![Some(1), Some(1), Some(0)]),
                    Arc::new(StringArray::from(vec!["b", "a"])),
                )
                .expect("dict grp2"),
            ),
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    Int32Array::from(vec![Some(0), None, None]),
                    Arc::new(StringArray::from(vec!["y", "x"])),
                )
                .expect("dict key2"),
            ),
            Arc::new(Int64Array::from(vec![Some(30), Some(40), Some(5)])),
        ],
    )
    .expect("b2");
    (b1, b2)
}

#[test]
fn dictionary_encoded_distinct_and_group_keys() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let dict_dt = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
    assert_eq!(
        DistinctValKind::from_data_type(&dict_dt),
        Some(DistinctValKind::Bytes)
    );
    let (b1, b2) = build_reversed_dict_batches(&dict_dt);
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, dict_dt.clone())],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: dict_dt,
            val_kind: DistinctValKind::Bytes,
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
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Avg {
                    input_type: DataType::Int64,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&b1).expect("ingest b1");
    agg.ingest_batch(&b2).expect("ingest b2");
    let out = agg.finish_final().expect("finish");

    let grps = out
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("grp");
    let dists = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("dist");
    let sums = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let cnts = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    let avgs = out
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avg");

    let mut results = HashMap::new();
    for r in 0..out.num_rows() {
        results.insert(
            grps.value(r).to_owned(),
            (dists.value(r), sums.value(r), cnts.value(r), avgs.value(r)),
        );
    }
    assert_eq!(results.get("a"), Some(&(2, 100, 4, 25.0)));
    assert_eq!(results.get("b"), Some(&(0, 5, 1, 5.0)));
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn multiple_distinct_domains_do_not_interfere() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("k_str", DataType::Utf8, true),
        Field::new("k_int", DataType::Int64, true),
        Field::new("val", DataType::Int64, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec![Some("a"), Some("a"), Some("a")])),
            Arc::new(StringArray::from(vec![Some("x"), None, Some("x")])),
            Arc::new(Int64Array::from(vec![Some(1), Some(2), Some(3)])),
            Arc::new(Int64Array::from(vec![Some(10), Some(20), Some(30)])),
        ],
    )
    .expect("batch");

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![
            DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            },
            DistinctColSpec {
                col_idx: 2,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            },
        ],
        riders: vec![RiderColSpec {
            col_idx: Some(3),
            kind: RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
        }],
        output_mode: AggregateOutputMode::Single,
    };

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest");
    let out = agg.finish_final().expect("finish");

    assert_eq!(out.num_rows(), 1);
    let d_str = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d_str")
        .value(0);
    let d_int = out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("d_int")
        .value(0);
    let sum = out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum")
        .value(0);

    assert_eq!(d_str, 1, "k_str has 1 distinct non-null value ('x')");
    assert_eq!(d_int, 3, "k_int has 3 distinct non-null values (1, 2, 3)");
    assert_eq!(sum, 60, "SUM(val) sees all 3 rows");
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn distinct_oom_returns_error_and_releases_reservations() {
    // Tiny 128-byte pool forces OOM on ingest and must release all bytes on drop.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let (batch1, _) = make_acceptance_batches();

    {
        let mut agg = FusedDistinctAggregator::new(
            make_acceptance_spec(AggregateOutputMode::Single),
            Arc::clone(&pool),
            None,
        );
        let err = agg
            .ingest_batch(&batch1)
            .expect_err("128-byte pool must reject ingest");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
    }
    assert_eq!(
        pool.reserved(),
        0,
        "all reservations must be released to 0 after OOM and drop"
    );
}

/// Asserts that `out` contains a single consolidated global row `(cnt_d, sum, cnt)`.
fn assert_global_distinct_rider_row(out: &RecordBatch, cnt_d: i64, sum: i64, cnt: i64) {
    assert_eq!(out.num_rows(), 1, "global must emit 1 consolidated row");
    assert_eq!(
        out.column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count distinct")
            .value(0),
        cnt_d
    );
    assert_eq!(
        out.column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum")
            .value(0),
        sum
    );
    assert_eq!(
        out.column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count star")
            .value(0),
        cnt
    );
}

#[test]
fn global_count_distinct_and_riders_single_and_partial_final() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let mk_batch = |ks: Vec<Option<i64>>, vs: Vec<Option<i64>>| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ks)),
                Arc::new(Int64Array::from(vs)),
            ],
        )
        .expect("batch")
    };
    let batch1 = mk_batch(vec![Some(1)], vec![Some(10)]);
    let batch2 = mk_batch(vec![Some(2)], vec![Some(20)]);
    let combined = mk_batch(vec![Some(1), Some(2)], vec![Some(10), Some(20)]);

    let make_spec = |mode| FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: Some(1),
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
        output_mode: mode,
    };

    let mut single = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        None,
    );
    single.ingest_batch(&combined).expect("single ingest");
    let single_out = single.finish_final().expect("single finish");
    assert_global_distinct_rider_row(&single_out, 2, 30, 2);
    assert_eq!(pool.reserved(), 0);

    let mut p1 = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Partial),
        Arc::clone(&pool),
        None,
    );
    p1.ingest_batch(&batch1).expect("p1 ingest");
    let s1 = p1.finish_partial().expect("p1 finish");
    assert_eq!(s1.groups.len(), 1);

    let mut p2 = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Partial),
        Arc::clone(&pool),
        None,
    );
    p2.ingest_batch(&batch2).expect("p2 ingest");
    let s2 = p2.finish_partial().expect("p2 finish");
    assert_eq!(s2.groups.len(), 1);

    let mut final_agg = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Final),
        Arc::clone(&pool),
        None,
    );
    final_agg.merge_partial(s1).expect("merge s1");
    final_agg.merge_partial(s2).expect("merge s2");
    let final_out = final_agg.finish_final().expect("final finish");
    assert_global_distinct_rider_row(&final_out, 2, 30, 2);
    assert_eq!(pool.reserved(), 0);
}

/// Builds the multi-type `MIN`/`MAX` rider input batch and [`FusedDistinctSpec`].
fn build_minmax_rider_types_fixture(ts_dt: &DataType) -> (RecordBatch, FusedDistinctSpec) {
    use arrow::array::{
        Date32Array, Date64Array, Float32Array, Int8Array, Int16Array, TimestampMicrosecondArray,
        UInt8Array, UInt16Array, UInt32Array,
    };

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, true),
        Field::new("c_i8", DataType::Int8, true),
        Field::new("c_i16", DataType::Int16, true),
        Field::new("c_i32", DataType::Int32, true),
        Field::new("c_u8", DataType::UInt8, true),
        Field::new("c_u16", DataType::UInt16, true),
        Field::new("c_u32", DataType::UInt32, true),
        Field::new("c_f32", DataType::Float32, true),
        Field::new("c_d32", DataType::Date32, true),
        Field::new("c_d64", DataType::Date64, true),
        Field::new("c_ts", ts_dt.clone(), true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![Some(1), Some(2)])),
            Arc::new(Int8Array::from(vec![Some(-5_i8), Some(7_i8)])),
            Arc::new(Int16Array::from(vec![Some(-100_i16), Some(200_i16)])),
            Arc::new(Int32Array::from(vec![Some(-1000_i32), Some(2000_i32)])),
            Arc::new(UInt8Array::from(vec![Some(3_u8), Some(9_u8)])),
            Arc::new(UInt16Array::from(vec![Some(30_u16), Some(90_u16)])),
            Arc::new(UInt32Array::from(vec![Some(300_u32), Some(900_u32)])),
            Arc::new(Float32Array::from(vec![Some(1.5_f32), Some(4.25_f32)])),
            Arc::new(Date32Array::from(vec![Some(19_000), Some(19_500)])),
            Arc::new(Date64Array::from(vec![Some(1_000_000), Some(2_000_000)])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![Some(100_i64), Some(500_i64)])
                    .with_timezone("UTC"),
            ),
        ],
    )
    .expect("batch");
    let min = |col_idx, dt| RiderColSpec {
        col_idx: Some(col_idx),
        kind: RiderKind::Min { data_type: dt },
    };
    let max = |col_idx, dt| RiderColSpec {
        col_idx: Some(col_idx),
        kind: RiderKind::Max { data_type: dt },
    };
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int32,
            val_kind: DistinctValKind::I32,
        }],
        riders: vec![
            min(1, DataType::Int8),
            max(2, DataType::Int16),
            min(3, DataType::Int32),
            min(4, DataType::UInt8),
            max(5, DataType::UInt16),
            max(6, DataType::UInt32),
            min(7, DataType::Float32),
            max(8, DataType::Date32),
            min(9, DataType::Date64),
            max(10, ts_dt.clone()),
        ],
        output_mode: AggregateOutputMode::Single,
    };
    (batch, spec)
}

/// Asserts column `idx` of `out` has Arrow data type `dt` and downcast scalar
/// value `expected` at row 0.
fn assert_col0_prim<A>(out: &RecordBatch, idx: usize, dt: &DataType, expected: A::Native)
where
    A: arrow::array::ArrowPrimitiveType,
    A::Native: PartialEq + std::fmt::Debug,
{
    assert_eq!(out.column(idx).data_type(), dt);
    assert_eq!(
        out.column(idx)
            .as_any()
            .downcast_ref::<arrow::array::PrimitiveArray<A>>()
            .expect("primitive col")
            .value(0),
        expected
    );
}

#[test]
fn minmax_riders_emit_exact_admitted_arrow_types() {
    use arrow::datatypes::{
        Date32Type, Date64Type, Float32Type, Int8Type, Int16Type, Int32Type, TimeUnit,
        TimestampMicrosecondType, UInt8Type, UInt16Type, UInt32Type,
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let ts_dt = DataType::Timestamp(TimeUnit::Microsecond, Some(Arc::from("UTC")));
    let (batch, spec) = build_minmax_rider_types_fixture(&ts_dt);

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest");
    let out = agg.finish_final().expect("finish");

    assert_eq!(out.num_rows(), 1);
    assert_col0_prim::<Int8Type>(&out, 1, &DataType::Int8, -5);
    assert_col0_prim::<Int16Type>(&out, 2, &DataType::Int16, 200);
    assert_col0_prim::<Int32Type>(&out, 3, &DataType::Int32, -1000);
    assert_col0_prim::<UInt8Type>(&out, 4, &DataType::UInt8, 3);
    assert_col0_prim::<UInt16Type>(&out, 5, &DataType::UInt16, 90);
    assert_col0_prim::<UInt32Type>(&out, 6, &DataType::UInt32, 900);
    assert_col0_prim::<Float32Type>(&out, 7, &DataType::Float32, 1.5_f32);
    assert_col0_prim::<Date32Type>(&out, 8, &DataType::Date32, 19_500);
    assert_col0_prim::<Date64Type>(&out, 9, &DataType::Date64, 1_000_000);
    assert_col0_prim::<TimestampMicrosecondType>(&out, 10, &ts_dt, 500);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn partial_distinct_lists_preserve_exact_admitted_arrow_types() {
    use arrow::array::{
        BinaryViewArray, Date32Array, Int8Array, LargeBinaryArray, LargeStringArray,
        StringViewArray, TimestampNanosecondArray, UInt16Array, UInt32Array,
    };
    use arrow::datatypes::TimeUnit;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let ts_dt = DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::from("UTC")));
    let schema = Arc::new(Schema::new(vec![
        Field::new("c_i8", DataType::Int8, true),
        Field::new("c_u16", DataType::UInt16, true),
        Field::new("c_u32", DataType::UInt32, true),
        Field::new("c_d32", DataType::Date32, true),
        Field::new("c_ts", ts_dt.clone(), true),
        Field::new("c_sv", DataType::Utf8View, true),
        Field::new("c_ls", DataType::LargeUtf8, true),
        Field::new("c_bv", DataType::BinaryView, true),
        Field::new("c_lb", DataType::LargeBinary, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int8Array::from(vec![Some(1_i8), Some(2_i8)])),
            Arc::new(UInt16Array::from(vec![Some(10_u16), Some(10_u16)])),
            Arc::new(UInt32Array::from(vec![Some(100_u32), Some(200_u32)])),
            Arc::new(Date32Array::from(vec![Some(19_000), Some(19_001)])),
            Arc::new(
                TimestampNanosecondArray::from(vec![Some(10_i64), Some(20_i64)])
                    .with_timezone("UTC"),
            ),
            Arc::new(StringViewArray::from(vec![Some("a"), Some("b")])),
            Arc::new(LargeStringArray::from(vec![Some("x"), Some("y")])),
            Arc::new(BinaryViewArray::from(vec![
                Some(b"b1".as_slice()),
                Some(b"b2".as_slice()),
            ])),
            Arc::new(LargeBinaryArray::from(vec![
                Some(b"l1".as_slice()),
                Some(b"l2".as_slice()),
            ])),
        ],
    )
    .expect("batch");

    let expected_item_types = vec![
        DataType::Int8,
        DataType::UInt16,
        DataType::UInt32,
        DataType::Date32,
        ts_dt,
        DataType::Utf8View,
        DataType::LargeUtf8,
        DataType::BinaryView,
        DataType::LargeBinary,
    ];
    let distincts = expected_item_types
        .iter()
        .enumerate()
        .map(|(col_idx, dt)| DistinctColSpec {
            col_idx,
            data_type: dt.clone(),
            val_kind: DistinctValKind::from_data_type(dt).expect("admitted"),
        })
        .collect();

    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts,
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Partial,
    };

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest");
    let partial_batch = agg.finish_partial_batch().expect("finish partial batch");

    assert_eq!(partial_batch.num_rows(), 1);
    for (i, expected_dt) in expected_item_types.iter().enumerate() {
        let DataType::List(field) = partial_batch.column(i).data_type() else {
            panic!(
                "expected List column at {i}, got {:?}",
                partial_batch.column(i).data_type()
            );
        };
        assert_eq!(
            field.data_type(),
            expected_dt,
            "partial distinct list {i} must preserve exact admitted element DataType"
        );
    }
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn merged_output_retains_reservation_until_dropped() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let (batch1, batch2) = make_acceptance_batches();

    let mut agg = FusedDistinctAggregator::new(
        make_acceptance_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        None,
    );
    agg.ingest_batch(&batch1).expect("ingest batch1");
    agg.ingest_batch(&batch2).expect("ingest batch2");
    assert!(
        pool.reserved() > 0,
        "ingest state must hold a live reservation"
    );

    let output = super::merge_workers_to_retained(
        super::MergeParallelConfig::for_test(
            agg.spec.clone(),
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            1,
        ),
        vec![agg],
    )
    .expect("merge_workers_to_retained");
    assert!(
        !output.groups.is_empty() && pool.reserved() > 0,
        "returned groups and arena must retain their memory reservation until dropped"
    );
    drop(output);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping RetainedMergeOutput releases all reservations"
    );
}

/// Proves global 0-rider distinct uses the zero-size `()` stream set,
/// populates zero grouped rider entries, and preserves `0` on all-NULL input.
#[test]
fn global_zero_rider_uses_unit_stream_and_preserves_empty_and_all_null() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let schema = Arc::new(Schema::new(vec![Field::new("uid", DataType::Int64, true)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![
            Some(10),
            Some(10),
            Some(20),
            None,
            Some(30),
            Some(20),
        ]))],
    )
    .expect("batch");

    let mut agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    assert!(
        agg.is_global_stream(),
        "global distinct must use zero-overhead () stream set"
    );
    agg.ingest_batch(&batch).expect("ingest");
    assert_eq!(
        agg.worker_group_count(),
        0,
        "global 0-rider distinct must never populate a grouped rider table"
    );
    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 1);
    let cnts = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count_distinct");
    assert_eq!(cnts.value(0), 3);
    assert_eq!(pool.reserved(), 0);

    // All-NULL distinct values over non-empty input must emit 0.
    let null_batch = RecordBatch::try_new(
        schema,
        vec![Arc::new(Int64Array::from(vec![None, None, None]))],
    )
    .expect("null batch");
    let mut null_agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    null_agg.ingest_batch(&null_batch).expect("ingest nulls");
    let null_out = null_agg.finish_final().expect("finish nulls");
    assert_eq!(null_out.num_rows(), 1);
    let null_cnts = null_out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("null count_distinct");
    assert_eq!(null_cnts.value(0), 0);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Q08-style 0-rider distinct tracks only the all-NULL group in its
/// compact presence table and preserves count `0` for region `4`.
fn assert_q08_zero_rider_presence(pool: &Arc<dyn MemoryPool>, batch: &RecordBatch) {
    let q08_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q08_agg = FusedDistinctAggregator::new(q08_spec, Arc::clone(pool), None);
    q08_agg.ingest_batch(batch).expect("ingest q08");
    assert_eq!(q08_agg.worker_group_count(), 1);
    let q08_out = q08_agg.finish_final().expect("finish q08");
    assert_eq!(q08_out.num_rows(), 5);
    let g_col = q08_out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("region");
    let d_col = q08_out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let mut q08_map = HashMap::new();
    for r in 0..q08_out.num_rows() {
        q08_map.insert(g_col.value(r), d_col.value(r));
    }
    for reg in 0..4i64 {
        assert_eq!(q08_map.get(&reg), Some(&10));
    }
    assert_eq!(q08_map.get(&4), Some(&0));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies Q09-style grouped distinct with `SUM`/`COUNT(*)`/`AVG` riders
/// folds immediately into 5 worker-local slots and emits exact results.
fn assert_q09_immediate_rider_folding(
    pool: &Arc<dyn MemoryPool>,
    batch: &RecordBatch,
    vals: &[i64],
) {
    let q09_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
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
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Avg {
                    input_type: DataType::Int64,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    let mut q09_agg = FusedDistinctAggregator::new(q09_spec, Arc::clone(pool), None);
    q09_agg.ingest_batch(batch).expect("ingest q09");
    assert_eq!(q09_agg.worker_group_count(), 5);
    let q09_out = q09_agg.finish_final().expect("finish q09");
    assert_eq!(q09_out.num_rows(), 5);
    let g_col = q09_out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("region");
    let d_col = q09_out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let s_col = q09_out
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let c_col = q09_out
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count");
    let a_col = q09_out
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avg");

    let mut expected_sums = [0i64; 5];
    for (i, &v) in vals.iter().enumerate() {
        expected_sums[i % 5] += v;
    }
    for r in 0..q09_out.num_rows() {
        let reg = usize::try_from(g_col.value(r)).expect("0..5");
        assert_eq!(d_col.value(r), if reg == 4 { 0 } else { 10 });
        assert_eq!(s_col.value(r), expected_sums[reg]);
        assert_eq!(c_col.value(r), 2_000);
        let exp_avg = (expected_sums[reg] as f64) / 2_000.0;
        assert!((a_col.value(r) - exp_avg).abs() < 1e-9);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Proves grouped 0-rider distinct tracks only all-NULL distinct groups in
/// its compact presence table, and Q09-style riders fold immediately into
/// unique per-worker group slots with zero per-row rider scatter.
#[test]
fn grouped_zero_rider_presence_and_immediate_q09_rider_folding() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let n = 10_000usize;
    let mut regions = Vec::with_capacity(n);
    let mut users = Vec::with_capacity(n);
    let mut vals = Vec::with_capacity(n);
    for i in 0..n {
        let region = i64::try_from(i % 5).expect("0..5");
        regions.push(region);
        users.push((region != 4).then(|| i64::try_from((i / 5) % 10).expect("0..10")));
        vals.push(i64::try_from((i % 7) + 1).expect("1..7"));
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int64, false),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(regions)),
            Arc::new(Int64Array::from(users)),
            Arc::new(Int64Array::from(vals.clone())),
        ],
    )
    .expect("batch");

    assert_q08_zero_rider_presence(&pool, &batch);
    assert_q09_immediate_rider_folding(&pool, &batch, &vals);
}

/// Verifies global string dictionary code-dedup skips repeated codes across
/// tiles and preserves cross-dictionary byte equality.
fn assert_global_dict_code_dedup(
    pool: &Arc<dyn MemoryPool>,
    dict1: &RetainedFlatDict,
    dict2: &RetainedFlatDict,
) {
    let global_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut g_agg = FusedDistinctAggregator::new(global_spec, Arc::clone(pool), None);
    let codes_tile_1: Vec<u32> = (0..1_000)
        .map(|i| u32::try_from(i % 3).expect("0..3"))
        .collect();
    let codes_tile_2: Vec<u32> = (0..1_000)
        .map(|i| u32::try_from((i + 1) % 3).expect("0..3"))
        .collect();
    let tile1 = PrimitiveTile {
        values: &codes_tile_1,
        validity: TileValidity::AllValid,
    };
    let tile2 = PrimitiveTile {
        values: &codes_tile_2,
        validity: TileValidity::AllValid,
    };
    g_agg
        .ingest_tile(
            1_000,
            &[Some(TileColumn::DictFlatU32 {
                dict: dict1,
                codes: tile1,
            })],
        )
        .expect("ingest dict1 tile1");
    let arena_after_t1 = g_agg.arena_len_bytes();
    assert_eq!(arena_after_t1, b"alphabetagamma".len());
    g_agg
        .ingest_tile(
            1_000,
            &[Some(TileColumn::DictFlatU32 {
                dict: dict1,
                codes: tile2,
            })],
        )
        .expect("ingest dict1 tile2");
    assert_eq!(g_agg.arena_len_bytes(), arena_after_t1);
    assert_eq!(g_agg.dict_code_dedup_skips(), 1_997);

    let codes_dict2: Vec<u32> = (0..600)
        .map(|i| u32::try_from(i % 3).expect("0..3"))
        .collect();
    g_agg
        .ingest_tile(
            600,
            &[Some(TileColumn::DictFlatU32 {
                dict: dict2,
                codes: PrimitiveTile {
                    values: &codes_dict2,
                    validity: TileValidity::AllValid,
                },
            })],
        )
        .expect("ingest dict2");
    assert_eq!(
        g_agg.arena_len_bytes(),
        b"alphabetagamma".len() + b"gammadeltaalpha".len()
    );
    assert_eq!(g_agg.dict_code_dedup_skips(), 1_997 + 597);
    let g_out = g_agg.finish_final().expect("finish global dict");
    let cnts = g_out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    assert_eq!(cnts.value(0), 4);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies grouped dictionary group-key + distinct code-dedup skips repeated
/// codes in O(1) and merges overlapping values across distinct dictionaries.
fn assert_grouped_dict_code_dedup(
    pool: &Arc<dyn MemoryPool>,
    dict1: &RetainedFlatDict,
    dict2: &RetainedFlatDict,
) {
    let grouped_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut grp_agg = FusedDistinctAggregator::new(grouped_spec, Arc::clone(pool), None);
    let grp_codes: Vec<u32> = (0..600)
        .map(|i| u32::try_from(i % 3).expect("0..3"))
        .collect();
    let dist_codes: Vec<u32> = (0..600)
        .map(|i| u32::try_from((i / 3) % 3).expect("0..3"))
        .collect();
    for dict in [dict1, dict2] {
        grp_agg
            .ingest_tile(
                600,
                &[
                    Some(TileColumn::DictFlatU32 {
                        dict,
                        codes: PrimitiveTile {
                            values: &grp_codes,
                            validity: TileValidity::AllValid,
                        },
                    }),
                    Some(TileColumn::DictFlatU32 {
                        dict,
                        codes: PrimitiveTile {
                            values: &dist_codes,
                            validity: TileValidity::AllValid,
                        },
                    }),
                ],
            )
            .expect("ingest grouped dict");
        if std::ptr::eq(dict, dict1) {
            assert_eq!(grp_agg.dict_code_dedup_skips(), (600 - 3) + (600 - 3));
            assert_eq!(grp_agg.arena_len_bytes(), b"alphabetagamma".len());
        }
    }
    let grp_out = grp_agg.finish_final().expect("finish grouped dict");
    let g_col = grp_out
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("grp");
    let d_col = grp_out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    let mut by_grp = HashMap::new();
    for r in 0..grp_out.num_rows() {
        by_grp.insert(g_col.value(r).to_owned(), d_col.value(r));
    }
    assert_eq!(by_grp.get("alpha"), Some(&4));
    assert_eq!(by_grp.get("gamma"), Some(&4));
    assert_eq!(by_grp.get("beta"), Some(&3));
    assert_eq!(by_grp.get("delta"), Some(&3));
    assert_eq!(pool.reserved(), 0);
}

/// Proves generation-based dictionary-code deduplication skips repeated
/// codes before byte resolution/copy/hash for both global (`Q05`) and
/// grouped (`Q10`/`Q13`) dictionary columns while preserving exact
/// cross-dictionary byte equality.
#[test]
fn dict_code_dedup_skips_repeated_codes_and_preserves_cross_dict_equality() {
    use crate::storage::file_cache::UncachedFlatDictReservation;
    use vortex::buffer::Buffer;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let dict1 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter([0u32, 5, 9, 14]),
            bytes: b"alphabetagamma".to_vec(),
            is_binary: false,
            is_sorted: true,
            empty_code: None,
        },
        reservation: None,
    }));
    let dict2 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter([0u32, 5, 10, 15]),
            bytes: b"gammadeltaalpha".to_vec(),
            is_binary: false,
            is_sorted: false,
            empty_code: None,
        },
        reservation: None,
    }));
    assert_global_dict_code_dedup(&pool, &dict1, &dict2);
    assert_grouped_dict_code_dedup(&pool, &dict1, &dict2);
}

/// Test-only [`MemoryPool`] wrapper counting `grow`/`try_grow` and `shrink` calls.
#[derive(Debug)]
struct CountingShrinkPool {
    /// Underlying greedy memory pool.
    inner: GreedyMemoryPool,
    /// Total `grow` / `try_grow` calls observed.
    grows: AtomicUsize,
    /// Total `shrink` calls observed.
    shrinks: AtomicUsize,
}

impl std::fmt::Display for CountingShrinkPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CountingShrinkPool")
    }
}

impl MemoryPool for CountingShrinkPool {
    fn name(&self) -> &'static str {
        "CountingShrinkPool"
    }
    fn grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.grows.fetch_add(1, Ordering::Relaxed);
        self.inner.grow(reservation, additional);
    }
    fn shrink(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.shrinks.fetch_add(1, Ordering::Relaxed);
        self.inner.shrink(reservation, shrink);
    }
    fn try_grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        self.grows.fetch_add(1, Ordering::Relaxed);
        self.inner.try_grow(reservation, additional)
    }
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
    fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
        self.inner.memory_limit()
    }
    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.register(consumer);
    }
    fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.unregister(consumer);
    }
}

/// Verifies tight boundary OOM pre-admission on the 64 KiB block roll and
/// zero-rider presence table insert without mutating state or leaking bytes.
fn assert_boundary_block_roll_and_presence_oom() {
    let global_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let boundary_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1_024));
    let mut boundary_agg =
        FusedDistinctAggregator::new(global_spec, Arc::clone(&boundary_pool), None);
    let single_val = [42_i64];
    let err = boundary_agg
        .ingest_tile(
            1,
            &[Some(TileColumn::I64(PrimitiveTile {
                values: &single_val,
                validity: TileValidity::AllValid,
            }))],
        )
        .expect_err("1 KiB pool must refuse 64 KiB block roll before allocating");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    let super::DistinctStreamSet::Global { streams, .. } = &boundary_agg.stream_set else {
        panic!("global stream");
    };
    let super::TypedDistinctStream::I64(stream) = &streams[0] else {
        panic!("integer stream");
    };
    let directories = size_of_val(stream.active_parts.as_slice())
        + size_of_val(stream.completed_parts.as_slice());
    assert_eq!(directories, 768);
    assert_eq!(boundary_agg.allocated_bytes(), directories);
    assert_eq!(boundary_pool.reserved(), directories);
    assert!(
        stream
            .active_parts
            .iter()
            .all(|block| block.capacity() == 0)
    );
    assert!(stream.completed_parts.iter().all(Vec::is_empty));
    assert!(boundary_agg.all_stream_lasts_none());
    drop(boundary_agg);
    assert_eq!(boundary_pool.reserved(), 0);

    let presence_spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let presence_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
    let mut presence_agg =
        FusedDistinctAggregator::new(presence_spec, Arc::clone(&presence_pool), None);
    let one_grp = [7_i64];
    let one_null = [0_i64];
    let err = presence_agg
        .ingest_tile(
            1,
            &[
                Some(TileColumn::I64(PrimitiveTile {
                    values: &one_grp,
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &one_null,
                    validity: TileValidity::AllNull,
                })),
            ],
        )
        .expect_err("128-byte pool must refuse zero-rider presence table growth");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(presence_agg.worker_group_count(), 0);
    drop(presence_agg);
    assert_eq!(presence_pool.reserved(), 0);
}

/// Proves `ingest_tile` retains charged headroom without per-tile shrink
/// thrash and strictly pre-admits both initial scratch and subsequent
/// 8,192-pair block-roll allocations before mutating state.
#[test]
fn no_per_tile_reservation_shrink_thrash_and_tight_oom_pre_admission() {
    let counting = Arc::new(CountingShrinkPool {
        inner: GreedyMemoryPool::new(64 * 1024 * 1024),
        grows: AtomicUsize::new(0),
        shrinks: AtomicUsize::new(0),
    });
    let pool: Arc<dyn MemoryPool> = Arc::clone(&counting) as Arc<dyn MemoryPool>;
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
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
    let mut agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    let grps: Vec<i64> = (0..1_024).map(|i| i % 8).collect();
    let vals: Vec<i64> = (0..1_024).map(|i| i % 64).collect();
    for _ in 0..16 {
        let cols = [
            Some(TileColumn::I64(PrimitiveTile {
                values: &grps,
                validity: TileValidity::AllValid,
            })),
            Some(TileColumn::I64(PrimitiveTile {
                values: &vals,
                validity: TileValidity::AllValid,
            })),
        ];
        agg.ingest_tile(1_024, &cols).expect("ingest tile");
    }
    assert_eq!(counting.shrinks.load(Ordering::Relaxed), 0);
    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 8);
    assert_eq!(pool.reserved(), 0);

    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let mut oom_agg = FusedDistinctAggregator::new(spec, Arc::clone(&tiny_pool), None);
    let cols = [
        Some(TileColumn::I64(PrimitiveTile {
            values: &grps,
            validity: TileValidity::AllValid,
        })),
        Some(TileColumn::I64(PrimitiveTile {
            values: &vals,
            validity: TileValidity::AllValid,
        })),
    ];
    let err = oom_agg
        .ingest_tile(1_024, &cols)
        .expect_err("64-byte pool must reject pre-admission");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(oom_agg.consumed_rows(), 0);
    drop(oom_agg);
    assert_eq!(tiny_pool.reserved(), 0);

    assert_boundary_block_roll_and_presence_oom();
}

/// Independent oracle map for `assert_parallel_merge_width_invariance`:
/// `group -> (distinct_count, sum, count_star)`.
type WidthInvarianceOracle = HashMap<Option<String>, (i64, i64, i64)>;

/// Builds the 4,000-row batch, spec, and independent oracle for
/// `assert_parallel_merge_width_invariance`.
fn build_width_invariance_fixture() -> (RecordBatch, FusedDistinctSpec, WidthInvarianceOracle) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, false),
    ]));
    let n = 4_000usize;
    let groups: Vec<Option<String>> = (0..n)
        .map(|i| (!i.is_multiple_of(50)).then(|| format!("g{}", i % 12)))
        .collect();
    let uids: Vec<Option<i64>> = (0..n)
        .map(|i| (i % 12 != 11).then(|| i64::try_from((i * 17) % 250).expect("fits")))
        .collect();
    let vals: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 19) + 1).expect("fits"))
        .collect();
    let full_batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(groups)),
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int64Array::from(vals)),
        ],
    )
    .expect("full batch");
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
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

    let mut expected_oracle: HashMap<Option<String>, (i64, i64, i64)> = HashMap::new();
    let mut distinct_sets: HashMap<Option<String>, std::collections::HashSet<i64>> = HashMap::new();
    for i in 0..n {
        let g = (!i.is_multiple_of(50)).then(|| format!("g{}", i % 12));
        let v = i64::try_from((i % 19) + 1).expect("fits");
        let entry = expected_oracle.entry(g.clone()).or_insert((0, 0, 0));
        entry.1 += v;
        entry.2 += 1;
        if i % 12 != 11 {
            distinct_sets
                .entry(g)
                .or_default()
                .insert(i64::try_from((i * 17) % 250).expect("fits"));
        }
    }
    for (g, set) in distinct_sets {
        if let Some(entry) = expected_oracle.get_mut(&g) {
            entry.0 = i64::try_from(set.len()).expect("fits");
        }
    }
    (full_batch, spec, expected_oracle)
}

/// Verifies `merge_workers_parallel` produces exact parity against an
/// independent oracle across widths `W = 1, 2, 4` and releases all memory.
async fn assert_parallel_merge_width_invariance(pool: &Arc<dyn MemoryPool>) {
    let (full_batch, spec, expected_oracle) = build_width_invariance_fixture();
    let n = full_batch.num_rows();

    for width in [1usize, 2, 4] {
        let chunk_len = n / width;
        let workers = (0..width)
            .map(|w| {
                let start = w * chunk_len;
                let len = if w + 1 == width { n - start } else { chunk_len };
                let mut agg = FusedDistinctAggregator::new_for_worker(
                    spec.clone(),
                    Arc::clone(pool),
                    None,
                    u32::try_from(w).expect("fits"),
                );
                agg.ingest_batch(&full_batch.slice(start, len))
                    .expect("ingest slice");
                agg
            })
            .collect();
        let (out, out_res) = merge_workers_parallel(
            spec.clone(),
            workers,
            AggregateOutputMode::Single,
            Arc::clone(pool),
            width,
            None,
            None,
        )
        .await
        .expect("parallel merge");
        assert_eq!(out_res.reserved(), out.get_array_memory_size());
        assert_eq!(pool.reserved(), out.get_array_memory_size());
        drop(out_res);
        assert_eq!(pool.reserved(), 0);
        let g_arr = out
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("grp");
        let d_arr = out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("dist");
        let s_arr = out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let c_arr = out
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let map: HashMap<_, _> = (0..out.num_rows())
            .map(|r| {
                let k = (!g_arr.is_null(r)).then(|| g_arr.value(r).to_owned());
                (k, (d_arr.value(r), s_arr.value(r), c_arr.value(r)))
            })
            .collect();
        assert_eq!(map, expected_oracle);
    }
}

/// Verifies bounded 8-way parallel owner refinement for global and grouped
/// `dedup_counts`/`dedup_values` on `>= 512K` pairs.
fn assert_parallel_owner_refinement_512k(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    pairs: &[super::DistinctPair<(), i64>],
) {
    let plan = PartitionPlan::default_plan();
    let seq_ctx = super::DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: plan,
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut seq_total = 0u64;
    DistinctPartitionChunks::I64(vec![pairs.to_vec()])
        .dedup_counts(&seq_ctx, |(), delta| {
            seq_total += delta;
            Ok(())
        })
        .expect("seq dedup");
    let par_probe = AtomicUsize::new(0);
    let par_ctx = super::DedupContext {
        max_dedup_threads: 12,
        owner_share: super::bounded_test_share(pool, 2 << 20),
        workers_probe: Some(&par_probe),
        ..seq_ctx
    };
    let check_parallel = || {
        assert_eq!(par_ctx.child_workers(), 8);
        let active = par_probe.swap(0, Ordering::SeqCst);
        assert!((2..=8).contains(&active), "active workers: {active}");
        assert_eq!(pool.reserved(), 0);
    };

    let mut par_total = 0u64;
    DistinctPartitionChunks::I64(vec![pairs.to_vec()])
        .dedup_counts(&par_ctx, |(), delta| {
            par_total += delta;
            Ok(())
        })
        .expect("par dedup");
    assert_eq!(seq_total, 100_000);
    assert_eq!(par_total, seq_total);
    check_parallel();

    let mut partial = Vec::new();
    DistinctPartitionChunks::I64(vec![pairs.to_vec()])
        .dedup_values(&par_ctx, |(), scalar| {
            let super::DistinctScalar::I64(value) = scalar else {
                panic!("expected i64")
            };
            partial.push(value);
            Ok(())
        })
        .expect("par partial dedup");
    partial.sort_unstable();
    assert!(partial.into_iter().eq(0..100_000));
    check_parallel();

    let grouped_pairs: Vec<super::DistinctPair<FusedGroupKey, i64>> = (0..pairs.len())
        .map(|i| {
            super::DistinctPair::from_key_val(
                FusedGroupKey::Int64(Some(i64::try_from(i % 16).expect("0..16"))),
                i64::try_from((i / 16) % 2_000).expect("fits"),
                arena,
                hasher,
            )
        })
        .collect();
    let mut grouped_counts = [0u64; 16];
    DistinctPartitionChunks::I64(vec![grouped_pairs.clone()])
        .dedup_counts(&par_ctx, |gk, delta| {
            let FusedGroupKey::Int64(Some(g)) = gk else {
                panic!("expected group")
            };
            grouped_counts[usize::try_from(g).expect("group")] += delta;
            Ok(())
        })
        .expect("grouped par dedup_counts");
    assert_eq!(grouped_counts, [2_000; 16]);
    check_parallel();

    let mut grouped_partial = Vec::new();
    DistinctPartitionChunks::I64(vec![grouped_pairs])
        .dedup_values(&par_ctx, |gk, scalar| {
            let (FusedGroupKey::Int64(Some(g)), super::DistinctScalar::I64(value)) = (gk, scalar)
            else {
                panic!("expected group and i64")
            };
            grouped_partial.push((g, value));
            Ok(())
        })
        .expect("grouped par dedup_values");
    grouped_partial.sort_unstable();
    assert!(
        grouped_partial
            .into_iter()
            .eq((0..16).flat_map(|g| (0..2_000).map(move |v| (g, v))))
    );
    check_parallel();
}

/// Verifies inner-loop `dedup_values` cancellation and live parallel
/// `dedup_counts` cancellation both abort cleanly with zero residual pool.
fn assert_dedup_inflight_and_live_parallel_cancel(
    pool: &Arc<dyn MemoryPool>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    pairs: Vec<super::DistinctPair<(), i64>>,
) {
    let plan = PartitionPlan::default_plan();
    let active_cancel = CancellationToken::new();
    let active_ctx = super::DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: Some(&active_cancel),
        partition_plan: plan,
        owner_share: test_owner_share(pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut emitted_before_cancel = 0usize;
    let cancel_res = DistinctPartitionChunks::I64(vec![pairs.clone()]).dedup_values(
        &active_ctx,
        |(), _scalar| {
            emitted_before_cancel += 1;
            if emitted_before_cancel == 1 {
                active_cancel.cancel();
            }
            Ok(())
        },
    );
    assert!(matches!(cancel_res, Err(DataFusionError::Execution(_))));
    assert!(emitted_before_cancel > 0 && emitted_before_cancel < 4_096);
    assert_eq!(pool.reserved(), 0);

    let live_cancel = CancellationToken::new();
    let live_workers = Arc::new(AtomicUsize::new(0));
    let cancel_trigger = live_cancel.clone();
    let workers_probe_bg = Arc::clone(&live_workers);
    let cancel_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while workers_probe_bg.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        cancel_trigger.cancel();
    });
    let par_cancel_ctx = super::DedupContext {
        max_dedup_threads: 4,
        cancel: Some(&live_cancel),
        owner_share: super::bounded_test_share(pool, 2 << 20),
        workers_probe: Some(&live_workers),
        ..active_ctx
    };
    let par_cancel_res =
        DistinctPartitionChunks::I64(vec![pairs]).dedup_counts(&par_cancel_ctx, |(), _| Ok(()));
    cancel_thread.join().expect("cancel trigger thread");
    assert!(live_workers.load(Ordering::SeqCst) >= 1);
    assert!(matches!(par_cancel_res, Err(DataFusionError::Execution(_))));
    assert_eq!(pool.reserved(), 0);
}

/// Proves parallel 32-partition merge width-invariance across `W = 1, 2, 4`,
/// bounded eight-way parallel refinement for both `Single`
/// count dedup and `Partial` value dedup on `>= 512K` pairs, and clean
/// cancellation settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_merge_width_invariance_and_large_bucket_dedup() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    assert_parallel_merge_width_invariance(&pool).await;

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pair_count: usize = 512_000 + 4_096;
    let pairs: Vec<super::DistinctPair<(), i64>> = (0..pair_count)
        .map(|i| {
            super::DistinctPair::from_key_val(
                (),
                i64::try_from(i % 100_000).expect("fits"),
                &arena,
                &hasher,
            )
        })
        .collect();
    assert_parallel_owner_refinement_512k(&pool, &arena, &hasher, &pairs);
    assert_dedup_inflight_and_live_parallel_cancel(&pool, &arena, &hasher, pairs);
}

/// Pool wrapper enforcing a 2-worker [`std::sync::Barrier`] rendezvous during
/// `FusedDistinct::merge_partition` allocations and optional leader OOM injection.
#[derive(Debug)]
struct BarrierMergeCapPool {
    /// Underlying peak-tracking memory pool.
    inner: Arc<crate::oracle::fused::test_support::PeakTrackingPool>,
    /// Whether the merge-stage rendezvous probe is armed.
    armed: std::sync::atomic::AtomicBool,
    /// Whether the barrier leader injects `ResourcesExhausted` after rendezvous.
    fail_on_leader: std::sync::atomic::AtomicBool,
    /// Two-thread barrier proving genuine concurrent merge-worker overlap.
    barrier: Arc<std::sync::Barrier>,
    /// Number of merge-worker threads that have claimed a slot on `barrier`.
    rendezvous_claimed: AtomicUsize,
    /// Number of merge-worker threads currently inside the rendezvous window.
    in_flight_merge_workers: AtomicUsize,
    /// Peak simultaneous merge-worker threads observed inside the rendezvous window.
    peak_concurrent_merge_workers: AtomicUsize,
    /// Count of merge-partition `try_grow` allocations admitted by sibling workers.
    merge_grows_admitted: AtomicUsize,
}

impl BarrierMergeCapPool {
    /// Constructs an unarmed barrier-probe pool wrapping `inner`.
    fn new(
        inner: Arc<crate::oracle::fused::test_support::PeakTrackingPool>,
        fail_on_leader: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            armed: std::sync::atomic::AtomicBool::new(false),
            fail_on_leader: std::sync::atomic::AtomicBool::new(fail_on_leader),
            barrier: Arc::new(std::sync::Barrier::new(2)),
            rendezvous_claimed: AtomicUsize::new(0),
            in_flight_merge_workers: AtomicUsize::new(0),
            peak_concurrent_merge_workers: AtomicUsize::new(0),
            merge_grows_admitted: AtomicUsize::new(0),
        })
    }
}

impl std::fmt::Display for BarrierMergeCapPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BarrierMergeCapPool")
    }
}

impl MemoryPool for BarrierMergeCapPool {
    fn name(&self) -> &'static str {
        "BarrierMergeCapPool"
    }
    fn grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.inner.grow(reservation, additional);
    }
    fn shrink(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.inner.shrink(reservation, shrink);
    }
    fn try_grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        if self.armed.load(Ordering::SeqCst)
            && reservation
                .consumer()
                .name()
                .starts_with("FusedDistinct::merge_partition")
        {
            let slot = self.rendezvous_claimed.fetch_add(1, Ordering::SeqCst);
            if slot < 2 {
                let cur = self.in_flight_merge_workers.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_concurrent_merge_workers
                    .fetch_max(cur, Ordering::SeqCst);
                let wait_res = self.barrier.wait();
                self.in_flight_merge_workers.fetch_sub(1, Ordering::SeqCst);
                if wait_res.is_leader() && self.fail_on_leader.load(Ordering::SeqCst) {
                    return Err(DataFusionError::ResourcesExhausted(
                        "injected live parallel merge OOM after 2-worker barrier rendezvous"
                            .to_owned(),
                    ));
                }
            }
            self.inner.try_grow(reservation, additional)?;
            self.merge_grows_admitted.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
        self.inner.try_grow(reservation, additional)
    }
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.register(consumer);
    }
    fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.unregister(consumer);
    }
}

/// Builds 4 ingested worker aggregators (4,000 rows each) for barrier-merge tests.
fn build_barrier_merge_workers(
    spec: &FusedDistinctSpec,
    pool: &Arc<dyn MemoryPool>,
) -> Vec<FusedDistinctAggregator> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
    ]));
    (0..4usize)
        .map(|w| {
            let n = 4_000usize;
            let grps: Vec<i64> = (0..n)
                .map(|i| i64::try_from(w * 4_000 + i).expect("fits"))
                .collect();
            let uids: Vec<i64> = (0..n)
                .map(|i| i64::try_from(w * 20_000 + i * 3).expect("fits"))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(grps)),
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(Int64Array::from(vec![7_i64; n])),
                ],
            )
            .expect("batch");
            let mut agg = FusedDistinctAggregator::new_for_worker(
                spec.clone(),
                Arc::clone(pool),
                None,
                u32::try_from(w).expect("fits"),
            );
            agg.ingest_batch(&batch)
                .expect("ingest before merge rendezvous");
            agg
        })
        .collect()
}

/// Proves with a real [`std::sync::Barrier`] rendezvous that `>= 2`
/// parallel merge workers overlap concurrently inside
/// `merge_workers_parallel` (both on the happy path and on live post-ingest
/// OOM), and that OOM injected *while* sibling merge workers are live
/// cancels and drains all siblings and settles memory reservations to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_parallel_merge_post_ingest_oom_aborts_siblings_and_settles_zero() {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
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

    let ok_peak = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        256 * 1024 * 1024,
    ))));
    let ok_probe = BarrierMergeCapPool::new(ok_peak, false);
    let ok_pool: Arc<dyn MemoryPool> = Arc::clone(&ok_probe) as Arc<dyn MemoryPool>;
    let ok_workers = build_barrier_merge_workers(&spec, &ok_pool);
    ok_probe.armed.store(true, Ordering::SeqCst);
    let (ok_batch, ok_res) = merge_workers_parallel(
        spec.clone(),
        ok_workers,
        AggregateOutputMode::Single,
        Arc::clone(&ok_pool),
        4,
        None,
        None,
    )
    .await
    .expect("happy-path concurrent merge must succeed");
    assert!(
        ok_probe
            .peak_concurrent_merge_workers
            .load(Ordering::SeqCst)
            >= 2
    );
    assert_eq!(ok_batch.num_rows(), 16_000);
    assert_eq!(ok_res.reserved(), ok_batch.get_array_memory_size());
    assert_eq!(ok_pool.reserved(), ok_batch.get_array_memory_size());
    drop(ok_res);
    assert_eq!(ok_pool.reserved(), 0);

    let oom_peak = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        256 * 1024 * 1024,
    ))));
    let oom_probe = BarrierMergeCapPool::new(Arc::clone(&oom_peak), true);
    let oom_pool: Arc<dyn MemoryPool> = Arc::clone(&oom_probe) as Arc<dyn MemoryPool>;
    let oom_workers = build_barrier_merge_workers(&spec, &oom_pool);
    let post_ingest_reserved = oom_pool.reserved();
    assert!(post_ingest_reserved > 0);
    oom_probe.armed.store(true, Ordering::SeqCst);
    let err = merge_workers_parallel(
        spec,
        oom_workers,
        AggregateOutputMode::Single,
        Arc::clone(&oom_pool),
        4,
        None,
        None,
    )
    .await
    .map(|(b, _)| b)
    .expect_err("armed barrier leader must inject ResourcesExhausted during parallel merge");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert!(
        oom_probe
            .peak_concurrent_merge_workers
            .load(Ordering::SeqCst)
            >= 2
    );
    assert_eq!(oom_pool.reserved(), 0);
    assert!(oom_probe.merge_grows_admitted.load(Ordering::SeqCst) >= 1);
    assert!(oom_peak.peak_reserved() >= post_ingest_reserved);
}
