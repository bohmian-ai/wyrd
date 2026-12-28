//! Per-query execution profile document snapshotting and history recording.
//!
//! Allocated only when a query explicitly requests a profile (`request.profile`),
//! so ordinary warm queries keep the zero-allocation [`super::QueryProfile`] path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, StatisticsArgs, StatisticsContext};
use datafusion_distributed::NetworkBoundaryExt as _;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{QueryClass, QueryTerminalOutcome};
use wyrd_spec::vala::query_profile::{
    MAX_QUERY_PROFILE_NODE_EXPRESSIONS, MAX_QUERY_PROFILE_NODE_METRICS, MAX_QUERY_PROFILE_NODES,
    MAX_QUERY_PROFILE_SOURCE_PERMISSIONS, MAX_QUERY_PROFILE_STAGES, MAX_QUERY_PROFILE_TEXT_BYTES,
    QUERY_EXECUTION_PROFILE_VERSION, QueryExecutionProfile, QueryProfileBasis,
    QueryProfileCompleteness, QueryProfileCoverage, QueryProfileEdge, QueryProfileGap,
    QueryProfileMetric, QueryProfileNode, QueryProfilePhase, QueryProfilePhaseName,
    QueryProfileStage, QueryProfileUnit,
};

use super::QueryProfile;

/// Retains one finished execution profile in query history for `tenant`,
/// attributed to the query's subject and actor.
///
/// Supplied by the serving composition; it only stages the write and returns,
/// so a slow or failed recording never delays or fails the query.
pub type QueryProfileRecorder =
    Arc<dyn Fn(DataTenantId, Attribution, &QueryExecutionProfile) + Send + Sync>;

/// Where one requested profile is recorded when its execution finishes.
struct ProfileRecording {
    /// The composition's history recorder.
    recorder: QueryProfileRecorder,
    /// Tenant whose history receives the profile.
    tenant: DataTenantId,
    /// Subject and actor the query ran as.
    attribution: Attribution,
}

impl std::fmt::Debug for ProfileRecording {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileRecording")
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

/// Boxed state attached to [`QueryProfile`] only when a caller opts into
/// returning and retaining an execution profile document.
#[derive(Debug)]
pub(super) struct RequestedProfileState {
    /// Request identity of the profiled execution.
    request_id: RequestId,
    /// When the query's first Oracle step began, for its elapsed wall time.
    started: Instant,
    /// Per-node snapshot of the executed root, taken once at release.
    graph: Mutex<Option<ProfileGraph>>,
    /// Permissions this attempt's reads relied on, replaced by each pin.
    sources: Mutex<Vec<wyrd_runtime::Permission>>,
    /// Whether the snapshot must hold none of the executed operators.
    withheld: AtomicBool,
    /// Where the finished document is recorded; `None` records nothing.
    recording: Option<ProfileRecording>,
    /// The class derived from the executed root, once one exists.
    class: OnceLock<QueryClass>,
    /// Whether the finished document was already produced.
    finished: AtomicBool,
}

/// Per-node values snapshotted from one executed root.
#[derive(Debug, Default)]
struct ProfileGraph {
    /// Nodes in depth-first order; a node's id is its index.
    nodes: Vec<QueryProfileNode>,
    /// Row flow from each child to its parent.
    edges: Vec<QueryProfileEdge>,
    /// Distributed stages in first-seen order.
    stages: Vec<QueryProfileStage>,
    /// Operators omitted past the node bound.
    truncated: u32,
    /// Whether the snapshot is of a plan whose distributed stage metrics never
    /// returned to the coordinator.
    remote_metrics_missing: bool,
}

impl RequestedProfileState {
    /// Creates fresh requested-profile state for `request_id`.
    pub(super) fn new(request_id: RequestId) -> Self {
        Self {
            request_id,
            started: Instant::now(),
            graph: Mutex::default(),
            sources: Mutex::default(),
            withheld: AtomicBool::new(false),
            recording: None,
            class: OnceLock::new(),
            finished: AtomicBool::new(false),
        }
    }

    /// Configures history recording for the finished profile document.
    pub(super) fn set_recording(
        &mut self,
        recorder: QueryProfileRecorder,
        tenant: DataTenantId,
        attribution: Attribution,
    ) {
        self.recording = Some(ProfileRecording {
            recorder,
            tenant,
            attribution,
        });
    }

    /// Notes the derived query class for unopened-failure reporting.
    pub(super) fn classified(&self, class: QueryClass) {
        let _ = self.class.set(class);
    }

    /// Sets whether the snapshot is taken without any executed operator.
    pub(super) fn withhold_operators(&self, withhold: bool) {
        self.withheld.store(withhold, Ordering::Release);
    }

    /// Takes the one per-node snapshot of `root` if not already taken.
    pub(super) fn snapshot(&self, root: &dyn ExecutionPlan, remote_metrics_missing: bool) {
        let mut graph = self
            .graph
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if graph.is_none() {
            *graph = Some(if self.withheld.load(Ordering::Acquire) {
                ProfileGraph::withheld()
            } else {
                ProfileGraph::of(root, remote_metrics_missing)
            });
        }
    }

    /// Records the permissions the pinned cut's resolved tables were read
    /// under. With `access`, the published executions were read under the grants
    /// it names, and any other verification table under its own, each beside
    /// the execution read.
    pub(super) fn record_sources(
        &self,
        context: &crate::oracle::AuthorizedQueryContext,
        resolved: &[(crate::catalog::TenantTableBinding, crate::catalog::TableUid)],
        access: Option<crate::oracle::verification::ExecutionAccess>,
    ) {
        let permissions = &context.principal.effective_permissions;
        let executions = (
            wyrd_runtime::Resource::Executions,
            wyrd_runtime::Action::Read,
        );
        let parent_reader = permissions.covers_operation(&executions.0, &executions.1);
        let mut required = Vec::new();
        for (binding, table_uid) in resolved {
            if parent_reader && crate::oracle::is_parent_scoped_table(&binding.table_ref) {
                match permissions.card_objects(&executions.0, &executions.1) {
                    None => required.push(wyrd_runtime::Permission::executions_read_any()),
                    Some(scopes) => {
                        required.extend(scopes.into_iter().map(|scope| wyrd_runtime::Permission {
                            resource: executions.0.clone(),
                            action: executions.1.clone(),
                            scope: wyrd_runtime::PermissionScope::Card(scope),
                        }));
                    }
                }
                let named = binding.table_ref.namespace
                    == crate::namespaces::BifrostNamespace::Verification
                    && !crate::oracle::verification::is_private(&binding.table_ref);
                if access.is_none() || !named {
                    continue;
                }
            }
            required.push(wyrd_runtime::Permission {
                resource: wyrd_runtime::Resource::BifrostQuery,
                action: wyrd_runtime::Action::Read,
                scope: crate::oracle::resolved_table_scope(binding, table_uid),
            });
        }
        if let Some(access) = access {
            required.extend(access.permissions(context.data_tenant_id));
        }
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let payload = sources
            .iter()
            .any(|permission| *permission == wyrd_runtime::Permission::gateway_payload_read());
        *sources = required;
        if payload {
            sources.push(wyrd_runtime::Permission::gateway_payload_read());
        }
    }

    /// Records that the planned query reaches gateway payload columns.
    pub(super) fn record_payload_read(&self) {
        let payload = wyrd_runtime::Permission::gateway_payload_read();
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sources.contains(&payload) {
            sources.push(payload);
        }
    }

    /// Produces and optionally records the finished profile document once.
    pub(super) fn finish(
        &self,
        profile: &QueryProfile,
        outcome: QueryTerminalOutcome,
        query_class: QueryClass,
    ) -> Option<QueryExecutionProfile> {
        if self.finished.swap(true, Ordering::AcqRel) {
            return None;
        }
        let document = self.document(profile, outcome, query_class);
        if let Some(recording) = &self.recording {
            let sources = self.distinct_sources().len();
            if sources <= MAX_QUERY_PROFILE_SOURCE_PERMISSIONS {
                (recording.recorder)(recording.tenant, recording.attribution, &document);
            } else {
                tracing::warn!(
                    request_id = %document.request_id,
                    sources,
                    "Oracle did not retain a profile whose source permissions exceed one document"
                );
            }
        }
        Some(document)
    }

    /// Finishes a classified execution that failed before its stream opened.
    pub(super) fn finish_unopened(&self, profile: &QueryProfile) {
        if let Some(class) = self.class.get() {
            let _ = self.finish(profile, QueryTerminalOutcome::Failed, *class);
        }
    }

    /// Builds the execution profile document from already-snapshotted values.
    pub(super) fn document(
        &self,
        profile: &QueryProfile,
        outcome: QueryTerminalOutcome,
        query_class: QueryClass,
    ) -> QueryExecutionProfile {
        let graph = self
            .graph
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        let phases = [
            (QueryProfilePhaseName::CutRead, profile.cut_read.value()),
            (
                QueryProfilePhaseName::CutMaterialize,
                profile.cut_materialize.value(),
            ),
            (
                QueryProfilePhaseName::ScribeListing,
                profile.scribe_listing.value(),
            ),
            (
                QueryProfilePhaseName::ProviderSetup,
                profile.provider_setup.value(),
            ),
            (
                QueryProfilePhaseName::PhysicalPlanning,
                profile.physical_planning.value(),
            ),
            (
                QueryProfilePhaseName::ScanSizing,
                profile.scan_sizing.value(),
            ),
            (QueryProfilePhaseName::Admission, profile.admission.value()),
            (QueryProfilePhaseName::AuditBind, profile.audit_bind.value()),
        ]
        .into_iter()
        .map(|(phase, elapsed_ns)| QueryProfilePhase { phase, elapsed_ns })
        .collect();
        let coverage = graph.coverage(outcome);
        let mut source_permissions = self.distinct_sources();
        source_permissions.truncate(MAX_QUERY_PROFILE_SOURCE_PERMISSIONS);
        QueryExecutionProfile {
            version: QUERY_EXECUTION_PROFILE_VERSION,
            request_id: self.request_id.clone(),
            query_class,
            outcome,
            wall_time_ns: u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            phases,
            stages: graph.stages,
            nodes: graph.nodes,
            edges: graph.edges,
            coverage,
            source_permissions,
        }
    }

    /// Every distinct permission the execution's reads relied on, in stable order.
    fn distinct_sources(&self) -> Vec<wyrd_runtime::Permission> {
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        sources.sort_by_cached_key(|permission| format!("{permission:?}"));
        sources.dedup();
        sources
    }
}

impl ProfileGraph {
    /// The snapshot a reader some rows are hidden from gets of any root: one
    /// node that says so and measures nothing, whatever ran.
    fn withheld() -> Self {
        Self {
            nodes: vec![QueryProfileNode {
                id: 0,
                parent: None,
                stage: None,
                operator: "RestrictedExec".to_owned(),
                label: Some("operators withheld, rows are limited to the reader".to_owned()),
                expressions: Vec::new(),
                metrics: Vec::new(),
            }],
            ..Self::default()
        }
    }

    /// Snapshots every node of `root` in depth-first order.
    ///
    /// A node past [`MAX_QUERY_PROFILE_NODES`] is counted as truncated with
    /// its whole subtree. A network boundary's input stage is the stage of
    /// every node beneath it until the next boundary; the leader's own nodes
    /// carry no stage.
    fn of(root: &dyn ExecutionPlan, remote_metrics_missing: bool) -> Self {
        let mut graph = Self {
            remote_metrics_missing,
            ..Self::default()
        };
        graph.visit(&StatisticsContext::new(), root, None, None);
        graph
    }

    /// Records `plan` under `parent` in `stage`, then its children.
    ///
    /// `statistics` memoizes planner estimates across the walk.
    fn visit(
        &mut self,
        statistics: &StatisticsContext,
        plan: &dyn ExecutionPlan,
        parent: Option<u32>,
        stage: Option<u32>,
    ) {
        if self.nodes.len() >= MAX_QUERY_PROFILE_NODES {
            self.truncated = self.truncated.saturating_add(subtree_size(plan));
            return;
        }
        let id = u32::try_from(self.nodes.len()).unwrap_or(u32::MAX);
        let metrics = node_metrics(statistics, plan);
        let output_rows = metrics
            .iter()
            .find(|metric| metric.name == "output_rows")
            .map(|metric| metric.value);
        if let Some(parent) = parent {
            self.edges.push(QueryProfileEdge {
                from: id,
                to: parent,
                rows: output_rows,
            });
        }
        self.nodes.push(QueryProfileNode {
            id,
            parent,
            stage,
            operator: bounded(plan.name()),
            label: None,
            expressions: redacted_expressions(plan),
            metrics,
        });
        let child_stage = plan.as_network_boundary().map_or(stage, |boundary| {
            let input = boundary.input_stage();
            let num = u32::try_from(input.num()).unwrap_or(u32::MAX);
            if self.stages.len() < MAX_QUERY_PROFILE_STAGES
                && !self.stages.iter().any(|known| known.id == num)
            {
                self.stages.push(QueryProfileStage {
                    id: num,
                    tasks: match input {
                        datafusion_distributed::Stage::Local(local) => {
                            u32::try_from(local.tasks).ok()
                        }
                        datafusion_distributed::Stage::Remote(_) => None,
                    },
                });
            }
            Some(num)
        });
        for child in plan.children() {
            self.visit(statistics, child.as_ref(), Some(id), child_stage);
        }
    }

    /// The coverage this snapshot supports for a terminal with `outcome`.
    fn coverage(&self, outcome: QueryTerminalOutcome) -> QueryProfileCoverage {
        let mut gaps = Vec::new();
        if outcome == QueryTerminalOutcome::Failed {
            gaps.push(QueryProfileGap::NotCompleted);
        }
        if self.remote_metrics_missing {
            gaps.push(QueryProfileGap::DistributedMetricsUnavailable);
        }
        if self.truncated > 0 {
            gaps.push(QueryProfileGap::NodeLimit);
        }
        let measured = self.nodes.iter().any(|node| !node.metrics.is_empty());
        let metrics = if !measured {
            QueryProfileCompleteness::Unavailable
        } else if gaps.is_empty() {
            QueryProfileCompleteness::Complete
        } else {
            QueryProfileCompleteness::Partial
        };
        QueryProfileCoverage {
            metrics,
            gaps,
            truncated_nodes: self.truncated,
        }
    }
}

/// Number of nodes in the subtree rooted at `plan`.
fn subtree_size(plan: &dyn ExecutionPlan) -> u32 {
    plan.children().into_iter().fold(1_u32, |total, child| {
        total.saturating_add(subtree_size(child.as_ref()))
    })
}

/// `text` cut to [`MAX_QUERY_PROFILE_TEXT_BYTES`] on a character boundary.
fn bounded(text: &str) -> String {
    let mut end = text.len().min(MAX_QUERY_PROFILE_TEXT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The node's own measured metrics, summed across partitions and tasks, and
/// its planner row estimate.
///
/// Measured values are those the operator registered; a metric it never
/// registered is absent, never zero. Timestamps, ratios, and custom values
/// are omitted because they have no single additive value.
fn node_metrics(
    statistics: &StatisticsContext,
    plan: &dyn ExecutionPlan,
) -> Vec<QueryProfileMetric> {
    let mut metrics = Vec::new();
    let actual = |name: &str, value: usize, unit| QueryProfileMetric {
        name: bounded(name),
        value: u64::try_from(value).unwrap_or(u64::MAX),
        unit,
        basis: QueryProfileBasis::Actual,
    };
    if let Some(set) = plan.metrics() {
        for metric in set.aggregate_by_name().iter() {
            let value = metric.value();
            let name = value.name();
            match value {
                MetricValue::OutputRows(_) | MetricValue::SpilledRows(_) => {
                    metrics.push(actual(name, value.as_usize(), QueryProfileUnit::Rows));
                }
                MetricValue::OutputBatches(_) => {
                    metrics.push(actual(name, value.as_usize(), QueryProfileUnit::Batches));
                }
                MetricValue::OutputBytes(_)
                | MetricValue::SpilledBytes(_)
                | MetricValue::CurrentMemoryUsage(_)
                | MetricValue::PeakMemoryUsage { .. } => {
                    metrics.push(actual(name, value.as_usize(), QueryProfileUnit::Bytes));
                }
                MetricValue::ElapsedCompute(_) | MetricValue::Time { .. } => {
                    metrics.push(actual(
                        name,
                        value.as_usize(),
                        QueryProfileUnit::Nanoseconds,
                    ));
                }
                MetricValue::SpillCount(_) => {
                    metrics.push(actual(name, value.as_usize(), QueryProfileUnit::Count));
                }
                MetricValue::Count { .. } | MetricValue::Gauge { .. } => {
                    metrics.push(actual(name, value.as_usize(), named_unit(name)));
                }
                MetricValue::PruningMetrics {
                    pruning_metrics, ..
                } => {
                    metrics.push(actual(
                        &format!("{name}_pruned"),
                        pruning_metrics.pruned(),
                        QueryProfileUnit::Count,
                    ));
                    metrics.push(actual(
                        &format!("{name}_matched"),
                        pruning_metrics.matched(),
                        QueryProfileUnit::Count,
                    ));
                }
                MetricValue::StartTimestamp(_)
                | MetricValue::EndTimestamp(_)
                | MetricValue::Ratio { .. }
                | MetricValue::Custom { .. } => {}
            }
        }
    }
    metrics.sort_by(|left, right| left.name.cmp(&right.name));
    metrics.truncate(MAX_QUERY_PROFILE_NODE_METRICS - 1);
    if let Ok(statistics) = statistics.compute(plan, &StatisticsArgs::new())
        && let Some(rows) = statistics.num_rows.get_value()
    {
        metrics.push(QueryProfileMetric {
            name: "estimated_rows".to_owned(),
            value: u64::try_from(*rows).unwrap_or(u64::MAX),
            unit: QueryProfileUnit::Rows,
            basis: QueryProfileBasis::Estimated,
        });
    }
    metrics
}

/// The unit a named counter reports, from its conventional suffix.
fn named_unit(name: &str) -> QueryProfileUnit {
    if name.ends_with("bytes") || name.contains("mem") {
        QueryProfileUnit::Bytes
    } else if name.ends_with("rows") {
        QueryProfileUnit::Rows
    } else {
        QueryProfileUnit::Count
    }
}

/// Redacted physical expressions rendered for `plan`, bounded to
/// [`MAX_QUERY_PROFILE_NODE_EXPRESSIONS`].
///
/// Only operators whose expressions are typed physical expressions are
/// rendered: a filter's predicate, a projection's expressions, a sort's keys,
/// a hash join's keys, and an aggregate's grouping keys and function names.
/// Binds reach the plan as literals, so they are redacted with them; a scan's
/// storage locators and pushed predicates are never rendered.
fn redacted_expressions(plan: &dyn ExecutionPlan) -> Vec<String> {
    use datafusion::physical_plan::aggregates::AggregateExec;
    use datafusion::physical_plan::filter::FilterExec;
    use datafusion::physical_plan::joins::HashJoinExec;
    use datafusion::physical_plan::projection::ProjectionExec;
    use datafusion::physical_plan::sorts::sort::SortExec;

    let mut expressions = Vec::new();
    if let Some(filter) = plan.downcast_ref::<FilterExec>() {
        expressions.push(redacted(filter.predicate()));
    } else if let Some(projection) = plan.downcast_ref::<ProjectionExec>() {
        expressions.extend(projection.expr().iter().map(|item| redacted(&item.expr)));
    } else if let Some(sort) = plan.downcast_ref::<SortExec>() {
        expressions.extend(sort.expr().iter().map(|key| redacted(&key.expr)));
    } else if let Some(join) = plan.downcast_ref::<HashJoinExec>() {
        expressions.extend(
            join.on()
                .iter()
                .map(|(left, right)| format!("{} = {}", redacted(left), redacted(right))),
        );
    } else if let Some(aggregate) = plan.downcast_ref::<AggregateExec>() {
        expressions.extend(
            aggregate
                .group_expr()
                .expr()
                .iter()
                .map(|(expr, _)| redacted(expr)),
        );
        expressions.extend(
            aggregate
                .aggr_expr()
                .iter()
                .map(|function| format!("{}(..)", function.fun().name())),
        );
    }
    expressions.truncate(MAX_QUERY_PROFILE_NODE_EXPRESSIONS);
    expressions.iter().map(|text| bounded(text)).collect()
}

/// `expr` rendered with every literal replaced by `?`.
fn redacted(expr: &Arc<dyn PhysicalExpr>) -> String {
    use datafusion::common::ScalarValue;
    use datafusion::common::tree_node::{Transformed, TreeNode as _};
    use datafusion::physical_expr::expressions::Literal;

    Arc::clone(expr)
        .transform_down(|node| {
            Ok(if node.downcast_ref::<Literal>().is_some() {
                Transformed::yes(
                    Arc::new(Literal::new(ScalarValue::Utf8(Some("?".to_owned()))))
                        as Arc<dyn PhysicalExpr>,
                )
            } else {
                Transformed::no(node)
            })
        })
        .map_or_else(|_| "?".to_owned(), |redacted| redacted.data.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::execution::TaskContext;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{binary, col, lit};
    use datafusion::physical_plan::filter::FilterExec;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use wyrd_runtime::{CardPermissionScope, Permission, PermissionScope};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{QueryClass, QueryTerminalOutcome};
    use wyrd_spec::vala::query_profile::{
        MAX_QUERY_PROFILE_SOURCE_PERMISSIONS, QueryProfileBasis, QueryProfileCompleteness,
        QueryProfileEdge, QueryProfileGap, QueryProfileMetric, QueryProfileNode, QueryProfileUnit,
    };

    use super::QueryProfile;

    /// Executes `id > 4` over `id < 70` over three rows and returns the root.
    async fn executed_filters() -> Arc<dyn ExecutionPlan> {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1, 5, 50]))],
        )
        .expect("batch matches schema");
        let source = MemorySourceConfig::try_new_exec(&[vec![batch]], Arc::clone(&schema), None)
            .expect("memory source");
        let predicate = |op, value: i64| {
            binary(
                col("id", &schema).expect("id column"),
                op,
                lit(value),
                &schema,
            )
            .expect("comparison")
        };
        let inner: Arc<dyn ExecutionPlan> = Arc::new(
            FilterExec::try_new(predicate(Operator::Lt, 70), source).expect("inner filter"),
        );
        let root: Arc<dyn ExecutionPlan> =
            Arc::new(FilterExec::try_new(predicate(Operator::Gt, 4), inner).expect("outer filter"));
        collect(Arc::clone(&root), Arc::new(TaskContext::default()))
            .await
            .expect("execute the filters");
        root
    }

    /// One execution yields distinct nodes for two operators of the same
    /// type, each with its own measured rows, an edge carrying the child's
    /// measured output, and literals redacted from its expression.
    #[tokio::test]
    async fn requested_profile_snapshots_distinct_executed_nodes() {
        let request_id = RequestId::now_v7();
        let profile = QueryProfile::requested(Some(request_id.clone()));
        let root = executed_filters().await;
        profile.fold_root(root.as_ref());
        drop(root);

        let document = profile
            .finish(QueryTerminalOutcome::Success, QueryClass::Interactive)
            .expect("a requested profile has a document");

        document.validate().expect("the document is within bounds");
        assert_eq!(document.request_id, request_id);
        let filters = document
            .nodes
            .iter()
            .filter(|node| node.operator == "FilterExec")
            .collect::<Vec<_>>();
        assert_eq!(filters.len(), 2, "two filters stay two nodes");
        assert_ne!(filters[0].id, filters[1].id);
        let rows = |node: &QueryProfileNode| {
            node.metrics
                .iter()
                .find(|metric| metric.name == "output_rows")
                .map(|metric| (metric.value, metric.unit, metric.basis))
        };
        assert_eq!(
            rows(filters[0]),
            Some((2, QueryProfileUnit::Rows, QueryProfileBasis::Actual))
        );
        assert_eq!(
            rows(filters[1]),
            Some((3, QueryProfileUnit::Rows, QueryProfileBasis::Actual))
        );
        assert!(document.edges.contains(&QueryProfileEdge {
            from: filters[1].id,
            to: filters[0].id,
            rows: Some(3),
        }));
        let source = document
            .nodes
            .iter()
            .find(|node| node.operator == "DataSourceExec")
            .expect("the memory source is a node");
        assert!(source.metrics.contains(&QueryProfileMetric {
            name: "estimated_rows".to_owned(),
            value: 3,
            unit: QueryProfileUnit::Rows,
            basis: QueryProfileBasis::Estimated,
        }));
        assert_eq!(filters[0].expressions, vec!["id@0 > ?".to_owned()]);
        assert!(
            document
                .nodes
                .iter()
                .flat_map(|node| &node.expressions)
                .all(|expression| !expression.contains("70") && !expression.contains('4'))
        );
        assert_eq!(
            document.coverage.metrics,
            QueryProfileCompleteness::Complete
        );
        assert!(document.stages.is_empty());
    }

    /// A reader some rows are hidden from is told the same of any root, on the
    /// leader or distributed, with its stage metrics or without: the document
    /// that is returned and the one that is retained hold one `RestrictedExec`
    /// and no operator, stage, edge, estimate or metric.
    ///
    /// # Panics
    ///
    /// Panics when a withheld document says anything of the root that ran.
    #[tokio::test]
    async fn a_withheld_profile_says_nothing_of_the_root_that_ran() {
        let root = executed_filters().await;
        let folds: [fn(&QueryProfile, &dyn ExecutionPlan); 3] = [
            QueryProfile::fold_root,
            QueryProfile::fold_distributed_root,
            QueryProfile::snapshot_unfolded,
        ];
        for fold in folds {
            let profile = QueryProfile::requested(Some(RequestId::now_v7()));
            profile.withhold_operators(true);
            fold(&profile, root.as_ref());
            let document = profile
                .finish(QueryTerminalOutcome::Success, QueryClass::Analytical)
                .expect("document");
            let [node] = document.nodes.as_slice() else {
                panic!("one node: {document:?}");
            };
            assert_eq!(node.operator, "RestrictedExec");
            assert!(node.expressions.is_empty() && node.metrics.is_empty());
            assert!(document.stages.is_empty() && document.edges.is_empty());
            assert!(document.coverage.gaps.is_empty(), "{document:?}");
            assert_eq!(
                document.coverage.metrics,
                QueryProfileCompleteness::Unavailable
            );
        }
    }

    /// An unrequested profile keeps no snapshot and has no document.
    #[tokio::test]
    async fn unrequested_profile_has_no_document() {
        let profile = QueryProfile::requested(None);
        let root = executed_filters().await;
        profile.fold_root(root.as_ref());
        assert!(
            profile
                .finish(QueryTerminalOutcome::Success, QueryClass::Interactive)
                .is_none()
        );
    }

    /// A failed execution and a distributed root without its stage metrics
    /// report the facts they have and name what is missing, never a zero.
    #[tokio::test]
    async fn partial_executions_report_their_gaps() {
        let failed = QueryProfile::requested(Some(RequestId::now_v7()));
        failed.fold_root(executed_filters().await.as_ref());
        let document = failed
            .finish(QueryTerminalOutcome::Failed, QueryClass::Interactive)
            .expect("document");
        assert_eq!(document.coverage.metrics, QueryProfileCompleteness::Partial);
        assert_eq!(document.coverage.gaps, vec![QueryProfileGap::NotCompleted]);
        assert!(!document.nodes.is_empty());

        let unfolded = QueryProfile::requested(Some(RequestId::now_v7()));
        unfolded.snapshot_unfolded(executed_filters().await.as_ref());
        let document = unfolded
            .finish(QueryTerminalOutcome::Failed, QueryClass::Analytical)
            .expect("document");
        assert_eq!(
            document.coverage.gaps,
            vec![
                QueryProfileGap::NotCompleted,
                QueryProfileGap::DistributedMetricsUnavailable
            ]
        );

        let never = QueryProfile::requested(Some(RequestId::now_v7()));
        let document = never
            .finish(QueryTerminalOutcome::Failed, QueryClass::Interactive)
            .expect("document");
        assert!(document.nodes.is_empty());
        assert_eq!(
            document.coverage.metrics,
            QueryProfileCompleteness::Unavailable
        );
    }

    /// History retains a document only when it holds every source permission
    /// the execution relied on: below and at the bound it is recorded whole,
    /// beyond it the caller's terminal keeps the bounded document and history
    /// records nothing.
    ///
    /// # Panics
    ///
    /// Panics when a set beyond the bound is recorded or one within it is not.
    #[test]
    fn history_records_only_complete_source_permissions() {
        for count in [
            MAX_QUERY_PROFILE_SOURCE_PERMISSIONS - 1,
            MAX_QUERY_PROFILE_SOURCE_PERMISSIONS,
            MAX_QUERY_PROFILE_SOURCE_PERMISSIONS + 1,
        ] {
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&recorded);
            let mut profile = QueryProfile::requested(Some(RequestId::now_v7()));
            profile
                .requested_doc
                .as_deref_mut()
                .expect("requested")
                .set_recording(
                    Arc::new(move |_, _, document| {
                        sink.lock().expect("recorded").push(document.clone());
                    }),
                    DataTenantId::new_v7(),
                    Attribution::unresolved(),
                );
            let sources = (0..count).map(|index| {
                Permission::executions_read_any().at(PermissionScope::Card(
                    CardPermissionScope::family(
                        CardKind::Service,
                        CardName::new(format!("service-{index}")).expect("card name"),
                    ),
                ))
            });
            // Each permission twice: duplicates never count toward the bound.
            profile
                .requested_doc
                .as_deref()
                .expect("requested")
                .sources
                .lock()
                .expect("sources")
                .extend(sources.clone().chain(sources));

            let document = profile
                .finish(QueryTerminalOutcome::Success, QueryClass::Interactive)
                .expect("a requested profile has a document");

            document.validate().expect("the document is within bounds");
            assert_eq!(
                document.source_permissions.len(),
                count.min(MAX_QUERY_PROFILE_SOURCE_PERMISSIONS)
            );
            let recorded = recorded.lock().expect("recorded");
            if count <= MAX_QUERY_PROFILE_SOURCE_PERMISSIONS {
                assert_eq!(*recorded, vec![document], "{count} sources are retained");
            } else {
                assert!(recorded.is_empty(), "{count} sources must not be retained");
            }
        }
    }
}
