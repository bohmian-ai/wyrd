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
        group_col: Some((0, DataType::Utf8)),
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

#[test]
fn dictionary_encoded_distinct_and_group_keys() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let dict_dt = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
    assert_eq!(
        DistinctValKind::from_data_type(&dict_dt),
        Some(DistinctValKind::Bytes)
    );

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", dict_dt.clone(), true),
        Field::new("key", dict_dt.clone(), true),
        Field::new("val", DataType::Int64, true),
    ]));

    // Batch 1 dictionary: grp values ["a", "b"], key values ["x", "y"] -> "x" is code 0.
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

    // Batch 2 dictionary has REVERSED codes: grp ["b", "a"], key ["y", "x"] -> "x" is code 1!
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

    let spec = FusedDistinctSpec {
        group_col: Some((0, dict_dt.clone())),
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
        group_col: Some((0, DataType::Utf8)),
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

#[test]
fn global_count_distinct_and_riders_single_and_partial_final() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![Some(1)])),
            Arc::new(Int64Array::from(vec![Some(10)])),
        ],
    )
    .expect("batch1");
    let batch2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![Some(2)])),
            Arc::new(Int64Array::from(vec![Some(20)])),
        ],
    )
    .expect("batch2");
    let combined = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![Some(1), Some(2)])),
            Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
        ],
    )
    .expect("combined");

    let make_spec = |mode| FusedDistinctSpec {
        group_col: None,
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

    // 1. Single mode over (1, 10), (2, 20) -> single global row (2, 30, 2).
    let mut single = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        None,
    );
    single.ingest_batch(&combined).expect("single ingest");
    let single_out = single.finish_final().expect("single finish");
    assert_eq!(
        single_out.num_rows(),
        1,
        "global must emit 1 consolidated row"
    );
    assert_eq!(
        single_out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count distinct")
            .value(0),
        2
    );
    assert_eq!(
        single_out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum")
            .value(0),
        30
    );
    assert_eq!(
        single_out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count star")
            .value(0),
        2
    );
    assert_eq!(pool.reserved(), 0);

    // 2. Partial -> Final mode across two partial workers.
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
    assert_eq!(
        final_out.num_rows(),
        1,
        "global Partial->Final must emit 1 consolidated row"
    );
    assert_eq!(
        final_out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count distinct")
            .value(0),
        2
    );
    assert_eq!(
        final_out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum")
            .value(0),
        30
    );
    assert_eq!(
        final_out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count star")
            .value(0),
        2
    );
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn minmax_riders_emit_exact_admitted_arrow_types() {
    use arrow::array::{
        Date32Array, Date64Array, Float32Array, Int8Array, Int16Array, TimestampMicrosecondArray,
        UInt8Array, UInt16Array, UInt32Array,
    };
    use arrow::datatypes::TimeUnit;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let ts_dt = DataType::Timestamp(TimeUnit::Microsecond, Some(Arc::from("UTC")));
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

    let spec = FusedDistinctSpec {
        group_col: None,
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int32,
            val_kind: DistinctValKind::I32,
        }],
        riders: vec![
            RiderColSpec {
                col_idx: Some(1),
                kind: RiderKind::Min {
                    data_type: DataType::Int8,
                },
            },
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Max {
                    data_type: DataType::Int16,
                },
            },
            RiderColSpec {
                col_idx: Some(3),
                kind: RiderKind::Min {
                    data_type: DataType::Int32,
                },
            },
            RiderColSpec {
                col_idx: Some(4),
                kind: RiderKind::Min {
                    data_type: DataType::UInt8,
                },
            },
            RiderColSpec {
                col_idx: Some(5),
                kind: RiderKind::Max {
                    data_type: DataType::UInt16,
                },
            },
            RiderColSpec {
                col_idx: Some(6),
                kind: RiderKind::Max {
                    data_type: DataType::UInt32,
                },
            },
            RiderColSpec {
                col_idx: Some(7),
                kind: RiderKind::Min {
                    data_type: DataType::Float32,
                },
            },
            RiderColSpec {
                col_idx: Some(8),
                kind: RiderKind::Max {
                    data_type: DataType::Date32,
                },
            },
            RiderColSpec {
                col_idx: Some(9),
                kind: RiderKind::Min {
                    data_type: DataType::Date64,
                },
            },
            RiderColSpec {
                col_idx: Some(10),
                kind: RiderKind::Max {
                    data_type: ts_dt.clone(),
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };

    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    agg.ingest_batch(&batch).expect("ingest");
    let out = agg.finish_final().expect("finish");

    assert_eq!(out.num_rows(), 1);
    assert_eq!(out.column(1).data_type(), &DataType::Int8);
    assert_eq!(
        out.column(1)
            .as_any()
            .downcast_ref::<Int8Array>()
            .expect("i8")
            .value(0),
        -5
    );
    assert_eq!(out.column(2).data_type(), &DataType::Int16);
    assert_eq!(
        out.column(2)
            .as_any()
            .downcast_ref::<Int16Array>()
            .expect("i16")
            .value(0),
        200
    );
    assert_eq!(out.column(3).data_type(), &DataType::Int32);
    assert_eq!(
        out.column(3)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("i32")
            .value(0),
        -1000
    );
    assert_eq!(out.column(4).data_type(), &DataType::UInt8);
    assert_eq!(
        out.column(4)
            .as_any()
            .downcast_ref::<UInt8Array>()
            .expect("u8")
            .value(0),
        3
    );
    assert_eq!(out.column(5).data_type(), &DataType::UInt16);
    assert_eq!(
        out.column(5)
            .as_any()
            .downcast_ref::<UInt16Array>()
            .expect("u16")
            .value(0),
        90
    );
    assert_eq!(out.column(6).data_type(), &DataType::UInt32);
    assert_eq!(
        out.column(6)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("u32")
            .value(0),
        900
    );
    assert_eq!(out.column(7).data_type(), &DataType::Float32);
    assert_eq!(
        out.column(7)
            .as_any()
            .downcast_ref::<Float32Array>()
            .expect("f32")
            .value(0),
        1.5_f32
    );
    assert_eq!(out.column(8).data_type(), &DataType::Date32);
    assert_eq!(
        out.column(8)
            .as_any()
            .downcast_ref::<Date32Array>()
            .expect("d32")
            .value(0),
        19_500
    );
    assert_eq!(out.column(9).data_type(), &DataType::Date64);
    assert_eq!(
        out.column(9)
            .as_any()
            .downcast_ref::<Date64Array>()
            .expect("d64")
            .value(0),
        1_000_000
    );
    assert_eq!(out.column(10).data_type(), &ts_dt);
    assert_eq!(
        out.column(10)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("ts")
            .value(0),
        500
    );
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
        group_col: None,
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
        agg.spec.clone(),
        vec![agg],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        1,
        None,
        None,
        None,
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
        group_col: None,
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
        // Region 4 has ONLY NULL distinct values; regions 0..4 have 10 unique users each.
        if region == 4 {
            users.push(None);
        } else {
            users.push(Some(i64::try_from((i / 5) % 10).expect("0..10")));
        }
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

    // 1. Q08-style grouped distinct with 0 riders:
    //    only the all-NULL group (region 4) enters the compact presence table.
    let q08_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q08_agg = FusedDistinctAggregator::new(q08_spec, Arc::clone(&pool), None);
    q08_agg.ingest_batch(&batch).expect("ingest q08");
    assert_eq!(
        q08_agg.worker_group_count(),
        1,
        "grouped 0-rider distinct must track ONLY all-null distinct groups, never 10K raw rows"
    );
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
    assert_eq!(
        q08_map.get(&4),
        Some(&0),
        "all-null distinct group must be preserved with count 0"
    );
    assert_eq!(pool.reserved(), 0);

    // 2. Q09-style grouped distinct WITH SUM, COUNT(*), AVG riders:
    //    folded immediately into 5 worker-local group slots (NOT 10,000 rider rows!).
    let q09_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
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
    let mut q09_agg = FusedDistinctAggregator::new(q09_spec, Arc::clone(&pool), None);
    q09_agg.ingest_batch(&batch).expect("ingest q09");
    assert_eq!(
        q09_agg.worker_group_count(),
        5,
        "Q09 riders must fold immediately into 5 unique group accumulators, never 10K rows"
    );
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

/// Proves generation-based dictionary-code deduplication skips repeated
/// codes before byte resolution/copy/hash for both global (`Q05`) and
/// grouped (`Q10`/`Q13`) dictionary columns while preserving exact
/// cross-dictionary byte equality.
#[test]
fn dict_code_dedup_skips_repeated_codes_and_preserves_cross_dict_equality() {
    use crate::storage::file_cache::UncachedFlatDictReservation;
    use vortex::buffer::Buffer;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // Dict 1: ["alpha", "beta", "gamma"]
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
    // Dict 2: ["gamma", "delta", "alpha"] (overlapping values at different codes!)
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

    // 1. Global string distinct (Q05-style): 2 tiles on dict1 + 1 tile on dict2.
    let global_spec = FusedDistinctSpec {
        group_col: None,
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut g_agg = FusedDistinctAggregator::new(global_spec, Arc::clone(&pool), None);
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
                dict: &dict1,
                codes: tile1,
            })],
        )
        .expect("ingest dict1 tile1");
    // Same dictionary on tile2: all 1,000 codes already seen -> 0 new arena bytes!
    let arena_after_t1 = g_agg.arena_len_bytes();
    assert_eq!(arena_after_t1, b"alphabetagamma".len());
    g_agg
        .ingest_tile(
            1_000,
            &[Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: tile2,
            })],
        )
        .expect("ingest dict1 tile2");
    assert_eq!(
        g_agg.arena_len_bytes(),
        arena_after_t1,
        "second tile sharing dict1 must copy 0 bytes into arena"
    );
    assert_eq!(
        g_agg.dict_code_dedup_skips(),
        1_997,
        "2,000 rows over 3 dict codes must skip 1,997 repeated code lookups"
    );
    // Switch to dict2 (3 codes, 2 overlapping with dict1 + 1 new "delta"):
    let codes_dict2: Vec<u32> = (0..600)
        .map(|i| u32::try_from(i % 3).expect("0..3"))
        .collect();
    g_agg
        .ingest_tile(
            600,
            &[Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &codes_dict2,
                    validity: TileValidity::AllValid,
                },
            })],
        )
        .expect("ingest dict2");
    assert_eq!(
        g_agg.arena_len_bytes(),
        b"alphabetagamma".len() + b"gammadeltaalpha".len(),
        "each dictionary interns each unique code at most once"
    );
    assert_eq!(g_agg.dict_code_dedup_skips(), 1_997 + 597);
    let g_out = g_agg.finish_final().expect("finish global dict");
    let cnts = g_out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    // Exact cross-dictionary union: {"alpha", "beta", "gamma", "delta"} = 4.
    assert_eq!(cnts.value(0), 4);
    assert_eq!(pool.reserved(), 0);

    // 2. Grouped dictionary group-key + dictionary distinct column (Q10/Q13-style):
    //    proves BOTH group and distinct DictCodeCaches skip repeated codes
    //    and preserve cross-dictionary byte equality.
    let grouped_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut grp_agg = FusedDistinctAggregator::new(grouped_spec, Arc::clone(&pool), None);
    let grp_codes_1: Vec<u32> = (0..600)
        .map(|i| u32::try_from(i % 3).expect("0..3"))
        .collect();
    let dist_codes_1: Vec<u32> = (0..600)
        .map(|i| u32::try_from((i / 3) % 3).expect("0..3"))
        .collect();
    grp_agg
        .ingest_tile(
            600,
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict1,
                    codes: PrimitiveTile {
                        values: &grp_codes_1,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::DictFlatU32 {
                    dict: &dict1,
                    codes: PrimitiveTile {
                        values: &dist_codes_1,
                        validity: TileValidity::AllValid,
                    },
                }),
            ],
        )
        .expect("ingest grouped dict1");
    assert_eq!(
        grp_agg.dict_code_dedup_skips(),
        (600 - 3) + (600 - 3),
        "grouped group+distinct dict caches must skip all repeated codes in O(1)"
    );
    let arena_after_dict1 = grp_agg.arena_len_bytes();
    assert_eq!(
        arena_after_dict1,
        b"alphabetagamma".len(),
        "dict group keys use zero-copy DictCodeRef (0 arena bytes); only the Bytes distinct column interns once per unique code"
    );
    // Second tile on dict2 (overlapping "alpha"/"gamma" + new "delta"):
    grp_agg
        .ingest_tile(
            600,
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict2,
                    codes: PrimitiveTile {
                        values: &grp_codes_1,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::DictFlatU32 {
                    dict: &dict2,
                    codes: PrimitiveTile {
                        values: &dist_codes_1,
                        validity: TileValidity::AllValid,
                    },
                }),
            ],
        )
        .expect("ingest grouped dict2");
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
    // "alpha" & "gamma" appear in both dicts -> union of all 4 distinct strings!
    assert_eq!(by_grp.get("alpha"), Some(&4));
    assert_eq!(by_grp.get("gamma"), Some(&4));
    // "beta" only in dict1 -> 3 distinct strings; "delta" only in dict2 -> 3 distinct strings.
    assert_eq!(by_grp.get("beta"), Some(&3));
    assert_eq!(by_grp.get("delta"), Some(&3));
    assert_eq!(pool.reserved(), 0);
}

/// Proves `ingest_tile` retains charged headroom without per-tile shrink
/// thrash and strictly pre-admits both initial scratch and subsequent
/// 8,192-pair block-roll allocations before mutating state.
#[test]
fn no_per_tile_reservation_shrink_thrash_and_tight_oom_pre_admission() {
    use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};

    /// Test-only [`MemoryPool`] wrapper counting grow and shrink calls.
    #[derive(Debug)]
    struct CountingPool {
        /// Underlying greedy memory pool.
        inner: GreedyMemoryPool,
        /// Total `grow` / `try_grow` calls observed.
        grows: AtomicUsize,
        /// Total `shrink` calls observed.
        shrinks: AtomicUsize,
    }

    impl std::fmt::Display for CountingPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "CountingPool")
        }
    }

    impl MemoryPool for CountingPool {
        fn name(&self) -> &'static str {
            "CountingPool"
        }
        fn grow(&self, reservation: &MemoryReservation, additional: usize) {
            self.grows.fetch_add(1, Ordering::Relaxed);
            self.inner.grow(reservation, additional);
        }
        fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
            self.shrinks.fetch_add(1, Ordering::Relaxed);
            self.inner.shrink(reservation, shrink);
        }
        fn try_grow(
            &self,
            reservation: &MemoryReservation,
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
        fn register(&self, consumer: &MemoryConsumer) {
            self.inner.register(consumer);
        }
        fn unregister(&self, consumer: &MemoryConsumer) {
            self.inner.unregister(consumer);
        }
    }

    let counting = Arc::new(CountingPool {
        inner: GreedyMemoryPool::new(64 * 1024 * 1024),
        grows: AtomicUsize::new(0),
        shrinks: AtomicUsize::new(0),
    });
    let pool: Arc<dyn MemoryPool> = Arc::clone(&counting) as Arc<dyn MemoryPool>;
    let spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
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
    assert_eq!(
        counting.shrinks.load(Ordering::Relaxed),
        0,
        "ingest_tile must retain charged headroom and never shrink/regrow per tile"
    );
    let out = agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 8);
    assert_eq!(pool.reserved(), 0);

    // Tight OOM pool fails before initial scratch allocation and settles back to 0.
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

    // Boundary OOM: global integer distinct with a 1 KiB pool accepts the
    // 768-byte initial directories, then MUST refuse the 8,192-pair
    // block roll (`8_192 * 8 = 65_536 B`) BEFORE allocating it.
    let global_spec = FusedDistinctSpec {
        group_col: None,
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
    assert!(
        boundary_agg.all_stream_lasts_none(),
        "stream.last must remain unchanged when block pre-admission fails"
    );
    drop(boundary_agg);
    assert_eq!(boundary_pool.reserved(), 0);

    // Zero-rider presence boundary OOM: pool admits scratch for 1 row
    // (`32 + 8 = 40 B`), then refuses the group-presence table insert.
    let presence_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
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

/// Proves parallel 32-partition merge width-invariance across `W = 1, 2, 4`,
/// bounded eight-way parallel refinement for both `Single`
/// count dedup and `Partial` value dedup on `>= 512K` pairs, and clean
/// cancellation settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_merge_width_invariance_and_large_bucket_dedup() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, false),
    ]));
    let n = 4_000usize;
    let groups: Vec<Option<String>> = (0..n)
        .map(|i| {
            if i % 50 == 0 {
                None
            } else {
                Some(format!("g{}", i % 12))
            }
        })
        .collect();
    let uids: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 12 == 11 {
                None
            } else {
                Some(i64::try_from((i * 17) % 250).expect("fits"))
            }
        })
        .collect();
    let vals: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 19) + 1).expect("fits"))
        .collect();

    let full_batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(groups)),
            Arc::new(Int64Array::from(uids)),
            Arc::new(Int64Array::from(vals)),
        ],
    )
    .expect("full batch");

    let spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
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

    // Independent oracle computed directly from the generated input arrays
    // (not by comparing wider widths only to W=1).
    let mut expected_oracle: HashMap<Option<String>, (i64, i64, i64)> = HashMap::new();
    {
        let mut distinct_sets: HashMap<Option<String>, std::collections::HashSet<i64>> =
            HashMap::new();
        for i in 0..n {
            let g = if i % 50 == 0 {
                None
            } else {
                Some(format!("g{}", i % 12))
            };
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
    }

    for width in [1usize, 2, 4] {
        let chunk_len = n / width;
        let mut workers = Vec::with_capacity(width);
        for w in 0..width {
            let start = w * chunk_len;
            let len = if w + 1 == width { n - start } else { chunk_len };
            let slice = full_batch.slice(start, len);
            let mut agg = FusedDistinctAggregator::new_for_worker(
                spec.clone(),
                Arc::clone(&pool),
                None,
                u32::try_from(w).expect("fits"),
            );
            agg.ingest_batch(&slice).expect("ingest slice");
            workers.push(agg);
        }
        let (out, out_res) = merge_workers_parallel(
            spec.clone(),
            workers,
            AggregateOutputMode::Single,
            Arc::clone(&pool),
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
        let mut map = HashMap::new();
        for r in 0..out.num_rows() {
            let k = (!g_arr.is_null(r)).then(|| g_arr.value(r).to_owned());
            map.insert(k, (d_arr.value(r), s_arr.value(r), c_arr.value(r)));
        }
        assert_eq!(
            map, expected_oracle,
            "parallel merge width={width} must match independent oracle"
        );
    }

    // Parallel owner refinement on >= 512K pairs (`DISTINCT_PARALLEL_THRESHOLD`)
    // for BOTH Single/Final (`dedup_counts`) and Partial (`dedup_values`).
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
    let plan = PartitionPlan::default_plan();
    let seq_ctx = super::DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: plan,
        owner_share: test_owner_share(&pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut seq_total = 0u64;
    DistinctPartitionChunks::I64(vec![pairs.clone()])
        .dedup_counts(&seq_ctx, |(), delta| {
            seq_total += delta;
            Ok(())
        })
        .expect("seq dedup");
    let par_probe = AtomicUsize::new(0);
    let par_ctx = super::DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 12,
        cancel: None,
        partition_plan: plan,
        owner_share: super::bounded_test_share(&pool, 2 << 20),
        phase_grant: None,
        workers_probe: Some(&par_probe),
    };
    let mut par_total = 0u64;
    DistinctPartitionChunks::I64(vec![pairs.clone()])
        .dedup_counts(&par_ctx, |(), delta| {
            par_total += delta;
            Ok(())
        })
        .expect("par dedup");
    assert_eq!(seq_total, 100_000);
    assert_eq!(par_total, seq_total);
    let check_parallel = || {
        assert_eq!(par_ctx.child_workers(), 8);
        let active = par_probe.swap(0, Ordering::SeqCst);
        assert!((2..=8).contains(&active), "active workers: {active}");
        assert_eq!(pool.reserved(), 0);
    };
    check_parallel();

    let mut partial = Vec::new();
    DistinctPartitionChunks::I64(vec![pairs.clone()])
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

    let grouped_pairs: Vec<super::DistinctPair<FusedGroupKey, i64>> = (0..pair_count)
        .map(|i| {
            super::DistinctPair::from_key_val(
                FusedGroupKey::Int64(Some(i64::try_from(i % 16).expect("0..16"))),
                i64::try_from((i / 16) % 2_000).expect("fits"),
                &arena,
                &hasher,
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

    // In-flight inner-loop cancellation proof through the caller-level
    // `DistinctPartitionChunks::dedup_values` entry point: cancel the token
    // from the callback on the first emitted value so `dedup_bucket_with`
    // must observe cancellation at its 4,096-pair inner-loop check mid-bucket
    // (~9,375 pairs per sub-bucket) and settle all reservations back to 0.
    let active_cancel = CancellationToken::new();
    let active_ctx = super::DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: Some(&active_cancel),
        partition_plan: plan,
        owner_share: test_owner_share(&pool, 1),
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
    assert!(
        matches!(cancel_res, Err(DataFusionError::Execution(_))),
        "in-flight inner-loop cancellation must interrupt dedup_values mid-bucket, got {cancel_res:?}"
    );
    assert!(
        emitted_before_cancel > 0 && emitted_before_cancel < 4_096,
        "dedup_values must abort inside the 4,096-pair inner loop (emitted={emitted_before_cancel})"
    );
    assert_eq!(pool.reserved(), 0);

    // Live (non-pre-cancelled) parallel cancellation through
    // `DistinctPartitionChunks::dedup_counts` with `max_dedup_threads = 4`:
    // wait until >= 2 workers have actively started work before cancelling
    // a fresh token, then assert Execution error and 0 settlement.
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
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 4,
        cancel: Some(&live_cancel),
        partition_plan: plan,
        owner_share: par_ctx.owner_share,
        phase_grant: None,
        workers_probe: Some(&live_workers),
    };
    let par_cancel_res =
        DistinctPartitionChunks::I64(vec![pairs]).dedup_counts(&par_cancel_ctx, |(), _| Ok(()));
    cancel_thread.join().expect("cancel trigger thread");
    assert!(
        live_workers.load(Ordering::SeqCst) >= 1,
        "parallel dedup workers must have started before live cancel fired"
    );
    assert!(
        matches!(par_cancel_res, Err(DataFusionError::Execution(_))),
        "live cancelled parallel dedup_counts must return Execution error, got {par_cancel_res:?}"
    );
    assert_eq!(pool.reserved(), 0);
}

/// Proves with a real [`std::sync::Barrier`] rendezvous that `>= 2`
/// parallel merge workers overlap concurrently inside
/// `merge_workers_parallel` (both on the happy path and on live post-ingest
/// OOM), and that OOM injected *while* sibling merge workers are live
/// cancels and drains all siblings and settles memory reservations to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_parallel_merge_post_ingest_oom_aborts_siblings_and_settles_zero() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;

    use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};

    use crate::oracle::fused::test_support::PeakTrackingPool;

    /// Pool wrapper that lets ingest and rider handoff succeed, enforces a
    /// real 2-worker [`Barrier`] rendezvous when `FusedDistinct::merge_partition`
    /// workers enter `try_grow` (recording peak concurrent merge workers),
    /// and optionally injects `ResourcesExhausted` on the barrier leader
    /// while the sibling merge worker is actively live.
    #[derive(Debug)]
    struct BarrierMergeCapPool {
        /// Underlying peak-tracking memory pool.
        inner: Arc<PeakTrackingPool>,
        /// Whether the merge-stage rendezvous probe is armed.
        armed: AtomicBool,
        /// Whether the barrier leader should inject `ResourcesExhausted`
        /// after proving `>= 2` merge workers overlapped.
        fail_on_leader: AtomicBool,
        /// Two-thread barrier proving genuine concurrent merge-worker overlap.
        barrier: Arc<Barrier>,
        /// Number of merge-worker threads that have claimed a slot on `barrier`.
        rendezvous_claimed: AtomicUsize,
        /// Number of merge-worker threads currently inside the rendezvous window.
        in_flight_merge_workers: AtomicUsize,
        /// Peak simultaneous merge-worker threads observed inside the rendezvous window.
        peak_concurrent_merge_workers: AtomicUsize,
        /// Count of merge-partition `try_grow` allocations admitted by sibling
        /// workers during parallel merge.
        merge_grows_admitted: AtomicUsize,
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
        fn grow(&self, reservation: &MemoryReservation, additional: usize) {
            self.inner.grow(reservation, additional);
        }
        fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
            self.inner.shrink(reservation, shrink);
        }
        fn try_grow(
            &self,
            reservation: &MemoryReservation,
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
        fn register(&self, consumer: &MemoryConsumer) {
            self.inner.register(consumer);
        }
        fn unregister(&self, consumer: &MemoryConsumer) {
            self.inner.unregister(consumer);
        }
    }

    let spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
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

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
    ]));

    let build_workers = |pool: &Arc<dyn MemoryPool>| -> Vec<FusedDistinctAggregator> {
        let mut workers = Vec::with_capacity(4);
        for w in 0..4usize {
            let n = 4_000usize;
            let grps: Vec<i64> = (0..n)
                .map(|i| i64::try_from(w * 4_000 + i).expect("fits"))
                .collect();
            let uids: Vec<i64> = (0..n)
                .map(|i| i64::try_from(w * 20_000 + i * 3).expect("fits"))
                .collect();
            let vals: Vec<i64> = vec![7_i64; n];
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(grps)),
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(Int64Array::from(vals)),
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
                .expect("ingest must succeed before merge rendezvous is armed");
            workers.push(agg);
        }
        workers
    };

    // --- Part 1: Happy-path merge-worker concurrency probe (>= 2 workers overlap via Barrier) ---
    let ok_peak = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        256 * 1024 * 1024,
    ))));
    let ok_probe = Arc::new(BarrierMergeCapPool {
        inner: Arc::clone(&ok_peak),
        armed: AtomicBool::new(false),
        fail_on_leader: AtomicBool::new(false),
        barrier: Arc::new(Barrier::new(2)),
        rendezvous_claimed: AtomicUsize::new(0),
        in_flight_merge_workers: AtomicUsize::new(0),
        peak_concurrent_merge_workers: AtomicUsize::new(0),
        merge_grows_admitted: AtomicUsize::new(0),
    });
    let ok_pool: Arc<dyn MemoryPool> = Arc::clone(&ok_probe) as Arc<dyn MemoryPool>;
    let ok_workers = build_workers(&ok_pool);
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
            >= 2,
        "parallel merge must prove >= 2 merge workers overlap concurrently (peak={})",
        ok_probe
            .peak_concurrent_merge_workers
            .load(Ordering::SeqCst)
    );
    assert_eq!(ok_batch.num_rows(), 16_000);
    assert_eq!(ok_res.reserved(), ok_batch.get_array_memory_size());
    assert_eq!(ok_pool.reserved(), ok_batch.get_array_memory_size());
    drop(ok_res);
    assert_eq!(ok_pool.reserved(), 0);

    // --- Part 2: Live post-ingest OOM injected at the 2-worker Barrier rendezvous ---
    let oom_peak = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        256 * 1024 * 1024,
    ))));
    let oom_probe = Arc::new(BarrierMergeCapPool {
        inner: Arc::clone(&oom_peak),
        armed: AtomicBool::new(false),
        fail_on_leader: AtomicBool::new(true),
        barrier: Arc::new(Barrier::new(2)),
        rendezvous_claimed: AtomicUsize::new(0),
        in_flight_merge_workers: AtomicUsize::new(0),
        peak_concurrent_merge_workers: AtomicUsize::new(0),
        merge_grows_admitted: AtomicUsize::new(0),
    });
    let oom_pool: Arc<dyn MemoryPool> = Arc::clone(&oom_probe) as Arc<dyn MemoryPool>;
    let oom_workers = build_workers(&oom_pool);
    let post_ingest_reserved = oom_pool.reserved();
    assert!(
        post_ingest_reserved > 0,
        "workers must hold live ingest reservations before merge"
    );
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
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert!(
        oom_probe
            .peak_concurrent_merge_workers
            .load(Ordering::SeqCst)
            >= 2,
        "OOM must fire only after >= 2 merge workers genuinely overlapped via Barrier (peak={})",
        oom_probe
            .peak_concurrent_merge_workers
            .load(Ordering::SeqCst)
    );
    assert_eq!(
        oom_pool.reserved(),
        0,
        "all ingest, handoff, and sibling merge reservations must settle to 0 after merge OOM"
    );
    assert!(
        oom_probe.merge_grows_admitted.load(Ordering::SeqCst) >= 1,
        "sibling merge worker must have admitted a live merge reservation before unwinding"
    );
    assert!(oom_peak.peak_reserved() >= post_ingest_reserved);
}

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
        group_col: Some((0, DataType::Int64)),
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

/// Proves fused Top-K distinct-fold merge emits `output_rows == limit` in
/// exact primary + key tie-break order (covering `DESC`, `ASC`, `OFFSET`,
/// `NULLS FIRST`, distinct-count and rider ordering), ignores `top_k` in
/// `Partial` mode, and strictly reduces peak memory vs unbounded full-batch
/// string emission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fused_top_k_distinct_fold_emits_exact_limit_ordering_tiebreak_and_bounded_memory() {
    use arrow::array::{ArrayRef, StringViewArray};

    use crate::oracle::fused::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let num_groups = 1_500usize;
    let pad = "x".repeat(2_048);
    let mut grp_vals: Vec<Option<String>> = Vec::with_capacity(num_groups * 4 + 2);
    let mut dist_vals: Vec<Option<i64>> = Vec::with_capacity(num_groups * 4 + 2);
    let mut rider_vals: Vec<Option<i64>> = Vec::with_capacity(num_groups * 4 + 2);

    // Include a NULL group with 3 distinct values and NULL rider sum.
    for d in 0..3_i64 {
        grp_vals.push(None);
        dist_vals.push(Some(d));
        rider_vals.push(None);
    }

    // Construct deterministic groups with intentional ties on both
    // distinct_count (`(g % 11) + 1`) and rider sum so tie-breaking is
    // strictly exercised.
    let mut expected_all: Vec<(Option<String>, i64, Option<i64>, i64)> =
        Vec::with_capacity(num_groups + 1);
    expected_all.push((None, 3, None, 3));
    for g in 0..num_groups {
        let name = format!("grp-{g:05}-{pad}");
        let uniq = i64::try_from((g % 11) + 1).expect("fits");
        let mut sum = 0_i64;
        let mut cnt = 0_i64;
        for d in 0..uniq {
            grp_vals.push(Some(name.clone()));
            dist_vals.push(Some(d));
            let rv = i64::try_from((g % 7) + 1).expect("fits");
            rider_vals.push(Some(rv));
            sum += rv;
            cnt += 1;
        }
        // Add one duplicate distinct value to verify rider multiplicity
        // stays exact under Top-K merge.
        grp_vals.push(Some(name.clone()));
        dist_vals.push(Some(0));
        rider_vals.push(Some(10));
        sum += 10;
        cnt += 1;
        expected_all.push((Some(name), uniq, Some(sum), cnt));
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
                grp_vals.iter().map(|s| s.as_deref()).collect::<Vec<_>>(),
            )) as ArrayRef,
            Arc::new(Int64Array::from(dist_vals)) as ArrayRef,
            Arc::new(Int64Array::from(rider_vals)) as ArrayRef,
        ],
    )
    .expect("batch");

    let spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8View)),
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

    let run_with_top_k = |top_k: Option<DistinctTopKSpec>, mode: AggregateOutputMode| {
        let batch = batch.clone();
        let spec = spec.clone();
        async move {
            let ingest_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let merge_inner: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let merge_tracker = Arc::new(PeakTrackingPool::new(merge_inner));
            let merge_pool: Arc<dyn MemoryPool> = merge_tracker.clone();
            let mut workers = Vec::with_capacity(2);
            let chunk = batch.num_rows().div_ceil(2);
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
                spec,
                workers,
                mode,
                Arc::clone(&merge_pool),
                2,
                None,
                top_k,
            )
            .await
            .expect("merge");
            assert_eq!(
                ingest_pool.reserved(),
                0,
                "all ingest reservations must settle to 0"
            );
            assert_eq!(
                out_res.reserved(),
                out.get_array_memory_size(),
                "emitted output batch reservation must stay retained until drop"
            );
            drop(out_res);
            assert_eq!(
                merge_pool.reserved(),
                0,
                "all merge/emission reservations must settle to 0"
            );
            (out, merge_tracker.peak_reserved())
        }
    };

    // 1. ORDER BY COUNT(DISTINCT uid) DESC, grp ASC NULLS LAST LIMIT 10
    let tk_desc = DistinctTopKSpec {
        limit: 10,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let (out_topk, peak_topk) = run_with_top_k(Some(tk_desc), AggregateOutputMode::Single).await;
    assert_eq!(out_topk.num_rows(), 10);

    let mut exp_desc = expected_all.clone();
    exp_desc.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => x.cmp(y),
        })
    });
    let g_col = out_topk
        .column(0)
        .as_any()
        .downcast_ref::<StringViewArray>()
        .expect("grp");
    let d_col = out_topk
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let s_col = out_topk
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let c_col = out_topk
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    for (r, exp) in exp_desc.iter().take(10).enumerate() {
        let actual_g = (!g_col.is_null(r)).then(|| g_col.value(r).to_owned());
        let actual_s = (!s_col.is_null(r)).then(|| s_col.value(r));
        assert_eq!((actual_g, d_col.value(r), actual_s, c_col.value(r)), *exp);
    }

    // 2. ORDER BY SUM(val) ASC NULLS FIRST, grp DESC LIMIT 7 OFFSET 4
    let tk_rider = DistinctTopKSpec {
        limit: 7,
        offset: 4,
        order_by: DistinctTopKOrderBy::Rider(0),
        descending: false,
        nulls_first: true,
        key_tie_break: Some((true, false)),
    };
    let (out_rider, _) = run_with_top_k(Some(tk_rider), AggregateOutputMode::Final).await;
    assert_eq!(out_rider.num_rows(), 7);
    let mut exp_rider = expected_all.clone();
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
    let g_col = out_rider
        .column(0)
        .as_any()
        .downcast_ref::<StringViewArray>()
        .expect("grp");
    let d_col = out_rider
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let s_col = out_rider
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let c_col = out_rider
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt");
    for (r, exp) in exp_rider.iter().skip(4).take(7).enumerate() {
        let actual_g = (!g_col.is_null(r)).then(|| g_col.value(r).to_owned());
        let actual_s = (!s_col.is_null(r)).then(|| s_col.value(r));
        assert_eq!((actual_g, d_col.value(r), actual_s, c_col.value(r)), *exp);
    }

    // 3. Peak memory under fused Top-K must be strictly lower than
    //    unbounded full-batch emission (which materializes all 2,001 long
    //    StringView groups).
    let (out_full, peak_full) = run_with_top_k(None, AggregateOutputMode::Single).await;
    assert_eq!(out_full.num_rows(), num_groups + 1);
    assert!(
        peak_topk < peak_full,
        "fused Top-K peak ({peak_topk} B) must be strictly below unbounded full-batch peak ({peak_full} B)"
    );

    // 4. Partial mode MUST ignore top_k and emit all groups.
    let (out_partial, _) = run_with_top_k(Some(tk_desc), AggregateOutputMode::Partial).await;
    assert_eq!(
        out_partial.num_rows(),
        num_groups + 1,
        "Partial mode must never apply Top-K truncation"
    );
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

    // 500 unique (i64 group_key, i64 distinct_val) pairs interleaved 20x
    // in round-robin order -> 10,000 rows, ZERO adjacent duplicates!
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
        group_col: Some((0, DataType::Int64)),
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

    assert!(
        agg.total_dedup_front_hits() > (total_rows - unique_pairs) * 9 / 10,
        "direct-mapped dedup front must absorb >90% of non-adjacent duplicates (got {} of {})",
        agg.total_dedup_front_hits(),
        total_rows - unique_pairs
    );
    assert!(
        agg.total_scattered_pairs() < total_rows / 5,
        "direct-mapped dedup front must drastically reduce SWWC scatter (scattered {} of {} rows)",
        agg.total_scattered_pairs(),
        total_rows
    );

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
        assert_eq!(d_col.value(r), 10, "each of 50 groups has 10 unique vals");
        assert_eq!(
            c_col.value(r),
            200,
            "rider COUNT(*) preserves 20x multiplicity"
        );
        assert_eq!(s_col.value(r), 600, "rider SUM preserves 20x multiplicity");
    }
    assert!(tracker.peak_reserved() > 0);
    assert_eq!(pool.reserved(), 0);

    // Verify fixed-capacity direct-mapped overwrite behavior (> LOCAL_DEDUP_DIRECT_SLOTS
    // unique pairs) followed by hot repeats: must NEVER permanently bypass,
    // capacity stays fixed at LOCAL_DEDUP_DIRECT_SLOTS, and exact counts + riders match.
    let big_n = super::LOCAL_DEDUP_DIRECT_SLOTS + 4_000;
    let hot_repeats = 2_000usize;
    let mut big_grps: Vec<i64> = (0..big_n)
        .map(|i| i64::try_from(i % 10).expect("fits"))
        .collect();
    let mut big_vals: Vec<i64> = (0..big_n)
        .map(|i| i64::try_from(i).expect("fits"))
        .collect();
    let mut big_riders = vec![1_i64; big_n];
    // Append non-adjacent repeats of hot pairs AFTER exceeding slot count.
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
    let mut big_agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    big_agg.ingest_batch(&big_batch).expect("ingest high-card");
    assert!(
        big_agg.max_dedup_front_len() <= super::LOCAL_DEDUP_DIRECT_SLOTS,
        "dedup front occupied slots ({}) must remain bounded at <= {}",
        big_agg.max_dedup_front_len(),
        super::LOCAL_DEDUP_DIRECT_SLOTS
    );
    assert_eq!(
        big_agg.max_dedup_front_capacity(),
        super::LOCAL_DEDUP_DIRECT_SLOTS,
        "direct-mapped dedup front capacity must remain fixed at {}",
        super::LOCAL_DEDUP_DIRECT_SLOTS
    );
    assert!(
        big_agg.total_dedup_front_evictions() > 0,
        "exceeding LOCAL_DEDUP_DIRECT_SLOTS must trigger direct-mapped evictions"
    );
    assert!(
        big_agg.total_dedup_front_hits() >= hot_repeats / 2,
        "direct-mapped front must continue absorbing hot repeats after >LOCAL_DEDUP_DIRECT_SLOTS unique pairs (hits={})",
        big_agg.total_dedup_front_hits()
    );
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
    assert_eq!(
        usize::try_from(sum_distincts).expect("non-negative"),
        big_n,
        "direct-mapped overwrite must preserve exact distinct counts"
    );
    assert_eq!(
        usize::try_from(sum_counts).expect("non-negative"),
        big_n + hot_repeats,
        "rider COUNT(*) must count every row including locally deduplicated repeats"
    );
    assert_eq!(pool.reserved(), 0);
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
        group_col: Some((0, DataType::Utf8View)),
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
    let (fused, res_out) = super::convert_int64_merged_groups_admitted(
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
    let Err(err) = super::convert_int64_merged_groups_admitted(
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

/// Proves `Q13`-style string-grouped `COUNT(DISTINCT UserID)` memoizes
/// `code -> ArenaStr` (and `code -> group_slot` when riders are present)
/// across multiple overlapping dictionary slices with `SearchPhrase <> ''`
/// filtered rows, duplicate `(SearchPhrase, UserID)` pairs, and `NULL`
/// distinct values.
#[test]
fn q13_dict_grouped_distinct_memoizes_codes_and_slots_across_slices() {
    use std::collections::{HashMap, HashSet};

    use crate::storage::file_cache::UncachedFlatDictReservation;
    use vortex::buffer::Buffer;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // Slice 1 dict: ["", "shoes", "laptop", "camera"] (code 0 is "" and filtered out).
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
    // Slice 2 dict: ["camera", "phone", "shoes"] (overlapping values at different codes).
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

    // Build filtered (SearchPhrase <> '') inputs across 2 slices with repeated pairs.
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

    // Compute exact reference map.
    let mut ref_distinct: HashMap<&str, HashSet<i64>> = HashMap::new();
    let mut ref_count: HashMap<&str, i64> = HashMap::new();
    let mut ref_sum: HashMap<&str, i64> = HashMap::new();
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

    // 1. Pure Q13 shape (num_riders == 0, num_distincts == 1): fused dict-group path.
    let q13_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q13_agg = FusedDistinctAggregator::new(q13_spec, Arc::clone(&pool), None);
    q13_agg
        .ingest_tile(
            s1_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict1,
                    codes: PrimitiveTile {
                        values: &s1_codes,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &s1_uids,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("ingest q13 slice1");
    q13_agg
        .ingest_tile(
            s2_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict2,
                    codes: PrimitiveTile {
                        values: &s2_codes,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &s2_uids,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("ingest q13 slice2");
    assert_eq!(
        q13_agg.dict_code_dedup_skips(),
        (s1_codes.len() - 3) + (s2_codes.len() - 3),
        "every repeated dict code across both slices must hit the per-slice cache"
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
    assert_eq!(q13_out.num_rows(), ref_distinct.len());
    for r in 0..q13_out.num_rows() {
        let k = keys.value(r);
        assert_eq!(
            cnts.value(r),
            i64::try_from(ref_distinct[k].len()).expect("fits")
        );
    }
    assert_eq!(pool.reserved(), 0);

    // 2. Dict-grouped with riders (code -> group_slot memoization path).
    let rider_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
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
    let mut r_agg = FusedDistinctAggregator::new(rider_spec, Arc::clone(&pool), None);
    r_agg
        .ingest_tile(
            s1_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict1,
                    codes: PrimitiveTile {
                        values: &s1_codes,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &s1_uids,
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &s1_vals,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("ingest rider slice1");
    r_agg
        .ingest_tile(
            s2_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict2,
                    codes: PrimitiveTile {
                        values: &s2_codes,
                        validity: TileValidity::AllValid,
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &s2_uids,
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &s2_vals,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("ingest rider slice2");
    assert_eq!(
        r_agg.dict_code_dedup_skips(),
        (s1_codes.len() - 3) + (s2_codes.len() - 3),
        "dict-grouped riders must reuse memoized code -> (ArenaStr, group_slot)"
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
    assert_eq!(r_out.num_rows(), ref_distinct.len());
    for r in 0..r_out.num_rows() {
        let k = r_keys.value(r);
        assert_eq!(
            r_dist.value(r),
            i64::try_from(ref_distinct[k].len()).expect("fits")
        );
        assert_eq!(r_cnt.value(r), ref_count[k]);
        assert_eq!(r_sum.value(r), ref_sum[k]);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Proves `Q08`/`Q09` direct-mapped local pair dedup and dense small-int
/// group slot lookup preserve exact `SUM`/`COUNT`/`AVG` rider totals across
/// every row (including locally deduplicated repeats) and exact distinct
/// counts across high-skew and high-cardinality inputs.
#[test]
fn q08_q09_direct_mapped_dedup_and_dense_int_groups_preserve_riders_and_exact_counts() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::{ArrayRef, Float64Array};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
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

    // Mix dense small-int group keys (0..64) and out-of-range keys (50_000..50_004)
    // with >LOCAL_DEDUP_DIRECT_SLOTS unique pairs plus heavy hot-pair skew.
    let mut grps = Vec::new();
    let mut uids = Vec::new();
    let mut vals = Vec::new();
    // High-cardinality phase (> LOCAL_DEDUP_DIRECT_SLOTS).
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
    // High-skew repeat phase (interleaved so 1-register cache misses, direct-mapped hits).
    for rep in 0..4_096usize {
        let g = i64::try_from(rep % 8).expect("fits");
        let u = i64::try_from(rep % 32).expect("fits");
        grps.push(g);
        uids.push(u);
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
    assert!(
        agg.total_dedup_front_hits() >= 3_000,
        "direct-mapped front must absorb hot repeats after high-card phase (hits={})",
        agg.total_dedup_front_hits()
    );

    let out = agg.finish_final().expect("finish q08/q09");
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
        assert!(
            (a_col.value(r) - expected_avg).abs() < 1e-9,
            "AVG rider mismatch for group {g}: got {}, expected {expected_avg}",
            a_col.value(r)
        );
    }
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
        group_col: Some((0, DataType::Int64)),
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
        group_col: Some((0, DataType::Utf8)),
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
        group_col: Some((0, DataType::Int64)),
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
#[tokio::test]
async fn section_d_hash_reuse_grouped_distinct_invariants_and_partial_final_parity() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::ArrayRef;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};

    // Ground-truth accumulator: grp -> (d0_set, d1_set, sum, count_star, count_val).
    #[derive(Default)]
    struct ExpectedGroup {
        d0: HashSet<i64>,
        d1: HashSet<String>,
        sum: i64,
        has_sum: bool,
        count_star: i64,
        count_val: i64,
    }
    type GroupResultRow = (i64, i64, Option<i64>, i64, i64);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let single_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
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
        output_mode: AggregateOutputMode::Single,
    };
    let mut partial_spec = single_spec.clone();
    partial_spec.output_mode = AggregateOutputMode::Partial;
    let mut final_spec = single_spec.clone();
    final_spec.output_mode = AggregateOutputMode::Final;

    let mut expected: HashMap<Option<String>, ExpectedGroup> = HashMap::new();

    // Build two distinct FlatDicts sharing the exact same semantic group strings
    // under reversed code ordering to verify cross-dictionary group ownership.
    let dict_a_strs = ["skew_hot", "all_null_grp", "cross_dict_a", "cross_dict_b"];
    let dict_b_strs = ["cross_dict_b", "cross_dict_a", "all_null_grp", "skew_hot"];
    let build_flat = |strs: &[&str]| -> RetainedFlatDict {
        let mut offsets = Vec::with_capacity(strs.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in strs {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("fits"));
        }
        RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: vortex::buffer::Buffer::from_iter(offsets),
                bytes,
                is_binary: false,
                is_sorted: false,
                empty_code: None,
            },
            reservation: None,
        }))
    };
    let flat_a = build_flat(&dict_a_strs);
    let flat_b = build_flat(&dict_b_strs);

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Utf8, true),
        Field::new("d0", DataType::Int64, true),
        Field::new("d1", DataType::Utf8, true),
        Field::new("r", DataType::Int64, true),
    ]));

    // Build per-worker batches (3 workers).
    // Worker 0 + Worker 1: heavily skewed "skew_hot" (> DISTINCT_DIRECT_THRESHOLD
    // pairs total so 64-sub-bucket scatter + dedup_bucket_with execute), plus
    // many groups ("g_000".."g_249"), plus all-null distinct group, plus NULL group.
    let mut worker_batches: Vec<Vec<RecordBatch>> = vec![Vec::new(), Vec::new(), Vec::new()];
    for (w, w_batches) in worker_batches.iter_mut().enumerate() {
        let mut grps: Vec<Option<String>> = Vec::new();
        let mut d0s: Vec<Option<i64>> = Vec::new();
        let mut d1s: Vec<Option<String>> = Vec::new();
        let mut rs: Vec<Option<i64>> = Vec::new();

        // 1. Heavily skewed group "skew_hot" with repeated pairs across workers
        //    and NULLs on one or both distinct domains (riders still count every row!).
        let skew_rows = if w < 2 { 20_000 } else { 10_000 };
        for i in 0..skew_rows {
            let d0 = if i % 11 == 0 {
                None
            } else {
                Some(i64::try_from((i + w * 500) % 9_000).expect("fits"))
            };
            let d1 = if i % 13 == 0 {
                None
            } else {
                Some(format!("val_{}", (i + w * 300) % 4_500))
            };
            let r = if i % 17 == 0 { None } else { Some(3) };
            grps.push(Some("skew_hot".to_owned()));
            d0s.push(d0);
            d1s.push(d1);
            rs.push(r);
        }

        // 2. Many groups ("g_000".."g_249") with overlapping pairs across workers.
        for g in 0..250usize {
            for j in 0..8usize {
                let g_name = format!("g_{g:03}");
                let d0 = Some(i64::try_from((g * 10 + j + w) % 12).expect("fits"));
                let d1 = Some(format!("s_{}", (j + w) % 5));
                grps.push(Some(g_name));
                d0s.push(d0);
                d1s.push(d1);
                rs.push(Some(5));
            }
        }

        // 3. All-NULL distinct group: MUST survive with COUNT(DISTINCT) = 0, full riders.
        for _ in 0..10 {
            grps.push(Some("all_null_grp".to_owned()));
            d0s.push(None);
            d1s.push(None);
            rs.push(Some(7));
        }

        // 4. SQL NULL group key with duplicate + NULL distinct values.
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

    // Also ingest a dictionary-encoded tile on worker 0 (flat_a) and worker 2 (flat_b)
    // for the same semantic groups under reversed code assignments.
    let dict_codes_a: Vec<u32> = vec![0, 1, 2, 3, 2, 3, 0, 1];
    let dict_codes_b: Vec<u32> = vec![3, 2, 1, 0, 1, 0, 3, 2]; // same semantic strings!
    let dict_d0: Vec<i64> = vec![101, 0, 202, 303, 202, 304, 101, 0];
    let dict_d0_valid: Vec<bool> = vec![true, false, true, true, true, true, true, false];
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
    let dict_r: Vec<i64> = vec![10, 20, 30, 40, 50, 60, 70, 80];
    for (strs, codes) in [(&dict_a_strs, &dict_codes_a), (&dict_b_strs, &dict_codes_b)] {
        for r in 0..codes.len() {
            let g = Some(strs[codes[r] as usize].to_owned());
            let e = expected.entry(g).or_default();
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

    let ingest_dict_tile =
        |agg: &mut FusedDistinctAggregator, flat: &RetainedFlatDict, codes: &[u32]| {
            let d1_arr: ArrayRef = Arc::new(StringArray::from(dict_d1_strs.clone()));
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
        };

    // Run Single mode across 3 workers.
    let mut single_workers: Vec<FusedDistinctAggregator> = (0..3u32)
        .map(|id| {
            FusedDistinctAggregator::new_for_worker(
                single_spec.clone(),
                Arc::clone(&pool),
                None,
                id,
            )
        })
        .collect();
    for w in 0..3usize {
        for b in &worker_batches[w] {
            single_workers[w].ingest_batch(b).expect("single ingest");
        }
    }
    ingest_dict_tile(&mut single_workers[0], &flat_a, &dict_codes_a);
    ingest_dict_tile(&mut single_workers[2], &flat_b, &dict_codes_b);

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

    // Run Partial -> Final mode across the same 3 workers.
    let mut partial_states = Vec::new();
    for (w, w_batches) in worker_batches.iter().enumerate() {
        let mut p_agg = FusedDistinctAggregator::new_for_worker(
            partial_spec.clone(),
            Arc::clone(&pool),
            None,
            u32::try_from(w).expect("fits"),
        );
        for b in w_batches {
            p_agg.ingest_batch(b).expect("partial ingest");
        }
        if w == 0 {
            ingest_dict_tile(&mut p_agg, &flat_a, &dict_codes_a);
        } else if w == 2 {
            ingest_dict_tile(&mut p_agg, &flat_b, &dict_codes_b);
        }
        partial_states.push(p_agg.finish_partial().expect("finish partial"));
    }
    let mut final_agg = FusedDistinctAggregator::new(final_spec, Arc::clone(&pool), None);
    for st in partial_states {
        final_agg.merge_partial(st).expect("merge partial");
    }
    let final_out = final_agg.finish_final().expect("finish final");

    let extract_rows = |batch: &RecordBatch| -> HashMap<Option<String>, GroupResultRow> {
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
    };

    let single_map = extract_rows(&single_out);
    let final_map = extract_rows(&final_out);
    assert_eq!(single_map.len(), expected.len());
    assert_eq!(
        single_map, final_map,
        "Single and Partial->Final must match"
    );

    for (k, exp) in &expected {
        let act = single_map
            .get(k)
            .unwrap_or_else(|| panic!("missing group {k:?}"));
        assert_eq!(
            *act,
            (
                i64::try_from(exp.d0.len()).expect("fits"),
                i64::try_from(exp.d1.len()).expect("fits"),
                exp.has_sum.then_some(exp.sum),
                exp.count_star,
                exp.count_val,
            ),
            "mismatch for group {k:?}"
        );
    }
    // Explicitly assert all-NULL distinct group survived with 0 distinct counts.
    let all_null = single_map
        .get(&Some("all_null_grp".to_owned()))
        .expect("all_null_grp must survive");
    assert_eq!(all_null.0, 0);
    assert_eq!(all_null.1, 0);
    assert!(all_null.3 > 0);

    drop(single_out);
    drop(single_res);
    drop(final_out);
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

/// Refined counts fit a small owner share. Each mode refuses below its own minimum.
#[test]
fn section_d_carried_pair_hash_tight_budget_refusal_settles_zero() {
    use super::super::merge::{BYTE_HASHER_SEED, ByteArena, Int64GroupKey};
    use super::{DedupContext, DistinctPair, DistinctPartitionChunks};

    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::default_plan();

    // Four pairs fit at a time, so this input requires repeated subdivision.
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

    let n_sub = 32_768 + 256;
    let sub_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..n_sub)
        .map(|i| {
            DistinctPair::from_key_val(
                Int64GroupKey(Some(i64::from(i % 32))),
                i64::from(i),
                &arena,
                &hasher,
            )
        })
        .collect();
    let sb_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    let sb_ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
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
        arena: &arena,
        hasher: &hasher,
        memory_pool: &sub_tiny_pool,
        ingest_res: None,
        max_dedup_threads: 2,
        cancel: None,
        partition_plan: plan,
        owner_share: test_owner_share(&sub_tiny_pool, 1),
        phase_grant: None,
        workers_probe: Some(&workers),
    };
    // Two parallel leaves split the serial share below the count minimum.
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
        group_col: Some((0, DataType::UInt64)),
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
        group_col: None,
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

/// Verifies parallel partition scheduling for
/// heavy grouped `COUNT(DISTINCT)` + ordinary riders:
/// - Zipf heavy-hitter fixture (1 heavy group with ~70% of rows + 64 small
///   groups + `NULL` group + all-`NULL`-distinct group, `cpu_budget = 4`).
/// - Checks parallel admission for independent populated partitions.
/// - Asserts exact row-by-row parity (distinct counts + `COUNT(*)`, `SUM`,
///   `MIN`, `MAX`, `AVG` riders) against both single-threaded
///   `FusedDistinctAggregator` and ordinary DataFusion SQL execution.
/// - Verifies Top-K pushdown (`LIMIT 5 OFFSET 1`), `Partial` -> `Final`
///   mode, and tight-pool OOM refusal all preserve exactness and
///   `pool.reserved() == 0`.
#[tokio::test]
async fn skewed_grouped_merge_parity_topk_partial_oom() {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;

    use datafusion::arrow::array::{Array, Float64Array, Int64Array};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::record_batch::RecordBatch;
    use datafusion::datasource::MemTable;
    use datafusion::prelude::SessionContext;

    use super::super::merge::{DistinctTopKOrderBy, DistinctTopKSpec, RiderKind};
    use super::super::spec::AggregateOutputMode;
    use super::{
        DistinctColSpec, DistinctValKind, FusedDistinctAggregator, FusedDistinctSpec,
        GroupedMergeDiagnostics, RiderColSpec, merge_workers_parallel_impl,
    };

    type RowTuple = (i64, i64, Option<i64>, Option<i64>, Option<i64>, Option<u64>);

    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("d", DataType::Int64, true),
        Field::new("m", DataType::Int64, true),
    ]));

    // Build 4 worker batches:
    // - Heavy group `229`: 14,000 rows (~70%), 4,000 unique `d` values + NULL `d`s.
    // - 64 small groups `1..=64`: 5,760 rows (90 rows each, spanning partitions).
    // - NULL group: 160 rows (mixed non-null and NULL `d`s).
    // - Group `999`: 80 rows with 100% NULL `d`s (rider-only group, distinct count == 0).
    let mut all_g: Vec<Option<i64>> = Vec::with_capacity(20_000);
    let mut all_d: Vec<Option<i64>> = Vec::with_capacity(20_000);
    let mut all_m: Vec<Option<i64>> = Vec::with_capacity(20_000);

    for i in 0..14_000_i64 {
        all_g.push(Some(229));
        if i % 25 == 0 {
            all_d.push(None);
        } else {
            all_d.push(Some((i * 131 + 17) % 4_000));
        }
        all_m.push(if i % 19 == 0 {
            None
        } else {
            Some((i % 100) - 30)
        });
    }
    for g in 1..=64_i64 {
        for j in 0..90_i64 {
            all_g.push(Some(g));
            if j % 15 == 0 {
                all_d.push(None);
            } else {
                all_d.push(Some((g * 1_000) + ((j * 7) % 37)));
            }
            all_m.push(Some(g * 10 + j));
        }
    }
    for j in 0..160_i64 {
        all_g.push(None);
        all_d.push(if j % 5 == 0 { None } else { Some(j % 41) });
        all_m.push(if j % 7 == 0 { None } else { Some(j - 50) });
    }
    for j in 0..80_i64 {
        all_g.push(Some(999));
        all_d.push(None);
        all_m.push(Some(j + 1));
    }

    // Split interleaved across 4 worker batches so every worker sees heavy + small groups.
    let mut worker_batches: Vec<RecordBatch> = Vec::with_capacity(4);
    for w in 0..4usize {
        let mut g_col = Vec::new();
        let mut d_col = Vec::new();
        let mut m_col = Vec::new();
        for idx in (w..all_g.len()).step_by(4) {
            g_col.push(all_g[idx]);
            d_col.push(all_d[idx]);
            m_col.push(all_m[idx]);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(g_col)),
                Arc::new(Int64Array::from(d_col)),
                Arc::new(Int64Array::from(m_col)),
            ],
        )
        .expect("worker batch");
        worker_batches.push(batch);
    }

    let make_spec = |output_mode: AggregateOutputMode| FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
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
            RiderColSpec {
                col_idx: Some(2),
                kind: RiderKind::Avg {
                    input_type: DataType::Int64,
                },
            },
        ],
        output_mode,
    };

    let extract_map = |batches: &[RecordBatch]| -> HashMap<Option<i64>, RowTuple> {
        let mut map = HashMap::new();
        for b in batches {
            let g = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("grp");
            let cd = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cd");
            let cs = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cs");
            let sum = b
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            let min = b
                .column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("min");
            let max = b
                .column(5)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("max");
            let avg = b
                .column(6)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg");
            for r in 0..b.num_rows() {
                let key = if g.is_null(r) { None } else { Some(g.value(r)) };
                let avg_bits = if avg.is_null(r) {
                    None
                } else {
                    Some((avg.value(r) * 1_000_000.0).round().to_bits())
                };
                let prev = map.insert(
                    key,
                    (
                        cd.value(r),
                        cs.value(r),
                        if sum.is_null(r) {
                            None
                        } else {
                            Some(sum.value(r))
                        },
                        if min.is_null(r) {
                            None
                        } else {
                            Some(min.value(r))
                        },
                        if max.is_null(r) {
                            None
                        } else {
                            Some(max.value(r))
                        },
                        avg_bits,
                    ),
                );
                assert!(prev.is_none(), "duplicate group key {key:?}");
            }
        }
        map
    };

    // 1. Reference oracle: ordinary DataFusion SQL execution.
    let df_ctx = SessionContext::new();
    let mem_table =
        MemTable::try_new(Arc::clone(&schema), vec![worker_batches.clone()]).expect("mem");
    df_ctx
        .register_table("t", Arc::new(mem_table))
        .expect("reg");
    let df_batches = df_ctx
        .sql("SELECT grp, COUNT(DISTINCT d), COUNT(*), SUM(m), MIN(m), MAX(m), AVG(m) FROM t GROUP BY grp")
        .await
        .expect("sql")
        .collect()
        .await
        .expect("collect df");
    let expected_df = extract_map(&df_batches);
    assert_eq!(expected_df.len(), 67); // 229 + 1..=64 + NULL + 999
    assert_eq!(expected_df.get(&Some(999)).expect("999").0, 0);

    // 2. Single-threaded FusedDistinctAggregator baseline.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let mut single_agg = FusedDistinctAggregator::new(
        make_spec(AggregateOutputMode::Single),
        Arc::clone(&pool),
        None,
    );
    for b in &worker_batches {
        single_agg.ingest_batch(b).expect("single ingest");
    }
    let single_out = single_agg.finish_final().expect("single finish");
    let expected_single = extract_map(&[single_out]);
    assert_eq!(expected_single, expected_df);
    assert_eq!(pool.reserved(), 0);

    // 3. Parallel grouped merge with four available workers.
    let build_workers = |mode: AggregateOutputMode, p: &Arc<dyn MemoryPool>| {
        let spec = make_spec(mode);
        let mut ws = Vec::with_capacity(4);
        for (w, b) in worker_batches.iter().enumerate() {
            let mut agg = FusedDistinctAggregator::new_for_worker(
                spec.clone(),
                Arc::clone(p),
                None,
                u32::try_from(w).expect("w fits u32"),
            );
            agg.ingest_batch(b).expect("worker ingest");
            ws.push(agg);
        }
        ws
    };

    let diag = Arc::new(GroupedMergeDiagnostics::default());
    let (par_out, par_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Single),
        build_workers(AggregateOutputMode::Single, &pool),
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
        Some(Arc::clone(&diag)),
    )
    .await
    .expect("skew parallel merge");
    assert!(diag.partitions.load(Ordering::Relaxed) >= 2);
    assert_eq!(
        diag.owners.load(Ordering::Relaxed),
        diag.partitions.load(Ordering::Relaxed).min(4)
    );
    let got_par = extract_map(&[par_out]);
    assert_eq!(got_par, expected_df);
    drop(par_res);
    assert_eq!(pool.reserved(), 0);

    // 4. Top-K pushdown (ORDER BY COUNT(DISTINCT d) DESC, grp ASC NULLS LAST LIMIT 5 OFFSET 1).
    let top_k = DistinctTopKSpec {
        limit: 5,
        offset: 1,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let topk_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (topk_out, topk_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Single),
        build_workers(AggregateOutputMode::Single, &pool),
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        Some(top_k),
        Some(Arc::clone(&topk_diag)),
    )
    .await
    .expect("skew top-k merge");
    assert!(topk_diag.partitions.load(Ordering::Relaxed) >= 1);
    let df_topk_batches = df_ctx
        .sql(
            "SELECT grp, COUNT(DISTINCT d) AS cd, COUNT(*), SUM(m), MIN(m), MAX(m), AVG(m) \
             FROM t GROUP BY grp ORDER BY cd DESC NULLS LAST, grp ASC NULLS LAST LIMIT 5 OFFSET 1",
        )
        .await
        .expect("df topk sql")
        .collect()
        .await
        .expect("df topk collect");
    assert_eq!(topk_out.num_rows(), 5);
    assert_eq!(extract_map(&[topk_out]), extract_map(&df_topk_batches));
    drop(topk_res);
    assert_eq!(pool.reserved(), 0);

    // 5. Partial mode with parallel partition owners. Verify
    //    exact deduplicated value sets and rider parity against
    //    single-threaded Partial output.
    let (partial_ref_out, partial_ref_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Partial),
        build_workers(AggregateOutputMode::Partial, &pool),
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        1,
        None,
        None,
        None,
    )
    .await
    .expect("ref partial merge");
    let partial_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (partial_out, partial_res) = merge_workers_parallel_impl(
        make_spec(AggregateOutputMode::Partial),
        build_workers(AggregateOutputMode::Partial, &pool),
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        4,
        None,
        None,
        Some(Arc::clone(&partial_diag)),
    )
    .await
    .expect("skew partial merge");
    assert!(partial_diag.partitions.load(Ordering::Relaxed) >= 1);

    let extract_partial_sets = |b: &RecordBatch| -> HashMap<Option<i64>, (Vec<i64>, i64)> {
        let g = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("grp");
        let list = b
            .column(1)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::ListArray>()
            .expect("distinct list");
        let cs = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cs");
        let mut out = HashMap::new();
        for r in 0..b.num_rows() {
            let key = if g.is_null(r) { None } else { Some(g.value(r)) };
            let mut vals = Vec::new();
            if !list.is_null(r) {
                let arr = list.value(r);
                let i64s = arr.as_any().downcast_ref::<Int64Array>().expect("list i64");
                for idx in 0..i64s.len() {
                    assert!(
                        !i64s.is_null(idx),
                        "partial distinct list must exclude NULLs"
                    );
                    vals.push(i64s.value(idx));
                }
            }
            vals.sort_unstable();
            let before_dedup = vals.len();
            vals.dedup();
            assert_eq!(
                vals.len(),
                before_dedup,
                "partial distinct list for group {key:?} must contain no duplicates"
            );
            assert!(out.insert(key, (vals, cs.value(r))).is_none());
        }
        out
    };
    assert_eq!(
        extract_partial_sets(&partial_out),
        extract_partial_sets(&partial_ref_out)
    );
    drop(partial_out);
    drop(partial_res);
    drop(partial_ref_out);
    drop(partial_ref_res);
    assert_eq!(pool.reserved(), 0);

    // 6. Tight-pool refusal during grouped merge.
    //    ingest succeeds on `pool`, then merge runs against a tight
    //    `GreedyMemoryPool` that rejects merge allocations
    //    cleanly with `ResourcesExhausted` and zero leaked bytes in either pool.
    let mut saw_oom = false;
    for cap_bytes in [8 * 1024usize, 64 * 1024, 256 * 1024, 512 * 1024] {
        let tight_merge_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap_bytes));
        let ws = build_workers(AggregateOutputMode::Single, &pool);
        match merge_workers_parallel_impl(
            make_spec(AggregateOutputMode::Single),
            ws,
            AggregateOutputMode::Single,
            Arc::clone(&tight_merge_pool),
            4,
            None,
            None,
            None,
        )
        .await
        {
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_oom = true;
                assert_eq!(
                    tight_merge_pool.reserved(),
                    0,
                    "tight_merge_pool.reserved() must be 0 after skew merge OOM at cap={cap_bytes}"
                );
                assert_eq!(
                    pool.reserved(),
                    0,
                    "ingest pool.reserved() must be 0 after skew merge OOM at cap={cap_bytes}"
                );
            }
            Ok((b, r)) => {
                drop(b);
                drop(r);
                assert_eq!(tight_merge_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Err(other) => panic!("unexpected non-OOM error at cap={cap_bytes}: {other}"),
        }
    }
    assert!(
        saw_oom,
        "expected at least one tight pool cap to trigger ResourcesExhausted during skew merge"
    );

    // 7. Partial mode with variable-length Utf8 distinct values (non-zero
    //    `extra_heap_bytes`) to verify continuous reservation handoff in
    //    grouped folds on both success and tight-pool refusal.
    let utf8_schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int64, true),
        Field::new("s", DataType::Utf8, true),
    ]));
    let mut utf8_batches = Vec::with_capacity(4);
    for w in 0..4usize {
        let mut gs = Vec::new();
        let mut ss = Vec::new();
        for i in 0..1_500usize {
            gs.push(Some(229i64));
            ss.push(Some(format!(
                "heavy-payload-value-with-heap-bytes-{:04}",
                (i + w * 37) % 600
            )));
        }
        for g in 1..=32i64 {
            for j in 0..20usize {
                gs.push(Some(g));
                ss.push(Some(format!("small-grp-{g}-val-{}", j % 10)));
            }
        }
        utf8_batches.push(
            RecordBatch::try_new(
                Arc::clone(&utf8_schema),
                vec![
                    Arc::new(Int64Array::from(gs)),
                    Arc::new(datafusion::arrow::array::StringArray::from(ss)),
                ],
            )
            .expect("utf8 batch"),
        );
    }
    let utf8_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int64)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Partial,
    };
    let build_utf8_workers = |p: &Arc<dyn MemoryPool>| {
        utf8_batches
            .iter()
            .enumerate()
            .map(|(w, b)| {
                let mut agg = FusedDistinctAggregator::new_for_worker(
                    utf8_spec.clone(),
                    Arc::clone(p),
                    None,
                    u32::try_from(w).expect("w fits"),
                );
                agg.ingest_batch(b).expect("utf8 ingest");
                agg
            })
            .collect::<Vec<_>>()
    };
    let utf8_diag = Arc::new(GroupedMergeDiagnostics::default());
    let (utf8_out, utf8_res) = merge_workers_parallel_impl(
        utf8_spec.clone(),
        build_utf8_workers(&pool),
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        4,
        None,
        None,
        Some(Arc::clone(&utf8_diag)),
    )
    .await
    .expect("utf8 partial skew merge");
    assert!(utf8_diag.partitions.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        utf8_diag.owners.load(Ordering::Relaxed),
        utf8_diag.partitions.load(Ordering::Relaxed).min(4)
    );
    assert_eq!(utf8_out.num_rows(), 33);
    drop(utf8_out);
    drop(utf8_res);
    assert_eq!(pool.reserved(), 0);

    let mut saw_utf8_oom = false;
    for cap_bytes in [32 * 1024usize, 128 * 1024, 256 * 1024] {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap_bytes));
        match merge_workers_parallel_impl(
            utf8_spec.clone(),
            build_utf8_workers(&pool),
            AggregateOutputMode::Partial,
            Arc::clone(&tight_pool),
            4,
            None,
            None,
            None,
        )
        .await
        {
            Err(DataFusionError::ResourcesExhausted(_)) => {
                saw_utf8_oom = true;
                assert_eq!(tight_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Ok((b, r)) => {
                drop(b);
                drop(r);
                assert_eq!(tight_pool.reserved(), 0);
                assert_eq!(pool.reserved(), 0);
            }
            Err(other) => panic!("unexpected error in utf8 partial OOM sweep: {other}"),
        }
    }
    assert!(saw_utf8_oom, "expected OOM on tight utf8 partial pool");
}

/// Proves that forced 64-bit `pair_hash` collisions inside a heavy grouped
/// partition never falsely merge distinct `(group_key, val)` pairs and never
/// double-count ordinary riders across both `Single` and `Partial` modes,
/// with `pool.reserved() == 0`.
#[tokio::test]
async fn skew_heavy_partition_forced_hash_collision_exactness() {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::Ordering;

    use super::super::merge::{
        ByteArena, IngestReservationPool, Int64GroupKey, RiderChunk, RiderKind, RiderState,
    };
    use super::super::spec::AggregateOutputMode;
    use super::{
        DistinctPair, DistinctPartitionChunks, GroupedMergeDiagnostics, run_grouped_merge,
    };

    const COLLIDING_HASH: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let plan = PartitionPlan::with_bits(5);
    let num_parts = plan.num_partitions();

    for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let arena = Arc::new(ByteArena::new());
        let ingest_pool = Arc::new(IngestReservationPool::default());
        let rider_kinds = Arc::new(vec![
            RiderKind::CountStar,
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
        ]);

        let mut part_riders: Vec<Vec<RiderChunk<Int64GroupKey>>> =
            (0..num_parts).map(|_| Vec::new()).collect();
        let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<Int64GroupKey>>>> =
            (0..num_parts).map(|_| vec![None]).collect();

        // Partition 0 (heavy): group 229 has 2,000 unique values repeated 3x = 6,000 pairs,
        // ALL sharing COLLIDING_HASH, plus rider rows split across 2 worker chunks.
        let mut heavy_pairs = Vec::with_capacity(6_000);
        for _dup in 0..3 {
            for v in 0..2_000_i64 {
                heavy_pairs.push(DistinctPair::new(
                    Int64GroupKey(Some(229)),
                    v,
                    COLLIDING_HASH,
                ));
            }
        }
        part_distincts[0][0] = Some(DistinctPartitionChunks::I64(vec![heavy_pairs]));
        part_riders[0].push(RiderChunk {
            keys: vec![Int64GroupKey(Some(229))],
            riders: vec![
                RiderState::Count(3_000),
                RiderState::SumI64 {
                    sum: 10_000,
                    has_value: true,
                },
            ],
            num_riders: 2,
            depot: None,
        });
        part_riders[0].push(RiderChunk {
            keys: vec![Int64GroupKey(Some(229))],
            riders: vec![
                RiderState::Count(3_000),
                RiderState::SumI64 {
                    sum: 20_000,
                    has_value: true,
                },
            ],
            num_riders: 2,
            depot: None,
        });

        // Partitions 1..=16 (small): 4 small groups per partition (64 small groups total).
        for p in 1..=16usize {
            let mut pairs = Vec::new();
            let mut keys = Vec::new();
            let mut riders = Vec::new();
            for offset in 0..4_i64 {
                let g = i64::try_from(p).expect("fits") * 10 + offset;
                keys.push(Int64GroupKey(Some(g)));
                riders.push(RiderState::Count(20));
                riders.push(RiderState::SumI64 {
                    sum: g * 100,
                    has_value: true,
                });
                for v in 0..10_i64 {
                    pairs.push(DistinctPair::new(Int64GroupKey(Some(g)), v, COLLIDING_HASH));
                    pairs.push(DistinctPair::new(Int64GroupKey(Some(g)), v, COLLIDING_HASH));
                }
            }
            part_distincts[p][0] = Some(DistinctPartitionChunks::I64(vec![pairs]));
            part_riders[p].push(RiderChunk {
                keys,
                riders,
                num_riders: 2,
                depot: None,
            });
        }

        let diag = Arc::new(GroupedMergeDiagnostics::default());
        let (groups, reservations) = run_grouped_merge(
            part_riders,
            part_distincts,
            super::TrackedReservation::new("test indices", &pool),
            super::GroupedMergeSpec {
                rider_kinds,
                num_distincts: 1,
                mode,
                effective_top_k: None,
                partition_plan: plan,
                payload: super::PayloadStats::default(),
            },
            super::GroupedMergeResources {
                arena: Arc::clone(&arena),
                memory_pool: Arc::clone(&pool),
                ingest_pool: Arc::clone(&ingest_pool),
                cpu_budget: 4,
                cancel: None,
                diagnostics: Some(Arc::clone(&diag)),
            },
        )
        .expect("forced collision skew merge");

        assert_eq!(diag.partitions.load(Ordering::Relaxed), 17);
        assert_eq!(diag.owners.load(Ordering::Relaxed), 4);
        assert_eq!(groups.len(), 65);

        let mut by_key: HashMap<i64, _> = HashMap::new();
        for g in groups {
            let k = g.key.0.expect("non-null");
            assert!(by_key.insert(k, g).is_none());
        }

        let heavy = by_key.get(&229).expect("heavy group 229");
        assert!(matches!(heavy.riders[0], RiderState::Count(6_000)));
        assert!(matches!(
            heavy.riders[1],
            RiderState::SumI64 {
                sum: 30_000,
                has_value: true
            }
        ));
        if mode.is_partial() {
            let set: HashSet<i64> = heavy.distinct_values[0]
                .iter()
                .map(|sc| match sc {
                    super::DistinctScalar::I64(v) => *v,
                    other => panic!("expected I64 scalar, got {other:?}"),
                })
                .collect();
            assert_eq!(set.len(), 2_000);
            assert_eq!(heavy.distinct_values[0].len(), 2_000);
        } else {
            assert_eq!(heavy.distinct_counts[0], 2_000);
        }

        for p in 1..=16_i64 {
            for offset in 0..4_i64 {
                let gk = p * 10 + offset;
                let row = by_key.get(&gk).expect("small group");
                assert!(matches!(row.riders[0], RiderState::Count(20)));
                assert!(matches!(
                    row.riders[1],
                    RiderState::SumI64 {
                        sum,
                        has_value: true
                    } if sum == gk * 100
                ));
                if mode.is_partial() {
                    assert_eq!(row.distinct_values[0].len(), 10);
                } else {
                    assert_eq!(row.distinct_counts[0], 10);
                }
            }
        }

        drop(by_key);
        drop(reservations);
        drop(ingest_pool);
        assert_eq!(pool.reserved(), 0);
    }
}

/// Helper building an uncached [`RetainedFlatDict`] from UTF-8 string slices.
pub(super) fn make_test_flat_dict(
    entries: &[&str],
) -> crate::storage::file_cache::RetainedFlatDict {
    use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};
    use vortex::buffer::Buffer;

    let mut offsets = Vec::with_capacity(entries.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in entries {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("test dict fits in u32"));
    }
    RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter(offsets),
            bytes,
            is_binary: false,
            is_sorted: false,
            empty_code: entries
                .iter()
                .position(|s| s.is_empty())
                .map(|p| u32::try_from(p).expect("index fits in u32")),
        },
        reservation: None,
    }))
}

/// Verifies Target 1 global full-dictionary zero-copy 16-byte
/// `(val_hash, dict_id, code)` deduplication across:
/// - `ingest_global_full_dict` and `ingest_global_full_cached_varbinview`
///   with zero `ByteArena` byte copies (`arena_len_bytes() == 0`),
/// - cross-dictionary duplicates across multiple parallel workers,
/// - SQL `NULL` exclusion,
/// - forced hash collisions resolving exact bytes from `DictRegistry`,
/// - `Partial` mode string materialization + `Partial -> Final` parity,
/// - mixed dictionary + non-dictionary fallback, and
/// - tight memory pool OOM refusal settling `pool.reserved() == 0`.
#[tokio::test]
async fn global_full_dict_zero_copy_dedup_cross_dict_nulls_collisions_partial_and_oom() {
    use super::GlobalDictEntry;
    use crate::storage::CachedDecodedVarBinView;
    use std::collections::HashSet;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::mask::Mask;

    assert_eq!(size_of::<GlobalDictEntry>(), 16);

    let spec = FusedDistinctSpec {
        group_col: None,
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // 1. Cross-dict duplicates + NULLs across two parallel workers (FlatDict + CachedDecodedVarBinView).
    let dict_a = make_test_flat_dict(&[
        "https://example.org/a",
        "https://example.org/shared-1",
        "https://example.org/b",
    ]);
    let dict_b = make_test_flat_dict(&[
        "https://example.org/shared-1",
        "https://example.org/c",
        "https://example.org/shared-2",
    ]);
    let vbv_c = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_nullable_str([
            Some("https://example.org/shared-2"),
            None,
            Some("https://example.org/d"),
            None,
        ]),
    ));
    let mask_c = Mask::from_iter([true, false, true, false]);

    let mut w0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let mut w1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 1);

    w0.ingest_global_full_dict(0, &dict_a, 1_000)
        .expect("w0 dict_a");
    w0.ingest_global_full_cached_varbinview(0, &vbv_c, &mask_c, None, 0, 500)
        .expect("w0 vbv_c");
    w1.ingest_global_full_dict(0, &dict_b, 800)
        .expect("w1 dict_b");

    // Zero bytes copied into ByteArena on both workers!
    assert_eq!(w0.arena_len_bytes(), 0);
    assert_eq!(w1.arena_len_bytes(), 0);

    let (batch, res) = merge_workers_parallel(
        spec.clone(),
        vec![w0, w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel global dict merge");
    let count = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(
        count, 6,
        "expected 6 distinct non-null URLs across dict_a, dict_b, and vbv_c"
    );
    drop(batch);
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // 2. Partial mode materializes exact deduplicated strings and matches Single.
    let mut pw0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let mut pw1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 1);
    pw0.ingest_global_full_dict(0, &dict_a, 1_000)
        .expect("pw0 dict_a");
    pw0.ingest_global_full_cached_varbinview(0, &vbv_c, &mask_c, None, 0, 500)
        .expect("pw0 vbv_c");
    pw1.ingest_global_full_dict(0, &dict_b, 800)
        .expect("pw1 dict_b");
    assert_eq!(pw0.arena_len_bytes(), 0);
    assert_eq!(pw1.arena_len_bytes(), 0);

    let (p_batch, p_res) = merge_workers_parallel(
        spec.clone(),
        vec![pw0, pw1],
        AggregateOutputMode::Partial,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel global dict partial merge");
    let list_arr = p_batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::ListArray>()
        .expect("list array");
    let vals = list_arr.value(0);
    let str_arr = vals
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 items");
    let got: HashSet<&str> = (0..str_arr.len()).map(|i| str_arr.value(i)).collect();
    let expected: HashSet<&str> = [
        "https://example.org/a",
        "https://example.org/b",
        "https://example.org/c",
        "https://example.org/d",
        "https://example.org/shared-1",
        "https://example.org/shared-2",
    ]
    .into_iter()
    .collect();
    assert_eq!(got, expected);
    assert_eq!(str_arr.len(), 6);
    drop(p_batch);
    drop(p_res);
    assert_eq!(pool.reserved(), 0);

    // 3. Forced hash collisions across two separate VarBinView dictionaries.
    let coll_a = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["collision-payload-alpha", "collision-payload-beta"]),
    ));
    let coll_b = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["collision-payload-beta", "collision-payload-gamma"]),
    ));
    let same_hash = [0x1234_5678_9ABC_DEF0u64; 2];
    let mut c0 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 0);
    let mut c1 = FusedDistinctAggregator::new_for_worker(spec.clone(), Arc::clone(&pool), None, 1);
    c0.ingest_global_full_cached_varbinview(
        0,
        &coll_a,
        &Mask::AllTrue(2),
        Some(&same_hash),
        0,
        100,
    )
    .expect("c0");
    c1.ingest_global_full_cached_varbinview(
        0,
        &coll_b,
        &Mask::AllTrue(2),
        Some(&same_hash),
        0,
        100,
    )
    .expect("c1");
    assert_eq!(c0.arena_len_bytes(), 0);
    assert_eq!(c1.arena_len_bytes(), 0);
    let (c_batch, c_res) = merge_workers_parallel(
        spec.clone(),
        vec![c0, c1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        2,
        None,
        None,
    )
    .await
    .expect("collision merge");
    assert_eq!(
        c_batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        3,
        "forced hash collisions across dicts must resolve exact bytes and keep all 3 unique strings"
    );
    drop(c_batch);
    drop(c_res);
    assert_eq!(pool.reserved(), 0);

    // 4. Mixed full-dict + non-dict Arrow batch deduplicates across representations.
    let mut mix_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    mix_agg
        .ingest_global_full_dict(0, &dict_a, 300)
        .expect("mix dict_a");
    let arrow_batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)])),
        vec![Arc::new(StringArray::from(vec![
            Some("https://example.org/shared-1"),
            None,
            Some("https://example.org/arrow-only"),
        ]))],
    )
    .expect("arrow batch");
    mix_agg.ingest_batch(&arrow_batch).expect("mix arrow");
    let (mix_out, mix_res) = mix_agg.finish_final_with_reservation().expect("mix finish");
    assert_eq!(
        mix_out
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        4
    );
    drop(mix_out);
    drop(mix_res);
    assert_eq!(pool.reserved(), 0);

    // 5. Tight OOM pool refuses admission cleanly and settles pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut oom_agg = FusedDistinctAggregator::new(spec, Arc::clone(&tiny_pool), None);
    let err = oom_agg
        .ingest_global_full_dict(0, &dict_a, 100)
        .expect_err("512 B pool must reject global dict stream allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(oom_agg);
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Verifies Target 2 grouped dictionary-key `COUNT(DISTINCT)` zero-copy
/// 8-byte `DictCodeRef` deduplication across:
/// - 24-byte `DictDistinctPair<i64>` and zero `ByteArena` byte copies
///   during ingest,
/// - cross-dictionary equal string group keys across parallel workers,
/// - SQL `NULL` group key grouping,
/// - Top-K (`limit`, `offset`, tie-break) + ordinary riders (`COUNT(*)`, `SUM`),
/// - `Partial` mode + `Partial -> Final` parity,
/// - mixed dict + non-dict fallback, and
/// - tight OOM refusal settling `pool.reserved() == 0`.
#[tokio::test]
async fn grouped_dict_key_zero_copy_dedup_cross_dict_nulls_topk_riders_partial_and_oom() {
    use super::super::merge::{DistinctTopKOrderBy, DistinctTopKSpec};
    use super::{DictCodeRef, DictDistinctPair};

    assert_eq!(size_of::<DictCodeRef>(), 8);
    assert_eq!(size_of::<DictDistinctPair<i64>>(), 24);

    let dict1 = make_test_flat_dict(&["alpha", "beta", "gamma"]);
    let dict2 = make_test_flat_dict(&["gamma", "alpha", "delta"]);

    // 1. Riderless Q13 shape: `SELECT SearchPhrase, COUNT(DISTINCT UserID) ... ORDER BY count DESC LIMIT 3`
    let q13_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    // Worker 0 on dict1:
    // alpha -> {1, 2}, beta -> {10}, gamma -> {100, 200, 300}, NULL -> {7, 8}
    let w0_codes = [0u32, 0, 1, 2, 2, 2, 0, 0];
    let w0_valid = [true, true, true, true, true, true, false, false];
    let w0_vals = [1i64, 2, 10, 100, 200, 300, 7, 8];

    // Worker 1 on dict2 (code 0 = "gamma", code 1 = "alpha", code 2 = "delta"):
    // gamma -> {300, 400} (total 4), alpha -> {2, 3} (total 3), delta -> {50} (total 1), NULL -> {8, 9} (total 3)
    let w1_codes = [0u32, 0, 1, 1, 2, 0, 0];
    let w1_valid = [true, true, true, true, true, false, false];
    let w1_vals = [300i64, 400, 2, 3, 50, 8, 9];

    let mut w0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut w1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);

    w0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("w0 ingest");
    w1.ingest_tile(
        w1_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &w1_codes,
                    validity: TileValidity::Mask(&w1_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("w1 ingest");

    // Zero bytes copied into ByteArena on both workers!
    assert_eq!(w0.arena_len_bytes(), 0);
    assert_eq!(w1.arena_len_bytes(), 0);

    let top_k = DistinctTopKSpec {
        limit: 3,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let (batch, res) = merge_workers_parallel(
        q13_spec.clone(),
        vec![w0, w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        Some(top_k),
    )
    .await
    .expect("parallel dict-grouped top-k merge");

    assert_eq!(batch.num_rows(), 3);
    let keys = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 keys");
    let counts = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 counts");
    // Expected top 3: ("gamma", 4), ("alpha", 3), (NULL, 3) with key ASC NULLS LAST tie-break!
    assert_eq!(keys.value(0), "gamma");
    assert_eq!(counts.value(0), 4);
    assert_eq!(keys.value(1), "alpha");
    assert_eq!(counts.value(1), 3);
    assert!(keys.is_null(2));
    assert_eq!(counts.value(2), 3);
    drop(batch);
    drop(res);
    assert_eq!(pool.reserved(), 0);

    // 1b. Verify `LIMIT 2 OFFSET 1` across multiple partitions & parallel workers:
    // intermediate partition/worker heaps must retain `limit + offset = 3`
    // candidates and apply `OFFSET 1` strictly once at final emission!
    let mut ow0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut ow1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);
    ow0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("ow0 ingest");
    ow1.ingest_tile(
        w1_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &w1_codes,
                    validity: TileValidity::Mask(&w1_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("ow1 ingest");
    let top_k_offset = DistinctTopKSpec {
        limit: 2,
        offset: 1,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: Some((false, false)),
    };
    let (off_batch, off_res) = merge_workers_parallel(
        q13_spec.clone(),
        vec![ow0, ow1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        Some(top_k_offset),
    )
    .await
    .expect("parallel dict-grouped top-k with offset merge");
    assert_eq!(off_batch.num_rows(), 2);
    let off_keys = off_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("utf8 keys");
    let off_counts = off_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 counts");
    // Skipping rank 0 ("gamma", 4) yields ranks 1..3: ("alpha", 3), (NULL, 3).
    assert_eq!(off_keys.value(0), "alpha");
    assert_eq!(off_counts.value(0), 3);
    assert!(off_keys.is_null(1));
    assert_eq!(off_counts.value(1), 3);
    drop(off_batch);
    drop(off_res);
    assert_eq!(pool.reserved(), 0);

    // 2. Grouped dict-key with riders (`COUNT(*)`, `SUM(i64)`) + `Partial` mode parity.
    let rider_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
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
    let w0_rider_vals = [10i64, 20, 30, 40, 50, 60, 70, 80];
    let w1_rider_vals = [1i64, 2, 3, 4, 5, 6, 7];

    let mut rw0 =
        FusedDistinctAggregator::new_for_worker(rider_spec.clone(), Arc::clone(&pool), None, 0);
    let mut rw1 =
        FusedDistinctAggregator::new_for_worker(rider_spec.clone(), Arc::clone(&pool), None, 1);

    rw0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_rider_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("rw0 ingest");
    rw1.ingest_tile(
        w1_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict2,
                codes: PrimitiveTile {
                    values: &w1_codes,
                    validity: TileValidity::Mask(&w1_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_vals,
                validity: TileValidity::AllValid,
            })),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w1_rider_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("rw1 ingest");

    assert_eq!(rw0.arena_len_bytes(), 0);
    assert_eq!(rw1.arena_len_bytes(), 0);

    let (r_batch, r_res) = merge_workers_parallel(
        rider_spec.clone(),
        vec![rw0, rw1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("parallel dict-grouped riders merge");

    let r_keys = r_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("keys");
    let r_dist = r_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("distinct");
    let r_cnt = r_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count*");
    let r_sum = r_batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("sum");
    let mut by_key: HashMap<Option<String>, (i64, i64, i64)> = HashMap::new();
    for i in 0..r_batch.num_rows() {
        let k = (!r_keys.is_null(i)).then(|| r_keys.value(i).to_owned());
        by_key.insert(k, (r_dist.value(i), r_cnt.value(i), r_sum.value(i)));
    }
    assert_eq!(by_key.len(), 5);
    assert_eq!(by_key[&Some("gamma".to_owned())], (4, 5, 153));
    assert_eq!(by_key[&Some("alpha".to_owned())], (3, 4, 37));
    assert_eq!(by_key[&Some("beta".to_owned())], (1, 1, 30));
    assert_eq!(by_key[&Some("delta".to_owned())], (1, 1, 5));
    assert_eq!(by_key[&None], (3, 4, 163));
    drop(r_batch);
    drop(r_res);
    assert_eq!(pool.reserved(), 0);

    // 3. Mixed dict worker + Arrow fallback worker upgrades seamlessly.
    let mut mw0 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 0);
    let mut mw1 =
        FusedDistinctAggregator::new_for_worker(q13_spec.clone(), Arc::clone(&pool), None, 1);
    mw0.ingest_tile(
        w0_codes.len(),
        &[
            Some(TileColumn::DictFlatU32 {
                dict: &dict1,
                codes: PrimitiveTile {
                    values: &w0_codes,
                    validity: TileValidity::Mask(&w0_valid),
                },
            }),
            Some(TileColumn::I64(PrimitiveTile {
                values: &w0_vals,
                validity: TileValidity::AllValid,
            })),
        ],
    )
    .expect("mw0 dict");
    let fallback_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("g", DataType::Utf8, true),
            Field::new("v", DataType::Int64, true),
        ])),
        vec![
            Arc::new(StringArray::from(vec![Some("alpha"), None])),
            Arc::new(Int64Array::from(vec![Some(99), Some(7)])),
        ],
    )
    .expect("fallback rb");
    mw1.ingest_batch(&fallback_rb).expect("mw1 arrow");
    let (m_batch, m_res) = merge_workers_parallel(
        q13_spec.clone(),
        vec![mw0, mw1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        2,
        None,
        None,
    )
    .await
    .expect("mixed worker merge");
    let mk = m_batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("mk");
    let mc = m_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("mc");
    let mut m_map: HashMap<Option<String>, i64> = HashMap::new();
    for i in 0..m_batch.num_rows() {
        let k = (!mk.is_null(i)).then(|| mk.value(i).to_owned());
        m_map.insert(k, mc.value(i));
    }
    assert_eq!(m_map[&Some("alpha".to_owned())], 3); // {1, 2, 99}
    assert_eq!(m_map[&None], 2); // {7, 8}
    drop(m_batch);
    drop(m_res);
    assert_eq!(pool.reserved(), 0);

    // 4. Tight OOM pool refuses admission cleanly and settles pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let mut oom_agg = FusedDistinctAggregator::new(q13_spec, Arc::clone(&tiny_pool), None);
    let err = oom_agg
        .ingest_tile(
            w0_codes.len(),
            &[
                Some(TileColumn::DictFlatU32 {
                    dict: &dict1,
                    codes: PrimitiveTile {
                        values: &w0_codes,
                        validity: TileValidity::Mask(&w0_valid),
                    },
                }),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &w0_vals,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect_err("512 B pool must reject dict-grouped distinct stream allocation");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(oom_agg);
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Realistic-scale parity test covering adjacent-pair compaction and
/// direct group-slot counting across all four target shapes:
/// - low-cardinality numeric groups with adjacent runs, dense/sparse/null
///   keys, and non-distinct riders (`Q08`/`Q09` shapes),
/// - dictionary-string groups with cross-dictionary identical strings and
///   forced hash collisions (`Q13` shape),
/// - plain string distinct on both dictionary and non-dictionary inputs
///   (`Q05` shape), and
/// - tight memory-pool cache fallback and clean OOM refusal (`reserved() == 0`).
///
/// # Panics
///
/// Panics if any assertion, batch construction, or test merge fails.
#[tokio::test]
async fn distinct_adjacent_compaction_and_direct_group_slot_counts_parity() {
    use super::super::merge::Int64GroupKey;
    use super::{
        DedupContext, DictCodeRef, DictDistinctPair, DictLocalGroupCounts, DictRegistry,
        IngestBudget, LocalGroupCounts, dedup_dict_partition_counts,
    };
    use crate::oracle::vortex_engine::memory::TrackedReservation;
    use datafusion::arrow::array::Float64Array;
    use std::collections::{HashMap, HashSet};

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));

    // ---------------------------------------------------------------------
    // 1. Q08 + Q09 shape: low-cardinality numeric groups (dense 0..64,
    //    sparse 50_000..50_008, negative -42, and NULL) with 4x adjacent
    //    `(group, user)` runs, NULL distinct values, and non-distinct riders.
    // ---------------------------------------------------------------------
    let mut g_vals: Vec<i32> = Vec::with_capacity(48_000);
    let mut g_valid: Vec<bool> = Vec::with_capacity(48_000);
    let mut d_vals: Vec<i64> = Vec::with_capacity(48_000);
    let mut d_valid: Vec<bool> = Vec::with_capacity(48_000);
    let mut r_sum_vals: Vec<i64> = Vec::with_capacity(48_000);
    let mut r_avg_vals: Vec<i32> = Vec::with_capacity(48_000);

    let mut expected_distinct: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
    let mut expected_riders: HashMap<Option<i64>, (i64, i64, i64, i64)> = HashMap::new();

    for idx in 0..12_000usize {
        let group_opt: Option<i32> = match idx % 70 {
            0..=59 => Some(i32::try_from(idx % 60).expect("fits i32")),
            60..=66 => Some(50_000 + i32::try_from(idx % 7).expect("fits i32")),
            67 => Some(-42),
            68 => None,
            _ => Some(99), // all-NULL distinct group below
        };
        let distinct_opt: Option<i64> = if group_opt == Some(99) || idx % 17 == 0 {
            None
        } else {
            Some(i64::try_from((idx * 131) % 2_000).expect("fits i64"))
        };
        let rider_sum = i64::try_from((idx % 11) + 1).expect("fits i64");
        let rider_avg = i32::try_from((idx % 20) + 10).expect("fits i32");

        // Emit 4 consecutive identical `(group, distinct)` rows with varying
        // rider contributions to verify adjacent compaction never drops riders.
        for rep in 0..4i64 {
            g_vals.push(group_opt.unwrap_or(0));
            g_valid.push(group_opt.is_some());
            d_vals.push(distinct_opt.unwrap_or(0));
            d_valid.push(distinct_opt.is_some());
            let s_val = rider_sum + rep;
            let a_val = rider_avg + i32::try_from(rep).expect("fits i32");
            r_sum_vals.push(s_val);
            r_avg_vals.push(a_val);

            let g_key = group_opt.map(i64::from);
            let set = expected_distinct.entry(g_key).or_default();
            if let Some(dv) = distinct_opt {
                set.insert(dv);
            }
            let entry = expected_riders.entry(g_key).or_insert((0, 0, 0, 0));
            entry.0 += 1;
            entry.1 += s_val;
            entry.2 += i64::from(a_val);
            entry.3 += 1;
        }
    }

    // 1a. Q08 riderless fused numeric path (AllValid subset proves zero-scratch
    //     fused loop skips adjacent hashes).
    let q08_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int32)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q08_all_valid_agg =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 0);
    let q08_av_rows = 8_000usize;
    let q08_av_g: Vec<i32> = (0..q08_av_rows)
        .map(|i| i32::try_from((i / 4) % 32).expect("fits i32"))
        .collect();
    let q08_av_d: Vec<i64> = (0..q08_av_rows)
        .map(|i| i64::try_from((i / 4) % 500).expect("fits i64"))
        .collect();
    q08_all_valid_agg
        .ingest_tile(
            q08_av_rows,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &q08_av_g,
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &q08_av_d,
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("q08 all-valid ingest");
    // 4x adjacent runs: at most 2_000 surviving pairs => <= 4_000 hashes
    // (far below the uncompacted 16_000 group+value hashes).
    assert!(
        q08_all_valid_agg.hashes_computed() <= 4_000,
        "adjacent compaction must skip hashes on consecutive identical pairs, got {}",
        q08_all_valid_agg.hashes_computed()
    );
    let (q08_av_batch, q08_av_res) = merge_workers_parallel(
        q08_spec.clone(),
        vec![q08_all_valid_agg],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("q08 all-valid merge");
    assert_eq!(q08_av_batch.num_rows(), 32);
    drop(q08_av_batch);
    drop(q08_av_res);
    assert_eq!(pool.reserved(), 0);

    // 1b. Q08 nullable 2-worker parallel merge parity.
    let mid = g_vals.len() / 2;
    let mut q08_w0 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q08_w1 =
        FusedDistinctAggregator::new_for_worker(q08_spec.clone(), Arc::clone(&pool), None, 1);
    q08_w0
        .ingest_tile(
            mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[..mid],
                    validity: TileValidity::Mask(&g_valid[..mid]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[..mid],
                    validity: TileValidity::Mask(&d_valid[..mid]),
                })),
            ],
        )
        .expect("q08 w0");
    q08_w1
        .ingest_tile(
            g_vals.len() - mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[mid..],
                    validity: TileValidity::Mask(&g_valid[mid..]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[mid..],
                    validity: TileValidity::Mask(&d_valid[mid..]),
                })),
            ],
        )
        .expect("q08 w1");
    let (q08_batch, q08_res) = merge_workers_parallel(
        q08_spec,
        vec![q08_w0, q08_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("q08 nullable merge");
    let q08_keys = q08_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("q08 keys");
    let q08_cnts = q08_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q08 counts");
    assert_eq!(q08_batch.num_rows(), expected_distinct.len());
    for i in 0..q08_batch.num_rows() {
        let k = (!q08_keys.is_null(i)).then(|| i64::from(q08_keys.value(i)));
        let exp = i64::try_from(expected_distinct[&k].len()).expect("fits i64");
        assert_eq!(q08_cnts.value(i), exp, "q08 mismatch for group {k:?}");
    }
    drop(q08_batch);
    drop(q08_res);
    assert_eq!(pool.reserved(), 0);

    // 1c. Q09 shape with COUNT(*), SUM, AVG riders across 2 workers.
    let q09_spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Int32)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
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
                col_idx: Some(3),
                kind: RiderKind::Avg {
                    input_type: DataType::Int32,
                },
            },
        ],
        output_mode: AggregateOutputMode::Single,
    };
    let mut q09_w0 =
        FusedDistinctAggregator::new_for_worker(q09_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q09_w1 =
        FusedDistinctAggregator::new_for_worker(q09_spec.clone(), Arc::clone(&pool), None, 1);
    q09_w0
        .ingest_tile(
            mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[..mid],
                    validity: TileValidity::Mask(&g_valid[..mid]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[..mid],
                    validity: TileValidity::Mask(&d_valid[..mid]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &r_sum_vals[..mid],
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I32(PrimitiveTile {
                    values: &r_avg_vals[..mid],
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("q09 w0");
    q09_w1
        .ingest_tile(
            g_vals.len() - mid,
            &[
                Some(TileColumn::I32(PrimitiveTile {
                    values: &g_vals[mid..],
                    validity: TileValidity::Mask(&g_valid[mid..]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &d_vals[mid..],
                    validity: TileValidity::Mask(&d_valid[mid..]),
                })),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &r_sum_vals[mid..],
                    validity: TileValidity::AllValid,
                })),
                Some(TileColumn::I32(PrimitiveTile {
                    values: &r_avg_vals[mid..],
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("q09 w1");
    let (q09_batch, q09_res) = merge_workers_parallel(
        q09_spec,
        vec![q09_w0, q09_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        4,
        None,
        None,
    )
    .await
    .expect("q09 merge");
    let q09_keys = q09_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .expect("q09 keys");
    let q09_dist = q09_batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q09 distinct");
    let q09_cnt = q09_batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q09 count*");
    let q09_sum = q09_batch
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q09 sum");
    let q09_avg = q09_batch
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("q09 avg");
    assert_eq!(q09_batch.num_rows(), expected_distinct.len());
    for i in 0..q09_batch.num_rows() {
        let k = (!q09_keys.is_null(i)).then(|| i64::from(q09_keys.value(i)));
        let exp_d = i64::try_from(expected_distinct[&k].len()).expect("fits i64");
        let (exp_c, exp_s, exp_avg_sum, exp_avg_cnt) = expected_riders[&k];
        assert_eq!(q09_dist.value(i), exp_d, "q09 distinct mismatch for {k:?}");
        assert_eq!(q09_cnt.value(i), exp_c, "q09 count* mismatch for {k:?}");
        assert_eq!(q09_sum.value(i), exp_s, "q09 sum mismatch for {k:?}");
        let exp_avg = (exp_avg_sum as f64) / (exp_avg_cnt as f64);
        assert!(
            (q09_avg.value(i) - exp_avg).abs() < 1e-9,
            "q09 avg mismatch for {k:?}"
        );
    }
    drop(q09_batch);
    drop(q09_res);
    assert_eq!(pool.reserved(), 0);

    // ---------------------------------------------------------------------
    // 2. Direct LocalGroupCounts<Int64GroupKey> slot-cache verification
    //    (normal pool + tight-pool graceful fallback).
    // ---------------------------------------------------------------------
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    {
        let mut tracked = TrackedReservation::new("test::local_group_counts", &pool);
        let mut lgc = LocalGroupCounts::<Int64GroupKey>::new();
        let keys_cycle = [
            Int64GroupKey(Some(3)),
            Int64GroupKey(Some(100)),
            Int64GroupKey(Some(50_005)),
            Int64GroupKey(Some(-7)),
            Int64GroupKey(None),
        ];
        for _ in 0..50 {
            for &k in &keys_cycle {
                lgc.try_add_one(k, &arena, &hasher, &mut tracked, 0)
                    .expect("try_add_one");
            }
        }
        assert!(
            lgc.direct_slot_hits > 200,
            "expected direct dense/sparse/null slot hits, got {}",
            lgc.direct_slot_hits
        );
        lgc.release_caches();
        let mut emitted: HashMap<Option<i64>, u64> = HashMap::new();
        lgc.emit_into(None, |k, c| {
            emitted.insert(k.0, c);
            Ok(())
        })
        .expect("emit_into");
        assert_eq!(emitted.len(), 5);
        for k in keys_cycle {
            assert_eq!(emitted[&k.0], 50);
        }
        tracked.sync_exact(0).expect("release");
    }
    assert_eq!(pool.reserved(), 0);

    // Tight pool refuses 64 KiB dense array and falls back to FlatTagTable.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
    {
        let mut tracked = TrackedReservation::new("test::local_group_counts_tight", &tight_pool);
        let mut lgc = LocalGroupCounts::<Int64GroupKey>::new();
        for round in 0..20 {
            for g in 0..10i64 {
                lgc.try_add_one(Int64GroupKey(Some(g)), &arena, &hasher, &mut tracked, 0)
                    .expect("tight pool fallback must succeed");
            }
            let _ = round;
        }
        assert!(
            lgc.dense_failed,
            "8 KiB pool should refuse 64 KiB dense_slots"
        );
        let mut total = 0u64;
        lgc.emit_into(None, |_k, c| {
            total += c;
            Ok(())
        })
        .expect("emit");
        assert_eq!(total, 200);
        tracked.sync_exact(0).expect("release");
    }
    assert_eq!(tight_pool.reserved(), 0);

    // ---------------------------------------------------------------------
    // 3. Q13 shape: dictionary-string groups with identical strings across
    //    different dictionaries + forced pair_hash collisions + slot cache.
    // ---------------------------------------------------------------------
    let dict_a = make_test_flat_dict(&["alpha", "beta", "gamma", "delta"]);
    let dict_b = make_test_flat_dict(&["gamma", "alpha", "epsilon", "beta"]);
    let mut dict_reg = DictRegistry::for_worker(0);
    let mut reg_res = TrackedReservation::new("test::dict_reg", &pool);
    let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
    let id_a = dict_reg
        .register_flat(&dict_a, &mut reg_budget)
        .expect("reg dict_a");
    let id_b = dict_reg
        .register_flat(&dict_b, &mut reg_budget)
        .expect("reg dict_b");

    // Force identical `pair_hash` across distinct strings and cross-dict
    // equivalents to verify collision safety and exact cross-dict merging.
    let forced_collision_hash: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut pairs: Vec<DictDistinctPair<i64>> = Vec::new();
    for v in 0..200i64 {
        // "alpha" in dict_a (code 0) and dict_b (code 1)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 0),
            v,
            forced_collision_hash,
        ));
        // Adjacent duplicate pair (must be skipped)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 0),
            v,
            forced_collision_hash,
        ));
        // Overlapping + unique values for "alpha" via dict_b
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_b, 1),
            v + 100,
            forced_collision_hash,
        ));
        // "gamma" in dict_a (code 2) and dict_b (code 0)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 2),
            v,
            forced_collision_hash,
        ));
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_b, 0),
            v,
            forced_collision_hash,
        ));
        // "beta" in dict_a (code 1)
        pairs.push(DictDistinctPair::new(
            DictCodeRef::new(id_a, 1),
            v % 50,
            forced_collision_hash,
        ));
        // SQL NULL group
        pairs.push(DictDistinctPair::new(
            DictCodeRef::NULL,
            v % 25,
            forced_collision_hash,
        ));
    }

    let ctx = DedupContext {
        arena: &arena,
        hasher: &hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: PartitionPlan::default_plan(),
        owner_share: test_owner_share(&pool, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut dict_counts: HashMap<Option<String>, u64> = HashMap::new();
    let mut scratch = super::PairScratch::new(pairs.len(), ctx.owner_share.bytes());
    dedup_dict_partition_counts(
        &[pairs],
        super::DistinctOwnerFilter::root(ctx.partition_plan.radix_shift()),
        &mut scratch,
        &dict_reg,
        &ctx,
        |k, _h, c| {
            let s = if k.is_null() {
                None
            } else {
                Some(String::from_utf8(dict_reg.get_bytes(k).to_vec()).expect("utf8 dict entry"))
            };
            *dict_counts.entry(s).or_insert(0) += c;
            Ok(())
        },
    )
    .expect("dedup_dict_partition_counts");
    drop(scratch);
    assert_eq!(dict_counts[&Some("alpha".to_owned())], 300); // 0..200 U 100..300
    assert_eq!(dict_counts[&Some("gamma".to_owned())], 200); // 0..200
    assert_eq!(dict_counts[&Some("beta".to_owned())], 50); // 0..50
    assert_eq!(dict_counts[&None], 25); // 0..25

    // Verify DictLocalGroupCounts slot_cache_hits fires directly.
    {
        let mut tracked = TrackedReservation::new("test::dict_local_counts", &pool);
        let mut dlc = DictLocalGroupCounts::new();
        let refs = [
            DictCodeRef::new(id_a, 0), // alpha
            DictCodeRef::new(id_a, 1), // beta
            DictCodeRef::new(id_b, 1), // alpha (different dict!)
            DictCodeRef::new(id_b, 0), // gamma
            DictCodeRef::NULL,
        ];
        for _ in 0..40 {
            for &r in &refs {
                dlc.try_add_one(r, &dict_reg, &hasher, &mut tracked, 0)
                    .expect("dlc add");
            }
        }
        assert!(
            dlc.slot_cache_hits > 150,
            "expected DictLocalGroupCounts slot cache hits, got {}",
            dlc.slot_cache_hits
        );
        dlc.release_cache();
        let mut out: HashMap<Option<String>, u64> = HashMap::new();
        dlc.emit_into(None, |k, _h, c| {
            let s = if k.is_null() {
                None
            } else {
                Some(String::from_utf8(dict_reg.get_bytes(k).to_vec()).expect("utf8"))
            };
            out.insert(s, c);
            Ok(())
        })
        .expect("dlc emit");
        assert_eq!(out[&Some("alpha".to_owned())], 80); // 40 from dict_a + 40 from dict_b
        assert_eq!(out[&Some("beta".to_owned())], 40);
        assert_eq!(out[&Some("gamma".to_owned())], 40);
        assert_eq!(out[&None], 40);
        tracked.sync_exact(0).expect("release");
    }
    drop(dict_reg);
    drop(reg_res);
    assert_eq!(pool.reserved(), 0);

    // ---------------------------------------------------------------------
    // 4. Q05 shape: plain string distinct (dictionary + non-dictionary)
    //    with heavy adjacent duplicate runs and NULLs.
    // ---------------------------------------------------------------------
    let q05_spec = FusedDistinctSpec {
        group_col: None,
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let mut q05_w0 =
        FusedDistinctAggregator::new_for_worker(q05_spec.clone(), Arc::clone(&pool), None, 0);
    let mut q05_w1 =
        FusedDistinctAggregator::new_for_worker(q05_spec.clone(), Arc::clone(&pool), None, 1);

    // Worker 0: dictionary tile with 8x adjacent runs + nulls.
    let mut q05_codes = Vec::with_capacity(4_000);
    let mut q05_valid = Vec::with_capacity(4_000);
    for i in 0..500u32 {
        let code = i % 4;
        let is_valid = i % 10 != 0;
        for _ in 0..8 {
            q05_codes.push(code);
            q05_valid.push(is_valid);
        }
    }
    q05_w0
        .ingest_tile(
            q05_codes.len(),
            &[Some(TileColumn::DictFlatU32 {
                dict: &dict_a,
                codes: PrimitiveTile {
                    values: &q05_codes,
                    validity: TileValidity::Mask(&q05_valid),
                },
            })],
        )
        .expect("q05 dict tile");

    // Worker 1: non-dictionary StringArray with adjacent runs + overlap + unique.
    let mut raw_strings: Vec<Option<&str>> = Vec::with_capacity(1_000);
    for _ in 0..200 {
        raw_strings.push(Some("alpha"));
    }
    for _ in 0..200 {
        raw_strings.push(Some("omega"));
    }
    for _ in 0..200 {
        raw_strings.push(None);
    }
    for _ in 0..200 {
        raw_strings.push(Some("zeta"));
    }
    let q05_rb = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)])),
        vec![Arc::new(StringArray::from(raw_strings))],
    )
    .expect("q05 rb");
    q05_w1.ingest_batch(&q05_rb).expect("q05 non-dict batch");
    // Adjacent-run compaction on non-dict fallback hashes only 3 strings
    // ("alpha", "omega", "zeta"), not 600.
    assert_eq!(q05_w1.hashes_computed(), 3);

    let (q05_batch, q05_res) = merge_workers_parallel(
        q05_spec,
        vec![q05_w0, q05_w1],
        AggregateOutputMode::Single,
        Arc::clone(&pool),
        2,
        None,
        None,
    )
    .await
    .expect("q05 merge");
    let q05_cnt = q05_batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("q05 count");
    // {alpha, beta, gamma, delta} U {alpha, omega, zeta} = 6 distinct strings.
    assert_eq!(q05_cnt.value(0), 6);
    drop(q05_batch);
    drop(q05_res);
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
        group_col: Some((0, DataType::Int32)),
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
        group_col: Some((0, DataType::Utf8)),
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
        group_col: None,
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

/// Work-budget and exactness contract for immutable cached dictionary-owner
/// runs (global `COUNT(DISTINCT bytes)`) and integrated owner folding
/// (grouped `COUNT(DISTINCT)` + riders):
///
/// 1. Single-dictionary warm reuse: `owner_run_builds == 1` across 2 executions.
/// 2. 100 million logical rows across 18 files with overlapping dictionaries,
///    SQL `NULL` exclusion, empty-string `""` inclusion, warm execution with
///    zero rebuilds (`owner_run_builds == 18`), zero duplicate admission across
///    duplicate slices/workers, and `Partial` mode parity.
/// 3. Filtered/partial scan fallback excludes unreferenced dictionary entries.
/// 4. Forced hash collisions verify exact byte equality via `DictRegistry`
///    (never fingerprint-only equality).
/// 5. Bounded cache eviction, explicit invalidation/clear restart equivalence,
///    and tenant isolation under `OracleMetadataResources`.
/// 6. Grouped DISTINCT + riders (low/high cardinality + skew, widths 1 and 16)
///    for both `Int64GroupKey` (`post_dedup_group_reprobes == 0`) and
///    `GroupedDict` integrated owner folding.
/// 7. `pool.reserved() == 0` on both success and tight-pool OOM.
#[tokio::test]
async fn distinct_owner_runs_100m_rows_exact_once_per_dictionary_and_group() {
    use std::collections::{HashMap, HashSet};

    use arrow::array::{Int64Array, StringArray, UInt32Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::buffer::BitBuffer;
    use wyrd_spec::DataTenantId;

    use crate::oracle::fused::merge::owner_runs::{DictOwnerRunCache, DictOwnerRuns};
    use crate::oracle::fused::merge::{
        BYTE_HASHER_SEED, ByteArena, Int64GroupKey, MergeGroupKey, PartitionMergeContext,
        RiderChunk, RiderKind, RiderState, TrackedReservation, merge_partition,
        merge_partition_with_thresholds, mix_u64,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::resources::OracleResources;
    use crate::storage::file_cache::{
        FlatDict, FlatDictKey, ImmutableFileCache, NullableFlatDict, ObjectIdentity,
        RetainedFlatDict,
    };

    use super::{
        DedupContext, DictCodeRef, DictRegistry, DistinctColSpec, DistinctPartitionChunks,
        DistinctSwwcStage, DistinctValKind, DistinctWorkerStream, FusedDistinctAggregator,
        FusedDistinctSpec, GlobalDictDedupScratch, GlobalDictEntry, IngestBudget, RiderColSpec,
        dedup_global_dict_with_owner_runs, merge_workers_parallel,
    };

    let build_cached_flat = |file_cache: &ImmutableFileCache,
                             tenant: DataTenantId,
                             file_idx: u32,
                             entries: &[Option<&str>]|
     -> RetainedFlatDict {
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        let mut valid_bits = Vec::with_capacity(entries.len());
        let mut has_null = false;
        let mut empty_code = None;
        offsets.push(0u32);
        for (idx, opt) in entries.iter().enumerate() {
            if let Some(s) = opt {
                if s.is_empty() && empty_code.is_none() {
                    empty_code = u32::try_from(idx).ok();
                }
                bytes.extend_from_slice(s.as_bytes());
                valid_bits.push(true);
            } else {
                has_null = true;
                valid_bits.push(false);
            }
            offsets.push(u32::try_from(bytes.len()).expect("bytes fit in u32"));
        }
        let flat = FlatDict {
            offsets: offsets.into(),
            bytes,
            is_sorted: false,
            empty_code,
            is_binary: false,
        };
        let key = FlatDictKey {
            tenant_id: tenant,
            object: ObjectIdentity::from_path(&format!("hits/part-{file_idx:02}.vortex"), None),
            col_id: 7,
            dict_slice_id: file_idx,
        };
        if has_null {
            let nullable = NullableFlatDict {
                flat,
                validity: Some(BitBuffer::from_iter(valid_bits)),
            };
            let est = nullable.retained_bytes();
            let entry = file_cache
                .get_or_insert_nullable_flat_dict_cancellable(key, est, None, || {
                    Ok::<_, &str>(nullable)
                })
                .expect("cache insert nullable flat dict");
            match entry {
                crate::storage::file_cache::CacheOutcome::Cached(c) => {
                    RetainedFlatDict::CachedNullable(c)
                }
                crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                    panic!("expected CachedNullable entry in generous file cache")
                }
            }
        } else {
            let est = flat.retained_bytes();
            let entry = file_cache
                .get_or_insert_flat_dict(key, est, || Ok::<_, &str>(flat))
                .expect("cache insert flat dict");
            match entry {
                crate::storage::file_cache::CacheOutcome::Cached(c) => RetainedFlatDict::Cached(c),
                crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                    panic!("expected Cached entry in generous file cache")
                }
            }
        }
    };

    let global_spec = FusedDistinctSpec {
        group_col: None,
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let oracle_res = OracleResources::for_test();
    let meta_res = oracle_res.metadata();
    let file_cache = ImmutableFileCache::new(64 * 1024 * 1024, Some(meta_res.clone()));
    let tenant_a = DataTenantId::new_v7();
    let tenant_b = DataTenantId::new_v7();

    // 1. Single-dictionary 2-execution warm check: build_count == 1 across 2 executions.
    let single_cache = Arc::new(DictOwnerRunCache::new(
        16 * 1024 * 1024,
        Some(meta_res.clone()),
    ));
    let single_dict = build_cached_flat(
        &file_cache,
        tenant_a,
        900,
        &[Some(""), None, Some("alpha"), Some("beta"), Some("gamma")],
    );
    for _exec in 0..2 {
        let mut agg = FusedDistinctAggregator::new_for_worker(
            global_spec.clone(),
            Arc::clone(&pool),
            None,
            0,
        );
        agg.set_owner_run_cache(Arc::clone(&single_cache));
        agg.ingest_global_full_dict(0, &single_dict, 5_000_000)
            .expect("ingest single dict");
        // Re-admitting the same dictionary on the same worker must not duplicate the owner run.
        agg.ingest_global_full_dict(0, &single_dict, 1)
            .expect("duplicate slice ingest on same worker");
        assert_eq!(
            agg.owner_run_count(0),
            1,
            "duplicate slices of the same dictionary must admit exactly 1 owner run"
        );
        let (batch, res) = merge_workers_parallel(
            global_spec.clone(),
            vec![agg],
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            2,
            None,
            None,
        )
        .await
        .expect("single dict merge");
        let cnt = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0);
        // Empty string "" is included; NULL is excluded => 4 unique non-null values.
        assert_eq!(cnt, 4);
        drop(batch);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }
    assert_eq!(
        single_cache.owner_run_builds(),
        1,
        "warm execution must reuse prepared owner run with build_count == 1 across 2 executions"
    );
    assert!(single_cache.used_bytes() > 0);
    let cached_run = single_cache
        .get_or_build_flat(&single_dict)
        .expect("warm run hit");
    assert_eq!(cached_run.len(), 4);
    drop(cached_run);

    // 2. 100,000,000 logical rows across 18 files with overlapping dictionaries,
    //    NULL exclusion, empty-string inclusion, warm reuse, and zero duplicate
    //    admission across slices/workers.
    let run_cache = Arc::new(DictOwnerRunCache::new(
        32 * 1024 * 1024,
        Some(meta_res.clone()),
    ));
    let mut file_dicts = Vec::with_capacity(18);
    let mut expected_global: HashSet<String> = HashSet::new();
    for file_idx in 0..18u32 {
        let mut owned_strings: Vec<Option<String>> = Vec::with_capacity(140);
        // Empty string included, NULL excluded.
        owned_strings.push(Some(String::new()));
        owned_strings.push(None);
        // Shared cross-file terms (high overlap across all 18 files).
        for s in 0..40u32 {
            owned_strings.push(Some(format!("shared-phrase-{s:03}")));
        }
        // Adjacent-file overlapping terms.
        for s in 0..25u32 {
            owned_strings.push(Some(format!("ring-{:02}-{s:02}", (file_idx + s) % 18)));
        }
        // File-unique terms.
        for s in 0..64u32 {
            owned_strings.push(Some(format!("file-{file_idx:02}-uniq-{s:03}")));
        }
        for s in owned_strings.iter().flatten() {
            expected_global.insert(s.clone());
        }
        let borrowed: Vec<Option<&str>> = owned_strings.iter().map(|o| o.as_deref()).collect();
        file_dicts.push(build_cached_flat(
            &file_cache,
            tenant_a,
            file_idx,
            &borrowed,
        ));
    }

    let run_100m_global =
        |cache: &Arc<DictOwnerRunCache>, mode: AggregateOutputMode, duplicate_slices: bool| {
            let spec = global_spec.clone();
            let pool = Arc::clone(&pool);
            let dicts = file_dicts.clone();
            let cache = Arc::clone(cache);
            async move {
                let mut workers: Vec<FusedDistinctAggregator> = (0..4u32)
                    .map(|wid| {
                        let mut w = FusedDistinctAggregator::new_for_worker(
                            spec.clone(),
                            Arc::clone(&pool),
                            None,
                            wid,
                        );
                        w.set_owner_run_cache(Arc::clone(&cache));
                        w
                    })
                    .collect();
                let base_rows_per_file = 100_000_000usize / 18;
                let remainder = 100_000_000usize % 18;
                let mut total_logical_rows = 0usize;
                for (idx, d) in dicts.iter().enumerate() {
                    let rows = base_rows_per_file + usize::from(idx < remainder);
                    total_logical_rows += rows;
                    let w_idx = idx % workers.len();
                    workers[w_idx]
                        .ingest_global_full_dict(0, d, rows)
                        .expect("ingest file dict");
                    if duplicate_slices {
                        // Re-admit the same dictionary on another worker to verify
                        // cross-worker pointer deduplication (zero duplicate admission).
                        let peer = (w_idx + 1) % workers.len();
                        workers[peer]
                            .ingest_global_full_dict(0, d, 1)
                            .expect("duplicate slice ingest");
                    }
                }
                assert_eq!(total_logical_rows, 100_000_000);
                let (batch, res) =
                    merge_workers_parallel(spec, workers, mode, Arc::clone(&pool), 4, None, None)
                        .await
                        .expect("100M global merge");
                (batch, res)
            }
        };

    // Cold execution: builds exactly 18 runs (one per dictionary).
    let (batch_cold, res_cold) =
        run_100m_global(&run_cache, AggregateOutputMode::Single, false).await;
    let cold_count = batch_cold
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(
        usize::try_from(cold_count).expect("non-negative"),
        expected_global.len()
    );
    assert_eq!(run_cache.owner_run_builds(), 18);
    drop(batch_cold);
    drop(res_cold);
    assert_eq!(pool.reserved(), 0);

    // Warm execution with duplicate slices across workers: 0 rebuilds!
    let (batch_warm, res_warm) =
        run_100m_global(&run_cache, AggregateOutputMode::Single, true).await;
    let warm_count = batch_warm
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64 count")
        .value(0);
    assert_eq!(warm_count, cold_count);
    assert_eq!(
        run_cache.owner_run_builds(),
        18,
        "warm 100M-row execution must reuse all 18 prepared runs with 0 rebuilds"
    );
    drop(batch_warm);
    drop(res_warm);
    assert_eq!(pool.reserved(), 0);

    // Partial mode parity with owner runs.
    let (batch_partial, res_partial) =
        run_100m_global(&run_cache, AggregateOutputMode::Partial, false).await;
    let partial_list = batch_partial
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::ListArray>()
        .expect("partial list array");
    assert_eq!(partial_list.value(0).len(), expected_global.len());
    drop(batch_partial);
    drop(res_partial);
    assert_eq!(pool.reserved(), 0);

    // 3. Unused dictionary entries excluded on filtered/partial scans (non-full-dict fallback).
    {
        let mut agg = FusedDistinctAggregator::new_for_worker(
            global_spec.clone(),
            Arc::clone(&pool),
            None,
            0,
        );
        agg.set_owner_run_cache(Arc::clone(&run_cache));
        // Dictionary has 4 values, but only codes 0 ("") and 2 ("used") are referenced.
        let dict_vals = Arc::new(StringArray::from(vec!["", "unused-1", "used", "unused-2"]));
        let keys = UInt32Array::from(vec![Some(0), None, Some(2), Some(0), Some(2)]);
        let dict_arr = Arc::new(
            arrow::array::DictionaryArray::<arrow::datatypes::UInt32Type>::try_new(keys, dict_vals)
                .expect("dict array"),
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "phrase",
            DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)),
            true,
        )]));
        let rb = RecordBatch::try_new(schema, vec![dict_arr]).expect("record batch");
        agg.ingest_batch(&rb).expect("filtered/partial dict batch");
        let (batch, res) = merge_workers_parallel(
            global_spec.clone(),
            vec![agg],
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            2,
            None,
            None,
        )
        .await
        .expect("partial-ref merge");
        let cnt = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0);
        assert_eq!(
            cnt, 2,
            "unreferenced dictionary entries and NULLs must be excluded on non-full-dict scans"
        );
        drop(batch);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    // 4. Forced hash collisions: exact byte equality via DictRegistry BOTH in
    //    GlobalDictDedupScratch AND directly through dedup_global_dict_with_owner_runs.
    {
        let mut reg = DictRegistry::for_worker(0);
        let mut res = TrackedReservation::new("collision_reg", &pool);
        let mut budget = IngestBudget::new(&mut res, 0);
        let col_dict = build_cached_flat(
            &file_cache,
            tenant_a,
            901,
            &[Some("collide-a"), Some("collide-b"), Some("collide-a")],
        );
        let did = reg
            .register_flat(&col_dict, &mut budget)
            .expect("register collision dict");
        let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
        let forced_part = usize::try_from(forced_hash & 31).expect("part fits");
        let forced_run = Arc::new(DictOwnerRuns::from_forced_hashes_for_test(
            &col_dict,
            &[(forced_hash, 0), (forced_hash, 1), (forced_hash, 2)],
        ));
        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let dedup_ctx = DedupContext {
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            partition_plan: PartitionPlan::with_bits(5),
            owner_share: test_owner_share(&pool, 1),
            phase_grant: None,
            workers_probe: None,
        };
        let owner_run_unique = dedup_global_dict_with_owner_runs(
            forced_part,
            &[(did, forced_run)],
            Vec::new(),
            &reg,
            &dedup_ctx,
            &mut super::PairScratch::new(2, dedup_ctx.owner_share.bytes()),
            None,
        )
        .expect("forced collision owner-run dedup");
        assert_eq!(
            owner_run_unique, 2,
            "owner-run dedup must verify exact bytes on forced hash collision (never fingerprint-only)"
        );

        let mut scratch = GlobalDictDedupScratch::with_capacity(8);
        let mut scratch_res = TrackedReservation::new("collision_scratch", &pool);
        assert!(
            scratch
                .try_insert(
                    GlobalDictEntry {
                        val_hash: forced_hash,
                        code_ref: DictCodeRef::new(did, 0),
                    },
                    &reg,
                    &mut scratch_res,
                    0,
                )
                .expect("insert collide-a")
        );
        assert!(
            scratch
                .try_insert(
                    GlobalDictEntry {
                        val_hash: forced_hash,
                        code_ref: DictCodeRef::new(did, 1),
                    },
                    &reg,
                    &mut scratch_res,
                    0,
                )
                .expect("insert collide-b despite identical hash"),
            "distinct bytes with forced identical hash must NOT be falsely deduplicated"
        );
        assert!(
            !scratch
                .try_insert(
                    GlobalDictEntry {
                        val_hash: forced_hash,
                        code_ref: DictCodeRef::new(did, 2),
                    },
                    &reg,
                    &mut scratch_res,
                    0,
                )
                .expect("duplicate collide-a"),
            "equal bytes with same hash must deduplicate"
        );
        drop(scratch);
        drop(scratch_res);
        drop(reg);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    // 5. Eviction, explicit invalidation/clear equivalence, and tenant isolation.
    {
        // Tight run cache ceiling (~2 runs fit) forces LRU eviction across 18 dicts.
        let tight_run_cache = Arc::new(DictOwnerRunCache::new(24 * 1024, Some(meta_res.clone())));
        let (batch_evict, res_evict) =
            run_100m_global(&tight_run_cache, AggregateOutputMode::Single, false).await;
        let evict_count = batch_evict
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 count")
            .value(0);
        assert_eq!(evict_count, cold_count);
        assert!(
            tight_run_cache.owner_run_evictions() > 0,
            "tight run cache ceiling must trigger LRU evictions"
        );
        assert!(
            tight_run_cache.map_reserved_bytes() > 0
                && tight_run_cache.map_reserved_bytes() <= tight_run_cache.used_bytes(),
            "retained LRU map backing must remain charged against OracleMetadataResources until clear()"
        );
        drop(batch_evict);
        drop(res_evict);
        tight_run_cache.clear();
        assert_eq!(tight_run_cache.used_bytes(), 0);
        assert_eq!(
            tight_run_cache.map_reserved_bytes(),
            0,
            "clear() must release retained LRU map metadata reservation"
        );

        // Invalidate one dictionary and verify exact restart equivalence.
        run_cache.invalidate_flat(&file_dicts[0]);
        let (batch_after_inv, res_after_inv) =
            run_100m_global(&run_cache, AggregateOutputMode::Single, false).await;
        assert_eq!(
            batch_after_inv
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64 count")
                .value(0),
            cold_count
        );
        assert_eq!(run_cache.owner_run_builds(), 19);
        drop(batch_after_inv);
        drop(res_after_inv);

        // Tenant isolation: same file path/col/slice under tenant_b gets its own run.
        let dict_tenant_b = build_cached_flat(
            &file_cache,
            tenant_b,
            0,
            &[Some("tenant-b-only-1"), Some("tenant-b-only-2")],
        );
        let builds_before = run_cache.owner_run_builds();
        let run_b = run_cache
            .get_or_build_flat(&dict_tenant_b)
            .expect("tenant_b run");
        assert_eq!(run_b.len(), 2);
        assert_eq!(run_cache.owner_run_builds(), builds_before + 1);
        drop(run_b);
        run_cache.clear();
        single_cache.clear();
        assert_eq!(pool.reserved(), 0);
    }

    // 6. Grouped DISTINCT + riders (low/high cardinality + skew, widths 1 and 16):
    //    verify integrated owner folding eliminates post-dedup group re-probing.
    {
        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let plan = PartitionPlan::with_bits(5);
        let mut d0_stream: DistinctWorkerStream<Int64GroupKey, i64> =
            DistinctWorkerStream::new(plan, false);
        let mut d1_stream: DistinctWorkerStream<Int64GroupKey, i32> =
            DistinctWorkerStream::new(plan, false);
        let mut d0_stage = DistinctSwwcStage::new(plan);
        let mut d1_stage = DistinctSwwcStage::new(plan);
        let rider_kinds = vec![
            RiderKind::CountStar,
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
            RiderKind::Avg {
                input_type: DataType::Int64,
            },
        ];
        let mut rider_chunk = RiderChunk::<Int64GroupKey>::with_capacity(2_048, rider_kinds.len());
        let mut rider_chunk_par =
            RiderChunk::<Int64GroupKey>::with_capacity(2_048, rider_kinds.len());

        let mut exp_d0: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
        let mut exp_d1: HashMap<Option<i64>, HashSet<i32>> = HashMap::new();
        let mut exp_cnt: HashMap<Option<i64>, i64> = HashMap::new();
        let mut exp_sum: HashMap<Option<i64>, i64> = HashMap::new();

        // Collect 128 groups (including skewed hot group + NULL group) routed to partition 0.
        let mut p0_groups: Vec<Option<i64>> = Vec::new();
        let mut cand = 0i64;
        while p0_groups.len() < 128 {
            let gk = Int64GroupKey(Some(cand));
            if gk.hash_key(&arena, &hasher).trailing_zeros() >= 5 {
                p0_groups.push(Some(cand));
            }
            cand += 1;
        }
        for (i, &g) in p0_groups.iter().enumerate() {
            let gk = Int64GroupKey(g);
            let gh = gk.hash_key(&arena, &hasher);
            // Skew: group 0 gets 400 rows, others get 16 rows.
            let rows = if i == 0 { 400 } else { 16 };
            for r in 0..rows {
                let v0 = i64::from((r * 7) % 53);
                let v1: i32 = (r * 3) % 19;
                let rider_val = i64::from(r + 1);
                let r_count = RiderState::Count(1);
                let r_sum = RiderState::SumI64 {
                    sum: rider_val,
                    has_value: true,
                };
                let r_avg = RiderState::Avg {
                    sum: f64::from(i32::try_from(rider_val).expect("fits in i32")),
                    count: 1,
                };
                rider_chunk.push_row(gk, &[r_count.clone(), r_sum.clone(), r_avg.clone()]);
                rider_chunk_par.push_row(gk, &[r_count, r_sum, r_avg]);
                *exp_cnt.entry(g).or_default() += 1;
                *exp_sum.entry(g).or_default() += rider_val;

                d0_stage.push(
                    gk,
                    gh,
                    v0,
                    mix_u64(v0.cast_unsigned()),
                    &arena,
                    &mut d0_stream,
                );
                d1_stage.push(
                    gk,
                    gh,
                    v1,
                    mix_u64(u64::from(v1.cast_unsigned())),
                    &arena,
                    &mut d1_stream,
                );
                exp_d0.entry(g).or_default().insert(v0);
                exp_d1.entry(g).or_default().insert(v1);
            }
        }
        d0_stage.flush(&mut d0_stream);
        d1_stage.flush(&mut d1_stream);
        let mut d0_parts = d0_stream.finish();
        let mut d1_parts = d1_stream.finish();
        let p0_d0 = std::mem::take(&mut d0_parts[0]);
        let p0_d1 = std::mem::take(&mut d1_parts[0]);

        let ctx = PartitionMergeContext {
            rider_kinds: &rider_kinds,
            num_distincts: 2,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
            partition_plan: plan,
            owner_share: test_owner_share(&pool, 1),
            phase_grant: None,
        };
        let columns = vec![
            (0, DistinctPartitionChunks::I64(p0_d0.clone())),
            (1, DistinctPartitionChunks::I32(p0_d1.clone())),
        ];
        let mut scratch = super::GroupFoldScratch::new(&columns, ctx.owner_share);
        let merged = merge_partition(&mut scratch, vec![rider_chunk], columns, &ctx)
            .expect("integrated owner-fold merge");
        drop(scratch);
        assert_eq!(
            merged.split_diagnostics().post_dedup_group_reprobes,
            0,
            "integrated owner folding must eliminate post-dedup group re-probing"
        );
        let (groups, reservations) = merged.into_parts();
        assert_eq!(groups.len(), p0_groups.len());
        for g in &groups {
            let key = g.key.0;
            assert_eq!(
                g.distinct_counts[0],
                u64::try_from(exp_d0[&key].len()).expect("fits")
            );
            assert_eq!(
                g.distinct_counts[1],
                u64::try_from(exp_d1[&key].len()).expect("fits")
            );
            assert!(matches!(g.riders[0], RiderState::Count(c) if c == exp_cnt[&key]));
            assert!(
                matches!(g.riders[1], RiderState::SumI64 { sum, has_value: true } if sum == exp_sum[&key])
            );
        }
        drop(reservations);
        assert_eq!(pool.reserved(), 0);

        // Parallel grouped folding (`max_dedup_threads > 1`) also preserves
        // `post_dedup_group_reprobes == 0` and exact parity.
        let par_ctx = PartitionMergeContext {
            max_dedup_threads: 4,
            ..ctx
        };
        let par_merged = merge_partition_with_thresholds(
            vec![rider_chunk_par],
            vec![
                (0, DistinctPartitionChunks::I64(p0_d0)),
                (1, DistinctPartitionChunks::I32(p0_d1)),
            ],
            &par_ctx,
            64,
            64,
        )
        .expect("parallel integrated owner-fold merge");
        assert_eq!(
            par_merged.split_diagnostics().post_dedup_group_reprobes,
            0,
            "parallel grouped folding must eliminate post-dedup group re-probing"
        );
        let (par_groups, par_res) = par_merged.into_parts();
        assert_eq!(par_groups.len(), p0_groups.len());
        for g in &par_groups {
            let key = g.key.0;
            assert_eq!(
                g.distinct_counts[0],
                u64::try_from(exp_d0[&key].len()).expect("fits")
            );
            assert_eq!(
                g.distinct_counts[1],
                u64::try_from(exp_d1[&key].len()).expect("fits")
            );
            assert!(matches!(g.riders[0], RiderState::Count(c) if c == exp_cnt[&key]));
            assert!(
                matches!(g.riders[1], RiderState::SumI64 { sum, has_value: true } if sum == exp_sum[&key])
            );
        }
        drop(par_res);
        assert_eq!(pool.reserved(), 0);

        // Directly exercise parallel bounded owner-region folding (rider-populated
        // `MergeTable` + `> DISTINCT_DIRECT_THRESHOLD` pairs + `max_dedup_threads = 4`
        // + `workers_probe`) and assert parallel workers ran with 0 re-probes.
        {
            use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

            use crate::oracle::fused::merge::table::MergeTable;

            // Fit fewer than the 128 × 129 distinct pairs so these fixtures
            // exercise parallel refinement after actual root exhaustion.
            let par_ctx = PartitionMergeContext {
                owner_share: super::bounded_test_share(&pool, 1800 * 1024),
                ..par_ctx
            };
            let mut par_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &rider_kinds, 1, false);
            let mut par_tracked = TrackedReservation::new("test_parallel_owner_fold", &pool);
            par_tracked
                .sync_exact(par_table.allocated_bytes())
                .expect("init par_table res");
            let mut par_stream: DistinctWorkerStream<Int64GroupKey, i64> =
                DistinctWorkerStream::new(plan, false);
            let mut par_stage = DistinctSwwcStage::new(plan);
            let mut par_expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            // 128 groups * 280 pairs = 35,840 pairs (> DISTINCT_DIRECT_THRESHOLD = 32,768).
            for &g in &p0_groups {
                let gk = Int64GroupKey(g);
                let gh = gk.hash_key(&arena, &hasher);
                let _ = par_table
                    .try_probe_or_insert(gk, gh, &rider_kinds, &arena, &hasher, &mut par_tracked, 0)
                    .expect("seed rider group");
                for r in 0..280i64 {
                    let v = (r * 13) % 129;
                    par_stage.push(
                        gk,
                        gh,
                        v,
                        mix_u64(v.cast_unsigned()),
                        &arena,
                        &mut par_stream,
                    );
                    par_expected.entry(g).or_default().insert(v);
                }
            }
            par_stage.flush(&mut par_stream);
            let mut par_parts = par_stream.finish();
            let par_p0 = std::mem::take(&mut par_parts[0]);
            let workers_probe = AtomicUsize::new(0);
            DistinctPartitionChunks::I64(par_p0)
                .fold_into_merge_table_with_threshold(
                    0,
                    &mut par_table,
                    &par_ctx,
                    (&mut par_tracked, 0),
                    64,
                    Some(&workers_probe),
                )
                .expect("parallel owner-region fold must succeed");
            assert!(
                workers_probe.load(AtomicOrdering::SeqCst) > 0,
                "parallel owner-region workers must execute"
            );
            assert_eq!(
                par_table.post_dedup_group_reprobes(),
                0,
                "parallel owner-region fold must fold into direct-indexed slots with 0 MergeTable re-probes"
            );
            let drained = par_table
                .try_drain_groups(&mut par_tracked, 0, None)
                .expect("drain parallel owner-region fold groups");
            assert_eq!(drained.len(), p0_groups.len());
            for g in &drained {
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(par_expected[&g.key.0].len()).expect("fits")
                );
            }
            drop(drained);
            drop(par_table);
            drop(par_tracked);
            assert_eq!(pool.reserved(), 0);

            // Empty-table parallel folding with shared groups across 4
            // overlapping input chunks: group-hash sub-bucketing guarantees
            // each group belongs to strictly 1 worker (`post_dedup_group_reprobes == 0`).
            let mut empty_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &[], 1, false);
            let mut empty_tracked =
                TrackedReservation::new("test_empty_parallel_group_fold", &pool);
            empty_tracked
                .sync_exact(empty_table.allocated_bytes())
                .expect("init empty_table res");
            let mut overlapping_chunks = Vec::new();
            let mut empty_expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            for chunk_idx in 0..4i64 {
                let mut s: DistinctWorkerStream<Int64GroupKey, i64> =
                    DistinctWorkerStream::new(plan, false);
                let mut st = DistinctSwwcStage::new(plan);
                for &g in &p0_groups {
                    let gk = Int64GroupKey(g);
                    let gh = gk.hash_key(&arena, &hasher);
                    for r in 0..70i64 {
                        let v = (r * 13 + chunk_idx * 17) % 129;
                        st.push(gk, gh, v, mix_u64(v.cast_unsigned()), &arena, &mut s);
                        empty_expected.entry(g).or_default().insert(v);
                    }
                }
                st.flush(&mut s);
                let mut parts = s.finish();
                overlapping_chunks.extend(std::mem::take(&mut parts[0]));
            }
            let empty_ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 4,
                cancel: None,
                top_k: None,
                partition_plan: plan,
                owner_share: par_ctx.owner_share,
                phase_grant: None,
            };
            let empty_workers_probe = AtomicUsize::new(0);
            DistinctPartitionChunks::I64(overlapping_chunks.clone())
                .fold_into_merge_table_with_threshold(
                    0,
                    &mut empty_table,
                    &empty_ctx,
                    (&mut empty_tracked, 0),
                    64,
                    Some(&empty_workers_probe),
                )
                .expect("empty-table parallel group-hash fold must succeed");
            assert!(
                empty_workers_probe.load(AtomicOrdering::SeqCst) > 1,
                "empty-table parallel group-hash fold must fan out across multiple workers"
            );
            assert_eq!(
                empty_table.post_dedup_group_reprobes(),
                0,
                "group-hash sub-bucketing must insert every group once with 0 cross-worker re-probes"
            );
            let empty_drained = empty_table
                .try_drain_groups(&mut empty_tracked, 0, None)
                .expect("drain empty-table parallel groups");
            assert_eq!(empty_drained.len(), p0_groups.len());
            for g in &empty_drained {
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(empty_expected[&g.key.0].len()).expect("fits")
                );
            }
            drop(empty_drained);
            drop(empty_table);
            drop(empty_tracked);
            assert_eq!(pool.reserved(), 0);

            // Empty-table `Partial` parallel folding over the same 128 shared
            // groups across 4 overlapping chunks: `LocalGroupValues` groups
            // interleaved survivors per key so `MergeTable` sees 0 re-probes.
            let mut partial_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &[], 1, true);
            let mut partial_tracked =
                TrackedReservation::new("test_empty_parallel_partial_fold", &pool);
            partial_tracked
                .sync_exact(partial_table.allocated_bytes())
                .expect("init partial_table res");
            let partial_ctx = PartitionMergeContext {
                mode: AggregateOutputMode::Partial,
                owner_share: super::bounded_test_share(&pool, 3840 * 1024),
                ..empty_ctx
            };
            let partial_workers_probe = AtomicUsize::new(0);
            DistinctPartitionChunks::I64(overlapping_chunks)
                .fold_into_merge_table_with_threshold(
                    0,
                    &mut partial_table,
                    &partial_ctx,
                    (&mut partial_tracked, 0),
                    64,
                    Some(&partial_workers_probe),
                )
                .expect("empty-table Partial parallel fold must succeed");
            assert!(
                partial_workers_probe.load(AtomicOrdering::SeqCst) > 1,
                "empty-table Partial parallel fold must fan out across multiple workers"
            );
            assert_eq!(
                partial_table.post_dedup_group_reprobes(),
                0,
                "empty-table Partial parallel fold must insert every group once with 0 re-probes"
            );
            let partial_drained = partial_table
                .try_drain_groups(&mut partial_tracked, 0, None)
                .expect("drain empty-table Partial parallel groups");
            assert_eq!(partial_drained.len(), p0_groups.len());
            for g in &partial_drained {
                assert_eq!(g.distinct_values[0].len(), empty_expected[&g.key.0].len());
            }
            drop(partial_drained);
            drop(partial_table);
            drop(partial_tracked);
            assert_eq!(pool.reserved(), 0);
        }
    }

    // 7. GroupedDict (Q13 shape) integrated owner folding + tight-pool OOM settlement.
    {
        let grouped_dict_spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Utf8)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                val_kind: DistinctValKind::I64,
                data_type: DataType::Int64,
            }],
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Single,
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "phrase",
                DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new("user_id", DataType::Int64, true),
        ]));
        let make_dict_batch = |dict_vals: &[&str], rows: &[(Option<u32>, Option<i64>)]| {
            let vals = Arc::new(StringArray::from(dict_vals.to_vec()));
            let keys = UInt32Array::from(rows.iter().map(|(k, _)| *k).collect::<Vec<_>>());
            let dict_arr = Arc::new(
                arrow::array::DictionaryArray::<arrow::datatypes::UInt32Type>::try_new(keys, vals)
                    .expect("dict array"),
            );
            let uids = Arc::new(Int64Array::from(
                rows.iter().map(|(_, u)| *u).collect::<Vec<_>>(),
            ));
            RecordBatch::try_new(Arc::clone(&schema), vec![dict_arr, uids]).expect("batch")
        };

        let b0 = make_dict_batch(
            &["", "hot", "cold"],
            &[
                (Some(0), Some(10)),
                (Some(0), Some(10)),
                (Some(1), Some(1)),
                (Some(1), Some(2)),
                (Some(1), None),
                (None, Some(99)),
            ],
        );
        let b1 = make_dict_batch(
            &["hot", "extra", ""],
            &[
                (Some(0), Some(2)),
                (Some(0), Some(3)),
                (Some(1), Some(7)),
                (Some(2), Some(11)),
            ],
        );

        let mut w0 = FusedDistinctAggregator::new_for_worker(
            grouped_dict_spec.clone(),
            Arc::clone(&pool),
            None,
            0,
        );
        let mut w1 = FusedDistinctAggregator::new_for_worker(
            grouped_dict_spec.clone(),
            Arc::clone(&pool),
            None,
            1,
        );
        w0.ingest_batch(&b0).expect("w0 grouped dict");
        w1.ingest_batch(&b1).expect("w1 grouped dict");
        let (batch, res) = merge_workers_parallel(
            grouped_dict_spec.clone(),
            vec![w0, w1],
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            2,
            None,
            None,
        )
        .await
        .expect("grouped dict merge");
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("group utf8");
        let d_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("distinct i64");
        let c_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count i64");
        let mut got: HashMap<Option<String>, (i64, i64)> = HashMap::new();
        for r in 0..batch.num_rows() {
            let k = (!g_col.is_null(r)).then(|| g_col.value(r).to_owned());
            got.insert(k, (d_col.value(r), c_col.value(r)));
        }
        assert_eq!(got.get(&Some(String::new())), Some(&(2, 3)));
        assert_eq!(got.get(&Some("hot".to_owned())), Some(&(3, 5)));
        assert_eq!(got.get(&Some("extra".to_owned())), Some(&(1, 1)));
        assert_eq!(got.get(&None), Some(&(1, 1)));
        drop(batch);
        drop(res);
        assert_eq!(pool.reserved(), 0);

        // Tight-pool OOM that PASSES ingest completely and fails cleanly in
        // `merge_workers_parallel` (Partial mode forces materialization against
        // the tight query pool), settling `pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
        let tight_cache = Arc::new(DictOwnerRunCache::new(
            16 * 1024 * 1024,
            Some(meta_res.clone()),
        ));
        let mut agg = FusedDistinctAggregator::new_for_worker(
            global_spec.clone(),
            Arc::clone(&tight_pool),
            None,
            0,
        );
        agg.set_owner_run_cache(Arc::clone(&tight_cache));
        for d in &file_dicts {
            agg.ingest_global_full_dict(0, d, 100_000)
                .expect("ingest must succeed under 8 KiB pool so merge stage is tested");
        }
        assert_eq!(agg.owner_run_count(0), 18);
        let Err(err) = merge_workers_parallel(
            global_spec,
            vec![agg],
            AggregateOutputMode::Partial,
            Arc::clone(&tight_pool),
            2,
            None,
            None,
        )
        .await
        else {
            panic!("tight pool must refuse global owner-run merge stage");
        };
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        tight_cache.clear();
        assert_eq!(
            tight_pool.reserved(),
            0,
            "merge-stage tight-pool OOM must settle pool.reserved() == 0"
        );
    }
}

/// End-to-end real persisted compressed Vortex file test proving that
/// global `COUNT(DISTINCT s)` reaches `DictOwnerRunCache` through the real
/// SQL/DataFusion planner (`fuse_vortex_plans` + production
/// `BifrostStorage` / `ImmutableFileCache` / `DecodedOnPairCache` /
/// `FrontCodedDictSession`) with zero row-code visits and zero query-arena
/// byte copies on both cold and warm runs, while filtered, partial, and
/// unreferenced queries retain exact counted fallback and zero-leak OOM
/// settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_compressed_vortex_global_distinct_reaches_owner_runs_with_zero_row_visits() {
    use std::any::Any;
    use std::collections::HashSet;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
    use arrow::record_batch::RecordBatch;
    use datafusion::catalog::Session;
    use datafusion::datasource::{TableProvider, TableType};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex_datafusion::VortexAccessPlan;
    use wyrd_spec::DataTenantId;

    use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
    use crate::oracle::BifrostIcebergStorage;
    use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
    use crate::oracle::fused::distinct_exec::{
        ARENA_COPIED_BYTES_METRIC, FALLBACK_HITS_METRIC, FULL_DICT_OWNER_RUN_HITS_METRIC,
        FusedDistinctRidersExec, ROW_CODE_VISITS_METRIC,
    };
    use crate::oracle::fused::planner::fuse_vortex_plans;
    use crate::oracle::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
    use crate::resources::{OracleResources, OracleSessionShape};
    use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    /// Recursively sums `metric_name` across every [`FusedDistinctRidersExec`]
    /// node in `plan`.
    fn sum_distinct_metric(plan: &Arc<dyn ExecutionPlan>, metric_name: &str) -> usize {
        let mut total = 0usize;
        if (plan.as_ref() as &dyn Any).is::<FusedDistinctRidersExec>()
            && let Some(metrics) = plan.metrics()
        {
            total =
                total.saturating_add(metrics.sum_by_name(metric_name).map_or(0, |v| v.as_usize()));
        }
        for child in plan.children() {
            total = total.saturating_add(sum_distinct_metric(child, metric_name));
        }
        total
    }

    /// Returns `true` if `plan` or any descendant is a
    /// [`FusedDistinctRidersExec`].
    fn has_fused_distinct_exec(plan: &Arc<dyn ExecutionPlan>) -> bool {
        if (plan.as_ref() as &dyn Any).is::<FusedDistinctRidersExec>() {
            return true;
        }
        plan.children().iter().any(|c| has_fused_distinct_exec(c))
    }

    /// Minimal [`TableProvider`] serving persisted warehouse Vortex files
    /// through the production [`vortex_source_with_options`] and
    /// [`hot_file_scan`] seam.
    #[derive(Debug)]
    struct PersistedWarehouseTable {
        /// Logical Arrow schema of the persisted files.
        schema: SchemaRef,
        /// Production warehouse owning the object store and caches.
        warehouse: Arc<BifrostIcebergStorage>,
        /// Tenant identity used for cache keying and seal validation.
        tenant: DataTenantId,
        /// Ordered `(location, size_bytes)` descriptors of persisted files.
        files: Vec<(String, usize)>,
    }

    #[async_trait::async_trait]
    impl TableProvider for PersistedWarehouseTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        /// Reports inexact filter pushdown so DataFusion retains an exact
        /// post-scan filter while forwarding predicates to the Vortex source.
        ///
        /// # Errors
        ///
        /// Never returns an error.
        fn supports_filters_pushdown(
            &self,
            filters: &[&Expr],
        ) -> datafusion::error::Result<Vec<TableProviderFilterPushDown>> {
            Ok(vec![TableProviderFilterPushDown::Inexact; filters.len()])
        }

        /// Builds a production [`hot_file_scan`] plan (wrapped in a projection
        /// when `projection` is `Some`) over [`Self::files`].
        ///
        /// # Errors
        ///
        /// Returns a DataFusion error if constructing the file scan or
        /// projection plan fails.
        async fn scan(
            &self,
            _state: &dyn Session,
            projection: Option<&[usize]>,
            _filters: &[Expr],
            _limit: Option<usize>,
        ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
                self.tenant,
                &self.schema,
                true,
                None,
            );
            let hot_files = self
                .files
                .iter()
                .map(|(location, size_bytes)| HotFileSource {
                    location: location.clone(),
                    size_bytes: *size_bytes,
                    row_count: None,
                    event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
                })
                .collect();
            let plan = hot_file_scan(
                source,
                hot_files,
                &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
                &self.schema,
                None,
                &Arc::new(OracleSessionShape::for_test().config_options()),
                Some(2),
            )?;
            if let Some(indices) = projection {
                let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> =
                    indices
                        .iter()
                        .map(|&idx| {
                            let field = self.schema.field(idx);
                            (
                                Arc::new(datafusion::physical_expr::expressions::Column::new(
                                    field.name(),
                                    idx,
                                ))
                                    as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                                field.name().clone(),
                            )
                        })
                        .collect();
                return Ok(Arc::new(
                    datafusion::physical_plan::projection::ProjectionExec::try_new(exprs, plan)?,
                ));
            }
            Ok(plan)
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = OracleResources::for_test();
    let managed_bytes = oracle
        .snapshot()
        .expect("oracle resource snapshot")
        .plan
        .managed_memory_bytes as u64;
    let policy =
        BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
            .expect("resolve storage policy");
    let storage = BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: dir.path().to_path_buf(),
        },
        policy,
    )
    .expect("create local BifrostStorage")
    .with_oracle_caches(&oracle.metadata())
    .expect("wire oracle caches");
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", dir.path().display()),
    ));
    let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant id");
    let store = Arc::clone(warehouse.storage().objects());
    let onpair_cache = warehouse
        .storage()
        .decoded_onpair_cache()
        .expect("decoded_onpair_cache must be enabled")
        .clone();
    let owner_run_cache = Arc::clone(onpair_cache.owner_run_cache());

    let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)]));

    // Write 2 real compressed two-layer Vortex files using the production
    // `BifrostVortexWriter` (`two_layer_compact: true`) of 80,000 rows each
    // (160,000 total rows > 65,536-row scan split boundary) with repeated
    // codes, empty strings "", NULLs, and overlapping vocabularies.
    let mut expected_all: HashSet<String> = HashSet::new();
    let mut expected_non_empty: HashSet<String> = HashSet::new();
    let mut persisted_files: Vec<(String, usize)> = Vec::new();
    let vocab_a: Vec<String> = std::iter::once(String::new())
        .chain((0..250).map(|i| format!("search-phrase-shared-{i:04}")))
        .chain((0..250).map(|i| format!("search-phrase-file0-only-{i:04}")))
        .collect();
    let vocab_b: Vec<String> = std::iter::once(String::new())
        .chain((0..250).map(|i| format!("search-phrase-shared-{i:04}")))
        .chain((0..250).map(|i| format!("search-phrase-file1-only-{i:04}")))
        .collect();

    for (file_idx, vocab) in [&vocab_a, &vocab_b].into_iter().enumerate() {
        let n = 80_000usize;
        let mut vals: Vec<Option<&str>> = Vec::with_capacity(n);
        for i in 0..n {
            if i % 17 == 0 {
                vals.push(None);
            } else {
                // First 5 rows in file 0 reference only vocab[1] so a
                // partial VortexAccessPlan 0..5 omits 500 unreferenced entries.
                let s = if file_idx == 0 && i < 5 {
                    vocab[1].as_str()
                } else {
                    vocab[i % vocab.len()].as_str()
                };
                expected_all.insert(s.to_owned());
                if !s.is_empty() {
                    expected_non_empty.insert(s.to_owned());
                }
                vals.push(Some(s));
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vals)) as ArrayRef],
        )
        .expect("record batch");
        let loc = format!("{tenant}/hits_distinct_part_{file_idx}.vortex");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            &loc,
            VortexWriterOptions {
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open two-layer BifrostVortexWriter");
        writer.write(&batch).expect("write batch");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex file");
        let size_bytes = raw_bytes.len();
        let obj_path = ObjPath::from(loc.clone());
        store
            .put(&obj_path, bytes::Bytes::from(raw_bytes).into())
            .await
            .expect("put compressed vortex");
        persisted_files.push((loc, size_bytes));
    }

    let run_sql = |sql: &str, pool_bytes: usize, fuse: bool| {
        let warehouse = Arc::clone(&warehouse);
        let schema = Arc::clone(&schema);
        let files = persisted_files.clone();
        let sql = sql.to_owned();
        async move {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_bytes));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                runtime,
            );
            ctx.register_table(
                "t",
                Arc::new(PersistedWarehouseTable {
                    schema,
                    warehouse,
                    tenant,
                    files,
                }),
            )
            .expect("register table");
            let raw_plan = ctx
                .sql(&sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("physical plan");
            let plan = if fuse {
                fuse_vortex_plans(raw_plan)
            } else {
                raw_plan
            };
            bind_plan_attempt_context(plan.as_ref(), None, Some(Arc::clone(&pool)));
            let res = collect(Arc::clone(&plan), ctx.task_ctx()).await;
            (plan, res, pool)
        }
    };

    // Reference un-fused DataFusion COUNT(DISTINCT s) for exact parity.
    let (_, df_all_res, df_pool) =
        run_sql("SELECT COUNT(DISTINCT s) FROM t", 128 << 20, false).await;
    let df_all = df_all_res.expect("df unfiltered")[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(df_all, i64::try_from(expected_all.len()).expect("fits"));
    assert_eq!(df_pool.reserved(), 0);

    // 1. Cold execution through fuse_vortex_plans + shared DecodedOnPairCache.
    let builds_before_cold = owner_run_cache.owner_run_builds();
    let (cold_plan, cold_res, cold_pool) =
        run_sql("SELECT COUNT(DISTINCT s) FROM t", 128 << 20, true).await;
    assert!(
        has_fused_distinct_exec(&cold_plan),
        "query must fuse into FusedDistinctRidersExec"
    );
    let cold_batches = cold_res.expect("cold fused execution");
    let cold_cnt = cold_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        cold_cnt, df_all,
        "cold COUNT(DISTINCT) parity vs DataFusion"
    );
    let cold_owner_hits = sum_distinct_metric(&cold_plan, FULL_DICT_OWNER_RUN_HITS_METRIC);
    let cold_row_visits = sum_distinct_metric(&cold_plan, ROW_CODE_VISITS_METRIC);
    let cold_arena_bytes = sum_distinct_metric(&cold_plan, ARENA_COPIED_BYTES_METRIC);
    let cold_fallbacks = sum_distinct_metric(&cold_plan, FALLBACK_HITS_METRIC);
    assert!(
        cold_owner_hits > 0,
        "cold real compressed Vortex scan must admit full-dict owner runs \
             (hits={cold_owner_hits}, row_visits={cold_row_visits}, arena_bytes={cold_arena_bytes}, \
             fallbacks={cold_fallbacks}, builds={}, onpair_stats={:?}, file_cache_stats={:?})",
        owner_run_cache.owner_run_builds(),
        onpair_cache.stats(),
        warehouse
            .storage()
            .immutable_file_cache()
            .map(|c| c.dict_hot_path_stats()),
    );
    assert_eq!(
        cold_row_visits, 0,
        "cold proven full-dict owner-run scan must visit zero row codes"
    );
    assert_eq!(
        cold_arena_bytes, 0,
        "cold proven full-dict owner-run scan must copy zero bytes into query arena"
    );
    assert_eq!(
        cold_fallbacks, 0,
        "cold proven full-dict scan must have zero fallbacks"
    );
    assert!(
        owner_run_cache.owner_run_builds() > builds_before_cold,
        "cold execution must build cached owner runs"
    );
    drop(cold_batches);
    assert_eq!(cold_pool.reserved(), 0);

    // 2. Second warm execution: owner_run_builds delta == 0, evictions delta == 0,
    //    row_code_visits == 0, arena_copied_bytes == 0.
    let builds_before_warm = owner_run_cache.owner_run_builds();
    let evictions_before_warm = owner_run_cache.owner_run_evictions();
    let (warm_plan, warm_res, warm_pool) =
        run_sql("SELECT COUNT(DISTINCT s) FROM t", 128 << 20, true).await;
    let warm_batches = warm_res.expect("warm fused execution");
    let warm_cnt = warm_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        warm_cnt, df_all,
        "warm COUNT(DISTINCT) parity vs DataFusion"
    );
    assert_eq!(
        owner_run_cache.owner_run_builds() - builds_before_warm,
        0,
        "warm execution must reuse cached owner runs with zero rebuilds"
    );
    assert_eq!(
        owner_run_cache.owner_run_evictions() - evictions_before_warm,
        0,
        "warm execution within capacity must incur zero evictions"
    );
    assert!(
        sum_distinct_metric(&warm_plan, FULL_DICT_OWNER_RUN_HITS_METRIC) > 0,
        "warm execution must hit full-dict owner runs"
    );
    assert_eq!(
        sum_distinct_metric(&warm_plan, ROW_CODE_VISITS_METRIC),
        0,
        "warm execution must visit zero row codes"
    );
    assert_eq!(
        sum_distinct_metric(&warm_plan, ARENA_COPIED_BYTES_METRIC),
        0,
        "warm execution must copy zero bytes into query arena"
    );
    assert_eq!(
        sum_distinct_metric(&warm_plan, FALLBACK_HITS_METRIC),
        0,
        "warm execution must have zero fallbacks"
    );
    drop(warm_batches);
    assert_eq!(warm_pool.reserved(), 0);

    // 3. Filtered query: must take exact counted fallback with exact parity.
    let (_, df_filt_res, df_filt_pool) = run_sql(
        "SELECT COUNT(DISTINCT s) FROM t WHERE s <> ''",
        128 << 20,
        false,
    )
    .await;
    let df_filt = df_filt_res.expect("df filtered")[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        df_filt,
        i64::try_from(expected_non_empty.len()).expect("fits")
    );
    assert_eq!(df_filt_pool.reserved(), 0);

    let (filt_plan, filt_res, filt_pool) = run_sql(
        "SELECT COUNT(DISTINCT s) FROM t WHERE s <> ''",
        128 << 20,
        true,
    )
    .await;
    let filt_batches = filt_res.expect("fused filtered execution");
    let filt_cnt = filt_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(filt_cnt, df_filt, "filtered COUNT(DISTINCT) parity");
    assert!(
        sum_distinct_metric(&filt_plan, FALLBACK_HITS_METRIC) > 0,
        "filtered query must take counted fallback"
    );
    assert!(
        sum_distinct_metric(&filt_plan, ROW_CODE_VISITS_METRIC) > 0,
        "filtered query must visit row codes on fallback"
    );
    assert_eq!(
        sum_distinct_metric(&filt_plan, FULL_DICT_OWNER_RUN_HITS_METRIC),
        0,
        "filtered query must not attach unfiltered full-dict owner runs"
    );
    drop(filt_batches);
    assert_eq!(filt_pool.reserved(), 0);

    // 4. Partial VortexAccessPlan (rows 0..5 of file 0) must deny full-dict
    //    admission, take counted fallback, and count only the 1 referenced
    //    non-null value (never the 500 unreferenced dictionary entries).
    {
        use datafusion::common::tree_node::{Transformed, TreeNode as _};
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::physical_plan::FileGroup;

        let partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&partial_pool))
            .build_arc()
            .expect("runtime");
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        ctx.register_table(
            "t",
            Arc::new(PersistedWarehouseTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&warehouse),
                tenant,
                files: vec![persisted_files[0].clone()],
            }),
        )
        .expect("register");
        let raw_plan = ctx
            .sql("SELECT COUNT(DISTINCT s) FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(raw_plan);
        let meta0 = store
            .head(&ObjPath::from(persisted_files[0].0.clone()))
            .await
            .expect("head file 0");
        let mut pf_partial = PartitionedFile::from(meta0);
        pf_partial
            .extensions
            .insert(VortexAccessPlan::default().with_row_range(0..5));
        let partial_plan = fused
            .transform_down(|node| {
                if let Some(exec) =
                    (node.as_ref() as &dyn Any).downcast_ref::<FusedDistinctRidersExec>()
                {
                    let mut spec = (**exec.spec()).clone();
                    spec.file_scan_config.file_groups =
                        vec![FileGroup::new(vec![pf_partial.clone()])];
                    let rebuilt = FusedDistinctRidersExec::from_spec(spec);
                    return Ok(Transformed::yes(Arc::new(rebuilt)));
                }
                Ok(Transformed::no(node))
            })
            .expect("rewrite partial plan")
            .data;
        bind_plan_attempt_context(partial_plan.as_ref(), None, Some(Arc::clone(&partial_pool)));
        let partial_batches = collect(Arc::clone(&partial_plan), ctx.task_ctx())
            .await
            .expect("execute partial access plan");
        let partial_cnt = partial_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0);
        assert_eq!(
            partial_cnt, 1,
            "partial VortexAccessPlan 0..5 must count only referenced entry, never unreferenced dict entries"
        );
        assert!(
            sum_distinct_metric(&partial_plan, FALLBACK_HITS_METRIC) > 0,
            "partial VortexAccessPlan must take counted fallback"
        );
        assert_eq!(
            sum_distinct_metric(&partial_plan, FULL_DICT_OWNER_RUN_HITS_METRIC),
            0,
            "partial VortexAccessPlan must never admit full-dict owner runs"
        );
        drop(partial_batches);
        assert_eq!(partial_pool.reserved(), 0);
    }

    // 5. Explicit persisted Vortex denial cases:
    //    (a) all-NULL codes over a non-empty dictionary value table,
    //    (b) non-null dictionary value referenced only by invalid/NULL codes,
    //    (c) dictionary with `all_values_referenced == false` (unreferenced value).
    //    Each must decline full-dict owner runs, take counted fallback, match
    //    exact SQL COUNT(DISTINCT), and settle `pool.reserved() == 0`.
    {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use url::Url;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::dict::{DictArrayExt as _, DictArraySlotsExt as _};
        use vortex::array::arrays::{
            Dict, DictArray, PrimitiveArray, StructArray as VortexStructArray, VarBinArray,
        };
        use vortex::array::dtype::{DType, FieldNames, Nullability};
        use vortex::array::validity::Validity;
        use vortex::buffer::Buffer;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex_datafusion::VortexFormat;

        let deny_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let deny_session = crate::oracle::vortex_scan::with_session_decoded_onpair_cache(
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
            Arc::clone(&onpair_cache),
        );
        // Use `FlatLayoutStrategy::default()` directly (no `ConstantStrategy` or
        // `DictStrategy` re-encoding) so all-NULL codes, null-only-referenced
        // values, and `all_values_referenced == false` `DictArray`s persist
        // verbatim on disk.
        let flat_strategy: Arc<dyn vortex::layout::LayoutStrategy> =
            Arc::new(FlatLayoutStrategy::default());

        let write_dict_vortex =
            |prefix: &'static str, dict_arr: vortex::array::ArrayRef, len: usize| {
                let store = Arc::clone(&deny_store);
                let session = deny_session.clone();
                let strategy = Arc::clone(&flat_strategy);
                async move {
                    let struct_arr = VortexStructArray::try_new(
                        FieldNames::from(["s"]),
                        vec![dict_arr],
                        len,
                        Validity::NonNullable,
                    )
                    .expect("struct")
                    .into_array();
                    let path = ObjPath::from(format!("{prefix}/part-0.vortex"));
                    let mut writer = ObjectStoreWrite::new(store, &path)
                        .await
                        .expect("open deny writer");
                    session
                        .write_options()
                        .with_strategy(strategy)
                        .write(&mut writer, struct_arr.to_array_stream())
                        .await
                        .expect("write deny vortex");
                    vortex::io::VortexWrite::shutdown(&mut writer)
                        .await
                        .expect("shutdown deny writer");
                }
            };

        let n_rows = 256usize;
        // (a) All-NULL codes over a non-empty dictionary value table.
        {
            let values = VarBinArray::from_iter(
                [Some("phantom_a"), Some("phantom_b")],
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let codes =
                PrimitiveArray::new(Buffer::from_iter(vec![0u32; n_rows]), Validity::AllInvalid)
                    .into_array();
            let dict = DictArray::try_new(codes, values)
                .expect("all-null dict")
                .into_array();
            write_dict_vortex("deny_all_null", dict, n_rows).await;
        }
        // (b) Non-null dictionary value referenced ONLY by invalid/NULL codes.
        {
            let values = VarBinArray::from_iter(
                [Some("valid_alpha"), Some("phantom_null_only")],
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let raw_codes: Vec<u32> = (0..n_rows)
                .map(|i| u32::try_from(i % 2).expect("u32"))
                .collect();
            let validity = Validity::from_iter((0..n_rows).map(|i| i % 2 == 0));
            let codes = PrimitiveArray::new(Buffer::from_iter(raw_codes), validity).into_array();
            let dict = DictArray::try_new(codes, values)
                .expect("null-only-ref dict")
                .into_array();
            write_dict_vortex("deny_null_only_ref", dict, n_rows).await;
        }
        // (c) Dictionary with `all_values_referenced == false` (unreferenced entry).
        {
            let values = VarBinArray::from_iter(
                [Some("alpha"), Some("beta"), Some("unreferenced_gamma")],
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let raw_codes: Vec<u32> = (0..n_rows)
                .map(|i| u32::try_from(i % 2).expect("u32"))
                .collect();
            let codes =
                PrimitiveArray::new(Buffer::from_iter(raw_codes), Validity::AllValid).into_array();
            let dict = DictArray::try_new(codes, values)
                .expect("unreferenced dict")
                .into_array();
            write_dict_vortex("deny_unreferenced", dict, n_rows).await;
        }

        for (prefix, expected_count, expected_validity_kind) in [
            ("deny_all_null", 0i64, "all_invalid"),
            ("deny_null_only_ref", 1i64, "array"),
            ("deny_unreferenced", 2i64, "all_valid"),
        ] {
            // Reopen the persisted Vortex file and explicitly verify the
            // on-disk `DictArray` kept its non-empty values, expected codes
            // validity, and `has_all_values_referenced() == false`.
            {
                use datafusion::datasource::listing::PartitionedFile;
                use futures_util::TryStreamExt as _;
                use vortex::array::arrays::Struct as VortexStruct;
                use vortex::array::arrays::struct_::StructArrayExt as _;

                let obj_path = ObjPath::from(format!("{prefix}/part-0.vortex"));
                let meta = deny_store.head(&obj_path).await.expect("head deny file");
                let pf = PartitionedFile::from(meta);
                let opened = crate::oracle::vortex_scan::open_session_vortex_file(
                    &deny_session,
                    &deny_store,
                    &pf,
                )
                .await
                .expect("reopen deny vortex file");
                let chunks: Vec<vortex::array::ArrayRef> = opened
                    .scan()
                    .expect("scan builder")
                    .into_array_stream()
                    .expect("array stream")
                    .try_collect()
                    .await
                    .expect("collect deny chunks");
                assert_eq!(chunks.len(), 1, "{prefix}: expected 1 persisted chunk");
                let struct_arr = chunks[0]
                    .as_opt::<VortexStruct>()
                    .expect("persisted chunk must be StructArray");
                let dict = struct_arr
                    .unmasked_field(0)
                    .as_opt::<Dict>()
                    .unwrap_or_else(|| {
                        panic!(
                            "{prefix}: persisted column must remain DictArray, got {}",
                            struct_arr.unmasked_field(0).encoding_id()
                        )
                    });
                assert!(
                    !dict.values().is_empty(),
                    "{prefix}: persisted dict must have non-empty values"
                );
                assert!(
                    !dict.has_all_values_referenced(),
                    "{prefix}: persisted dict must keep has_all_values_referenced() == false"
                );
                let codes_validity = dict.codes().validity().expect("codes validity");
                match expected_validity_kind {
                    "all_invalid" => assert!(
                        matches!(codes_validity, Validity::AllInvalid),
                        "{prefix}: expected Validity::AllInvalid, got {codes_validity:?}"
                    ),
                    "array" => assert!(
                        matches!(codes_validity, Validity::Array(_)),
                        "{prefix}: expected Validity::Array(_), got {codes_validity:?}"
                    ),
                    "all_valid" => assert!(
                        matches!(codes_validity, Validity::NonNullable | Validity::AllValid),
                        "{prefix}: expected NonNullable/AllValid, got {codes_validity:?}"
                    ),
                    other => panic!("unexpected validity kind {other}"),
                }
            }
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("deny runtime");
            runtime.register_object_store(
                &Url::parse("memory://deny-dict/").expect("url"),
                Arc::clone(&deny_store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(deny_session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url =
                ListingTableUrl::parse(format!("memory://deny-dict/{prefix}/")).expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("deny listing table"),
            );
            ctx.register_table("t", table).expect("register deny table");
            let plan = fuse_vortex_plans(
                ctx.sql("SELECT COUNT(DISTINCT s) FROM t")
                    .await
                    .expect("deny sql")
                    .create_physical_plan()
                    .await
                    .expect("deny plan"),
            );
            assert!(has_fused_distinct_exec(&plan), "{prefix}: must fuse");
            let batches = collect(Arc::clone(&plan), ctx.task_ctx())
                .await
                .expect("execute deny plan");
            let got = batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64")
                .value(0);
            assert_eq!(
                got, expected_count,
                "{prefix}: exact COUNT(DISTINCT) parity"
            );
            assert!(
                sum_distinct_metric(&plan, FALLBACK_HITS_METRIC) > 0,
                "{prefix}: must take counted fallback"
            );
            assert_eq!(
                sum_distinct_metric(&plan, FULL_DICT_OWNER_RUN_HITS_METRIC),
                0,
                "{prefix}: must not admit full-dict owner runs"
            );
            drop(batches);
            assert_eq!(pool.reserved(), 0, "{prefix}: pool must settle to 0");
        }
    }

    // 6. Tight-pool OOM on filtered fallback above the 4 KiB worker-init floor
    //    so worker initialization succeeds and OOM triggers during ingestion /
    //    merge, returning `ResourcesExhausted` and settling `pool.reserved() == 0`.
    let (_, oom_res, oom_pool) = run_sql(
        "SELECT COUNT(DISTINCT s) FROM t WHERE s <> ''",
        48 * 1024,
        true,
    )
    .await;
    let err = oom_res.expect_err("48 KiB pool must refuse filtered distinct during ingest/merge");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted under tight pool, got {err:?}"
    );
    assert_eq!(
        oom_pool.reserved(),
        0,
        "tight-pool OOM must settle pool.reserved() == 0"
    );
}

/// Realistic-scale contract test for runtime-partitioned bounded DISTINCT
/// owner folding:
///
/// 1. Runtime `PartitionPlan` sizing for absent estimates, small/large/100M-row
///    and overflow inputs, narrow fit, wide grant and width floor.
/// 2. Disjoint, complete hash routing compatible with `table_hash` H1/H2
///    layout across multi-level 8-way `SubSplitFilter` refinement.
/// 3. Zero full physical pair re-scatter on subdivision, zero owner-table
///    growth after fitting init, and zero repeated hash computation for
///    carried hashes.
/// 4. Width-1 vs multi-owner exact parity across dictionary, mixed
///    dictionary/Arrow (Q28 shape), integer, string, NULL, forced-collision,
///    empty-input, and `Partial` / `Single` output modes (including fanout > 64
///    realistic-scale folding).
/// 5. Duplicates at capacity succeed without growth; genuinely oversized
///    records and route-bit exhaustion fail with `ResourcesExhausted` before
///    mutation.
/// 6. Live concurrent owners stay within admitted `MergePhaseGrant` bytes;
///    cancellation and error settle all reservations to zero.
/// 7. Ingest 100M rows, account for simultaneous heavy tables, reuse scratch,
///    refuse partial copies before allocation and drain bounded dictionary Top-K leaves.
///
/// # Panics
///
/// Panics when any result or measured work exceeds its contract.
#[tokio::test]
async fn runtime_partition_distinct_owner_fold_100m_rows() {
    use std::collections::HashSet;

    use crate::oracle::fused::distinct::{
        BoundedPairInsert, DedupContext, DistinctDedupScratch, DistinctOwnerFilter, DistinctPair,
        OwnerFoldConfig, fold_owner_region_subsplit, reset_distinct_fold_telemetry,
        snapshot_distinct_fold_telemetry,
    };
    use crate::oracle::fused::merge::{ArenaStr, Int64GroupKey};
    use crate::oracle::fused::test_support::PeakTrackingPool;
    use crate::oracle::hash_partition::{SubSplitFilter, T1_DEFAULT_BYTES, TABLE_HASH_ROTATE_LEFT};
    use crate::oracle::memory::{MergePhaseGrant, TrackedReservation};

    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    crate::oracle::vortex_engine::merge::assert_merge_grant_settlement();
    {
        use super::{
            DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictRegistry,
            IngestReservationPool,
        };
        use datafusion::execution::memory_pool::UnboundedMemoryPool;
        let top = super::DistinctTopKSpec {
            limit: 1_000_000,
            offset: 0,
            order_by: super::DistinctTopKOrderBy::DistinctCount(0),
            descending: true,
            nulls_first: false,
            key_tie_break: None,
        };
        let pools: [Arc<dyn MemoryPool>; 2] = [
            Arc::new(UnboundedMemoryPool::default()),
            Arc::new(GreedyMemoryPool::new(256 << 10)),
        ];
        for pool in pools {
            let arena = Arc::new(ByteArena::new());
            let plan = PartitionPlan::with_bits(3);
            let pairs = [1_i64, 2, 2]
                .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(7)), v, &arena, &hasher));
            let typed = super::run_grouped_merge(
                vec![vec![]],
                vec![vec![Some(DistinctPartitionChunks::I64(vec![
                    pairs.to_vec(),
                ]))]],
                super::TrackedReservation::new("test indices", &pool),
                super::GroupedMergeSpec {
                    rider_kinds: Arc::new(vec![]),
                    num_distincts: 1,
                    mode: AggregateOutputMode::Single,
                    effective_top_k: Some(top),
                    partition_plan: plan,
                    payload: super::PayloadStats::default(),
                },
                super::GroupedMergeResources {
                    arena: Arc::clone(&arena),
                    memory_pool: Arc::clone(&pool),
                    ingest_pool: Arc::new(IngestReservationPool::default()),
                    cpu_budget: 1,
                    cancel: None,
                    diagnostics: None,
                },
            )
            .expect("small typed Top-K");
            assert_eq!(typed.0.len(), 1);
            assert_eq!(typed.0[0].distinct_counts, [2]);
            drop(typed);
            assert_eq!(pool.reserved(), 0);
            let codes = [1_i64, 2, 2].map(|v| {
                DictDistinctPair::new(DictCodeRef::NULL, v, super::mix_u64(v.cast_unsigned()))
            });
            let dict = super::run_dict_grouped_merge(
                vec![vec![]],
                vec![vec![Some(DictDistinctPartitionChunks::I64(vec![
                    codes.to_vec(),
                ]))]],
                super::TrackedReservation::new("test indices", &pool),
                super::GroupedMergeSpec {
                    rider_kinds: Arc::new(vec![]),
                    num_distincts: 1,
                    mode: AggregateOutputMode::Single,
                    effective_top_k: Some(top),
                    partition_plan: plan,
                    payload: super::PayloadStats::default(),
                },
                super::GroupedMergeResources {
                    arena,
                    memory_pool: Arc::clone(&pool),
                    ingest_pool: Arc::new(IngestReservationPool::default()),
                    cpu_budget: 1,
                    cancel: None,
                    diagnostics: None,
                },
                Arc::new(DictRegistry::for_worker(0)),
            )
            .expect("small dictionary Top-K");
            assert_eq!(dict.0.len(), 1);
            assert_eq!(dict.0[0].distinct_counts, [2]);
            drop(dict);
            assert_eq!(pool.reserved(), 0);
        }
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 10));
        let fallback = super::grouped_merge_grant(
            &pool,
            &[(1024, 0, ())],
            8,
            |n| n * 32,
            (|n| n * 64, 0),
            None,
        )
        .expect("ordinary fallback");
        assert_eq!(fallback.share.owner_count(), 1);
        assert_eq!(fallback.share.bytes(), 128 << 10);
        drop(fallback);
        assert_eq!(pool.reserved(), 0);
    }

    // =========================================================================
    // 1. Runtime PartitionPlan sizing (absent, small, 100M-row, overflow, width>=8)
    // =========================================================================
    let plan_absent = PartitionPlan::for_estimate(0, 32, 4, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_absent.num_partitions, 16);
    assert_eq!(plan_absent.opened_bits, 4);

    let plan_small = PartitionPlan::for_estimate(1_000, 32, 1, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_small.num_partitions, 8);
    assert_eq!(plan_small.opened_bits, 3);

    let plan_width8 = PartitionPlan::for_estimate(1_000, 32, 8, 64 * 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_width8.num_partitions, 64);

    // At width 7, fitting a merge table in 16 MiB requires 512 partitions.
    let narrow = PartitionPlan::for_estimate(100_000_000, 32, 7, 16 << 20, T1_DEFAULT_BYTES);
    assert_eq!(narrow.num_partitions, 512);

    // After the phase-1 table, 15.5 MiB fits 256 full blocks but not 512.
    let plan_100m = PartitionPlan::for_estimate(100_000_000, 32, 16, 16 << 20, T1_DEFAULT_BYTES);
    assert_eq!(plan_100m.num_partitions, 256);
    assert!(plan_100m.num_partitions.is_power_of_two());
    assert!(plan_100m.block_records(32) > 0);

    let plan_overflow =
        PartitionPlan::for_estimate(u64::MAX, u64::MAX, 16, 1024 * 1024, T1_DEFAULT_BYTES);
    assert_eq!(plan_overflow.planned_bits, 11);
    assert_eq!(plan_overflow.num_partitions, 64);
    assert_eq!(plan_overflow.opened_bits, 6);

    // =========================================================================
    // 2. Disjoint, complete hash routing compatible with table_hash H1/H2
    // =========================================================================
    let root_filter = SubSplitFilter::root(plan_100m.radix_shift());
    let mut part_counts = vec![0usize; plan_100m.num_partitions];
    let mut p0_hashes = Vec::new();
    for i in 0..10_000u64 {
        let h = i
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(17)
            .wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let p = plan_100m.partition_for_hash(h);
        assert!(p < plan_100m.num_partitions);
        part_counts[p] += 1;
        if p == 0 {
            p0_hashes.push(h);
        }
        let mut lvl1_hits = 0usize;
        for c1 in 0..8u64 {
            let f1 = root_filter.refine_child(c1);
            if f1.matches(h) {
                lvl1_hits += 1;
                let mut lvl2_hits = 0usize;
                for c2 in 0..8u64 {
                    let f2 = f1.refine_child(c2);
                    if f2.matches(h) {
                        lvl2_hits += 1;
                    }
                }
                assert_eq!(
                    lvl2_hits, 1,
                    "depth-2 8-way routing must be disjoint+complete"
                );
            }
        }
        assert_eq!(
            lvl1_hits, 1,
            "depth-1 8-way routing must be disjoint+complete"
        );
    }
    assert_eq!(part_counts.iter().sum::<usize>(), 10_000);
    // Verify table_hash H2 tag diversity for hashes sharing partition 0 + child 0.
    let f1_0 = root_filter.refine_child(0);
    let mut h2_tags: HashSet<u8> = HashSet::new();
    for i in 0..512u64 {
        // Construct hashes with identical low routing bits (partition 0, child 0)
        // and varying upper bits.
        let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) << (plan_100m.radix_shift() + 3);
        assert_eq!(plan_100m.partition_for_hash(h), 0);
        assert!(f1_0.matches(h));
        h2_tags.insert((h.rotate_left(TABLE_HASH_ROTATE_LEFT) >> 57) as u8);
    }
    assert!(
        h2_tags.len() >= 64,
        "table_hash H2 tags must stay decorrelated from routing bits (got {} unique tags)",
        h2_tags.len()
    );

    // =========================================================================
    // 3. Zero full pair re-scatter, zero owner-table growth after fitting init,
    //    zero repeated hash computation for carried hashes under tight pool
    // =========================================================================
    {
        reset_distinct_fold_telemetry();
        let arena = ByteArena::new();
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024));
        let fanout_plan = PartitionPlan::with_bits(7); // 128 partitions > 64
        let mut chunks: Vec<Vec<DistinctPair<Int64GroupKey, i64>>> = Vec::with_capacity(4);
        let mut expected: HashMap<i64, HashSet<i64>> = HashMap::new();
        for w in 0..4i64 {
            let mut chunk = Vec::with_capacity(16_384);
            for i in 0..16_384i64 {
                let g = (i + w) % 64;
                let v = (i * 17 + w * 3) % 4_096;
                chunk.push(DistinctPair::from_key_val(
                    Int64GroupKey(Some(g)),
                    v,
                    &arena,
                    &hasher,
                ));
                expected.entry(g).or_default().insert(v);
            }
            chunks.push(chunk);
        }
        let ctx = DedupContext {
            arena: &arena,
            hasher: &hasher,
            memory_pool: &tight_pool,
            ingest_res: None,
            max_dedup_threads: 4,
            cancel: None,
            partition_plan: fanout_plan,
            owner_share: test_owner_share(&tight_pool, 2),
            phase_grant: None,
            workers_probe: None,
        };
        let mut got: HashMap<i64, u64> = HashMap::new();
        DistinctPartitionChunks::I64(chunks)
            .dedup_counts(&ctx, |k, c| {
                *got.entry(k.0.expect("non-null")).or_default() += c;
                Ok(())
            })
            .expect("tight-pool multi-chunk owner fold must succeed");
        let snap = snapshot_distinct_fold_telemetry();

        assert_eq!(
            snap.owner_table_growth_events, 0,
            "pre-sized owner dedup table must never grow after fitting init"
        );
        assert_eq!(
            snap.first_scatter_input_records, 0,
            "fold re-entered ingest scatter"
        );
        assert_eq!(got.len(), expected.len());
        for (g, vals) in &expected {
            assert_eq!(got[g], u64::try_from(vals.len()).expect("fits"));
        }
        assert_eq!(tight_pool.reserved(), 0);
    }

    // =========================================================================
    // 4. Width-1 vs multi-owner exact parity across dictionary, mixed dict/Arrow
    //    (Q28 shape), integer, string, NULL, collision, empty-input, Partial/Single
    // =========================================================================
    {
        let fanout_plan = PartitionPlan::with_bits(7); // 128 partitions > 64

        // 4a. Mixed Dictionary + Arrow Utf8 (Q28 shape) with NULLs & empty strings
        //     across Single and Partial modes, width 1 vs width 4.
        let dict_schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Utf8, true),
            Field::new(
                "val",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ),
        ]));
        let plain_schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Utf8, true),
            Field::new("val", DataType::Utf8, true),
        ]));
        let dict_batch = RecordBatch::try_new(
            dict_schema,
            vec![
                Arc::new(StringArray::from(vec![
                    Some("g1"),
                    Some("g1"),
                    Some("g1"),
                    Some("g2"),
                    None,
                    None,
                ])),
                Arc::new(
                    vec![
                        Some("alpha"),
                        Some("alpha"),
                        Some(""),
                        None,
                        Some("alpha"),
                        Some("beta"),
                    ]
                    .into_iter()
                    .collect::<DictionaryArray<Int32Type>>(),
                ),
            ],
        )
        .expect("dict batch");
        let plain_batch = RecordBatch::try_new(
            plain_schema,
            vec![
                Arc::new(StringArray::from(vec![
                    Some("g1"),
                    Some("g1"),
                    Some("g2"),
                    Some("g2"),
                    None,
                ])),
                Arc::new(StringArray::from(vec![
                    Some("alpha"),
                    Some("gamma"),
                    Some("delta"),
                    Some(""),
                    Some("beta"),
                ])),
            ],
        )
        .expect("plain batch");

        for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
            let spec = FusedDistinctSpec {
                group_col: Some((0, DataType::Utf8)),
                distincts: vec![DistinctColSpec {
                    col_idx: 1,
                    data_type: DataType::Utf8,
                    val_kind: DistinctValKind::Bytes,
                }],
                riders: vec![],
                output_mode: mode,
            };
            let run_mixed = |width: usize| {
                let spec_c = spec.clone();
                let b0 = dict_batch.clone();
                let b1 = plain_batch.clone();
                async move {
                    let pool: Arc<dyn MemoryPool> =
                        Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                    let mut w0 = FusedDistinctAggregator::new_for_worker_with_plan(
                        spec_c.clone(),
                        Arc::clone(&pool),
                        None,
                        0,
                        fanout_plan,
                    );
                    let mut w1 = FusedDistinctAggregator::new_for_worker_with_plan(
                        spec_c.clone(),
                        Arc::clone(&pool),
                        None,
                        1,
                        fanout_plan,
                    );
                    w0.ingest_batch(&b0).expect("ingest dict");
                    w1.ingest_batch(&b1).expect("ingest plain");
                    let (out, res) = merge_workers_parallel(
                        spec_c,
                        vec![w0, w1],
                        mode,
                        Arc::clone(&pool),
                        width,
                        None,
                        None,
                    )
                    .await
                    .expect("merge mixed");
                    drop(res);
                    assert_eq!(pool.reserved(), 0);
                    out
                }
            };
            let out_w1 = run_mixed(1).await;
            let out_w4 = run_mixed(4).await;
            assert_eq!(out_w1.num_rows(), 3);
            assert_eq!(out_w4.num_rows(), 3);
            if mode == AggregateOutputMode::Single {
                let to_map = |b: &RecordBatch| {
                    let g = b
                        .column(0)
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .expect("grp");
                    let c = b
                        .column(1)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("cnt");
                    let mut m = HashMap::new();
                    for r in 0..b.num_rows() {
                        let key = (!g.is_null(r)).then(|| g.value(r).to_owned());
                        m.insert(key, c.value(r));
                    }
                    m
                };
                let m1 = to_map(&out_w1);
                let m4 = to_map(&out_w4);
                assert_eq!(m1, m4, "width-1 vs width-4 mixed dict/Arrow parity");
                assert_eq!(m1[&Some("g1".to_owned())], 3); // alpha, "", gamma
                assert_eq!(m1[&Some("g2".to_owned())], 2); // delta, ""
                assert_eq!(m1[&None], 2); // alpha, beta
            }
        }

        // 4b. Integer (Int64) + NULLs + large fanout (> 64) width-1 vs width-4 parity
        {
            let int_schema = Arc::new(Schema::new(vec![
                Field::new("grp", DataType::Int64, true),
                Field::new("val", DataType::Int64, true),
            ]));
            let n_rows = 32_768usize;
            let mut grps = Vec::with_capacity(n_rows);
            let mut vals = Vec::with_capacity(n_rows);
            let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            for i in 0..n_rows {
                let g = if i % 97 == 0 {
                    None
                } else {
                    Some(i64::try_from(i % 256).expect("fits"))
                };
                let v = if i % 101 == 0 {
                    None
                } else {
                    Some(i64::try_from((i * 31) % 512).expect("fits"))
                };
                grps.push(g);
                vals.push(v);
                if let Some(vv) = v {
                    expected.entry(g).or_default().insert(vv);
                } else {
                    expected.entry(g).or_default();
                }
            }
            let int_batch = RecordBatch::try_new(
                int_schema,
                vec![
                    Arc::new(Int64Array::from(grps)),
                    Arc::new(Int64Array::from(vals)),
                ],
            )
            .expect("int batch");
            let spec = FusedDistinctSpec {
                group_col: Some((0, DataType::Int64)),
                distincts: vec![DistinctColSpec {
                    col_idx: 1,
                    data_type: DataType::Int64,
                    val_kind: DistinctValKind::I64,
                }],
                riders: vec![],
                output_mode: AggregateOutputMode::Single,
            };
            let run_int = |width: usize| {
                let spec_c = spec.clone();
                let b = int_batch.clone();
                async move {
                    let pool: Arc<dyn MemoryPool> =
                        Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                    let mut workers = Vec::with_capacity(4);
                    let chunk = b.num_rows() / 4;
                    for w in 0..4usize {
                        let mut agg = FusedDistinctAggregator::new_for_worker_with_plan(
                            spec_c.clone(),
                            Arc::clone(&pool),
                            None,
                            u32::try_from(w).expect("fits"),
                            fanout_plan,
                        );
                        agg.ingest_batch(&b.slice(w * chunk, chunk))
                            .expect("ingest int");
                        workers.push(agg);
                    }
                    let (out, res) = merge_workers_parallel(
                        spec_c,
                        workers,
                        AggregateOutputMode::Single,
                        Arc::clone(&pool),
                        width,
                        None,
                        None,
                    )
                    .await
                    .expect("merge int");
                    drop(res);
                    assert_eq!(pool.reserved(), 0);
                    let g_col = out
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("grp");
                    let c_col = out
                        .column(1)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("cnt");
                    let mut map = HashMap::new();
                    for r in 0..out.num_rows() {
                        let k = (!g_col.is_null(r)).then(|| g_col.value(r));
                        map.insert(k, c_col.value(r));
                    }
                    map
                }
            };
            let w1 = run_int(1).await;
            let w4 = run_int(4).await;
            assert_eq!(w1, w4, "width-1 vs width-4 Int64+NULL parity");
            assert_eq!(w1.len(), expected.len());
            for (k, s) in &expected {
                assert_eq!(w1[k], i64::try_from(s.len()).expect("fits"));
            }
        }

        // 4c. Empty-input execution through canonical merge (grouped & global, width 1 & 4)
        for &is_grouped in &[false, true] {
            let spec = FusedDistinctSpec {
                group_col: is_grouped.then_some((0, DataType::Int64)),
                distincts: vec![DistinctColSpec {
                    col_idx: usize::from(is_grouped),
                    data_type: DataType::Int64,
                    val_kind: DistinctValKind::I64,
                }],
                riders: vec![],
                output_mode: AggregateOutputMode::Single,
            };
            for &width in &[1usize, 4usize] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
                let (out, res) = merge_workers_parallel(
                    spec.clone(),
                    Vec::new(),
                    AggregateOutputMode::Single,
                    Arc::clone(&pool),
                    width,
                    None,
                    None,
                )
                .await
                .expect("empty merge");
                assert_eq!(out.num_rows(), 0);
                drop(res);
                assert_eq!(pool.reserved(), 0);
            }
        }
    }

    // =========================================================================
    // 5. Duplicates at capacity succeed without growth; genuinely oversized
    //    records & route-bit exhaustion fail with ResourcesExhausted before mutation
    // =========================================================================
    {
        reset_distinct_fold_telemetry();
        let arena = ByteArena::new();
        let cap = 64usize;
        let mut dedup = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(cap);
        let init_alloc = dedup.allocated_bytes();
        let mut tracked = TrackedReservation::new(
            "contract_100m::dup_at_cap",
            &(Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024)) as Arc<dyn MemoryPool>),
        );
        tracked.sync_exact(init_alloc).expect("reserve init");

        // Fill to exact capacity `cap`.
        for i in 0..cap {
            let p = DistinctPair::from_key_val(
                Int64GroupKey(Some(0)),
                i64::try_from(i).expect("fits"),
                &arena,
                &hasher,
            );
            let outcome = dedup
                .try_insert_pair_bounded(p, cap, &arena, &mut tracked, 0)
                .expect("insert within cap");
            assert_eq!(outcome, BoundedPairInsert::Inserted);
        }
        // Duplicates at capacity MUST succeed without growth.
        for i in 0..cap {
            let p = DistinctPair::from_key_val(
                Int64GroupKey(Some(0)),
                i64::try_from(i).expect("fits"),
                &arena,
                &hasher,
            );
            let outcome = dedup
                .try_insert_pair_bounded(p, cap, &arena, &mut tracked, 0)
                .expect("duplicate at capacity must succeed");
            assert_eq!(outcome, BoundedPairInsert::Duplicate);
        }
        // New distinct pair past capacity MUST report Overflow without growth.
        let overflow_pair = DistinctPair::from_key_val(
            Int64GroupKey(Some(0)),
            i64::try_from(cap + 1).expect("fits"),
            &arena,
            &hasher,
        );
        let overflow = dedup
            .try_insert_pair_bounded(overflow_pair, cap, &arena, &mut tracked, 0)
            .expect("overflow probe");
        assert_eq!(overflow, BoundedPairInsert::Overflow);
        assert_eq!(dedup.seen.len(), cap);
        assert_eq!(dedup.allocated_bytes(), init_alloc);
        assert_eq!(
            snapshot_distinct_fold_telemetry().owner_table_growth_events,
            0
        );
        drop(dedup);
        drop(tracked);

        // 5b. Genuinely oversized Partial record fails BEFORE mutating output.
        let mut big_arena = ByteArena::new();
        let oversized_bytes = vec![b'X'; 128 * 1024];
        let big_ref = big_arena
            .push_bytes(&oversized_bytes, &hasher)
            .expect("intern big");
        let big_pair =
            DistinctPair::from_key_val(Int64GroupKey(Some(1)), big_ref, &big_arena, &hasher);
        let big_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut big_tracked = TrackedReservation::new("contract_100m::oversized", &big_pool);
        let mut big_dedup = DistinctDedupScratch::<Int64GroupKey, ArenaStr>::with_capacity(64);
        big_tracked
            .sync_exact(big_dedup.allocated_bytes())
            .expect("reserve big_dedup");
        let mut big_acc = 0usize;
        let mut mutated = 0usize;
        let big_cfg = OwnerFoldConfig {
            arena: &big_arena,
            hasher: &hasher,
            cancel: None,
            max_pair_slots: 64,
            filter_by_group_hash: false,
            partial_region_bytes: Some(64 * 1024),
        };
        let err = fold_owner_region_subsplit(
            &[vec![big_pair]],
            DistinctOwnerFilter::root(plan_100m.radix_shift()),
            &big_cfg,
            &mut big_dedup,
            &mut big_tracked,
            &mut big_acc,
            &mut |_, _, _| {
                mutated += 1;
                Ok(0)
            },
        )
        .expect_err("oversized Partial byte value must return ResourcesExhausted");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(mutated, 0, "oversized record must fail before mutation");
        drop(big_dedup);
        drop(big_tracked);
        assert_eq!(big_pool.reserved(), 0);

        // 5c. Route-bit exhaustion on forced identical 64-bit hashes fails BEFORE mutation.
        let colliding_hash: u64 = 0x5555_AAAA_5555_AAAA;
        let col_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..128i64)
            .map(|v| DistinctPair::new(Int64GroupKey(Some(1)), v, colliding_hash))
            .collect();
        let col_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut col_tracked = TrackedReservation::new("contract_100m::collide", &col_pool);
        let mut col_dedup = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(32);
        col_tracked
            .sync_exact(col_dedup.allocated_bytes())
            .expect("reserve col_dedup");
        let mut col_acc = 0usize;
        let mut col_mutated = 0usize;
        let col_cfg = OwnerFoldConfig {
            arena: &arena,
            hasher: &hasher,
            cancel: None,
            max_pair_slots: 32,
            filter_by_group_hash: false,
            partial_region_bytes: None,
        };
        let col_err = fold_owner_region_subsplit(
            &[col_pairs],
            DistinctOwnerFilter::root(plan_100m.radix_shift()),
            &col_cfg,
            &mut col_dedup,
            &mut col_tracked,
            &mut col_acc,
            &mut |_, _, _| {
                col_mutated += 1;
                Ok(0)
            },
        )
        .expect_err("route-bit exhaustion must return ResourcesExhausted");
        assert!(matches!(col_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(
            col_mutated, 0,
            "route-bit exhaustion must fail before mutation"
        );
        drop(col_dedup);
        drop(col_tracked);
        assert_eq!(col_pool.reserved(), 0);
    }

    // =========================================================================
    // 6. Live concurrent owners stay within admitted MergePhaseGrant bytes;
    //    cancellation and error settle all reservations to zero
    // =========================================================================
    {
        let grant_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
        let grant = MergePhaseGrant::acquire(
            &grant_pool,
            "contract_100m::concurrent_grant",
            4,
            0,
            Some(256 * 1024),
        )
        .expect("acquire 4-owner grant");
        let admitted = grant.admitted_bytes();
        let share_bytes = grant.owner_share().bytes();
        assert_eq!(admitted, share_bytes * 4);

        let barrier = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let charge = grant.try_charge_within_grant(share_bytes);
                    barrier.wait();
                    barrier.wait();
                    charge.expect("charge owner share within grant");
                    grant.release_within_grant(share_bytes);
                });
            }

            barrier.wait();
            let charged = grant.charged_bytes();
            let extra = grant.try_charge_within_grant(1);
            // Resume every owner before asserting so a failure cannot strand a thread.
            barrier.wait();
            assert_eq!(charged, grant.admitted_bytes());
            assert!(matches!(extra, Err(DataFusionError::ResourcesExhausted(_))));
        });
        assert_eq!(grant.charged_bytes(), 0);
        drop(grant);
        assert_eq!(grant_pool.reserved(), 0);

        // Cancellation settles all reservations to 0.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Int64)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("grp", DataType::Int64, false),
                Field::new("val", DataType::Int64, false),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(Int64Array::from(vec![10, 20, 30, 40])),
            ],
        )
        .expect("cancel batch");
        let mut w = FusedDistinctAggregator::new_for_worker_with_plan(
            spec.clone(),
            Arc::clone(&cancel_pool),
            None,
            0,
            plan_100m,
        );
        w.ingest_batch(&batch).expect("ingest cancel batch");
        let cancel_err = merge_workers_parallel(
            spec.clone(),
            vec![w],
            AggregateOutputMode::Single,
            Arc::clone(&cancel_pool),
            2,
            Some(&cancel),
            None,
        )
        .await
        .err()
        .expect("cancelled merge must fail");
        assert!(matches!(cancel_err, DataFusionError::Execution(_)));
        assert_eq!(cancel_pool.reserved(), 0);

        // Tight-pool error settles all reservations to 0.
        let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
        let mut w_ok = FusedDistinctAggregator::new_for_worker_with_plan(
            spec.clone(),
            Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024)),
            None,
            0,
            plan_100m,
        );
        w_ok.ingest_batch(&batch).expect("ingest oom batch");
        let oom_err = merge_workers_parallel(
            spec,
            vec![w_ok],
            AggregateOutputMode::Single,
            Arc::clone(&oom_pool),
            2,
            None,
            None,
        )
        .await
        .err()
        .expect("512-byte merge pool must refuse with ResourcesExhausted");
        assert!(matches!(oom_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(oom_pool.reserved(), 0);
    }

    // =========================================================================
    // 7. Production merge entry-point proofs:
    //    - Concrete record widths on FusedDistinctSpec
    //    - Width-one grouped execution on 100M rows with a hot group
    //    - 2,048-partition DictOwnerRuns max fanout with exact 1x source visits
    //    - Live MergePhaseGrant shared by concurrent TrackedReservation::within_grant
    //      and real production merge_workers_parallel
    //    - Active mid-fold cancellation settling all reservations to 0
    //    - vortex_engine heap SWWC scratch OOM refusal before allocation
    // =========================================================================
    {
        // 7a. Concrete planned_record_width_bytes matches physical layouts.
        let plain = FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
        for (full, fallback, expected) in [(true, false, 2), (false, true, 2), (true, true, 3)] {
            let mut worker = FusedDistinctAggregator::for_estimate(
                plain.clone(),
                Arc::clone(&pool),
                None,
                0,
                1_000_000,
                1,
                128 << 20,
            );
            if full {
                worker
                    .ingest_global_full_dict(0, &make_test_flat_dict(&["a", "b"]), 1_000_000)
                    .expect("full domain");
            }
            if fallback {
                let values: arrow::array::ArrayRef =
                    Arc::new(arrow::array::StringArray::from(vec!["b", "c"]));
                worker
                    .ingest_batch(&RecordBatch::try_from_iter([("v", values)]).expect("plain"))
                    .expect("fallback");
            }
            assert_eq!(
                worker.physical_plan().num_partitions(),
                if full { 32 } else { 64 }
            );
            let result = worker.finish_final().expect("physical merge");
            assert_eq!(result.num_rows(), 1);
            assert_eq!(
                result
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count")
                    .value(0),
                expected
            );
        }
        assert_eq!(pool.reserved(), 0);
        let dict_grouped_spec = FusedDistinctSpec {
            group_col: Some((
                0,
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            )),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        assert_eq!(
            dict_grouped_spec.planned_record_width_bytes(),
            24,
            "dict-grouped fixed distinct pairs are 24 bytes"
        );
        let typed_grouped_spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Int64)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        assert_eq!(
            typed_grouped_spec.planned_record_width_bytes(),
            u64::try_from(size_of::<DistinctPair<Int64GroupKey, i64>>()).expect("fits")
        );

        for (ty, width) in [
            (
                DataType::Utf8,
                dict_grouped_spec.planned_record_width_bytes(),
            ),
            (
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Int64)),
                typed_grouped_spec.planned_record_width_bytes(),
            ),
        ] {
            let spec = FusedDistinctSpec {
                group_col: Some((0, ty)),
                ..typed_grouped_spec.clone()
            };
            assert_eq!(spec.planned_record_width_bytes(), width);
        }

        // 7b. Ingest 100M rows and verify both distinct counts and every rider contribution.
        reset_distinct_fold_telemetry();
        let w1_pool_inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let w1_tracker = Arc::new(PeakTrackingPool::new(w1_pool_inner));
        let w1_pool: Arc<dyn MemoryPool> = w1_tracker.clone();
        let w1_plan = PartitionPlan::with_bits(3); // 8 partitions -> ~40K pairs/partition > 32,768
        let w1_spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Int64)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![RiderColSpec {
                col_idx: Some(1),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            }],
            output_mode: AggregateOutputMode::Single,
        };
        let n_rows = 320_000i64;
        let grp_vals: Vec<i64> = (0..n_rows).map(|i| i % 256).collect();
        let dist_vals: Vec<i64> = (0..n_rows).map(|i| (i * 131 + 7) % 100_000).collect();
        let mut expected_w1: HashMap<i64, (HashSet<i64>, i64)> = HashMap::new();
        for (&g, &v) in grp_vals.iter().zip(&dist_vals) {
            let e = expected_w1.entry(g).or_default();
            e.0.insert(v);
            e.1 += v;
        }
        let w1_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("grp", DataType::Int64, false),
                Field::new("val", DataType::Int64, false),
            ])),
            vec![
                Arc::new(Int64Array::from(grp_vals)),
                Arc::new(Int64Array::from(dist_vals)),
            ],
        )
        .expect("w1 batch");
        let mut w1_agg = FusedDistinctAggregator::new_for_worker_with_plan(
            w1_spec.clone(),
            Arc::clone(&w1_pool),
            None,
            0,
            w1_plan,
        );
        w1_agg.ingest_batch(&w1_batch).expect("ingest w1 batch");
        // Exercise 100M actual input rows without retaining a 100M-row fixture.
        let repeated = RecordBatch::try_new(
            w1_batch.schema(),
            vec![
                Arc::new(Int64Array::from(vec![0; 996_800])),
                Arc::new(Int64Array::from(vec![7; 996_800])),
            ],
        )
        .expect("skew batch");
        for _ in 0..100 {
            w1_agg
                .ingest_batch(&repeated)
                .expect("ingest repeated hot group");
        }
        expected_w1.get_mut(&0).expect("hot group").1 += 99_680_000 * 7;
        assert_eq!(w1_agg.consumed_rows(), 100_000_000);
        let source_pairs = w1_agg.total_scattered_pairs();
        assert!(source_pairs >= 320_000);
        super::reset_owner_region_distinct_metrics();
        let (w1_rb, w1_res) = merge_workers_parallel(
            w1_spec,
            vec![w1_agg],
            AggregateOutputMode::Single,
            Arc::clone(&w1_pool),
            1, // width-1!
            None,
            None,
        )
        .await
        .expect("width-1 grouped merge > 32,768 pairs must succeed");
        let (folds, splits, visits) = super::owner_region_distinct_metrics();
        assert!(folds > 0);
        assert_eq!(splits, 0);
        assert_eq!(
            visits, source_pairs,
            "visit every retained pair exactly once"
        );

        let mut got_w1: HashMap<i64, (i64, i64)> = HashMap::new();
        {
            let gs = w1_rb
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("grp");
            let dc = w1_rb
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("distinct");
            let sm = w1_rb
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            for i in 0..w1_rb.num_rows() {
                got_w1.insert(gs.value(i), (dc.value(i), sm.value(i)));
            }
        }
        assert_eq!(got_w1.len(), expected_w1.len());
        for (g, (set, sum)) in &expected_w1 {
            assert_eq!(
                got_w1[g],
                (i64::try_from(set.len()).expect("fits"), *sum),
                "group {g} mismatch on width-1 > 32K pair fold"
            );
        }
        drop(w1_res);
        assert_eq!(w1_pool.reserved(), 0);

        // 7c. 2,048-partition max fanout on DictOwnerRuns asserts exact 1x source
        //     visits (NOT 64x) and exact count_owner_run_entries_for_partition.
        {
            use crate::oracle::fused::distinct::{
                count_owner_run_entries_for_partition, owner_run_raw_visits,
                reset_owner_run_raw_visits, visit_owner_run_entries_for_partition,
            };
            use crate::oracle::fused::merge::owner_runs::DictOwnerRuns;
            use crate::storage::file_cache::{
                FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
            };

            let num_dict_entries = 4_096usize;
            let mut offsets = Vec::with_capacity(num_dict_entries + 1);
            let mut bytes = Vec::new();
            offsets.push(0u32);
            let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(num_dict_entries);
            for idx in 0..num_dict_entries {
                let s = format!("url_{idx:05}");
                bytes.extend_from_slice(s.as_bytes());
                offsets.push(u32::try_from(bytes.len()).expect("fits in u32"));
                let h = hasher.hash_bytes(s.as_bytes());
                pairs.push((h, u32::try_from(idx).expect("fits")));
            }
            let flat = FlatDict {
                offsets: offsets.into(),
                bytes,
                is_sorted: false,
                empty_code: None,
                is_binary: false,
            };
            let retained_flat = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                flat,
                reservation: None,
            }));
            let run = Arc::new(DictOwnerRuns::from_forced_hashes_for_test(
                &retained_flat,
                &pairs,
            ));
            let owner_runs = vec![(0u32, run)];
            let plan_2048 = PartitionPlan::with_bits(11);
            assert_eq!(plan_2048.num_partitions(), 2_048);

            reset_owner_run_raw_visits();
            let mut counted_total = 0usize;
            let mut visited_total = 0usize;
            for part_idx in 0..plan_2048.num_partitions() {
                let c = count_owner_run_entries_for_partition(part_idx, plan_2048, &owner_runs);
                counted_total += c;
                if c == 0 {
                    continue;
                }
                let _ = visit_owner_run_entries_for_partition(
                    part_idx,
                    plan_2048,
                    &owner_runs,
                    None,
                    |entry| {
                        assert_eq!(plan_2048.partition_for_hash(entry.val_hash), part_idx);
                        visited_total += 1;
                        Ok(std::ops::ControlFlow::Continue(()))
                    },
                )
                .expect("visit owner run partition");
            }
            assert_eq!(
                counted_total, num_dict_entries,
                "2,048-partition count must sum to exact 1x entries ({num_dict_entries}), not 64x"
            );
            assert_eq!(
                visited_total, num_dict_entries,
                "2,048-partition visitation must emit exact 1x entries"
            );
            assert_eq!(
                owner_run_raw_visits(),
                num_dict_entries,
                "2,048-partition DictOwnerRuns scan must visit each entry exactly 1x, not 64x"
            );
        }

        // Reusable scratch and group tables share one phase reservation.
        {
            use super::PartitionMergeContext;
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
            let grant = Arc::new(
                super::acquire_distinct_merge_grant(&pool, "heavy", 2, None).expect("grant"),
            );
            let mut arena = ByteArena::new();
            let value = arena
                .push_bytes(&vec![1; 128 << 10], &hasher)
                .expect("payload");
            let plan = PartitionPlan::with_bits(3);
            let ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 1,
                cancel: None,
                top_k: None,
                partition_plan: plan,
                owner_share: grant.owner_share(),
                phase_grant: Some(&grant),
            };
            let pairs = (0..8192_i64)
                .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(1)), v, &arena, &hasher))
                .collect();
            let columns = vec![(0, DistinctPartitionChunks::I64(vec![pairs]))];
            let mut scratch = super::GroupFoldScratch::new(&columns, ctx.owner_share);
            let a = super::super::merge::merge_partition(&mut scratch, vec![], columns, &ctx)
                .expect("typed owner");
            assert!(grant.charged_bytes() > 0);
            drop(scratch);
            assert_eq!(grant.charged_bytes(), 0);
            assert_eq!(a.groups[0].distinct_counts, [8192]);
            assert!(pool.reserved() > grant.admitted_bytes());
            drop(a);

            let top = super::DistinctTopKSpec {
                limit: 1,
                offset: 0,
                order_by: super::DistinctTopKOrderBy::DistinctCount(0),
                descending: true,
                nulls_first: false,
                key_tie_break: Some((false, false)),
            };
            let grouped: Vec<_> = (0..1024_i64)
                .map(|v| DistinctPair::from_key_val(Int64GroupKey(Some(v)), v, &arena, &hasher))
                .collect();
            super::SCRATCH_BUILDS.set(0);
            super::SOURCE_RUN.set(Some((grouped.as_ptr().addr(), 0)));
            let merged = super::super::merge::merge_partition_with_threshold(
                vec![],
                vec![(0, DistinctPartitionChunks::I64(vec![grouped]))],
                &PartitionMergeContext {
                    top_k: Some(top),
                    ..ctx
                },
                32,
            )
            .expect("recursive fold");
            assert!(super::SOURCE_RUN.take().expect("typed passes").1 > 1);
            assert!(merged.split_diag.max_split_depth >= 2);
            assert_eq!(merged.groups.len(), 1);
            assert_eq!(super::SCRATCH_BUILDS.get(), 1);
            drop(merged);
            assert_eq!(grant.charged_bytes(), 0);

            // Leave room for the scratch and table, but not for the owned string.
            let mut sibling = TrackedReservation::within_grant(Arc::clone(&grant));
            sibling
                .sync_exact(grant.admitted_bytes() - (64 << 10))
                .expect("sibling");
            let payload =
                DistinctPair::from_key_val(Int64GroupKey(Some(1)), value, &arena, &hasher);
            super::SCALAR_COPIES.set(0);
            let refused = super::super::merge::merge_partition_with_threshold(
                vec![],
                vec![(
                    0,
                    DistinctPartitionChunks::Bytes(vec![vec![payload, payload]]),
                )],
                &PartitionMergeContext {
                    mode: AggregateOutputMode::Partial,
                    ..ctx
                },
                1,
            );
            assert!(matches!(
                refused,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(super::SCALAR_COPIES.get(), 0);
            assert_eq!(grant.charged_bytes(), sibling.reserved_bytes());
            drop(sibling);
            let admitted = super::super::merge::merge_partition_with_threshold(
                vec![],
                vec![(
                    0,
                    DistinctPartitionChunks::Bytes(vec![vec![payload, payload]]),
                )],
                &PartitionMergeContext {
                    mode: AggregateOutputMode::Partial,
                    ..ctx
                },
                1,
            )
            .expect("admitted partial payload");
            assert_eq!(super::SCALAR_COPIES.get(), 1);
            assert_eq!(admitted.groups[0].distinct_values[0].len(), 1);
            drop(admitted);
            assert_eq!(grant.charged_bytes(), 0);
            drop(grant);
            assert_eq!(pool.reserved(), 0);
        }

        {
            use super::{
                DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictRegistry,
                IngestBudget, IngestReservationPool,
            };
            /// One occupied dictionary column in the merge schedule.
            type Column = (usize, DictDistinctPartitionChunks);
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
            let labels: Vec<_> = (0..8192).map(|v| format!("g{v}")).collect();
            let flat = make_test_flat_dict(&labels.iter().map(String::as_str).collect::<Vec<_>>());
            let mut dicts = DictRegistry::for_worker(0);
            let mut registry = TrackedReservation::new("dictionary", &pool);
            let id = dicts
                .register_flat(&flat, &mut IngestBudget::new(&mut registry, 0))
                .expect("dictionary");
            let mut pairs = Vec::new();
            for i in 0..8192 {
                let key = DictCodeRef::new(id, i);
                let hash = dicts.hash_ref(key, &hasher);
                for v in 0..=i64::from(i == 7001) {
                    pairs.push(DictDistinctPair::new(
                        key,
                        v,
                        super::combine_pair_hash(hash, super::mix_u64(v.cast_unsigned())),
                    ));
                }
            }
            let top = super::DistinctTopKSpec {
                limit: 1,
                offset: 0,
                order_by: super::DistinctTopKOrderBy::DistinctCount(0),
                descending: true,
                nulls_first: false,
                key_tie_break: Some((false, false)),
            };
            for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
                let grant = Arc::new(
                    super::acquire_distinct_merge_grant(
                        &pool,
                        "dictionary splits",
                        1,
                        Some(128 << 10),
                    )
                    .expect("grant"),
                );
                let arena = ByteArena::new();
                let ctx = super::DictMergeContext {
                    rider_kinds: &[],
                    num_distincts: 1,
                    mode,
                    arena: &arena,
                    dicts: &dicts,
                    hasher: &hasher,
                    memory_pool: &pool,
                    ingest_res: None,
                    cancel: None,
                    owner_share: grant.owner_share(),
                    phase_grant: Some(&grant),
                };
                let source = pairs.clone();
                super::SOURCE_RUN.set(Some((source.as_ptr().addr(), 0)));
                super::SCRATCH_BUILDS.set(0);
                let mut leaves = 0;
                let mut groups = 0;
                let mut distinct = 0;
                let mut seen = vec![false; labels.len()];
                super::merge_dict_partition(
                    vec![],
                    vec![(0, DictDistinctPartitionChunks::I64(vec![source]))],
                    &ctx,
                    PartitionPlan::with_bits(3),
                    &mut super::DictFoldScratch::from_sizes(
                        [0, pairs.len(), 0, 0],
                        ctx.owner_share.bytes() / 2,
                    ),
                    |batch| {
                        leaves += 1;
                        groups += batch.len();
                        for group in batch {
                            let code = group.key.code as usize;
                            assert!(!std::mem::replace(&mut seen[code], true));
                            let count = if mode.is_partial() {
                                group.distinct_values[0].len() as u64
                            } else {
                                group.distinct_counts[0]
                            };
                            assert_eq!(count, 1 + u64::from(code == 7001));
                            distinct += count;
                        }
                        Ok(())
                    },
                )
                .expect("recursive dictionary fold");
                assert!(leaves > 8, "must descend beyond the first eight children");
                assert!(super::SOURCE_RUN.take().expect("dictionary passes").1 > 1);
                assert_eq!((groups, distinct), (8192, 8193));
                assert_eq!(super::SCRATCH_BUILDS.get(), 1);
                assert_eq!(grant.charged_bytes(), 0);
            }
            let diag = Arc::new(super::GroupedMergeDiagnostics::default());
            // One sized partition and its populated column coexist with the grant.
            let schedule = size_of::<(usize, usize, (Vec<super::DictRiderChunk>, Vec<Column>))>()
                + size_of::<Column>();
            let available = ((1 << 20) - pool.reserved() - schedule) / 2;
            let result = super::run_dict_grouped_merge(
                vec![vec![]],
                vec![vec![Some(DictDistinctPartitionChunks::I64(vec![pairs]))]],
                super::TrackedReservation::new("test indices", &pool),
                super::GroupedMergeSpec {
                    rider_kinds: Arc::new(vec![]),
                    num_distincts: 1,
                    mode: AggregateOutputMode::Single,
                    effective_top_k: Some(top),
                    partition_plan: PartitionPlan::with_bits(3),
                    payload: super::PayloadStats::default(),
                },
                super::GroupedMergeResources {
                    arena: Arc::new(ByteArena::new()),
                    memory_pool: Arc::clone(&pool),
                    ingest_pool: Arc::new(IngestReservationPool::default()),
                    cpu_budget: 1,
                    cancel: None,
                    diagnostics: Some(Arc::clone(&diag)),
                },
                Arc::new(dicts),
            )
            .expect("bounded dictionary top one");
            assert_eq!(
                diag.dict_grant_bytes.load(Ordering::Relaxed),
                available & !(crate::oracle::memory::REGION_MIN - 1)
            );
            assert!(diag.dict_top_k_leaves.load(Ordering::Relaxed) > 1);
            assert_eq!(result.0.len(), 1);
            assert_eq!(result.0[0].key, DictCodeRef::new(id, 7001));
            assert_eq!(result.0[0].distinct_counts, [2]);
            drop((result, registry));
            assert_eq!(pool.reserved(), 0);
        }

        // 7e. Active mid-fold cancellation (triggered while folding is actively
        //     in progress, NOT pre-cancelled) settles all reservations to 0.
        {
            let mid_cancel = CancellationToken::new();
            // Tight 512 KiB pool forces multi-leaf 8-way subdivision so
            // `mid_cancel.cancel()` fires mid-fold after early leaves emit and
            // aborts subsequent leaves before completion.
            let mid_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
            let mid_arena = ByteArena::new();
            let mid_pairs: Vec<DistinctPair<Int64GroupKey, i64>> = (0..65_536i64)
                .map(|i| {
                    DistinctPair::from_key_val(Int64GroupKey(Some(i % 128)), i, &mid_arena, &hasher)
                })
                .collect();
            let grant = Arc::new(
                super::acquire_distinct_merge_grant(&mid_pool, "cancel", 1, None)
                    .expect("live grant"),
            );
            let mid_ctx = DedupContext {
                arena: &mid_arena,
                hasher: &hasher,
                memory_pool: &mid_pool,
                ingest_res: None,
                max_dedup_threads: 1,
                cancel: Some(&mid_cancel),
                partition_plan: PartitionPlan::with_bits(4),
                owner_share: grant.owner_share(),
                phase_grant: Some(&grant),
                workers_probe: None,
            };
            let mut emitted_before_cancel = 0usize;
            let mid_err = DistinctPartitionChunks::I64(vec![mid_pairs])
                .dedup_counts(&mid_ctx, |_k, _c| {
                    emitted_before_cancel += 1;
                    if emitted_before_cancel == 2 {
                        assert!(grant.charged_bytes() > 0);
                        mid_cancel.cancel();
                    }
                    Ok(())
                })
                .expect_err("active mid-fold cancellation must abort folding");
            assert!(matches!(mid_err, DataFusionError::Execution(_)));
            assert!(
                emitted_before_cancel >= 2,
                "cancellation must fire during active folding, not before start"
            );
            assert_eq!(grant.charged_bytes(), 0);
            drop(grant);
            assert_eq!(
                mid_pool.reserved(),
                0,
                "mid-fold cancellation must settle all reservations to 0"
            );
        }

        // 7f. vortex_engine heap SWWC scratch refuses admission BEFORE allocation
        //     and settles reservations to 0.
        {
            use crate::oracle::vortex_engine::agg_state::{AggKind, ScatterSpec};
            use crate::oracle::vortex_engine::ingest::WorkerKeyState;

            let directory = 128
                * (2 * size_of::<Vec<u8>>()
                    + size_of::<crate::oracle::vortex_engine::partitions::PartitionScatter<u64>>());
            let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(directory + 128));
            let wide_plan = PartitionPlan::with_bits(7); // 128 partitions > SWWC_MAX_BUCKETS (64)
            let aggs = [AggKind::CountStar];
            let scatter_spec = ScatterSpec::build(&aggs);
            let mut state = WorkerKeyState::<u64>::new_with_plan(
                &aggs,
                &scatter_spec,
                Some(&tiny_pool),
                wide_plan,
            )
            .expect("only directories fit")
            .with_l2_max_entries(0);
            let keys: Vec<u64> = (0..1_024u64).collect();
            let hashes = state.scatter_fixed_count_only_runs(&keys);
            assert_eq!(
                hashes, 0,
                "heap SWWC admission refusal must return immediately before hashing/allocating"
            );
            assert!(
                state.has_oom_err(),
                "heap SWWC admission refusal must record deferred ResourcesExhausted"
            );
            drop(state);
            assert_eq!(
                tiny_pool.reserved(),
                0,
                "heap SWWC OOM refusal must settle all reservations to 0"
            );
        }
    }
}

/// Every successive allocation uses the same aligned payload, even on a long chain.
#[test]
fn successive_scatter_blocks_follow_pool_budget() {
    let plan = PartitionPlan::with_bits(3);
    let mut stream = super::GlobalDictStream::new(plan);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut reservation = super::TrackedReservation::new("scatter", &pool);
    let mut budget = super::IngestBudget::new(&mut reservation, 0);
    stream.prepare_stage(&mut budget).expect("directories");
    let block = vec![super::GlobalDictEntry::ZERO; 32_704 / 16];
    for _ in 0..8 {
        stream
            .try_push_burst(0, &block, &mut budget)
            .expect("block");
        assert_eq!(stream.active_parts[0].capacity(), block.len());
    }
    assert_eq!(stream.completed_parts[0].len(), 7);
}

/// Two overflow levels must revisit the same cached entries on every child pass.
#[test]
fn global_dictionary_overflow_revisits_original_run() {
    use crate::oracle::fused::merge::owner_runs::DictOwnerRuns;
    let labels: Vec<_> = (0..64).map(|i| format!("value-{i}")).collect();
    let flat = make_test_flat_dict(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut reservation = super::TrackedReservation::new("dictionary", &pool);
    let mut dicts = super::DictRegistry::for_worker(0);
    let id = dicts
        .register_flat(&flat, &mut super::IngestBudget::new(&mut reservation, 0))
        .expect("register");
    let plan = PartitionPlan::with_bits(11);
    let hashes: Vec<_> = (0..64u32)
        .map(|code| (u64::from(code) << plan.radix_shift(), code))
        .collect();
    let run = Arc::new(DictOwnerRuns::from_forced_hashes_for_test(&flat, &hashes));
    let share = test_owner_share(&pool, 1);
    let bytes = super::GlobalDictDedupScratch::estimate_capacity_bytes(4);
    let ctx = super::DedupContext {
        arena: &ByteArena::new(),
        hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: plan,
        owner_share: share.remaining(share.bytes() - bytes),
        phase_grant: None,
        workers_probe: None,
    };
    super::SOURCE_RUN.set(Some((run.partition(0).as_ptr().addr(), 0)));
    let count = super::dedup_global_dict_with_owner_runs(
        0,
        &[(id, run)],
        vec![],
        &dicts,
        &ctx,
        &mut super::PairScratch::new(usize::MAX, ctx.owner_share.bytes()),
        None,
    )
    .expect("recursive fold");
    assert_eq!(count, 64);
    assert_eq!(
        super::SOURCE_RUN.take().expect("source visits").1,
        1 + 8 + 64
    );
}

/// A skewed dictionary chain spans multiple slabs but needs one pair table.
#[test]
fn dictionary_worker_reuses_scratch_across_slabs() {
    use super::{
        DictCodeRef, DictDistinctPair, DictDistinctPartitionChunks, DictDistinctWorkerStream,
        DictRegistry, GroupedMergeDiagnostics, IngestReservationPool,
    };
    let plan = PartitionPlan::with_bits(3);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut reservation = super::TrackedReservation::new("dictionary scatter", &pool);
    let mut budget = super::IngestBudget::new(&mut reservation, 0);
    let mut stream = DictDistinctWorkerStream::<i64>::new(plan);
    stream.prepare_stage(&mut budget).expect("directories");
    let records = 32_704 / size_of::<DictDistinctPair<i64>>();
    for i in 0..(records * 12) {
        let v = i64::try_from(i % 4096).expect("small value");
        let pair = DictDistinctPair::new(DictCodeRef::NULL, v, super::mix_u64(v.cast_unsigned()));
        stream
            .try_push_burst(0, &[pair], &mut budget)
            .expect("scatter");
        let slab = &stream.active_parts[0];
        assert_eq!(slab.block_end, slab.pairs.len().div_ceil(records) * records);
    }
    let mut runs = stream.finish();
    assert!(runs[0].len() < 12);
    let diag = Arc::new(GroupedMergeDiagnostics::default());
    let result = super::run_dict_grouped_merge(
        vec![vec![]],
        vec![vec![Some(DictDistinctPartitionChunks::I64(
            std::mem::take(&mut runs[0]),
        ))]],
        super::TrackedReservation::new("test indices", &pool),
        super::GroupedMergeSpec {
            rider_kinds: Arc::new(vec![]),
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            effective_top_k: None,
            partition_plan: plan,
            payload: super::PayloadStats::default(),
        },
        super::GroupedMergeResources {
            arena: Arc::new(ByteArena::new()),
            memory_pool: Arc::clone(&pool),
            ingest_pool: Arc::new(IngestReservationPool::default()),
            cpu_budget: 4,
            cancel: None,
            diagnostics: Some(Arc::clone(&diag)),
        },
        Arc::new(DictRegistry::for_worker(0)),
    )
    .expect("merge");
    assert_eq!(diag.partitions.load(Ordering::Relaxed), 1);
    assert_eq!(diag.owners.load(Ordering::Relaxed), 1);
    assert_eq!(diag.scratch_builds.load(Ordering::Relaxed), 1);
    assert_eq!(result.0.len(), 1);
    assert_eq!(result.0[0].distinct_counts, [4096]);
    drop((result, reservation));
    assert_eq!(pool.reserved(), 0);
}

/// Mixed string workers must merge at the arena width with one initial scatter.
#[tokio::test]
async fn runtime_partition_distinct_owner_fold_string_layouts() {
    let spec = FusedDistinctSpec {
        group_col: Some((0, DataType::Utf8)),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let limit = 16 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let dict = make_test_flat_dict(&["alpha", "beta"]);
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("g", DataType::Utf8, true),
            Field::new("v", DataType::Int64, true),
        ])),
        vec![
            Arc::new(StringArray::from(vec!["alpha", "alpha", "beta"])),
            Arc::new(Int64Array::from(vec![2, 3, 4])),
        ],
    )
    .expect("string tile");
    let worker = |id| {
        FusedDistinctAggregator::for_estimate(
            spec.clone(),
            Arc::clone(&pool),
            None,
            id,
            1_000_000,
            1,
            0,
        )
    };
    for (encoded_count, ordinary, widen, width) in [
        (1_u32, false, false, 1),
        (1, false, false, 2),
        (0, true, false, 2),
        (1, true, false, 2),
        (1, true, true, 2),
        (5, true, true, 2),
    ] {
        let before = super::BLOCK_WRITES.load(std::sync::atomic::Ordering::Relaxed);
        let mut workers = Vec::new();
        for id in 0..encoded_count {
            let mut encoded = worker(id);
            encoded
                .ingest_tile(
                    3,
                    &[
                        Some(TileColumn::DictFlatU32 {
                            dict: &dict,
                            codes: PrimitiveTile {
                                values: &[0, 0, 1],
                                validity: TileValidity::AllValid,
                            },
                        }),
                        Some(TileColumn::I64(PrimitiveTile {
                            values: &[1, 2, 4],
                            validity: TileValidity::AllValid,
                        })),
                    ],
                )
                .expect("dictionary");
            assert_eq!(encoded.physical_plan().num_partitions(), 64);
            assert_eq!(encoded.arena_len_bytes(), 0);
            assert_eq!(encoded.total_scattered_pairs(), 3);
            if widen {
                encoded
                    .ensure_arena_grouped()
                    .expect("widen retained pairs");
                let live = encoded.allocated_bytes();
                let streams = std::mem::take(&mut encoded.compact);
                let backing = streams.capacity() * size_of::<super::TypedDictDistinctStream>()
                    + streams
                        .iter()
                        .map(super::TypedDictDistinctStream::allocated_bytes)
                        .sum::<usize>();
                assert_eq!(live, encoded.allocated_bytes() + backing);
                assert_eq!(encoded.ingest_reservation.reserved(), live);
                encoded.compact = streams;
                assert_eq!(encoded.physical_plan().num_partitions(), 64);
                assert_eq!(encoded.arena_len_bytes(), 0);
                assert_eq!(
                    encoded.total_scattered_pairs(),
                    0,
                    "no second staged scatter"
                );
            }
            workers.push(encoded);
        }
        if ordinary {
            let mut decoded = worker(encoded_count);
            decoded.ingest_batch(&batch).expect("ordinary");
            assert_eq!(decoded.physical_plan().num_partitions(), 128);
            assert_eq!(decoded.total_scattered_pairs(), 3);
            workers.push(decoded);
        }
        if widen {
            let slots = encoded_count as usize;
            let bytes = slots * size_of::<Vec<super::TypedDictDistinctStream>>();
            for limit in [bytes - 1, bytes] {
                let budget: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut charge = super::TrackedReservation::new("compact directory", &budget);
                let result = FusedDistinctAggregator::compact_directory(&workers, &mut charge);
                if limit == bytes {
                    let directory = result.expect("exact directory");
                    assert_eq!(directory.capacity(), slots);
                    assert_eq!(budget.reserved(), bytes);
                } else {
                    assert!(matches!(
                        result,
                        Err(DataFusionError::ResourcesExhausted(_))
                    ));
                }
                drop(charge);
                assert_eq!(budget.reserved(), 0);
            }
        }
        let (output, charge) = if ordinary {
            merge_workers_parallel(
                spec.clone(),
                workers,
                AggregateOutputMode::Single,
                Arc::clone(&pool),
                width,
                None,
                None,
            )
            .await
            .expect("group merge")
        } else {
            let mode = AggregateOutputMode::Single;
            let retained = super::merge_workers_to_retained(
                spec.clone(),
                workers,
                mode,
                Arc::clone(&pool),
                width,
                None,
                None,
                None,
            )
            .expect("dictionary groups");
            let super::RetainedMergeGroups::Dict(groups) = &retained.groups else {
                panic!("expected dictionary output")
            };
            let super::RetainedMergeOutput {
                _group_reservations: reservations,
                _arena_reservation: ingest_slots,
                ..
            } = &retained;
            let slots = reservations.capacity();
            assert!(slots > 0);
            let live = retained.arena.allocated_bytes()
                + retained.dicts.allocated_bytes()
                + super::dict_merged_groups_bytes(groups)
                + (slots + ingest_slots.capacity()) * size_of::<super::TrackedReservation>();
            assert_eq!(pool.reserved(), live);
            let bytes =
                super::estimate_dict_merged_batch_bytes(&spec, mode, &retained.dicts, groups, None)
                    .expect("output estimate");
            let mut pressure = super::TrackedReservation::new("emission pressure", &pool);
            pressure
                .sync_exact(limit - live - bytes + 1)
                .expect("one byte short");
            let emit =
                || super::emit_dict_merged_batch(&spec, mode, &retained.dicts, groups, &pool, None);
            assert!(matches!(
                emit(),
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            drop(pressure);
            assert_eq!(pool.reserved(), live);
            let (batch, output_charge) = emit().expect("emit");
            assert_eq!(pool.reserved(), live + batch.get_array_memory_size());
            drop(retained);
            (batch, output_charge)
        };
        assert_eq!(
            super::BLOCK_WRITES.load(std::sync::atomic::Ordering::Relaxed) - before,
            3 * (encoded_count as usize + usize::from(ordinary)),
            "only the original ingest writes may reach partition blocks"
        );
        assert_eq!(output.num_rows(), 2);
        let keys = output
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let counts = output
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");
        let groups: HashMap<_, _> = (0..2).map(|i| (keys.value(i), counts.value(i))).collect();
        assert_eq!(
            groups["alpha"],
            if encoded_count > 0 && ordinary { 3 } else { 2 }
        );
        assert_eq!(groups["beta"], 1);
        drop((output, charge));
        assert_eq!(pool.reserved(), 0);
    }
}
