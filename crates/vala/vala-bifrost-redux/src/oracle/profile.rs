//! Per-query execution profile: the Oracle's analog of `ClickHouse`
//! `ProfileEvents`.
//!
//! One [`QueryProfile`] follows one SQL attempt from its catalog pin to its
//! stream's terminal. The Oracle's own steps are timed into zero-allocation
//! inline atomic accumulators, and the executed physical root's operator
//! metrics are folded in once the query's admission guard releases that root
//! (see [`QueryProfile::fold_root`]). The profile is emitted exactly once,
//! when its last owner drops, as [`ProfileFamily::ORACLE_QUERY`].
//!
//! When neither `DEBUG` tracing nor a global `metrics` recorder is active,
//! [`QueryProfile::new_if_enabled`] returns `None` (with
//! [`QueryProfile::disabled_shared`] supplying a shared no-op instance) so
//! warm query execution pays zero clock reads, zero mutex locks, and zero heap
//! allocations.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use datafusion::physical_plan::ExecutionPlan;

use crate::profile::{ProfileFamily, ProfileValue};

/// Prefix naming the Oracle's own steps among the operator events.
const ORACLE_EVENT: &str = "Oracle";

/// Zero-allocation atomic nanosecond accumulator for one Oracle step.
#[derive(Debug)]
pub(crate) struct StepTime {
    /// Accumulated nanoseconds across all completed timers for this step.
    nanos: AtomicU64,
    /// Whether timing is enabled on the owning [`QueryProfile`].
    enabled: bool,
}

impl StepTime {
    /// Creates a new accumulator gated by `enabled`.
    const fn new(enabled: bool) -> Self {
        Self {
            nanos: AtomicU64::new(0),
            enabled,
        }
    }

    /// Starts a scoped timer for this step; no-op when profiling is disabled.
    #[inline]
    pub(crate) fn timer(&self) -> StepTimer<'_> {
        StepTimer {
            target: self,
            started: self.enabled.then(Instant::now),
        }
    }

    /// Returns the total accumulated nanoseconds.
    #[inline]
    fn value(&self) -> u64 {
        self.nanos.load(Ordering::Relaxed)
    }
}

/// Scoped timer guard that adds elapsed nanoseconds into its [`StepTime`] on
/// [`Self::done`] or [`Drop`].
pub(crate) struct StepTimer<'a> {
    target: &'a StepTime,
    started: Option<Instant>,
}

impl StepTimer<'_> {
    /// Stops the timer and records elapsed nanoseconds.
    #[inline]
    pub(crate) fn done(mut self) {
        self.record();
    }

    /// Records elapsed nanoseconds into the parent [`StepTime`] exactly once.
    ///
    /// Consumes `self.started` via [`Option::take`] so calling [`Self::done`]
    /// followed by [`Drop::drop`] is idempotent and never double-counts.
    /// Saturates at [`u64::MAX`] if elapsed nanoseconds overflow 64 bits.
    /// No-op when profiling was disabled at timer creation (`started` is `None`).
    #[inline]
    fn record(&mut self) {
        if let Some(started) = self.started.take() {
            let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.target.nanos.fetch_add(nanos, Ordering::Relaxed);
        }
    }
}

impl Drop for StepTimer<'_> {
    #[inline]
    fn drop(&mut self) {
        self.record();
    }
}

/// Zero-allocation atomic counter for one Oracle event.
#[derive(Debug)]
pub(crate) struct StepCount {
    count: AtomicU64,
}

impl StepCount {
    /// Creates a zero-initialized counter.
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
        }
    }

    /// Adds `n` to this counter.
    #[inline]
    pub(crate) fn add(&self, n: usize) {
        self.count.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Returns the current count.
    #[inline]
    fn value(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

/// Accumulated time and counts for one query, emitted when the last owner drops.
///
/// Shared by the attempt's planned cut and its returned stream. The stream is
/// the last owner on every successful path, and drops it only after every
/// descendant of the query has settled, so the emitted profile includes every
/// operator's final metrics.
#[derive(Debug)]
pub(crate) struct QueryProfile {
    /// Whether profiling is active for this attempt (gated at construction on
    /// `DEBUG` tracing or an installed `metrics` recorder).
    enabled: bool,
    /// The read-only tenant-scoped statement that returns every pointer.
    pub(crate) cut_read: StepTime,
    /// Reading every acquired table's metadata and manifests.
    pub(crate) cut_materialize: StepTime,
    /// Listing live Scribe streams on the frozen roster.
    pub(crate) scribe_listing: StepTime,
    /// Registering the pinned cut's table providers.
    pub(crate) provider_setup: StepTime,
    /// Planning the one physical root from SQL.
    pub(crate) physical_planning: StepTime,
    /// Estimating the bytes the plan scans and sizing its partitions.
    pub(crate) scan_sizing: StepTime,
    /// Acquiring query admission, queueing included.
    pub(crate) admission: StepTime,
    /// Staging the read decision and binding sources to the retained root.
    pub(crate) audit_bind: StepTime,
    /// Selections discarded because a captured Scribe reported a publication
    /// revision above the cut's, each followed by a fresh pin under the same
    /// profile.
    pub(crate) selection_retries: StepCount,
    /// Operator metrics folded from the executed root when its owner released
    /// it.
    operators: Mutex<BTreeMap<String, ProfileValue>>,
}

/// Returns `true` when a non-noop `metrics` recorder is active on this thread
/// or globally.
///
/// `metrics::with_recorder` falls back to its crate-private
/// `static NOOP_RECORDER: NoopRecorder` (zero-sized static symbol whose
/// address is not `dangling()`). Real stateful recorders (such as Prometheus)
/// have `size_of_val > 0`, and global ZST recorders installed via
/// `set_global_recorder` (`Box::leak`) carry the dangling ZST address.
#[inline]
fn metrics_recorder_installed() -> bool {
    metrics::with_recorder(|recorder| {
        std::mem::size_of_val(recorder) > 0
            || std::ptr::eq(
                std::ptr::from_ref(recorder).cast::<()>(),
                std::ptr::dangling::<()>(),
            )
    })
}

/// Process-wide shared disabled [`QueryProfile`] reused when profiling is
/// inactive so warm queries avoid per-query `Arc<QueryProfile>` heap
/// allocations.
static DISABLED_QUERY_PROFILE: LazyLock<Arc<QueryProfile>> =
    LazyLock::new(|| Arc::new(QueryProfile::with_enabled(false)));

impl QueryProfile {
    /// Creates a fresh profile, gated on whether `DEBUG` tracing or a
    /// global `metrics` recorder is active.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        let enabled = tracing::enabled!(tracing::Level::DEBUG) || metrics_recorder_installed();
        Self::with_enabled(enabled)
    }

    /// Allocates a new [`QueryProfile`] only when profiling is enabled
    /// (`DEBUG` tracing or a non-noop `metrics` recorder); returns `None` when
    /// disabled so warm queries pay zero heap allocation.
    #[must_use]
    pub(crate) fn new_if_enabled() -> Option<Arc<Self>> {
        let enabled = tracing::enabled!(tracing::Level::DEBUG) || metrics_recorder_installed();
        enabled.then(|| Arc::new(Self::with_enabled(true)))
    }

    /// Returns a cheap clone of the process-wide disabled [`QueryProfile`],
    /// avoiding per-query heap allocation on interfaces that require an
    /// `Arc<QueryProfile>`.
    #[must_use]
    pub(crate) fn disabled_shared() -> Arc<Self> {
        Arc::clone(&DISABLED_QUERY_PROFILE)
    }

    /// Returns whether profiling is active on this profile instance.
    #[inline]
    #[must_use]
    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Creates a profile with explicit `enabled` state (used by unit tests
    /// that inspect [`Self::events`] directly).
    const fn with_enabled(enabled: bool) -> Self {
        Self {
            enabled,
            cut_read: StepTime::new(enabled),
            cut_materialize: StepTime::new(enabled),
            scribe_listing: StepTime::new(enabled),
            provider_setup: StepTime::new(enabled),
            physical_planning: StepTime::new(enabled),
            scan_sizing: StepTime::new(enabled),
            admission: StepTime::new(enabled),
            audit_bind: StepTime::new(enabled),
            selection_retries: StepCount::new(),
            operators: Mutex::new(BTreeMap::new()),
        }
    }

    /// Folds the executed root's operator metrics into this profile.
    pub(crate) fn fold_root(&self, root: &dyn ExecutionPlan) {
        if !self.enabled {
            return;
        }
        let mut operators = self
            .operators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::fold_plan(root, &mut operators);
    }

    /// Collects every event: the Oracle's steps, then each operator's metrics.
    fn events(&self) -> BTreeMap<String, ProfileValue> {
        let mut events = BTreeMap::new();
        for (name, val) in [
            ("cut_read", self.cut_read.value()),
            ("cut_materialize", self.cut_materialize.value()),
            ("scribe_listing", self.scribe_listing.value()),
            ("provider_setup", self.provider_setup.value()),
            ("physical_planning", self.physical_planning.value()),
            ("scan_sizing", self.scan_sizing.value()),
            ("admission", self.admission.value()),
            ("audit_bind", self.audit_bind.value()),
        ] {
            events.insert(
                format!("{ORACLE_EVENT}.{name}"),
                ProfileValue::Nanoseconds(val),
            );
        }
        events.insert(
            format!("{ORACLE_EVENT}.selection_retries"),
            ProfileValue::Count(self.selection_retries.value()),
        );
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
            ProfileValue::fold(plan.name(), &metrics, events);
        }
        for child in plan.children() {
            Self::fold_plan(child.as_ref(), events);
        }
    }
}

impl Drop for QueryProfile {
    /// Emits the profile once as [`ProfileFamily::ORACLE_QUERY`] when enabled.
    fn drop(&mut self) {
        if !self.enabled {
            return;
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            ProfileFamily::ORACLE_QUERY.emit(&self.events());
            return;
        }
        // Fast path when DEBUG is off: emit static Oracle step counters without
        // allocating a BTreeMap or formatted Strings for the 9 Oracle steps.
        for (event, val) in [
            ("Oracle.cut_read", self.cut_read.value()),
            ("Oracle.cut_materialize", self.cut_materialize.value()),
            ("Oracle.scribe_listing", self.scribe_listing.value()),
            ("Oracle.provider_setup", self.provider_setup.value()),
            ("Oracle.physical_planning", self.physical_planning.value()),
            ("Oracle.scan_sizing", self.scan_sizing.value()),
            ("Oracle.admission", self.admission.value()),
            ("Oracle.audit_bind", self.audit_bind.value()),
        ] {
            metrics::counter!("oracle_query_profile_nanoseconds_total", "event" => event)
                .increment(val);
        }
        metrics::counter!(
            "oracle_query_profile_count_total",
            "event" => "Oracle.selection_retries"
        )
        .increment(self.selection_retries.value());
        let operators = self
            .operators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (event, value) in operators.iter() {
            match *value {
                ProfileValue::Nanoseconds(amount) => {
                    metrics::counter!(
                        "oracle_query_profile_nanoseconds_total",
                        "event" => event.clone()
                    )
                    .increment(amount);
                }
                ProfileValue::Count(amount) => {
                    metrics::counter!(
                        "oracle_query_profile_count_total",
                        "event" => event.clone()
                    )
                    .increment(amount);
                }
            }
        }
        metrics::counter!("oracle_query_profiles_total").increment(1);
    }
}

#[cfg(test)]
mod tests {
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
        let step = profile.cut_read.timer();
        step.done();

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

        assert!(
            matches!(
                events.get("Oracle.cut_read"),
                Some(ProfileValue::Nanoseconds(_))
            ),
            "Oracle step missing: {events:?}"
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
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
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
        let disabled_a =
            QueryProfile::new_if_enabled().unwrap_or_else(QueryProfile::disabled_shared);
        let disabled_b =
            QueryProfile::new_if_enabled().unwrap_or_else(QueryProfile::disabled_shared);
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
}
