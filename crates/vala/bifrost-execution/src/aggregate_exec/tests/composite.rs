//! Composite group key tests: packed fixed columns plus several string keys,
//! including `CASE` keys over integer predicates.

use std::sync::Arc;

use arrow::array::{
    Array as _, ArrayRef, AsArray as _, Date32Array, Int16Array, Int32Array, Int64Array,
    RecordBatch, StringArray,
};
use arrow::compute::concat_batches;
use arrow::datatypes::{DataType, Field, Int64Type, Schema, SchemaRef};
use datafusion::common::test_util::batches_to_sort_string;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileGroup;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{FairSpillPool, GreedyMemoryPool, MemoryPool};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan as _, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use vortex_datafusion::VortexSource;

use super::support::{
    TestVortexProvider, assert_ordered_typed_eq, collect_native_and_baseline, find_vortex_agg,
    metric, setup_vortex_table,
};
use crate::aggregate_exec::execution::choose_result_form;
use crate::aggregate_exec::ingest::COMPOSITE_KEY_ROWS_METRIC;
use crate::aggregate_exec::{AdmittedAggregate, VortexAggregateExec};
use crate::diagnostics::{
    DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC, HASHES_COMPUTED_METRIC,
    SCANS_BUILT_METRIC,
};
use crate::engine::region::ResultForm;
use crate::fused::fuse_vortex_plans;

/// One `CASE` fixture row: `(search engine, referer, url)`.
type CaseRow = (Option<i16>, Option<&'static str>, Option<&'static str>);

/// Groups by `CASE WHEN se = 0 THEN referer ELSE '' END` and `url`.
const CASE_SQL: &str = "SELECT CASE WHEN se = 0 THEN referer ELSE '' END AS src, url AS dst, \
                        k, COUNT(*) AS c FROM t GROUP BY src, dst, k ORDER BY src, dst";

/// Builds one Vortex file cycling through `rows` for 8,192 rows, long enough
/// that the writer dictionary-encodes both string columns.
///
/// # Panics
///
/// Panics if the batch is malformed.
fn case_file(rows: &[CaseRow]) -> RecordBatch {
    let n = 8_192;
    let col = |pick: fn(&CaseRow) -> Option<&'static str>| -> ArrayRef {
        Arc::new(
            (0..n)
                .map(|r| pick(&rows[r % rows.len()]))
                .collect::<StringArray>(),
        )
    };
    RecordBatch::try_from_iter_with_nullable([
        (
            "k",
            Arc::new(Int32Array::from(vec![7; n])) as ArrayRef,
            false,
        ),
        (
            "se",
            Arc::new(
                (0..n)
                    .map(|r| rows[r % rows.len()].0)
                    .collect::<Int16Array>(),
            ) as ArrayRef,
            true,
        ),
        ("referer", col(|r| r.1), true),
        ("url", col(|r| r.2), true),
    ])
    .expect("case file")
}

/// Returns `(src, dst, count)` for every row of a [`CASE_SQL`] result.
///
/// # Panics
///
/// Panics if a column has an unexpected type.
fn case_groups(rows: &RecordBatch) -> Vec<(Option<String>, Option<String>, i64)> {
    let text = |i: usize| arrow::compute::cast(rows.column(i), &DataType::Utf8).expect("utf8");
    let (src, dst) = (text(0), text(1));
    let (src, dst) = (src.as_string::<i32>(), dst.as_string::<i32>());
    let counts = rows.column(3).as_primitive::<Int64Type>();
    (0..rows.num_rows())
        .map(|r| {
            let at = |a: &StringArray| a.is_valid(r).then(|| a.value(r).to_owned());
            (at(src), at(dst), counts.value(r))
        })
        .collect()
}

const URL: Option<&str> = Some("https://dst.example.com/a/long/enough/page");
const REFERER: Option<&str> = Some("https://ref.example.com/a/long/enough/page");

/// The empty literal of an untaken `CASE`, a dictionary entry holding `''`, and
/// a second file's `''` under a different code are one group.
#[tokio::test]
async fn conditional_literal_and_dictionary_empty_share_identity() {
    let files = [
        case_file(&[
            (Some(0), Some(""), URL),
            (Some(1), REFERER, URL),
            (Some(0), REFERER, URL),
            (None, REFERER, URL),
        ]),
        case_file(&[(Some(0), REFERER, URL), (Some(0), Some(""), URL)]),
    ];
    let ctx = setup_vortex_table(&files, 2, None).await;
    let (plan, actual, expected) = collect_native_and_baseline(&ctx, CASE_SQL).await;
    assert_ordered_typed_eq(&actual, &expected, "literal identity");
    let owned = |s: Option<&str>| s.map(str::to_owned);
    assert_eq!(
        case_groups(&actual),
        vec![
            (owned(Some("")), owned(URL), 3 * 2_048 + 4_096),
            (owned(REFERER), owned(URL), 2_048 + 4_096),
        ]
    );
    let agg = find_vortex_agg(&plan).expect("native");
    assert!(
        metric(agg, DICT_SLICES_MATERIALIZED_METRIC) > 0,
        "string keys arrive as dictionaries"
    );
    assert_eq!(metric(agg, COMPOSITE_KEY_ROWS_METRIC), 16_384);
}

/// A selected NULL, a dictionary `''`, and the `''` literal: NULL is its own
/// group on either string key and never merges with empty text.
#[tokio::test]
async fn conditional_null_and_empty_have_distinct_key_images() {
    let file = case_file(&[
        (Some(0), None, URL),
        (Some(0), Some(""), URL),
        (Some(1), None, URL),
        (Some(0), None, None),
        (Some(0), None, Some("")),
        (Some(0), Some(""), None),
        (Some(1), None, Some("")),
        (Some(1), REFERER, None),
    ]);
    let ctx = setup_vortex_table(&[file], 2, None).await;
    let (_, actual, expected) = collect_native_and_baseline(&ctx, CASE_SQL).await;
    assert_ordered_typed_eq(&actual, &expected, "null identity");
    let mut groups = case_groups(&actual);
    groups.sort();
    let row = |src: Option<&str>, dst: Option<&str>, n: i64| {
        (src.map(str::to_owned), dst.map(str::to_owned), n * 1_024)
    };
    assert_eq!(
        groups,
        vec![
            row(None, None, 1),
            row(None, Some(""), 1),
            row(None, URL, 1),
            row(Some(""), None, 2),
            row(Some(""), Some(""), 1),
            row(Some(""), URL, 2),
        ]
    );
}

/// Two composite images whose hashes agree in every bit a table or partition
/// router can use stay separate groups through `T1`, its block store, and the owner fold.
#[tokio::test]
async fn routing_collision_compares_complete_composite_image() {
    use crate::engine::probe::hash_fixed;
    use crate::fused::test_support::fold_records_through_t1_and_owner;

    let ctx = setup_vortex_table(&[case_file(&[(Some(0), REFERER, URL)])], 1, None).await;
    let (native, _, _) = collect_native_and_baseline(&ctx, CASE_SQL).await;
    let agg = find_vortex_agg(&native).expect("native");
    let AdmittedAggregate::Records(plan) = agg.admitted() else {
        panic!("composite keys use the record engine");
    };
    let desc = &plan.record;
    assert_eq!(
        desc.key_words, 6,
        "packed k, two fingerprints, one null word"
    );

    // Images differ only in the second string's fingerprint; the birthday
    // search finds a pair sharing the hash's outer 16 bits on each side.
    let image = |i: u64| [7, 11, 13, i, 17, 0_u64];
    let mut seen = std::collections::HashMap::new();
    let (a, b) = (0_u64..2_000_000)
        .find_map(|i| {
            let hash = hash_fixed::<6>(&image(i)).bits();
            let edges = (hash >> 48, hash & 0xffff);
            seen.insert(edges, i).map(|prior| (image(prior), image(i)))
        })
        .expect("a colliding pair exists");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let count_off = desc.slots[plan.agg_slot_indices[0]].offset;
    assert_eq!(count_off, desc.slots[0].offset);
    let records: Vec<_> = [a, b, a, a, b]
        .iter()
        .map(|key| {
            let mut rec = vec![0_u64; desc.words()];
            rec[..6].copy_from_slice(key);
            rec[count_off] = 1;
            rec
        })
        .collect();
    let (stored, owned) = fold_records_through_t1_and_owner(desc, &records, &pool);
    let owned: std::collections::BTreeMap<_, _> = owned
        .into_iter()
        .map(|(key, rec)| (key, rec[count_off]))
        .collect();
    let expected = std::collections::BTreeMap::from([(a.to_vec(), 3), (b.to_vec(), 2)]);
    assert_eq!(stored, expected, "T1 merged two complete images");
    assert_eq!(owned, expected, "the owner merged two complete images");
}

/// Two fixed keys and two strings with every supported numeric aggregate run on
/// the native producer, and owners fold groups split across files and workers.
/// Both strings use the same local codes, so each output column must come from
/// its own representative.
#[tokio::test]
async fn mixed_fixed_and_multiple_strings_use_native_tile_and_owner_fold() {
    let rows = 6_000;
    let file = |shift: usize| {
        let text = |tag: &str| -> ArrayRef {
            Arc::new(
                (0..rows)
                    .map(|r| {
                        let v = (r + shift) % 12;
                        (v != 5).then(|| format!("{tag}-value-with-a-long-shared-prefix-{v}"))
                    })
                    .collect::<StringArray>(),
            )
        };
        RecordBatch::try_from_iter_with_nullable([
            (
                "a",
                Arc::new(
                    (0..rows)
                        .zip((0..3).cycle())
                        .map(|(r, a)| (r % 5 != 0).then_some(a))
                        .collect::<Int32Array>(),
                ) as ArrayRef,
                true,
            ),
            (
                "b",
                Arc::new(Int64Array::from_iter_values((0..2).cycle().take(rows))) as ArrayRef,
                true,
            ),
            ("s1", text("first"), true),
            ("s2", text("second"), true),
            (
                "v",
                Arc::new(
                    (0..rows)
                        .zip(0..)
                        .map(|(r, v)| (r % 7 != 0).then_some(v))
                        .collect::<Int64Array>(),
                ) as ArrayRef,
                true,
            ),
        ])
        .expect("file")
    };
    let ctx = setup_vortex_table(&[file(0), file(1), file(2)], 2, None).await;
    let (plan, actual, expected) = collect_native_and_baseline(
        &ctx,
        "SELECT s2, a, s1, b, COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v), AVG(v) FROM t \
         GROUP BY s2, a, s1, b ORDER BY s2, a, s1, b",
    )
    .await;
    assert_ordered_typed_eq(&actual, &expected, "mixed keys");
    let agg = find_vortex_agg(&plan).expect("native");
    assert_eq!(metric(agg, COMPOSITE_KEY_ROWS_METRIC), 3 * rows);
    assert!(
        metric(agg, HASHES_COMPUTED_METRIC) > actual.num_rows(),
        "groups reach the owners more than once"
    );
    drop((actual, expected));
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Builds File 1 for the Q39 composite-dict test: low-cardinality dict-friendly
/// strings with `NULL`s, empty strings, and `NULL` `CASE` predicates.
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn build_mixed_q39_batch1(schema: &SchemaRef) -> RecordBatch {
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int16Array::from(vec![
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(2),
                Some(2),
                Some(2),
                Some(3),
                Some(3),
                None,
                None,
                Some(1),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(0),
                Some(0),
                None, // NULL predicate -> must take ELSE ''
                Some(5),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                None, // NULL predicate -> must take ELSE ''
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://ref.example.com/a/very/long/path"),
                Some(""),
                Some("https://ignored-because-null-pred.example.com/x"),
                Some("https://ignored-because-false-pred.example.com/y"),
                None,
                Some("https://ignored-because-null-adv.example.com/z"),
                Some("https://ref.example.com/a/very/long/path"),
                Some("https://ref.example.com/b/tie"),
                Some("https://ref.example.com/c/tie"),
                Some(""),
                None,
                Some("https://ref.example.com/a/very/long/path"),
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some(""),
                Some(""),
                None,
                Some("https://dst.example.com/tie/1"),
                Some("https://dst.example.com/tie/2"),
                Some(""),
                None,
                Some("https://dst.example.com/page/one/long"),
            ])),
        ],
    )
    .expect("batch1")
}

/// Builds File 2 for the Q39 composite-dict test: higher-cardinality strings
/// mixing overlapping strings from File 1 with unique strings.
///
/// # Panics
///
/// Panics if [`RecordBatch`] construction fails.
fn build_mixed_q39_batch2(schema: &SchemaRef) -> RecordBatch {
    let mut ts2 = Vec::with_capacity(48);
    let mut se2 = Vec::with_capacity(48);
    let mut ae2 = Vec::with_capacity(48);
    let mut ref2: Vec<Option<String>> = Vec::with_capacity(48);
    let mut url2: Vec<Option<String>> = Vec::with_capacity(48);
    for i in 0..48i16 {
        ts2.push(Some(if i % 4 == 0 { 1 } else { i % 7 }));
        se2.push(Some(i16::from(i % 3 != 0)));
        ae2.push(Some(0));
        if i % 4 == 0 {
            ref2.push(Some("https://ref.example.com/a/very/long/path".to_owned()));
            url2.push(Some("https://dst.example.com/page/one/long".to_owned()));
        } else {
            ref2.push(Some(format!(
                "https://unique-ref-{i:03}.example.net/segment/{i}"
            )));
            url2.push(Some(format!(
                "https://unique-dst-{i:03}.example.net/target/{i}"
            )));
        }
    }
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int16Array::from(ts2)),
            Arc::new(Int16Array::from(se2)),
            Arc::new(Int16Array::from(ae2)),
            Arc::new(StringArray::from(ref2)),
            Arc::new(StringArray::from(url2)),
        ],
    )
    .expect("batch2")
}

/// Asserts that `sql` executes natively with DataFusion's exact row multiset.
///
/// # Panics
///
/// Panics if the query declines or any row differs.
async fn assert_native_multiset(ctx: &SessionContext, sql: &str) {
    let (_, actual, expected) = collect_native_and_baseline(ctx, sql).await;
    assert_eq!(
        batches_to_sort_string(&[actual]),
        batches_to_sort_string(&[expected]),
        "{sql}"
    );
}

/// Conditional keys over nullable predicates, across a dictionary-encoded and a
/// high-cardinality file: secondary ordering with an offset, bounded count
/// selection with ties, and `ELSE ''` versus `ELSE NULL`.
#[tokio::test]
async fn composite_dict_q39_case_null_predicates_offset_ties_and_mixed_encodings() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("trafic_source_id", DataType::Int16, true),
        Field::new("search_engine_id", DataType::Int16, true),
        Field::new("adv_engine_id", DataType::Int16, true),
        Field::new("referer", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
    ]));
    let files = [
        build_mixed_q39_batch1(&schema),
        build_mixed_q39_batch2(&schema),
    ];
    let ctx = setup_vortex_table(&files, 2, None).await;
    let grouped = |order: &str| {
        format!(
            "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
             CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
             url AS dst, COUNT(*) AS page_views FROM t \
             GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst {order}"
        )
    };
    let tie_broken = "ORDER BY page_views DESC, trafic_source_id, src, dst LIMIT 5 OFFSET 2";
    assert_native_multiset(&ctx, &grouped(tie_broken)).await;

    let bounded = grouped("ORDER BY page_views DESC LIMIT 3");
    let (plan, actual, expected) = collect_native_and_baseline(&ctx, &bounded).await;
    let agg = find_vortex_agg(&plan).expect("native");
    assert_eq!(agg.spec.top_k.as_ref().map(|t| t.limit), Some(3));
    assert_eq!(actual.column(5), expected.column(5), "tied counts agree");

    for else_value in ["''", "NULL"] {
        for predicate in [
            "search_engine_id = 0 AND adv_engine_id = 0",
            "search_engine_id = 0 OR adv_engine_id = 5",
            "NOT (search_engine_id > 0)",
        ] {
            let sql = format!(
                "SELECT trafic_source_id, CASE WHEN ({predicate}) THEN referer \
                 ELSE {else_value} END AS src, url AS dst, COUNT(*) AS c \
                 FROM t GROUP BY trafic_source_id, src, dst"
            );
            assert_native_multiset(&ctx, &sql).await;
        }
    }
}

/// A pool too small for the composite route fails with `ResourcesExhausted` and
/// keeps nothing reserved.
#[tokio::test]
async fn composite_dict_tight_pool_oom_releases_all_memory() {
    let n = 2_048;
    let text = |host: &str| -> ArrayRef {
        Arc::new(StringArray::from_iter_values((0..n).map(|i| {
            format!("https://{host}.example.com/item/{i:05}/extra-payload-bytes")
        })))
    };
    let batch = RecordBatch::try_from_iter([
        (
            "k1",
            Arc::new(Int32Array::from_iter_values(0..n)) as ArrayRef,
        ),
        ("s1", text("s1")),
        ("s2", text("s2")),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, Some(8 * 1024)).await;
    let sql = "SELECT k1, s1, s2, COUNT(*) FROM t GROUP BY k1, s1, s2";
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let native = fuse_vortex_plans(plan);
    assert!(
        find_vortex_agg(&native).is_some(),
        "the native route is under test"
    );
    let res = collect(native, ctx.task_ctx()).await;
    assert!(
        matches!(&res, Err(e) if matches!(e.find_root(), DataFusionError::ResourcesExhausted(_))),
        "an 8 KiB pool must refuse, got: {res:?}"
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Builds the interleaved `(group_id, filter_kind)` schedule for the 200,000-row
/// Q39 fixture so every window sees composite CASE and filter coverage.
///
/// # Panics
///
/// Panics if filter-kind conversion or the exact 200,000-row invariant fails.
fn q39_fixture_entries() -> Vec<(usize, u8)> {
    const HIGH_GROUPS: usize = 990;
    const HIGH_COUNT: usize = 190;
    const TAIL_GROUPS: usize = 25;
    const FILTERED_OUT: usize = 9_075;

    let mut entries = Vec::with_capacity(200_000);
    for g in 0..HIGH_GROUPS {
        entries.extend(std::iter::repeat_n((g, 0_u8), HIGH_COUNT));
    }
    for t in 0..TAIL_GROUPS {
        entries.extend(std::iter::repeat_n((HIGH_GROUPS + t, 0_u8), 125 - t));
    }
    for i in 0..FILTERED_OUT {
        let kind = u8::try_from((i % 3) + 1).expect("filter kind fits u8");
        entries.push((i % (HIGH_GROUPS + TAIL_GROUPS), kind));
    }
    assert_eq!(entries.len(), 200_000);
    entries
}

/// Builds a 200,000-row nullable Q39 fixture batch with 1,015 matching groups
/// interleaved across the entire row range so every scheduled window carries
/// composite CASE and filter coverage, with strictly unique counts for ranks
/// `990..1015` so `ORDER BY PageViews DESC LIMIT 10 OFFSET 1000` is tie-free.
///
/// # Panics
///
/// Panics if integer conversions or [`RecordBatch`] construction fail.
fn build_q39_fixture_batch() -> RecordBatch {
    const JULY_START: i32 = 15_887; // 2013-07-01
    const STRIDE: usize = 997;

    let schema = Arc::new(Schema::new(vec![
        Field::new("TraficSourceID", DataType::Int16, true),
        Field::new("SearchEngineID", DataType::Int16, true),
        Field::new("AdvEngineID", DataType::Int16, true),
        Field::new("Referer", DataType::Utf8, true),
        Field::new("URL", DataType::Utf8, true),
        Field::new("CounterID", DataType::Int32, true),
        Field::new("EventDate", DataType::Date32, true),
        Field::new("IsRefresh", DataType::Int16, true),
    ]));
    let entries = q39_fixture_entries();
    let total = entries.len();
    let mut trafic = Vec::with_capacity(total);
    let mut search_engine = Vec::with_capacity(total);
    let mut adv_engine = Vec::with_capacity(total);
    let mut referer: Vec<Option<String>> = Vec::with_capacity(total);
    let mut url: Vec<Option<String>> = Vec::with_capacity(total);
    let mut counter_id = Vec::with_capacity(total);
    let mut event_date = Vec::with_capacity(total);
    let mut is_refresh = Vec::with_capacity(total);

    for slot in 0..total {
        let (g, filter_kind) = entries[(slot * STRIDE) % total];
        trafic.push(Some(i16::try_from(g).expect("group fits i16")));
        let (se, ae, rf, dst) = match g % 5 {
            0 => (
                Some(0),
                Some(0),
                Some(format!("https://ref.example/{g}")),
                Some(format!("https://dst.example/{g}")),
            ),
            1 => (
                Some(0),
                Some(0),
                None,
                Some(format!("https://dst.example/{g}")),
            ),
            2 => (
                Some(1),
                Some(0),
                Some(format!("https://ignored.example/{g}")),
                Some(format!("https://dst.example/{g}")),
            ),
            3 => (
                None,
                Some(0),
                Some(format!("https://nullcond.example/{g}")),
                Some(format!("https://dst.example/{g}")),
            ),
            _ => (
                Some(0),
                Some(0),
                Some(format!("https://ref.example/{g}")),
                None,
            ),
        };
        search_engine.push(se);
        adv_engine.push(ae);
        referer.push(rf);
        url.push(dst);
        let (cid, day_off, ref_flag) = match filter_kind {
            0 => (62, i32::try_from(slot % 31).expect("day"), 0),
            1 => (99, 0, 0),
            2 => (62, 31, 0),
            _ => (62, 0, 1),
        };
        counter_id.push(Some(cid));
        event_date.push(Some(JULY_START + day_off));
        is_refresh.push(Some(ref_flag));
    }

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int16Array::from(trafic)),
            Arc::new(Int16Array::from(search_engine)),
            Arc::new(Int16Array::from(adv_engine)),
            Arc::new(StringArray::from(referer)),
            Arc::new(StringArray::from(url)),
            Arc::new(Int32Array::from(counter_id)),
            Arc::new(Date32Array::from(event_date)),
            Arc::new(Int16Array::from(is_refresh)),
        ],
    )
    .expect("q39 batch")
}

/// Asserts retained-cursor lifecycle counters, plan metrics, and pool
/// settlement for one Q39 execution.
///
/// # Panics
///
/// Panics if any construction, advance, rebind, metric, or leak invariant fails.
fn assert_q39_cursor_counters(
    target_partitions: usize,
    agg: &VortexAggregateExec,
    before: crate::vortex_scan::ScanLifecycleSnapshot,
    after: crate::vortex_scan::ScanLifecycleSnapshot,
    pool: &Arc<dyn MemoryPool>,
) {
    let stream_creations = after.stream_creations - before.stream_creations;
    let in_place_advances = after.in_place_advances - before.in_place_advances;
    let resident_rebinds = after.resident_rebinds - before.resident_rebinds;
    let range_schedulings = after.range_schedulings - before.range_schedulings;
    let metrics = agg.metrics().expect("agg metrics");
    let files_opened = metrics
        .sum_by_name(FILES_OPENED_METRIC)
        .expect("files_opened metric")
        .as_usize();
    let scans_built = metrics
        .sum_by_name(SCANS_BUILT_METRIC)
        .expect("scans_built metric")
        .as_usize();
    let file_groups = agg.file_scan_config().file_groups.len();
    let max_runs = (target_partitions * file_groups) as u64;
    let diag = format!(
        "target_partitions={target_partitions} range_schedulings={range_schedulings} \
         stream_creations={stream_creations} in_place_advances={in_place_advances} \
         resident_rebinds={resident_rebinds} files_opened={files_opened} \
         scans_built={scans_built} reader_creations={} source_creations={} \
         validated_file_creations={}",
        after.reader_creations - before.reader_creations,
        after.source_creations - before.source_creations,
        after.validated_file_creations - before.validated_file_creations,
    );

    assert_eq!(
        stream_creations, files_opened as u64,
        "expected 1 reader construction per worker/file run: {diag}"
    );
    assert!(
        stream_creations <= max_runs,
        "too many reader constructions (max {max_runs} for {file_groups} groups): {diag}"
    );
    if target_partitions == 1 {
        assert_eq!(range_schedulings, 1, "single-worker unsplit window: {diag}");
        assert_eq!(in_place_advances, 0, "{diag}");
    } else {
        assert!(range_schedulings >= 4, "expected multi-window scan: {diag}");
        assert!(in_place_advances > 0, "expected in-place advances: {diag}");
    }
    assert_eq!(resident_rebinds, 0, "expected 0 resident rebinds: {diag}");
    assert_eq!(
        range_schedulings,
        stream_creations + in_place_advances,
        "every window must construct once or advance in place: {diag}"
    );
    assert_eq!(
        scans_built as u64, stream_creations,
        "scans_built must match reader constructions: {diag}"
    );
    assert_eq!(after.live_ownership_count(), 0, "no leaked pins: {diag}");
    assert_eq!(pool.reserved(), 0, "pool must settle to 0: {diag}");
}

/// Executes one Q39 SQL query on DataFusion and natively, asserting ordered
/// typed parity, native composite key production for every matched row, owner
/// folding of every group, retained cursor reuse, and full pool settlement.
///
/// `owner_bound` is the bounded owner selector the plan must compile, if any;
/// each output partition then renders at most that many of the 1,015 groups.
///
/// # Panics
///
/// Panics if planning, execution, parity, route, counter, or pool checks fail.
async fn assert_q39_query(
    ctx: &SessionContext,
    pool: &Arc<dyn MemoryPool>,
    counters: &crate::vortex_scan::ScanLifecycleCounters,
    sql: &str,
    (label, expected_rows): (&str, usize),
    owner_bound: Option<usize>,
) -> RecordBatch {
    let target_partitions = ctx.copied_config().target_partitions();
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let baseline = concat_batches(&baseline[0].schema(), &baseline).expect("concat");

    let before = counters.snapshot();
    let frame = ctx.sql(sql).await.expect("sql");
    let native = fuse_vortex_plans(frame.create_physical_plan().await.expect("plan"));
    let rows = collect(Arc::clone(&native), ctx.task_ctx())
        .await
        .expect("native collect");
    let after = counters.snapshot();
    let result = concat_batches(&rows[0].schema(), &rows).expect("concat");
    drop(rows);

    assert_ordered_typed_eq(&result, &baseline, label);
    assert_eq!(result.num_rows(), expected_rows, "{label}: expected rows");
    let agg = find_vortex_agg(&native).expect("Q39 executes natively");
    let AdmittedAggregate::Records(plan) = agg.admitted() else {
        panic!("{label}: composite keys use the record engine");
    };
    assert_eq!(
        metric(agg, COMPOSITE_KEY_ROWS_METRIC),
        190_925,
        "{label}: the composite producer keys every matched row"
    );
    assert!(
        metric(agg, HASHES_COMPUTED_METRIC) >= 1_015,
        "{label}: records reach T1"
    );
    let form = choose_result_form(&agg.spec, &plan.agg_slot_indices, usize::MAX);
    let rendered = agg
        .metrics()
        .and_then(|m| m.output_rows())
        .expect("output rows");
    if let Some(bound) = owner_bound {
        assert!(
            matches!(form, ResultForm::CountTopK { k, .. } if k == bound),
            "{label}: owners select by count within {bound}"
        );
        assert!(
            rendered <= bound * target_partitions,
            "{label}: {rendered} rows rendered"
        );
        if target_partitions == 1 {
            assert_eq!(
                rendered, bound,
                "{label}: one owner renders exactly its bound"
            );
        }
    } else {
        assert!(matches!(form, ResultForm::Runs), "{label}: complete groups");
        assert_eq!(rendered, 1_015, "{label}: owners fold every group once");
    }
    assert_q39_cursor_counters(target_partitions, agg, before, after, pool);
    result
}

/// Asserts both paginated (`OFFSET 1000 LIMIT 10`, owner bound 1,010) and full unpaginated
/// (`1,015` groups, `190,925` matched rows) Q39 executions for one
/// `target_partitions` configuration.
///
/// # Panics
///
/// Panics if row parity, `NULL` vs `""` validity, total counts, route
/// selection, lifecycle counts, or pool release fail.
async fn assert_q39_cursor_run(
    target_partitions: usize,
    provider: Arc<TestVortexProvider>,
    store: &Arc<dyn ObjectStore>,
    counters: &crate::vortex_scan::ScanLifecycleCounters,
) {
    use arrow::array::{Array as _, AsArray as _};
    use arrow::datatypes::Int64Type;

    const PAGED_SQL: &str = r#"
        SELECT "TraficSourceID", "SearchEngineID", "AdvEngineID",
               CASE WHEN ("SearchEngineID" = 0 AND "AdvEngineID" = 0) THEN "Referer" ELSE '' END AS Src,
               "URL" AS Dst,
               COUNT(*) AS PageViews
        FROM hits
        WHERE "CounterID" = 62
          AND "EventDate" >= '2013-07-01'
          AND "EventDate" <= '2013-07-31'
          AND "IsRefresh" = 0
        GROUP BY "TraficSourceID", "SearchEngineID", "AdvEngineID", Src, Dst
        ORDER BY PageViews DESC
        LIMIT 10 OFFSET 1000
    "#;
    const FULL_SQL: &str = r#"
        SELECT "TraficSourceID", "SearchEngineID", "AdvEngineID",
               CASE WHEN ("SearchEngineID" = 0 AND "AdvEngineID" = 0) THEN "Referer" ELSE '' END AS Src,
               "URL" AS Dst,
               COUNT(*) AS PageViews
        FROM hits
        WHERE "CounterID" = 62
          AND "EventDate" >= '2013-07-01'
          AND "EventDate" <= '2013-07-31'
          AND "IsRefresh" = 0
        GROUP BY "TraficSourceID", "SearchEngineID", "AdvEngineID", Src, Dst
        ORDER BY PageViews DESC, "TraficSourceID", "SearchEngineID", "AdvEngineID", Src, Dst
    "#;

    let pool: Arc<dyn MemoryPool> = Arc::new(FairSpillPool::new(256 * 1024 * 1024));
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(provider.object_store_url.as_ref(), Arc::clone(store));
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(target_partitions),
        runtime,
    );
    ctx.register_table("hits", provider).expect("register hits");

    let paged = assert_q39_query(
        &ctx,
        &pool,
        counters,
        PAGED_SQL,
        (&format!("q39_paged_tp{target_partitions}"), 10),
        Some(1_010),
    )
    .await;
    let src_col = arrow::compute::cast(paged.column(3), &DataType::Utf8).expect("cast src");
    let src_arr = src_col.as_string::<i32>();
    let observed_src: Vec<Option<&str>> = (0..10)
        .map(|r| src_arr.is_valid(r).then(|| src_arr.value(r)))
        .collect();
    assert!(
        observed_src.contains(&None),
        "NULL Src missing: {observed_src:?}"
    );
    assert!(
        observed_src.contains(&Some("")),
        "empty-string Src missing: {observed_src:?}"
    );
    assert!(
        observed_src
            .iter()
            .any(|s| s.is_some_and(|v| v.starts_with("https://ref.example/"))),
        "Referer Src missing: {observed_src:?}"
    );
    drop(paged);

    let full = assert_q39_query(
        &ctx,
        &pool,
        counters,
        FULL_SQL,
        (&format!("q39_full_tp{target_partitions}"), 1_015),
        None,
    )
    .await;
    let total_views: i64 = full
        .column(5)
        .as_primitive::<Int64Type>()
        .iter()
        .flatten()
        .sum();
    assert_eq!(total_views, 190_925, "all matched rows must be preserved");
}

/// Runs Q39 through the native composite producer and owner fold over a
/// sealed multi-window warehouse Vortex file, asserting retained
/// [`crate::vortex_scan::WorkerScanCursor`] reuse (1 reader construction per
/// compatible worker/file run, positive in-place advances, zero rebinds,
/// zero leaked live ownership or pool bytes) and ordered typed row parity.
///
/// # Panics
///
/// Panics if planning, execution, row parity, lifecycle counters, or memory
/// settlement assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q39_composite_case_retained_cursor_100m() {
    use crate::test_fixtures::{FIXTURE_TENANT, warehouse_objects};
    use crate::vortex::tests::write_sealed;
    use crate::vortex_scan::{scan_lifecycle_counters, vortex_source_with_options};
    use datafusion::common::stats::Precision;

    let batch = build_q39_fixture_batch();
    let total_rows = batch.num_rows();
    let schema = batch.schema();
    let dir = tempfile::tempdir().expect("tempdir");
    let warehouse = warehouse_objects(dir.path());
    let store = Arc::clone(warehouse.storage().objects());
    let path = ObjectPath::from("tenant/q39-hits.vortex");
    let raw = write_sealed(&batch, &[], *FIXTURE_TENANT);
    store
        .put(&path, bytes::Bytes::from(raw).into())
        .await
        .expect("put sealed q39 file");
    let meta = store.head(&path).await.expect("head q39 file");
    let mut stats = datafusion::common::Statistics::new_unknown(&schema);
    stats.num_rows = Precision::Exact(total_rows);
    let mut part = PartitionedFile::from(meta).with_statistics(Arc::new(stats));
    part.extensions.insert(
        vortex_datafusion::VortexAccessPlan::default().with_row_range(0..(total_rows as u64)),
    );

    let objects = crate::hot_files::HotObjects::Warehouse(warehouse);
    let file_source = vortex_source_with_options(&objects, *FIXTURE_TENANT, &schema, true, Some(1));
    let vortex_source = Arc::new(
        file_source
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone(),
    );
    let counters = scan_lifecycle_counters(&vortex_source).expect("lifecycle counters");
    let url = ObjectStoreUrl::local_filesystem();
    let session = vortex_source.vortex_session().clone();

    for target_partitions in [1usize, 2usize] {
        let provider = Arc::new(TestVortexProvider {
            schema: Arc::clone(&schema),
            object_store_url: url.clone(),
            file_groups: vec![FileGroup::new(vec![part.clone()])],
            session: session.clone(),
            source: Some(Arc::clone(&vortex_source)),
        });
        assert_q39_cursor_run(target_partitions, provider, &store, &counters).await;
    }
}

/// Counts, signed sums, averages, `HAVING`, and an ordered window over two
/// strings and a fixed key match DataFusion on one and two partitions, and a
/// tight pool refuses without a leftover charge.
#[tokio::test]
async fn composite_multiagg_100m_rows_single_probe_exact_merge() {
    let rows = 8_192_i64 * 7;
    let batch = RecordBatch::try_from_iter_with_nullable([
        (
            "k",
            Arc::new(Int32Array::from_iter_values(
                (0..rows).map(|i| ((i / 8) % 7) as i32),
            )) as ArrayRef,
            false,
        ),
        (
            "s1",
            Arc::new(StringArray::from_iter((0..rows).map(|i| {
                let g = (i / 8) % 211;
                (g % 23 != 0).then(|| format!("https://s1.example.com/{}/path-segment", g % 31))
            }))),
            true,
        ),
        (
            "s2",
            Arc::new(StringArray::from_iter_values((0..rows).map(|i| {
                format!("https://s2.example.com/{}/path-segment", i / 8 * 7 % 53)
            }))),
            false,
        ),
        (
            "v",
            Arc::new(arrow::array::Int64Array::from_iter_values(
                (0..rows).map(|i| i % 1_000 - 500),
            )),
            false,
        ),
    ])
    .expect("batch");
    let grouped = "SELECT k, s1, s2, COUNT(*) AS c, SUM(v) AS s, AVG(v) AS a \
                   FROM t GROUP BY k, s1, s2";
    for partitions in [1, 2] {
        let ctx =
            setup_vortex_table(std::slice::from_ref(&batch), partitions, Some(64 << 20)).await;
        for tail in [
            "HAVING COUNT(*) > 8 ORDER BY s DESC, c DESC, k, s1, s2 LIMIT 15",
            "ORDER BY k, s1, s2",
        ] {
            super::support::assert_native_parity(&ctx, &format!("{grouped} {tail}")).await;
        }
    }
    let ctx = setup_vortex_table(&[batch], 2, Some(8 * 1024)).await;
    super::support::assert_native_refusal(&ctx, grouped).await;
}

/// One text reached through a repeated dictionary entry, another file's
/// dictionary, and the `''` literal is one group; `NULL` and `''` stay apart.
#[tokio::test]
async fn dict_handle_cross_slot_constant_uniqueness_and_forced_hash_collision() {
    use crate::storage::dictionary::key::FingerprintKeys;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;
    use crate::vortex_scan::prepared_lanes::dict::open_prepared_dict_lane_and_part;
    use vortex::VortexSessionDefault as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};

    let first = case_file(&[
        (Some(0), Some(""), URL),
        (Some(0), REFERER, URL),
        (Some(1), URL, URL),
    ]);
    let second = case_file(&[
        (Some(0), URL, REFERER),
        (Some(0), REFERER, URL),
        (Some(0), None, URL),
    ]);
    let ctx = setup_vortex_table(&[first, second], 2, None).await;
    let (_, actual, expected) = collect_native_and_baseline(&ctx, CASE_SQL).await;
    assert_ordered_typed_eq(&actual, &expected, "cross-dictionary identity");
    let groups = case_groups(&actual);
    let shared = groups
        .iter()
        .filter(|g| g.0.as_deref() == REFERER && g.1.as_deref() == URL)
        .collect::<Vec<_>>();
    assert_eq!(shared.len(), 1, "one group for one text: {groups:?}");

    // Repeated entries of one dictionary carry one identity.
    let session = vortex::session::VortexSession::default();
    let values = VarBinViewArray::from_iter_str(["", "shared", "alpha", "shared"]).into_array();
    let dict = DictArray::try_new(
        PrimitiveArray::from_iter([0_u32, 1, 2, 3]).into_array(),
        values,
    )
    .expect("dictionary")
    .into_array();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (mut lane, part, _) = open_prepared_dict_lane_and_part(
        &dict,
        &[],
        FingerprintKeys::process(),
        &pool,
        &tokio_util::sync::CancellationToken::new(),
        &mut session.create_execution_ctx(),
    )
    .expect("open")
    .expect("prepared lane");
    let _ = &mut lane;
    let keys = FingerprintKeys::process();
    let print = |code| {
        part.with_resolved_bytes(code, |bytes| Ok(keys.fingerprint(bytes)))
            .expect("entry")
    };
    assert_eq!(print(1), print(3));
    assert_ne!(print(0), print(1));
    assert_ne!(print(1), print(2));
    drop((lane, part, PreparedLaneStorage::new_unpooled()));
    assert_eq!(pool.reserved(), 0);
}

/// Opening a dictionary charges its identities until the lane drops, a pool
/// too small for them refuses, and a cancelled query stops without a charge.
#[tokio::test]
async fn dict_handle_uncached_hash_ownership_oom_and_cancellation() {
    use crate::storage::dictionary::key::FingerprintKeys;
    use crate::vortex_scan::prepared_lanes::dict::open_prepared_dict_lane_and_part;
    use tokio_util::sync::CancellationToken;
    use vortex::VortexSessionDefault as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};

    let session = vortex::session::VortexSession::default();
    let entries: Vec<String> = (0..256)
        .map(|i| format!("https://uncached.example.org/entry/{i:04}/payload"))
        .collect();
    let dict = DictArray::try_new(
        PrimitiveArray::from_iter(0..256_u32).into_array(),
        VarBinViewArray::from_iter_str(entries.iter().map(String::as_str)).into_array(),
    )
    .expect("dictionary")
    .into_array();
    let open = |pool: &Arc<dyn MemoryPool>, cancel: &CancellationToken| {
        open_prepared_dict_lane_and_part(
            &dict,
            &[],
            FingerprintKeys::process(),
            pool,
            cancel,
            &mut session.create_execution_ctx(),
        )
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let opened = open(&pool, &CancellationToken::new())
        .expect("open")
        .expect("lane");
    assert!(
        pool.reserved() >= 256 * 16,
        "every 128-bit identity is charged"
    );
    drop(opened);
    assert_eq!(pool.reserved(), 0);

    let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
    let err = open(&tiny, &CancellationToken::new())
        .err()
        .expect("refused");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    assert_eq!(tiny.reserved(), 0);

    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(
        open(&pool, &cancel).is_err(),
        "a cancelled query hashes nothing"
    );
    assert_eq!(pool.reserved(), 0);
}

/// A composite key is hashed once per run of equal rows, however many workers
/// share the file.
///
/// # Panics
///
/// Panics if a row hashes on its own or a run is not hashed.
#[tokio::test]
async fn composite_runs_hash_once() {
    const RUN: usize = 8;
    const RUNS: usize = 7_168;
    let text = |tag: &str, distinct: usize| -> ArrayRef {
        Arc::new(StringArray::from_iter_values((0..RUNS * RUN).map(|row| {
            format!("https://{tag}.example.com/{}/path", row / RUN % distinct)
        })))
    };
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int64Array::from_iter_values(
                (0..7).flat_map(|k| [k; RUN]).cycle().take(RUNS * RUN),
            )) as ArrayRef,
        ),
        ("s1", text("one", 31)),
        ("s2", text("two", 53)),
    ])
    .expect("batch");
    let sql = "SELECT k, s1, s2, COUNT(*) AS c, SUM(k) AS s FROM t \
               GROUP BY k, s1, s2 ORDER BY k, s1, s2";
    for partitions in [1, 2] {
        let ctx = setup_vortex_table(std::slice::from_ref(&batch), partitions, None).await;
        let (plan, actual, expected) = collect_native_and_baseline(&ctx, sql).await;
        assert_ordered_typed_eq(&actual, &expected, "runs");
        let agg = find_vortex_agg(&plan).expect("native");
        assert_eq!(
            metric(agg, HASHES_COMPUTED_METRIC),
            RUNS,
            "{partitions} partitions"
        );
    }
}
