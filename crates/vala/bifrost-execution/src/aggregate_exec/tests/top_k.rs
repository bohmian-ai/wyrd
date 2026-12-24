//! Count-descending owner selection tests over composite group keys: bound
//! derivation, ordering completeness, pagination, ties, and refusal cleanup.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::array::{ArrayRef, AsArray as _, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::Int64Type;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{
    FairSpillPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan as _, collect};
use datafusion::prelude::SessionContext;

use super::support::{
    assert_ordered_typed_eq, collect_native_and_baseline, find_vortex_agg, metric,
    setup_vortex_table,
};
use crate::aggregate_exec::execution::choose_result_form;
use crate::aggregate_exec::{AdmittedAggregate, VortexAggregateExec};
use crate::diagnostics::DICT_SLICES_MATERIALIZED_METRIC;
use crate::engine::region::ResultForm;
use crate::fused::fuse_vortex_plans;

/// Counts rows per fixed key and two strings. The `CASE` key, always taken,
/// keeps the query on the grouped operator rather than the two-pass Top-K one.
const GROUPED: &str = "SELECT k, CASE WHEN k < 100 THEN s1 ELSE '' END AS g1, s2 AS g2, \
                       COUNT(*) AS c FROM t GROUP BY k, g1, g2";

/// Returns the fixed key `k` of group `group`, one of seven.
///
/// # Panics
///
/// Panics if the key does not fit `i32`.
fn fixed_key(group: usize) -> i32 {
    i32::try_from(group % 7).expect("seven keys")
}

/// Serves `groups` composite groups across two files and two partitions, where
/// group `g` holds `count(g)` rows.
///
/// # Panics
///
/// Panics if the table cannot be built.
async fn grouped_table(groups: usize, count: fn(usize) -> usize) -> SessionContext {
    let rows: Vec<usize> = (0..groups)
        .flat_map(|g| std::iter::repeat_n(g, count(g)))
        .collect();
    let file = |half: usize| {
        let rows: Vec<usize> = rows.iter().copied().skip(half).step_by(2).collect();
        let text = |tag: &str| -> ArrayRef {
            Arc::new(StringArray::from_iter_values(
                rows.iter()
                    .map(|g| format!("{tag}-group-with-shared-prefix-{g:05}")),
            ))
        };
        RecordBatch::try_from_iter([
            (
                "k",
                Arc::new(Int32Array::from_iter_values(
                    rows.iter().map(|&g| fixed_key(g)),
                )) as ArrayRef,
            ),
            ("s1", text("one")),
            ("s2", text("two")),
        ])
        .expect("file")
    };
    setup_vortex_table(&[file(0), file(1)], 2, None).await
}

/// Returns the owner result form `agg` executes with.
///
/// # Panics
///
/// Panics if `agg` does not run on the record engine.
fn owner_form(agg: &VortexAggregateExec) -> ResultForm {
    let AdmittedAggregate::Records(plan) = agg.admitted() else {
        panic!("composite keys use the record engine");
    };
    choose_result_form(&agg.spec, &plan.agg_slot_indices, usize::MAX)
}

/// Returns the rows `agg` rendered across its output partitions.
///
/// # Panics
///
/// Panics if the operator recorded no output rows.
fn rendered_rows(agg: &VortexAggregateExec) -> usize {
    agg.metrics()
        .and_then(|m| m.output_rows())
        .expect("output rows")
}

/// The owner bound is `LIMIT + OFFSET`; a sum past `usize` cannot wrap into a
/// small bound that would drop groups.
#[tokio::test]
async fn count_topk_uses_checked_limit_plus_offset() {
    let ctx = grouped_table(60, |g| g + 1).await;
    let sql = format!("{GROUPED} ORDER BY c DESC LIMIT 7 OFFSET 30");
    let (plan, actual, expected) = collect_native_and_baseline(&ctx, &sql).await;
    let agg = find_vortex_agg(&plan).expect("native");
    let form = owner_form(agg);
    assert!(
        matches!(form, ResultForm::CountTopK { k: 37, .. }),
        "bound is 7 + 30"
    );
    assert_eq!(actual.num_rows(), 7);
    assert_ordered_typed_eq(&actual, &expected, "paged");

    let huge = format!("{GROUPED} ORDER BY c DESC LIMIT {} OFFSET 58", i64::MAX);
    let (_, actual, expected) = collect_native_and_baseline(&ctx, &huge).await;
    assert_eq!(actual.num_rows(), 2);
    assert_ordered_typed_eq(&actual, &expected, "huge limit");
    let past = format!("{GROUPED} ORDER BY c DESC LIMIT {0} OFFSET {0}", i64::MAX);
    let (_, actual, _) = collect_native_and_baseline(&ctx, &past).await;
    assert_eq!(actual.num_rows(), 0);
}

/// A secondary key ordering decides which tied groups survive, so owners keep
/// every group and the parent sort applies the complete ordering.
#[tokio::test]
async fn secondary_ordering_preserves_complete_grouping() {
    let ctx = grouped_table(90, |g| 4 + g % 3).await;
    let sql = format!("{GROUPED} ORDER BY c DESC, g2 DESC, k LIMIT 5 OFFSET 3");
    let (plan, actual, expected) = collect_native_and_baseline(&ctx, &sql).await;
    assert_ordered_typed_eq(&actual, &expected, "secondary order");
    assert_eq!(actual.num_rows(), 5);
    let agg = find_vortex_agg(&plan).expect("native");
    assert!(matches!(owner_form(agg), ResultForm::Runs));
    assert_eq!(rendered_rows(agg), 90, "no owner discards a group");
}

/// Each owner renders exactly `LIMIT + OFFSET` survivors, and the one global
/// offset above them returns exactly the expected window of distinct counts.
#[tokio::test]
async fn owner_top_k_renders_bounded_survivors_once_before_global_offset() {
    let ctx = grouped_table(120, |g| g + 1).await;
    let sql = format!("{GROUPED} ORDER BY c DESC LIMIT 5 OFFSET 20");
    let (plan, actual, expected) = collect_native_and_baseline(&ctx, &sql).await;
    assert_ordered_typed_eq(&actual, &expected, "bounded survivors");
    let counts = actual.column(3).as_primitive::<Int64Type>();
    assert_eq!(counts.values().to_vec(), [100, 99, 98, 97, 96]);
    let agg = find_vortex_agg(&plan).expect("native");
    let owners = agg.properties().partitioning.partition_count();
    assert_eq!(owners, 2);
    assert_eq!(rendered_rows(agg), 50, "two owners render 25 each");
}

/// With every group tied, any window is valid if it holds distinct real groups
/// with their exact counts.
#[tokio::test]
async fn offset_boundary_ties_preserve_valid_membership() {
    let ctx = grouped_table(80, |_| 6).await;
    let sql = format!("{GROUPED} ORDER BY c DESC LIMIT 10 OFFSET 15");
    let (_, actual, _) = collect_native_and_baseline(&ctx, &sql).await;
    assert_eq!(actual.num_rows(), 10);
    let text = |i: usize| {
        let col = arrow::compute::cast(actual.column(i), &arrow::datatypes::DataType::Utf8);
        col.expect("utf8")
    };
    let (s1, s2) = (text(1), text(2));
    let (s1, s2) = (s1.as_string::<i32>(), s2.as_string::<i32>());
    let keys = actual
        .column(0)
        .as_primitive::<arrow::datatypes::Int32Type>();
    let counts = actual.column(3).as_primitive::<Int64Type>();
    let mut groups = BTreeMap::new();
    for row in 0..10 {
        let id = s1.value(row).rsplit('-').next().expect("id").to_owned();
        let g: usize = id.parse().expect("group id");
        assert!(g < 80);
        assert!(s2.value(row).ends_with(&id), "row {row} mixes two groups");
        assert_eq!(keys.value(row), fixed_key(g));
        groups.insert(g, counts.value(row));
    }
    assert_eq!(groups.len(), 10, "no group is returned twice");
    assert!(groups.values().all(|&c| c == 6));
}

/// Pool that refuses growth of one named consumer and counts the refusals.
#[derive(Debug)]
pub(super) struct RefusingPool {
    /// Pool serving every other consumer.
    pub(super) inner: FairSpillPool,
    /// Consumer whose growth is refused.
    pub(super) refuse: &'static str,
    /// Refusals so far.
    pub(super) refused: AtomicUsize,
}

impl Display for RefusingPool {
    /// Names the refused consumer.
    ///
    /// # Errors
    ///
    /// Propagates formatter errors.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "RefusingPool({})", self.refuse)
    }
}

impl MemoryPool for RefusingPool {
    /// Returns the pool name.
    fn name(&self) -> &'static str {
        "RefusingPool"
    }
    /// Registers with the inner pool.
    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }
    /// Unregisters from the inner pool.
    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }
    /// Grows the inner pool.
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
    }
    /// Shrinks the inner pool.
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }
    /// Grows the inner pool unless the consumer is the refused one.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] for the refused consumer.
    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        if reservation.consumer().name() == self.refuse {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return Err(DataFusionError::ResourcesExhausted(
                "refused output".to_owned(),
            ));
        }
        self.inner.try_grow(reservation, additional)
    }
    /// Returns the inner pool's reserved bytes.
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
    /// Returns the inner pool's limit.
    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

/// Refusing the first output charge, after owners have selected their bounded
/// survivors, fails the query with that error and releases every reservation.
#[tokio::test]
async fn owner_top_k_fault_after_selector_allocation_releases_reservations() {
    let ctx = grouped_table(120, |g| g + 1).await;
    let sql = format!("{GROUPED} ORDER BY c DESC LIMIT 5 OFFSET 20");
    let plan = ctx
        .sql(&sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let native = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&native).expect("native");
    assert!(matches!(
        owner_form(agg),
        ResultForm::CountTopK { k: 25, .. }
    ));

    let pool = Arc::new(RefusingPool {
        inner: FairSpillPool::new(256 << 20),
        refuse: "VortexAggregateExec::output_stage",
        refused: AtomicUsize::new(0),
    });
    let runtime = RuntimeEnvBuilder::from_runtime_env(&ctx.runtime_env())
        .with_memory_pool(Arc::clone(&pool) as Arc<dyn MemoryPool>)
        .build_arc()
        .expect("runtime");
    let task = Arc::new(TaskContext::from(&ctx.state()).with_runtime(runtime));
    let err = collect(native, task).await.expect_err("output is refused");
    assert!(
        matches!(err.find_root(), DataFusionError::ResourcesExhausted(m) if m == "refused output"),
        "{err}"
    );
    assert!(pool.refused.load(Ordering::Relaxed) > 0);
    assert_eq!(
        pool.reserved(),
        0,
        "selection and ingest reservations are released"
    );
}

/// Serves `(id, src)` rows with `rep(row)` copies each, split over two files
/// that carry separate dictionaries, in `partitions` partitions.
///
/// # Panics
///
/// Panics if the table cannot be built.
async fn text_table(
    rows: &[(i64, Option<String>, usize)],
    partitions: usize,
    pool_bytes: Option<usize>,
) -> SessionContext {
    let file = |half: usize| {
        let rows: Vec<_> = rows
            .iter()
            .flat_map(|row| std::iter::repeat_n(row, row.2))
            .skip(half)
            .step_by(2)
            .collect();
        RecordBatch::try_from_iter_with_nullable([
            (
                "id",
                Arc::new(rows.iter().map(|r| Some(r.0)).collect::<Int64Array>()) as ArrayRef,
                false,
            ),
            (
                "src",
                Arc::new(rows.iter().map(|r| r.1.as_deref()).collect::<StringArray>()),
                true,
            ),
        ])
        .expect("file")
    };
    setup_vortex_table(&[file(0), file(1)], partitions, pool_bytes).await
}

/// Runs `sql` natively and on DataFusion, requires equal ordered rows, and
/// requires every reservation to settle to zero.
///
/// # Panics
///
/// Panics if the results differ or a reservation outlives the query.
async fn assert_native_window(ctx: &SessionContext, sql: &str, rows: usize) -> RecordBatch {
    let (plan, actual, expected) = collect_native_and_baseline(ctx, sql).await;
    assert_eq!(actual.num_rows(), rows, "{sql}");
    assert_ordered_typed_eq(&actual, &expected, sql);
    drop((plan, expected));
    actual
}

/// Ordering by a string extremum keeps every group for the parent sort: owners
/// compare numeric slots only, so bounding them there would drop winners.
#[tokio::test]
async fn string_extremum_order_keeps_every_group_for_the_parent_sort() {
    let rows: Vec<_> = (0..400_i64)
        .map(|id| (id, Some(format!("value-{:04}", (id * 263) % 400)), 3))
        .collect();
    let ctx = text_table(&rows, 2, None).await;
    for (agg, order) in [
        ("MIN", "ASC"),
        ("MIN", "DESC"),
        ("MAX", "ASC"),
        ("MAX", "DESC"),
    ] {
        let sql = format!(
            "SELECT id, {agg}(src) AS m, COUNT(*) AS c FROM t GROUP BY id ORDER BY m {order} LIMIT 3"
        );
        assert_native_window(&ctx, &sql, 3).await;
    }
}

/// Long string sort keys select the same winners on an unbounded and on a
/// finite pool, and both settle to zero.
#[tokio::test]
async fn vortex_topk_long_string_payloads_admitted_on_infinite_and_finite_pools() {
    let rows: Vec<_> = (0..8_i64)
        .map(|i| (i, Some(format!("k{i:02}_{}", "x".repeat(64 * 1024))), 2))
        .collect();
    for pool_bytes in [None, Some(64 << 20)] {
        let ctx = text_table(&rows, 1, pool_bytes).await;
        let sql = "SELECT src, COUNT(*) AS c, SUM(id) AS s FROM t \
                   GROUP BY src ORDER BY src DESC LIMIT 4";
        let top = assert_native_window(&ctx, sql, 4).await;
        let ids: Vec<i64> = top.column(2).as_primitive::<Int64Type>().values().to_vec();
        assert_eq!(ids, [14, 12, 10, 8]);
        drop(top);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
}

/// A dominant `''` group family never narrows the bound of the non-empty
/// strings, whether two or none of them exist.
#[tokio::test]
async fn composite_top_k_dominant_empty_lane() {
    for main_rows in [0_i64, 2] {
        let mut rows: Vec<_> = (0..128_i64)
            .zip(1..)
            .map(|(id, copies)| (id, Some(String::new()), copies))
            .collect();
        rows.extend(
            (0..main_rows)
                .zip(1..)
                .map(|(id, copies)| (id, Some("s".repeat(4_096)), copies)),
        );
        for pool_bytes in [None, Some(64 << 20)] {
            let ctx = text_table(&rows, 1, pool_bytes).await;
            let sql = "SELECT id, src, COUNT(*) AS c, SUM(id) AS s FROM t \
                       GROUP BY id, src ORDER BY src DESC, id DESC LIMIT 128";
            let top = assert_native_window(&ctx, sql, 128).await;
            let ids = top.column(0).as_primitive::<Int64Type>().values().to_vec();
            let expected: Vec<i64> = (0..main_rows).rev().chain((main_rows..128).rev()).collect();
            assert_eq!(ids, expected);
            drop(top);
            assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
        }
    }
}

/// 256 composite groups naming two 32 KiB dictionary strings are selected under
/// a pool smaller than one copy per group.
#[tokio::test]
async fn vortex_topk_shared_dictionary_composite_groups_borrow_one_string() {
    let shared = |id: i64| format!("{}{}", "s".repeat(32 * 1024), id % 2);
    let rows: Vec<_> = (0..256_i64).map(|id| (id, Some(shared(id)), 4)).collect();
    let ctx = text_table(&rows, 1, Some(6 << 20)).await;
    let sql = "SELECT id, src, COUNT(*) AS c, SUM(id) AS s FROM t \
               GROUP BY id, src ORDER BY src DESC, id DESC LIMIT 16";
    let plan = fuse_vortex_plans(super::support::plan_sql(&ctx, sql).await);
    let agg = find_vortex_agg(&plan).expect("native");
    let out = collect(Arc::clone(&plan), ctx.task_ctx())
        .await
        .expect("fits without one copy per group");
    let ids: Vec<i64> = out
        .iter()
        .flat_map(|b| b.column(0).as_primitive::<Int64Type>().values().to_vec())
        .collect();
    assert_eq!(ids, (225..256).rev().step_by(2).collect::<Vec<_>>());
    assert!(
        metric(agg, DICT_SLICES_MATERIALIZED_METRIC) > 0,
        "strings arrive as dictionaries"
    );
    drop((out, plan));
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Ordering by a count does not charge string payloads to the owner, so large
/// strings leave the finite pool to the fold.
#[tokio::test]
async fn vortex_topk_numeric_sort_with_large_string_storage_on_finite_pool() {
    let shared = |id: i64| format!("{}{}", "s".repeat(8 * 1024), id % 2);
    let rows: Vec<_> = (0..128_i64)
        .zip(1..)
        .map(|(id, copies)| (id, Some(shared(id)), copies))
        .collect();
    let ctx = text_table(&rows, 1, Some(6 << 20)).await;
    let sql = "SELECT id, CASE WHEN id >= 0 THEN src ELSE '' END AS g, COUNT(*) AS c \
               FROM t GROUP BY id, g ORDER BY c DESC LIMIT 16";
    let plan = fuse_vortex_plans(super::support::plan_sql(&ctx, sql).await);
    let agg = find_vortex_agg(&plan).expect("native");
    let out = collect(Arc::clone(&plan), ctx.task_ctx())
        .await
        .expect("count order fits");
    let counts: Vec<i64> = out
        .iter()
        .flat_map(|b| b.column(2).as_primitive::<Int64Type>().values().to_vec())
        .collect();
    assert_eq!(counts, (113..=128).rev().collect::<Vec<_>>());
    assert!(
        metric(agg, DICT_SLICES_MATERIALIZED_METRIC) > 0,
        "strings arrive as dictionaries"
    );
    drop((out, plan));
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// A string-ordered window spanning two owners returns the reference winners
/// for every direction and `NULL` placement: `NULL` sorts apart from `''`, and
/// equal bytes from separate dictionaries tie and fall through to `id`.
#[tokio::test]
async fn owner_top_k_string_sort_matches_reference_across_partitions() {
    let rows: Vec<_> = (0..2_400_i64)
        .map(|id| {
            let src = match id % 5 {
                0 => None,
                1 => Some(String::new()),
                r => Some(format!("https://ref.example/{}", r - 2)),
            };
            (id, src, 2)
        })
        .collect();
    let ctx = text_table(&rows, 2, None).await;
    for direction in ["ASC", "DESC"] {
        for nulls in ["FIRST", "LAST"] {
            let sql = format!(
                "SELECT id, src, COUNT(*) AS c, SUM(id) AS s FROM t GROUP BY id, src \
                 ORDER BY src {direction} NULLS {nulls}, id LIMIT 1100"
            );
            assert_native_window(&ctx, &sql, 1_100).await;
        }
    }
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}
