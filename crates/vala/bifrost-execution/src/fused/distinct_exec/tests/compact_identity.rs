//! Proven non-null identity pair layouts: scan-statistics nullability proof,
//! compact pair widths, SQL parity against the unfused plan for identity and
//! nullable fallback shapes, prepared dictionary fingerprint reuse, and
//! real-planner parity for Q09 rider runs and Q11/Q13/Q08 merge recovery.

use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::prelude::SessionContext;
use object_store::ObjectStore;
use object_store::memory::InMemory;

use super::super::FullDictValues;
use super::super::metrics::DistinctMetricsSnapshot;
use super::super::plan::{DistinctEngineLayout, KeyNullability};
use super::super::spec::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
use super::{
    assert_sql_parity, find_fused_distinct, make_vortex_listing_ctx, write_vortex_batch_to_store,
};
use crate::fused::planner::fuse_vortex_plans;
use crate::fused::spec::AggregateOutputMode;

/// Returns a `pool_bytes` greedy query pool.
fn pool(pool_bytes: usize) -> Arc<dyn MemoryPool> {
    Arc::new(GreedyMemoryPool::new(pool_bytes))
}

/// Builds the `(region, uid, val)` `Int64` schema with `nullable` fields.
fn int_schema(nullable: bool) -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int64, nullable),
        Field::new("uid", DataType::Int64, nullable),
        Field::new("val", DataType::Int64, nullable),
    ]))
}

/// Builds `(region, uid, val)` columns from optional row triples.
fn int_cols(rows: &[(Option<i64>, Option<i64>, i64)]) -> Vec<ArrayRef> {
    vec![
        Arc::new(Int64Array::from_iter(rows.iter().map(|r| r.0))),
        Arc::new(Int64Array::from_iter(rows.iter().map(|r| r.1))),
        Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.2))),
    ]
}

/// Writes one Vortex part per entry of `files` and returns a `width`-partition
/// listing context named `t` over them.
///
/// # Panics
///
/// Panics if a part batch cannot be built or written.
async fn listing_ctx(
    schema: &SchemaRef,
    files: Vec<Vec<ArrayRef>>,
    width: usize,
    pool: Arc<dyn MemoryPool>,
) -> SessionContext {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    for (idx, cols) in files.into_iter().enumerate() {
        let batch = RecordBatch::try_new(Arc::clone(schema), cols).expect("batch");
        write_vortex_batch_to_store(&store, &session, &format!("ci/p-{idx}.vortex"), &batch).await;
    }
    let (url, table) = ("memory://ci/", "memory://ci/ci/");
    make_vortex_listing_ctx(store, &session, Arc::clone(schema), url, table, width, pool)
}

/// Plans and executes `sql`, returning the fused node's scan-proven key
/// nullability and the widest pair record its ingest workers executed with.
///
/// # Panics
///
/// Panics if planning or execution fails or the plan has no fused distinct
/// node.
async fn fused_identity(ctx: &SessionContext, sql: &str) -> (KeyNullability, usize) {
    let df = ctx.sql(sql).await.expect("sql");
    let fused = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    datafusion::physical_plan::collect(Arc::clone(&fused), ctx.task_ctx())
        .await
        .expect("fused run");
    let exec = find_fused_distinct(&fused).expect("fused node");
    let nullability = super::super::key_nullability_for_spec(exec.spec());
    let words = exec.distinct_metrics().pair_record_words;
    (nullability, usize::try_from(words).expect("pair words"))
}

/// Returns column `idx` of every batch as `i64` values.
///
/// # Panics
///
/// Panics if column `idx` of any batch is not `Int64`.
fn i64_col(batches: &[RecordBatch], idx: usize) -> Vec<i64> {
    batches
        .iter()
        .flat_map(|b| {
            let col = b
                .column(idx)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            col.values().to_vec()
        })
        .collect()
}

/// Grouped `Single` layouts over proven non-null keys drop the null-flags
/// word (and the validity word when only representatives ride): Q08 shrinks
/// from 4 to 3 words, Q13 from 7 to 5, and composite Q11 from 8 to 6, and a
/// global text Q05 takes the 3-word entry identity instead of 4 words, while
/// `Partial` layouts keep the nullable shape.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn identity_layouts_shrink_q08_q13_q11_pair_records() {
    let spec = |group_cols: Vec<(usize, DataType)>, output_mode| FusedDistinctSpec {
        group_cols,
        distincts: vec![DistinctColSpec {
            col_idx: 9,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode,
    };
    let words = |s: &FusedDistinctSpec, n| {
        let layout = DistinctEngineLayout::try_new_with_nullability(s, None, (false, false), n)
            .expect("layout");
        (layout.identity_pairs(), layout.fold.record.words())
    };
    let q08 = vec![(0, DataType::Int64)];
    let q13 = vec![(0, DataType::Utf8)];
    let q11 = vec![(0, DataType::Int32), (1, DataType::Utf8)];
    for (groups, nullable, identity) in [(q08, 4, 3), (q13, 7, 5), (q11, 8, 6)] {
        let single = spec(groups.clone(), AggregateOutputMode::Single);
        assert_eq!(words(&single, KeyNullability::Nullable), (false, nullable));
        assert_eq!(
            words(&single, KeyNullability::ProvenNonNull),
            (true, identity)
        );
        let partial = spec(groups, AggregateOutputMode::Partial);
        assert_eq!(
            words(&partial, KeyNullability::ProvenNonNull),
            (false, nullable)
        );
    }
    let global = spec(Vec::new(), AggregateOutputMode::Single);
    assert_eq!(words(&global, KeyNullability::ProvenNonNull), (false, 3));
    let mut text = global;
    (text.distincts[0].val_kind, text.distincts[0].data_type) =
        (DistinctValKind::Bytes, DataType::Utf8);
    assert_eq!(words(&text, KeyNullability::Nullable), (false, 4));
    assert_eq!(words(&text, KeyNullability::ProvenNonNull), (false, 3));
    text.output_mode = AggregateOutputMode::Partial;
    assert_eq!(words(&text, KeyNullability::ProvenNonNull), (false, 4));
}

/// Overlapping `(region, uid)` pairs repeated across four files and four
/// workers fold to one identity per pair on the 3-word identity layout.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_pairs_dedup_duplicates_across_workers_and_files() {
    let schema = int_schema(false);
    let files = (0..4_i64)
        .map(|f| {
            let rows: Vec<_> = (0..3_000_i64)
                .map(|i| (Some(i % 7), Some((i + f) % 11), i))
                .collect();
            int_cols(&rows)
        })
        .collect();
    let ctx = listing_ctx(&schema, files, 4, pool(64 << 20)).await;
    let sql = "SELECT region, COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY region";
    let proof = fused_identity(&ctx, sql).await;
    assert_eq!(proof, (KeyNullability::ProvenNonNull, 3));
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(i64_col(&out, 0), (0..7).collect::<Vec<_>>());
    assert_eq!(i64_col(&out, 1), vec![11; 7]);
}

/// All-zero group and argument words stay one live identity: a zero key is
/// never mistaken for an empty slot. Columns declared nullable but holding no
/// NULL are proven non-null by exact scan statistics.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_pairs_keep_all_zero_numeric_keys() {
    let schema = int_schema(true);
    let rows = vec![(Some(0_i64), Some(0_i64), 0_i64); 2_000];
    let files = vec![int_cols(&rows), int_cols(&rows)];
    let ctx = listing_ctx(&schema, files, 4, pool(64 << 20)).await;
    let sql = "SELECT region, COUNT(DISTINCT uid) AS d, COUNT(*) AS c FROM t GROUP BY region";
    let (nullability, _) = fused_identity(&ctx, sql).await;
    assert_eq!(nullability, KeyNullability::ProvenNonNull);
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(i64_col(&out, 0), vec![0]);
    assert_eq!(i64_col(&out, 1), vec![1]);
    assert_eq!(i64_col(&out, 2), vec![4_000]);
}

/// NULL keys keep the flagged layout: a NULL group is its own group, a NULL
/// argument never counts, and a group whose only argument is NULL counts zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nullable_keys_separate_null_group_from_null_argument() {
    let schema = int_schema(true);
    let rows = [
        (None, Some(1), 0),
        (Some(1), None, 1),
        (None, None, 2),
        (Some(1), Some(1), 3),
        (Some(2), None, 4),
        (None, Some(2), 5),
    ];
    let ctx = listing_ctx(
        &schema,
        vec![int_cols(&rows), int_cols(&rows)],
        4,
        pool(64 << 20),
    )
    .await;
    let sql = "SELECT region, COUNT(DISTINCT uid) AS d FROM t GROUP BY region \
               ORDER BY region NULLS FIRST";
    assert_eq!(
        fused_identity(&ctx, sql).await,
        (KeyNullability::Nullable, 4)
    );
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert!(out[0].column(0).is_null(0));
    assert_eq!(i64_col(&out, 1), vec![2, 1, 0]);
}

/// Groups whose every distinct argument is NULL still emit with a zero
/// distinct count and their full rider multiplicity on the nullable fallback.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_null_distinct_groups_emit_zero_counts() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int64, false),
        Field::new("uid", DataType::Int64, true),
        Field::new("val", DataType::Int64, false),
    ]));
    let rows: Vec<_> = (0..4_000_i64)
        .map(|i| (Some(i % 4), (i % 4 != 3).then_some(i % 9), i))
        .collect();
    let ctx = listing_ctx(&schema, vec![int_cols(&rows)], 4, pool(64 << 20)).await;
    let sql = "SELECT region, COUNT(*) AS c, COUNT(DISTINCT uid) AS d FROM t \
               GROUP BY region ORDER BY region";
    let (nullability, _) = fused_identity(&ctx, sql).await;
    assert_eq!(nullability, KeyNullability::Nullable);
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(i64_col(&out, 1), vec![1_000; 4]);
    assert_eq!(i64_col(&out, 2)[3], 0);
}

/// Ordinary riders count every row while `COUNT(DISTINCT)` counts each
/// identity once. The executed pairs have the separated (dense typed) rider
/// layout's width, not the carried layout's, so the riders were dispatched
/// to the typed group-rider table rather than riding on pairs.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_riders_keep_row_multiplicity_over_distinct_pairs() {
    let schema = int_schema(false);
    let files = (0..3_i64)
        .map(|f| {
            let rows: Vec<_> = (0..5_000_i64)
                .map(|i| (Some(i % 5), Some(i % 3), f * 5_000 + i))
                .collect();
            int_cols(&rows)
        })
        .collect();
    let ctx = listing_ctx(&schema, files, 4, pool(64 << 20)).await;
    let sql = "SELECT region, SUM(val) AS s, COUNT(*) AS c, AVG(val) AS a, \
               COUNT(DISTINCT uid) AS d FROM t GROUP BY region ORDER BY c DESC, region ASC LIMIT 4";
    let (nullability, executed_words) = fused_identity(&ctx, sql).await;
    assert_eq!(nullability, KeyNullability::ProvenNonNull);
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(i64_col(&out, 2), vec![3_000; 4]);
    assert_eq!(i64_col(&out, 4), vec![3; 4]);
    let df = ctx.sql(sql).await.expect("sql");
    let fused = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let spec = &find_fused_distinct(&fused)
        .expect("fused")
        .spec()
        .distinct_spec;
    let layout = |separate| {
        DistinctEngineLayout::try_new_with_nullability(
            spec,
            None,
            (false, separate),
            KeyNullability::ProvenNonNull,
        )
        .expect("layout")
    };
    let (carried, separated) = (layout(false), layout(true));
    assert!(separated.group_rider_plan.is_some() && separated.identity_pairs());
    assert_eq!(executed_words, separated.fold.record.words());
    assert_ne!(executed_words, carried.fold.record.words());
}

/// Equal strings carried under different per-file dictionary codes share one
/// fingerprint identity on the 5-word identity layout.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_pairs_merge_equal_strings_across_dict_codes() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("phrase", DataType::Utf8, false),
        Field::new("uid", DataType::Int64, false),
    ]));
    let orders: [[&str; 4]; 3] = [
        ["beta", "alpha", "gamma", ""],
        ["gamma", "", "beta", "alpha"],
        ["alpha", "gamma", "", "beta"],
    ];
    let files = orders
        .iter()
        .enumerate()
        .map(|(f, order)| {
            let phrases: Vec<&str> = (0..2_000).map(|i| order[i % 4]).collect();
            let f = i64::try_from(f).expect("file");
            let uids: Vec<i64> = (0..2_000_i64).map(|i| (i + f) % 13).collect();
            vec![
                Arc::new(StringArray::from(phrases)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
            ]
        })
        .collect();
    let ctx = listing_ctx(&schema, files, 4, pool(64 << 20)).await;
    let sql = "SELECT phrase, COUNT(DISTINCT uid) AS d FROM t GROUP BY phrase ORDER BY phrase";
    let proof = fused_identity(&ctx, sql).await;
    assert_eq!(proof, (KeyNullability::ProvenNonNull, 5));
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(out.iter().map(RecordBatch::num_rows).sum::<usize>(), 4);
    assert_eq!(i64_col(&out, 1), vec![13; 4]);
}

/// Composite `Int32` + string groups over proven non-null keys execute on
/// the 6-word identity layout and fold each `(k, phrase)` group's distinct
/// identities once across files.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn composite_int32_string_groups_execute_six_word_identity_pairs() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, false),
        Field::new("uid", DataType::Int64, false),
    ]));
    let files = (0..3_i32)
        .map(|f| {
            let phrases: Vec<&str> = (0..2_000).map(|i| ["a", "bb"][i % 2]).collect();
            vec![
                Arc::new(arrow::array::Int32Array::from_iter_values(
                    (0..2_000).map(|i| i % 3),
                )) as ArrayRef,
                Arc::new(StringArray::from(phrases)) as ArrayRef,
                Arc::new(Int64Array::from_iter_values(
                    (0..2_000_i64).map(|i| (i + i64::from(f)) % 5),
                )) as ArrayRef,
            ]
        })
        .collect();
    let ctx = listing_ctx(&schema, files, 4, pool(64 << 20)).await;
    let sql = "SELECT k, phrase, COUNT(DISTINCT uid) AS d FROM t GROUP BY k, phrase \
               ORDER BY k, phrase";
    let proof = fused_identity(&ctx, sql).await;
    assert_eq!(proof, (KeyNullability::ProvenNonNull, 6));
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(i64_col(&out, 2), vec![5; 6]);
}

/// Builds the `GROUP BY g` spec with `COUNT(DISTINCT uid)`, `SUM(val)`, and
/// `COUNT(*)` over `(g, uid, val)` `Int64` columns.
fn carried_rider_spec() -> FusedDistinctSpec {
    use super::super::spec::RiderColSpec;
    use crate::fused::merge::RiderKind;

    FusedDistinctSpec {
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
    }
}

/// Per-group `(COUNT(DISTINCT uid), wrapping SUM(val), COUNT(*))` totals.
type GroupTotals = std::collections::BTreeMap<i64, (i64, i64, i64)>;

/// Folds `(g, uid, val)` rows one at a time into the exact expected totals.
///
/// # Panics
///
/// Panics if a group's distinct count overflows `i64`.
fn oracle_totals(rows: &[(i64, i64, i64)]) -> GroupTotals {
    let mut acc = std::collections::BTreeMap::<i64, (Vec<i64>, i64, i64)>::new();
    for &(g, u, v) in rows {
        let e = acc.entry(g).or_default();
        e.0.push(u);
        e.1 = e.1.wrapping_add(v);
        e.2 += 1;
    }
    acc.into_iter()
        .map(|(g, (mut u, s, c))| {
            u.sort_unstable();
            u.dedup();
            (g, (i64::try_from(u.len()).expect("count"), s, c))
        })
        .collect()
}

/// Ingests `rows` in `chunk_rows` slices, one engine worker per slice, merges
/// them on `owners` owners with optional `metrics`, and returns the folded
/// totals of [`carried_rider_spec`].
///
/// # Panics
///
/// Panics if worker setup, ingest, finish, or merge fails.
async fn fold_carried_rows(
    layout: DistinctEngineLayout,
    rows: &[(i64, i64, i64)],
    (chunk_rows, owners): (usize, usize),
    pool: &Arc<dyn MemoryPool>,
    metrics: Option<Arc<super::super::metrics::DistinctExecutionMetrics>>,
) -> GroupTotals {
    use super::super::ingest::EngineIngestWorker;
    use super::super::merge::execute_engine_merge;

    let (layout, cancel) = (Arc::new(layout), tokio_util::sync::CancellationToken::new());
    let workers = rows.len().div_ceil(chunk_rows);
    let mut results = Vec::with_capacity(workers);
    for (w, chunk) in rows.chunks(chunk_rows).enumerate() {
        let opt: Vec<_> = chunk
            .iter()
            .map(|&(g, u, v)| (Some(g), Some(u), v))
            .collect();
        let batch = RecordBatch::try_new(int_schema(false), int_cols(&opt)).expect("batch");
        let est_rows = u64::try_from(chunk.len()).expect("rows");
        let mut worker = EngineIngestWorker::try_new(
            Arc::clone(&layout),
            w,
            16,
            est_rows,
            workers,
            pool,
            cancel.clone(),
        )
        .expect("worker");
        worker.consume_arrow_batch(&batch).expect("ingest");
        results.push(worker.finish().expect("finish"));
    }
    let merged = execute_engine_merge(layout, results, owners, Arc::clone(pool), cancel, metrics);
    let (out, res) = merged.await.expect("merge");
    let col = |idx| i64_col(std::slice::from_ref(&out), idx);
    let (g, d, s, c) = (col(0), col(1), col(2), col(3));
    let totals = (0..g.len()).map(|i| (g[i], (d[i], s[i], c[i]))).collect();
    drop((out, res));
    totals
}

/// Builds the proven non-null identity layout for [`carried_rider_spec`].
///
/// # Panics
///
/// Panics if the layout does not compile.
fn carried_identity_layout(group_routed: bool) -> DistinctEngineLayout {
    DistinctEngineLayout::try_new_with_nullability(
        &carried_rider_spec(),
        None,
        (group_routed, false),
        KeyNullability::ProvenNonNull,
    )
    .expect("layout")
}

/// Carried riders on identity pairs fold every row (runs of repeated pairs
/// included) across two workers, matching a row-at-a-time oracle.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn identity_carried_riders_fold_runs_across_workers() {
    let layout = carried_identity_layout(false);
    assert!(layout.identity_pairs() && layout.group_rider_plan.is_none());
    let pool = pool(16 << 20);
    let rows: Vec<_> = (0..6_000_i64)
        .map(|i| (i / 40 % 9, i / 8 % 5, i - 3_000))
        .collect();
    let got = fold_carried_rows(layout, &rows, (3_000, 2), &pool, None).await;
    assert_eq!(got, oracle_totals(&rows));
    assert_eq!(pool.reserved(), 0);
}

/// Group-routed identity pairs folding on one direct owner under a 16 MiB
/// pool, admitted with a 16-group estimate against 20,000 real groups and
/// wrapping `SUM` values, exhaust the up-front owner region, recover through
/// bounded region growth, and still fold exact totals with no leaked
/// reservation.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn identity_riders_survive_sum_overflow_and_tight_owner_recovery() {
    use super::super::metrics::DistinctExecutionMetrics;

    let mut layout = carried_identity_layout(true);
    assert!(layout.identity_pairs() && layout.group_rider_plan.is_none());
    layout.est_groups = Some(16);
    let rows: Vec<_> = (0..120_000_i64)
        .map(|i| {
            let val = if i % 2 == 0 { i64::MAX - i } else { i * 3 };
            (i % 20_000, i / 20_000 % 7, val)
        })
        .collect();
    let pool = pool(16 << 20);
    let metrics = Arc::new(DistinctExecutionMetrics::default());
    let got = fold_carried_rows(
        layout,
        &rows,
        (30_000, 1),
        &pool,
        Some(Arc::clone(&metrics)),
    )
    .await;
    assert_eq!(got, oracle_totals(&rows));
    let m = metrics.snapshot();
    assert_eq!(m.group_routed, 1);
    assert!(
        m.region_growth_retries > 0 && m.bounded_insert_failures > 0,
        "under-estimated groups must force owner region growth: {m:?}"
    );
    assert_eq!(pool.reserved(), 0);
}

/// A NULL group reaching an identity layout fails the query instead of
/// folding into a non-null identity.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn identity_layout_rejects_null_group_at_ingest() {
    use super::super::ingest::EngineIngestWorker;

    let layout = DistinctEngineLayout::try_new_with_nullability(
        &carried_rider_spec(),
        None,
        (false, false),
        KeyNullability::ProvenNonNull,
    )
    .expect("layout");
    let pool = pool(8 << 20);
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut worker =
        EngineIngestWorker::try_new(Arc::new(layout), 0, 16, 16, 1, &pool, cancel).expect("worker");
    let rows = [(Some(1), Some(2), 3), (None, Some(2), 4)];
    let batch = RecordBatch::try_new(int_schema(true), int_cols(&rows)).expect("batch");
    let err = worker
        .consume_arrow_batch(&batch)
        .expect_err("NULL group must fail");
    assert!(err.to_string().contains("proven non-null"), "{err}");
}

/// Compresses `strings` to `OnPair` with every buffer tagged by one warehouse
/// segment identity, so the session decoded cache can key it.
///
/// # Panics
///
/// Panics if compressing, executing a primitive child, or rebuilding the
/// tagged `OnPair` array fails.
fn tagged_onpair_values(
    strings: &[String],
    obj: crate::storage::file_cache::ObjectIdentity,
    ctx: &mut vortex::array::ExecutionCtx,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::buffer::BufferHandle;
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBuffer;
    use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

    use crate::storage::file_cache::path_hash_of;
    use crate::storage::{SegmentExternalOwner, SegmentIdentity};

    let vbv = VarBinViewArray::from_iter_str(strings.iter().map(String::as_str)).into_array();
    let raw = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), ctx)
        .expect("compress onpair")
        .into_array();
    let view = raw.as_opt::<OnPair>().expect("onpair array");
    let seg_id = SegmentIdentity {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        object: obj,
        segment_id: 7,
    };
    let path_hash = path_hash_of("warehouse/hits/q05_fp_reuse.vortex");
    let tag = |bytes: &[u8]| {
        SegmentExternalOwner::tag_buffer(ByteBuffer::copy_from(bytes), seg_id, path_hash)
    };
    let mut tag_prim = |child: &vortex::array::ArrayRef| {
        let prim = child
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("primitive child");
        let tagged = tag(prim.buffer_handle().as_host().as_slice());
        PrimitiveArray::from_byte_buffer(tagged, prim.ptype(), Validity::NonNullable).into_array()
    };
    OnPair::try_new(
        view.dtype().clone(),
        BufferHandle::new_host(tag(view.dict_bytes().as_slice())),
        tag_prim(view.dict_offsets()),
        tag_prim(view.codes()),
        tag_prim(view.codes_offsets()),
        tag_prim(view.uncompressed_lengths()),
        view.array().validity().expect("validity"),
    )
    .expect("rebuild tagged onpair")
    .into_array()
}

/// Session wired to a decoded `OnPair` cache over its own immutable file
/// cache, plus 128 distinct segment-identified `OnPair` strings it can key.
struct OnPairSessionFixture {
    /// Immutable file cache backing `onpair_cache`, kept alive with the session.
    file_cache: Arc<crate::storage::file_cache::ImmutableFileCache>,
    /// Decoded `OnPair` cache the session resolves dictionary slices through.
    onpair_cache: Arc<crate::storage::DecodedOnPairCache>,
    /// Session carrying `onpair_cache`.
    session: vortex::session::VortexSession,
    /// The 128 tagged `OnPair` strings, keyed by the registered segment.
    values: vortex::array::ArrayRef,
}

impl OnPairSessionFixture {
    /// Builds the cache-wired session and its tagged `OnPair` values.
    ///
    /// # Panics
    ///
    /// Panics if compressing or tagging the values fails.
    fn new() -> Self {
        use vortex::array::VortexSessionExecute as _;

        use crate::storage::DecodedOnPairCache;
        use crate::storage::file_cache::{ImmutableFileCache, ObjectIdentity};
        use crate::vortex_scan::with_session_decoded_onpair_cache;

        let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
        let onpair_cache = Arc::new(
            DecodedOnPairCache::new(16 << 20, None)
                .with_immutable_file_cache(Arc::clone(&file_cache)),
        );
        let obj = ObjectIdentity::from_path("warehouse/hits/q05_fp_reuse.vortex", None);
        onpair_cache.register_dict_slices(&[((obj, 7), (42, 0))]);
        let session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        let session = with_session_decoded_onpair_cache(session, Arc::clone(&onpair_cache));
        let strings: Vec<String> = (0..128)
            .map(|i| format!("https://q05.example.com/search/phrase/{i:04}/tail"))
            .collect();
        let values = tagged_onpair_values(&strings, obj, &mut session.create_execution_ctx());
        Self {
            file_cache,
            onpair_cache,
            session,
            values,
        }
    }

    /// Runs global `COUNT(DISTINCT s)` over two engine workers that each
    /// ingest through `ingest`, returning every worker's `hashes_computed`
    /// and the merged count, and asserting no reservation outlives the merge.
    ///
    /// # Panics
    ///
    /// Panics if worker setup, ingest, finish, or merge fails, or if the
    /// pool keeps a reservation after the merged output is dropped.
    async fn count_distinct_on_two_workers(
        &self,
        ingest: impl AsyncFn(
            &mut super::super::ingest::EngineIngestWorker,
            &mut vortex::array::ExecutionCtx,
        ),
    ) -> (Vec<usize>, Vec<i64>) {
        use vortex::array::VortexSessionExecute as _;

        use super::super::ingest::EngineIngestWorker;
        use super::super::merge::execute_engine_merge;

        let spec = FusedDistinctSpec {
            group_cols: Vec::new(),
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        };
        let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false).expect("layout"));
        let (pool, cancel) = (pool(16 << 20), tokio_util::sync::CancellationToken::new());
        let mut ctx = self.session.create_execution_ctx();
        let mut results = Vec::new();
        for w in 0..2 {
            let mut worker = EngineIngestWorker::try_new(
                Arc::clone(&layout),
                w,
                16,
                1024,
                2,
                &pool,
                cancel.clone(),
            )
            .expect("worker");
            ingest(&mut worker, &mut ctx).await;
            results.push(worker.finish().expect("finish"));
        }
        let hashes = results.iter().map(|r| r.hashes_computed).collect();
        let (out, res) = execute_engine_merge(layout, results, 2, Arc::clone(&pool), cancel, None)
            .await
            .expect("merge");
        let count = i64_col(std::slice::from_ref(&out), 0);
        drop((out, res));
        assert_eq!(pool.reserved(), 0);
        (hashes, count)
    }
}

/// Q05 full-dictionary ingest of segment-identified `OnPair` values binds
/// through the session decoded cache: two workers share one cached flat
/// dictionary build and its prepared fp128 table, hash none of its entries
/// themselves, and the distinct count stays exact.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q05_full_dict_domain_reuses_prepared_session_fingerprints() {
    use vortex::array::VortexSessionExecute as _;

    let fx = OnPairSessionFixture::new();
    let (hashes, count) = fx
        .count_distinct_on_two_workers(async |worker, ctx| {
            worker
                .ingest_full_dict_domain_values(
                    &FullDictValues::from_array(fx.values.clone()),
                    400,
                    false,
                    ctx,
                )
                .await
                .expect("full dict ingest");
        })
        .await;
    assert_eq!(fx.file_cache.dict_hot_path_stats().flat_dict_builds, 1);
    assert_eq!(hashes, vec![0, 0]);
    assert_eq!(count, vec![128]);
    let cached = fx
        .onpair_cache
        .get_or_decode_varbinview(&fx.values, &mut fx.session.create_execution_ctx())
        .expect("cached");
    let flat = cached.retained_flat_dict().expect("cached flat dictionary");
    assert!(
        flat.entry_fp128_bytes() > 0,
        "prepared fp128 table lives on the cache entry"
    );
}

/// Ordinary dictionary-coded ingest of the same segment-identified `OnPair`
/// values resolves the session cache before any decode: both workers bind
/// the one cached flat dictionary and its shared fingerprints instead of
/// decoding and re-hashing per worker, and the distinct count stays exact.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn dict_lane_ingest_shares_cached_onpair_fingerprints_across_workers() {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    let fx = OnPairSessionFixture::new();
    let codes = PrimitiveArray::from_iter((0..400_u32).map(|i| i % 128)).into_array();
    let dict = DictArray::try_new(codes, fx.values.clone()).expect("dict");
    let fields = vec![dict.into_array()];
    let chunk = StructArray::try_new(FieldNames::from(["s"]), fields, 400, Validity::NonNullable)
        .expect("struct")
        .into_array();
    let (hashes, count) = fx
        .count_distinct_on_two_workers(async |worker, ctx| {
            worker
                .consume_vortex_chunk(chunk.clone(), ctx)
                .expect("dict ingest");
        })
        .await;
    assert_eq!(fx.file_cache.dict_hot_path_stats().flat_dict_builds, 1);
    assert_eq!(hashes, vec![0, 0]);
    assert_eq!(count, vec![128]);
}

/// Plans and executes `sql` fused, returning its distinct execution metrics.
///
/// # Errors
///
/// Propagates a planning or execution failure, and returns
/// [`DataFusionError::Internal`] when the plan has no fused distinct node.
async fn fused_metrics(
    ctx: &SessionContext,
    sql: &str,
) -> DataFusionResult<DistinctMetricsSnapshot> {
    let df = ctx.sql(sql).await?;
    let fused = fuse_vortex_plans(df.create_physical_plan().await?);
    datafusion::physical_plan::collect(Arc::clone(&fused), ctx.task_ctx()).await?;
    find_fused_distinct(&fused)
        .map(super::super::FusedDistinctRidersExec::distinct_metrics)
        .ok_or_else(|| DataFusionError::Internal(format!("no fused distinct node: {sql}")))
}

/// Q09 over all-valid `Int32` groups and `Int64` users through the real
/// planner: every `(g, u)` pair repeats in runs, across tiles, and across
/// files with different rider values, so `COUNT(DISTINCT u)` counts each
/// user once while `SUM`, `COUNT(*)`, and `AVG` keep every row's
/// contribution, exactly as unfused DataFusion does.
///
/// # Errors
///
/// Propagates a failed fused run.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q09_repeated_pairs_keep_every_rider_row() -> DataFusionResult<()> {
    use arrow::array::{Int16Array, Int32Array};

    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("u", DataType::Int64, false),
        Field::new("s", DataType::Int16, false),
        Field::new("a", DataType::Int16, false),
    ]));
    let small = |v: i32| i16::try_from(v).unwrap_or_else(|e| panic!("small rider {v}: {e}"));
    let files = (0..3_i32)
        .map(|f| {
            let rows = 0..9_600_i32;
            vec![
                Arc::new(Int32Array::from_iter_values(
                    rows.clone().map(|i| (i / 6) % 40),
                )) as ArrayRef,
                Arc::new(Int64Array::from_iter_values(
                    rows.clone().map(|i| i64::from((i / 2) % 25)),
                )),
                Arc::new(Int16Array::from_iter_values(
                    rows.clone().map(|i| small((i * 7 + f) % 101)),
                )),
                Arc::new(Int16Array::from_iter_values(rows.map(|i| small(i % 13)))),
            ]
        })
        .collect();
    let ctx = listing_ctx(&schema, files, 4, pool(64 << 20)).await;
    let sql = "SELECT g, SUM(s) AS s, COUNT(*) AS c, AVG(a) AS a, COUNT(DISTINCT u) AS d \
               FROM t GROUP BY g ORDER BY g";
    let m = fused_metrics(&ctx, sql).await?;
    assert_eq!(m.input_rows, 3 * 9_600);
    let out = assert_sql_parity(&ctx, sql, true).await;
    assert_eq!(i64_col(&out, 2), vec![720; 40]);
    assert!(i64_col(&out, 4).iter().all(|&d| d < 720), "pairs dedup");
    Ok(())
}

/// Writes three 24,000-row files of `(k, model, uid)` for the Q11/Q13/Q08 merge
/// shapes: `ks` distinct `k` values, one hot `model` with unique users per
/// row (skew), tied groups of seven users each, empty models, and, when
/// `nulls`, NULL models and users (without them the nullable columns hold no
/// NULL), and returns a four-partition listing context over them charging
/// `pool`.
///
/// # Panics
///
/// Panics if `ks == 0` (modulo by zero when generating keys) or if a part
/// cannot be written.
async fn merge_shape_ctx(pool: Arc<dyn MemoryPool>, nulls: bool, ks: i32) -> SessionContext {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("model", DataType::Utf8, true),
        Field::new("uid", DataType::Int64, true),
    ]));
    let files = (0..3_i64)
        .map(|f| {
            let model = |i: i64| match i {
                _ if nulls && i % 29 == 0 => None,
                _ if i % 3 == 0 => Some("hot"),
                _ => Some(match i % 4 {
                    0 => "",
                    1 => "m1",
                    2 => "m2",
                    _ => "m3",
                }),
            };
            let uid = |i: i64| match model(i) {
                _ if nulls && i % 17 == 0 => None,
                Some("hot") => Some(f * 1_000_000 + i),
                _ => Some(i % 7),
            };
            let k = (0..24_000_i32).map(|i| i % ks);
            vec![
                Arc::new(arrow::array::Int32Array::from_iter_values(k)) as ArrayRef,
                Arc::new(StringArray::from_iter((0..24_000).map(model))),
                Arc::new(Int64Array::from_iter((0..24_000).map(uid))),
            ]
        })
        .collect();
    listing_ctx(&schema, files, 4, pool).await
}

/// Q11 composite, Q13 string, and Q08 dense integer `COUNT(DISTINCT)` Top-K
/// shapes with a skewed hot group, tied counts, empty and NULL models, and
/// NULL users match unfused DataFusion with an ample pool, and again with
/// the owner table each shape folds through capped (the two-round owner
/// region for group-routed Q11, the Round-1 pair table for skew-resplit Q13
/// and dense Q08) so its owners recover through bounded insert failures and
/// subdivision.
///
/// # Errors
///
/// Propagates a failed fused run.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q11_q13_q08_merge_shapes_match_unfused_under_owner_recovery() -> DataFusionResult<()> {
    use crate::fused::test_support::PeakTrackingPool;

    let cases = [
        (Q11_SQL, ("DistinctTwoRoundOwner", 128 << 10)),
        (
            "SELECT model, COUNT(DISTINCT uid) AS u FROM t WHERE model <> '' \
             GROUP BY model ORDER BY u DESC, model LIMIT 10",
            ("DistinctR1PairTable", 4 << 10),
        ),
        (
            "SELECT k, COUNT(DISTINCT uid) AS u FROM t GROUP BY k ORDER BY u DESC, k LIMIT 10",
            ("DistinctR1PairTable", 4 << 10),
        ),
    ];
    for (sql, (consumer, cap)) in cases {
        for capped in [false, true] {
            let tracker = PeakTrackingPool::new(pool(64 << 20));
            let tracker = Arc::new(if capped {
                tracker.with_consumer_cap(consumer, cap)
            } else {
                tracker
            });
            let ctx = merge_shape_ctx(Arc::clone(&tracker) as Arc<dyn MemoryPool>, true, 4).await;
            let m = fused_metrics(&ctx, sql).await?;
            let recovered = m.bounded_insert_failures > 0 && m.subdivision_retries > 0;
            assert!(
                recovered || !capped,
                "capped owner must recover: {m:?} {sql}"
            );
            assert_sql_parity(&ctx, sql, true).await;
            assert_eq!(tracker.reserved(), 0, "{sql}");
        }
    }
    Ok(())
}

/// ClickBench Q11's shape over [`merge_shape_ctx`]: composite `(Int32, Utf8)`
/// groups, `COUNT(DISTINCT Int64)`, empty models filtered, Top-K by count.
const Q11_SQL: &str = "SELECT k, model, COUNT(DISTINCT uid) AS u FROM t WHERE model <> '' \
                       GROUP BY k, model ORDER BY u DESC, k, model LIMIT 10";

/// Q11 on both pair layouts, the 48-byte `4x6` identity (nullable columns
/// that per-file statistics prove NULL-free) and the 64-byte `5x8` nullable
/// image (NULL models and users), spills Round 2 to its store and replays it
/// when 256 `k` values meet a two-round owner region capped at 64 KiB,
/// returns unfused DataFusion's rows, and settles the pool to zero.
///
/// # Errors
///
/// Propagates a failed fused run.
///
/// # Panics
///
/// Panics if a layout, the Round-2 spill or replay, parity, or the
/// settlement differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q11_pair_layouts_recover_two_round_owner_spill() -> DataFusionResult<()> {
    use crate::fused::test_support::PeakTrackingPool;

    for (nulls, record_bytes) in [(false, 48), (true, 64)] {
        let tracker = Arc::new(
            PeakTrackingPool::new(pool(64 << 20))
                .with_consumer_cap("DistinctTwoRoundOwner", 64 << 10),
        );
        let ctx = merge_shape_ctx(Arc::clone(&tracker) as Arc<dyn MemoryPool>, nulls, 256).await;
        let m = fused_metrics(&ctx, Q11_SQL).await?;
        assert_eq!(m.pair_record_words * 8, record_bytes, "nulls={nulls}");
        assert!(
            m.round2_spilled_records > 0,
            "Round 2 must spill: nulls={nulls} {m:?}"
        );
        assert!(
            m.round2_replayed_words > 0,
            "Round 2 must replay: nulls={nulls} {m:?}"
        );
        assert_sql_parity(&ctx, Q11_SQL, true).await;
        assert_eq!(tracker.reserved(), 0, "nulls={nulls}");
    }
    Ok(())
}

/// Cancelling Q11 when its merge opens the two-round owner region, after
/// every worker's pairs are charged, fails the query on both pair layouts
/// (proven non-null `4x6` and nullable `5x8`) and retires every reservation
/// to 0 B; the same context then still returns unfused DataFusion's rows.
///
/// # Errors
///
/// Propagates a planning failure.
///
/// # Panics
///
/// Panics if the layout differs, the query is not cancelled, or bytes stay
/// reserved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q11_pair_layouts_retire_reservations_on_merge_cancel() -> DataFusionResult<()> {
    use super::super::r1_convert::tests::CancelOnGrowthPool;

    let layouts = [
        (false, KeyNullability::ProvenNonNull),
        (true, KeyNullability::Nullable),
    ];
    for (nulls, nullability) in layouts {
        let grant =
            crate::attempt::ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
        let (cancel, owner) = (grant.cancellation().clone(), "DistinctTwoRoundOwner");
        let pool: Arc<dyn MemoryPool> =
            Arc::new(CancelOnGrowthPool(pool(64 << 20), cancel.clone(), owner));
        let ctx = merge_shape_ctx(Arc::clone(&pool), nulls, 4).await;
        let plan = fuse_vortex_plans(ctx.sql(Q11_SQL).await?.create_physical_plan().await?);
        let exec = find_fused_distinct(&plan)
            .ok_or_else(|| DataFusionError::Internal("no fused distinct node".to_owned()))?;
        let proof = super::super::key_nullability_for_spec(exec.spec());
        assert_eq!(proof, nullability, "nulls={nulls}");
        let config = datafusion::prelude::SessionConfig::new().with_target_partitions(4);
        let task = crate::attempt::bind_test_attempt(config, Arc::clone(&pool), grant);
        let url = datafusion::execution::object_store::ObjectStoreUrl::parse("memory://ci/")?;
        let store = ctx.runtime_env().object_store(&url)?;
        task.runtime_env()
            .register_object_store(url.as_ref(), store);
        let Err(err) = datafusion::physical_plan::collect(plan, task).await else {
            panic!("merge-time cancellation must fail the query: nulls={nulls}");
        };
        assert!(cancel.is_cancelled(), "nulls={nulls}: {err}");
        assert!(
            err.to_string().contains("cancelled"),
            "nulls={nulls}: {err}"
        );
        assert_eq!(pool.reserved(), 0, "nulls={nulls}");
        assert_sql_parity(&ctx, Q11_SQL, true).await;
        assert_eq!(pool.reserved(), 0, "nulls={nulls}");
    }
    Ok(())
}

/// Resident fingerprint-run fixture: a metadata ledger, the resident
/// fingerprint store it governs, and an attempt for building domain arrays.
struct RunsFixture {
    resources: crate::resources::OracleMetadataResources,
    store: crate::storage::dictionary::cache::FrontCodedFingerprintsStore,
    attempt: Arc<crate::vortex_scan::VortexAttemptContext>,
}

/// One complete dictionary domain: its fingerprint entry and the values
/// array a scan hands the worker.
struct RunDomain {
    entry: Arc<crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry>,
    values: vortex::array::ArrayRef,
}

/// What one worker's ingest left for the owner phase.
struct WorkerSummary {
    /// Identities appended into `T1`'s pool without a probe.
    direct_appends: usize,
    /// Records handed to the owner through the worker's block store.
    block_records: usize,
    /// Dictionary entries the worker hashed itself.
    hashes_computed: usize,
    /// Fallback Arrow spans decoded.
    decode_spans: usize,
    /// Address of every distinct run the worker pinned, ascending.
    runs: Vec<usize>,
}

/// One input a worker ingests.
enum Feed<'a> {
    /// A proven complete dictionary domain.
    Domain(&'a vortex::array::ArrayRef),
    /// Ordinary rows decoded and fingerprinted one by one.
    Rows(&'a RecordBatch),
    /// A dictionary-coded chunk ingested through its codes.
    Chunk(&'a vortex::array::ArrayRef),
}

impl RunsFixture {
    /// Opens a fixture over the test Oracle role's metadata ledger.
    ///
    /// # Panics
    ///
    /// Panics if the test Oracle role cannot be composed.
    fn new() -> Self {
        Self {
            resources: crate::resources::OracleResources::for_test().metadata(),
            store: crate::storage::dictionary::cache::FrontCodedFingerprintsStore::new(),
            attempt: crate::vortex_scan::VortexAttemptContext::new(),
        }
    }

    /// Builds a domain whose code `i` has fingerprint `fps[i]` and is NULL
    /// unless `valid[i]`, admitted into the resident store when `resident`.
    ///
    /// # Panics
    ///
    /// Panics if resident admission or the domain array is refused.
    fn domain_fps(&self, fps: Vec<[u64; 2]>, valid: &[bool], resident: bool) -> RunDomain {
        use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
        use crate::storage::file_cache::DictFingerprintTable;
        use vortex::array::IntoArray as _;

        let raw = vortex::array::arrays::VarBinViewArray::from_iter_str(fps.iter().map(|_| "x"))
            .into_array();
        let validity = valid
            .contains(&false)
            .then(|| valid.iter().copied().collect());
        let table = DictFingerprintTable {
            fingerprints: fps.into_boxed_slice(),
            validity,
        };
        let entry = CachedFrontCodedFingerprintsEntry::new_for_test(table, raw);
        let entry = if resident {
            let key = crate::storage::file_cache::FlatDictKey::logical(
                wyrd_spec::DataTenantId::new_v7(),
                crate::storage::file_cache::ObjectIdentity::from_path(
                    "tenant/fingerprint_runs.vortex",
                    None,
                ),
                0,
                0,
            );
            entry
                .resident_for_test(key, &self.store, &self.resources)
                .unwrap_or_else(|| panic!("resident admission refused"))
        } else {
            Arc::new(entry)
        };
        let dtype = vortex::dtype::DType::Utf8(vortex::dtype::Nullability::Nullable);
        let values =
            crate::vortex_scan::varbinview_from_front_coded_fingerprints_emptiness_for_test(
                &entry,
                dtype,
                &self.attempt,
            )
            .unwrap_or_else(|e| panic!("domain array: {e}"));
        RunDomain { entry, values }
    }

    /// Builds a domain over `strings` (`None` is NULL) fingerprinted as the
    /// engine fingerprints text, resident when `resident`.
    ///
    /// # Panics
    ///
    /// Panics as [`Self::domain_fps`] does.
    fn domain(&self, strings: &[Option<&str>], resident: bool) -> RunDomain {
        let keys = crate::storage::dictionary::key::FingerprintKeys::process();
        let fps = strings
            .iter()
            .map(|s| s.map_or([0, 0], |s| keys.fingerprint(s.as_bytes())))
            .collect();
        let valid: Vec<bool> = strings.iter().map(Option::is_some).collect();
        self.domain_fps(fps, &valid, resident)
    }

    /// Returns the bytes the metadata ledger currently charges.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn charged(&self) -> u64 {
        self.resources.process_memory_used_bytes()
    }
}

/// Returns the global proven-non-null text `COUNT(DISTINCT s)` (Q05) layout.
///
/// # Panics
///
/// Panics if the layout cannot be compiled.
fn q05_layout() -> Arc<DistinctEngineLayout> {
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let nn = KeyNullability::ProvenNonNull;
    Arc::new(
        DistinctEngineLayout::try_new_with_nullability(&spec, None, (false, false), nn)
            .unwrap_or_else(|e| panic!("q05 layout: {e}")),
    )
}

/// Runs Q05 with one worker per `feeds` entry ingesting its feeds, merges,
/// and returns each worker's summary and the merged count.
///
/// # Errors
///
/// Propagates any worker setup, ingest, finish, or merge failure.
///
/// # Panics
///
/// Panics if the Q05 layout is refused or the merge emits no count row.
async fn q05_count(
    pool: &Arc<dyn MemoryPool>,
    cancel: &tokio_util::sync::CancellationToken,
    metrics: Option<Arc<super::super::metrics::DistinctExecutionMetrics>>,
    feeds: &[Vec<Feed<'_>>],
) -> DataFusionResult<(Vec<WorkerSummary>, i64)> {
    use vortex::array::VortexSessionExecute as _;

    use super::super::ingest::EngineIngestWorker;

    let layout = q05_layout();
    let session = crate::vortex_scan::oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let (mut results, mut summaries) = (Vec::new(), Vec::new());
    for (w, feed) in feeds.iter().enumerate() {
        let (layout_w, cancel_w) = (Arc::clone(&layout), cancel.clone());
        let mut worker =
            EngineIngestWorker::try_new(layout_w, w, 64, 4096, feeds.len(), pool, cancel_w)?;
        for input in feed {
            match input {
                Feed::Domain(v) => {
                    worker
                        .ingest_full_dict_domain_values(
                            &FullDictValues::from_array((*v).clone()),
                            8,
                            true,
                            &mut ctx,
                        )
                        .await?;
                }
                Feed::Rows(b) => worker.consume_arrow_batch(b)?,
                Feed::Chunk(c) => worker.consume_vortex_chunk((*c).clone(), &mut ctx)?,
            }
        }
        let done = worker.finish()?;
        summaries.push(WorkerSummary {
            direct_appends: done.direct_appends,
            block_records: done.emitted_pairs,
            hashes_computed: done.hashes_computed,
            decode_spans: done.generic_decode_spans,
            runs: done.entry_runs.addrs(),
        });
        results.push(done);
    }
    let merged = super::super::merge::execute_engine_merge(
        layout,
        results,
        2,
        Arc::clone(pool),
        cancel.clone(),
        metrics,
    )
    .await?;
    Ok((summaries, i64_col(std::slice::from_ref(&merged.0), 0)[0]))
}

/// Returns a one-column `s` batch over `strings` (`None` is NULL).
///
/// # Panics
///
/// Panics if the batch cannot be built.
fn text_rows(strings: &[Option<&str>]) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, true)]));
    let col = Arc::new(StringArray::from(strings.to_vec())) as ArrayRef;
    RecordBatch::try_new(schema, vec![col]).unwrap_or_else(|e| panic!("rows: {e}"))
}

/// Resident runs from two files with cross-file duplicates, a domain
/// republished by one worker and pinned again by another, and ordinary rows
/// overlapping them fold into one identity table: `""` counts once, and the
/// count equals forced ordinary row ingestion.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn resident_runs_match_ordinary_ingestion_across_files_and_inputs() -> DataFusionResult<()> {
    let fx = RunsFixture::new();
    let a = fx.domain(&[Some("a"), Some(""), Some("b"), Some("a")], true);
    let b = fx.domain(&[Some("b"), Some("c"), Some("")], true);
    let rows = text_rows(&[Some("c"), Some("d"), Some("")]);
    let (pool, cancel) = (pool(16 << 20), tokio_util::sync::CancellationToken::new());
    let feeds = [
        vec![
            Feed::Domain(&a.values),
            Feed::Domain(&a.values),
            Feed::Domain(&b.values),
        ],
        vec![Feed::Rows(&rows), Feed::Domain(&b.values)],
    ];
    let (workers, count) = q05_count(&pool, &cancel, None, &feeds).await?;
    assert_eq!(count, 5);
    assert_eq!(workers[0].runs.len(), 2, "republished run is pinned once");
    assert!(
        workers[0].runs.contains(&workers[1].runs[0]),
        "both workers pin one run"
    );
    assert_eq!(
        (workers[0].direct_appends, workers[0].block_records),
        (0, 0)
    );

    let all = [
        Some("a"),
        Some(""),
        Some("b"),
        Some("a"),
        Some("b"),
        Some("c"),
    ];
    let all = text_rows(&all);
    let forced = [vec![Feed::Rows(&rows)], vec![Feed::Rows(&all)]];
    let (_, ordinary) = q05_count(&pool, &cancel, None, &forced).await?;
    assert_eq!(ordinary, count);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// A warm resident domain reuses the runs its first query published: the
/// second query pins the very same runs and touches neither `T1` (no direct
/// append, no block record) nor the domain's rows or entries (no hash, no
/// decoded span), and still counts exactly.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn warm_resident_domains_skip_t1_and_reuse_published_runs() -> DataFusionResult<()> {
    let fx = RunsFixture::new();
    let strings: Vec<String> = (0..3_000).map(|i| format!("phrase-{i}")).collect();
    let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
    let domain = fx.domain(&refs, true);
    let (pool, cancel) = (pool(16 << 20), tokio_util::sync::CancellationToken::new());
    let mut published = Vec::new();
    for _ in 0..2 {
        let feeds = [vec![Feed::Domain(&domain.values)], Vec::new()];
        let (workers, count) = q05_count(&pool, &cancel, None, &feeds).await?;
        assert_eq!(count, 3_000);
        let w = &workers[0];
        assert_eq!((w.direct_appends, w.block_records), (0, 0), "no T1 work");
        assert_eq!(
            (w.hashes_computed, w.decode_spans),
            (0, 0),
            "no row decoding"
        );
        published.push(w.runs.clone());
    }
    assert_eq!(published[0], published[1], "warm query rebuilt no runs");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// A query-scoped (nonresident) domain on the identity layout appends every
/// valid entry straight into `T1`'s pool, unprobed: duplicates reach the
/// owner, which counts each identity once.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn nonresident_domains_append_identities_directly() -> DataFusionResult<()> {
    let fx = RunsFixture::new();
    let domain = fx.domain(&[Some("x"), None, Some("y"), Some("x"), Some("")], false);
    let (pool, cancel) = (pool(16 << 20), tokio_util::sync::CancellationToken::new());
    let feeds = [vec![
        Feed::Domain(&domain.values),
        Feed::Domain(&domain.values),
    ]];
    let (workers, count) = q05_count(&pool, &cancel, None, &feeds).await?;
    assert_eq!(count, 3);
    assert!(workers[0].runs.is_empty());
    assert_eq!(workers[0].direct_appends, 8);
    assert_eq!(workers[0].block_records, 8, "T1 absorbed no duplicate");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Fingerprints that share a low word, repeat within one dictionary, or are
/// all zero stay distinct identities exactly once, on resident runs and on
/// direct appends alike; a NULL entry declines the runs and never counts.
/// Beside them a dictionary chunk whose shuffled codes leave one entry
/// unused never counts it.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn collisions_and_unused_shuffled_entries_keep_exact_counts() -> DataFusionResult<()> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};

    let fx = RunsFixture::new();
    let fps = vec![[7, 1], [7, 2], [7, 1], [0, 0], [9, 9]];
    let (pool, cancel) = (pool(16 << 20), tokio_util::sync::CancellationToken::new());
    for (valid, expected, all_valid) in [
        ([true; 5], 4, true),
        ([true, true, true, true, false], 3, false),
    ] {
        for resident in [true, false] {
            let domain = fx.domain_fps(fps.clone(), &valid, resident);
            let feeds = [vec![Feed::Domain(&domain.values)]];
            let (workers, count) = q05_count(&pool, &cancel, None, &feeds).await?;
            assert_eq!(count, expected);
            assert_eq!(!workers[0].runs.is_empty(), resident && all_valid);
        }
    }
    let values = VarBinViewArray::from_iter_str(["p", "q", "r", "s"]).into_array();
    let codes = PrimitiveArray::from_iter([2_u32, 0, 2, 1, 0, 1]).into_array();
    let dict = DictArray::try_new(codes, values)
        .map_err(df_err)?
        .into_array();
    let names = vortex::dtype::FieldNames::from(["s"]);
    let nn = vortex::array::validity::Validity::NonNullable;
    let chunk = StructArray::try_new(names, vec![dict], 6, nn)
        .map_err(df_err)?
        .into_array();
    let domain = fx.domain(&[Some("q"), Some("t")], true);
    let feeds = [
        vec![Feed::Chunk(&chunk)],
        vec![Feed::Domain(&domain.values)],
    ];
    let (_, count) = q05_count(&pool, &cancel, None, &feeds).await?;
    assert_eq!(count, 4, "p, q, r, t; unused s never counts");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Wraps a Vortex error as a [`DataFusionError::External`].
///
/// # Panics
///
/// Never panics.
fn df_err(err: vortex::error::VortexError) -> DataFusionError {
    DataFusionError::External(Box::new(err))
}

/// A capped owner table overflows and recursively splits partitions fed by
/// both resident runs and ordinary block records, and still counts each
/// identity once; run identities count as owner rows.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn owner_overflow_splits_runs_and_blocks_recursively() -> DataFusionResult<()> {
    use crate::fused::test_support::PeakTrackingPool;

    let fx = RunsFixture::new();
    let strings: Vec<String> = (0..12_000).map(|i| format!("q-{i}")).collect();
    let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
    let domain = fx.domain(&refs[..8_000], true);
    let rows = text_rows(&refs[4_000..]);
    let capped = PeakTrackingPool::new(pool(64 << 20))
        .with_consumer_cap("DistinctGlobalScalarOwner", 2 << 10);
    let tracked: Arc<dyn MemoryPool> = Arc::new(capped);
    let metrics = Arc::new(super::super::metrics::DistinctExecutionMetrics::default());
    let cancel = tokio_util::sync::CancellationToken::new();
    let feeds = [vec![Feed::Domain(&domain.values)], vec![Feed::Rows(&rows)]];
    let (workers, count) = q05_count(&tracked, &cancel, Some(Arc::clone(&metrics)), &feeds).await?;
    assert_eq!(count, 12_000);
    assert_eq!(workers[0].runs.len(), 1);
    let m = metrics.snapshot();
    assert!(
        m.bounded_insert_failures > 0 && m.subdivision_retries > 0,
        "{m:?}"
    );
    assert_eq!(
        m.owner_partition_rows,
        8_000 + 8_000,
        "run identities are owner rows"
    );
    assert_eq!(tracked.reserved(), 0);
    Ok(())
}

/// Twenty-four resident runs leave each owner partition short and empty
/// spans, so the runs' lookahead ring crosses span boundaries; with the zero
/// identity in every run and the owner table capped into overflow or not,
/// every identity counts once.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn many_short_runs_count_once_across_spans_and_overflow() -> DataFusionResult<()> {
    use crate::fused::test_support::PeakTrackingPool;

    let fx = RunsFixture::new();
    let keys = crate::storage::dictionary::key::FingerprintKeys::process();
    let domains: Vec<RunDomain> = (0..24_u64)
        .map(|d| {
            let ids = (d * 50..d * 50 + 120).map(|i| keys.fingerprint(format!("s-{i}").as_bytes()));
            let fps: Vec<[u64; 2]> = ids.chain([[0, 0]]).collect();
            fx.domain_fps(fps, &[true; 121], true)
        })
        .collect();
    let feeds = [domains
        .iter()
        .map(|d| Feed::Domain(&d.values))
        .collect::<Vec<_>>()];
    let cancel = tokio_util::sync::CancellationToken::new();
    for cap in [64 << 20, 64] {
        let capped = PeakTrackingPool::new(pool(64 << 20))
            .with_consumer_cap("DistinctGlobalScalarOwner", cap);
        let tracked: Arc<dyn MemoryPool> = Arc::new(capped);
        let metrics = Arc::new(super::super::metrics::DistinctExecutionMetrics::default());
        let (workers, count) =
            q05_count(&tracked, &cancel, Some(Arc::clone(&metrics)), &feeds).await?;
        assert_eq!(count, 23 * 50 + 120 + 1, "cap {cap}");
        assert_eq!(workers[0].runs.len(), 24);
        let overflowed = metrics.snapshot().subdivision_retries > 0;
        assert_eq!(overflowed, cap < 64 << 20, "cap {cap}");
        assert_eq!(tracked.reserved(), 0);
    }
    Ok(())
}

/// A cancelled first build publishes nothing and holds no charge. A later
/// build is charged and reported resident; evicting its entry while an
/// independent pin survives keeps exactly the runs' charge, which returns
/// only when the last pin drops.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn evicted_runs_hold_their_charge_until_the_last_pin_drops() {
    let fx = RunsFixture::new();
    let before = fx.charged();
    let domain = fx.domain(&[Some("a"), Some("b")], true);
    let (admitted, entry_bytes) = (fx.charged(), fx.store.resident_bytes());
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    assert!(
        domain
            .entry
            .resident_fingerprint_runs(&cancelled)
            .await
            .is_err()
    );
    assert_eq!(fx.charged(), admitted, "cancelled build holds nothing");

    let live = tokio_util::sync::CancellationToken::new();
    let pin = domain
        .entry
        .resident_fingerprint_runs(&live)
        .await
        .unwrap_or_else(|e| panic!("build: {e}"))
        .unwrap_or_else(|| panic!("runs refused"));
    let runs_bytes = u64::try_from(pin.retained_bytes()).unwrap_or(u64::MAX);
    assert_eq!(pin.len(), 2);
    assert_eq!(fx.charged(), admitted + runs_bytes, "runs are charged");
    assert_eq!(
        fx.store.resident_bytes(),
        entry_bytes + pin.retained_bytes(),
        "resident bytes report the lazy runs"
    );

    fx.store.clear();
    drop(domain);
    assert_eq!(Arc::strong_count(&pin), 1, "only the independent pin lives");
    assert_eq!(fx.charged(), before + runs_bytes, "pinned runs keep charge");
    drop(pin);
    assert_eq!(fx.charged(), before, "last pin drop releases the runs");
}

/// Cancelling after a worker's run pins are charged to the query pool fails
/// the live worker's drain and the finished worker's merge, and returns
/// every query byte.
///
/// # Errors
///
/// Propagates a failed worker setup, ingest, or uncancelled drain.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn cancel_after_charged_run_pins_releases_the_query_pool() -> DataFusionResult<()> {
    use vortex::array::VortexSessionExecute as _;

    use super::super::ingest::EngineIngestWorker;

    let fx = RunsFixture::new();
    let domains = [
        fx.domain(&[Some("a"), Some("b")], true),
        fx.domain(&[Some("c")], true),
    ];
    let (pool, cancel) = (pool(16 << 20), tokio_util::sync::CancellationToken::new());
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let mut workers = Vec::new();
    for w in 0..2 {
        let mut worker =
            EngineIngestWorker::try_new(q05_layout(), w, 64, 4096, 2, &pool, cancel.clone())?;
        let unpinned = pool.reserved();
        for domain in &domains {
            worker
                .ingest_full_dict_domain_values(
                    &FullDictValues::from_array(domain.values.clone()),
                    2,
                    true,
                    &mut ctx,
                )
                .await?;
        }
        assert!(pool.reserved() > unpinned, "pins are charged first");
        workers.push(worker);
    }
    let live = workers.pop().unwrap_or_else(|| panic!("two workers"));
    let finished = workers
        .pop()
        .unwrap_or_else(|| panic!("two workers"))
        .finish()?;
    cancel.cancel();
    assert!(live.finish().is_err(), "cancelled drain");
    let merged = super::super::merge::execute_engine_merge(
        q05_layout(),
        vec![finished],
        2,
        Arc::clone(&pool),
        cancel,
        None,
    )
    .await;
    assert!(merged.is_err(), "cancelled merge");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// When the ledger refuses the runs, a resident domain falls back to direct
/// appends, publishes nothing, and counts exactly.
///
/// # Errors
///
/// Propagates a failed ingest or merge.
///
/// # Panics
///
/// Panics if the ledger cannot be exhausted or an assertion does not hold.
#[tokio::test]
async fn refused_runs_fall_back_to_direct_appends() -> DataFusionResult<()> {
    let fx = RunsFixture::new();
    let domain = fx.domain(&[Some("a"), Some("b"), Some("a")], true);
    let snap = fx
        .resources
        .snapshot()
        .unwrap_or_else(|e| panic!("snapshot: {e}"));
    let free = snap
        .plan
        .managed_memory_bytes
        .saturating_sub(snap.governed_memory_used_bytes);
    let hold = fx
        .resources
        .try_reserve_metadata(free)
        .unwrap_or_else(|e| panic!("exhaust ledger: {e}"));
    let charged = fx.charged();
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(
        domain
            .entry
            .resident_fingerprint_runs(&cancel)
            .await?
            .is_none()
    );
    assert_eq!(fx.charged(), charged);

    let pool = pool(16 << 20);
    let feeds = [vec![Feed::Domain(&domain.values)]];
    let (workers, count) = q05_count(&pool, &cancel, None, &feeds).await?;
    assert_eq!(count, 2);
    assert!(workers[0].runs.is_empty());
    assert_eq!(workers[0].direct_appends, 3);
    drop(hold);
    Ok(())
}

/// One-column (`s`, non-null `Utf8`) table persisted by the production
/// two-layer writer, whose sorted text dictionaries are front-coded and fully
/// referenced, served through the production warehouse hot-file scan.
#[derive(Debug)]
struct PersistedTextTable {
    /// Temp directory backing the local warehouse.
    _dir: tempfile::TempDir,
    /// Production warehouse owning the immutable file cache.
    warehouse: Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    /// Table schema.
    schema: SchemaRef,
    /// Persisted `(object path, size)` of the table's one file.
    file: (String, usize),
}

impl PersistedTextTable {
    /// Persists `rows` as the table's one sealed file.
    ///
    /// # Errors
    ///
    /// Returns an error if writing, sealing, or storing the file fails.
    async fn new(rows: Vec<String>) -> Result<Self, Box<dyn std::error::Error>> {
        use object_store::ObjectStoreExt as _;
        let schema = Arc::new(Schema::new(vec![Field::new("s", DataType::Utf8, false)]));
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(StringArray::from(rows))])?;
        let path = "warehouse/compact_identity/part-0.vortex";
        let options = crate::vortex::VortexWriterOptions {
            two_layer_compact: true,
            ..crate::vortex::VortexWriterOptions::default()
        };
        let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            &schema,
            path,
            options,
        )?;
        writer.write(&batch)?;
        let bytes = bytes::Bytes::from(
            writer
                .finish(*crate::test_fixtures::FIXTURE_TENANT, None)?
                .2,
        );
        let dir = tempfile::tempdir()?;
        let log = Arc::new(crate::vortex::tests::ReadLog::default());
        let warehouse = crate::test_fixtures::logged_warehouse(dir.path(), &log);
        let file = (path.to_owned(), bytes.len());
        warehouse
            .storage()
            .objects()
            .put(&object_store::path::Path::from(path), bytes.into())
            .await?;
        Ok(Self {
            _dir: dir,
            warehouse,
            schema,
            file,
        })
    }

    /// Returns the warehouse's immutable file cache.
    ///
    /// # Panics
    ///
    /// Panics if the fixture warehouse has no immutable file cache.
    fn file_cache(&self) -> &crate::storage::file_cache::ImmutableFileCache {
        self.warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable file cache")
    }
}

#[async_trait::async_trait]
impl datafusion::datasource::TableProvider for PersistedTextTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> datafusion::datasource::TableType {
        datafusion::datasource::TableType::Base
    }

    /// Plans the production hot-file scan of the table's only column.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if planning the hot file scan fails.
    async fn scan(
        &self,
        _state: &dyn datafusion::catalog::Session,
        _projection: Option<&[usize]>,
        _filters: &[datafusion::prelude::Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn datafusion::physical_plan::ExecutionPlan>> {
        crate::test_fixtures::HotVortexFilesTable::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.warehouse),
            *crate::test_fixtures::FIXTURE_TENANT,
            vec![self.file.clone()],
        )
        .with_event_time_column(None)
        .unprojected_scan()
    }
}

/// Plans `SELECT COUNT(DISTINCT s)` over `table` with production SQL planning
/// and `fuse_vortex_plans`, runs it on a fresh governed pool that must settle
/// to zero, and returns the count and the fused node's distinct metrics.
///
/// # Errors
///
/// Returns an error if planning or execution fails or the plan has no fused
/// distinct node.
///
/// # Panics
///
/// Panics if the pool still holds a reservation after execution.
async fn persisted_count_distinct(
    table: &Arc<PersistedTextTable>,
) -> Result<(i64, DistinctMetricsSnapshot, usize), Box<dyn std::error::Error>> {
    use datafusion::physical_plan::ExecutionPlan as _;
    let ctx = SessionContext::new();
    ctx.register_table(
        "t",
        Arc::clone(table) as Arc<dyn datafusion::datasource::TableProvider>,
    )?;
    let sql = "SELECT COUNT(DISTINCT s) FROM t";
    let plan = fuse_vortex_plans(ctx.sql(sql).await?.create_physical_plan().await?);
    let pool = pool(64 << 20);
    let grant = crate::attempt::ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
    let cancel = Some(grant.cancellation().clone());
    crate::vortex_scan::bind_plan_attempt_context(plan.as_ref(), cancel, Some(Arc::clone(&pool)));
    let task_ctx = crate::attempt::bind_test_attempt(
        datafusion::prelude::SessionConfig::new(),
        Arc::clone(&pool),
        grant,
    );
    let batches = datafusion::physical_plan::collect(Arc::clone(&plan), task_ctx).await?;
    let node = find_fused_distinct(&plan).ok_or("fused distinct node")?;
    let metrics = node.distinct_metrics();
    let dict_slices_materialized = node
        .metrics()
        .and_then(|ms| ms.sum_by_name(crate::diagnostics::DICT_SLICES_MATERIALIZED_METRIC))
        .map_or(0, |v| v.as_usize());
    assert_eq!(pool.reserved(), 0);
    Ok((i64_col(&batches, 0)[0], metrics, dict_slices_materialized))
}

/// A persisted global `COUNT(DISTINCT text)` over a fully referenced
/// front-coded dictionary reaches resident fingerprint runs on the ordinary
/// path: the cold query builds the runs once, every warm query hits them
/// without a T1 append or value-segment materialization, and they keep serving
/// after the dictionary's fingerprint table is evicted, with the exact count
/// throughout.
///
/// # Errors
///
/// Returns an error if the fixture, planning, or execution fails.
///
/// # Panics
///
/// Panics if a count, a build or hit census, or a T1 counter differs.
#[tokio::test]
async fn persisted_count_distinct_text_reuses_resident_runs()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::vortex_scan::{evict_fingerprint_tables, fingerprint_store_census};
    let keys: Vec<String> = (0..300).map(|i| format!("phrase-{i:03}")).collect();
    let rows = (0..4096).map(|r| keys[r * 7 % 300].clone()).collect();
    let table = Arc::new(PersistedTextTable::new(rows).await?);
    for run in 0..4 {
        if run == 3 {
            assert!(
                evict_fingerprint_tables(table.file_cache()) > 0,
                "a table was resident"
            );
        }
        let (count, metrics, dict_slices_materialized) = persisted_count_distinct(&table).await?;
        let (builds, runs, tables) = fingerprint_store_census(table.file_cache());
        assert_eq!(count, 300, "run {run}");
        assert_eq!(
            (builds, runs),
            (1, 1),
            "run {run}: one runs build, resident"
        );
        assert_eq!(
            tables,
            usize::from(run < 3),
            "run {run}: evicted table is not rebuilt"
        );
        assert_eq!(metrics.emitted_pairs, 0, "run {run}: no T1 append");
        assert_eq!(metrics.qualifying_rows, 300, "run {run}");
        assert_eq!(
            dict_slices_materialized,
            usize::from(run == 0),
            "run {run}: warm resident runs must skip reading/materializing dictionary value segments"
        );
    }
    Ok(())
}

/// P0.2 Q09 witness: non-nullable ClickBench-shaped Q09 SQL execution over a
/// 100k-span `RegionID` domain fuses with separated group-local riders and
/// emits exact 3-word (24-byte) compact identity pairs (`v2_emitted_pair_bytes
/// == v2_emitted_pairs * 24`) while settling `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q09_non_null_100k_span_uses_24_byte_separated_rider_pairs() {
    use super::owner_reuse_and_riders::{
        collect_q11_or_text_rows, find_distinct_exec, make_sql_ctx, peak_pool, write_vortex_file,
    };
    use crate::diagnostics::{enable_work_diagnostics_for_test, v2_metrics as vm};
    use arrow::array::{Int32Array, Int64Array};
    use bifrost_storage::vortex::bifrost_session;
    use datafusion::execution::memory_pool::MemoryPool;
    use datafusion::physical_plan::collect;
    use vortex::io::runtime::tokio::TokioRuntime;

    let _diag = enable_work_diagnostics_for_test().await;
    let session = bifrost_session(TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("reg", DataType::Int32, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("adv", DataType::Int32, false),
        Field::new("res_w", DataType::Int16, false),
    ]));
    for f in 0..2_i32 {
        let reg = Int32Array::from_iter_values((0..4_096).map(|i| (i * 25) % 100_000));
        let uid = Int64Array::from_iter_values(
            (0..4_096_i32).map(|i| i64::from(f) * 500 + i64::from(i % 250)),
        );
        let adv = Int32Array::from_iter_values((0..4_096).map(|i| i % 11));
        let res_w = arrow::array::Int16Array::from_iter_values(
            (0..4_096_i32).map(|i| 800 + i16::try_from(i % 9).expect("mod 9")),
        );
        let rb = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(reg), Arc::new(uid), Arc::new(adv), Arc::new(res_w)],
        )
        .expect("q09 rb");
        write_vortex_file(&store, &session, &format!("q09_nn/p-{f}.vortex"), &rb).await;
    }
    let pool = peak_pool(64 << 20);
    let ctx = make_sql_ctx(
        store,
        &session,
        &schema,
        "q09_nn",
        Arc::clone(&pool) as _,
        4,
    );
    let sql = "SELECT reg, SUM(adv), COUNT(*) AS c, COUNT(adv), AVG(res_w), COUNT(DISTINCT uid) \
               FROM t GROUP BY reg ORDER BY c DESC, reg ASC LIMIT 12";
    let base = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(Arc::clone(&base));
    let distinct_node = find_distinct_exec(&fused).expect("Q09 must fuse");
    let exp = collect_q11_or_text_rows(collect(base, ctx.task_ctx()).await.expect("base"));
    let got = collect_q11_or_text_rows(collect(fused, ctx.task_ctx()).await.expect("fused"));
    assert_eq!(got, exp);

    let metrics = distinct_node.metrics().expect("distinct metrics");
    let pairs = metrics
        .sum_by_name(vm::EXEC_EMITTED_PAIRS)
        .expect("v2 emitted pairs")
        .as_usize();
    let bytes = metrics
        .sum_by_name(vm::EXEC_EMITTED_PAIR_BYTES)
        .expect("v2 emitted pair bytes")
        .as_usize();
    assert!(pairs > 0, "Q09 must emit distinct pairs");
    assert_eq!(
        bytes,
        pairs * 24,
        "non-null ClickBench Q09 SQL execution must use 3-word (24-byte) compact pairs"
    );
    assert_eq!(pool.reserved(), 0);
}
