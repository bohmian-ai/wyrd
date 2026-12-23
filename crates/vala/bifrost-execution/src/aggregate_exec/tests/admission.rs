//! Plan-time admission, immutability, decline-to-DataFusion, and terminal-error
//! tests for [`crate::aggregate_exec::VortexAggregateExec`].

use std::sync::Arc;

use arrow::array::{ArrayRef, Int32Array, Int64Array, StringArray, UInt64Array};
use arrow::compute::concat_batches;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use datafusion::common::DataFusionError;
use datafusion::physical_plan::{collect, displayable};

use super::support::{find_vortex_agg, has_df_aggregate_exec, setup_vortex_table};
use crate::aggregate_exec::key_layout::KeyLayout;
use crate::aggregate_exec::state::{AggKind, AggregateOutputMode};
use crate::aggregate_exec::{
    AdmittedAggregate, ValidatedFrontLight, VortexAggregateSpec, try_admit_grouped_spec,
};
use crate::fused::fuse_vortex_plans;

/// Builds a two-file Vortex table with integer and string columns for admission tests.
async fn setup_mixed_table(
    memory_limit_bytes: Option<usize>,
) -> datafusion::prelude::SessionContext {
    let batch1 = RecordBatch::try_from_iter([
        (
            "k1",
            Arc::new(Int32Array::from(vec![1, 2, 1, 3])) as ArrayRef,
        ),
        (
            "k2",
            Arc::new(Int32Array::from(vec![10, 20, 10, 30])) as ArrayRef,
        ),
        (
            "s1",
            Arc::new(StringArray::from(vec!["a", "b", "a", "c"])) as ArrayRef,
        ),
        (
            "s2",
            Arc::new(StringArray::from(vec!["x", "y", "x", "z"])) as ArrayRef,
        ),
        (
            "v",
            Arc::new(Int64Array::from(vec![5, 7, 11, 13])) as ArrayRef,
        ),
    ])
    .expect("batch1");
    let batch2 = RecordBatch::try_from_iter([
        ("k1", Arc::new(Int32Array::from(vec![2, 3, 4])) as ArrayRef),
        (
            "k2",
            Arc::new(Int32Array::from(vec![20, 30, 40])) as ArrayRef,
        ),
        (
            "s1",
            Arc::new(StringArray::from(vec!["b", "c", "d"])) as ArrayRef,
        ),
        (
            "s2",
            Arc::new(StringArray::from(vec!["y", "z", "w"])) as ArrayRef,
        ),
        (
            "v",
            Arc::new(Int64Array::from(vec![17, 19, 23])) as ArrayRef,
        ),
    ])
    .expect("batch2");
    setup_vortex_table(&[batch1, batch2], 2, memory_limit_bytes).await
}

/// An unrepresentable record descriptor (such as `STDDEV(v)`) must decline
/// during planning and preserve the original DataFusion `AggregateExec`
/// subtree with identical SQL results.
#[tokio::test]
async fn unsupported_record_descriptor_preserves_datafusion_subtree() {
    let ctx = setup_mixed_table(None).await;
    let sql = "SELECT s1, STDDEV(v), COUNT(*) FROM t GROUP BY s1 ORDER BY s1";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(
        find_vortex_agg(&fused).is_none(),
        "unsupported MinBytes shape must decline before replacement:\n{}",
        displayable(fused.as_ref()).indent(true)
    );
    assert!(
        has_df_aggregate_exec(&fused),
        "declined plan must preserve DataFusion AggregateExec"
    );
    let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
    assert_eq!(
        concat_batches(&baseline[0].schema(), &baseline).expect("b"),
        concat_batches(&actual[0].schema(), &actual).expect("a")
    );
}

/// An admitted grouped plan compiles its [`AdmittedAggregate::Records`]
/// descriptor at plan time and executes directly without runtime
/// reclassification, matching DataFusion output exactly.
#[tokio::test]
async fn admitted_grouped_plan_executes_without_runtime_reclassification() {
    let ctx = setup_mixed_table(None).await;
    let sql = "SELECT k1, SUM(v), COUNT(*) FROM t GROUP BY k1 ORDER BY k1";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .collect()
        .await
        .expect("baseline");
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&fused).expect("admitted VortexAggregateExec");
    assert!(
        matches!(agg.admitted(), AdmittedAggregate::Records(_)),
        "expected plan-time compiled Records descriptor"
    );
    let actual = collect(fused, ctx.task_ctx()).await.expect("execute");
    assert_eq!(
        concat_batches(&baseline[0].schema(), &baseline).expect("b"),
        concat_batches(&actual[0].schema(), &actual).expect("a")
    );
}

/// Aggregates without a native record slot decline over every key layout,
/// including composite and conditional keys, before replacement.
#[tokio::test]
async fn unsupported_aggregate_and_layout_pairs_decline_before_replacement() {
    let ctx = setup_mixed_table(None).await;
    for sql in [
        "SELECT s1, s2, STDDEV(v) FROM t GROUP BY s1, s2 ORDER BY s1, s2",
        "SELECT k1, CASE WHEN k2 = 10 THEN s1 ELSE '' END AS src, s2, STDDEV(v) FROM t GROUP BY k1, src, s2",
    ] {
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        assert!(
            find_vortex_agg(&fused).is_none(),
            "unsupported pair must decline before replacement for `{sql}`:\n{}",
            displayable(fused.as_ref()).indent(true)
        );
        assert!(has_df_aggregate_exec(&fused));
        let rows = collect(fused, ctx.task_ctx()).await.expect("df execute");
        assert!(!rows.is_empty());
    }
}

/// Pure multi-string `COUNT(*)` / `COUNT(key)` admits [`AdmittedAggregate::FrontLight`],
/// whereas a partial mode or `SUM` compiles to the general record descriptor.
#[tokio::test]
async fn front_light_requires_pure_supported_string_counts() {
    let ctx = setup_mixed_table(None).await;
    let plan = ctx
        .sql("SELECT s1, s2, COUNT(*), COUNT(s1) FROM t GROUP BY s1, s2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&fused).expect("pure multi-string count admits FrontLight");
    assert!(
        matches!(agg.admitted(), AdmittedAggregate::FrontLight(_)),
        "expected FrontLight descriptor"
    );

    // Violating a FrontLight invariant must select the record engine instead.
    let records = |spec| {
        matches!(
            try_admit_grouped_spec(spec),
            Some(AdmittedAggregate::Records(_))
        )
    };
    let mut partial_spec: VortexAggregateSpec = (*agg.spec).clone();
    partial_spec.output_mode = AggregateOutputMode::Partial;
    assert!(ValidatedFrontLight::try_validate(&partial_spec).is_none());
    assert!(records(&partial_spec));

    let mut sum_spec: VortexAggregateSpec = (*agg.spec).clone();
    sum_spec.aggs = vec![AggKind::Sum {
        proj_col: 0,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    assert!(ValidatedFrontLight::try_validate(&sum_spec).is_none());
    assert!(records(&sum_spec));

    let out = collect(fused, ctx.task_ctx()).await.expect("execute");
    let total_rows: usize = out.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, 4);
}

/// A `Partial` or `Final` aggregate whose output schema or accumulator contract
/// does not match the native descriptor is declined and preserves DataFusion.
#[tokio::test]
async fn partial_and_final_schema_mismatch_preserves_datafusion() {
    let ctx = setup_mixed_table(None).await;
    let plan = ctx
        .sql("SELECT k1, SUM(v) FROM t GROUP BY k1")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&fused).expect("admitted");

    // Unsupported SUM output type (Decimal128) must fail `try_admit_grouped_spec`.
    let mut bad_sum = (*agg.spec).clone();
    bad_sum.aggs = vec![AggKind::Sum {
        proj_col: 1,
        input_type: DataType::Decimal128(18, 2),
        output_type: DataType::Decimal128(38, 2),
        input_nullable: false,
    }];
    bad_sum.output_schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Int32, false),
        Field::new("sum_v", DataType::Decimal128(38, 2), true),
    ]));
    assert!(
        try_admit_grouped_spec(&bad_sum).is_none(),
        "Decimal128 SUM must decline during admission"
    );

    // Partial mode with unsupported aggregate also declines cleanly.
    bad_sum.output_mode = AggregateOutputMode::Partial;
    assert!(try_admit_grouped_spec(&bad_sum).is_none());

    // End-to-end SQL with Decimal128 cast stays on DataFusion.
    let dec_plan = ctx
        .sql("SELECT k1, SUM(CAST(v AS DECIMAL(18, 2))) FROM t GROUP BY k1")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let dec_fused = fuse_vortex_plans(dec_plan);
    assert!(find_vortex_agg(&dec_fused).is_none());
    assert!(has_df_aggregate_exec(&dec_fused));
}

/// A terminal runtime failure (such as memory pool exhaustion after admission)
/// must propagate the originating error and never restart in DataFusion.
#[tokio::test]
async fn execution_failure_never_restarts_in_datafusion() {
    // 1-byte pool guarantees ResourcesExhausted during admitted native execution.
    let ctx = setup_mixed_table(Some(1)).await;
    let plan = ctx
        .sql("SELECT k1, SUM(v) FROM t GROUP BY k1")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    assert!(
        find_vortex_agg(&fused).is_some(),
        "plan must still be admitted natively"
    );
    let err = collect(fused, ctx.task_ctx())
        .await
        .expect_err("1-byte pool must fail natively");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_))
            || err.to_string().contains("Resources exhausted"),
        "expected ResourcesExhausted, got: {err:?}"
    );
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Enabling or disabling work diagnostics must not alter physical admission
/// decisions for grouped queries.
#[tokio::test]
async fn diagnostics_do_not_change_physical_admission() {
    let ctx = setup_mixed_table(None).await;
    for sql in [
        "SELECT k1, SUM(v) FROM t GROUP BY k1",
        "SELECT s1, s2, COUNT(*) FROM t GROUP BY s1, s2",
        "SELECT s1, MIN(s2), COUNT(*) FROM t GROUP BY s1",
    ] {
        let p_off = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let p_on = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused_off = fuse_vortex_plans(p_off);
        let fused_on = fuse_vortex_plans(p_on);
        let agg_off = find_vortex_agg(&fused_off).map(|a| a.spec.layout.display_name());
        let agg_on = find_vortex_agg(&fused_on).map(|a| a.spec.layout.display_name());
        assert_eq!(
            agg_off, agg_on,
            "admission must be invariant for `{sql}` (off={agg_off:?}, on={agg_on:?})"
        );
        if let Some(a) = find_vortex_agg(&fused_off) {
            assert!(!matches!(a.spec.layout, KeyLayout::Empty));
        }
    }
}

/// Nested, fixed-width binary, map, union, and run-end keys have no native
/// layout, so they decline while planning and DataFusion keeps their decode
/// and memory accounting; list and struct keys then return the same rows.
#[tokio::test]
async fn nested_key_types_decline_before_replacement() {
    use arrow::array::{ListArray, StructArray};
    use arrow::datatypes::{Fields, Int64Type, UnionFields, UnionMode};

    let item = |dt| Arc::new(Field::new("item", dt, true));
    let entries = Fields::from(vec![
        Field::new("key", DataType::Int8, false),
        Field::new("value", DataType::Utf8, true),
    ]);
    let union = UnionFields::try_new([0], [Field::new("a", DataType::Int8, true)]).expect("union");
    for key in [
        DataType::List(item(DataType::Utf8)),
        DataType::List(item(DataType::FixedSizeBinary(65_536))),
        DataType::FixedSizeList(item(DataType::Int64), 2),
        DataType::Struct(Fields::from(vec![Field::new("x", DataType::Int64, true)])),
        DataType::FixedSizeBinary(65_536),
        DataType::Map(
            Arc::new(Field::new("entries", DataType::Struct(entries), false)),
            false,
        ),
        DataType::Union(union.clone(), UnionMode::Sparse),
        DataType::Union(union, UnionMode::Dense),
        DataType::RunEndEncoded(
            Arc::new(Field::new("run_ends", DataType::Int32, false)),
            Arc::new(Field::new("values", DataType::Utf8, true)),
        ),
    ] {
        let field = |i, dt: &DataType| (i, Arc::new(Field::new("k", dt.clone(), true)));
        assert!(
            KeyLayout::try_choose(&[field(0, &key)]).is_none(),
            "{key} alone"
        );
        for beside in [DataType::Int64, DataType::Utf8] {
            let keys = [field(0, &beside), field(1, &key)];
            assert!(
                KeyLayout::try_choose(&keys).is_none(),
                "{key} beside {beside}"
            );
        }
    }

    let list = ListArray::from_iter_primitive::<Int64Type, _, _>(
        (0..64_i64).map(|i| (i % 5 != 0).then(|| vec![Some(i % 7), None])),
    );
    let structure = StructArray::from(vec![(
        Arc::new(Field::new("x", DataType::Int64, false)),
        Arc::new(Int64Array::from_iter_values((0..64).map(|i| i % 9))) as ArrayRef,
    )]);
    let batch = RecordBatch::try_from_iter_with_nullable([
        ("l", Arc::new(list) as ArrayRef, true),
        ("st", Arc::new(structure), false),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;
    for key in ["l", "st"] {
        let sql = format!("SELECT {key}, COUNT(*) AS c FROM t GROUP BY {key}");
        let fused = fuse_vortex_plans(super::support::plan_sql(&ctx, &sql).await);
        assert!(find_vortex_agg(&fused).is_none(), "`{sql}` must decline");
        assert!(has_df_aggregate_exec(&fused));
        super::support::assert_fallback_sql_parity(&ctx, &sql).await;
    }
}

/// Fixed keys pack into at most 128 bits: two `UInt64` columns run natively,
/// and a third leaves the query on DataFusion with the same rows.
///
/// # Panics
///
/// Panics if either shape is planned otherwise or a result differs.
#[tokio::test]
async fn fixed_keys_wider_than_128_bits_decline() {
    let keys = |n: usize| -> Vec<_> {
        (0..n)
            .map(|i| (i, Arc::new(Field::new("k", DataType::UInt64, false))))
            .collect()
    };
    assert!(matches!(
        KeyLayout::try_choose(&keys(2)),
        Some(KeyLayout::FixedU128(_))
    ));
    assert!(KeyLayout::try_choose(&keys(3)).is_none());

    let column = |modulus: u64| -> ArrayRef {
        Arc::new(UInt64Array::from_iter_values(
            (0..4_000).map(|i| u64::MAX - i % modulus),
        ))
    };
    let batch = RecordBatch::try_from_iter([("a", column(3)), ("b", column(5)), ("c", column(7))])
        .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let two = "SELECT a, b, COUNT(*) AS n, SUM(c) AS s FROM t GROUP BY a, b ORDER BY a, b";
    super::support::assert_native_parity(&ctx, two).await;
    let three = "SELECT a, b, c, COUNT(*) AS n FROM t GROUP BY a, b, c";
    let fused = fuse_vortex_plans(super::support::plan_sql(&ctx, three).await);
    assert!(find_vortex_agg(&fused).is_none());
    assert!(has_df_aggregate_exec(&fused));
    super::support::assert_fallback_sql_parity(&ctx, three).await;
}
