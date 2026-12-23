//! Shared test fixtures and physical-plan inspection helpers for
//! [`crate::aggregate_exec`] tests.

use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::compute::{cast, concat_batches};
use arrow::datatypes::{DataType, SchemaRef};
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::datasource::source::DataSourceExec;
use datafusion::execution::memory_pool::{FairSpillPool, GreedyMemoryPool};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex_datafusion::VortexSource;

use arrow::array::ArrayRef;
use arrow::array::Float64Array;
use arrow::array::Int16Array;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::StringArray;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use datafusion::physical_plan::displayable;

use super::super::VortexAggregateExec;
use crate::fused::fuse_vortex_plans;

/// Writes `batches` into an in-memory Vortex store and returns a [`SessionContext`]
/// with table `"t"` registered over real [`VortexSource`].
///
/// # Panics
///
/// Panics if a batch cannot be written or the session cannot be built.
pub(crate) async fn setup_vortex_table(
    batches: &[RecordBatch],
    target_partitions: usize,
    memory_limit_bytes: Option<usize>,
) -> SessionContext {
    let schema = batches[0].schema();
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

    let mut file_groups = Vec::with_capacity(batches.len());
    for (idx, b) in batches.iter().enumerate() {
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(b.clone(), &b.schema())
            .expect("record batch to vortex");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex file");
        let path = format!("part-{idx}.vortex");
        let size = buf.len() as u64;
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put vortex file");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(path, size)]));
    }

    let mut rt_builder = RuntimeEnvBuilder::new();
    if let Some(limit) = memory_limit_bytes {
        rt_builder = rt_builder.with_memory_pool(Arc::new(GreedyMemoryPool::new(limit)));
    } else {
        rt_builder = rt_builder.with_memory_pool(Arc::new(FairSpillPool::new(256 * 1024 * 1024)));
    }
    let runtime = rt_builder.build_arc().expect("runtime env");
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    runtime.register_object_store(url.as_ref(), store);

    let config = SessionConfig::new().with_target_partitions(target_partitions);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let provider = TestVortexProvider {
        schema,
        object_store_url: url,
        file_groups,
        session,
        source: None,
    };
    ctx.register_table("t", Arc::new(provider))
        .expect("register table");
    ctx
}

/// Test [`datafusion::datasource::TableProvider`] serving pre-built Vortex
/// file groups through either a fresh [`VortexSource`] built from `session`
/// or an optional caller-configured `source` (such as a sealed warehouse
/// source carrying lifecycle counters).
pub(crate) struct TestVortexProvider {
    /// Schema of every file.
    pub(crate) schema: SchemaRef,
    /// Store registered with the session runtime.
    pub(crate) object_store_url: ObjectStoreUrl,
    /// Files served by each scan.
    pub(crate) file_groups: Vec<FileGroup>,
    /// Session used to build a source when `source` is absent.
    pub(crate) session: vortex::session::VortexSession,
    /// Optional pre-configured source carrying lifecycle counters or tenant wiring.
    pub(crate) source: Option<Arc<VortexSource>>,
}

impl std::fmt::Debug for TestVortexProvider {
    /// Formats schema, object-store URL, file groups, and whether a custom
    /// [`VortexSource`] is attached; omits the source value itself because
    /// [`VortexSource`] does not implement [`std::fmt::Debug`].
    ///
    /// # Errors
    ///
    /// Propagates formatting errors returned by `f`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestVortexProvider")
            .field("schema", &self.schema)
            .field("object_store_url", &self.object_store_url)
            .field("file_groups", &self.file_groups)
            .field("has_source", &self.source.is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl datafusion::datasource::TableProvider for TestVortexProvider {
    /// Returns the fixture schema.
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
    /// Reports a base table.
    fn table_type(&self) -> datafusion::datasource::TableType {
        datafusion::datasource::TableType::Base
    }
    /// Builds a [`DataSourceExec`] over `self.file_groups`, reusing
    /// `self.source` when supplied (or creating a fresh [`VortexSource`] from
    /// `self.session` otherwise), and applying optional `projection` indices
    /// and scan `limit`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if applying `projection` indices fails.
    async fn scan(
        &self,
        _state: &dyn datafusion::catalog::Session,
        projection: Option<&[usize]>,
        _filters: &[datafusion::prelude::Expr],
        limit: Option<usize>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        let source = self.source.clone().unwrap_or_else(|| {
            Arc::new(VortexSource::new(
                datafusion_datasource::TableSchema::from(Arc::clone(&self.schema)),
                self.session.clone(),
            ))
        });
        let mut builder = FileScanConfigBuilder::new(
            self.object_store_url.clone(),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(self.file_groups.clone())
        .with_projection_indices(projection.map(<[usize]>::to_vec))?;
        if let Some(l) = limit {
            builder = builder.with_limit(Some(l));
        }
        Ok(DataSourceExec::from_data_source(builder.build()))
    }
}

/// Plans `sql` with DataFusion alone and with native fusion, executes both,
/// and returns `(native plan, native rows, DataFusion rows)`, requiring that the
/// native plan contains a [`VortexAggregateExec`] so parity can never be proved
/// by a decline.
///
/// # Panics
///
/// Panics if planning or execution fails or the aggregate is not native.
pub(crate) async fn collect_native_and_baseline(
    ctx: &SessionContext,
    sql: &str,
) -> (Arc<dyn ExecutionPlan>, RecordBatch, RecordBatch) {
    let plan = || async {
        let frame = ctx.sql(sql).await.expect("sql");
        frame.create_physical_plan().await.expect("plan")
    };
    let concat = |rows: Vec<RecordBatch>, schema: SchemaRef| {
        let schema = rows.first().map_or(schema, RecordBatch::schema);
        concat_batches(&schema, &rows).expect("concat")
    };
    let baseline = plan().await;
    assert!(
        find_vortex_agg(&baseline).is_none(),
        "baseline must be DataFusion"
    );
    let expected = collect(Arc::clone(&baseline), ctx.task_ctx())
        .await
        .expect("baseline");
    let native = fuse_vortex_plans(plan().await);
    assert!(
        find_vortex_agg(&native).is_some(),
        "`{sql}` must execute natively:\n{}",
        datafusion::physical_plan::displayable(native.as_ref()).indent(true)
    );
    let actual = collect(Arc::clone(&native), ctx.task_ctx())
        .await
        .expect("native");
    (
        native,
        concat(actual, baseline.schema()),
        concat(expected, baseline.schema()),
    )
}

/// Asserts ordered, typed equality of two results column by column, comparing
/// string columns by value whichever string layout each side produced.
///
/// # Panics
///
/// Panics if row counts, column counts, types, validity, or values differ.
pub(crate) fn assert_ordered_typed_eq(actual: &RecordBatch, expected: &RecordBatch, label: &str) {
    assert_eq!(actual.num_rows(), expected.num_rows(), "{label}: row count");
    assert_eq!(
        actual.num_columns(),
        expected.num_columns(),
        "{label}: column count"
    );
    for (col, (lhs, rhs)) in actual.columns().iter().zip(expected.columns()).enumerate() {
        let is_view = |t: &DataType| matches!(t, DataType::Utf8View);
        let (lhs, rhs) = if is_view(lhs.data_type()) || is_view(rhs.data_type()) {
            (
                cast(lhs, &DataType::Utf8).expect("cast actual utf8"),
                cast(rhs, &DataType::Utf8).expect("cast expected utf8"),
            )
        } else {
            (Arc::clone(lhs), Arc::clone(rhs))
        };
        assert_eq!(lhs.data_type(), rhs.data_type(), "{label}: col {col} type");
        assert_eq!(lhs.as_ref(), rhs.as_ref(), "{label}: col {col} values");
    }
}

/// Returns a native operator metric summed over its partitions, or zero.
pub(crate) fn metric(agg: &VortexAggregateExec, name: &str) -> usize {
    let metrics = agg.metrics().expect("operator metrics");
    metrics.sum_by_name(name).map_or(0, |m| m.as_usize())
}

/// Fuses only the `AggregateMode::Partial` nodes of `plan`, as a distributed
/// follower does, so DataFusion's own `Final` consumes native partial state.
pub(crate) fn fuse_partial_only(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};

    plan.transform_down(|node| {
        if node
            .downcast_ref::<AggregateExec>()
            .is_some_and(|agg| *agg.mode() == AggregateMode::Partial)
        {
            return Ok(Transformed::yes(fuse_vortex_plans(node)));
        }
        Ok(Transformed::no(node))
    })
    .expect("transform")
    .data
}

/// Asserts that native partial state, finalized by DataFusion as in a
/// distributed plan, produces the baseline rows of `sql`.
///
/// # Panics
///
/// Panics if planning or execution fails, no native operator produces partial
/// state, or the results differ.
pub(crate) async fn assert_partial_parity(ctx: &SessionContext, sql: &str) {
    let distributed = fuse_partial_only(plan_sql(ctx, sql).await);
    let explain = displayable(distributed.as_ref()).indent(true).to_string();
    assert!(
        has_native_partial(&distributed),
        "`{sql}` must produce native partial state:\n{explain}"
    );
    let baseline = collect(plan_sql(ctx, sql).await, ctx.task_ctx())
        .await
        .expect("baseline");
    let distributed = collect(distributed, ctx.task_ctx())
        .await
        .expect("distributed");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&distributed),
        "Partial -> Final parity mismatch for `{sql}`\nplan:\n{explain}"
    );
}

/// Recursively locates the first [`VortexAggregateExec`] in `plan`.
#[must_use]
pub(crate) fn find_vortex_agg(plan: &Arc<dyn ExecutionPlan>) -> Option<&VortexAggregateExec> {
    if let Some(agg) = plan.downcast_ref::<VortexAggregateExec>() {
        return Some(agg);
    }
    for child in plan.children() {
        if let Some(found) = find_vortex_agg(child) {
            return Some(found);
        }
    }
    None
}

/// Returns `true` if `plan` contains a DataFusion `AggregateExec`.
#[must_use]
pub(crate) fn has_df_aggregate_exec(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if plan
        .downcast_ref::<datafusion::physical_plan::aggregates::AggregateExec>()
        .is_some()
    {
        return true;
    }
    plan.children().iter().any(|c| has_df_aggregate_exec(c))
}

/// Converts RecordBatches into sorted canonical text rows for order-independent parity checks.
pub(crate) fn batches_to_sorted_lines(batches: &[RecordBatch]) -> Vec<String> {
    let mut rows = Vec::new();
    for batch in batches {
        let formatters: Vec<_> = batch
            .columns()
            .iter()
            .map(|c| {
                arrow::util::display::ArrayFormatter::try_new(
                    c.as_ref(),
                    &arrow::util::display::FormatOptions::default(),
                )
                .expect("formatter")
            })
            .collect();
        for r in 0..batch.num_rows() {
            let vals: Vec<String> = formatters.iter().map(|f| f.value(r).to_string()).collect();
            rows.push(vals.join("|"));
        }
    }
    rows.sort();
    rows
}

/// Builds a rich multi-type test batch exercising all 7 KeyLayouts, NULLs, `""`, and numeric widths.
pub(crate) fn build_test_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k_i32_nn", DataType::Int32, false),
        Field::new("k_i32_null", DataType::Int32, true),
        Field::new("k_i64_nn", DataType::Int64, false),
        Field::new("k_i64_null", DataType::Int64, true),
        Field::new("k_str", DataType::Utf8, true),
        Field::new("k_str2", DataType::Utf8, true),
        Field::new("v_i16", DataType::Int16, true),
        Field::new("v_i32", DataType::Int32, true),
        Field::new("v_i64", DataType::Int64, true),
        Field::new("v_f64", DataType::Float64, true),
    ]));

    let n = 400;
    let mut cols = build_test_batch_key_cols(n);
    cols.extend(build_test_batch_value_cols(n));
    RecordBatch::try_new(schema, cols).expect("build batch")
}

/// Plans `sql` with DataFusion alone. Each execution needs its own plan: a
/// `SortExec` with a fetch keeps the threshold of its first run.
///
/// # Panics
///
/// Panics if parsing or planning fails.
pub(crate) async fn plan_sql(ctx: &SessionContext, sql: &str) -> Arc<dyn ExecutionPlan> {
    let frame = ctx.sql(sql).await.expect("parse sql");
    frame.create_physical_plan().await.expect("create plan")
}

/// Returns whether a native operator produces partial state in `plan`.
#[must_use]
pub(crate) fn has_native_partial(plan: &Arc<dyn ExecutionPlan>) -> bool {
    let shape = displayable(plan.as_ref()).indent(false).to_string();
    shape.lines().map(str::trim_start).any(|line| {
        (line.starts_with("Vortex") || line.starts_with("Fused")) && line.contains("mode=Partial")
    })
}

/// Executes `sql` with DataFusion alone and with native fusion, asserting that
/// one fused operator shows every comma-separated part of `owner` (its name or
/// layout, and any pushed bound) and exact row-by-row output parity.
///
/// # Panics
///
/// Panics if planning or execution fails, another operator owns the shape, or
/// the results differ.
pub(crate) async fn assert_sql_parity(ctx: &SessionContext, sql: &str, owner: &str) {
    let baseline_plan = plan_sql(ctx, sql).await;
    let fused_plan = fuse_vortex_plans(plan_sql(ctx, sql).await);
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        explain
            .lines()
            .any(|line| owner.split(", ").all(|part| line.contains(part))),
        "`{sql}` must be owned by `{owner}`:\n{explain}"
    );
    let baseline = collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline exec");
    let fused = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("fused exec");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&fused),
        "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
    );
}

/// Executes `sql` against both DataFusion's baseline plan and the post-fusion
/// plan without requiring a fused operator (for declined fallback shapes),
/// asserting exact row-by-row output parity.
pub(crate) async fn assert_fallback_sql_parity(ctx: &SessionContext, sql: &str) {
    let base_plan = plan_sql(ctx, sql).await;
    let fused_plan = fuse_vortex_plans(plan_sql(ctx, sql).await);
    assert_eq!(
        batches_to_sorted_lines(&collect(base_plan, ctx.task_ctx()).await.expect("base")),
        batches_to_sorted_lines(&collect(fused_plan, ctx.task_ctx()).await.expect("fused")),
        "fallback SQL parity mismatch for `{sql}`"
    );
}

/// Executes a global scalar `sql` query against DataFusion's baseline plan and
/// the fused plan, asserting that it fuses into [`FusedScalarAggregateExec`]
/// with exact row-by-row output parity.
pub(crate) async fn assert_fused_scalar_parity(ctx: &SessionContext, sql: &str) {
    let baseline_plan = plan_sql(ctx, sql).await;
    let fused_plan = fuse_vortex_plans(plan_sql(ctx, sql).await);
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("FusedScalarAggregateExec"),
        "scalar aggregate `{sql}` must fuse into FusedScalarAggregateExec:\n{explain}"
    );
    let baseline = collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline exec");
    let fused = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("fused exec");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&fused),
        "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
    );
}

/// Builds the six key columns (`k_i32_*`, `k_i64_*`, `k_str*`) for [`build_test_batch`].
///
/// # Panics
///
/// Panics if integer conversions fail.
pub(crate) fn build_test_batch_key_cols(n: i32) -> Vec<ArrayRef> {
    let k_i32_nn: Vec<i32> = (0..n).map(|i| i % 7).collect();
    let k_i32_null: Vec<Option<i32>> = (0..n)
        .map(|i| if i % 9 == 0 { None } else { Some(i % 5) })
        .collect();
    let k_i64_nn: Vec<i64> = (0..n).map(|i| i64::from(i % 11) * 1000).collect();
    let k_i64_null: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 8 == 0 {
                None
            } else {
                Some(i64::from(i % 6) * 10_000_000_000)
            }
        })
        .collect();
    let k_str: Vec<Option<String>> = (0..n)
        .map(|i| match i % 6 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("short".to_owned()),
            3 => Some("exactly12chr".to_owned()),
            4 => Some("a_much_longer_string_exceeding_12_bytes_alpha".to_owned()),
            _ => Some("a_much_longer_string_exceeding_12_bytes_beta!".to_owned()),
        })
        .collect();
    let k_str2: Vec<Option<String>> = (0..n)
        .map(|i| match i % 4 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("tag_a".to_owned()),
            _ => Some("longer_second_string_key_value".to_owned()),
        })
        .collect();
    vec![
        Arc::new(Int32Array::from(k_i32_nn)) as ArrayRef,
        Arc::new(Int32Array::from(k_i32_null)),
        Arc::new(Int64Array::from(k_i64_nn)),
        Arc::new(Int64Array::from(k_i64_null)),
        Arc::new(StringArray::from(k_str)),
        Arc::new(StringArray::from(k_str2)),
    ]
}

/// Builds the four numeric aggregate columns (`v_i16`, `v_i32`, `v_i64`, `v_f64`)
/// for [`build_test_batch`].
pub(crate) fn build_test_batch_value_cols(n: i32) -> Vec<ArrayRef> {
    let v_i16: Vec<Option<i16>> = (0..n)
        .map(|i| {
            if i % 13 == 0 {
                None
            } else {
                Some((i % 50) as i16)
            }
        })
        .collect();
    let v_i32: Vec<Option<i32>> = (0..n)
        .map(|i| if i % 10 == 0 { None } else { Some(i * 3) })
        .collect();
    let v_i64: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 12 == 0 {
                None
            } else {
                Some(i64::from(i) * 17)
            }
        })
        .collect();
    let v_f64: Vec<Option<f64>> = (0..n)
        .map(|i| {
            if i % 15 == 0 {
                None
            } else {
                Some(f64::from(i) * 0.5)
            }
        })
        .collect();
    vec![
        Arc::new(Int16Array::from(v_i16)) as ArrayRef,
        Arc::new(Int32Array::from(v_i32)),
        Arc::new(Int64Array::from(v_i64)),
        Arc::new(Float64Array::from(v_f64)),
    ]
}

/// Runs `sql`, which must order its result completely, natively and on
/// DataFusion; requires equal rows and full release of the query pool.
///
/// # Panics
///
/// Panics if the plan is not native, the rows differ, or a charge remains.
pub(crate) async fn assert_native_parity(ctx: &SessionContext, sql: &str) {
    let (plan, actual, expected) = collect_native_and_baseline(ctx, sql).await;
    assert!(actual.num_rows() > 0, "`{sql}` returned nothing to compare");
    assert_ordered_typed_eq(&actual, &expected, sql);
    drop((plan, actual, expected));
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0, "`{sql}`");
}

/// Runs `sql` natively and requires typed memory exhaustion that leaves the
/// query pool empty.
///
/// # Panics
///
/// Panics if the plan is not native, the query fits, or a charge remains.
pub(crate) async fn assert_native_refusal(ctx: &SessionContext, sql: &str) {
    let plan = fuse_vortex_plans(plan_sql(ctx, sql).await);
    assert!(find_vortex_agg(&plan).is_some(), "`{sql}` must be native");
    let err = collect(plan, ctx.task_ctx())
        .await
        .expect_err("pool is too small");
    assert!(
        matches!(
            err.find_root(),
            datafusion::error::DataFusionError::ResourcesExhausted(_)
        ),
        "`{sql}`: {err}"
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0, "`{sql}`");
}
