//! Acceptance tests for the zone-minimum walk.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, PoisonError};

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use bytes::Bytes;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::object_store::ObjectStore;
use datafusion::physical_plan::metrics::ExecutionPlanMetricsSet;
use datafusion::prelude::{SessionConfig, SessionContext};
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
use wyrd_spec::vala::api::QueryClass;

use super::super::super::FusedUnorderedLimitExec;
use super::super::super::tests::{
    nullable_user_phrase_counts, plan_fused_unordered_limit, register_vortex_table_ctx,
    write_vortex_part,
};
use super::super::execute_unordered_limit_inner;
use super::{
    CompositeKeyVal, FusedReservation, GroupEntry, ZONE_SCHEDULE_CONSUMER, cmp_key_val,
    cmp_row_val, composite_key_owned_bytes, discarded_key_bytes, extract_composite_key_val,
    merge_sorted_groups,
};
use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
use crate::oracle::fused::test_support::{PARK_WAIT, PeakTrackingPool};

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
    (pool, partitions): (Option<Arc<dyn MemoryPool>>, usize),
) -> SessionContext {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "user_id",
            DataType::Int64,
            parts.iter().flat_map(|p| p.iter()).any(|r| r.0.is_none()),
        ),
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

/// Runs [`run_zone_query_in`] on a 64 MiB pool.
///
/// # Panics
///
/// Panics if fixture setup or execution fails, or a reservation leaks.
async fn run_zone_query(dir: &str, parts: &[Part<'_>], limit: usize) -> ZoneRun {
    let pool = Arc::new(GreedyMemoryPool::new(64 << 20));
    run_zone_query_in((pool, 2), dir, parts, limit).await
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
    let plan = plan_fused_unordered_limit(&ctx, &zone_sql(limit)).await;
    let exec = plan
        .downcast_ref::<FusedUnorderedLimitExec>()
        .unwrap_or_else(|| panic!("the plan is a FusedUnorderedLimitExec"));
    let metrics = ExecutionPlanMetricsSet::new();
    let (batch, res, stats) =
        execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
            .await
            .unwrap_or_else(|e| panic!("execute: {e}"));
    let stats = stats.unwrap_or_else(|| panic!("the zone walk reports stats"));
    let scanned = stats.zone_granules_scanned.load(AtomicOrdering::Relaxed);
    let rows = nullable_user_phrase_counts(&batch);
    drop((batch, res));
    assert_eq!(pool.reserved(), 0, "the query leaked a reservation");
    ZoneRun { rows, scanned }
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
    let mut grant = OracleExecutionGrant::for_test(QueryClass::Interactive);
    grant.cancellation = cancel.clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let config = SessionConfig::new().with_target_partitions(2);
    let task_ctx = bind_test_session(config, Arc::clone(&pool), grant);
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
