//! Acceptance tests for the zone-minimum walk.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use bytes::Bytes;
use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::object_store::ObjectStore;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_plan::metrics::ExecutionPlanMetricsSet;
use datafusion::prelude::{SessionConfig, SessionContext};
use datafusion_datasource::file::FileSource as _;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::super::super::tests::{
    nullable_user_phrase_counts, plan_fused_unordered_limit, register_vortex_table_ctx,
    write_vortex_part,
};
use super::super::super::{
    FusedUnorderedLimitExec, FusedUnorderedLimitSpec, MorselScheduler,
    UnorderedLimitSubstrateMetrics,
};
use super::super::{UnorderedLimitRunEnv, execute_unordered_limit_inner};
use super::{
    CompositeKeyVal, FusedReservation, GroupEntry, ZONE_SCHEDULE_CONSUMER, cmp_key_val,
    cmp_row_val, composite_key_owned_bytes, discarded_key_bytes, extract_composite_key_val,
    finish_counts, leading_col_is_proven_non_null, merge_sorted_groups, run_zone_walk,
};
use crate::attempt::{ExecutionAttempt, bind_test_attempt};
use crate::fused::test_support::{ControlledObjectStore, PARK_WAIT, PeakTrackingPool};
use crate::vortex_scan::opened_file_cache_lookup_calls;

/// One output group: user id, phrase, and count.
type Row = (Option<i64>, String, i64);

/// Rows of one fixture file.
type Part<'a> = &'a [(Option<i64>, &'a str)];

/// Output groups of one query and the granules the zone walk opened.
struct ZoneRun {
    /// Output groups sorted like [`nullable_user_phrase_counts`].
    rows: Vec<Row>,
    /// Granules inside morsels the walk claimed; zero when it declined.
    scanned: usize,
}

/// `GROUP BY user_id, phrase LIMIT limit` over the fixture table.
fn zone_sql(limit: usize) -> String {
    format!("SELECT user_id, phrase, COUNT(*) FROM hits GROUP BY user_id, phrase LIMIT {limit}")
}

/// Writes each of `parts` as its own Vortex file under `dir` in `store` and
/// registers them as table `hits` (`user_field` and non-null `phrase`) at
/// `memory://{dir}/` on a `partitions`-partition context using `pool` when
/// given.
///
/// # Panics
///
/// Panics if a batch cannot be built or written.
async fn zone_table_ctx_with_field(
    store: Arc<dyn ObjectStore>,
    dir: &str,
    parts: &[Part<'_>],
    user_field: Field,
    (pool, partitions): (Option<Arc<dyn MemoryPool>>, usize),
) -> SessionContext {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        user_field,
        Field::new("phrase", DataType::Utf8, false),
    ]));
    for (idx, rows) in parts.iter().enumerate() {
        let users: Int64Array = rows.iter().map(|row| row.0).collect();
        let phrases: StringArray = rows.iter().map(|row| Some(row.1)).collect();
        let columns: Vec<ArrayRef> = vec![Arc::new(users), Arc::new(phrases)];
        let batch = RecordBatch::try_new(Arc::clone(&schema), columns)
            .unwrap_or_else(|e| panic!("fixture batch: {e}"));
        write_vortex_part(
            &store,
            &session,
            &format!("{dir}/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }
    let urls = (format!("memory://{dir}/"), format!("memory://{dir}/{dir}/"));
    let config = SessionConfig::new().with_target_partitions(partitions);
    register_vortex_table_ctx(
        store,
        session,
        schema,
        (&urls.0, &urls.1, "hits"),
        config,
        pool,
    )
}

/// Writes each of `parts` as its own Vortex file under `dir` in `store` and
/// registers them as table `hits` (`user_id`, nullable only when a row
/// holds a `NULL` one, and `phrase`) at `memory://{dir}/` on a
/// `partitions`-partition context using `pool` when given.
///
/// # Panics
///
/// Panics if a batch cannot be built or written.
async fn zone_table_ctx(
    store: Arc<dyn ObjectStore>,
    dir: &str,
    parts: &[Part<'_>],
    pool_and_partitions: (Option<Arc<dyn MemoryPool>>, usize),
) -> SessionContext {
    let user_field = Field::new(
        "user_id",
        DataType::Int64,
        parts.iter().flat_map(|p| p.iter()).any(|r| r.0.is_none()),
    );
    zone_table_ctx_with_field(store, dir, parts, user_field, pool_and_partitions).await
}

/// Runs [`run_zone_query_in`] on a 64 MiB pool.
///
/// # Panics
///
/// Panics if fixture setup or execution fails, or a reservation leaks.
async fn run_zone_query(dir: &str, parts: &[Part<'_>], limit: usize) -> ZoneRun {
    let pool = Arc::new(GreedyMemoryPool::new(64 << 20));
    run_zone_query_in((pool, 2), dir, parts, limit).await
}

/// Plans [`zone_sql`] on `ctx` and returns the fused operator specification.
///
/// # Panics
///
/// Panics if the resulting plan is not a [`FusedUnorderedLimitExec`].
async fn plan_zone_spec(ctx: &SessionContext, limit: usize) -> Arc<FusedUnorderedLimitSpec> {
    let plan = plan_fused_unordered_limit(ctx, &zone_sql(limit)).await;
    let exec = plan
        .downcast_ref::<FusedUnorderedLimitExec>()
        .unwrap_or_else(|| panic!("the plan is a FusedUnorderedLimitExec"));
    Arc::clone(&exec.spec)
}

/// Executes `spec` on `task_ctx`, verifies `pool` settles to zero after
/// dropping the output batch and reservation, and returns `(ZoneRun,
/// lookup_calls_delta)`.
///
/// # Panics
///
/// Panics if execution fails, stats are missing, or `pool` leaks memory.
async fn execute_zone_spec(
    spec: Arc<FusedUnorderedLimitSpec>,
    task_ctx: Arc<datafusion::execution::TaskContext>,
    pool: &Arc<dyn MemoryPool>,
) -> (ZoneRun, usize) {
    let metrics = ExecutionPlanMetricsSet::new();
    let lookups_before = opened_file_cache_lookup_calls();
    let (batch, res, stats) = execute_unordered_limit_inner(spec, task_ctx, &metrics, 0)
        .await
        .unwrap_or_else(|e| panic!("execute: {e}"));
    let lookup_delta = opened_file_cache_lookup_calls() - lookups_before;
    let stats = stats.unwrap_or_else(|| panic!("the zone walk reports stats"));
    let scanned = stats.zone_granules_scanned.load(AtomicOrdering::Relaxed);
    let rows = nullable_user_phrase_counts(&batch);
    drop((batch, res));
    assert_eq!(pool.reserved(), 0, "the query leaked a reservation");
    (ZoneRun { rows, scanned }, lookup_delta)
}

/// Builds the fixture table from `parts` under `dir`, runs [`zone_sql`]
/// through the fused executor on `pool` with `partitions` target partitions,
/// and checks the pool settles to zero once the output is dropped.
///
/// # Panics
///
/// Panics if fixture setup or execution fails, or a reservation leaks.
async fn run_zone_query_in(
    (pool, partitions): (Arc<dyn MemoryPool>, usize),
    dir: &str,
    parts: &[Part<'_>],
    limit: usize,
) -> ZoneRun {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let ctx = zone_table_ctx(store, dir, parts, (Some(Arc::clone(&pool)), partitions)).await;
    let spec = plan_zone_spec(&ctx, limit).await;
    execute_zone_spec(spec, ctx.task_ctx(), &pool).await.0
}

/// Returns the `limit` smallest groups of `parts` in the walk's order (user
/// id ascending with `NULL` last, then phrase) with full counts, sorted like
/// [`nullable_user_phrase_counts`].
fn smallest_groups(parts: &[Part<'_>], limit: usize) -> Vec<Row> {
    let mut counts: BTreeMap<(bool, Option<i64>, String), i64> = BTreeMap::new();
    for &(user, phrase) in parts.iter().flat_map(|part| part.iter()) {
        *counts
            .entry((user.is_none(), user, phrase.to_owned()))
            .or_default() += 1;
    }
    let mut rows: Vec<Row> = counts
        .into_iter()
        .take(limit)
        .map(|((_, user, phrase), count)| (user, phrase, count))
        .collect();
    rows.sort();
    rows
}

/// Files are listed in descending id order, so only the zone order finds the
/// two smallest groups first; every later file's minimum exceeds the bound
/// and none of those six granules is opened.
///
/// # Panics
///
/// Panics if the walk opens a high-minimum granule or miscounts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_walk_skips_granules_whose_minimum_exceeds_the_bound() {
    let owned: Vec<Vec<(Option<i64>, &str)>> = (0..8_i64)
        .rev()
        .map(|file| (0..4).map(|user| (Some(file * 100 + user), "p")).collect())
        .collect();
    let parts: Vec<Part<'_>> = owned.iter().map(Vec::as_slice).collect();
    let run = run_zone_query("zone-skip", &parts, 2).await;
    assert_eq!(run.rows, smallest_groups(&parts, 2));
    assert!(
        (1..=2).contains(&run.scanned),
        "opened {} of 8 granules",
        run.scanned
    );
}

/// One file holds two low granules, each with both smallest groups, and one
/// high granule. The high granule is its own morsel, so once either worker
/// finishes a low granule the bound is below its minimum and it is skipped.
///
/// # Panics
///
/// Panics if the file does not hold three granules, the high granule is
/// read, or a count is partial.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_walk_skips_a_high_granule_inside_a_file_with_low_granules() {
    let rows: Vec<(Option<i64>, &str)> = (0..3 * 8192_i64)
        .map(|row| match row / 8192 {
            2 => (Some(1000 + row % 4), "p"),
            _ => (Some(row % 2), "p"),
        })
        .collect();
    let parts: [Part<'_>; 1] = [&rows];
    let run = run_zone_query("zone-one-file", &parts, 2).await;
    assert_eq!(run.rows, smallest_groups(&parts, 2));
    assert_eq!(run.scanned, 2, "the high granule is skipped");
    let all = run_zone_query("zone-one-file-all", &parts, 10).await;
    assert_eq!(all.rows, smallest_groups(&parts, 10));
    assert_eq!(all.scanned, 3, "the file holds three granules");
}

/// A pool that admits the comparison order but refuses the coalescing peak
/// makes the walk decline before planning any morsel; pilot discovery still
/// returns `K` complete groups and the pool settles to zero.
///
/// # Panics
///
/// Panics if the walk runs, a group is miscounted, or a reservation leaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_walk_refused_plan_admission_declines_and_settles_to_zero() {
    let owned: Vec<Vec<(Option<i64>, &str)>> = (0..4_i64)
        .map(|file| (0..3).map(|user| (Some(file * 100 + user), "p")).collect())
        .collect();
    let parts: Vec<Part<'_>> = owned.iter().map(Vec::as_slice).collect();
    let order_bytes = 2 * size_of::<usize>();
    let pool = PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(64 << 20)))
        .with_consumer_cap(ZONE_SCHEDULE_CONSUMER, order_bytes);
    let run = run_zone_query_in((Arc::new(pool), 2), "zone-refused", &parts, 2).await;
    assert_eq!(run.scanned, 0, "the walk declined");
    let every = smallest_groups(&parts, usize::MAX);
    assert_eq!(run.rows.len(), 2);
    assert!(run.rows.iter().all(|row| every.contains(row)));
}

/// A later granule whose minimum equals the bound still contributes every
/// row of the locked groups, while the granule above the bound is skipped.
///
/// # Panics
///
/// Panics if a locked group's count is partial or the high granule is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_walk_counts_locked_groups_across_overlapping_granules() {
    let parts: [Part<'_>; 4] = [
        &[
            (Some(0), "a"),
            (Some(0), "a"),
            (Some(1), "a"),
            (Some(50), "z"),
        ],
        &[
            (Some(0), "a"),
            (Some(0), "a"),
            (Some(0), "a"),
            (Some(1), "a"),
            (Some(2), "a"),
        ],
        &[
            (Some(1), "a"),
            (Some(1), "a"),
            (Some(1), "a"),
            (Some(1), "a"),
            (Some(300), "z"),
        ],
        &[(Some(500), "z"), (Some(501), "z")],
    ];
    let run = run_zone_query("zone-overlap", &parts, 2).await;
    let expected = vec![(Some(0), "a".to_owned(), 5), (Some(1), "a".to_owned(), 6)];
    assert_eq!(run.rows, expected);
    assert_eq!(smallest_groups(&parts, 2), expected);
    assert_eq!(
        run.scanned, 3,
        "only the granule above the bound is skipped"
    );
}

/// Groups that tie on the leading key are ordered by the remaining group
/// columns, and rows equal to the bound count. Every low file holds `K`
/// distinct leading keys, so any claim after the first two sees a bound
/// below the last file's minimum.
///
/// # Panics
///
/// Panics if tied groups are missed, miscounted, or the high granule is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_walk_breaks_leading_key_ties_on_remaining_columns() {
    let parts: [Part<'_>; 4] = [
        &[
            (Some(5), "z"),
            (Some(9), "q"),
            (Some(9), "q"),
            (Some(9), "r"),
            (Some(10), "s"),
        ],
        &[
            (Some(5), "c"),
            (Some(5), "b"),
            (Some(5), "a"),
            (Some(6), "t"),
            (Some(7), "t"),
        ],
        &[(Some(5), "a"), (Some(800), "y"), (Some(801), "y")],
        &[(Some(900), "x"), (Some(901), "x")],
    ];
    let run = run_zone_query("zone-ties", &parts, 3).await;
    let expected = vec![
        (Some(5), "a".to_owned(), 2),
        (Some(5), "b".to_owned(), 1),
        (Some(5), "c".to_owned(), 1),
    ];
    assert_eq!(run.rows, expected);
    assert_eq!(smallest_groups(&parts, 3), expected);
    assert_eq!(run.scanned, 3);
}

/// One worker establishes its bound only after `K` distinct leading keys:
/// `K` groups tying on one leading key prune nothing, the second leading
/// key sets the bound, a granule whose minimum equals it is still read, and
/// only the granule above it is skipped.
///
/// # Panics
///
/// Panics if a group is miscounted or the pruning differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_worker_bound_needs_k_distinct_leading_keys() {
    let parts: [Part<'_>; 4] = [
        &[(Some(1), "a"), (Some(1), "b"), (Some(1), "c")],
        &[(Some(2), "a"), (Some(2), "b")],
        &[(Some(2), "z"), (Some(3), "x")],
        &[(Some(5), "q"), (Some(6), "q")],
    ];
    let pool = Arc::new(GreedyMemoryPool::new(64 << 20));
    let run = run_zone_query_in((pool, 1), "zone-one-worker", &parts, 2).await;
    assert_eq!(run.rows, smallest_groups(&parts, 2));
    assert_eq!(run.scanned, 3, "ties on the first key set no bound");
}

/// A nullable leading key declines the walk before any granule is opened;
/// pilot discovery returns `K` complete groups, and every group when fewer
/// than `K` exist.
///
/// # Panics
///
/// Panics if the walk runs or a group is dropped or miscounted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_walk_declines_a_nullable_leading_key() {
    let parts: [Part<'_>; 3] = [
        &[
            (None, "n"),
            (None, "n"),
            (None, "n"),
            (Some(1), "a"),
            (Some(2), "b"),
        ],
        &[(None, "n"), (Some(3), "c")],
        &[(Some(700), "z")],
    ];
    let every = smallest_groups(&parts, usize::MAX);
    let held = run_zone_query("zone-null-held", &parts, 2).await;
    assert_eq!(held.scanned, 0, "the walk declined");
    assert_eq!(held.rows.len(), 2);
    assert!(held.rows.iter().all(|row| every.contains(row)));
    let all = run_zone_query("zone-null-all", &parts, 5).await;
    assert_eq!(all.scanned, 0, "the walk declined");
    assert_eq!(all.rows, every);
}

/// In-memory object store that, once armed, parks forever on any read of a
/// file it has already served since arming. The walk reads each footer once
/// while planning morsels, so the reads it parks are worker data reads.
#[derive(Debug)]
struct ParkRepeatReads {
    /// Store holding the fixture files.
    inner: Arc<InMemory>,
    /// Set after planning so plan-time reads pass through.
    armed: AtomicBool,
    /// Files read since arming.
    seen: Mutex<HashSet<String>>,
    /// Signalled when a read parks; stores a permit for a late waiter.
    parked: Notify,
}

impl ParkRepeatReads {
    /// Parks when `location` was already read since arming.
    async fn gate(&self, location: &ObjPath) {
        if !self.armed.load(AtomicOrdering::SeqCst) {
            return;
        }
        let first = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(location.to_string());
        if first {
            return;
        }
        self.parked.notify_one();
        std::future::pending::<()>().await;
    }
}

impl std::fmt::Display for ParkRepeatReads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ParkRepeatReads")
    }
}

#[async_trait::async_trait]
impl ObjectStore for ParkRepeatReads {
    async fn put_opts(
        &self,
        location: &ObjPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjPath,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.gate(location).await;
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &ObjPath,
        ranges: &[Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        self.gate(location).await;
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjPath>,
    ) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjPath,
        to: &ObjPath,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Cancelling the attempt while walk workers are parked inside data reads
/// with live reservations fails the query, drains every worker, and settles
/// the pool to zero. Every footer was read first, which only the walk does.
///
/// # Errors
///
/// Propagates a failed setup, a worker that never parks, or a failed join.
///
/// # Panics
///
/// Panics if the query succeeds or a reservation leaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn zone_walk_cancellation_drains_parked_workers_and_settles_to_zero()
-> Result<(), Box<dyn std::error::Error>> {
    let owned: Vec<Vec<(Option<i64>, &str)>> = (0..4_i64)
        .map(|file| (0..3).map(|user| (Some(file * 100 + user), "p")).collect())
        .collect();
    let parts: Vec<Part<'_>> = owned.iter().map(Vec::as_slice).collect();
    let store = Arc::new(ParkRepeatReads {
        inner: Arc::new(InMemory::new()),
        armed: AtomicBool::new(false),
        seen: Mutex::default(),
        parked: Notify::new(),
    });
    let ctx = zone_table_ctx(Arc::clone(&store) as _, "zone-cancel", &parts, (None, 2)).await;
    let exec = plan_fused_unordered_limit(&ctx, &zone_sql(2)).await;

    let cancel = CancellationToken::new();
    let grant = ExecutionAttempt::new(cancel.clone());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let config = SessionConfig::new().with_target_partitions(2);
    let task_ctx = bind_test_attempt(config, Arc::clone(&pool), grant);
    let url = Url::parse("memory://zone-cancel/")?;
    task_ctx
        .runtime_env()
        .register_object_store(&url, Arc::clone(&store) as _);
    store.armed.store(true, AtomicOrdering::SeqCst);
    let mut stream = exec.execute(0, task_ctx)?;
    let run = tokio::spawn(async move { stream.next().await });

    tokio::time::timeout(PARK_WAIT, store.parked.notified()).await?;
    let footers = store
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len();
    assert_eq!(footers, parts.len(), "the walk planned every file first");
    assert!(pool.reserved() > 0, "parked workers hold reservations");
    cancel.cancel();

    let item = run.await?.ok_or("the stream yields one item")?;
    assert!(item.is_err(), "cancellation fails the query");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// The borrowed row comparison agrees with the owned key order for every
/// pair of rows, across nulls, signed, unsigned, boolean, string, and
/// dictionary-encoded columns.
///
/// # Errors
///
/// Propagates a failed key extraction or comparison.
///
/// # Panics
///
/// Panics if any comparison disagrees.
#[test]
fn borrowed_row_order_matches_owned_key_order() -> DataFusionResult<()> {
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(vec![Some(3), None, Some(-1), Some(3)])),
        Arc::new(arrow::array::UInt64Array::from(vec![
            Some(9),
            Some(0),
            None,
            Some(9),
        ])),
        Arc::new(arrow::array::BooleanArray::from(vec![
            Some(true),
            None,
            Some(false),
            Some(true),
        ])),
        Arc::new(StringArray::from(vec![
            Some("b"),
            Some("ab"),
            None,
            Some(""),
        ])),
        Arc::new(
            vec![Some("z"), None, Some("a"), Some("z")]
                .into_iter()
                .collect::<arrow::array::DictionaryArray<arrow::datatypes::Int32Type>>(),
        ),
    ];
    for column in &columns {
        let owned = |row: usize| extract_composite_key_val(column.as_ref(), row);
        for row in 0..column.len() {
            for held in 0..column.len() {
                let borrowed = cmp_row_val(column.as_ref(), row, &owned(held)?)?;
                let expected = cmp_key_val(&owned(row)?, &owned(held)?);
                assert_eq!(
                    borrowed,
                    expected,
                    "{} row {row} vs {held}",
                    column.data_type()
                );
            }
        }
    }
    Ok(())
}

/// `(user, count)` group entries keyed by one `Int64` column.
fn entries(groups: &[(i64, i64)]) -> Vec<GroupEntry> {
    groups
        .iter()
        .map(|&(user, count)| (vec![CompositeKeyVal::Int64(user)], count))
        .collect()
}

/// Owned heap bytes of every key in `groups`.
fn owned_key_bytes(groups: &[GroupEntry]) -> usize {
    groups
        .iter()
        .map(|(key, _)| composite_key_owned_bytes(key, key.capacity()))
        .sum()
}

/// Merging worker runs keeps ascending distinct keys, sums a group's
/// counts across runs, keeps only the groups on the smallest `limit`
/// distinct leading keys, releases
/// the replaced table's and every discarded key's charge after each merge,
/// and stops on cancellation.
///
/// # Errors
///
/// Propagates a failed admission or a merge cancelled unexpectedly.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn merge_sorted_groups_sums_ties_truncates_and_observes_cancel() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut res = FusedReservation::new("zone_merge", &pool);
    let live = CancellationToken::new();
    let mut merged = Vec::new();
    for run in [&[(1, 1), (4, 2), (6, 1)][..], &[(2, 3), (4, 5), (7, 1)]] {
        let run = entries(run);
        res.try_grow(owned_key_bytes(&run))?;
        merge_sorted_groups(&mut merged, run, (&[0], 4), &mut res, &live)?;
        let table = merged.capacity() * size_of::<GroupEntry>();
        let held = table + owned_key_bytes(&merged);
        assert_eq!(
            pool.reserved(),
            held,
            "only the live table and its keys stay charged"
        );
    }
    assert_eq!(merged, entries(&[(1, 1), (2, 3), (4, 7), (6, 1)]));

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let run = entries(&[(0, 1)]);
    assert!(merge_sorted_groups(&mut merged, run, (&[0], 4), &mut res, &cancelled).is_err());
    Ok(())
}

/// A group tied on the `limit`-th distinct leading key that a composite
/// `limit` cut would drop is kept by every worker merge and summed with a
/// later worker's rows, the next distinct leading key is discarded, and
/// only the live table and its keys stay charged.
///
/// # Errors
///
/// Propagates a failed admission or an unexpected cancellation.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn merge_sorted_groups_keeps_ties_through_the_kth_leading_key() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut res = FusedReservation::new("zone_merge", &pool);
    let live = CancellationToken::new();
    let pairs = |groups: &[(i64, i64, i64)]| -> Vec<GroupEntry> {
        groups
            .iter()
            .map(|&(lead, tie, count)| {
                let key = vec![CompositeKeyVal::Int64(lead), CompositeKeyVal::Int64(tie)];
                (key, count)
            })
            .collect()
    };
    let mut merged = Vec::new();
    let workers = [
        &[(1, 1, 1), (2, 1, 1)][..],
        &[(1, 2, 1), (2, 2, 4)],
        &[(2, 2, 5), (3, 1, 1)],
    ];
    for run in workers {
        let run = pairs(run);
        res.try_grow(owned_key_bytes(&run))?;
        merge_sorted_groups(&mut merged, run, (&[0, 1], 2), &mut res, &live)?;
        let held = merged.capacity() * size_of::<GroupEntry>() + owned_key_bytes(&merged);
        assert_eq!(
            pool.reserved(),
            held,
            "only the live table and its keys stay charged"
        );
    }
    assert_eq!(
        merged,
        pairs(&[(1, 1, 1), (1, 2, 1), (2, 1, 1), (2, 2, 9)]),
        "worker 2's tied group on leading key 2 is kept and summed with worker 3"
    );
    Ok(())
}

/// Accounting a discarded tail polls cancellation, so a cancelled query
/// stops while releasing an unbounded tail.
///
/// # Panics
///
/// Panics if the cancelled tail scan succeeds.
#[test]
fn discarded_tail_accounting_observes_cancel() {
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let tail = entries(&[(1, 1), (2, 1)]);
    assert!(discarded_key_bytes(tail, &cancelled).is_err());
}

/// Builds a 2-column `(user_id, phrase)` [`Statistics`] carrying the given
/// `null_count` precisions.
fn two_col_null_stats(user_nulls: Precision<usize>, phrase_nulls: Precision<usize>) -> Statistics {
    Statistics {
        num_rows: Precision::Absent,
        total_byte_size: Precision::Absent,
        column_statistics: vec![
            ColumnStatistics {
                null_count: user_nulls,
                ..ColumnStatistics::new_unknown()
            },
            ColumnStatistics {
                null_count: phrase_nulls,
                ..ColumnStatistics::new_unknown()
            },
        ],
    }
}

/// Replaces per-file statistics on `spec.file_scan_config` using
/// `per_file(global_file_idx)`.
fn override_per_file_null_stats(
    spec: &mut FusedUnorderedLimitSpec,
    per_file: impl Fn(usize) -> Option<Precision<usize>>,
) {
    let mut global_idx = 0_usize;
    let groups = spec
        .file_scan_config
        .file_groups
        .iter()
        .map(|group| {
            let files = group
                .files()
                .iter()
                .map(|file| {
                    let mut f = file.clone();
                    f.statistics = per_file(global_idx)
                        .map(|nc| Arc::new(two_col_null_stats(nc, Precision::Exact(0))));
                    global_idx += 1;
                    f
                })
                .collect();
            FileGroup::new(files)
        })
        .collect();
    spec.file_scan_config = FileScanConfigBuilder::from(spec.file_scan_config.clone())
        .with_file_groups(groups)
        .build();
}

/// Replaces scan-level aggregate statistics on `spec.file_scan_config` without
/// modifying per-file `PartitionedFile.statistics`.
fn override_scan_null_stats(spec: &mut FusedUnorderedLimitSpec, stats: Statistics) {
    spec.file_scan_config = FileScanConfigBuilder::from(spec.file_scan_config.clone())
        .with_statistics(stats)
        .build();
}

/// Runs [`run_zone_walk`] against a fail-on-read-1 [`ControlledObjectStore`]
/// to prove zero object-store reads and zero handle-cache lookups during
/// eligibility proof (including on admitted cases by capping
/// `ZONE_SCHEDULE_CONSUMER` at `0` so `plan_zone_morsels` stops before reading
/// footers).
///
/// # Panics
///
/// Panics if any proof read, handle-cache lookup, or pool leak occurs.
async fn assert_zero_proof_work(
    dir: &str,
    spec: &Arc<FusedUnorderedLimitSpec>,
    task_ctx: Arc<datafusion::execution::TaskContext>,
    raw_store: &Arc<dyn ObjectStore>,
    expect_admitted: bool,
) {
    let proof_store = Arc::new(
        ControlledObjectStore::with_overlap_barrier(Arc::clone(raw_store), 0).with_fail_on_read(1),
    );
    let base_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let proof_pool: Arc<dyn MemoryPool> = if expect_admitted {
        Arc::new(PeakTrackingPool::new(base_pool).with_consumer_cap(ZONE_SCHEDULE_CONSUMER, 0))
    } else {
        base_pool
    };
    let mut sched_res = FusedReservation::new("q17_proof_sched", &proof_pool);
    let scheduler = Arc::new(
        MorselScheduler::try_new_reserved(&spec.file_scan_config, 2, 0, &mut sched_res)
            .unwrap_or_else(|e| panic!("scheduler: {e}")),
    );
    let metrics = ExecutionPlanMetricsSet::new();
    let env = UnorderedLimitRunEnv {
        spec: Arc::clone(spec),
        context: task_ctx,
        metrics: &metrics,
        partition: 0,
        substrate: UnorderedLimitSubstrateMetrics {
            files_opened: datafusion::physical_plan::metrics::Count::new(),
            scans_built: datafusion::physical_plan::metrics::Count::new(),
            segments_scanned: datafusion::physical_plan::metrics::Count::new(),
            bytes_read: datafusion::physical_plan::metrics::Count::new(),
        },
        diag_enabled: false,
        pool: Arc::clone(&proof_pool),
        worker_cancel: CancellationToken::new(),
        scheduler,
        sched_res,
        object_store: Arc::clone(&proof_store) as Arc<dyn ObjectStore>,
        target_partitions: 2,
    };
    let lookups_before = opened_file_cache_lookup_calls();
    if expect_admitted {
        let primary_col = spec.group_scan_cols[0].0;
        let field = spec.raw_schema.field(primary_col);
        assert!(
            leading_col_is_proven_non_null(spec, field, primary_col),
            "case {dir} must prove non-null before admission check"
        );
    }
    let walked = run_zone_walk(&env)
        .await
        .unwrap_or_else(|e| panic!("proof must not read object store: {e}"));
    let proof_lookups = opened_file_cache_lookup_calls() - lookups_before;
    assert!(
        walked.is_none(),
        "case {dir} must stop before scanning in proof-only pass"
    );
    assert_eq!(
        proof_store.peak_active(),
        0,
        "case {dir} must perform zero proof object-store reads"
    );
    assert_eq!(
        proof_store.current_active(),
        0,
        "case {dir} proof store leaked an active read"
    );
    assert_eq!(
        proof_lookups, 0,
        "case {dir} must perform zero handle-cache lookups during null proof"
    );
    drop(env);
    assert_eq!(
        proof_pool.reserved(),
        0,
        "case {dir} proof env leaked memory"
    );
}

/// Runs one Q17 proof scenario through [`zone_table_ctx_with_field`],
/// [`plan_zone_spec`], and [`execute_zone_spec`] wrapped in a
/// [`ControlledObjectStore`], returning `(ZoneRun, lookup_calls_delta,
/// store_peak_active)`.
///
/// When `verify_zero_proof_work` is `Some(expect_admitted)`, first runs
/// [`assert_zero_proof_work`] against a fail-on-read-1 store so any proof
/// object-store read or handle-cache lookup fails independently of legitimate
/// subsequent scan reads (including on admitted cases).
///
/// # Panics
///
/// Panics if setup, execution, proof-work isolation, or reservation
/// settlement fails.
async fn run_q17_proof_case(
    dir: &str,
    parts: &[Part<'_>],
    user_field: Field,
    limit: usize,
    verify_zero_proof_work: Option<bool>,
    mutate_spec: impl FnOnce(&mut FusedUnorderedLimitSpec),
) -> (ZoneRun, usize, usize) {
    let raw_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let ctx = zone_table_ctx_with_field(
        Arc::clone(&raw_store),
        dir,
        parts,
        user_field,
        (Some(Arc::clone(&pool)), 2),
    )
    .await;
    let mut spec = (*plan_zone_spec(&ctx, limit).await).clone();
    mutate_spec(&mut spec);
    let spec = Arc::new(spec);

    if let Some(expect_admitted) = verify_zero_proof_work {
        assert_zero_proof_work(dir, &spec, ctx.task_ctx(), &raw_store, expect_admitted).await;
    }

    let scan_store = Arc::new(ControlledObjectStore::with_overlap_barrier(raw_store, 0));
    let url = Url::parse(&format!("memory://{dir}/")).unwrap_or_else(|e| panic!("url: {e}"));
    let task_ctx = ctx.task_ctx();
    task_ctx
        .runtime_env()
        .register_object_store(&url, Arc::clone(&scan_store) as Arc<dyn ObjectStore>);

    let (run, lookup_delta) = execute_zone_spec(spec, task_ctx, &pool).await;
    assert_eq!(
        scan_store.current_active(),
        0,
        "case {dir} left an active scan read"
    );
    (run, lookup_delta, scan_store.peak_active())
}

/// Owned rows of one fixture file.
type FixturePart = Vec<(Option<i64>, &'static str)>;

/// Builds the Q17 multi-file, multi-granule fixture (3 low/equal-minima
/// granules plus 10 high trailing granules across 5 two-granule files) and
/// verifies the expected boundary composite groups.
///
/// # Panics
///
/// Panics if the fixture does not produce the expected 3 boundary groups.
fn q17_fixture_parts() -> (Vec<FixturePart>, Vec<Row>) {
    let mut owned: Vec<FixturePart> = vec![
        vec![
            (Some(10), "a"),
            (Some(10), "a"),
            (Some(20), "alpha"),
            (Some(500), "z"),
        ],
        vec![
            (Some(10), "a"),
            (Some(20), "beta"),
            (Some(20), "beta"),
            (Some(600), "z"),
        ],
        vec![
            (Some(20), "alpha"),
            (Some(20), "alpha"),
            (Some(20), "beta"),
            (Some(25), "later"),
        ],
    ];
    for file_idx in 0..5_i64 {
        let base = 1000 + file_idx * 100;
        owned.push(
            (0..2 * 8192_i64)
                .map(|r| (Some(base + (r % 8)), "high"))
                .collect(),
        );
    }
    let parts: Vec<Part<'_>> = owned.iter().map(Vec::as_slice).collect();
    let expected_k2 = smallest_groups(&parts, 3);
    assert_eq!(
        expected_k2,
        vec![
            (Some(10), "a".to_owned(), 3),
            (Some(20), "alpha".to_owned(), 3),
            (Some(20), "beta".to_owned(), 3),
        ]
    );
    (owned, expected_k2)
}

/// Verifies `zone_walk` activates on `NOT NULL` (zero stats), nullable
/// per-file `Exact(0)`, and nullable scan-level `Exact(0)` with zero
/// handle-cache lookups and positive legitimate scan reads.
///
/// # Panics
///
/// Panics if any activation, pruning, lookup-count, or count assertion fails.
async fn assert_q17_activations(parts: &[Part<'_>], expected_k2: &[Row]) {
    let (not_null, nn_lookups, nn_reads) = run_q17_proof_case(
        "q17-not-null",
        parts,
        Field::new("user_id", DataType::Int64, false),
        2,
        Some(true),
        |s| {
            override_per_file_null_stats(s, |_| None);
            override_scan_null_stats(s, two_col_null_stats(Precision::Absent, Precision::Absent));
        },
    )
    .await;
    assert_eq!(not_null.scanned, 3, "NOT NULL must scan 3, prune 10 high");
    assert_eq!(nn_lookups, 0, "NOT NULL proof must do zero handle lookups");
    assert!(nn_reads >= 1, "expected legitimate scan reads");
    assert_eq!(not_null.rows.len(), 2);
    assert!(not_null.rows.iter().all(|r| expected_k2.contains(r)));
    assert!(not_null.rows.contains(&(Some(10), "a".to_owned(), 3)));
    assert!(not_null.rows.contains(&(Some(20), "alpha".to_owned(), 3)));

    let (nullable_exact, ne_lookups, ne_reads) = run_q17_proof_case(
        "q17-nullable-per-file-exact0",
        parts,
        Field::new("user_id", DataType::Int64, true),
        2,
        Some(true),
        |s| {
            override_per_file_null_stats(s, |_| Some(Precision::Exact(0)));
            override_scan_null_stats(s, two_col_null_stats(Precision::Absent, Precision::Absent));
        },
    )
    .await;
    assert_eq!(nullable_exact.scanned, 3);
    assert_eq!(
        ne_lookups, 0,
        "nullable Exact(0) must do zero handle lookups"
    );
    assert!(ne_reads >= 1, "expected legitimate scan reads");
    assert_eq!(nullable_exact.rows, not_null.rows);

    let (nullable_scan, ns_lookups, ns_reads) = run_q17_proof_case(
        "q17-nullable-scan-exact0",
        parts,
        Field::new("user_id", DataType::Int64, true),
        2,
        Some(true),
        |s| {
            override_per_file_null_stats(s, |_| None);
            override_scan_null_stats(
                s,
                two_col_null_stats(Precision::Exact(0), Precision::Absent),
            );
        },
    )
    .await;
    assert_eq!(nullable_scan.scanned, 3);
    assert_eq!(
        ns_lookups, 0,
        "scan-level Exact(0) must do zero handle lookups"
    );
    assert!(ns_reads >= 1, "expected legitimate scan reads");
    assert_eq!(nullable_scan.rows, nullable_exact.rows);
}

/// Verifies reordered projections map scan-level statistics through the
/// projection before calling `scan_col_has_exact_zero_nulls` with zero
/// handle-cache lookups.
///
/// # Panics
///
/// Panics if unprojected stats leak across indices or a handle lookup occurs.
fn assert_q17_reordered_projection_guard(spec: &mut FusedUnorderedLimitSpec) {
    let table_schema = spec
        .file_scan_config
        .file_source()
        .table_schema()
        .table_schema()
        .clone();
    let base_source = vortex_datafusion::VortexSource::new(
        datafusion_datasource::TableSchema::from(table_schema),
        spec.vortex_source.vortex_session().clone(),
    );
    let reordered_source = base_source
        .try_pushdown_projection(&ProjectionExprs::new(vec![
            ProjectionExpr::new(Arc::new(Column::new("phrase", 1)), "p"),
            ProjectionExpr::new(Arc::new(Column::new("user_id", 0)), "u"),
        ]))
        .unwrap_or_else(|e| panic!("projection pushdown: {e}"))
        .unwrap_or_else(|| panic!("expected projected source"));
    let table_stats = two_col_null_stats(Precision::Exact(0), Precision::Absent);
    let groups = spec
        .file_scan_config
        .file_groups
        .iter()
        .map(|g| {
            let files = g
                .files()
                .iter()
                .map(|file| {
                    let mut f = file.clone();
                    f.statistics = Some(Arc::new(table_stats.clone()));
                    f
                })
                .collect();
            FileGroup::new(files)
        })
        .collect();
    let mut check_spec = spec.clone();
    check_spec.file_scan_config = FileScanConfigBuilder::from(spec.file_scan_config.clone())
        .with_source(reordered_source)
        .with_file_groups(groups)
        .with_statistics(table_stats)
        .build();
    check_spec.raw_schema = Arc::new(Schema::new(vec![
        Field::new("p", DataType::Utf8, true),
        Field::new("u", DataType::Int64, true),
    ]));
    let lookups_before = opened_file_cache_lookup_calls();
    assert!(
        !leading_col_is_proven_non_null(&check_spec, check_spec.raw_schema.field(0), 0),
        "reordered projection must not borrow unprojected col 0 Exact(0) stats"
    );
    assert!(
        leading_col_is_proven_non_null(&check_spec, check_spec.raw_schema.field(1), 1),
        "reordered projection must recognize table col 0 Exact(0) at projected col 1"
    );
    assert_eq!(opened_file_cache_lookup_calls() - lookups_before, 0);
    override_per_file_null_stats(spec, |_| None);
    override_scan_null_stats(
        spec,
        two_col_null_stats(Precision::Absent, Precision::Exact(0)),
    );
}

/// Verifies `zone_walk` refuses reordered-unproven, unknown, partial,
/// inexact, nonzero, and cold-cache `PARQUET_FIELD_ID` inputs with zero proof
/// object-store reads and zero null-proof handle lookups.
///
/// # Panics
///
/// Panics if any refusal activates `zone_walk`, performs proof I/O or extra
/// handle lookups, or loses a fallback `NULL` group count.
async fn assert_q17_refusals(parts: &[Part<'_>]) {
    let user_nullable = || Field::new("user_id", DataType::Int64, true);
    let (reordered, _, _) = run_q17_proof_case(
        "q17-reordered-proj-guard",
        parts,
        user_nullable(),
        2,
        Some(false),
        assert_q17_reordered_projection_guard,
    )
    .await;
    assert_eq!(reordered.scanned, 0);

    let (unknown, _, _) = run_q17_proof_case(
        "q17-nullable-unknown",
        parts,
        user_nullable(),
        2,
        Some(false),
        |s| {
            override_per_file_null_stats(s, |_| None);
            override_scan_null_stats(s, two_col_null_stats(Precision::Absent, Precision::Absent));
        },
    )
    .await;
    assert_eq!(unknown.scanned, 0);

    let (partial, _, _) = run_q17_proof_case(
        "q17-nullable-partial",
        parts,
        user_nullable(),
        2,
        Some(false),
        |s| {
            override_per_file_null_stats(s, |idx| (idx == 0).then_some(Precision::Exact(0)));
            override_scan_null_stats(s, two_col_null_stats(Precision::Absent, Precision::Absent));
        },
    )
    .await;
    assert_eq!(partial.scanned, 0);

    let (inexact, _, _) = run_q17_proof_case(
        "q17-nullable-inexact0",
        parts,
        user_nullable(),
        2,
        Some(false),
        |s| {
            override_per_file_null_stats(s, |_| Some(Precision::Inexact(0)));
            override_scan_null_stats(
                s,
                two_col_null_stats(Precision::Inexact(0), Precision::Absent),
            );
        },
    )
    .await;
    assert_eq!(inexact.scanned, 0);

    let mut owned_nulls: Vec<Vec<(Option<i64>, &str)>> = parts.iter().map(|p| p.to_vec()).collect();
    owned_nulls[2].push((None, "null_phrase"));
    owned_nulls[3].push((None, "null_phrase"));
    let null_parts: Vec<Part<'_>> = owned_nulls.iter().map(Vec::as_slice).collect();
    let (nonzero, _, _) = run_q17_proof_case(
        "q17-nullable-nonzero",
        &null_parts,
        user_nullable(),
        200,
        Some(false),
        |s| {
            override_per_file_null_stats(s, |idx| {
                Some(Precision::Exact(usize::from(idx == 2 || idx == 3)))
            });
            override_scan_null_stats(
                s,
                two_col_null_stats(Precision::Exact(2), Precision::Absent),
            );
        },
    )
    .await;
    assert_eq!(nonzero.scanned, 0);
    assert!(nonzero.rows.contains(&(None, "null_phrase".to_owned(), 2)));

    let field_id_field = user_nullable().with_metadata(std::collections::HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "1".to_owned(),
    )]));
    let (field_id_cold, fid_lookups, _) =
        run_q17_proof_case("q17-field-id-cold", parts, field_id_field, 2, None, |s| {
            override_per_file_null_stats(s, |_| Some(Precision::Exact(0)));
        })
        .await;
    assert_eq!(
        field_id_cold.scanned, 0,
        "cold PARQUET_FIELD_ID column must still be refused by leading_name_is_stable"
    );
    assert!(
        fid_lookups >= 1,
        "independent field-identity guard must exercise lookup_cached_opened_vortex_file"
    );
}

/// Exercises Q17-shaped `zone_walk` activation, refusal, equal-minima
/// retention, reordered-projection alignment, cold-cache field-ID gating, and
/// zero proof I/O / handle-cache lookups over multi-granule Vortex files.
///
/// Cross-claim tied composite-key merging is verified by the existing
/// [`merge_sorted_groups_keeps_ties_through_the_kth_leading_key`] test.
///
/// # Panics
///
/// Panics if any activation, refusal, proof-work, tie-retention, or
/// memory-settlement assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q17_nullable_schema_exact_nonnull_zone_walk_100m() {
    let (owned, expected_k2) = q17_fixture_parts();
    let parts: Vec<Part<'_>> = owned.iter().map(Vec::as_slice).collect();
    assert_q17_activations(&parts, &expected_k2).await;
    assert_q17_refusals(&parts).await;
}

/// Building the output charges the row vector and then the columns, each
/// before allocating it: a pool one byte short of either refuses at that step
/// and keeps nothing.
///
/// # Panics
///
/// Panics if a step is not refused, or a different one is.
#[tokio::test]
async fn output_charges_rows_and_columns_before_building_them() {
    const GROUPS: usize = 64;
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let ctx = zone_table_ctx(store, "output-steps", &[&[(Some(1), "a")]], (None, 1)).await;
    let spec = plan_zone_spec(&ctx, GROUPS).await;
    let phrase = |i: i64| format!("{i:02}-{}", "p".repeat(500));
    let build = |limit: usize| {
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            limit,
        ))));
        let dyn_pool: Arc<dyn MemoryPool> = pool.clone();
        let mut res = FusedReservation::new("output_steps", &dyn_pool);
        let keys: Vec<Vec<CompositeKeyVal>> = (0_i64..)
            .take(GROUPS)
            .map(|i| vec![CompositeKeyVal::Int64(i), CompositeKeyVal::Str(phrase(i))])
            .collect();
        let key_bytes = keys
            .iter()
            .map(|key| composite_key_owned_bytes(key, key.capacity()))
            .sum::<usize>();
        let rows = GROUPS * size_of::<GroupEntry>() + key_bytes;
        let input = keys.capacity() * size_of::<Vec<CompositeKeyVal>>() + GROUPS * size_of::<i64>();
        let batch = finish_counts(&spec, keys, vec![1; GROUPS], key_bytes, &mut res);
        drop(res);
        assert_eq!(pool.reserved(), 0);
        (batch, pool.peak_reserved(), input + rows)
    };

    let (batch, peak, row_step) = build(1 << 20);
    assert_eq!(batch.expect("ample pool").num_rows(), GROUPS);
    assert!(peak > row_step, "the columns are the larger step");
    for (limit, reached) in [(row_step - 1, 0), (peak - 1, row_step)] {
        let (refused, held, _) = build(limit);
        let err = refused.expect_err("one byte short");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "{err}"
        );
        assert_eq!(held, reached, "refused at {limit}");
    }
}
