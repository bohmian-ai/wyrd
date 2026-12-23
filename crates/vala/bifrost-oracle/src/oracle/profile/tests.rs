use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::expressions::lit;
use datafusion::physical_plan::empty::EmptyExec;
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::{ExecutionPlan, collect};

use super::QueryProfile;
use crate::profile::ProfileValue;

/// A timed Oracle step and the executed root's operators both appear,
/// keyed by operator and metric name.
#[tokio::test]
async fn profile_folds_oracle_steps_and_executed_operators() {
    let profile = QueryProfile::with_enabled(true);
    profile
        .cut_read
        .record_duration(std::time::Duration::from_micros(5));
    profile.selection_retries.add(1);

    let empty = Arc::new(EmptyExec::new(Arc::new(Schema::new(vec![Field::new(
        "a",
        DataType::Int64,
        false,
    )]))));
    let root: Arc<dyn ExecutionPlan> =
        Arc::new(FilterExec::try_new(lit(true), empty).expect("filter plan"));
    let batches = collect(Arc::clone(&root), Arc::new(TaskContext::default()))
        .await
        .expect("empty filter executes");
    assert!(batches.is_empty());

    profile.fold_root(root.as_ref());
    let events = profile.events();

    assert_eq!(
        events.get("Oracle.cut_read"),
        Some(&ProfileValue::Nanoseconds(5_000)),
        "Oracle step duration must convert microseconds to exact nanoseconds: {events:?}"
    );
    assert_eq!(
        events.get("Oracle.selection_retries"),
        Some(&ProfileValue::Count(1)),
        "Oracle selection retry count missing: {events:?}"
    );
    assert!(
        matches!(
            events.get("FilterExec.elapsed_compute"),
            Some(ProfileValue::Nanoseconds(_))
        ),
        "operator compute time missing: {events:?}"
    );
    assert_eq!(
        events.get("FilterExec.output_rows"),
        Some(&ProfileValue::Count(0)),
        "operator row count missing: {events:?}"
    );
}

/// Recording `metrics::Recorder` used to prove enabled `QueryProfile`
/// emission without mutating the process-global recorder.
struct RecordingMetrics {
    /// Shared map accumulating increments by formatted metric key.
    counts: Arc<std::sync::Mutex<BTreeMap<String, u64>>>,
}

impl RecordingMetrics {
    /// Creates a fresh [`RecordingMetrics`] recorder and its shared counter map.
    fn new() -> (Self, Arc<std::sync::Mutex<BTreeMap<String, u64>>>) {
        let counts = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        (
            Self {
                counts: Arc::clone(&counts),
            },
            counts,
        )
    }
}

/// Per-key counter handle backed by [`RecordingMetrics::counts`].
struct RecordingCounter {
    /// Formatted metric name and sorted labels for this counter.
    key: String,
    /// Shared map updated on [`Self::increment`] and [`Self::absolute`].
    counts: Arc<std::sync::Mutex<BTreeMap<String, u64>>>,
}

impl metrics::CounterFn for RecordingCounter {
    /// Adds `value` to this counter's recorded total.
    ///
    /// # Panics
    ///
    /// Panics if the shared counts mutex is poisoned.
    fn increment(&self, value: u64) {
        let mut guard = self.counts.lock().expect("counts lock");
        *guard.entry(self.key.clone()).or_insert(0) += value;
    }

    /// Sets this counter's recorded value to `value`.
    ///
    /// # Panics
    ///
    /// Panics if the shared counts mutex is poisoned.
    fn absolute(&self, value: u64) {
        let mut guard = self.counts.lock().expect("counts lock");
        guard.insert(self.key.clone(), value);
    }
}

impl metrics::Recorder for RecordingMetrics {
    /// Ignores counter descriptions in this test recorder.
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Ignores gauge descriptions in this test recorder.
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Ignores histogram descriptions in this test recorder.
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Registers a [`RecordingCounter`] writing into [`Self::counts`].
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        let label = key
            .labels()
            .map(|l| format!("{}={}", l.key(), l.value()))
            .collect::<Vec<_>>()
            .join(",");
        let full = if label.is_empty() {
            key.name().to_owned()
        } else {
            format!("{}[{label}]", key.name())
        };
        metrics::Counter::from_arc(Arc::new(RecordingCounter {
            key: full,
            counts: Arc::clone(&self.counts),
        }))
    }
    /// Returns a noop gauge handle.
    fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        metrics::Gauge::noop()
    }
    /// Returns a noop histogram handle.
    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

/// Disabled profiling avoids per-query allocation, timing, and operator
/// folding; an installed recorder allocates an enabled profile and emits it
/// once only after its last descendant owner drops.
///
/// # Panics
///
/// Panics when disabled queries allocate distinct profiles or fold metrics,
/// when an enabled profile emits before its last descendant drops, or when
/// expected profile counters are missing after settlement.
#[tokio::test]
async fn s10_disabled_profile_avoids_allocation_and_enabled_emits_once_after_settlement() {
    // 1. Disabled path: no local/global metrics recorder and no DEBUG subscriber.
    let disabled_a = QueryProfile::new_if_enabled().unwrap_or_else(QueryProfile::disabled_shared);
    let disabled_b = QueryProfile::new_if_enabled().unwrap_or_else(QueryProfile::disabled_shared);
    assert!(!disabled_a.is_enabled());
    assert!(
        Arc::ptr_eq(&disabled_a, &disabled_b),
        "disabled queries must reuse the shared profile without per-query allocation"
    );
    let empty = Arc::new(EmptyExec::new(Arc::new(Schema::new(vec![Field::new(
        "a",
        DataType::Int64,
        false,
    )]))));
    let root: Arc<dyn ExecutionPlan> =
        Arc::new(FilterExec::try_new(lit(true), empty).expect("filter plan"));
    let batches = collect(Arc::clone(&root), Arc::new(TaskContext::default()))
        .await
        .expect("empty filter executes");
    assert!(batches.is_empty());

    disabled_a.cut_read.timer().done();
    disabled_a.fold_root(root.as_ref());
    assert_eq!(disabled_a.cut_read.value(), 0);
    assert!(
        disabled_a
            .operators
            .lock()
            .expect("operators lock")
            .is_empty(),
        "disabled profile must skip operator metric folding"
    );

    // 2. Enabled path: installed metrics recorder allocates a distinct
    //    profile and emits exactly once when the last descendant drops.
    let (recorder, counts) = RecordingMetrics::new();
    metrics::with_local_recorder(&recorder, || {
        let enabled = QueryProfile::new_if_enabled()
            .expect("installed metrics recorder must enable QueryProfile");
        assert!(enabled.is_enabled());
        assert!(!Arc::ptr_eq(&enabled, &disabled_a));

        enabled.cut_read.timer().done();
        let descendant = Arc::clone(&enabled);
        drop(enabled);
        assert_eq!(
            counts
                .lock()
                .expect("counts lock")
                .get("oracle_query_profiles_total")
                .copied()
                .unwrap_or(0),
            0,
            "profile must not emit before descendants settle"
        );

        descendant.fold_root(root.as_ref());
        drop(descendant);
    });

    let emitted = counts.lock().expect("counts lock");
    assert_eq!(
        emitted.get("oracle_query_profiles_total").copied(),
        Some(1),
        "enabled profile must emit exactly once after last owner drops: {emitted:?}"
    );
    assert!(
        emitted.contains_key("oracle_query_profile_nanoseconds_total[event=Oracle.cut_read]"),
        "Oracle step metric missing from enabled emission: {emitted:?}"
    );
    assert!(
        emitted.contains_key("oracle_query_profile_count_total[event=FilterExec.output_rows]"),
        "folded operator metric missing from enabled emission: {emitted:?}"
    );
}

/// Synthetic work-diagnostic counter values attached to one
/// [`SyntheticWorkPlan`] node.
#[derive(Debug, Default, Clone, Copy)]
struct SyntheticWorkCounts {
    /// `prepared_tiles_consumed` count.
    prepared_tiles: usize,
    /// `generic_decode_spans` count.
    generic_spans: usize,
    /// `code_domain_rows` count.
    code_domain_rows: usize,
    /// `deferred_materializations` count.
    deferred_materializations: usize,
    /// `full_string_fallback_rows` count.
    full_string_fallback_rows: usize,
    /// `fused_distinct_rider_rows` count.
    fused_distinct_rider_rows: usize,
    /// `two_pass_admitted_keys` count.
    two_pass_admitted_keys: usize,
    /// `two_pass_eliminated_rows` count.
    two_pass_eliminated_rows: usize,
    /// `two_pass_declined` count.
    two_pass_declined: usize,
    /// `topk_payload_rows_gathered` count.
    topk_payload_rows_gathered: usize,
    /// `unordered_limit_locked_groups` count.
    unordered_limit_locked_groups: usize,
}

/// Minimal `ExecutionPlan` emitting synthetic work-diagnostic
/// counters and `output_rows` for unit testing [`QueryProfile::fold_root`]
/// across multi-node trees.
#[derive(Debug)]
struct SyntheticWorkPlan {
    /// Operator name reported by [`ExecutionPlan::name`].
    name: &'static str,
    /// Plan schema (unused at runtime; this plan is never executed).
    schema: Arc<Schema>,
    /// Pre-computed plan properties.
    properties: Arc<datafusion::physical_plan::PlanProperties>,
    /// Metrics reported by [`ExecutionPlan::metrics`].
    metrics: datafusion::physical_plan::metrics::ExecutionPlanMetricsSet,
    /// Child plans folded recursively.
    children: Vec<Arc<dyn ExecutionPlan>>,
}

impl SyntheticWorkPlan {
    /// Builds a synthetic plan node with all 11 work-diagnostic counts
    /// and optional children.
    fn new(counts: SyntheticWorkCounts, children: Vec<Arc<dyn ExecutionPlan>>) -> Arc<Self> {
        use datafusion::physical_expr::EquivalenceProperties;
        use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
        use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
        use datafusion::physical_plan::{Partitioning, PlanProperties};

        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        let metrics = ExecutionPlanMetricsSet::new();
        for (name, value) in [
            (super::PREPARED_TILES_CONSUMED_METRIC, counts.prepared_tiles),
            (super::GENERIC_DECODE_SPANS_METRIC, counts.generic_spans),
            (super::CODE_DOMAIN_ROWS_METRIC, counts.code_domain_rows),
            (
                super::DEFERRED_MATERIALIZATIONS_METRIC,
                counts.deferred_materializations,
            ),
            (
                super::FULL_STRING_FALLBACK_ROWS_METRIC,
                counts.full_string_fallback_rows,
            ),
            (
                super::FUSED_DISTINCT_RIDER_ROWS_METRIC,
                counts.fused_distinct_rider_rows,
            ),
            (
                super::TWO_PASS_ADMITTED_KEYS_METRIC,
                counts.two_pass_admitted_keys,
            ),
            (
                super::TWO_PASS_ELIMINATED_ROWS_METRIC,
                counts.two_pass_eliminated_rows,
            ),
            (super::TWO_PASS_DECLINED_METRIC, counts.two_pass_declined),
            (
                super::TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
                counts.topk_payload_rows_gathered,
            ),
            (
                super::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
                counts.unordered_limit_locked_groups,
            ),
        ] {
            let counter = MetricBuilder::new(&metrics).counter(name, 0);
            counter.add(value);
        }
        let rows = MetricBuilder::new(&metrics).output_rows(0);
        rows.add(1);
        Arc::new(Self {
            name: "SyntheticWorkPlan",
            schema,
            properties,
            metrics,
            children,
        })
    }

    /// Builds a synthetic plan node simulating a worker that executed with
    /// work-diagnostic capture disabled (baseline `output_rows` only, zero
    /// work-diagnostic counters).
    fn without_work_metrics(children: Vec<Arc<dyn ExecutionPlan>>) -> Arc<Self> {
        use datafusion::physical_expr::EquivalenceProperties;
        use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
        use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
        use datafusion::physical_plan::{Partitioning, PlanProperties};

        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        let metrics = ExecutionPlanMetricsSet::new();
        let rows = MetricBuilder::new(&metrics).output_rows(0);
        rows.add(1);
        Arc::new(Self {
            name: "SyntheticWorkPlan",
            schema,
            properties,
            metrics,
            children,
        })
    }

    /// Builds a two-partition synthetic plan node simulating a distributed
    /// stage where partition 0 executed with work-diagnostic capture
    /// enabled and partition 1 executed on a remote worker without capture.
    fn with_mixed_worker_partitions(captured_counts: SyntheticWorkCounts) -> Arc<Self> {
        use datafusion::physical_expr::EquivalenceProperties;
        use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
        use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
        use datafusion::physical_plan::{Partitioning, PlanProperties};

        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(2),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        let metrics = ExecutionPlanMetricsSet::new();
        // Partition 0: capture enabled.
        MetricBuilder::new(&metrics)
            .counter(super::PREPARED_TILES_CONSUMED_METRIC, 0)
            .add(captured_counts.prepared_tiles);
        MetricBuilder::new(&metrics)
            .counter(super::GENERIC_DECODE_SPANS_METRIC, 0)
            .add(captured_counts.generic_spans);
        MetricBuilder::new(&metrics).output_rows(0).add(10);
        // Partition 1: capture disabled (baseline metrics only).
        MetricBuilder::new(&metrics).output_rows(1).add(10);
        Arc::new(Self {
            name: "SyntheticWorkPlan",
            schema,
            properties,
            metrics,
            children: Vec::new(),
        })
    }

    /// Builds a named synthetic plan node with baseline `output_rows` only.
    fn named_without_work_metrics(name: &'static str) -> Arc<Self> {
        let mut plan = Self::without_work_metrics(Vec::new());
        Arc::get_mut(&mut plan).expect("unique Arc").name = name;
        plan
    }
}

impl datafusion::physical_plan::DisplayAs for SyntheticWorkPlan {
    fn fmt_as(
        &self,
        _t: datafusion::physical_plan::DisplayFormatType,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl ExecutionPlan for SyntheticWorkPlan {
    fn name(&self) -> &'static str {
        self.name
    }

    fn properties(&self) -> &Arc<datafusion::physical_plan::PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.children.iter().collect()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            name: self.name,
            schema: Arc::clone(&self.schema),
            properties: Arc::clone(&self.properties),
            metrics: self.metrics.clone(),
            children,
        }))
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        ) -> datafusion::error::Result<
            datafusion::common::tree_node::TreeNodeRecursion,
        >,
    ) -> datafusion::error::Result<datafusion::common::tree_node::TreeNodeRecursion> {
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    }

    fn execute(
        &self,
        _partition: usize,
        _context: Arc<TaskContext>,
    ) -> datafusion::error::Result<datafusion::physical_plan::SendableRecordBatchStream> {
        Err(datafusion::error::DataFusionError::NotImplemented(
            "SyntheticWorkPlan is a metrics-only test fixture".to_owned(),
        ))
    }

    fn metrics(&self) -> Option<datafusion::physical_plan::metrics::MetricsSet> {
        Some(self.metrics.clone_inner())
    }
}

/// Installing an ordinary `metrics` recorder without
/// `WYRD_ORACLE_WORK_DIAGNOSTICS=1` allocates no work-diagnostic state and
/// suppresses all 11 work-diagnostic counters while still emitting
/// normal `QueryProfile` metrics.
///
/// # Panics
///
/// Panics if work-diagnostic state is allocated or any work-diagnostic
/// counter is emitted when work diagnostics are disabled.
#[test]
fn ordinary_metrics_recorder_does_not_enable_work_diagnostics() {
    let _off_guard = super::lock_work_diagnostics_off_for_test();
    assert!(
        !super::work_diagnostics_enabled(),
        "unit test expects WYRD_ORACLE_WORK_DIAGNOSTICS != 1"
    );
    let plan = SyntheticWorkPlan::new(
        SyntheticWorkCounts {
            prepared_tiles: 3,
            generic_spans: 2,
            code_domain_rows: 11,
            deferred_materializations: 4,
            full_string_fallback_rows: 5,
            fused_distinct_rider_rows: 6,
            two_pass_admitted_keys: 7,
            two_pass_eliminated_rows: 8,
            two_pass_declined: 1,
            topk_payload_rows_gathered: 9,
            unordered_limit_locked_groups: 10,
        },
        Vec::new(),
    );
    let (recorder, counts) = RecordingMetrics::new();
    metrics::with_local_recorder(&recorder, || {
        let profile =
            QueryProfile::new_if_enabled().expect("ordinary metrics recorder enables QueryProfile");
        assert!(
            profile.work_diagnostics.is_none(),
            "ordinary metrics recorder must not allocate WorkDiagnostics"
        );
        profile.fold_root(plan.as_ref());
        drop(profile);
    });

    let emitted = counts.lock().expect("counts lock");
    assert_eq!(emitted.get("oracle_query_profiles_total").copied(), Some(1));
    assert_eq!(
        emitted
            .get("oracle_query_profile_count_total[event=SyntheticWorkPlan.output_rows]")
            .copied(),
        Some(1),
        "ordinary operator metrics must still emit: {emitted:?}"
    );
    let all_work_metrics = [
        super::PREPARED_TILES_CONSUMED_METRIC,
        super::GENERIC_DECODE_SPANS_METRIC,
        super::CODE_DOMAIN_ROWS_METRIC,
        super::DEFERRED_MATERIALIZATIONS_METRIC,
        super::FULL_STRING_FALLBACK_ROWS_METRIC,
        super::FUSED_DISTINCT_RIDER_ROWS_METRIC,
        super::TWO_PASS_ADMITTED_KEYS_METRIC,
        super::TWO_PASS_ELIMINATED_ROWS_METRIC,
        super::TWO_PASS_DECLINED_METRIC,
        super::TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
        super::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
    ];
    assert!(
        !emitted
            .keys()
            .any(|k| all_work_metrics.iter().any(|metric| k.contains(metric))),
        "work-diagnostic counters must not emit without explicit opt-in: {emitted:?}"
    );
}

/// Enabled work diagnostics fold all 11 counters across a
/// multi-node tree once without double-counting, emit them as profile
/// counters, and record them on the active leader span.
///
/// # Panics
///
/// Panics if folded totals or emitted counters disagree with the plan tree.
#[test]
fn enabled_work_diagnostics_folds_tree_once_and_emits_counts() {
    let leaf_a: Arc<dyn ExecutionPlan> = SyntheticWorkPlan::new(
        SyntheticWorkCounts {
            prepared_tiles: 2,
            generic_spans: 0,
            code_domain_rows: 100,
            deferred_materializations: 3,
            full_string_fallback_rows: 4,
            fused_distinct_rider_rows: 12,
            two_pass_admitted_keys: 5,
            two_pass_eliminated_rows: 40,
            two_pass_declined: 0,
            topk_payload_rows_gathered: 2,
            unordered_limit_locked_groups: 6,
        },
        Vec::new(),
    );
    let leaf_b: Arc<dyn ExecutionPlan> = SyntheticWorkPlan::new(
        SyntheticWorkCounts {
            prepared_tiles: 5,
            generic_spans: 1,
            code_domain_rows: 250,
            deferred_materializations: 7,
            full_string_fallback_rows: 2,
            fused_distinct_rider_rows: 18,
            two_pass_admitted_keys: 9,
            two_pass_eliminated_rows: 60,
            two_pass_declined: 1,
            topk_payload_rows_gathered: 3,
            unordered_limit_locked_groups: 4,
        },
        Vec::new(),
    );
    let root = SyntheticWorkPlan::new(SyntheticWorkCounts::default(), vec![leaf_a, leaf_b]);

    let (recorder, counts) = RecordingMetrics::new();
    metrics::with_local_recorder(&recorder, || {
        let span = tracing::info_span!(
            "bifrost.oracle.stream",
            prepared_tiles_consumed = tracing::field::Empty,
            generic_decode_spans = tracing::field::Empty,
            code_domain_rows = tracing::field::Empty,
            deferred_materializations = tracing::field::Empty,
            full_string_fallback_rows = tracing::field::Empty,
            fused_distinct_rider_rows = tracing::field::Empty,
            two_pass_admitted_keys = tracing::field::Empty,
            two_pass_eliminated_rows = tracing::field::Empty,
            two_pass_declined = tracing::field::Empty,
            topk_payload_rows_gathered = tracing::field::Empty,
            unordered_limit_locked_groups = tracing::field::Empty,
        );
        let _entered = span.enter();
        let profile = QueryProfile::with_options(true, true);
        profile.fold_root(root.as_ref());
        let diag = profile
            .work_diagnostics
            .as_deref()
            .expect("work diagnostics allocated when enabled");
        assert_eq!(diag.prepared_tiles(), 7);
        assert_eq!(diag.generic_spans(), 1);
        assert_eq!(diag.code_domain_rows(), 350);
        assert_eq!(diag.deferred_materializations(), 10);
        assert_eq!(diag.full_string_fallback_rows(), 6);
        assert_eq!(diag.fused_distinct_rider_rows(), 30);
        assert_eq!(diag.two_pass_admitted_keys(), 14);
        assert_eq!(diag.two_pass_eliminated_rows(), 100);
        assert_eq!(diag.two_pass_declined(), 1);
        assert_eq!(diag.topk_payload_rows_gathered(), 5);
        assert_eq!(diag.unordered_limit_locked_groups(), 10);
        drop(profile);
    });

    let emitted = counts.lock().expect("counts lock");
    assert_eq!(emitted.get("oracle_query_profiles_total").copied(), Some(1));
    for (metric, expected) in [
        (super::PREPARED_TILES_CONSUMED_METRIC, 7),
        (super::GENERIC_DECODE_SPANS_METRIC, 1),
        (super::CODE_DOMAIN_ROWS_METRIC, 350),
        (super::DEFERRED_MATERIALIZATIONS_METRIC, 10),
        (super::FULL_STRING_FALLBACK_ROWS_METRIC, 6),
        (super::FUSED_DISTINCT_RIDER_ROWS_METRIC, 30),
        (super::TWO_PASS_ADMITTED_KEYS_METRIC, 14),
        (super::TWO_PASS_ELIMINATED_ROWS_METRIC, 100),
        (super::TWO_PASS_DECLINED_METRIC, 1),
        (super::TOPK_PAYLOAD_ROWS_GATHERED_METRIC, 5),
        (super::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC, 10),
    ] {
        let key = format!("oracle_query_profile_count_total[event=SyntheticWorkPlan.{metric}]");
        assert_eq!(
            emitted.get(&key).copied(),
            Some(expected),
            "{metric} must be summed across children once: {emitted:?}"
        );
    }
}

/// Captured `INFO "Oracle query work diagnostics"` event fields emitted by
/// [`QueryProfile::drop`].
#[derive(Debug, Default, Clone)]
struct CapturedWorkEvent {
    /// Event target (`bifrost_oracle::oracle::profile`).
    target: String,
    /// Event message (`Oracle query work diagnostics`).
    message: String,
    /// Captured string fields (`trace_id`, `evidence_status`).
    strings: BTreeMap<String, String>,
    /// Captured `u64` work counter fields.
    counts: BTreeMap<String, u64>,
}

/// Field visitor collecting string and `u64` fields from one tracing event.
struct WorkEventVisitor<'a> {
    /// Destination record being populated.
    event: &'a mut CapturedWorkEvent,
}

impl tracing::field::Visit for WorkEventVisitor<'_> {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.event.counts.insert(field.name().to_owned(), value);
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.event.message = value.to_owned();
        } else {
            self.event
                .strings
                .insert(field.name().to_owned(), value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{value:?}");
        let trimmed = formatted.trim_matches('"').to_owned();
        if field.name() == "message" {
            self.event.message = trimmed;
        } else {
            self.event.strings.insert(field.name().to_owned(), trimmed);
        }
    }
}

/// Minimal thread-local [`tracing::Subscriber`] capturing `INFO` work
/// diagnostic events emitted by [`QueryProfile::drop`] without modifying
/// global subscriber state.
struct WorkEventCaptureSubscriber {
    /// Captured events in emission order.
    events: Arc<std::sync::Mutex<Vec<CapturedWorkEvent>>>,
    /// Monotonic span ID generator.
    next_id: std::sync::atomic::AtomicU64,
}

impl WorkEventCaptureSubscriber {
    /// Creates a new capture subscriber and returns its shared event log.
    fn new() -> (Self, Arc<std::sync::Mutex<Vec<CapturedWorkEvent>>>) {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                events: Arc::clone(&events),
                next_id: std::sync::atomic::AtomicU64::new(1),
            },
            events,
        )
    }
}

impl tracing::Subscriber for WorkEventCaptureSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::span::Id::from_u64(id)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut captured = CapturedWorkEvent {
            target: event.metadata().target().to_owned(),
            ..CapturedWorkEvent::default()
        };
        let mut visitor = WorkEventVisitor {
            event: &mut captured,
        };
        event.record(&mut visitor);
        if captured.target == "bifrost_oracle::oracle::profile"
            && (captured.message == "Oracle query work diagnostics"
                || captured.message == "Oracle query region depot diagnostics")
        {
            self.events.lock().expect("events lock").push(captured);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// When a remote worker lacks work-diagnostic capture (either as a missing
/// child stage or as an uncaptured partition on a distributed stage),
/// [`QueryProfile`] emits `evidence_status = "partial"` instead of
/// `"complete"`. When no worker reports work counters or no root was
/// folded, [`QueryProfile`] emits `evidence_status = "unavailable"` without
/// zero-initialized numeric totals.
///
/// # Panics
///
/// Panics if `evidence_status` is misclassified as `"complete"` or if
/// unavailable emissions include zero-initialized counter fields.
/// Builds a traced work-diagnostics [`QueryProfile`], optionally folds `plan`,
/// asserts `expected_status`, and drops the profile to emit its record.
///
/// # Panics
///
/// Panics if work diagnostics are absent or `evidence_status()` differs from
/// `expected_status`.
fn fold_and_drop_traced_profile(
    trace_id: &str,
    plan: Option<&dyn ExecutionPlan>,
    expected_status: super::WorkEvidenceStatus,
) {
    let mut profile = QueryProfile::with_options(true, true);
    profile
        .work_diagnostics
        .as_deref_mut()
        .expect("work diagnostics allocated")
        .trace_id = Some(trace_id.to_owned());
    if let Some(plan) = plan {
        profile.fold_root(plan);
    }
    assert_eq!(
        profile
            .work_diagnostics
            .as_deref()
            .expect("work diagnostics")
            .evidence_status(),
        expected_status
    );
    drop(profile);
}

/// Asserts that `events` contains the two partial and two unavailable
/// work-diagnostic records expected by
/// [`work_diagnostics_emits_partial_and_unavailable_when_remote_workers_lack_capture`].
///
/// # Panics
///
/// Panics if any event field or counter count differs.
fn assert_partial_and_unavailable_work_events(events: &[CapturedWorkEvent]) {
    assert_eq!(
        events.len(),
        4,
        "expected 4 work-diagnostic events: {events:?}"
    );
    for (idx, trace_id, tiles, spans) in [
        (0, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 4, 1),
        (1, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", 3, 0),
    ] {
        assert_eq!(
            events[idx].strings.get("trace_id").map(String::as_str),
            Some(trace_id)
        );
        assert_eq!(
            events[idx]
                .strings
                .get("evidence_status")
                .map(String::as_str),
            Some("partial")
        );
        assert_eq!(
            events[idx]
                .counts
                .get(super::PREPARED_TILES_CONSUMED_METRIC),
            Some(&tiles)
        );
        assert_eq!(
            events[idx].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
            Some(&spans)
        );
    }
    for (idx, expected_trace) in [
        (2, "cccccccccccccccccccccccccccccccc"),
        (3, "dddddddddddddddddddddddddddddddd"),
    ] {
        assert_eq!(
            events[idx].strings.get("trace_id").map(String::as_str),
            Some(expected_trace)
        );
        assert_eq!(
            events[idx]
                .strings
                .get("evidence_status")
                .map(String::as_str),
            Some("unavailable")
        );
        assert!(
            events[idx].counts.is_empty(),
            "unavailable work-diagnostic emission must omit zero-initialized counters: {:?}",
            events[idx]
        );
    }
}

#[test]
fn work_diagnostics_emits_partial_and_unavailable_when_remote_workers_lack_capture() {
    let (subscriber, captured) = WorkEventCaptureSubscriber::new();
    tracing::subscriber::with_default(subscriber, || {
        // 1. Partial across child stages: worker A captured, worker B lacked capture.
        let captured_stage: Arc<dyn ExecutionPlan> = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 4,
                generic_spans: 1,
                ..SyntheticWorkCounts::default()
            },
            Vec::new(),
        );
        let uncaptured_stage: Arc<dyn ExecutionPlan> =
            SyntheticWorkPlan::without_work_metrics(Vec::new());
        let partial_root = SyntheticWorkPlan::new(
            SyntheticWorkCounts::default(),
            vec![captured_stage, uncaptured_stage],
        );
        fold_and_drop_traced_profile(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            Some(partial_root.as_ref()),
            super::WorkEvidenceStatus::Partial,
        );

        // 2. Partial across partitions within one distributed operator:
        //    partition 0 captured, partition 1 lacked capture.
        let mixed_partition_root =
            SyntheticWorkPlan::with_mixed_worker_partitions(SyntheticWorkCounts {
                prepared_tiles: 3,
                generic_spans: 0,
                ..SyntheticWorkCounts::default()
            });
        fold_and_drop_traced_profile(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            Some(mixed_partition_root.as_ref()),
            super::WorkEvidenceStatus::Partial,
        );

        // 3. Unavailable: no worker had capture enabled.
        let no_capture_root = SyntheticWorkPlan::without_work_metrics(Vec::new());
        fold_and_drop_traced_profile(
            "cccccccccccccccccccccccccccccccc",
            Some(no_capture_root.as_ref()),
            super::WorkEvidenceStatus::Unavailable,
        );

        // 4. Unavailable: profile dropped without folding any executed root.
        fold_and_drop_traced_profile(
            "dddddddddddddddddddddddddddddddd",
            None,
            super::WorkEvidenceStatus::Unavailable,
        );
    });

    let events = captured.lock().expect("events lock");
    assert_partial_and_unavailable_work_events(&events);
}

/// Two traced [`QueryProfile`] instances with distinct `trace_id`s and
/// distinct known work counts settled in reversed order emit distinct
/// `INFO "Oracle query work diagnostics"` events carrying exact
/// `trace_id`, `evidence_status = "complete"`, and per-execution totals.
///
/// # Panics
///
/// Panics if either emission loses its `trace_id`, misattributes work
/// counts, or omits `evidence_status = "complete"`.
#[test]
fn work_diagnostics_emits_distinct_trace_ids_out_of_order_on_drop() {
    let (subscriber, captured) = WorkEventCaptureSubscriber::new();
    tracing::subscriber::with_default(subscriber, || {
        let plan_run_0 = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 2,
                generic_spans: 1,
                code_domain_rows: 110,
                ..SyntheticWorkCounts::default()
            },
            Vec::new(),
        );
        let plan_run_1 = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 7,
                generic_spans: 0,
                code_domain_rows: 420,
                ..SyntheticWorkCounts::default()
            },
            Vec::new(),
        );

        let mut profile_0 = QueryProfile::with_options(true, true);
        profile_0
            .work_diagnostics
            .as_deref_mut()
            .expect("work diagnostics")
            .trace_id = Some("00000000000000000000000000000001".to_owned());
        profile_0.fold_root(plan_run_0.as_ref());

        let mut profile_1 = QueryProfile::with_options(true, true);
        profile_1
            .work_diagnostics
            .as_deref_mut()
            .expect("work diagnostics")
            .trace_id = Some("00000000000000000000000000000002".to_owned());
        profile_1.fold_root(plan_run_1.as_ref());

        // Settle in REVERSED order: run 1 settles before run 0.
        drop(profile_1);
        drop(profile_0);
    });

    let events = captured.lock().expect("events lock");
    assert_eq!(events.len(), 2, "expected 2 settled events: {events:?}");

    // First emitted event is run 1.
    assert_eq!(
        events[0].strings.get("trace_id").map(String::as_str),
        Some("00000000000000000000000000000002")
    );
    assert_eq!(
        events[0].strings.get("evidence_status").map(String::as_str),
        Some("complete")
    );
    assert_eq!(
        events[0].counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
        Some(&7)
    );
    assert_eq!(
        events[0].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
        Some(&0)
    );
    assert_eq!(
        events[0].counts.get(super::CODE_DOMAIN_ROWS_METRIC),
        Some(&420)
    );

    // Second emitted event is run 0.
    assert_eq!(
        events[1].strings.get("trace_id").map(String::as_str),
        Some("00000000000000000000000000000001")
    );
    assert_eq!(
        events[1].strings.get("evidence_status").map(String::as_str),
        Some("complete")
    );
    assert_eq!(
        events[1].counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
        Some(&2)
    );
    assert_eq!(
        events[1].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
        Some(&1)
    );
    assert_eq!(
        events[1].counts.get(super::CODE_DOMAIN_ROWS_METRIC),
        Some(&110)
    );
}

/// Disabled [`QueryProfile`] ignores all substrate counter and per-stage
/// nanosecond recording calls, leaving [`QueryProfile::substrate_snapshot`]
/// at all zeros.
#[test]
fn disabled_profile_ignores_substrate_and_stage_recordings() {
    let profile = QueryProfile::with_enabled(false);
    profile.record_scan_built(3);
    profile.record_file_opened(5);
    profile.record_segments_scanned(11);
    profile.record_bytes_read(4096);
    profile.record_hashes_computed(128);
    profile.record_dict_slice_materialized(7);
    profile.record_stage_ns(super::SubstrateStage::ScanSchedule, 100);
    profile.record_stage_ns(super::SubstrateStage::Decode, 200);
    profile.record_stage_ns(super::SubstrateStage::Ingest, 300);
    profile.record_stage_ns(super::SubstrateStage::Merge, 400);

    assert_eq!(
        profile.substrate_snapshot(),
        super::SubstrateDiagnosticsSnapshot::default(),
        "disabled profile must remain zeroed after all substrate recordings"
    );
}

/// Enabled [`QueryProfile`] accumulates direct substrate/stage recordings
/// and folded operator metrics without double-counting, emits them in
/// `ProfileFamily::ORACLE_QUERY` (`events()` and `DEBUG`-off counters),
/// and includes them in `INFO "Oracle query work diagnostics"` records.
///
/// # Panics
///
/// Panics if any substrate counter or stage nanosecond total is missing or
/// double-counted across snapshot, profile events, metrics, or work logs.
/// Asserts that `profile.events()` contains all expected substrate counts and
/// stage timings under `Oracle.*` with no duplicate operator-prefixed keys.
///
/// # Panics
///
/// Panics if any substrate/stage event is missing, mismatched, or duplicated.
fn assert_substrate_profile_events(profile: &QueryProfile) {
    let events = profile.events();
    for (key, expected) in [
        ("Oracle.scans_built", ProfileValue::Count(3)),
        ("Oracle.files_opened", ProfileValue::Count(4)),
        ("Oracle.segments_scanned", ProfileValue::Count(16)),
        ("Oracle.bytes_read", ProfileValue::Count(3072)),
        ("Oracle.hashes_computed", ProfileValue::Count(512)),
        ("Oracle.dict_slices_materialized", ProfileValue::Count(9)),
        ("Oracle.scan_schedule_ns", ProfileValue::Nanoseconds(100)),
        ("Oracle.decode_ns", ProfileValue::Nanoseconds(1000)),
        ("Oracle.ingest_ns", ProfileValue::Nanoseconds(300)),
        ("Oracle.merge_ns", ProfileValue::Nanoseconds(400)),
    ] {
        assert_eq!(events.get(key), Some(&expected), "mismatch for {key}");
    }
    assert!(
        !events.contains_key("SyntheticWorkPlan.scans_built"),
        "substrate metrics must be folded under Oracle.* without duplicate operator keys: {events:?}"
    );
    assert!(
        !events.contains_key("SyntheticWorkPlan.decode_ns"),
        "stage metrics must be folded under Oracle.* without duplicate operator keys: {events:?}"
    );
}

/// Asserts that the emitted `metrics` counters and structured work-diagnostic
/// event contain every expected substrate, stage, and RSS field.
///
/// # Panics
///
/// Panics if any emitted metric counter or structured event field mismatches.
fn assert_emitted_substrate_metrics_and_work_event(
    emitted: &std::collections::BTreeMap<String, u64>,
    work_events: &[CapturedWorkEvent],
) {
    for (metric, expected) in [
        ("Oracle.scans_built", 3),
        ("Oracle.files_opened", 4),
        ("Oracle.segments_scanned", 16),
        ("Oracle.bytes_read", 3072),
        ("Oracle.hashes_computed", 512),
        ("Oracle.dict_slices_materialized", 9),
    ] {
        let key = format!("oracle_query_profile_count_total[event={metric}]");
        assert_eq!(
            emitted.get(&key).copied(),
            Some(expected),
            "missing or wrong emitted substrate counter {key}: {emitted:?}"
        );
    }
    for (metric, expected) in [
        ("Oracle.scan_schedule_ns", 100),
        ("Oracle.decode_ns", 1000),
        ("Oracle.ingest_ns", 300),
        ("Oracle.merge_ns", 400),
    ] {
        let key = format!("oracle_query_profile_nanoseconds_total[event={metric}]");
        assert_eq!(
            emitted.get(&key).copied(),
            Some(expected),
            "missing or wrong emitted stage timing {key}: {emitted:?}"
        );
    }
    assert_eq!(work_events.len(), 1);
    let ev = &work_events[0];
    assert_eq!(
        ev.strings.get("evidence_status").map(String::as_str),
        Some("complete")
    );
    for (metric, expected) in [
        (super::SCANS_BUILT_METRIC, 3),
        (super::FILES_OPENED_METRIC, 4),
        (super::SEGMENTS_SCANNED_METRIC, 16),
        (super::BYTES_READ_METRIC, 3072),
        (super::HASHES_COMPUTED_METRIC, 512),
        (super::DICT_SLICES_MATERIALIZED_METRIC, 9),
        (super::SCAN_SCHEDULE_NS_METRIC, 100),
        (super::DECODE_NS_METRIC, 1000),
        (super::INGEST_NS_METRIC, 300),
        (super::MERGE_NS_METRIC, 400),
    ] {
        assert_eq!(
            ev.counts.get(metric),
            Some(&expected),
            "mismatch for {metric}"
        );
    }
    assert!(
        ev.counts
            .get(super::CURRENT_RSS_BYTES_METRIC)
            .is_some_and(|&v| v > 0),
        "work diagnostics must emit positive current_rss_bytes: {:?}",
        ev.counts
    );
    assert!(
        ev.counts
            .get(super::PEAK_RSS_BYTES_METRIC)
            .is_some_and(|&v| v >= ev.counts[super::CURRENT_RSS_BYTES_METRIC]),
        "work diagnostics must emit peak_rss_bytes >= current_rss_bytes: {:?}",
        ev.counts
    );
}

#[test]
fn enabled_profile_records_folds_and_emits_substrate_and_stage_metrics() {
    use datafusion::physical_plan::metrics::MetricBuilder;

    let plan = SyntheticWorkPlan::new(
        SyntheticWorkCounts {
            prepared_tiles: 4,
            generic_spans: 1,
            ..SyntheticWorkCounts::default()
        },
        Vec::new(),
    );
    MetricBuilder::new(&plan.metrics)
        .counter(super::SCANS_BUILT_METRIC, 0)
        .add(2);
    MetricBuilder::new(&plan.metrics)
        .counter(super::BYTES_READ_METRIC, 0)
        .add(1024);
    MetricBuilder::new(&plan.metrics)
        .subset_time(super::DECODE_NS_METRIC, 0)
        .add_duration(std::time::Duration::from_nanos(250));

    let (recorder, counts) = RecordingMetrics::new();
    let (subscriber, captured) = WorkEventCaptureSubscriber::new();
    metrics::with_local_recorder(&recorder, || {
        tracing::subscriber::with_default(subscriber, || {
            let mut profile = QueryProfile::with_options(true, true);
            profile
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics")
                .trace_id = Some("1234567890abcdef1234567890abcdef".to_owned());

            profile.record_scan_built(1);
            profile.record_file_opened(4);
            profile.record_segments_scanned(16);
            profile.record_bytes_read(2048);
            profile.record_hashes_computed(512);
            profile.record_dict_slice_materialized(9);
            profile.record_stage_ns(super::SubstrateStage::ScanSchedule, 100);
            profile.record_stage_ns(super::SubstrateStage::Decode, 750);
            profile.record_stage_ns(super::SubstrateStage::Ingest, 300);
            profile.record_stage_ns(super::SubstrateStage::Merge, 400);

            profile.fold_root(plan.as_ref());
            assert_eq!(
                profile.substrate_snapshot(),
                super::SubstrateDiagnosticsSnapshot {
                    scans_built: 3,
                    files_opened: 4,
                    segments_scanned: 16,
                    bytes_read: 3072,
                    hashes_computed: 512,
                    dict_slices_materialized: 9,
                    scan_schedule_ns: 100,
                    decode_ns: 1000,
                    ingest_ns: 300,
                    merge_ns: 400,
                }
            );
            assert_substrate_profile_events(&profile);
            drop(profile);
        });
    });

    let emitted = counts.lock().expect("counts lock");
    let work_events = captured.lock().expect("events lock");
    assert_emitted_substrate_metrics_and_work_event(&emitted, &work_events);
}

/// Emits one sequential wave and one multi-threaded reverse-drop wave of
/// settled work-diagnostic profiles under `dispatch`.
fn emit_settled_profile_waves(dispatch: &tracing::Dispatch, expected_traces: &[(String, u64)]) {
    tracing::dispatcher::with_default(dispatch, || {
        for (idx, (canonical, tiles)) in expected_traces.iter().take(60).enumerate() {
            let raw_trace = if idx % 3 == 0 {
                format!("  {}  ", canonical.to_ascii_uppercase())
            } else {
                canonical.clone()
            };
            let profile = QueryProfile::with_options_and_trace(true, true, Some(&raw_trace), None);
            let plan = SyntheticWorkPlan::new(
                SyntheticWorkCounts {
                    prepared_tiles: usize::try_from(*tiles).unwrap_or(usize::MAX),
                    ..SyntheticWorkCounts::default()
                },
                Vec::new(),
            );
            profile.record_scan_built(1);
            profile.fold_root(plan.as_ref());
            drop(profile);
        }

        let remaining = &expected_traces[60..];
        std::thread::scope(|scope| {
            for chunk in remaining.chunks(18) {
                let dispatch = dispatch.clone();
                scope.spawn(move || {
                    tracing::dispatcher::with_default(&dispatch, || {
                        let mut held = Vec::with_capacity(chunk.len());
                        for (canonical, tiles) in chunk {
                            let profile = QueryProfile::with_options_and_trace(
                                true,
                                true,
                                Some(canonical),
                                None,
                            );
                            let plan = SyntheticWorkPlan::new(
                                SyntheticWorkCounts {
                                    prepared_tiles: usize::try_from(*tiles).unwrap_or(usize::MAX),
                                    ..SyntheticWorkCounts::default()
                                },
                                Vec::new(),
                            );
                            profile.record_scan_built(1);
                            profile.fold_root(plan.as_ref());
                            held.push(profile);
                        }
                        while let Some(profile) = held.pop() {
                            drop(profile);
                        }
                    });
                });
            }
        });
    });
}

/// Verifies that 129 rapid sequential and concurrent settled
/// [`QueryProfile`] records (43 queries x 3 repetitions, including
/// out-of-order settlement and uppercase/whitespace trace IDs) all emit
/// exact normalized `trace_id`s with zero dropped or unmatched records and
/// monotonic portable `current_rss_bytes`/`peak_rss_bytes`.
///
/// # Panics
///
/// Panics if any settled profile is dropped, emits a wrong or unnormalized
/// `trace_id`, mismatches its per-query counters, or reports invalid RSS
/// metrics.
#[test]
fn work_diagnostics_matches_all_settled_query_records() {
    use std::collections::HashMap;

    let (subscriber, captured) = WorkEventCaptureSubscriber::new();
    let total_records: usize = 43 * 3;
    let expected_traces: Vec<(String, u64)> = (0..total_records)
        .map(|idx| (format!("{:032x}", idx + 1), (idx as u64) + 1))
        .collect();

    let dispatch = tracing::Dispatch::new(subscriber);
    emit_settled_profile_waves(&dispatch, &expected_traces);

    let events = captured.lock().expect("events lock");
    assert_eq!(
        events.len(),
        total_records,
        "every settled QueryProfile must emit exactly one diagnostic record"
    );

    let mut observed_by_trace: HashMap<String, &CapturedWorkEvent> =
        HashMap::with_capacity(events.len());
    for ev in events.iter() {
        let trace_id = ev
            .strings
            .get("trace_id")
            .expect("trace_id field present")
            .clone();
        assert!(
            observed_by_trace.insert(trace_id.clone(), ev).is_none(),
            "duplicate settled record for trace_id {trace_id}"
        );
        let current_rss = ev
            .counts
            .get(super::CURRENT_RSS_BYTES_METRIC)
            .copied()
            .expect("current_rss_bytes present");
        let peak_rss = ev
            .counts
            .get(super::PEAK_RSS_BYTES_METRIC)
            .copied()
            .expect("peak_rss_bytes present");
        assert!(current_rss > 0, "current_rss_bytes must be positive");
        assert!(
            peak_rss >= current_rss,
            "peak_rss_bytes ({peak_rss}) must be >= current_rss_bytes ({current_rss})"
        );
    }

    let mut unmatched = 0_usize;
    for (canonical, expected_tiles) in &expected_traces {
        let Some(ev) = observed_by_trace.remove(canonical) else {
            panic!("missing settled QueryProfile record for trace_id {canonical}");
        };
        assert_eq!(
            ev.strings.get("evidence_status").map(String::as_str),
            Some("complete")
        );
        assert_eq!(
            ev.counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
            Some(expected_tiles)
        );
        assert_eq!(ev.counts.get(super::SCANS_BUILT_METRIC), Some(&1));
    }
    unmatched += observed_by_trace.len();
    assert_eq!(unmatched, 0, "expected 0 unmatched settled profile records");
}

/// An explicitly settled profile emits its work-diagnostics record once, even
/// while another owner still holds it, and its drop emits nothing more; a
/// profile dropped without settlement still emits exactly once from `Drop`.
///
/// # Panics
///
/// Panics if settlement waits for the last owner, a record is duplicated,
/// or an unsettled profile's drop emits nothing.
#[test]
fn settled_profile_emits_once_and_drop_falls_back_when_unsettled() {
    let (subscriber, captured) = WorkEventCaptureSubscriber::new();
    let count = || captured.lock().map_or(0, |events| events.len());
    tracing::subscriber::with_default(subscriber, || {
        let settled = Arc::new(QueryProfile::with_options(true, true));
        let lingering = Arc::clone(&settled);
        settled.settle();
        assert_eq!(count(), 1, "settlement emits without waiting for owners");
        settled.settle();
        drop(settled);
        drop(lingering);
        assert_eq!(count(), 1, "neither a second settle nor drop re-emits");

        drop(QueryProfile::with_options(true, true));
        assert_eq!(count(), 2, "an unsettled profile emits on drop");
    });
}

/// A work counter registered globally covers every partition an operator
/// executed, so the fold reads it as complete; a counter scoped to one of
/// several executed partitions still leaves the others missing.
///
/// # Panics
///
/// Panics if a global work counter folds as partial or a partition-scoped
/// gap folds as complete.
#[test]
fn global_work_metrics_cover_every_partition_while_partition_gaps_stay_partial() {
    use datafusion::physical_plan::metrics::MetricBuilder;

    for (global, expected) in [
        (true, super::WorkEvidenceStatus::Complete),
        (false, super::WorkEvidenceStatus::Partial),
    ] {
        let plan = SyntheticWorkPlan::without_work_metrics(Vec::new());
        for partition in 1..4 {
            MetricBuilder::new(&plan.metrics)
                .output_rows(partition)
                .add(1);
        }
        let spans = MetricBuilder::new(&plan.metrics);
        let spans = if global {
            spans.global_counter(super::GENERIC_DECODE_SPANS_METRIC)
        } else {
            spans.counter(super::GENERIC_DECODE_SPANS_METRIC, 0)
        };
        spans.add(2);

        let profile = QueryProfile::with_options(true, true);
        profile.fold_root(plan.as_ref());
        let status = profile
            .work_diagnostics
            .as_deref()
            .map(super::WorkDiagnostics::evidence_status);
        assert_eq!(status, Some(expected), "global work metric: {global}");
    }
}

/// Verifies `QueryProfile` v2 folding covers additive and maximum physical
/// counters, rejects double folding and overflow, preserves unsuccessful
/// terminal outcomes distinctly, and stays completely unallocated when
/// disabled.
///
/// # Panics
///
/// Panics if any v2 counter, error rejection, terminal outcome, or
/// disabled-path invariant fails.
#[test]
fn profile_v2_folds_metrics_rejects_defects_and_skips_when_disabled() {
    use bifrost_storage::profile_v2::{
        EvidenceCompleteness, ProfileFoldError, QUERY_PROFILE_SCHEMA_VERSION, TerminalOutcome,
        WorkContribution, v2_metrics,
    };
    use datafusion::physical_plan::metrics::MetricBuilder;

    let disabled = QueryProfile::with_options(false, false);
    assert!(
        disabled
            .profile_v2_snapshot(TerminalOutcome::Succeeded)
            .is_none()
    );
    assert!(disabled.work_diagnostics.is_none());

    let plan = SyntheticWorkPlan::without_work_metrics(Vec::new());
    MetricBuilder::new(&plan.metrics)
        .counter(v2_metrics::PAYLOAD_GATHERED_ROWS, 0)
        .add(42);
    MetricBuilder::new(&plan.metrics)
        .counter(v2_metrics::HASH_MAX_CHAIN, 0)
        .add(5);
    MetricBuilder::new(&plan.metrics)
        .counter(v2_metrics::HASH_MAX_CHAIN, 1)
        .add(9);
    MetricBuilder::new(&plan.metrics)
        .counter(v2_metrics::EXEC_ACTIVE_WORKERS, 0)
        .add(4);
    MetricBuilder::new(&plan.metrics)
        .counter(v2_metrics::EXEC_ACTIVE_WORKERS, 1)
        .add(8);

    let profile = QueryProfile::with_options_and_trace(true, true, Some("TRACE-V2"), None);
    profile.fold_root(plan.as_ref());

    let mut contrib = WorkContribution {
        evidence_status: EvidenceCompleteness::Complete,
        terminal_outcome: TerminalOutcome::Failed,
        ..Default::default()
    };
    contrib.decode.decoded_values = Some(128);
    profile
        .fold_remote_contribution("remote-0", &contrib)
        .expect("remote fold succeeds");
    assert!(matches!(
        profile.fold_remote_contribution("remote-0", &contrib),
        Err(ProfileFoldError::DoubleFold { .. })
    ));

    let v2 = profile
        .profile_v2_snapshot(TerminalOutcome::Cancelled)
        .expect("v2 snapshot present");
    assert_eq!(v2.schema_version, QUERY_PROFILE_SCHEMA_VERSION);
    assert_eq!(v2.trace_id.as_deref(), Some("trace-v2"));
    assert_eq!(v2.payload.gathered_rows, Some(42));
    assert_eq!(v2.decode.decoded_values, Some(128));
    assert_eq!(v2.hashing.max_chain, Some(9));
    assert_eq!(v2.execution.active_workers, Some(8));
    assert_eq!(v2.terminal_outcome, TerminalOutcome::Cancelled);
    assert_eq!(v2.evidence_status, EvidenceCompleteness::Partial);
    assert!(v2.sources.rebinds.is_none());
}

/// Verifies `RangeCache` owner counters record hits, misses, admissions, and
/// peak retained bytes only when work diagnostics are enabled.
#[test]
fn range_cache_profile_counters_track_enabled_only() {
    use bifrost_storage::resources::OracleMetadataResources;
    use bifrost_storage::storage::RangeCache;
    use bytes::Bytes;
    use object_store::path::Path;

    let off_guard = super::lock_work_diagnostics_off_for_test();
    let resources = OracleMetadataResources::for_test(2 * 1024 * 1024 * 1024);
    let cache = RangeCache::new(64 * 1024, resources);
    let path = Path::from("file.vortex");
    let _ = cache.get(&path, &(0..16));
    let _ = cache.put(&path, 0..16, Bytes::from_static(b"0123456789abcdef"));
    let _ = cache.get(&path, &(0..16));
    let off_snap = cache.profile_snapshot();
    assert_eq!(off_snap.lookups, 0);
    assert_eq!(off_snap.admissions, 0);
    drop(off_guard);

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let _on = super::enable_work_diagnostics_for_test().await;
        let path2 = Path::from("file2.vortex");
        let _ = cache.get(&path2, &(0..8));
        let _ = cache.put(&path2, 0..8, Bytes::from_static(b"abcdefgh"));
        let _ = cache.get(&path2, &(0..8));
        let on_snap = cache.profile_snapshot();
        assert_eq!(on_snap.lookups, 2);
        assert_eq!(on_snap.misses, 1);
        assert_eq!(on_snap.hits, 1);
        assert_eq!(on_snap.admissions, 1);
        assert!(on_snap.peak_retained_bytes >= 8);
    });
}

/// Verifies unobserved legacy and substrate counters stay `None` (never
/// fabricated as `Some(0)`), while an explicitly emitted `0` stays `Some(0)`.
#[test]
fn profile_v2_preserves_none_for_unobserved_counters_and_some_zero_when_observed() {
    use bifrost_storage::profile_v2::TerminalOutcome;
    use datafusion::physical_plan::metrics::MetricBuilder;

    let plan = SyntheticWorkPlan::without_work_metrics(Vec::new());
    MetricBuilder::new(&plan.metrics)
        .counter(super::PREPARED_TILES_CONSUMED_METRIC, 0)
        .add(0);
    MetricBuilder::new(&plan.metrics)
        .counter(super::SCANS_BUILT_METRIC, 0)
        .add(0);

    let profile = QueryProfile::with_options(true, true);
    profile.fold_root(plan.as_ref());
    let v2 = profile
        .profile_v2_snapshot(TerminalOutcome::Succeeded)
        .expect("v2 snapshot present");

    assert_eq!(v2.legacy_work.prepared_tiles_consumed, Some(0));
    assert!(v2.legacy_work.generic_decode_spans.is_none());
    assert!(v2.legacy_work.code_domain_rows.is_none());
    assert_eq!(v2.substrate.scans_built, Some(0));
    assert!(v2.substrate.files_opened.is_none());
    assert!(v2.substrate.bytes_read.is_none());
}

/// Verifies an operator partition emitting only a subset of its expected
/// counters is never credited as `Complete` (stays `Unavailable` when zero
/// partitions are complete and `Partial` when another partition is complete).
#[test]
fn partial_operator_metrics_are_not_credited_as_complete() {
    use bifrost_storage::profile_v2::{EvidenceCompleteness, TerminalOutcome, v2_metrics};
    use datafusion::physical_plan::metrics::MetricBuilder;

    let plan_none_complete =
        SyntheticWorkPlan::named_without_work_metrics("FusedScalarAggregateExec");
    MetricBuilder::new(&plan_none_complete.metrics)
        .counter(v2_metrics::EXEC_PHYSICAL_INPUT_ROWS, 0)
        .add(100);
    let profile_none = QueryProfile::with_options(true, true);
    profile_none.fold_root(plan_none_complete.as_ref());
    let v2_none = profile_none
        .profile_v2_snapshot(TerminalOutcome::Succeeded)
        .expect("v2 snapshot present");
    assert_eq!(v2_none.evidence_status, EvidenceCompleteness::Unavailable);

    let plan_mixed = SyntheticWorkPlan::named_without_work_metrics("FusedScalarAggregateExec");
    MetricBuilder::new(&plan_mixed.metrics)
        .counter(super::PREPARED_TILES_CONSUMED_METRIC, 0)
        .add(2);
    MetricBuilder::new(&plan_mixed.metrics)
        .counter(super::GENERIC_DECODE_SPANS_METRIC, 0)
        .add(0);
    MetricBuilder::new(&plan_mixed.metrics)
        .counter(v2_metrics::EXEC_PHYSICAL_INPUT_ROWS, 0)
        .add(50);
    MetricBuilder::new(&plan_mixed.metrics)
        .counter(v2_metrics::EXEC_PHYSICAL_INPUT_ROWS, 1)
        .add(50);
    let profile_mixed = QueryProfile::with_options(true, true);
    profile_mixed.fold_root(plan_mixed.as_ref());
    let v2_mixed = profile_mixed
        .profile_v2_snapshot(TerminalOutcome::Succeeded)
        .expect("v2 snapshot present");
    assert_eq!(v2_mixed.evidence_status, EvidenceCompleteness::Partial);
}

/// Builds a local [`BifrostStorage`] wired to `oracle`'s caches and metadata
/// resources for profile diagnostics tests.
fn oracle_storage_for_test(
    oracle: &bifrost_storage::resources::OracleResources,
    root: &std::path::Path,
) -> Arc<bifrost_storage::storage::BifrostStorage> {
    use bifrost_storage::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};

    let managed_bytes = oracle
        .snapshot()
        .expect("oracle resource snapshot")
        .plan
        .managed_memory_bytes as u64;
    let policy =
        BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
            .expect("resolve storage policy");
    Arc::new(
        BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: root.to_path_buf(),
            },
            policy,
        )
        .expect("create BifrostStorage")
        .with_oracle_caches(&oracle.metadata())
        .expect("wire oracle caches"),
    )
}

/// Verifies `new_if_enabled_with_trace_and_storage` captures real
/// `BifrostStorage::cache_profile_snapshots()` deltas into `QueryProfileV2`
/// when work diagnostics are enabled and does not retain storage when disabled.
#[test]
fn query_profile_captures_storage_cache_deltas_when_enabled() {
    use bifrost_storage::profile_v2::{CacheOwner, TerminalOutcome};
    use bifrost_storage::resources::OracleResources;
    use bytes::Bytes;
    use object_store::path::Path;

    let tmp = tempfile::tempdir().expect("tempdir");
    let oracle = OracleResources::for_test();
    let storage = oracle_storage_for_test(&oracle, tmp.path());

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let _on = super::enable_work_diagnostics_for_test().await;
        let profile =
            QueryProfile::new_if_enabled_with_trace_and_storage(Some("cache-trace"), &storage)
                .expect("profile enabled");
        let range = storage.data_cache().expect("range cache present");
        let path = Path::from("delta.vortex");
        let _ = range.get(&path, &(0..8));
        let _ = range.put(&path, 0..8, Bytes::from_static(b"abcdefgh"));
        let _ = range.get(&path, &(0..8));

        let v2 = profile
            .profile_v2_snapshot(TerminalOutcome::Succeeded)
            .expect("v2 snapshot present");
        let range_profile = v2
            .caches
            .get(&CacheOwner::Range)
            .expect("range cache profile present");
        assert_eq!(range_profile.lookups, Some(2));
        assert_eq!(range_profile.misses, Some(1));
        assert_eq!(range_profile.hits, Some(1));
        assert_eq!(range_profile.admissions, Some(1));
    });
}

/// Verifies settled profiles emit one region-depot diagnostic event carrying
/// exact canonical values (with reverse-order attribution and no duplicate on
/// drop) while unsettled `Drop` emits zero depot events and preserves fallback
/// work diagnostics.
///
/// # Panics
///
/// Panics if temporary storage, resource composition, reservation, or event
/// capture fails.
#[test]
fn query_profile_emits_depot_diagnostics_only_when_settled() {
    use bifrost_storage::profile_v2::TerminalOutcome;
    use bifrost_storage::resources::memory::RegionDepot;
    use bifrost_storage::resources::{BifrostRole, BifrostRuntimeResources};
    use datafusion::execution::memory_pool::MemoryConsumer;

    const MIB: usize = 1024 * 1024;
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let _on = super::enable_work_diagnostics_for_test().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let roles = BifrostRuntimeResources::composed_for_test(
            64 * MIB,
            1 << 30,
            [BifrostRole::Oracle, BifrostRole::Forge],
        );
        let oracle = roles.oracle().expect("Oracle role");
        let forge = roles.forge().expect("Forge role");
        let storage = oracle_storage_for_test(&oracle, tmp.path());
        let pool = forge.rewrite_memory_pool();
        let active = MemoryConsumer::new("active").register(&pool);
        active.try_grow(8 * MIB).expect("8 MiB active");
        RegionDepot::governing(&pool).put(Vec::<u8>::with_capacity(2 * MIB));

        let expected_cap = oracle.shared_memory_limit() as u64;
        let expected_parked = (2 * MIB) as u64;
        let expected_reserved = oracle.shared_memory_reserved() as u64;
        assert_eq!(expected_reserved, (10 * MIB) as u64);

        let (subscriber, events) = WorkEventCaptureSubscriber::new();
        tracing::subscriber::with_default(subscriber, || {
            let trace_a =
                QueryProfile::new_if_enabled_with_trace_and_storage(Some("depot-a"), &storage)
                    .expect("profile a enabled");
            let trace_b =
                QueryProfile::new_if_enabled_with_trace_and_storage(Some("depot-b"), &storage)
                    .expect("profile b enabled");
            trace_b.settle_with_outcome(TerminalOutcome::Succeeded);
            trace_a.settle_with_outcome(TerminalOutcome::Succeeded);
            drop((trace_a, trace_b));

            let dropped =
                QueryProfile::new_if_enabled_with_trace_and_storage(Some("depot-drop"), &storage)
                    .expect("drop profile enabled");
            drop(dropped);
        });

        let captured = events.lock().expect("events lock");
        let depot_events: Vec<_> = captured
            .iter()
            .filter(|e| e.message == "Oracle query region depot diagnostics")
            .collect();
        let traces: Vec<_> = depot_events
            .iter()
            .map(|e| e.strings.get("trace_id").map(String::as_str))
            .collect();
        assert_eq!(traces, vec![Some("depot-b"), Some("depot-a")]);
        for depot in depot_events {
            assert_eq!(
                depot.counts.get("managed_capacity_bytes"),
                Some(&expected_cap)
            );
            assert_eq!(depot.counts.get("parked_bytes"), Some(&expected_parked));
            assert_eq!(
                depot.counts.get("root_reserved_bytes"),
                Some(&expected_reserved)
            );
            assert_ne!(
                depot.counts.get("root_reserved_bytes"),
                depot.counts.get("parked_bytes")
            );
            for key in ["current_rss_bytes", "peak_rss_bytes"] {
                assert!(depot.counts.contains_key(key), "missing {key}: {depot:?}");
            }
            assert!(
                depot.strings.contains_key("depot_stats"),
                "missing depot_stats: {depot:?}"
            );
        }
        assert!(
            captured.iter().any(|e| {
                e.message == "Oracle query work diagnostics"
                    && e.strings.get("trace_id").map(String::as_str) == Some("depot-drop")
            }),
            "unsettled drop must preserve fallback work diagnostics: {captured:?}"
        );
    });
}

/// Verifies `fold_distributed_root` routes remote follower stage metrics
/// through `fold_remote_contribution`, rejects double folding, and preserves
/// `None` for unobserved counters.
#[test]
fn fold_distributed_root_routes_through_fold_remote_contribution() {
    use bifrost_storage::profile_v2::{
        EvidenceCompleteness, ProfileFoldError, TerminalOutcome, WorkContribution, v2_metrics,
    };
    use datafusion::physical_plan::metrics::MetricBuilder;

    let plan = SyntheticWorkPlan::without_work_metrics(Vec::new());
    MetricBuilder::new(&plan.metrics)
        .counter(super::PREPARED_TILES_CONSUMED_METRIC, 0)
        .add(3);
    MetricBuilder::new(&plan.metrics)
        .counter(v2_metrics::PAYLOAD_GATHERED_ROWS, 0)
        .add(17);

    let profile = QueryProfile::with_options(true, true);
    profile.fold_distributed_root(plan.as_ref());
    let v2 = profile
        .profile_v2_snapshot(TerminalOutcome::Succeeded)
        .expect("v2 snapshot present");
    assert_eq!(v2.evidence_status, EvidenceCompleteness::Complete);
    assert_eq!(v2.legacy_work.prepared_tiles_consumed, Some(3));
    assert!(v2.legacy_work.generic_decode_spans.is_none());
    assert_eq!(v2.payload.gathered_rows, Some(17));
    assert!(v2.decode.decoded_values.is_none());

    assert!(matches!(
        profile.fold_remote_contribution(
            super::DISTRIBUTED_CONTRIBUTION_ID,
            &WorkContribution::default()
        ),
        Err(ProfileFoldError::DoubleFold { .. })
    ));
}
