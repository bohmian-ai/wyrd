//! Per-query execution profile: the Oracle's analog of `ClickHouse`
//! `ProfileEvents`.
//!
//! One [`QueryProfile`] follows one SQL attempt from its catalog pin to its
//! stream's terminal. The Oracle's own steps are timed into `DataFusion`
//! [`Time`] metrics registered on an [`ExecutionPlanMetricsSet`], with the
//! same scoped-guard pattern every `DataFusion` operator uses, and the executed
//! physical root's operator metrics are folded in once the query's admission
//! guard releases that root (see [`QueryProfile::fold_root`]). The profile is
//! emitted exactly once, when its last owner drops, as
//! [`ProfileFamily::ORACLE_QUERY`].
//!
//! A query whose request opted into profiling also keeps a per-node snapshot
//! of that same executed root, taken at the same release point, which
//! [`QueryProfile::document`] turns into the terminal's
//! [`QueryExecutionProfile`]. The snapshot holds values only, never the plan.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, MetricBuilder, MetricValue, Time,
};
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

use crate::profile::{ProfileFamily, ProfileValue};

/// Prefix naming the Oracle's own steps among the operator events.
const ORACLE_EVENT: &str = "Oracle";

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
    /// Prints the destination without the recorder, which has no state to show.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileRecording")
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

/// Accumulated time and counts for one query, emitted when the last owner drops.
///
/// Shared by the attempt's planned cut and its returned stream. The stream is
/// the last owner on every successful path, and drops it only after every
/// descendant of the query has settled, so the emitted profile includes every
/// operator's final metrics.
///
/// Times are `DataFusion` nanosecond totals summed across partitions, so an
/// operator's time may exceed the query's wall time when partitions overlap.
/// Only the leader's operators are folded; work a distributed stage ran on a
/// follower is reported only as far as the distributed metrics rewrite
/// returns it to the leader's plan.
#[derive(Debug)]
pub(crate) struct QueryProfile {
    /// Owner of every Oracle step metric below, read back once on drop.
    metrics: ExecutionPlanMetricsSet,
    /// The read-only tenant-scoped statement that returns every pointer.
    pub(crate) cut_read: Time,
    /// Reading every acquired table's metadata and manifests.
    pub(crate) cut_materialize: Time,
    /// Listing live Scribe streams on the frozen roster.
    pub(crate) scribe_listing: Time,
    /// Registering the pinned cut's table providers.
    pub(crate) provider_setup: Time,
    /// Planning the one physical root from SQL.
    pub(crate) physical_planning: Time,
    /// Estimating the bytes the plan scans and sizing its partitions.
    pub(crate) scan_sizing: Time,
    /// Acquiring query admission, queueing included.
    pub(crate) admission: Time,
    /// Staging the read decision and binding sources to the retained root.
    pub(crate) audit_bind: Time,
    /// Selections discarded because a captured Scribe reported a publication
    /// revision above the cut's, each followed by a fresh pin under the same
    /// profile.
    pub(crate) selection_retries: Count,
    /// Operator metrics folded from the executed root when its owner released
    /// it.
    ///
    /// The profile holds values, never the plan: an operator such as a
    /// `CollectLeft` hash join keeps memory reserved on its plan node, so a
    /// profile that held the root would keep that memory alive past the
    /// query's admission envelope.
    operators: Mutex<BTreeMap<String, ProfileValue>>,
    /// Request identity of an execution whose caller asked for its profile;
    /// `None` keeps no per-node snapshot.
    requested: Option<RequestId>,
    /// When the query's first Oracle step began, for its elapsed wall time.
    started: Instant,
    /// Per-node snapshot of the executed root, taken once at release.
    graph: Mutex<Option<ProfileGraph>>,
    /// Permissions this attempt's reads relied on, replaced by each pin.
    sources: Mutex<Vec<wyrd_runtime::Permission>>,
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

impl QueryProfile {
    /// Registers every Oracle step metric, keeping a per-node snapshot when
    /// `requested` names the execution whose caller asked for its profile.
    pub(crate) fn requested(requested: Option<RequestId>) -> Self {
        let metrics = ExecutionPlanMetricsSet::new();
        let step = |name: &'static str| {
            let time = Time::new();
            MetricBuilder::new(&metrics).build(MetricValue::Time {
                name: name.into(),
                time: time.clone(),
            });
            time
        };
        Self {
            cut_read: step("cut_read"),
            cut_materialize: step("cut_materialize"),
            scribe_listing: step("scribe_listing"),
            provider_setup: step("provider_setup"),
            physical_planning: step("physical_planning"),
            scan_sizing: step("scan_sizing"),
            admission: step("admission"),
            audit_bind: step("audit_bind"),
            selection_retries: MetricBuilder::new(&metrics).global_counter("selection_retries"),
            operators: Mutex::default(),
            requested,
            started: Instant::now(),
            graph: Mutex::default(),
            sources: Mutex::default(),
            recording: None,
            class: OnceLock::new(),
            finished: AtomicBool::new(false),
            metrics,
        }
    }

    /// Records the finished document of a requested profile through
    /// `recorder` in `tenant`'s history, attributed to `attribution`.
    pub(crate) fn recorded_by(
        mut self,
        recorder: QueryProfileRecorder,
        tenant: DataTenantId,
        attribution: Attribution,
    ) -> Self {
        if self.requested.is_some() {
            self.recording = Some(ProfileRecording {
                recorder,
                tenant,
                attribution,
            });
        }
        self
    }

    /// Notes the class derived from the executed root, which a run that
    /// fails before its stream opens reports.
    pub(crate) fn classified(&self, class: QueryClass) {
        let _ = self.class.set(class);
    }

    /// The finished document of an execution that ended with `outcome` on
    /// `query_class`, recorded in history the first time it is produced.
    ///
    /// History fails closed: an execution that relied on more distinct
    /// source permissions than one document carries
    /// ([`MAX_QUERY_PROFILE_SOURCE_PERMISSIONS`]) is not recorded, because a
    /// reopen checks only the retained set and a truncated set would let a
    /// reader keep access after an omitted source is revoked. The caller's
    /// own terminal still carries the bounded document.
    ///
    /// Returns `None` when profiling was not requested or the document was
    /// already finished.
    pub(crate) fn finish(
        &self,
        outcome: QueryTerminalOutcome,
        query_class: QueryClass,
    ) -> Option<QueryExecutionProfile> {
        if self.finished.swap(true, Ordering::AcqRel) {
            return None;
        }
        let document = self.document(outcome, query_class)?;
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

    /// Finishes a classified execution that failed before its stream opened,
    /// recording the facts it gathered; an attempt that never derived a
    /// class executed nothing and records nothing.
    pub(crate) fn finish_unopened(&self) {
        if let Some(class) = self.class.get() {
            let _ = self.finish(QueryTerminalOutcome::Failed, *class);
        }
    }

    /// Folds the executed root's operator metrics into this profile.
    ///
    /// The root's owner calls it while releasing the root, once the values
    /// are final: the admission guard for an Interactive root, after the
    /// query is cancelled, and an Analytical graph's metric fold for the
    /// metric-carrier plan its follower metrics were folded into. Either
    /// owner then drops the root before the query's envelope is released. An
    /// attempt executes one root, so this runs at most once per profile.
    pub(crate) fn fold_root(&self, root: &dyn ExecutionPlan) {
        let mut operators = self
            .operators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::fold_plan(root, &mut operators);
        drop(operators);
        self.snapshot(root, false);
    }

    /// Records the permissions the pinned cut's resolved tables were read
    /// under, replacing those of an earlier pin of the same attempt.
    ///
    /// A managed verification table read through execution read relies on
    /// the execution-read scopes that selected its rows; every other table on
    /// its own scoped query grant.
    pub(crate) fn record_sources(
        &self,
        context: &super::AuthorizedQueryContext,
        resolved: &[(crate::catalog::TenantTableBinding, crate::catalog::TableUid)],
    ) {
        if self.requested.is_none() {
            return;
        }
        let permissions = &context.principal.effective_permissions;
        let executions = (
            wyrd_runtime::Resource::Executions,
            wyrd_runtime::Action::Read,
        );
        let parent_reader = permissions.covers_operation(&executions.0, &executions.1);
        let mut required = Vec::new();
        for (binding, table_uid) in resolved {
            if parent_reader
                && binding.table_ref.namespace == crate::namespaces::BifrostNamespace::Verification
            {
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
                continue;
            }
            required.push(wyrd_runtime::Permission {
                resource: wyrd_runtime::Resource::BifrostQuery,
                action: wyrd_runtime::Action::Read,
                scope: super::resolved_table_scope(binding, table_uid),
            });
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

    /// Records that the planned query reaches gateway payload columns, so a
    /// retained profile requires payload read as well.
    pub(crate) fn record_payload_read(&self) {
        if self.requested.is_none() {
            return;
        }
        let payload = wyrd_runtime::Permission::gateway_payload_read();
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sources.contains(&payload) {
            sources.push(payload);
        }
    }

    /// Snapshots a distributed root whose stage metrics never returned.
    ///
    /// The root's owner calls it when it drops an Analytical root without its
    /// follower-metric rewrite: the leader's own operators still carry their
    /// final values, while every remote stage is reported as missing rather
    /// than as zero. Fleet counters are not folded from such a root.
    pub(crate) fn snapshot_unfolded(&self, root: &dyn ExecutionPlan) {
        self.snapshot(root, true);
    }

    /// Takes the one per-node snapshot of `root` when profiling was requested.
    fn snapshot(&self, root: &dyn ExecutionPlan, remote_metrics_missing: bool) {
        if self.requested.is_none() {
            return;
        }
        let mut graph = self
            .graph
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if graph.is_none() {
            *graph = Some(ProfileGraph::of(root, remote_metrics_missing));
        }
    }

    /// The executed profile document for a terminal with `outcome` on
    /// `query_class`, or `None` when profiling was not requested.
    ///
    /// Built from values already snapshotted; it never waits for metrics.
    pub(crate) fn document(
        &self,
        outcome: QueryTerminalOutcome,
        query_class: QueryClass,
    ) -> Option<QueryExecutionProfile> {
        let request_id = self.requested.clone()?;
        let graph = self
            .graph
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        let steps = self.metrics.clone_inner();
        let phases = PHASES
            .iter()
            .filter_map(|(name, phase)| {
                let elapsed_ns = steps.sum_by_name(name)?.as_usize();
                Some(QueryProfilePhase {
                    phase: *phase,
                    elapsed_ns: u64::try_from(elapsed_ns).unwrap_or(u64::MAX),
                })
            })
            .collect();
        let coverage = graph.coverage(outcome);
        let mut source_permissions = self.distinct_sources();
        source_permissions.truncate(MAX_QUERY_PROFILE_SOURCE_PERMISSIONS);
        Some(QueryExecutionProfile {
            version: QUERY_EXECUTION_PROFILE_VERSION,
            request_id,
            query_class,
            outcome,
            wall_time_ns: u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            phases,
            stages: graph.stages,
            nodes: graph.nodes,
            edges: graph.edges,
            coverage,
            source_permissions,
        })
    }

    /// Every distinct permission the execution's reads relied on, in a
    /// stable order.
    fn distinct_sources(&self) -> Vec<wyrd_runtime::Permission> {
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Display omits a scope's object, so the order keys on every field;
        // equal permissions are then adjacent for `dedup`.
        sources.sort_by_cached_key(|permission| format!("{permission:?}"));
        sources.dedup();
        sources
    }

    /// Collects every event: the Oracle's steps, then each operator's metrics.
    ///
    /// Events are keyed `<operator>.<metric>`, summed across partitions and
    /// across operators of the same name. Only time and count metrics are
    /// kept; gauges, timestamps, ratios, and pruning summaries do not sum
    /// meaningfully across queries.
    fn events(&self) -> BTreeMap<String, ProfileValue> {
        let mut events = BTreeMap::new();
        ProfileValue::fold(ORACLE_EVENT, &self.metrics.clone_inner(), &mut events);
        events.extend(
            self.operators
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(event, value)| (event.clone(), *value)),
        );
        events
    }

    /// Folds one operator's metrics and then its children's.
    fn fold_plan(plan: &dyn ExecutionPlan, events: &mut BTreeMap<String, ProfileValue>) {
        if let Some(metrics) = plan.metrics() {
            ProfileValue::fold(plan.name(), &metrics.aggregate_by_name(), events);
        }
        for child in plan.children() {
            Self::fold_plan(child.as_ref(), events);
        }
    }
}

/// Oracle step metric names and the phase each reports.
const PHASES: [(&str, QueryProfilePhaseName); 8] = [
    ("cut_read", QueryProfilePhaseName::CutRead),
    ("cut_materialize", QueryProfilePhaseName::CutMaterialize),
    ("scribe_listing", QueryProfilePhaseName::ScribeListing),
    ("provider_setup", QueryProfilePhaseName::ProviderSetup),
    ("physical_planning", QueryProfilePhaseName::PhysicalPlanning),
    ("scan_sizing", QueryProfilePhaseName::ScanSizing),
    ("admission", QueryProfilePhaseName::Admission),
    ("audit_bind", QueryProfilePhaseName::AuditBind),
];

impl ProfileGraph {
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

impl Drop for QueryProfile {
    /// Emits the profile once as [`ProfileFamily::ORACLE_QUERY`]: global
    /// counters, divided by the profile count for the mean per query, and
    /// one DEBUG event.
    fn drop(&mut self) {
        ProfileFamily::ORACLE_QUERY.emit(&self.events());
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

/// The operator's expressions with every literal replaced by `?`.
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
    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::TaskContext;
    use datafusion::physical_expr::expressions::lit;
    use datafusion::physical_plan::empty::EmptyExec;
    use datafusion::physical_plan::filter::FilterExec;
    use datafusion::physical_plan::{ExecutionPlan, collect};

    use super::QueryProfile;
    use crate::profile::ProfileValue;
    use wyrd_spec::vala::api::{QueryClass, QueryTerminalOutcome};
    use wyrd_spec::vala::query_profile::{
        QueryProfileBasis, QueryProfileCompleteness, QueryProfileEdge, QueryProfileGap,
        QueryProfileMetric, QueryProfileNode, QueryProfileUnit,
    };

    /// A timed Oracle step and the executed root's operators both appear,
    /// keyed by operator and metric name.
    #[tokio::test]
    async fn profile_folds_oracle_steps_and_operator_metrics() {
        let profile = QueryProfile::requested(None);
        profile
            .cut_read
            .add_duration(std::time::Duration::from_micros(5));
        profile.selection_retries.add(1);
        let empty = Arc::new(EmptyExec::new(Arc::new(Schema::new(vec![Field::new(
            "id",
            DataType::Int64,
            false,
        )]))));
        let root: Arc<dyn ExecutionPlan> =
            Arc::new(FilterExec::try_new(lit(true), empty).expect("filter over an empty input"));
        collect(Arc::clone(&root), Arc::new(TaskContext::default()))
            .await
            .expect("execute the empty root");
        profile.fold_root(root.as_ref());

        let events = profile.events();

        assert_eq!(
            events.get("Oracle.cut_read"),
            Some(&ProfileValue::Nanoseconds(5_000))
        );
        assert_eq!(
            events.get("Oracle.selection_retries"),
            Some(&ProfileValue::Count(1))
        );
        assert_eq!(
            events.get("FilterExec.output_rows"),
            Some(&ProfileValue::Count(0))
        );
    }

    /// Executes `id > 4` over `id < 70` over three rows and returns the root.
    async fn executed_filters() -> Arc<dyn ExecutionPlan> {
        use arrow::array::Int64Array;
        use arrow::record_batch::RecordBatch;
        use datafusion::datasource::memory::MemorySourceConfig;
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{binary, col};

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
        let request_id = wyrd_spec::request_id::RequestId::now_v7();
        let profile = QueryProfile::requested(Some(request_id.clone()));
        let root = executed_filters().await;
        profile.fold_root(root.as_ref());
        drop(root);

        let document = profile
            .document(QueryTerminalOutcome::Success, QueryClass::Interactive)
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

    /// An unrequested profile keeps no snapshot and has no document.
    #[tokio::test]
    async fn unrequested_profile_has_no_document() {
        let profile = QueryProfile::requested(None);
        let root = executed_filters().await;
        profile.fold_root(root.as_ref());
        assert!(
            profile
                .document(QueryTerminalOutcome::Success, QueryClass::Interactive)
                .is_none()
        );
    }

    /// A failed execution and a distributed root without its stage metrics
    /// report the facts they have and name what is missing, never a zero.
    #[tokio::test]
    async fn partial_executions_report_their_gaps() {
        let failed = QueryProfile::requested(Some(wyrd_spec::request_id::RequestId::now_v7()));
        failed.fold_root(executed_filters().await.as_ref());
        let document = failed
            .document(QueryTerminalOutcome::Failed, QueryClass::Interactive)
            .expect("document");
        assert_eq!(document.coverage.metrics, QueryProfileCompleteness::Partial);
        assert_eq!(document.coverage.gaps, vec![QueryProfileGap::NotCompleted]);
        assert!(!document.nodes.is_empty());

        let unfolded = QueryProfile::requested(Some(wyrd_spec::request_id::RequestId::now_v7()));
        unfolded.snapshot_unfolded(executed_filters().await.as_ref());
        let document = unfolded
            .document(QueryTerminalOutcome::Failed, QueryClass::Analytical)
            .expect("document");
        assert_eq!(
            document.coverage.gaps,
            vec![
                QueryProfileGap::NotCompleted,
                QueryProfileGap::DistributedMetricsUnavailable
            ]
        );

        let never = QueryProfile::requested(Some(wyrd_spec::request_id::RequestId::now_v7()));
        let document = never
            .document(QueryTerminalOutcome::Failed, QueryClass::Interactive)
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
        use std::sync::Mutex;

        use wyrd_runtime::{CardPermissionScope, Permission, PermissionScope};
        use wyrd_spec::DataTenantId;
        use wyrd_spec::auth::Attribution;
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::CardName;
        use wyrd_spec::vala::query_profile::MAX_QUERY_PROFILE_SOURCE_PERMISSIONS;

        for count in [
            MAX_QUERY_PROFILE_SOURCE_PERMISSIONS - 1,
            MAX_QUERY_PROFILE_SOURCE_PERMISSIONS,
            MAX_QUERY_PROFILE_SOURCE_PERMISSIONS + 1,
        ] {
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&recorded);
            let profile = QueryProfile::requested(Some(wyrd_spec::request_id::RequestId::now_v7()))
                .recorded_by(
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
