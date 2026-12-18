use std::sync::Arc;

use arrow::array::{Int16Array, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::error::DataFusionError;
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
use datafusion::prelude::SessionContext;

use super::{DICT_VALUE_GATHERS_METRIC, UNREAD_SPAN_COLS_METRIC};
use crate::oracle::vortex_engine::tests::setup_vortex_table;
use crate::oracle::vortex_engine::{
    FULL_STRING_FALLBACK_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, fuse_vortex_plans,
};

/// Sums every count metric named `name` across `plan`'s tree, or `None` when
/// no operator registered it.
fn find_count(plan: &dyn ExecutionPlan, name: &str) -> Option<usize> {
    let own = plan.metrics().and_then(|set| {
        set.iter()
            .filter_map(|m| match m.value() {
                MetricValue::Count { name: n, count } if n.as_ref() == name => Some(count.value()),
                _ => None,
            })
            .reduce(|a, b| a + b)
    });
    plan.children()
        .into_iter()
        .filter_map(|c| find_count(c.as_ref(), name))
        .chain(own)
        .reduce(|a, b| a + b)
}

/// Sums every count metric named `name` across `plan`'s tree.
///
/// # Panics
///
/// Panics if no operator in `plan` registered the metric, so a missing
/// metric can never pass as a zero count.
fn plan_count(plan: &dyn ExecutionPlan, name: &str) -> usize {
    find_count(plan, name).unwrap_or_else(|| panic!("metric {name} not registered"))
}

/// Runs `sql` through the fused plan and DataFusion's reference plan, asserts
/// the fused plan aggregates in `VortexAggregateExec` with identical
/// (order-insensitive) rows, and returns the executed fused plan.
///
/// # Errors
///
/// Returns the fused execution error, such as a memory refusal.
///
/// # Panics
///
/// Panics if the fused plan does not aggregate in `VortexAggregateExec`, its
/// rows differ from the reference plan's, or result formatting fails.
async fn fused_matches_reference(
    ctx: &SessionContext,
    sql: &str,
) -> Result<Arc<dyn ExecutionPlan>, DataFusionError> {
    let plan = || async { ctx.sql(sql).await?.create_physical_plan().await };
    let fused = fuse_vortex_plans(plan().await?);
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(explain.contains("VortexAggregateExec"), "{sql}:\n{explain}");
    let got = collect(Arc::clone(&fused), ctx.task_ctx()).await?;
    let want = collect(plan().await?, ctx.task_ctx()).await?;
    let lines = |batches: &[RecordBatch]| {
        let text = arrow::util::pretty::pretty_format_batches(batches).map(|t| t.to_string());
        let mut lines: Vec<String> = text.expect("format").lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    assert_eq!(lines(&got), lines(&want), "{sql}");
    Ok(fused)
}

/// Builds the Q27 fixture: six counters, repeated URLs of
/// distinct lengths, empty URLs, and NULL URLs.
///
/// # Panics
///
/// Panics if the fixture batch cannot be built.
fn q27_file() -> RecordBatch {
    let urls = [
        "https://a.example/",
        "https://bb.example/path",
        "http://c/",
        "https://dddd/q?x=1",
    ];
    let url = |i: usize| match i {
        _ if i.is_multiple_of(19) => None,
        _ if i.is_multiple_of(7) => Some(String::new()),
        _ => Some(urls[(i / 5) % urls.len()].to_owned()),
    };
    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let rows = 0..4096_usize;
    let counters =
        Int32Array::from_iter_values(rows.clone().map(|i| i32::try_from(i % 6).expect("counter")));
    let columns = vec![
        Arc::new(counters) as _,
        Arc::new(StringArray::from_iter(rows.map(url))) as _,
    ];
    RecordBatch::try_new(schema, columns).expect("q27 batch")
}

/// Q27's `AVG(octet_length(url))` per counter, filtered and unfiltered,
/// computes lengths from the URL dictionary inside the engine and never opens
/// the raw URL column: the URL span column is skipped unread, no span falls
/// back to generic Arrow decoding, no URL row is materialized, and results
/// equal DataFusion's. A single file keeps the length out of the scan
/// projection so the engine computes it.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q27_length_average_never_gathers_raw_strings() {
    let ctx = setup_vortex_table(&[q27_file()], 4, None).await;
    for filter in ["WHERE url <> ''", ""] {
        let sql = format!(
            "SELECT counter_id, AVG(octet_length(url)) AS l, COUNT(*) AS c FROM t {filter} \
             GROUP BY counter_id HAVING COUNT(*) > 10 ORDER BY l DESC LIMIT 25"
        );
        let fused = fused_matches_reference(&ctx, &sql).await.expect("Q27");
        assert!(
            plan_count(fused.as_ref(), UNREAD_SPAN_COLS_METRIC) > 0,
            "{sql}"
        );
        assert_eq!(
            plan_count(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC),
            0,
            "{sql}"
        );
        assert_eq!(
            plan_count(fused.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC),
            0,
            "{sql}"
        );
    }
}

/// Control for Q27's zero fallback counts: a string expression the engine
/// has no dictionary kernel for falls back to full-string evaluation, which
/// the same per-execution counter reports as positive, with results still
/// equal to DataFusion's.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q27_rowwise_string_fallback_reports_its_rows() {
    let ctx = setup_vortex_table(&[q27_file()], 4, None).await;
    let sql = "SELECT counter_id, MAX(octet_length(concat(url, 'x'))) AS l FROM t \
               GROUP BY counter_id";
    let fused = fused_matches_reference(&ctx, sql).await.expect("control");
    assert!(plan_count(fused.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC) > 0);
}

/// Builds file `f` of the Q30 fixture: two fixed keys (one nullable),
/// separate low-cardinality nullable `SUM` and `AVG` inputs whose entries
/// differ per file, an `Int64` column whose sum wraps, and a filter column.
///
/// # Panics
///
/// Panics if a fixture value leaves its column type's range or the batch cannot
/// be built.
fn q30_file(f: usize) -> RecordBatch {
    let rows = 0..4096_usize;
    let pick = |i: usize, vals: [i64; 3]| vals[(i * 7 + i / 5 + f) % 3];
    let schema = Arc::new(Schema::new(vec![
        Field::new("search_engine_id", DataType::Int16, false),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int16, true),
        Field::new("resolution_width", DataType::Int16, true),
        Field::new("big", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let narrow = |i: usize, vals: [i64; 3], nulls: usize| {
        let shift = i64::try_from(f).expect("file index");
        (!i.is_multiple_of(nulls)).then(|| i16::try_from(pick(i, vals) + shift).expect("i16"))
    };
    let ips = rows.clone().map(|i| {
        (!i.is_multiple_of(17)).then(|| i32::try_from(pick(i, [-70_000, 123_456, 9])).expect("ip"))
    });
    let columns: Vec<arrow::array::ArrayRef> = vec![
        Arc::new(Int16Array::from_iter_values(
            rows.clone().map(|i| i16::try_from(i % 4).expect("engine")),
        )),
        Arc::new(Int32Array::from_iter(ips)),
        Arc::new(Int16Array::from_iter(
            rows.clone().map(|i| narrow(i, [-300, 7, 32_000], 13)),
        )),
        Arc::new(Int16Array::from_iter(
            rows.clone().map(|i| narrow(i, [1920, -1, 4000], 11)),
        )),
        Arc::new(Int64Array::from_iter_values(
            rows.clone().map(|i| pick(i, [i64::MAX, -5, i64::MAX / 3])),
        )),
        Arc::new(StringArray::from_iter_values(
            rows.map(|i| ["", "q1", "q2", "q3"][i % 4]),
        )),
    ];
    RecordBatch::try_new(schema, columns).expect("q30 batch")
}

/// Q30's grouped `COUNT`, narrow `SUM` and `AVG`, and wrapping `Int64` `SUM`
/// over two fixed keys (with NULL keys and values), filtered and spread over
/// files with distinct dictionaries, run through production ingest: this
/// execution gathers tiles through dictionary value lanes, no span falls back
/// to generic decoding, and results equal DataFusion's.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q30_dictionary_integer_aggregates_match_datafusion_through_production_ingest() {
    let files: Vec<_> = (0..3).map(q30_file).collect();
    let ctx = setup_vortex_table(&files, 2, None).await;
    let sql = "SELECT search_engine_id, client_ip, COUNT(*) AS c, SUM(is_refresh), \
               AVG(resolution_width), SUM(big) FROM t WHERE search_phrase <> '' \
               GROUP BY search_engine_id, client_ip";
    let fused = fused_matches_reference(&ctx, sql).await.expect("Q30");
    assert!(plan_count(fused.as_ref(), DICT_VALUE_GATHERS_METRIC) > 0);
    assert_eq!(plan_count(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC), 0);
}

/// Under a pool too small for Q30's ingest the query is refused with
/// `ResourcesExhausted` and releases every byte, while an ample pool returns
/// DataFusion's rows. A dictionary code past the entries and a gather whose
/// output slices are shorter than its rows are rejected.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn q30_refuses_constrained_pools_and_rejects_invalid_codes() {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};

    use crate::oracle::vortex_engine::dict_eval::DictValueLane;
    use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;

    let files: Vec<_> = (0..3).map(q30_file).collect();
    let sql = "SELECT search_engine_id, client_ip, COUNT(*), SUM(is_refresh) FROM t \
               WHERE search_phrase <> '' GROUP BY search_engine_id, client_ip";
    let tight = setup_vortex_table(&files, 2, Some(4 << 10)).await;
    let refused = fused_matches_reference(&tight, sql)
        .await
        .expect_err("tight pool");
    assert!(
        matches!(refused.find_root(), DataFusionError::ResourcesExhausted(_)),
        "{refused}"
    );
    assert_eq!(tight.runtime_env().memory_pool.reserved(), 0);
    let ample = setup_vortex_table(&files, 2, Some(64 << 20)).await;
    fused_matches_reference(&ample, sql)
        .await
        .expect("ample pool");
    assert_eq!(ample.runtime_env().memory_pool.reserved(), 0);

    let mut vctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let codes = PrimitiveArray::from_iter([0_u8, 3, 1]).into_array();
    let values = PrimitiveArray::from_iter([5_i64, -9, 7]).into_array();
    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let mut window = crate::oracle::fused::memory::FusedReservation::new("dict_values", &pool);
    let lane = DictValueLane::try_open(codes, &[], &values, &mut window, &mut vctx).expect("open");
    let lane = lane.expect("primitive dictionary lane");
    let mut storage = PreparedLaneStorage::new(None);
    let (mut bits, mut valid) = ([0_u64; 3], [false; 3]);
    let invalid = lane.gather_tile(0..3, &[true; 3], &mut storage, (&mut bits, &mut valid));
    assert!(matches!(invalid, Err(DataFusionError::Execution(_))));
    let short = lane.gather_tile(0..3, &[true; 2], &mut storage, (&mut bits, &mut valid));
    assert!(matches!(short, Err(DataFusionError::Internal(_))));
}
