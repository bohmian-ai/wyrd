//! Fleet metric panels over the deployment's Prometheus-compatible backend.
//!
//! Each [`MetricPanel`] names one fixed range query over series Wyrd already
//! emits, written here beside the closed label keys it may return. A request
//! picks up to [`METRICS_MAX_PANELS`] panels, each with an optional replica,
//! over one UTC window and resolution; it never supplies a query, a URL or a
//! label matcher. Each replica value is checked
//! against [`DiagnosticPolicy::bounded_label`] before it is quoted into the
//! fixed selector, so it cannot close the string.
//!
//! The adapter keeps one client built at boot, at most
//! [`METRICS_CONCURRENCY`] backend calls in flight across every request, one
//! [`METRICS_DEADLINE`] per request covering both the wait for a call and the
//! call, and an [`METRICS_CACHE_TTL`] result cache keyed by the normalized safe
//! panel query. A panel that cannot finish by the deadline, or whose backend
//! call fails, answers its own problem; the other panels still answer. Callers authorize before they reach the cache, so a cached answer is
//! never served to a caller whose permission was revoked. Every backend failure
//! becomes one unavailable error without its text or the backend's address.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::sync::Semaphore;
use wyrd_spec::error::WyrdError;
use wyrd_spec::platform_telemetry::{
    DiagnosticPolicy, Freshness, METRICS_DEFAULT_HOURS, METRICS_MAX_DAYS, METRICS_MAX_PANELS,
    METRICS_MAX_POINTS, METRICS_MAX_SERIES, METRICS_STALE_SECONDS, MetricPanel, MetricPoint,
    MetricSeries, MetricUnit, MetricsQueryRequest, MetricsQueryResponse, PanelAnswer, PanelOutcome,
    PanelRead, PanelSeries, RESPONSE_MAX_BYTES,
};

/// Backend calls one server keeps in flight.
pub(crate) const METRICS_CONCURRENCY: usize = 4;
/// Deadline of one metrics request: waiting for backend calls, making them and
/// reading their bodies.
pub(crate) const METRICS_DEADLINE: Duration = Duration::from_secs(5);
/// How long an identical safe query answers from the cache.
pub(crate) const METRICS_CACHE_TTL: Duration = Duration::from_secs(10);
/// Scrape interval the documented deployment setup uses; the smallest step.
pub(crate) const SCRAPE_INTERVAL_SECONDS: u32 = 15;
/// Most cached panel answers; the cache empties when it would grow past this.
const CACHE_ENTRIES: usize = 256;

/// One panel's fixed query, unit and the label keys it may return.
struct PanelQuery {
    /// Unit of every value the query returns.
    unit: MetricUnit,
    /// PromQL with `__M__` for the selector body and `__W__` for the rate
    /// window in seconds.
    promql: &'static str,
    /// Label keys kept from each series besides `replica` and `role`.
    labels: &'static [&'static str],
    /// Whether the panel answers one value over the whole window (a total
    /// or a peak), at its end, rather than a series across it.
    total: bool,
}

/// `histogram_quantile` of `$m` at quantile `$q` per replica.
macro_rules! quantile {
    ($q:literal, $m:literal) => {
        concat!(
            "label_replace(histogram_quantile(",
            $q,
            ", sum by (replica, le) (rate(",
            $m,
            "_bucket{__M__}[__W__s]))), \"quantile\", \"",
            $q,
            "\", \"\", \"\")"
        )
    };
}

/// The quantiles of `$m` a view draws: p95 per replica across the fleet, or
/// p50 and p95 of one selected replica.
macro_rules! quantiles {
    ($scoped:expr, $m:literal) => {
        if $scoped {
            concat!(quantile!("0.5", $m), " or ", quantile!("0.95", $m))
        } else {
            quantile!("0.95", $m)
        }
    };
}

/// Bytes held per pool, summed over the selected replicas.
macro_rules! pools {
    () => {
        "label_replace(sum(bifrost_scribe_active_memtable_bytes{__M__}), \
         \"pool\", \"memtable\", \"\", \"\") or \
         label_replace(sum(bifrost_scribe_immutable_memtable_bytes{__M__}), \
         \"pool\", \"immutable_memtable\", \"\", \"\") or \
         label_replace(sum(bifrost_scribe_staging_live_bytes{__M__}), \
         \"pool\", \"staging\", \"\", \"\") or \
         label_replace(sum(bifrost_resource_current_bytes{resource=\"memory\",__M__}), \
         \"pool\", \"resources\", \"\", \"\")"
    };
}

/// The backend query a panel read is answered from: the panel's own, or a
/// counter family that every rate panel of one request over that counter
/// shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    /// The panel's own registered query.
    Panel(MetricPanel),
    /// Bifrost Gate request rate by replica and operation.
    GateRequests,
    /// Gateway call rate by replica and outcome.
    GatewayRequests,
}

impl PanelQuery {
    /// The fixed query of `source`; `scoped` is whether it reads one
    /// selected replica, which picks the quantiles a duration panel answers.
    ///
    /// Counters are read through `rate`/`increase`, which absorb resets;
    /// histograms aggregate buckets by `le` before the quantile; capacity and
    /// usage are reported per replica so a ratio only ever compares matching
    /// replicas.
    const fn of(source: Source, scoped: bool) -> Self {
        use MetricPanel as P;
        use MetricUnit as U;
        let panel = match source {
            Source::Panel(panel) => panel,
            Source::GateRequests => {
                return Self {
                    unit: U::PerSecond,
                    promql: "sum by (replica, operation) (rate(bifrost_gate_requests_total{__M__}[__W__s]))",
                    labels: &["operation"],
                    total: false,
                };
            }
            Source::GatewayRequests => {
                return Self {
                    unit: U::PerSecond,
                    promql: "sum by (replica, outcome) (rate(wyrd_gateway_requests_total{__M__}[__W__s]))",
                    labels: &["outcome"],
                    total: false,
                };
            }
        };
        let (unit, promql, labels): (_, _, &'static [&'static str]) = match panel {
            P::FleetReplicas => (
                U::Up,
                "max by (replica, role) (up{replica!=\"\",__M__})",
                &[],
            ),
            P::FleetRequests => (
                U::PerSecond,
                "sum by (replica) (rate(wyrd_http_requests_total{__M__}[__W__s]))",
                &[],
            ),
            P::ManagedMemory => (
                U::Bytes,
                "max by (replica) (bifrost_resource_memory_bytes{kind=\"governed_used\",__M__})",
                &[],
            ),
            P::ManagedMemoryCapacity => (
                U::Bytes,
                "max by (replica) (bifrost_resource_memory_bytes{kind=\"managed\",__M__})",
                &[],
            ),
            P::MemoryPressure => (
                U::PerSecond,
                "sum by (result) (rate(bifrost_resource_acquisitions_total{result=\"refused\",__M__}[__W__s]))",
                &["result"],
            ),
            P::MemoryPools => (U::Bytes, pools!(), &["pool"]),
            // Evaluated once over the whole window at the scrape interval, so
            // a spike between display steps is still the peak.
            P::MemoryPoolPeaks => (
                U::Bytes,
                concat!("max_over_time((", pools!(), ")[__W__s:15s])"),
                &["pool"],
            ),
            P::ProcessMemory => (
                U::Bytes,
                "max by (replica) (process_resident_memory_bytes{__M__})",
                &[],
            ),
            P::ProcessCpu => (
                U::Cores,
                "sum by (replica) (rate(process_cpu_seconds_total{__M__}[__W__s]))",
                &[],
            ),
            P::VerificationWork => (
                U::Count,
                "label_replace(sum(max by (queue, status) \
                 (wyrd_verification_queue_depth{status!=\"running\",__M__})), \
                 \"status\", \"queued\", \"\", \"\") or \
                 sum by (replica) (wyrd_verification_active_runs{__M__})",
                &["status"],
            ),
            P::VerificationDuration => (
                U::Seconds,
                quantiles!(scoped, "wyrd_verification_run_duration_seconds"),
                &["quantile"],
            ),
            P::VerificationAttempts => (
                U::PerSecond,
                "sum(rate(wyrd_verification_run_attempts_total{__M__}[__W__s]))",
                &[],
            ),
            P::VerificationFailures => (
                U::Count,
                "sum by (outcome) (increase(wyrd_verification_run_failures_total{__M__}[__W__s]))",
                &["outcome"],
            ),
            P::BifrostRequests => (
                U::PerSecond,
                "sum by (operation) (rate(bifrost_gate_requests_total{__M__}[__W__s]))",
                &["operation"],
            ),
            P::BifrostRequestsByReplica => (
                U::PerSecond,
                "sum by (replica) (rate(bifrost_gate_requests_total{__M__}[__W__s]))",
                &[],
            ),
            P::BifrostDuration => (
                U::Seconds,
                quantiles!(scoped, "bifrost_gate_request_duration_seconds"),
                &["quantile"],
            ),
            P::BifrostPublication => (
                U::Seconds,
                quantiles!(scoped, "bifrost_scribe_persistence_publication_seconds"),
                &["quantile"],
            ),
            P::BifrostMaintenance => (U::Count, "sum(bifrost_forge_active_tasks{__M__})", &[]),
            P::BifrostRefusals => (
                U::Count,
                "sum by (reason) (increase(bifrost_gate_rejections_total{__M__}[__W__s])) or \
                 label_replace(sum(increase(bifrost_forge_task_failures_total{__M__}[__W__s])), \
                 \"reason\", \"maintenance_failure\", \"\", \"\")",
                &["reason"],
            ),
            P::GatewayRequests => (
                U::PerSecond,
                "sum by (outcome) (rate(wyrd_gateway_requests_total{__M__}[__W__s]))",
                &["outcome"],
            ),
            P::GatewayRequestsByReplica => (
                U::PerSecond,
                "sum by (replica) (rate(wyrd_gateway_requests_total{__M__}[__W__s]))",
                &[],
            ),
            P::GatewayDuration => (
                U::Seconds,
                quantiles!(scoped, "wyrd_gateway_request_duration_seconds"),
                &["quantile"],
            ),
            P::GatewayFailures => (
                U::Count,
                "sum by (class) (increase(wyrd_gateway_provider_failures_total{__M__}[__W__s])) or \
                 label_replace(sum(increase(wyrd_gateway_secret_resolution_failures_total{__M__}[__W__s])), \
                 \"class\", \"credential\", \"\", \"\")",
                &["class"],
            ),
        };
        let total = matches!(
            panel,
            P::VerificationFailures | P::BifrostRefusals | P::GatewayFailures | P::MemoryPoolPeaks
        );
        Self {
            unit,
            promql,
            labels,
            total,
        }
    }

    /// The query text for `replica` at rate window `window` seconds.
    ///
    /// `__M__` is the selector body (an empty or trailing-comma matcher list
    /// is valid PromQL) and `__W__` the window.
    fn render(&self, replica: Option<&str>, window: u32) -> String {
        let selector = replica.map_or_else(String::new, |replica| format!("replica=\"{replica}\""));
        self.promql
            .replace("__M__", &selector)
            .replace("__W__", &window.to_string())
    }

    /// Whether a series may carry label `key`.
    fn keeps(&self, key: &str) -> bool {
        matches!(key, "replica" | "role") || self.labels.contains(&key)
    }
}

/// A normalized safe query: equal requests share one cached answer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Window {
    /// The backend query.
    source: Source,
    /// The replica filter.
    replica: Option<String>,
    /// Window start, aligned down to `step`.
    from: DateTime<Utc>,
    /// Window end, aligned down to `step`.
    to: DateTime<Utc>,
    /// Resolution in seconds.
    step: u32,
    /// Whether the requested end, before alignment, was within
    /// [`METRICS_STALE_SECONDS`] of now: a current view, whose freshness
    /// counts, rather than a historical one.
    current: bool,
}

impl Window {
    /// Normalize `request` at `now` into one window per panel read: default
    /// and bound the shared range, raise the step to fit
    /// [`METRICS_MAX_POINTS`], and align both ends to the step.
    ///
    /// # Errors
    /// Returns a validation error for an empty, over-long or repeating panel
    /// list, a reversed or over-long range, or a replica outside the bounded
    /// label vocabulary.
    fn of(request: &MetricsQueryRequest, now: DateTime<Utc>) -> Result<Vec<Self>, WyrdError> {
        let invalid = |message: &str, field: &str| WyrdError::Validation {
            message: message.to_owned(),
            details: serde_json::json!({ "field": field }),
        };
        if request.panels.is_empty() || request.panels.len() > METRICS_MAX_PANELS {
            return Err(invalid(
                &format!("panels must name 1 to {METRICS_MAX_PANELS} panel reads"),
                "panels",
            ));
        }
        if request.panels.iter().collect::<HashSet<_>>().len() != request.panels.len() {
            return Err(invalid("each panel and replica is read once", "panels"));
        }
        if request.panels.iter().any(|read| {
            read.replica
                .as_deref()
                .is_some_and(|replica| !DiagnosticPolicy::bounded_label(replica))
        }) {
            return Err(invalid("replica is not a server replica id", "replica"));
        }
        let to = request.to.unwrap_or(now).min(now);
        let from = request
            .from
            .unwrap_or(to - TimeDelta::hours(METRICS_DEFAULT_HOURS));
        if from >= to {
            return Err(invalid("from must be before to", "from"));
        }
        if to - from > TimeDelta::days(METRICS_MAX_DAYS) {
            return Err(invalid("the range is longer than 30 days", "from"));
        }
        let span = u32::try_from((to - from).num_seconds()).unwrap_or(u32::MAX);
        let fit = span.div_ceil(u32::try_from(METRICS_MAX_POINTS - 1).unwrap_or(u32::MAX));
        let step = request
            .step_seconds
            .unwrap_or(SCRAPE_INTERVAL_SECONDS)
            .max(SCRAPE_INTERVAL_SECONDS)
            .max(fit);
        let align = |at: DateTime<Utc>| {
            let seconds = at.timestamp();
            DateTime::from_timestamp(seconds - seconds.rem_euclid(i64::from(step)), 0).unwrap_or(at)
        };
        let current = now - to <= TimeDelta::seconds(METRICS_STALE_SECONDS);
        let (from, to) = (align(from), align(to));
        Ok(request
            .panels
            .iter()
            .map(|read| Self {
                source: Source::Panel(read.panel),
                replica: read.replica.clone(),
                from,
                to,
                step,
                current,
            })
            .collect())
    }
}

/// The Prometheus HTTP API answer of a range query.
#[derive(Deserialize)]
struct Answer {
    /// `success` or `error`.
    status: String,
    /// The matrix, when successful.
    #[serde(default)]
    data: Option<Matrix>,
}

/// A range query's data.
#[derive(Deserialize)]
struct Matrix {
    /// Only `matrix` is accepted.
    #[serde(rename = "resultType")]
    result_type: String,
    /// One entry per series.
    result: Vec<RawSeries>,
}

/// One backend series before its labels are closed.
#[derive(Deserialize)]
struct RawSeries {
    /// Every label the backend returned.
    metric: BTreeMap<String, String>,
    /// `[unix seconds, "value"]` pairs.
    values: Vec<(f64, String)>,
}

/// One source's closed series, shared by every read it answers.
type Closed = Arc<Vec<MetricSeries>>;

/// The configured metrics backend and its bounded read path.
pub(crate) struct MetricsSource {
    /// One client for every call, built at boot.
    client: reqwest::Client,
    /// The backend's `api/v1/query_range` endpoint.
    endpoint: reqwest::Url,
    /// Bearer token, when the backend requires one.
    token: Option<SecretString>,
    /// Backend calls in flight.
    calls: Semaphore,
    /// Recent answers by normalized query.
    cache: Mutex<HashMap<Window, (Instant, Closed)>>,
}

impl MetricsSource {
    /// A source reading `base`'s HTTP API with `token`.
    ///
    /// # Errors
    /// Returns the reason when the client cannot be built or `base` cannot
    /// carry the API path.
    pub(crate) fn new(base: &reqwest::Url, token: Option<SecretString>) -> Result<Self, String> {
        let endpoint = base
            .join("api/v1/query_range")
            .map_err(|error| error.to_string())?;
        // The query's own deadline bounds the whole call, so a slow backend
        // reports `deadline` rather than a transport failure.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            endpoint,
            token,
            calls: Semaphore::new(METRICS_CONCURRENCY),
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// Answer every panel read of `request` for an already authorized
    /// caller, in request order, from as few backend calls as the reads
    /// allow: reads that [`Projection::plan`] answers from one source share
    /// its call, and the distinct calls run concurrently.
    ///
    /// # Errors
    /// Returns a validation error for a bad window or panel list. Backend
    /// failures do not fail the request: each becomes the problem of every
    /// panel read answered from that call.
    pub(crate) async fn query(
        &self,
        request: &MetricsQueryRequest,
    ) -> Result<MetricsQueryResponse, WyrdError> {
        let now = Utc::now();
        let windows = Window::of(request, now)?;
        let plans: Vec<(Window, Projection)> = request
            .panels
            .iter()
            .zip(&windows)
            .map(|(read, window)| Projection::plan(read, window, &request.panels))
            .collect();
        let mut sources: Vec<&Window> = Vec::new();
        let calls: Vec<usize> = plans
            .iter()
            .map(|(source, _)| {
                sources
                    .iter()
                    .position(|known| *known == source)
                    .unwrap_or_else(|| {
                        sources.push(source);
                        sources.len() - 1
                    })
            })
            .collect();
        let deadline = tokio::time::Instant::now() + METRICS_DEADLINE;
        let fetched = futures_util::future::join_all(
            sources.iter().map(|source| self.panel(source, deadline)),
        )
        .await;
        let (from, to, step_seconds) = windows
            .first()
            .map_or((now, now, SCRAPE_INTERVAL_SECONDS), |window| {
                (window.from, window.to, window.step)
            });
        Ok(MetricsQueryResponse {
            from,
            to,
            step_seconds,
            panels: request
                .panels
                .iter()
                .zip(plans.iter().zip(calls))
                .map(|(read, ((source, projection), call))| {
                    let outcome = match &fetched[call] {
                        Ok(series) => PanelOutcome::Series(projection.answer(read, source, series)),
                        Err(error) => PanelOutcome::Problem(error.problem()),
                    };
                    PanelAnswer {
                        panel: read.panel,
                        replica: read.replica.clone(),
                        outcome,
                    }
                })
                .collect(),
        })
    }

    /// Answer one source `window` from the cache or one backend call made
    /// before `deadline`.
    ///
    /// # Errors
    /// Returns `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` when no call
    /// frees before `deadline` (`busy`), the call does not finish by it
    /// (`deadline`), or the backend fails or answers outside the panel's
    /// bounds.
    async fn panel(
        &self,
        window: &Window,
        deadline: tokio::time::Instant,
    ) -> Result<Closed, WyrdError> {
        if let Some(cached) = self.cached(window) {
            return Ok(cached);
        }
        let _call = tokio::time::timeout_at(deadline, self.calls.acquire())
            .await
            .map_err(|_| unavailable("busy"))?
            .map_err(|_| unavailable("busy"))?;
        // A call freed only as the deadline passed leaves no time to use it.
        if tokio::time::Instant::now() >= deadline {
            return Err(unavailable("busy"));
        }
        let panel = PanelQuery::of(window.source, window.replica.is_some());
        // A total counts the whole window once, evaluated at its end; a series
        // rates over at least four scrapes at each step.
        let (rate_window, start) = if panel.total {
            let span = (window.to - window.from).num_seconds();
            (u32::try_from(span).unwrap_or(u32::MAX), window.to)
        } else {
            (window.step.max(4 * SCRAPE_INTERVAL_SECONDS), window.from)
        };
        let query = panel.render(window.replica.as_deref(), rate_window);
        let answer = tokio::time::timeout_at(deadline, self.fetch(&query, start, window))
            .await
            .map_err(|_| unavailable("deadline"))??;
        let response = Arc::new(closed(&panel, answer)?);
        self.remember(window.clone(), Arc::clone(&response));
        Ok(response)
    }

    /// A fresh cached answer of `window`.
    fn cached(&self, window: &Window) -> Option<Closed> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .get(window)
            .filter(|(at, _)| at.elapsed() < METRICS_CACHE_TTL)
            .map(|(_, response)| Arc::clone(response))
    }

    /// Cache `response` for `window`, dropping expired answers first.
    fn remember(&self, window: Window, response: Closed) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|_, (at, _)| at.elapsed() < METRICS_CACHE_TTL);
        if cache.len() >= CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(window, (Instant::now(), response));
    }

    /// Run `query` from `start` to the end of `window` and decode a bounded
    /// body.
    ///
    /// # Errors
    /// Returns the unavailable error for a transport failure, a non-success
    /// status or answer, a body over [`RESPONSE_MAX_BYTES`] or one that does
    /// not decode.
    async fn fetch(
        &self,
        query: &str,
        start: DateTime<Utc>,
        window: &Window,
    ) -> Result<Matrix, WyrdError> {
        let mut call = self.client.post(self.endpoint.clone()).form(&[
            ("query", query.to_owned()),
            ("start", start.timestamp().to_string()),
            ("end", window.to.timestamp().to_string()),
            ("step", window.step.to_string()),
        ]);
        if let Some(token) = &self.token {
            call = call.bearer_auth(token.expose_secret());
        }
        let mut response = call.send().await.map_err(|_| unavailable("backend"))?;
        if !response.status().is_success() {
            return Err(unavailable("backend"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable("backend"))? {
            if body.len() + chunk.len() > RESPONSE_MAX_BYTES {
                return Err(unavailable("too_large"));
            }
            body.extend_from_slice(&chunk);
        }
        let answer: Answer = serde_json::from_slice(&body).map_err(|_| unavailable("backend"))?;
        match answer.data {
            Some(matrix) if answer.status == "success" && matrix.result_type == "matrix" => {
                Ok(matrix)
            }
            _ => Err(unavailable("backend")),
        }
    }
}

/// Close `matrix` to `panel`'s dimensions.
///
/// Labels outside the panel's keys are discarded; a series whose kept label
/// value is outside the bounded vocabulary is discarded whole. Values that do
/// not parse as finite numbers are omitted rather than replaced, so a gap
/// stays a gap. The series bound applies to each panel's projected answer,
/// in [`Projection::answer`], so a shared source is never cut before it is
/// summed.
///
/// # Errors
/// Returns the unavailable error when a series has more points than the
/// window can hold, which only a misbehaving backend sends.
fn closed(panel: &PanelQuery, matrix: Matrix) -> Result<Vec<MetricSeries>, WyrdError> {
    let points_cap = usize::try_from(METRICS_MAX_POINTS).unwrap_or(usize::MAX);
    let mut series = Vec::new();
    for raw in matrix.result {
        let labels: BTreeMap<String, String> = raw
            .metric
            .into_iter()
            .filter(|(key, _)| panel.keeps(key))
            .collect();
        if labels
            .values()
            .any(|value| !DiagnosticPolicy::bounded_label(value))
        {
            continue;
        }
        if raw.values.len() > points_cap {
            return Err(unavailable("too_many_points"));
        }
        let points: Vec<MetricPoint> = raw
            .values
            .into_iter()
            .filter_map(|(t, v)| {
                let v = v.parse::<f64>().ok().filter(|v| v.is_finite())?;
                // Prometheus timestamps are whole seconds at step alignment.
                #[expect(clippy::cast_possible_truncation, reason = "Unix seconds fit i64")]
                let t = t as i64;
                Some(MetricPoint { t, v })
            })
            .collect();
        series.push(MetricSeries { labels, points });
    }
    Ok(series)
}

/// How one panel read is answered from the series of its source.
#[derive(Debug, Clone, Default)]
struct Projection {
    /// Keep only this replica's series, and series that name no replica
    /// (a fleet-wide queue), from a source that read every replica.
    replica: Option<String>,
    /// Sum the kept series point by point per value of this label, keeping
    /// only it: the `sum by` the panel's own query would have done.
    sum_by: Option<&'static str>,
    /// Keep only each series' newest served point: the panel's consumers
    /// read a roster or latest value, never its history.
    latest: bool,
}

impl Projection {
    /// The source window and projection of `read` over `window`, given every
    /// read `reads` of its request.
    ///
    /// A Gate or Gateway rate read shares one family source, by replica and
    /// its own dimension, with the request's per-replica read of that
    /// counter. A selected-replica memory or verification-work read is
    /// answered from the request's every-replica read of the same panel,
    /// whose series are already per replica; the queue stays fleet-wide, as
    /// the shared queue is. Any other read uses its own query.
    fn plan(read: &PanelRead, window: &Window, reads: &[PanelRead]) -> (Window, Self) {
        use MetricPanel as P;
        let has = |panel: MetricPanel, replica: Option<&str>| {
            reads
                .iter()
                .any(|other| other.panel == panel && other.replica.as_deref() == replica)
        };
        let replica = read.replica.as_deref();
        let latest = matches!(
            read.panel,
            P::FleetReplicas
                | P::ManagedMemoryCapacity
                | P::MemoryPools
                | P::BifrostRequestsByReplica
                | P::GatewayRequestsByReplica
        );
        let at = |source: Source, replica: Option<&str>| Window {
            source,
            replica: replica.map(str::to_owned),
            ..window.clone()
        };
        let family = match read.panel {
            P::BifrostRequests | P::BifrostRequestsByReplica => Some((
                Source::GateRequests,
                P::BifrostRequestsByReplica,
                "operation",
            )),
            P::GatewayRequests | P::GatewayRequestsByReplica => Some((
                Source::GatewayRequests,
                P::GatewayRequestsByReplica,
                "outcome",
            )),
            _ => None,
        };
        if let Some((source, by_replica, dimension)) = family {
            let shared = if has(by_replica, None) {
                Some(None)
            } else {
                replica
                    .filter(|&replica| has(by_replica, Some(replica)))
                    .map(Some)
            };
            if let Some(shared) = shared {
                return (
                    at(source, shared),
                    Self {
                        replica: shared
                            .is_none()
                            .then(|| replica.map(str::to_owned))
                            .flatten(),
                        sum_by: Some(if read.panel == by_replica {
                            "replica"
                        } else {
                            dimension
                        }),
                        latest,
                    },
                );
            }
        }
        if matches!(read.panel, P::ManagedMemory | P::VerificationWork)
            && replica.is_some()
            && has(read.panel, None)
        {
            return (
                at(Source::Panel(read.panel), None),
                Self {
                    replica: replica.map(str::to_owned),
                    sum_by: None,
                    latest,
                },
            );
        }
        (
            window.clone(),
            Self {
                latest,
                ..Self::default()
            },
        )
    }

    /// The answer of `read` from `series`, the closed answer of `source`:
    /// projected, cut to [`METRICS_MAX_SERIES`] and with freshness from its
    /// newest served point.
    fn answer(&self, read: &PanelRead, source: &Window, series: &[MetricSeries]) -> PanelSeries {
        let kept = series.iter().filter(|series| {
            self.replica.as_deref().is_none_or(|replica| {
                series
                    .labels
                    .get("replica")
                    .is_none_or(|label| label == replica)
            })
        });
        let mut series: Vec<MetricSeries> = match self.sum_by {
            None => kept.cloned().collect(),
            Some(key) => {
                let mut sums: BTreeMap<Option<&String>, BTreeMap<i64, f64>> = BTreeMap::new();
                for one in kept {
                    let sum = sums.entry(one.labels.get(key)).or_default();
                    for point in &one.points {
                        *sum.entry(point.t).or_default() += point.v;
                    }
                }
                sums.into_iter()
                    .map(|(value, points)| MetricSeries {
                        labels: value
                            .map(|value| BTreeMap::from([(key.to_owned(), value.clone())]))
                            .unwrap_or_default(),
                        points: points
                            .into_iter()
                            .map(|(t, v)| MetricPoint { t, v })
                            .collect(),
                    })
                    .collect()
            }
        };
        // ponytail: the backend still sends the range; an instant
        // last-in-range query would also cut its transfer.
        if self.latest {
            for one in &mut series {
                let newest = one.points.pop();
                one.points = newest.into_iter().collect();
            }
        }
        let truncated = series.len() > METRICS_MAX_SERIES;
        series.truncate(METRICS_MAX_SERIES);
        let latest_sample = series
            .iter()
            .filter_map(|one| one.points.last().map(|point| point.t))
            .max()
            .and_then(|t| DateTime::from_timestamp(t, 0));
        // The newest point a current view can carry is at its aligned end, so a
        // point over a minute before that end is stale at any step.
        let freshness = match latest_sample {
            None => Freshness::NoData,
            Some(at)
                if source.current && source.to - at > TimeDelta::seconds(METRICS_STALE_SECONDS) =>
            {
                Freshness::Stale
            }
            Some(_) => Freshness::Live,
        };
        PanelSeries {
            unit: PanelQuery::of(Source::Panel(read.panel), read.replica.is_some()).unit,
            freshness,
            latest_sample,
            series,
            truncated,
        }
    }
}

/// The one error every metrics backend failure becomes; `cause` is a closed
/// word, never backend text.
pub(crate) fn unavailable(cause: &'static str) -> WyrdError {
    WyrdError::PlatformTelemetryUnavailable {
        message: "the platform metrics backend is unavailable; retry shortly".to_owned(),
        details: serde_json::json!({ "source": "metrics", "cause": cause }),
    }
}

#[cfg(test)]
mod tests {
    //! The adapter against a local Prometheus-compatible HTTP API.

    use chrono::{TimeDelta, Utc};
    use secrecy::SecretString;
    use serde_json::json;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::platform_telemetry::{
        Freshness, METRICS_MAX_PANELS, MetricPanel, MetricUnit, MetricsQueryRequest,
        MetricsQueryResponse, PanelOutcome, PanelRead, PanelSeries,
    };

    use super::{METRICS_CONCURRENCY, MetricsSource};

    /// A request for every replica of each of `panels` over the default window.
    fn request(panels: &[MetricPanel]) -> MetricsQueryRequest {
        MetricsQueryRequest {
            panels: panels
                .iter()
                .map(|&panel| PanelRead {
                    panel,
                    replica: None,
                })
                .collect(),
            from: None,
            to: None,
            step_seconds: None,
        }
    }

    /// The series of the panel read at `index`.
    ///
    /// # Panics
    /// Panics when that panel answered a problem.
    fn series(answer: &MetricsQueryResponse, index: usize) -> &PanelSeries {
        match &answer.panels[index].outcome {
            PanelOutcome::Series(series) => series,
            PanelOutcome::Problem(problem) => panic!("panel {index} failed: {problem:?}"),
        }
    }

    /// A source over `server` with a bearer token.
    fn source(server: &MockServer) -> MetricsSource {
        let base = reqwest::Url::parse(&format!("{}/prom/", server.uri())).expect("a URL");
        MetricsSource::new(&base, Some(SecretString::from("backend-token"))).expect("builds")
    }

    /// A matrix answer of `result`.
    fn matrix(result: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": result }
        }))
    }

    /// The server sends its fixed panel query with the server-held token and
    /// returns typed series with only the panel's closed labels: unexpected
    /// labels are dropped, a series with an unbounded label value is left
    /// out, and an unparseable value is a gap, not a zero.
    #[tokio::test]
    async fn a_panel_returns_typed_closed_series() {
        let server = MockServer::start().await;
        let now = Utc::now().timestamp();
        Mock::given(method("POST"))
            .and(path("/prom/api/v1/query_range"))
            .and(header("authorization", "Bearer backend-token"))
            .and(body_string_contains("wyrd_gateway_requests_total"))
            .respond_with(matrix(json!([
                {
                    "metric": {"outcome": "ok", "replica": "wyrd-0", "tenant": "acme", "__name__": "x"},
                    "values": [[now - 30, "1.5"], [now - 15, "NaN"], [now, "2"]]
                },
                {
                    "metric": {"outcome": "Secret Tenant Value", "replica": "wyrd-1"},
                    "values": [[now, "9"]]
                }
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let response = source(&server)
            .query(&request(&[MetricPanel::GatewayRequests]))
            .await
            .expect("answers");
        let answer = series(&response, 0);
        assert_eq!(answer.unit, MetricUnit::PerSecond);
        assert_eq!(
            answer.series.len(),
            1,
            "the unbounded label value is left out"
        );
        let series = &answer.series[0];
        assert_eq!(
            series.labels.keys().map(String::as_str).collect::<Vec<_>>(),
            ["outcome", "replica"]
        );
        assert_eq!(series.points.len(), 2, "NaN is a gap");
        assert_eq!(answer.freshness, Freshness::Live);
        assert!(!answer.truncated);
        assert!(response.to - response.from <= TimeDelta::hours(1));
    }

    /// An identical safe query within the cache lifetime answers without a
    /// second backend call.
    #[tokio::test]
    async fn identical_queries_share_one_backend_call() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(matrix(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let source = source(&server);
        for _ in 0..3 {
            let answer = source
                .query(&request(&[MetricPanel::ProcessCpu]))
                .await
                .expect("answers");
            assert_eq!(
                series(&answer, 0).freshness,
                Freshness::NoData,
                "absent CPU is no data, not zero"
            );
        }
    }

    /// Series past the panel bound are cut and reported as truncated.
    #[tokio::test]
    async fn series_are_bounded() {
        let server = MockServer::start().await;
        let now = Utc::now().timestamp();
        let many: Vec<_> = (0..70)
            .map(|i| json!({"metric": {"replica": format!("wyrd-{i}")}, "values": [[now, "1"]]}))
            .collect();
        Mock::given(method("POST"))
            .respond_with(matrix(json!(many)))
            .mount(&server)
            .await;
        let answer = source(&server)
            .query(&request(&[MetricPanel::FleetRequests]))
            .await
            .expect("answers");
        assert_eq!(series(&answer, 0).series.len(), 64);
        assert!(series(&answer, 0).truncated);
    }

    /// A long window raises the step to fit the point bound; windows past
    /// 30 days, replicas outside the bounded vocabulary, and empty, repeating
    /// or over-long panel lists are refused before any backend call.
    #[tokio::test]
    async fn windows_are_normalized_and_bounded() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(matrix(json!([])))
            .mount(&server)
            .await;
        let source = source(&server);
        let now = Utc::now();
        let month = source
            .query(&MetricsQueryRequest {
                from: Some(now - TimeDelta::days(30)),
                to: Some(now),
                step_seconds: Some(1),
                ..request(&[MetricPanel::ManagedMemory])
            })
            .await
            .expect("answers");
        let points = (month.to - month.from).num_seconds() / i64::from(month.step_seconds);
        assert!(points < 1_440, "{points} points");
        let mut injected = request(&[MetricPanel::ManagedMemory]);
        injected.panels[0].replica = Some("wyrd-0\"} or vector(1) or up{x=\"".to_owned());
        for refused in [
            MetricsQueryRequest {
                from: Some(now - TimeDelta::days(31)),
                ..request(&[MetricPanel::ManagedMemory])
            },
            injected,
            request(&[]),
            request(&[MetricPanel::ManagedMemory, MetricPanel::ManagedMemory]),
            MetricsQueryRequest {
                panels: (0..=METRICS_MAX_PANELS)
                    .map(|index| PanelRead {
                        panel: MetricPanel::ManagedMemory,
                        replica: Some(format!("wyrd-{index}")),
                    })
                    .collect(),
                ..request(&[])
            },
        ] {
            assert!(matches!(
                source.query(&refused).await,
                Err(WyrdError::Validation { .. })
            ));
        }
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(1));
    }

    /// A failing backend and a call pool that stays full past the deadline
    /// each become that panel's retryable unavailable problem, naming no
    /// backend detail, while the request itself answers.
    #[tokio::test]
    async fn backend_failures_are_unavailable_without_detail() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("db at 10.0.0.7 exploded"))
            .mount(&server)
            .await;
        let source = source(&server);
        let failed = source
            .query(&request(&[MetricPanel::BifrostDuration]))
            .await
            .expect("the request answers");
        let text = format!("{failed:?}");
        assert!(
            !text.contains("10.0.0.7") && !text.contains("/prom"),
            "{text}"
        );
        let cause = |answer: &MetricsQueryResponse| match &answer.panels[0].outcome {
            PanelOutcome::Problem(problem) => {
                assert_eq!(
                    problem.code,
                    "WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE"
                );
                problem.details["cause"].clone()
            }
            PanelOutcome::Series(_) => panic!("a failed backend gave series"),
        };
        assert_eq!(cause(&failed), "backend");
        let _held = source
            .calls
            .try_acquire_many(u32::try_from(METRICS_CONCURRENCY).expect("small"))
            .expect("permits");
        let busy = source
            .query(&request(&[MetricPanel::BifrostRefusals]))
            .await
            .expect("the request answers");
        assert_eq!(cause(&busy), "busy");
    }

    /// One request answers every panel read in order with one backend call
    /// each; a failing panel answers its own problem and the others their
    /// series.
    #[tokio::test]
    async fn a_view_reads_every_panel_once_and_a_failure_stays_in_its_panel() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains(
                "bifrost_gate_request_duration_seconds",
            ))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(matrix(json!([])))
            .mount(&server)
            .await;
        let mut view = request(&[
            MetricPanel::FleetReplicas,
            MetricPanel::BifrostRequests,
            MetricPanel::BifrostDuration,
        ]);
        view.panels.push(PanelRead {
            panel: MetricPanel::BifrostRequests,
            replica: Some("wyrd-0".to_owned()),
        });
        let answer = source(&server).query(&view).await.expect("answers");
        assert_eq!(
            answer
                .panels
                .iter()
                .map(|panel| (panel.panel, panel.replica.as_deref()))
                .collect::<Vec<_>>(),
            [
                (MetricPanel::FleetReplicas, None),
                (MetricPanel::BifrostRequests, None),
                (MetricPanel::BifrostDuration, None),
                (MetricPanel::BifrostRequests, Some("wyrd-0")),
            ]
        );
        assert!(matches!(answer.panels[2].outcome, PanelOutcome::Problem(_)));
        for index in [0, 1, 3] {
            series(&answer, index);
        }
        assert_eq!(
            server.received_requests().await.map(|r| r.len()),
            Some(4),
            "one backend call per panel read"
        );
    }

    /// Every panel renders to a complete query with the replica matcher in
    /// each selector, and no placeholder survives.
    #[test]
    fn every_panel_renders_a_complete_query() {
        use MetricPanel as P;
        for panel in [
            P::FleetReplicas,
            P::FleetRequests,
            P::ManagedMemory,
            P::ManagedMemoryCapacity,
            P::MemoryPressure,
            P::MemoryPools,
            P::MemoryPoolPeaks,
            P::ProcessMemory,
            P::ProcessCpu,
            P::VerificationWork,
            P::VerificationDuration,
            P::VerificationAttempts,
            P::VerificationFailures,
            P::BifrostRequests,
            P::BifrostRequestsByReplica,
            P::BifrostDuration,
            P::BifrostPublication,
            P::BifrostMaintenance,
            P::BifrostRefusals,
            P::GatewayRequests,
            P::GatewayRequestsByReplica,
            P::GatewayDuration,
            P::GatewayFailures,
        ] {
            for replica in [None, Some("wyrd-0")] {
                let query = super::PanelQuery::of(super::Source::Panel(panel), replica.is_some());
                let text = query.render(replica, 60);
                assert!(!text.contains("__"), "{panel:?}: {text}");
                assert_eq!(
                    text.matches('{').count(),
                    text.matches('}').count(),
                    "{text}"
                );
                assert_eq!(
                    text.matches('(').count(),
                    text.matches(')').count(),
                    "{text}"
                );
                if let Some(replica) = replica {
                    assert_eq!(
                        text.matches(&format!("replica=\"{replica}\"")).count(),
                        text.matches('{').count(),
                        "{panel:?}: every selector filters the replica: {text}"
                    );
                }
            }
        }
    }

    /// An in-range panel asks for one total over the whole window, evaluated
    /// once at its end, so the page reads the count rather than adding up
    /// overlapping rate windows.
    #[tokio::test]
    async fn an_in_range_total_counts_the_whole_window_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(matrix(json!([])))
            .mount(&server)
            .await;
        let now = Utc::now();
        let answer = source(&server)
            .query(&MetricsQueryRequest {
                from: Some(now - TimeDelta::hours(6)),
                to: Some(now),
                step_seconds: Some(600),
                ..request(&[MetricPanel::VerificationFailures])
            })
            .await
            .expect("answers");
        let span = (answer.to - answer.from).num_seconds();
        let received = server.received_requests().await.expect("recorded");
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(&received[0].body)
                .into_owned()
                .collect();
        assert_eq!(form["start"], form["end"], "one evaluation at the end");
        assert_eq!(form["end"], answer.to.timestamp().to_string());
        assert!(
            form["query"].contains(&format!("[{span}s]")),
            "the whole window: {}",
            form["query"]
        );
    }

    /// A pool's peak is one evaluation at the window's end of the most each
    /// pool held over the whole window at the scrape interval, whatever the
    /// display step, so a spike between display points is still the peak;
    /// the served value is the answer, per pool.
    #[tokio::test]
    async fn a_pool_peak_reads_every_scrape_of_the_window_once() {
        let server = MockServer::start().await;
        let now = Utc::now();
        Mock::given(method("POST"))
            .respond_with(matrix(json!([
                {"metric": {"pool": "memtable"}, "values": [[now.timestamp(), "7516192768"]]}
            ])))
            .mount(&server)
            .await;
        for step in [120, 600, 14_400] {
            let answer = source(&server)
                .query(&MetricsQueryRequest {
                    from: Some(now - TimeDelta::seconds(i64::from(step) * 36)),
                    to: Some(now),
                    step_seconds: Some(step),
                    panels: vec![PanelRead {
                        panel: MetricPanel::MemoryPoolPeaks,
                        replica: Some("wyrd-0".to_owned()),
                    }],
                })
                .await
                .expect("answers");
            let peak = &series(&answer, 0).series[0];
            assert_eq!(peak.labels["pool"], "memtable");
            assert_eq!(
                peak.points.last().map(|point| point.v),
                Some(7_516_192_768.0)
            );
            let span = (answer.to - answer.from).num_seconds();
            let received = server.received_requests().await.expect("recorded");
            let form: std::collections::HashMap<String, String> =
                url::form_urlencoded::parse(&received.last().expect("a call").body)
                    .into_owned()
                    .collect();
            assert_eq!(form["start"], form["end"], "one evaluation at the end");
            assert!(
                form["query"].starts_with("max_over_time((")
                    && form["query"].ends_with(&format!(")[{span}s:15s])")),
                "every scrape of the window: {}",
                form["query"]
            );
        }
    }

    /// Freshness follows the requested end, not the aligned one: a current
    /// view at a coarse step is stale when its newest point is over a minute
    /// before the served end and live when it is at that end, and a
    /// historical view is never stale.
    #[tokio::test]
    async fn coarse_current_views_keep_their_freshness() {
        let now = Utc::now();
        let step = 600;
        let end = now.timestamp() - now.timestamp().rem_euclid(step);
        let freshness = async |to: chrono::DateTime<Utc>, newest: i64| {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(matrix(
                    json!([{"metric": {"replica": "wyrd-0"}, "values": [[newest, "1"]]}]),
                ))
                .mount(&server)
                .await;
            let answer = source(&server)
                .query(&MetricsQueryRequest {
                    from: Some(to - TimeDelta::hours(6)),
                    to: Some(to),
                    step_seconds: Some(u32::try_from(step).expect("small")),
                    ..request(&[MetricPanel::FleetReplicas])
                })
                .await
                .expect("answers");
            series(&answer, 0).freshness
        };
        assert_eq!(freshness(now, end - step).await, Freshness::Stale);
        assert_eq!(freshness(now, end).await, Freshness::Live);
        let earlier = now - TimeDelta::days(1);
        assert_eq!(
            freshness(earlier, earlier.timestamp() - 3 * step).await,
            Freshness::Live
        );
    }

    /// A recent view whose newest point is over a minute old is stale.
    #[tokio::test]
    async fn an_old_recent_sample_is_stale() {
        let server = MockServer::start().await;
        let old = Utc::now().timestamp() - 600;
        Mock::given(method("POST"))
            .respond_with(matrix(
                json!([{"metric": {"replica": "wyrd-0"}, "values": [[old, "1"]]}]),
            ))
            .mount(&server)
            .await;
        let answer = source(&server)
            .query(&request(&[MetricPanel::FleetReplicas]))
            .await
            .expect("answers");
        assert_eq!(series(&answer, 0).freshness, Freshness::Stale);
    }

    /// A fake backend over `replicas` that answers each registered query by
    /// what it asks for: per-replica gauges, the Gate and Gateway families by
    /// replica and dimension, and only the quantiles the query names. Every
    /// series has a point at each step of the call; `wyrd-gone` is up only
    /// for the first half of the window, as a replica that left.
    fn fleet_backend(replicas: &'static [&'static str]) -> impl wiremock::Respond {
        move |request: &wiremock::Request| {
            let form: std::collections::HashMap<String, String> =
                url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect();
            let query = form["query"].as_str();
            let [start, end, step] =
                ["start", "end", "step"].map(|key| form[key].parse::<i64>().expect("seconds"));
            let only = query
                .split_once("replica=\"")
                .and_then(|(_, rest)| rest.split_once('"'))
                .map(|(replica, _)| replica);
            let chosen: Vec<(usize, &str)> = replicas
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, replica)| only.is_none_or(|only| only == *replica))
                .collect();
            let values = |base: f64, until: i64| {
                (start..=until.min(end))
                    .step_by(usize::try_from(step).expect("positive"))
                    .map(|t| json!([t, base.to_string()]))
                    .collect::<Vec<_>>()
            };
            let one = |metric: serde_json::Value, base: f64| json!({ "metric": metric, "values": values(base, end) });
            let mut result = Vec::new();
            for &(index, replica) in &chosen {
                let n = f64::from(u32::try_from(index).expect("small") + 1);
                if query.starts_with("max by (replica, role) (up") {
                    let until = if replica == "wyrd-gone" {
                        i64::midpoint(start, end)
                    } else {
                        end
                    };
                    result.push(json!({ "metric": { "replica": replica, "role": "server" },
                        "values": values(1.0, until) }));
                } else if query.contains("governed_used") {
                    result.push(one(json!({ "replica": replica }), n));
                } else if query.contains("kind=\"managed\"") {
                    result.push(one(json!({ "replica": replica }), 12.0));
                } else if query.contains("wyrd_verification_queue_depth") {
                    result.push(one(json!({ "replica": replica }), 2.0 * n));
                } else if query.starts_with("sum by (replica, operation)") {
                    result.push(one(
                        json!({ "replica": replica, "operation": "write" }),
                        40.0 * n,
                    ));
                    result.push(one(
                        json!({ "replica": replica, "operation": "query" }),
                        12.0 * n,
                    ));
                } else if query.starts_with("sum by (replica, outcome)") {
                    result.push(one(json!({ "replica": replica, "outcome": "ok" }), 9.0 * n));
                    result.push(one(json!({ "replica": replica, "outcome": "error" }), n));
                } else if query.contains("histogram_quantile") {
                    for quantile in ["0.5", "0.95", "0.99"] {
                        if query.contains(&format!("\"quantile\", \"{quantile}\"")) {
                            result
                                .push(one(json!({ "replica": replica, "quantile": quantile }), n));
                        }
                    }
                }
            }
            if query.contains("wyrd_verification_queue_depth") {
                result.push(one(json!({ "status": "queued" }), 6.0));
            }
            matrix(json!(result))
        }
    }

    /// The Overview's panel reads, as the page asks for them, for every
    /// replica or with `replica` selected.
    fn overview(replica: Option<&str>) -> MetricsQueryRequest {
        use MetricPanel as P;
        let all = [
            P::FleetReplicas,
            P::ManagedMemory,
            P::ManagedMemoryCapacity,
            P::VerificationWork,
            P::BifrostRequestsByReplica,
            P::GatewayRequestsByReplica,
        ];
        let chosen = [
            P::ManagedMemory,
            P::VerificationWork,
            P::BifrostRequests,
            P::GatewayRequests,
        ];
        let mut view = request(&all);
        for panel in chosen {
            if replica.is_some() || !all.contains(&panel) {
                view.panels.push(PanelRead {
                    panel,
                    replica: replica.map(str::to_owned),
                });
            }
        }
        view
    }

    /// The labelled newest value of every series of panel read `index`.
    fn latest(answer: &MetricsQueryResponse, index: usize) -> Vec<(Vec<String>, f64)> {
        series(answer, index)
            .series
            .iter()
            .map(|one| {
                (
                    one.labels.values().cloned().collect(),
                    one.points.last().expect("a point").v,
                )
            })
            .collect()
    }

    /// The Overview makes six backend calls whether or not a replica is
    /// selected, one per source family: the table and charts of one counter
    /// share its family read, and a selected replica's memory and work come
    /// from the every-replica reads. Every projected answer is the one the
    /// panel's own query gives.
    #[tokio::test]
    async fn the_overview_reads_each_source_family_once() {
        const REPLICAS: &[&str] = &["wyrd-a", "wyrd-b", "wyrd-c"];
        for replica in [None, Some("wyrd-b")] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(fleet_backend(REPLICAS))
                .mount(&server)
                .await;
            let view = overview(replica);
            let answer = source(&server).query(&view).await.expect("answers");
            let received = server.received_requests().await.expect("recorded");
            assert_eq!(received.len(), 6, "{replica:?}: six backend calls");
            let queries: Vec<String> = received
                .iter()
                .map(|call| {
                    url::form_urlencoded::parse(&call.body)
                        .find(|(key, _)| key == "query")
                        .map(|(_, query)| query.into_owned())
                        .expect("a query")
                })
                .collect();
            for family in [
                "up{",
                "governed_used",
                "kind=\"managed\"",
                "wyrd_verification_queue_depth",
                "bifrost_gate_requests_total",
                "wyrd_gateway_requests_total",
            ] {
                assert_eq!(
                    queries
                        .iter()
                        .filter(|query| query.contains(family))
                        .count(),
                    1,
                    "{family} is read once: {queries:?}"
                );
            }
            assert!(queries.iter().all(|query| !query.contains("replica=\"")));
            assert_eq!(answer.panels.len(), view.panels.len());
            let by_replica = |index| latest(&answer, index);
            assert_eq!(
                by_replica(4),
                [
                    (vec!["wyrd-a".to_owned()], 52.0),
                    (vec!["wyrd-b".to_owned()], 104.0),
                    (vec!["wyrd-c".to_owned()], 156.0)
                ],
                "Gate rate per replica sums its operations"
            );
            assert_eq!(
                by_replica(5),
                [
                    (vec!["wyrd-a".to_owned()], 10.0),
                    (vec!["wyrd-b".to_owned()], 20.0),
                    (vec!["wyrd-c".to_owned()], 30.0)
                ]
            );
            let charts = &answer.panels[6..];
            let at = |panel: MetricPanel| {
                6 + charts
                    .iter()
                    .position(|read| read.panel == panel)
                    .expect("a chart read")
            };
            let (gate, gateway) = if replica.is_some() {
                ((80.0, 24.0), (18.0, 2.0))
            } else {
                ((240.0, 72.0), (54.0, 6.0))
            };
            assert_eq!(
                latest(&answer, at(MetricPanel::BifrostRequests)),
                [
                    (vec!["query".to_owned()], gate.1),
                    (vec!["write".to_owned()], gate.0)
                ]
            );
            assert_eq!(
                latest(&answer, at(MetricPanel::GatewayRequests)),
                [
                    (vec!["error".to_owned()], gateway.1),
                    (vec!["ok".to_owned()], gateway.0)
                ]
            );
            if replica.is_some() {
                assert_eq!(
                    latest(&answer, at(MetricPanel::ManagedMemory)),
                    [(vec!["wyrd-b".to_owned()], 2.0)]
                );
                assert_eq!(
                    latest(&answer, at(MetricPanel::VerificationWork)),
                    [
                        (vec!["wyrd-b".to_owned()], 4.0),
                        (vec!["queued".to_owned()], 6.0)
                    ],
                    "the selected replica's active runs beside the fleet-wide queue"
                );
                let chart = series(&answer, at(MetricPanel::ManagedMemory));
                assert_eq!(chart.series[0].points, series(&answer, 1).series[1].points);
            }
        }
    }

    /// A roster or latest-value panel answers one point per series, the
    /// newest it served, even for a replica that left during the range;
    /// a chart panel keeps every point of its history.
    #[tokio::test]
    async fn latest_value_panels_answer_one_point_per_series() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(fleet_backend(&["wyrd-a", "wyrd-gone"]))
            .mount(&server)
            .await;
        let now = Utc::now();
        let answer = source(&server)
            .query(&MetricsQueryRequest {
                from: Some(now - TimeDelta::hours(6)),
                to: Some(now),
                step_seconds: Some(600),
                ..request(&[
                    MetricPanel::FleetReplicas,
                    MetricPanel::ManagedMemoryCapacity,
                    MetricPanel::ManagedMemory,
                ])
            })
            .await
            .expect("answers");
        let fleet = series(&answer, 0);
        assert_eq!(fleet.series.len(), 2, "a replica that left is still listed");
        assert!(fleet.series.iter().all(|one| one.points.len() == 1));
        let gone = fleet
            .series
            .iter()
            .find(|one| one.labels["replica"] == "wyrd-gone")
            .expect("listed");
        assert!(
            gone.points[0].t < answer.to.timestamp(),
            "its own last sample"
        );
        assert_eq!(
            fleet.latest_sample.map(|at| at.timestamp()),
            Some(answer.to.timestamp())
        );
        assert!(
            series(&answer, 1)
                .series
                .iter()
                .all(|one| one.points.len() == 1)
        );
        let history = series(&answer, 2);
        assert!(
            history.series.iter().all(|one| one.points.len() == 37),
            "a chart keeps its 37 steps"
        );
    }

    /// A fleet duration chart asks only for p95 and a selected replica's for
    /// p50 and p95, so no unused quantile is evaluated, sent or allowed to
    /// crowd displayed p95 series out of the series bound.
    #[tokio::test]
    async fn duration_panels_read_only_the_quantiles_drawn() {
        const MANY: &[&str] = &[
            "w00", "w01", "w02", "w03", "w04", "w05", "w06", "w07", "w08", "w09", "w10", "w11",
            "w12", "w13", "w14", "w15", "w16", "w17", "w18", "w19", "w20", "w21", "w22", "w23",
            "w24", "w25", "w26", "w27", "w28", "w29",
        ];
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(fleet_backend(MANY))
            .mount(&server)
            .await;
        let mut view = request(&[
            MetricPanel::BifrostDuration,
            MetricPanel::BifrostPublication,
        ]);
        for panel in [
            MetricPanel::BifrostDuration,
            MetricPanel::BifrostPublication,
        ] {
            view.panels.push(PanelRead {
                panel,
                replica: Some("w07".to_owned()),
            });
        }
        let answer = source(&server).query(&view).await.expect("answers");
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(4));
        let quantiles = |index: usize| {
            let mut seen: Vec<String> = series(&answer, index)
                .series
                .iter()
                .map(|one| one.labels["quantile"].clone())
                .collect();
            seen.dedup();
            seen
        };
        for index in [0, 1] {
            assert_eq!(quantiles(index), ["0.95"]);
            assert_eq!(series(&answer, index).series.len(), MANY.len());
            assert!(!series(&answer, index).truncated);
        }
        for index in [2, 3] {
            assert_eq!(quantiles(index), ["0.5", "0.95"]);
        }
    }
}
