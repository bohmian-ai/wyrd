//! Grouping and `MIN`/`MAX` over string columns a sealed warehouse file stores
//! without a dictionary, read through the node's whole-column code tables.

use std::ops::Range;
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::compute::cast;
use arrow::datatypes::DataType;
use datafusion::common::stats::Precision;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileSource as _};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::collect;
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use vortex_datafusion::{VortexAccessPlan, VortexSource};

use super::support::{
    TestVortexProvider, assert_native_refusal, assert_ordered_typed_eq, batches_to_sorted_lines,
    collect_native_and_baseline, find_vortex_agg, metric, plan_sql, setup_vortex_table,
};
use crate::diagnostics::GENERIC_DECODE_SPANS_METRIC;
use crate::fused::fuse_vortex_plans;
use crate::fused::test_support::PeakTrackingPool;
use crate::hot_files::HotObjects;
use crate::storage::dictionary::cache::segment_cache_key_for_meta;
use crate::storage::file_cache::{
    CacheStatsSnapshot, ChargedEntry, ColumnDict, ColumnDictKey, ImmutableFileCache,
    TestFlightPause,
};
use crate::test_fixtures::{FIXTURE_TENANT, warehouse_objects};
use crate::vortex::tests::write_sealed;
use crate::vortex_scan::column_dict::COLUMN_DICT_BUILD;
use crate::vortex_scan::vortex_source_with_options;

/// Rows of the standard fixture file: five 8,192-row chunks.
const ROWS: usize = 8_192 * 5;

/// Groups the plain column, counting and summing each group.
const GROUPED: &str =
    "SELECT s, COUNT(*) AS c, SUM(k) AS n FROM t GROUP BY s ORDER BY s NULLS FIRST";

/// Bounds the plain column within each integer key.
const EXTREMA: &str = "SELECT k, MIN(s) AS lo, MAX(s) AS hi FROM t GROUP BY k ORDER BY k";

/// Sealed warehouse files registered as table `t` over the node's caches.
struct SealedTable {
    /// Session whose table `t` scans the files.
    ctx: SessionContext,
    /// Cache the warehouse reads and builds through.
    cache: Arc<ImmutableFileCache>,
    /// Files in table order, one per file group.
    files: Vec<PartitionedFile>,
    /// Source bound to the fixture tenant's warehouse reads.
    source: Arc<VortexSource>,
    /// Directory holding the files.
    _dir: tempfile::TempDir,
}

impl SealedTable {
    /// Seals each batch as one warehouse file and registers them all.
    ///
    /// # Panics
    ///
    /// Panics when a file cannot be written or the session cannot be built.
    async fn new(batches: &[RecordBatch], partitions: usize, pool: Arc<dyn MemoryPool>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let warehouse = warehouse_objects(dir.path());
        let store = Arc::clone(warehouse.storage().objects());
        let cache = warehouse
            .storage()
            .immutable_file_cache()
            .expect("file cache");
        let cache = Arc::clone(cache);
        let schema = batches[0].schema();
        let mut files = Vec::new();
        for (index, batch) in batches.iter().enumerate() {
            let path = ObjectPath::from(format!("tenant/plain-{index}.vortex"));
            let sealed = write_sealed(batch, &[], *FIXTURE_TENANT);
            store
                .put(&path, bytes::Bytes::from(sealed).into())
                .await
                .expect("put");
            let meta = store.head(&path).await.expect("head");
            let mut stats = datafusion::common::Statistics::new_unknown(&schema);
            stats.num_rows = Precision::Exact(batch.num_rows());
            files.push(PartitionedFile::from(meta).with_statistics(Arc::new(stats)));
        }
        let objects = HotObjects::Warehouse(warehouse);
        let source = vortex_source_with_options(&objects, *FIXTURE_TENANT, &schema, true, Some(1));
        let source = source
            .downcast_ref::<VortexSource>()
            .expect("vortex source")
            .clone();
        let runtime = RuntimeEnvBuilder::new().with_memory_pool(pool);
        let runtime = runtime.build_arc().expect("runtime");
        let url = ObjectStoreUrl::local_filesystem();
        runtime.register_object_store(url.as_ref(), store);
        let config = SessionConfig::new().with_target_partitions(partitions);
        let table = Self {
            ctx: SessionContext::new_with_config_rt(config, runtime),
            cache,
            files,
            source: Arc::new(source),
            _dir: dir,
        };
        table.scan(None);
        table
    }

    /// Registers `t` over every file, reading only `rows` of each when given.
    ///
    /// # Panics
    ///
    /// Panics when the table cannot be registered.
    fn scan(&self, rows: Option<Range<u64>>) {
        let group = |file: &PartitionedFile| {
            let mut file = file.clone();
            if let Some(rows) = &rows {
                let plan = VortexAccessPlan::default().with_row_range(rows.clone());
                file.extensions.insert(plan);
            }
            FileGroup::new(vec![file])
        };
        let provider = TestVortexProvider {
            schema: Arc::clone(self.source.table_schema().file_schema()),
            object_store_url: ObjectStoreUrl::local_filesystem(),
            file_groups: self.files.iter().map(group).collect(),
            session: self.source.vortex_session().clone(),
            source: Some(Arc::clone(&self.source)),
        };
        self.ctx.deregister_table("t").expect("deregister");
        self.ctx
            .register_table("t", Arc::new(provider))
            .expect("register");
    }

    /// Runs `sql` natively and on DataFusion, requires equal rows and an
    /// empty query pool afterwards, and returns the spans read as plain values.
    ///
    /// # Panics
    ///
    /// Panics when the plan is not native, rows differ, or a charge remains.
    async fn plain_spans(&self, sql: &str) -> usize {
        let (plan, actual, expected) = collect_native_and_baseline(&self.ctx, sql).await;
        assert_ordered_typed_eq(&actual, &expected, sql);
        let spans = metric(
            find_vortex_agg(&plan).expect("native"),
            GENERIC_DECODE_SPANS_METRIC,
        );
        drop((plan, actual, expected));
        assert_eq!(self.ctx.runtime_env().memory_pool.reserved(), 0, "`{sql}`");
        spans
    }

    /// Counters of the cache class holding dictionaries and code tables.
    fn stats(&self) -> CacheStatsSnapshot {
        self.cache.stats()[2]
    }

    /// The resident table of `column` in file `file`, if any.
    fn table(&self, file: usize, column: u32) -> Option<Arc<ChargedEntry<ColumnDict>>> {
        self.cache.get_column_dict(&ColumnDictKey {
            tenant_id: *FIXTURE_TENANT,
            object: segment_cache_key_for_meta(&self.files[file].object_meta).0,
            column,
        })
    }
}

/// An unbounded-in-practice query pool.
fn roomy() -> Arc<dyn MemoryPool> {
    Arc::new(GreedyMemoryPool::new(256 << 20))
}

/// The plain value of row `row`: nearly unique, so a file keeps no
/// dictionary, with every tenth row repeating row `row - 5`, some rows NULL
/// and some empty.
fn plain_value(row: usize) -> Option<String> {
    let row = if row % 10 == 9 { row - 5 } else { row };
    match row % 97 {
        3 => None,
        7 => Some(String::new()),
        _ => Some(format!("https://example.com/{}/{}", row % 50, row * 7_919)),
    }
}

/// A file of an integer key `k` and the string column `s` stored as `kind`.
///
/// # Panics
///
/// Panics when the batch cannot be built.
fn file_of(values: Vec<Option<String>>, kind: &DataType) -> RecordBatch {
    let keys = Int64Array::from_iter_values((0_i64..).take(values.len()).map(|row| row % 7));
    let strings = cast(&StringArray::from(values), kind).expect("string type");
    let columns = [
        ("k", Arc::new(keys) as ArrayRef, false),
        ("s", strings, true),
    ];
    RecordBatch::try_from_iter_with_nullable(columns).expect("batch")
}

/// The standard plain file over rows `rows`.
fn plain_file(rows: Range<usize>) -> RecordBatch {
    file_of(rows.map(plain_value).collect(), &DataType::Utf8)
}

/// The first query over a plain column builds one ascending table with one
/// fingerprint per distinct value; later grouping and extrema reuse it, and no
/// span is read as plain values.
#[tokio::test]
async fn plain_column_builds_one_table_that_later_queries_reuse() {
    let table = SealedTable::new(&[plain_file(0..ROWS)], 2, roomy()).await;
    let hashed = crate::storage::file_cache::flat_dict_fp128_builds();
    assert_eq!(table.plain_spans(GROUPED).await, 0, "grouping reads codes");
    assert_eq!(table.stats().misses, 1, "one build");

    let entry = table.table(0, 1).expect("whole-column table");
    let dict = entry.value();
    let mut distinct: Vec<String> = (0..ROWS).filter_map(plain_value).collect();
    distinct.sort_unstable();
    distinct.dedup();
    let entries: Vec<&[u8]> = (0_u32..)
        .map_while(|code| dict.flat.get_bytes(code))
        .collect();
    let expected: Vec<&[u8]> = distinct.iter().map(String::as_bytes).collect();
    assert!(entries == expected, "distinct values, strictly ascending");
    assert_eq!(dict.codes.len(), ROWS);
    for (row, &code) in dict.codes.iter().enumerate() {
        let valid = dict.validity.as_ref().is_none_or(|bits| bits.value(row));
        let read = valid.then(|| entries[code as usize]);
        assert_eq!(
            read,
            plain_value(row).as_ref().map(String::as_bytes),
            "row {row}"
        );
    }
    assert_eq!(
        entry.entry_fp128(None).expect("fingerprints").len(),
        distinct.len()
    );

    let computed = "SELECT k, MAX(s) AS hi, SUM(length(s)) AS n FROM t GROUP BY k ORDER BY k";
    for sql in [GROUPED, EXTREMA, computed] {
        assert_eq!(table.plain_spans(sql).await, 0, "`{sql}`");
    }
    assert_eq!(table.stats().misses, 1, "later queries build nothing");
    assert_eq!(
        crate::storage::file_cache::flat_dict_fp128_builds() - hashed,
        1,
        "each distinct value is hashed once"
    );
}

/// Two queries opening one plain column at once share a single build.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_queries_share_one_column_build() {
    let table = SealedTable::new(&[plain_file(0..ROWS)], 1, roomy()).await;
    let pause = TestFlightPause::new();
    table.cache.set_flat_dict_pause(Some(Arc::clone(&pause)));
    let spawn = || {
        let ctx = table.ctx.clone();
        tokio::spawn(async move {
            let plan = fuse_vortex_plans(plan_sql(&ctx, GROUPED).await);
            let rows = collect(Arc::clone(&plan), ctx.task_ctx())
                .await
                .expect("native");
            let agg = find_vortex_agg(&plan).expect("native");
            (metric(agg, GENERIC_DECODE_SPANS_METRIC), rows)
        })
    };
    let queries = [spawn(), spawn()];
    let both = async {
        pause.wait_leader_entered().await;
        pause.wait_for_waiters(1).await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), both)
        .await
        .expect("the second query waits for the first build");
    pause.release();
    table.cache.set_flat_dict_pause(None);
    let [first, second] = queries;
    let (first, second) = (first.await.expect("join"), second.await.expect("join"));
    assert_eq!((first.0, second.0), (0, 0), "both queries read codes");
    assert_eq!(first.1, second.1);
    assert_eq!(table.stats().misses, 1, "one build");
}

/// A table the cache or the query pool refuses costs nothing: rows stay exact
/// through plain values, no entry or charge remains, and a pool too small for
/// the query itself still refuses with its typed error.
#[tokio::test]
async fn refused_table_falls_back_to_plain_values() {
    let table = SealedTable::new(&[plain_file(0..ROWS)], 2, roomy()).await;
    table.cache.set_flat_dicts_cap_for_test(Some(1));
    for sql in [GROUPED, EXTREMA] {
        assert!(
            table.plain_spans(sql).await > 0,
            "`{sql}` reads plain values"
        );
    }
    assert_eq!(table.stats().refusals, 2, "one refused build per query");
    assert_eq!(table.cache.flat_dicts_accounted_bytes(), (0, 0));
    table.cache.set_flat_dicts_cap_for_test(None);

    let refusing = PeakTrackingPool::new(roomy()).with_consumer_cap(COLUMN_DICT_BUILD, 1 << 19);
    let small = SealedTable::new(&[plain_file(0..ROWS)], 2, Arc::new(refusing)).await;
    for sql in [GROUPED, EXTREMA] {
        assert!(
            small.plain_spans(sql).await > 0,
            "`{sql}`: the build exceeds its memory"
        );
    }
    assert!(small.table(0, 1).is_none());
    assert_eq!(small.cache.flat_dicts_accounted_bytes(), (0, 0));

    let tiny = Arc::new(GreedyMemoryPool::new(8 << 10));
    let tiny = SealedTable::new(&[plain_file(0..ROWS)], 1, tiny).await;
    assert_native_refusal(&tiny.ctx, GROUPED).await;
}

/// Dropping a query while it builds a table leaves no entry and no charge,
/// and the next query builds the table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_build_leaves_no_table_and_no_charge() {
    let table = SealedTable::new(&[plain_file(0..ROWS)], 1, roomy()).await;
    let pause = TestFlightPause::new();
    table.cache.set_flat_dict_pause(Some(Arc::clone(&pause)));
    let ctx = table.ctx.clone();
    let query = tokio::spawn(async move {
        let plan = fuse_vortex_plans(plan_sql(&ctx, GROUPED).await);
        collect(plan, ctx.task_ctx()).await
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        pause.wait_leader_entered(),
    )
    .await
    .expect("the query leads a build");
    query.abort();
    assert!(query.await.expect_err("aborted").is_cancelled());
    let pool = Arc::clone(&table.ctx.runtime_env().memory_pool);
    let settled = async {
        while pool.reserved() != 0 || table.cache.flat_dicts_accounted_bytes() != (0, 0) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), settled)
        .await
        .expect("the cancelled build releases every charge");
    assert!(table.table(0, 1).is_none());
    table.cache.set_flat_dict_pause(None);
    assert_eq!(
        table.plain_spans(GROUPED).await,
        0,
        "the next query builds it"
    );
}

/// A scan of some rows builds nothing, because a table needs every row, but
/// reads a table an earlier whole scan left.
#[tokio::test]
async fn pruned_scan_reads_only_a_table_that_already_exists() {
    let table = SealedTable::new(&[plain_file(0..ROWS)], 2, roomy()).await;
    table.scan(Some(8_192..3 * 8_192));
    for sql in [GROUPED, EXTREMA] {
        assert!(
            table.plain_spans(sql).await > 0,
            "`{sql}` reads its own rows only"
        );
    }
    assert_eq!(
        table.stats().misses,
        0,
        "no table is built for part of a file"
    );
    assert!(table.table(0, 1).is_none());

    table.scan(None);
    assert_eq!(table.plain_spans(GROUPED).await, 0);
    table.scan(Some(8_192..3 * 8_192));
    for sql in [GROUPED, EXTREMA] {
        assert_eq!(
            table.plain_spans(sql).await,
            0,
            "`{sql}` slices the whole table"
        );
    }
    assert_eq!(table.stats().misses, 1);

    table.scan(None);
    let filtered = GROUPED.replace(" GROUP", " WHERE k < 3 GROUP");
    let spans = table.plain_spans(&filtered).await;
    assert!(spans > 0, "filtered rows have no known file positions");
}

/// A scan without a tenant-bound file cache cannot name a table, so it reads
/// plain values and returns DataFusion's rows.
#[tokio::test]
async fn scan_without_a_file_cache_reads_plain_values() {
    let ctx = setup_vortex_table(&[plain_file(0..ROWS)], 2, None).await;
    for sql in [GROUPED, EXTREMA] {
        let (plan, actual, expected) = collect_native_and_baseline(&ctx, sql).await;
        assert_ordered_typed_eq(&actual, &expected, sql);
        let agg = find_vortex_agg(&plan).expect("native");
        assert!(metric(agg, GENERIC_DECODE_SPANS_METRIC) > 0, "`{sql}`");
    }
}

/// NULL, empty, tied, and repeated values across files and partitions give
/// DataFusion's rows for every string type, through code tables only.
#[tokio::test]
async fn code_tables_match_datafusion_for_every_string_type() {
    for kind in [
        DataType::Utf8,
        DataType::LargeUtf8,
        DataType::Utf8View,
        DataType::Binary,
    ] {
        // The second file repeats half of the first one's values.
        let files = [plain_file(0..ROWS), plain_file(ROWS / 2..ROWS * 3 / 2)];
        let files = files.map(|file| {
            let column = file.column(1);
            let values = arrow::array::AsArray::as_string::<i32>(column.as_ref());
            file_of(values.iter().map(|v| v.map(str::to_owned)).collect(), &kind)
        });
        for partitions in [1, 3] {
            let table = SealedTable::new(&files, partitions, roomy()).await;
            for sql in [
                GROUPED,
                EXTREMA,
                "SELECT k, s, COUNT(*) AS c FROM t GROUP BY k, s ORDER BY k, s NULLS FIRST",
                "SELECT s, COUNT(*) AS c, SUM(k) AS n FROM t GROUP BY s \
                 ORDER BY c DESC, s NULLS FIRST LIMIT 9",
            ] {
                assert_eq!(table.plain_spans(sql).await, 0, "{kind} `{sql}`");
            }
            assert_eq!(table.stats().misses, 2, "{kind}: one table per file");
        }
    }
}

/// All-NULL, empty, constant, and all-distinct files next to a plain one give
/// DataFusion's rows whether or not a table serves them.
#[tokio::test]
async fn degenerate_files_match_datafusion() {
    let distinct = |row: usize| {
        Some(format!(
            "{:032x}",
            (row as u128).wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C834)
        ))
    };
    let shapes = [
        vec![None; ROWS],
        Vec::new(),
        vec![Some("one value".to_owned()); ROWS],
        vec![Some(String::new()); 9],
        (0..ROWS).map(distinct).collect(),
    ];
    let plain = plain_file(0..ROWS);
    for (shape, values) in shapes.into_iter().enumerate() {
        let odd = file_of(values, &DataType::Utf8);
        for files in [vec![odd.clone()], vec![plain.clone(), odd]] {
            let table = SealedTable::new(&files, 2, roomy()).await;
            for sql in [GROUPED, EXTREMA] {
                let spans = table.plain_spans(sql).await;
                if shape == 4 {
                    assert_eq!(spans, 0, "all-distinct values read codes: `{sql}`");
                }
            }
        }
    }
}

/// Under pools from too small to roomy enough, grouping through code tables
/// either returns DataFusion's rows or refuses with its typed error, flushing
/// and merging worker groups along the way, and always empties the pool.
#[tokio::test]
async fn tight_pools_give_exact_rows_or_a_typed_refusal() {
    let files = [plain_file(0..ROWS), plain_file(ROWS..ROWS * 2)];
    let table = SealedTable::new(&files, 2, roomy()).await;
    assert_eq!(table.plain_spans(GROUPED).await, 0);
    // Unordered, so no sort above the aggregate competes for the pool.
    let sql = GROUPED.split(" ORDER BY").next().expect("grouping");
    let baseline = plan_sql(&table.ctx, sql).await;
    let expected = collect(baseline, table.ctx.task_ctx())
        .await
        .expect("baseline");
    let url = ObjectStoreUrl::local_filesystem();
    let store = table.ctx.runtime_env().object_store(&url).expect("store");
    let provider = table.ctx.table_provider("t").await.expect("table");
    let (mut exact, mut refused) = (0, 0);
    for megabytes in [4, 8, 12, 16, 24] {
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(GreedyMemoryPool::new(megabytes << 20)))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(url.as_ref(), Arc::clone(&store));
        let config = SessionConfig::new().with_target_partitions(2);
        let tight = SessionContext::new_with_config_rt(config, runtime);
        tight
            .register_table("t", Arc::clone(&provider))
            .expect("register");
        let plan = fuse_vortex_plans(plan_sql(&tight, sql).await);
        match collect(Arc::clone(&plan), tight.task_ctx()).await {
            Ok(actual) => {
                let agg = find_vortex_agg(&plan).expect("native");
                assert_eq!(metric(agg, GENERIC_DECODE_SPANS_METRIC), 0);
                assert_eq!(
                    batches_to_sorted_lines(&actual),
                    batches_to_sorted_lines(&expected)
                );
                exact += 1;
            }
            Err(err) => {
                assert!(
                    matches!(err.find_root(), DataFusionError::ResourcesExhausted(_)),
                    "{err}"
                );
                refused += 1;
            }
        }
        drop(plan);
        assert_eq!(
            tight.runtime_env().memory_pool.reserved(),
            0,
            "{megabytes} MiB"
        );
    }
    assert!(exact > 0 && refused > 0, "{exact} exact, {refused} refused");
    assert_eq!(table.stats().misses, 2, "no pool rebuilds a table");
}
