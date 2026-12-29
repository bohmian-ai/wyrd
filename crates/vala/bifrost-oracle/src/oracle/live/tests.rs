use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
use datafusion::physical_optimizer::filter_pushdown::FilterPushdown;
use wyrd_spec::vala::api::WorkerScanStats;

use super::*;
use crate::oracle::dispatcher::{NativeCompletion, NativeOutputTally};
use crate::oracle::exec::tests::FIXTURE_TIME_COLUMN;
use datafusion::physical_plan::filter::FilterExec;

/// A static query filter pushed to the live leaf replaces the leader's
/// `FilterExec` and ships on every fragment as the placeholder's exact
/// filter.
///
/// # Panics
/// Panics when pushdown keeps the leader's filter, leaves the leaf without
/// the predicate, or the fragment's placeholder carries no filter.
#[test]
fn pushed_filter_ships_on_the_fragment_as_an_exact_requirement() {
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use datafusion::physical_optimizer::filter_pushdown::FilterPushdown;
    use datafusion_proto::protobuf::{PhysicalPlanNode, physical_plan_node::PhysicalPlanType};
    use prost::Message as _;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let leaf = Arc::new(LiveScribeExec::new(
        crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7()),
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        Arc::clone(&schema),
        1,
    ));
    let predicate: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("v", 0)),
        datafusion::logical_expr::Operator::Gt,
        Arc::new(Literal::new(3_i64.into())),
    ));
    let plan = FilterPushdown::new()
        .optimize(
            Arc::new(FilterExec::try_new(predicate, leaf).expect("filter plans")),
            &ConfigOptions::default(),
        )
        .expect("pushdown runs");

    let live = plan
        .downcast_ref::<LiveScribeExec>()
        .expect("the exact filter moves into the live leaf");
    assert!(live.predicate.is_some(), "the leaf took the pushed filter");
    let (fragment, _) = live
        .fragment(&live.routes.routes[0], 0)
        .expect("the fragment encodes");
    let root = PhysicalPlanNode::decode(fragment.physical_plan_bytes.as_slice())
        .expect("the fragment plan decodes");
    let Some(PhysicalPlanType::Extension(extension)) = root.physical_plan_type else {
        panic!("the fragment ships only its placeholder");
    };
    assert!(
        crate::oracle::codec::OraclePhysicalExtensionCodec::preflight_extension(&extension.node)
            .expect("the placeholder payload decodes")
            .filter
            .is_some(),
        "the placeholder carries the exact filter"
    );
}

/// A sorted published sibling of a live leaf stays sorted across the
/// boundary the rule places above it, so a merge over the union still
/// receives ordered inputs and the plan passes `DataFusion`'s sanity check.
///
/// # Panics
/// Panics when a fixture cannot be built, the rule fails, or the
/// rewritten published branch loses its `v ASC` ordering.
#[test]
fn boundary_keeps_a_sorted_sibling_sorted() {
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use datafusion::physical_optimizer::sanity_checker::check_plan_tree_sanity;
    use datafusion::physical_plan::sorts::sort::SortExec;
    use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
    use datafusion::physical_plan::union::UnionExec;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let ordering = LexOrdering::new([PhysicalSortExpr::new_default(Arc::new(Column::new("v", 0)))])
        .expect("one sort key orders");
    let batch = |values: Vec<i64>| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(values))],
        )
        .expect("the batch builds")
    };
    let sorted = |input: Arc<dyn ExecutionPlan>| -> Arc<dyn ExecutionPlan> {
        Arc::new(SortExec::new(ordering.clone(), input).with_preserve_partitioning(true))
    };
    let published = MemorySourceConfig::try_new_exec(
        &[vec![batch(vec![1, 2])], vec![batch(vec![4])]],
        Arc::clone(&schema),
        None,
    )
    .expect("the published scan builds");
    let live = Arc::new(LiveScribeExec::new(
        crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7()),
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        Arc::clone(&schema),
        1,
    ));
    let plan: Arc<dyn ExecutionPlan> = Arc::new(SortPreservingMergeExec::new(
        ordering.clone(),
        UnionExec::try_new(vec![sorted(published), sorted(live)]).expect("the union plans"),
    ));

    let options = ConfigOptions::default();
    let rewritten = LiveUnionBoundary
        .optimize(plan, &options)
        .expect("the boundary applies");
    let union = rewritten.children()[0];
    assert_eq!(
        union.children()[0].properties().output_ordering(),
        Some(&ordering),
        "the published branch stays sorted"
    );
    check_plan_tree_sanity(&rewritten, &options.optimizer)
        .expect("the merge still receives sorted inputs");
}

/// A literal the leaf absorbs from the projection above it is still known to
/// be constant, so a sort by it that was planned away stays unneeded: a
/// `UNION ALL` ordered by the tag of its branches still plans when one
/// branch is live.
///
/// # Panics
/// Panics when the leaf refuses the projection or forgets the constant.
#[test]
fn an_absorbed_literal_stays_constant() {
    use datafusion::physical_expr::PhysicalSortExpr;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_plan::projection::{ProjectionExec, ProjectionExpr};

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let live = Arc::new(LiveScribeExec::new(
        crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7()),
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        schema,
        2,
    ));
    let projection = ProjectionExec::try_new(
        [
            ProjectionExpr::new(Arc::new(Literal::new(1_i64.into())), "tag"),
            ProjectionExpr::new(Arc::new(Column::new("v", 0)), "v"),
        ],
        Arc::clone(&live) as Arc<dyn ExecutionPlan>,
    )
    .expect("the projection plans");
    let leaf = live
        .try_swapping_with_projection(&projection)
        .expect("the leaf plans the outputs")
        .expect("the leaf absorbs them");
    let ordered = |name: &str, at| {
        let key = PhysicalSortExpr::new_default(Arc::new(Column::new(name, at)));
        leaf.properties()
            .eq_properties
            .ordering_satisfy([key])
            .expect("the ordering is decided")
    };
    assert!(ordered("tag", 0), "the tag is constant");
    assert!(!ordered("v", 1), "the rows themselves are in no order");
}

/// The installed chain rejects a union sibling whose ordering was lost.
///
/// Runs every rule from the boundary onward, as the planning session
/// configures them, over a merge whose published branch is coalesced in
/// arrival order, then the sanity check the physical planner runs on the
/// final plan. That check fails planning.
///
/// # Panics
/// Panics when a fixture cannot be built, the boundary is not installed,
/// or the malformed plan passes the chain.
#[test]
fn installed_chain_rejects_a_lost_ordering() {
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_optimizer::sanity_checker::check_plan_tree_sanity;
    use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
    use datafusion::physical_plan::sorts::sort::SortExec;
    use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
    use datafusion::physical_plan::union::UnionExec;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let ordering = LexOrdering::new([PhysicalSortExpr::new_default(Arc::new(Column::new("v", 0)))])
        .expect("one sort key orders");
    let batch = |values: Vec<i64>| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(values))],
        )
        .expect("the batch builds")
    };
    let published = MemorySourceConfig::try_new_exec(
        &[vec![batch(vec![1, 2])], vec![batch(vec![4])]],
        Arc::clone(&schema),
        None,
    )
    .expect("the published scan builds");
    let live = Arc::new(LiveScribeExec::new(
        crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7()),
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        Arc::clone(&schema),
        1,
    ));
    let lost: Arc<dyn ExecutionPlan> = Arc::new(CoalescePartitionsExec::new(Arc::new(
        SortExec::new(ordering.clone(), published).with_preserve_partitioning(true),
    )));
    let plan: Arc<dyn ExecutionPlan> = Arc::new(SortPreservingMergeExec::new(
        ordering.clone(),
        UnionExec::try_new(vec![lost, Arc::new(SortExec::new(ordering.clone(), live))])
            .expect("the union plans"),
    ));

    // Every Oracle session, interactive or analytical, starts from the template.
    let state = crate::oracle::session::OracleSessionTemplate::shared()
        .session(datafusion::execution::context::SessionConfig::new());
    let rules = state.physical_optimizers();
    let boundary = rules
        .iter()
        .position(|rule| rule.name() == "bifrost_live_union_boundary")
        .expect("the boundary is installed");
    let options = ConfigOptions::default();
    let failure = rules[boundary..]
        .iter()
        .try_fold(plan, |plan, rule| rule.optimize(plan, &options))
        .and_then(|plan| check_plan_tree_sanity(&plan, &options.optimizer))
        .expect_err("the chain rejects the unordered merge input");
    assert!(
        failure
            .to_string()
            .contains("does not satisfy order requirements"),
        "{failure}"
    );
}

/// A branch ordered only by constants keeps its union ordered.
///
/// The first branch has a literal for every sort key and the second sorts
/// published rows beside a live leaf, so the merge above them needs no sort
/// of the first, whether or not it holds a live leaf too. The merge must
/// still be satisfied after the boundary, which an analytical plan runs
/// twice.
///
/// # Panics
/// Panics when a fixture cannot be built or the rewritten plan is refused.
#[test]
fn a_constant_branch_keeps_its_union_ordered() {
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_optimizer::sanity_checker::check_plan_tree_sanity;
    use datafusion::physical_plan::projection::{ProjectionExec, ProjectionExpr};
    use datafusion::physical_plan::sorts::sort::SortExec;
    use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
    use datafusion::physical_plan::union::UnionExec;
    use datafusion::scalar::ScalarValue;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, true)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1, 2]))],
    )
    .expect("the batch builds");
    let published = || -> Arc<dyn ExecutionPlan> {
        MemorySourceConfig::try_new_exec(
            &[vec![batch.clone()], vec![batch.clone()]],
            Arc::clone(&schema),
            None,
        )
        .expect("the published scan builds")
    };
    let live = Arc::new(LiveScribeExec::new(
        crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7()),
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        Arc::clone(&schema),
        1,
    ));
    let sources = || {
        UnionExec::try_new(vec![
            published(),
            Arc::clone(&live) as Arc<dyn ExecutionPlan>,
        ])
        .expect("the sources unite")
    };
    let projected = |part: i64, v: Arc<dyn PhysicalExpr>, input| -> Arc<dyn ExecutionPlan> {
        Arc::new(
            ProjectionExec::try_new(
                [
                    ProjectionExpr::new(Arc::new(Literal::new(part.into())), "part"),
                    ProjectionExpr::new(v, "v"),
                ],
                input,
            )
            .expect("the projection plans"),
        )
    };
    let key = |name: &str, at| PhysicalSortExpr::new_default(Arc::new(Column::new(name, at)));
    let options = ConfigOptions::default();
    for constant in [published(), sources()] {
        let absent = Arc::new(CastExpr::new(
            Arc::new(Literal::new(ScalarValue::Null)),
            DataType::Int64,
            None,
        ));
        let sorted = SortExec::new(
            LexOrdering::new([key("v", 1)]).expect("one sort key orders"),
            projected(1, Arc::new(Column::new("v", 0)), sources()),
        )
        .with_preserve_partitioning(true);
        let mut plan: Arc<dyn ExecutionPlan> = Arc::new(SortPreservingMergeExec::new(
            LexOrdering::new([key("part", 0), key("v", 1)]).expect("two sort keys order"),
            UnionExec::try_new(vec![projected(0, absent, constant), Arc::new(sorted)])
                .expect("the union plans"),
        ));
        check_plan_tree_sanity(&plan, &options.optimizer).expect("the merge starts out ordered");
        for pass in 1..=2 {
            plan = LiveUnionBoundary
                .optimize(plan, &options)
                .expect("the boundary rewrites the plan");
            check_plan_tree_sanity(&plan, &options.optimizer)
                .unwrap_or_else(|error| panic!("pass {pass} loses the ordering: {error}"));
        }
    }
}

/// A scalar-subquery conjunct stays on the live leaf without deferring
/// static pruning, and each execution ships its resolved value.
///
/// Over four hourly routes, planning prunes by the static
/// `event_time >= H1` alone while the scalar is pending. Execution then
/// fails while the scalar is pending, and once populated with H2 snapshots
/// it to a literal: the routes narrow to H2 and H3, are dealt across two
/// partitions exactly once each, and the fragment carries no scalar
/// subquery. A reset and re-execution with H3 resolves anew, because the
/// planned leaf keeps the runtime-bound expression.
///
/// # Panics
/// Panics when a fixture cannot be built, or pruning, snapshotting,
/// dealing, or the encoded fragment differ from the above.
/// Builds four consecutive hourly live routes starting at `first_hour`
/// microseconds.
///
/// # Panics
///
/// Panics if any hourly timestamp boundary cannot be constructed.
fn four_hourly_live_routes(first_hour: i64, hour_micros: i64) -> LiveTableRoutes {
    let mut routes = crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7());
    let template = routes.routes[0].clone();
    routes.routes = (0..4)
        .map(|n| LiveScribeRoute {
            time_partition: TimePartitionWire::new(
                wyrd_spec::vala::api::TimeGranularityWire::Hour,
                DateTime::from_timestamp_micros(first_hour + n * hour_micros).expect("instant"),
            )
            .expect("hour boundary"),
            ..template.clone()
        })
        .collect();
    routes
}

/// Asserts that `resolved`'s fragment for `route` carries no
/// `ScalarSubquery` and includes the resolved literal `expected_micros`.
///
/// # Panics
///
/// Panics if fragment encoding/decoding fails or the encoded placeholder
/// payload mismatches.
fn assert_fragment_ships_resolved_micros(
    resolved: &LiveScribeExec,
    route: &LiveScribeRoute,
    expected_micros: i64,
) {
    use datafusion_proto::protobuf::{PhysicalPlanNode, physical_plan_node::PhysicalPlanType};
    use prost::Message as _;

    let (fragment, _) = resolved.fragment(route, 0).expect("the fragment encodes");
    let root = PhysicalPlanNode::decode(fragment.physical_plan_bytes.as_slice())
        .expect("the fragment plan decodes");
    let Some(PhysicalPlanType::Extension(extension)) = root.physical_plan_type else {
        panic!("the fragment ships only its placeholder");
    };
    let encoded = format!(
        "{:?}",
        crate::oracle::codec::OraclePhysicalExtensionCodec::preflight_extension(&extension.node)
            .expect("the placeholder payload decodes")
    );
    assert!(
        !encoded.contains("ScalarSubquery"),
        "no scalar subquery ships"
    );
    assert!(
        encoded.contains(&expected_micros.to_string()),
        "the resolved literal ships"
    );
}

#[test]
fn scalar_subquery_resolves_per_execution_after_static_pruning() {
    use super::super::exec::tests::FIXTURE_TIME_COLUMN;
    use arrow::datatypes::TimeUnit;
    use datafusion::logical_expr::Operator;
    use datafusion::logical_expr::physical_planning_context::{
        ScalarSubqueryResults, SubqueryIndex,
    };
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::scalar_subquery::ScalarSubqueryExpr;
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use datafusion::physical_optimizer::filter_pushdown::FilterPushdown;
    use datafusion::scalar::ScalarValue;

    const HOUR_MICROS: i64 = 3_600_000_000;
    let first_hour = 1_787_493_600_000_000_i64;
    let zone: Option<Arc<str>> = Some("UTC".into());
    let hour = |n: i64| {
        ScalarValue::TimestampMicrosecond(Some(first_hour + n * HOUR_MICROS), zone.clone())
    };
    let routes = four_hourly_live_routes(first_hour, HOUR_MICROS);
    let all = routes.routes.clone();
    let time_type = DataType::Timestamp(TimeUnit::Microsecond, zone.clone());
    let schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new("v", DataType::Int64, false),
        Field::new(FIXTURE_TIME_COLUMN, time_type.clone(), false),
    ]));
    let leaf = Arc::new(LiveScribeExec::new(
        routes,
        crate::catalog::TimeAxis::new(FIXTURE_TIME_COLUMN, crate::catalog::TimeGranularity::Hour),
        "f".repeat(64),
        vec!["v".to_owned(), FIXTURE_TIME_COLUMN.to_owned()],
        Arc::clone(&schema),
        2,
    ));
    let results = ScalarSubqueryResults::new(1);
    let at_least = |right: Arc<dyn PhysicalExpr>| -> Arc<dyn PhysicalExpr> {
        Arc::new(BinaryExpr::new(
            Arc::new(Column::new(FIXTURE_TIME_COLUMN, 1)),
            Operator::GtEq,
            right,
        ))
    };
    let predicate = Arc::new(BinaryExpr::new(
        at_least(Arc::new(Literal::new(hour(1)))),
        Operator::And,
        at_least(Arc::new(ScalarSubqueryExpr::new(
            time_type,
            false,
            SubqueryIndex::new(0),
            results.clone(),
        ))),
    ));
    let plan = FilterPushdown::new()
        .optimize(
            Arc::new(FilterExec::try_new(predicate, leaf).expect("filter plans")),
            &ConfigOptions::default(),
        )
        .expect("pushdown runs");
    let live = plan
        .downcast_ref::<LiveScribeExec>()
        .expect("the exact filter moves into the live leaf");
    assert_eq!(
        live.routes.routes,
        all[1..],
        "planning prunes by the static conjunct"
    );
    assert!(live.resolved(0).is_err(), "a pending scalar cannot resolve");

    for (value, expected) in [(2, &all[2..]), (3, &all[3..])] {
        results.clear();
        results
            .set(SubqueryIndex::new(0), hour(value))
            .expect("scalar populates");
        let (resolved, mut dealt) = live.resolved(0).expect("the populated scalar resolves");
        dealt.extend(live.resolved(1).expect("the populated scalar resolves").1);
        dealt.sort_by_key(|route| route.time_partition.start_unix_micros());
        assert_eq!(
            dealt, expected,
            "the scalar narrows routes, each dealt exactly once"
        );
        assert_fragment_ships_resolved_micros(
            &resolved,
            &expected[0],
            first_hour + value * HOUR_MICROS,
        );
    }
}

/// An absorbed output that reads a scalar subquery ships each execution's
/// resolved value, with no predicate on the leaf.
///
/// `SELECT v, v + (SELECT ...) AS m` absorbed into the leaf refuses to
/// resolve while the scalar is pending; once populated, the fragment's
/// outputs carry that literal under their aliases and no scalar subquery,
/// and a reset with another value ships the new one, because the planned
/// leaf keeps the runtime-bound output.
///
/// # Panics
/// Panics when a fixture cannot be built, or resolution, the encoded
/// outputs or their names differ from the above.
#[test]
fn absorbed_scalar_outputs_snapshot_per_execution() {
    use datafusion::logical_expr::Operator;
    use datafusion::logical_expr::physical_planning_context::{
        ScalarSubqueryResults, SubqueryIndex,
    };
    use datafusion::physical_expr::expressions::{BinaryExpr, Column};
    use datafusion::physical_expr::projection::ProjectionExpr;
    use datafusion::physical_expr::scalar_subquery::ScalarSubqueryExpr;
    use datafusion::physical_plan::projection::ProjectionExec;
    use datafusion::scalar::ScalarValue;
    use datafusion_proto::protobuf::{PhysicalPlanNode, physical_plan_node::PhysicalPlanType};
    use prost::Message as _;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let leaf = Arc::new(LiveScribeExec::new(
        crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7()),
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        Arc::clone(&schema),
        1,
    ));
    let results = ScalarSubqueryResults::new(1);
    let outputs = vec![
        ProjectionExpr::new(Arc::new(Column::new("v", 0)), "v"),
        ProjectionExpr::new(
            Arc::new(BinaryExpr::new(
                Arc::new(Column::new("v", 0)),
                Operator::Plus,
                Arc::new(ScalarSubqueryExpr::new(
                    DataType::Int64,
                    false,
                    SubqueryIndex::new(0),
                    results.clone(),
                )),
            )),
            "m",
        ),
    ];
    let projection = ProjectionExec::try_new(outputs, leaf.clone()).expect("projection plans");
    let absorbed = leaf
        .try_swapping_with_projection(&projection)
        .expect("the leaf absorbs the projection")
        .expect("the leaf absorbs the projection");
    let live = absorbed
        .downcast_ref::<LiveScribeExec>()
        .expect("the absorbed plan is the live leaf");
    assert!(live.predicate.is_none(), "no predicate rides the leaf");
    assert!(live.resolved(0).is_err(), "a pending output cannot resolve");

    for value in [41_i64, 97] {
        results.clear();
        results
            .set(SubqueryIndex::new(0), ScalarValue::Int64(Some(value)))
            .expect("scalar populates");
        let (resolved, routes) = live.resolved(0).expect("the populated scalar resolves");
        let (fragment, _) = resolved
            .fragment(&routes[0], 0)
            .expect("the fragment encodes");
        let root = PhysicalPlanNode::decode(fragment.physical_plan_bytes.as_slice())
            .expect("the fragment plan decodes");
        let Some(PhysicalPlanType::Extension(extension)) = root.physical_plan_type else {
            panic!("the fragment ships only its placeholder");
        };
        let shipped = crate::oracle::codec::OraclePhysicalExtensionCodec::preflight_extension(
            &extension.node,
        )
        .expect("the placeholder payload decodes")
        .outputs
        .expect("the absorbed outputs ship");
        assert_eq!(shipped.names, ["v", "m"], "aliases and order survive");
        let encoded = format!("{:?}", shipped.exprs);
        assert!(
            !encoded.contains("ScalarSubquery"),
            "no scalar subquery ships"
        );
        assert!(
            encoded.contains(&value.to_string()),
            "the resolved literal ships"
        );
    }
}

/// A time-column predicate keeps only the routes whose hour it can match,
/// at microsecond and nanosecond precision, and a predicate on any other
/// column keeps every route.
///
/// # Panics
/// Panics when a fixture partition cannot be built or the selection keeps
/// the wrong routes.
#[test]
fn time_predicate_selects_only_overlapping_routes() {
    use super::super::exec::tests::FIXTURE_TIME_COLUMN;
    use arrow::datatypes::TimeUnit;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::scalar::ScalarValue;

    /// One hour in microseconds, the width of each fixture route's
    /// time partition.
    const HOUR_MICROS: i64 = 3_600_000_000;
    let first_hour = 1_787_493_600_000_000_i64;
    let mut routes = crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7());
    let mut later = routes.routes[0].clone();
    later.time_partition = TimePartitionWire::new(
        wyrd_spec::vala::api::TimeGranularityWire::Hour,
        DateTime::from_timestamp_micros(first_hour + HOUR_MICROS).expect("instant"),
    )
    .expect("hour boundary");
    routes.routes.push(later.clone());
    let zone: Option<Arc<str>> = Some("UTC".into());
    let schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new("v", DataType::Int64, false),
        Field::new(
            FIXTURE_TIME_COLUMN,
            DataType::Timestamp(TimeUnit::Microsecond, zone.clone()),
            false,
        ),
    ]));
    let at_least = |column: &str, index: usize, value: ScalarValue| -> Arc<dyn PhysicalExpr> {
        Arc::new(BinaryExpr::new(
            Arc::new(Column::new(column, index)),
            datafusion::logical_expr::Operator::GtEq,
            Arc::new(Literal::new(value)),
        ))
    };

    let in_later_hour = at_least(
        FIXTURE_TIME_COLUMN,
        1,
        ScalarValue::TimestampMicrosecond(Some(first_hour + HOUR_MICROS), zone.clone()),
    );
    assert_eq!(
        routes
            .selected_by(&in_later_hour, &schema, FIXTURE_TIME_COLUMN)
            .routes,
        vec![later.clone()]
    );

    // The last nanosecond of the first hour still matches it, so the
    // nanosecond bounds cover the whole partition.
    let nanos_schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new("v", DataType::Int64, false),
        Field::new(
            FIXTURE_TIME_COLUMN,
            DataType::Timestamp(TimeUnit::Nanosecond, zone.clone()),
            false,
        ),
    ]));
    let last_nano_of_first_hour = at_least(
        FIXTURE_TIME_COLUMN,
        1,
        ScalarValue::TimestampNanosecond(
            Some((first_hour + HOUR_MICROS) * 1_000 - 1),
            zone.clone(),
        ),
    );
    assert_eq!(
        routes
            .selected_by(&last_nano_of_first_hour, &nanos_schema, FIXTURE_TIME_COLUMN)
            .routes,
        routes.routes
    );
    let in_later_hour_nanos = at_least(
        FIXTURE_TIME_COLUMN,
        1,
        ScalarValue::TimestampNanosecond(Some((first_hour + HOUR_MICROS) * 1_000), zone),
    );
    assert_eq!(
        routes
            .selected_by(&in_later_hour_nanos, &nanos_schema, FIXTURE_TIME_COLUMN)
            .routes,
        vec![later]
    );

    let unrelated = at_least("v", 0, ScalarValue::Int64(Some(3)));
    assert_eq!(
        routes
            .selected_by(&unrelated, &schema, FIXTURE_TIME_COLUMN)
            .routes,
        routes.routes
    );
}

/// A partition re-snapshots a dynamic threshold before each of its
/// routes: a `TopK` bound raised after the first route was dealt skips a
/// later route it excludes, and the next route's fragment carries it.
///
/// # Panics
/// Panics when a fixture partition cannot be built, the threshold cannot
/// update, or a route is kept or skipped wrongly.
#[test]
fn later_routes_open_under_the_current_threshold() {
    use super::super::exec::tests::FIXTURE_TIME_COLUMN;
    use arrow::datatypes::TimeUnit;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, Column, DynamicFilterPhysicalExpr, Literal,
    };
    use datafusion::scalar::ScalarValue;

    const HOUR_MICROS: i64 = 3_600_000_000;
    let first_hour = 1_787_493_600_000_000_i64;
    let mut routes = crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7());
    let mut later = routes.routes[0].clone();
    later.time_partition = TimePartitionWire::new(
        wyrd_spec::vala::api::TimeGranularityWire::Hour,
        DateTime::from_timestamp_micros(first_hour + HOUR_MICROS).expect("instant"),
    )
    .expect("hour boundary");
    routes.routes.push(later);
    let zone: Option<Arc<str>> = Some("UTC".into());
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new(
        FIXTURE_TIME_COLUMN,
        DataType::Timestamp(TimeUnit::Microsecond, zone.clone()),
        false,
    )]));
    let time: Arc<dyn PhysicalExpr> = Arc::new(Column::new(FIXTURE_TIME_COLUMN, 0));
    let threshold = Arc::new(DynamicFilterPhysicalExpr::new(
        vec![Arc::clone(&time)],
        Arc::new(Literal::new(ScalarValue::Boolean(Some(true)))),
    ));
    let mut leaf = LiveScribeExec::new(
        routes.clone(),
        crate::catalog::TimeAxis::new(FIXTURE_TIME_COLUMN, crate::catalog::TimeGranularity::Hour),
        "f".repeat(64),
        vec![FIXTURE_TIME_COLUMN.to_owned()],
        Arc::clone(&schema),
        1,
    );
    leaf.predicate = Some(Arc::clone(&threshold) as Arc<dyn PhysicalExpr>);

    let (_, dealt) = leaf.resolved(0).expect("the open threshold resolves");
    assert_eq!(
        dealt, routes.routes,
        "both routes are dealt to the partition"
    );
    assert!(
        leaf.resolved_for(&dealt[0])
            .expect("the first route resolves")
            .is_some(),
        "the first route opens under the open threshold"
    );

    threshold
        .update(Arc::new(BinaryExpr::new(
            time,
            datafusion::logical_expr::Operator::GtEq,
            Arc::new(Literal::new(ScalarValue::TimestampMicrosecond(
                Some(first_hour + HOUR_MICROS),
                zone,
            ))),
        )))
        .expect("the threshold rises");
    assert!(
        leaf.resolved_for(&dealt[0])
            .expect("the earlier route resolves")
            .is_none(),
        "the raised threshold skips the earlier hour"
    );
    let next = leaf
        .resolved_for(&dealt[1])
        .expect("the later route resolves")
        .expect("the later hour still matches");
    let shipped = format!("{:?}", next.predicate.expect("the snapshot ships"));
    assert!(
        shipped.contains(&(first_hour + HOUR_MICROS).to_string()),
        "the later fragment carries the raised threshold: {shipped}"
    );
}

/// Live-route selections that leave nothing are quiet: a predicate that
/// prunes every route at planning, and the output partitions a single
/// kept route is not dealt to, resolve to no routes, so no fragment is
/// built or dispatched, and statistics conversion logs no warning.
///
/// The predicate is the Observe shape over the span columns: a
/// nanosecond time window, a service, a numeric kind, and a GenAI
/// operation. `DataFusion` logs through `log`, which the production
/// subscriber forwards into the captured span.
///
/// # Panics
/// Panics when the trace capture does not install, pushdown fails, a
/// selection keeps the wrong routes, or any warning is captured.
/// Plans the compound span observation predicate against `schema` for a
/// lower timestamp bound of `start_nanos`.
///
/// # Panics
///
/// Panics if schema conversion or physical expression planning fails.
fn plan_observe_span_predicate(schema: &SchemaRef, start_nanos: i64) -> Arc<dyn PhysicalExpr> {
    datafusion::prelude::SessionContext::new()
        .create_physical_expr(
            datafusion::prelude::col(FIXTURE_TIME_COLUMN)
                .gt_eq(datafusion::prelude::lit(
                    datafusion::scalar::ScalarValue::TimestampNanosecond(
                        Some(start_nanos),
                        Some("UTC".into()),
                    ),
                ))
                .and(
                    datafusion::prelude::col("service_name")
                        .eq(datafusion::prelude::lit("checkout")),
                )
                .and(datafusion::prelude::col("kind").eq(datafusion::prelude::lit(2_i32)))
                .and(
                    datafusion::prelude::col("gen_ai_operation_name")
                        .eq(datafusion::prelude::lit("chat")),
                ),
            &datafusion::common::DFSchema::try_from(schema.as_ref().clone()).expect("span schema"),
        )
        .expect("observe predicate plans")
}

/// Runs `FilterPushdown` over a 4-partition [`LiveScribeExec`] and returns
/// `(kept_route_count, dealt_per_partition)`.
///
/// # Panics
///
/// Panics if pushdown or static route resolution fails.
fn push_and_deal_live_routes(
    routes: &LiveTableRoutes,
    schema: &SchemaRef,
    predicate: Arc<dyn PhysicalExpr>,
) -> (usize, Vec<usize>) {
    let leaf = Arc::new(LiveScribeExec::new(
        routes.clone(),
        crate::catalog::TimeAxis::new(FIXTURE_TIME_COLUMN, crate::catalog::TimeGranularity::Hour),
        "f".repeat(64),
        schema.fields().iter().map(|f| f.name().clone()).collect(),
        Arc::clone(schema),
        4,
    ));
    let plan = FilterPushdown::new()
        .optimize(
            Arc::new(FilterExec::try_new(predicate, leaf).expect("filter plans")),
            &ConfigOptions::default(),
        )
        .expect("pushdown runs");
    let live = plan
        .downcast_ref::<LiveScribeExec>()
        .expect("the exact filter moves into the live leaf");
    let dealt = (0..4)
        .map(|partition| {
            live.resolved(partition)
                .expect("static predicate resolves")
                .1
                .len()
        })
        .collect();
    (live.routes.routes.len(), dealt)
}

#[test]
fn empty_live_route_selections_do_not_warn() {
    let (_telemetry, traces) =
        wyrd_telemetry::init_test_capture(wyrd_telemetry::TelemetryConfig::default())
            .expect("trace capture installs once per test process");
    let schema: SchemaRef = Arc::new(Schema::new(vec![
        Field::new(
            FIXTURE_TIME_COLUMN,
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
        Field::new("service_name", DataType::Utf8, false),
        Field::new("kind", DataType::Int32, false),
        Field::new("gen_ai_operation_name", DataType::Utf8, true),
    ]));
    let routes = crate::oracle::exec::tests::one_live_route(wyrd_spec::DataTenantId::new_v7());
    let route_hour_nanos = 1_787_493_600_000_000_000_i64;

    // Planned outside the captured span: session setup logs enough to
    // exhaust a span's event budget before the selection runs.
    let after_the_hour = plan_observe_span_predicate(&schema, route_hour_nanos + 3_600_000_000_000);
    let within_the_hour = plan_observe_span_predicate(&schema, route_hour_nanos);
    let checkpoint = traces.checkpoint();
    let (after_the_hour, within_the_hour) =
        tracing::info_span!("empty_live_routes").in_scope(|| {
            (
                push_and_deal_live_routes(&routes, &schema, after_the_hour),
                push_and_deal_live_routes(&routes, &schema, within_the_hour),
            )
        });
    let events = traces
        .finished_since(checkpoint)
        .into_iter()
        .flat_map(|span| span.events)
        .collect::<Vec<_>>();
    // OpenTelemetry keeps at most 128 events per span; a full span could
    // have dropped a warning.
    assert!(events.len() < 128, "the span kept every event");
    let warnings = events
        .into_iter()
        .filter(|event| {
            event
                .attributes
                .get("level")
                .is_some_and(|level| level == "WARN")
        })
        .map(|event| event.name)
        .collect::<Vec<_>>();

    assert_eq!(
        after_the_hour,
        (0, vec![0; 4]),
        "planning prunes every route"
    );
    assert_eq!(
        within_the_hour,
        (1, vec![1, 0, 0, 0]),
        "the kept route is dealt to one partition"
    );
    assert_eq!(warnings, Vec::<String>::new(), "empty selections are quiet");
}

/// Encodes `rows` through the Scribe's own attempt encoder.
fn frames(fingerprint: &str, rows: &[i64]) -> Vec<WorkerAttemptFrame> {
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(rows.to_vec()))],
    )
    .expect("fixture batch");
    let mut encoder = super::super::dispatcher::AttemptEncoder::default();
    let mut out = vec![encoder.start(schema).expect("schema frame")];
    out.push(encoder.encode(&batch).expect("batch frame").1);
    out.push(
        encoder
            .finish_physical(fingerprint, WorkerScanStats::default())
            .expect("footer"),
    );
    out
}

/// A valid fragment releases its batch before the footer and then
/// completes; a tampered footer, a frame after the footer, and a batch
/// before the schema are each refused. An in-process fragment releases
/// its Arrow batch as is, completes on its completion item, and refuses
/// anything after it.
///
/// # Panics
/// Panics when a fixture batch or attempt frame cannot be built, when a
/// valid frame is refused or not released, or when a tampered footer, a
/// frame after completion, or a batch before the schema is accepted.
#[test]
fn live_frames_release_batches_incrementally_and_validate_the_footer() {
    let wire = |frame: Option<WorkerAttemptFrame>| LiveFrame::Wire(frame.expect("frame"));
    let fingerprint = "a".repeat(64);
    let mut valid = frames(&fingerprint, &[1, 2, 3]).into_iter();
    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::default());
    assert_eq!(decoder.accept(wire(valid.next())), Ok(None));
    let batch = decoder
        .accept(wire(valid.next()))
        .expect("batch validates")
        .expect("batch is released before the footer");
    assert_eq!(
        (batch.num_rows(), decoder.rows(), decoder.completed()),
        (3, 3, false)
    );
    let footer = valid.next().expect("footer");
    assert_eq!(decoder.accept(LiveFrame::Wire(footer.clone())), Ok(None));
    assert!(decoder.completed());
    assert_eq!(
        decoder.accept(LiveFrame::Wire(footer)),
        Err(LiveFrameError::AfterFooter)
    );

    let mut foreign = frames(&"b".repeat(64), &[1]).into_iter();
    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::default());
    decoder.accept(wire(foreign.next())).expect("schema");
    decoder.accept(wire(foreign.next())).expect("batch");
    assert_eq!(
        decoder.accept(wire(foreign.next())),
        Err(LiveFrameError::Footer)
    );

    let mut early = frames(&fingerprint, &[1]).into_iter().skip(1);
    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::default());
    assert_eq!(
        decoder.accept(wire(early.next())),
        Err(LiveFrameError::Schema)
    );

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let local = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![4, 5]))])
        .expect("fixture batch");
    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::default());
    let mut tally = NativeOutputTally::default();
    tally.record(&local).expect("tally grows");
    let released = decoder
        .accept(LiveFrame::Batch(local.clone()))
        .expect("in-process batch is accepted")
        .expect("in-process batch is released");
    assert_eq!(released, local);
    assert_eq!((decoder.rows(), decoder.completed()), (2, false));
    assert_eq!(
        decoder.accept(tally.complete(fingerprint, WorkerScanStats::default())),
        Ok(None)
    );
    assert!(decoder.completed());
    assert_eq!(
        decoder.accept(LiveFrame::Batch(local)),
        Err(LiveFrameError::AfterFooter)
    );
}

/// An in-process completion is accepted only when it matches what the
/// decoder itself counted.
///
/// The producer's own tally closes an empty and a nonempty fragment, and
/// the decoder accepts both, with nonzero native bytes for the nonempty
/// one. A completion whose rows, bytes, or fingerprint were altered is
/// refused as a contradicting footer, and a repeated completion or a
/// trailing batch after completion is refused as out of order.
///
/// # Panics
/// Panics when the fixture batch or tally cannot be built, a matching
/// completion is refused, or a contradicting or out-of-order frame is
/// accepted.
#[test]
fn native_completion_reconciles_the_delivered_output() {
    let fingerprint = "a".repeat(64);
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![4, 5, 6]))])
        .expect("fixture batch");
    let completion = |batches: &[&RecordBatch]| {
        let mut tally = NativeOutputTally::default();
        for batch in batches {
            tally.record(batch).expect("tally grows");
        }
        match tally.complete(fingerprint.clone(), WorkerScanStats::default()) {
            LiveFrame::Complete(completion) => completion,
            _ => panic!("the tally closes with a completion"),
        }
    };

    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::default());
    let empty = completion(&[]);
    assert_eq!((empty.rows, empty.bytes), (0, 0));
    assert_eq!(decoder.accept(LiveFrame::Complete(empty.clone())), Ok(None));
    assert!(decoder.completed());
    assert_eq!(
        decoder.accept(LiveFrame::Complete(empty)),
        Err(LiveFrameError::AfterFooter),
        "a repeated completion is refused"
    );

    let full = completion(&[&batch]);
    assert_eq!(full.rows, 3);
    assert!(full.bytes > 0, "native bytes are counted");
    let delivered = || {
        let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::default());
        decoder
            .accept(LiveFrame::Batch(batch.clone()))
            .expect("batch is accepted")
            .expect("batch is released");
        decoder
    };
    let mut decoder = delivered();
    assert_eq!(decoder.accept(LiveFrame::Complete(full.clone())), Ok(None));
    assert_eq!(
        decoder.accept(LiveFrame::Batch(batch.clone())),
        Err(LiveFrameError::AfterFooter),
        "a trailing batch is refused"
    );

    let altered = [
        NativeCompletion {
            rows: full.rows + 1,
            ..full.clone()
        },
        NativeCompletion {
            bytes: full.bytes - 1,
            ..full.clone()
        },
        NativeCompletion {
            plan_fingerprint: "b".repeat(64),
            ..full
        },
    ];
    for completion in altered {
        let mut decoder = delivered();
        assert_eq!(
            decoder.accept(LiveFrame::Complete(completion)),
            Err(LiveFrameError::Footer)
        );
        assert!(
            !decoder.completed(),
            "a contradicting completion never closes"
        );
    }
}

/// A live read over a staged run reports its staged bytes to the query's
/// scan stats, over both the remote footer and the in-process completion,
/// while a memtable-only read reports none.
///
/// The Scribe scans staged runs through its own hot-Parquet leaf and
/// reports the bytes on the fragment's completion. The leader's collector
/// walks the plan holding the live leaf, so each validated completion must
/// reach it exactly once; a read whose Scribe scanned no Parquet leaves
/// physical bytes absent rather than zero.
///
/// # Panics
/// Panics when a fixture batch or frame cannot be built, a valid frame is
/// refused, or the collected physical bytes or file count are wrong.
#[test]
fn live_staged_read_reports_scanned_bytes_to_the_query() {
    let fingerprint = "a".repeat(64);
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1, 2, 3]))],
    )
    .expect("fixture batch");
    let binding = TenantTableBinding {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        namespace: "bifrost".to_owned(),
        table: "events".to_owned(),
    };
    let leaf = || {
        LiveScribeExec::new(
            LiveTableRoutes {
                captures: LiveCaptures::none_for_test(binding.clone()),
                binding: binding.clone(),
                routes: Vec::new(),
            },
            crate::catalog::TimeAxis::new(
                crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
                crate::catalog::TimeGranularity::Hour,
            ),
            "f".repeat(64),
            vec!["v".to_owned()],
            Arc::clone(&schema),
            1,
        )
    };
    let staged = |bytes| WorkerScanStats {
        bytes_scanned: Some(bytes),
        files_scanned: 1,
        partitions_scanned: 1,
        ..WorkerScanStats::default()
    };

    let live = leaf();
    let mut encoder = super::super::dispatcher::AttemptEncoder::default();
    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::clone(live.scan_metrics()));
    for frame in [
        encoder.start(Arc::clone(&schema)).expect("schema frame"),
        encoder.encode(&batch).expect("batch frame").1,
        encoder
            .finish_physical(&fingerprint, staged(4096))
            .expect("footer"),
    ] {
        decoder
            .accept(LiveFrame::Wire(frame))
            .expect("remote frame validates");
    }
    let mut decoder = LiveFrameDecoder::new(fingerprint.clone(), Arc::clone(live.scan_metrics()));
    let mut tally = NativeOutputTally::default();
    tally.record(&batch).expect("tally grows");
    decoder
        .accept(LiveFrame::Batch(batch.clone()))
        .expect("in-process batch validates");
    decoder
        .accept(tally.complete(fingerprint.clone(), staged(1024)))
        .expect("in-process completion validates");
    let mut stats = crate::oracle::exec::OracleQueryScanStats::from_plan(&live);
    stats.finalize();
    assert_eq!(
        (stats.physical_bytes_scanned, stats.files_scanned),
        (Some(5120), 2),
        "each staged fragment's bytes and file reach the query once"
    );

    let memtable = leaf();
    let mut decoder =
        LiveFrameDecoder::new(fingerprint.clone(), Arc::clone(memtable.scan_metrics()));
    decoder
        .accept(NativeOutputTally::default().complete(fingerprint, WorkerScanStats::default()))
        .expect("empty completion validates");
    let mut stats = crate::oracle::exec::OracleQueryScanStats::from_plan(&memtable);
    stats.finalize();
    assert_eq!(
        stats.physical_bytes_scanned, None,
        "a memtable read scans no Parquet"
    );
}

/// Only a validated completion folds a source's scan evidence, once.
///
/// An accepted staged footer contributes its bytes and file. A footer
/// signed for another fragment is refused, a second completion after the
/// accepted one is refused as stale, and an attempt dropped before its
/// footer (a cancellation) folds nothing. A completed source that read
/// zero bytes reports a known zero, while a memtable completion leaves
/// bytes unknown even though its decoded Arrow batch had a size.
///
/// # Panics
/// Panics when a fixture frame cannot be built, a valid frame is refused,
/// a refused frame is accepted, or the collected evidence differs.
/// Encodes one schema + batch wire stream against `live` and returns the
/// live decoder along with its signed physical footer frame.
///
/// # Panics
///
/// Panics if test frame encoding or validation fails.
fn encode_live_attempt_with_footer(
    live: &LiveScribeExec,
    schema: &SchemaRef,
    batch: &RecordBatch,
    expected_fingerprint: &str,
    signed: &str,
    stats: WorkerScanStats,
) -> (LiveFrameDecoder, WorkerAttemptFrame) {
    let mut encoder = super::super::dispatcher::AttemptEncoder::default();
    let mut decoder = LiveFrameDecoder::new(
        expected_fingerprint.to_owned(),
        Arc::clone(live.scan_metrics()),
    );
    for frame in [
        encoder.start(Arc::clone(schema)).expect("schema frame"),
        encoder.encode(batch).expect("batch frame").1,
    ] {
        decoder
            .accept(LiveFrame::Wire(frame))
            .expect("data frame validates");
    }
    let footer = encoder.finish_physical(signed, stats).expect("footer");
    (decoder, footer)
}

/// Builds a single-partition [`LiveScribeExec`] over `schema` with no
/// routes for scan-completion accounting tests.
fn empty_completion_live_leaf(binding: &TenantTableBinding, schema: &SchemaRef) -> LiveScribeExec {
    LiveScribeExec::new(
        LiveTableRoutes {
            captures: LiveCaptures::none_for_test(binding.clone()),
            binding: binding.clone(),
            routes: Vec::new(),
        },
        crate::catalog::TimeAxis::new(
            crate::oracle::exec::tests::FIXTURE_TIME_COLUMN,
            crate::catalog::TimeGranularity::Hour,
        ),
        "f".repeat(64),
        vec!["v".to_owned()],
        Arc::clone(schema),
        1,
    )
}

/// Collects finalized `(physical_bytes_scanned, files_scanned)` from `live`.
fn finalized_live_scan_totals(live: &LiveScribeExec) -> (Option<u64>, u64) {
    let mut stats = crate::oracle::exec::OracleQueryScanStats::from_plan(live);
    stats.finalize();
    (stats.physical_bytes_scanned, stats.files_scanned)
}

#[test]
fn variant_source_completion_counts_only_accepted_work() {
    let fingerprint = "a".repeat(64);
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1, 2, 3]))],
    )
    .expect("fixture batch");
    let binding = TenantTableBinding {
        tenant_id: wyrd_spec::DataTenantId::new_v7(),
        namespace: "bifrost".to_owned(),
        table: "events".to_owned(),
    };
    let staged = |bytes| WorkerScanStats {
        bytes_scanned: Some(bytes),
        files_scanned: 1,
        partitions_scanned: 1,
        ..WorkerScanStats::default()
    };

    let live = empty_completion_live_leaf(&binding, &schema);
    let (mut accepted, footer) = encode_live_attempt_with_footer(
        &live,
        &schema,
        &batch,
        &fingerprint,
        &fingerprint,
        staged(4096),
    );
    accepted
        .accept(LiveFrame::Wire(footer.clone()))
        .expect("the signed footer validates");
    assert_eq!(
        accepted.accept(LiveFrame::Wire(footer)),
        Err(LiveFrameError::AfterFooter),
        "a stale repeat of the accepted footer is refused"
    );
    let (mut refused, footer) = encode_live_attempt_with_footer(
        &live,
        &schema,
        &batch,
        &fingerprint,
        &"b".repeat(64),
        staged(8192),
    );
    assert_eq!(
        refused.accept(LiveFrame::Wire(footer)),
        Err(LiveFrameError::Footer),
        "a footer signed for another fragment is refused"
    );
    let (cancelled, _) = encode_live_attempt_with_footer(
        &live,
        &schema,
        &batch,
        &fingerprint,
        &fingerprint,
        staged(16384),
    );
    drop(cancelled);
    assert_eq!(
        finalized_live_scan_totals(&live),
        (Some(4096), 1),
        "only the accepted completion contributes, once"
    );

    let zero = empty_completion_live_leaf(&binding, &schema);
    let (mut decoder, footer) = encode_live_attempt_with_footer(
        &zero,
        &schema,
        &batch,
        &fingerprint,
        &fingerprint,
        staged(0),
    );
    decoder
        .accept(LiveFrame::Wire(footer))
        .expect("the zero-byte footer validates");
    assert_eq!(
        finalized_live_scan_totals(&zero),
        (Some(0), 1),
        "a known zero stays zero"
    );

    let memtable = empty_completion_live_leaf(&binding, &schema);
    let mut decoder =
        LiveFrameDecoder::new(fingerprint.clone(), Arc::clone(memtable.scan_metrics()));
    let mut tally = NativeOutputTally::default();
    tally.record(&batch).expect("tally grows");
    decoder
        .accept(LiveFrame::Batch(batch.clone()))
        .expect("in-process batch validates");
    decoder
        .accept(tally.complete(fingerprint, WorkerScanStats::default()))
        .expect("in-process completion validates");
    assert_eq!(
        finalized_live_scan_totals(&memtable),
        (None, 0),
        "decoded Arrow bytes are not file IO"
    );
}
