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
    PanelSeries, RESPONSE_MAX_BYTES,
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

/// `histogram_quantile` of `$m` at p50, p95 and p99 per replica.
macro_rules! quantiles {
    ($m:literal) => {
        concat!(
            "label_replace(histogram_quantile(0.5, sum by (replica, le) (rate(",
            $m,
            "_bucket{__M__}[__W__s]))), \"quantile\", \"0.5\", \"\", \"\") or ",
            "label_replace(histogram_quantile(0.95, sum by (replica, le) (rate(",
            $m,
            "_bucket{__M__}[__W__s]))), \"quantile\", \"0.95\", \"\", \"\") or ",
            "label_replace(histogram_quantile(0.99, sum by (replica, le) (rate(",
            $m,
            "_bucket{__M__}[__W__s]))), \"quantile\", \"0.99\", \"\", \"\")"
        )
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

impl PanelQuery {
    /// The fixed query of `panel`.
    ///
    /// Counters are read through `rate`/`increase`, which absorb resets;
    /// histograms aggregate buckets by `le` before the quantile; capacity and
    /// usage are reported per replica so a ratio only ever compares matching
    /// replicas.
    const fn of(panel: MetricPanel) -> Self {
        use MetricPanel as P;
        use MetricUnit as U;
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
                quantiles!("wyrd_verification_run_duration_seconds"),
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
                quantiles!("bifrost_gate_request_duration_seconds"),
                &["quantile"],
            ),
            P::BifrostPublication => (
                U::Seconds,
                quantiles!("bifrost_scribe_persistence_publication_seconds"),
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
                quantiles!("wyrd_gateway_request_duration_seconds"),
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
    /// The panel.
    panel: MetricPanel,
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
                panel: read.panel,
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
    cache: Mutex<HashMap<Window, (Instant, Arc<PanelSeries>)>>,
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
    /// caller, concurrently and in request order.
    ///
    /// # Errors
    /// Returns a validation error for a bad window or panel list. Backend
    /// failures do not fail the request: each becomes its panel's problem.
    pub(crate) async fn query(
        &self,
        request: &MetricsQueryRequest,
    ) -> Result<MetricsQueryResponse, WyrdError> {
        let now = Utc::now();
        let windows = Window::of(request, now)?;
        let deadline = tokio::time::Instant::now() + METRICS_DEADLINE;
        let outcomes = futures_util::future::join_all(
            windows.iter().map(|window| self.panel(window, deadline)),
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
            panels: windows
                .into_iter()
                .zip(outcomes)
                .map(|(window, outcome)| PanelAnswer {
                    panel: window.panel,
                    replica: window.replica,
                    outcome: match outcome {
                        Ok(series) => PanelOutcome::Series(Arc::unwrap_or_clone(series)),
                        Err(error) => PanelOutcome::Problem(error.problem()),
                    },
                })
                .collect(),
        })
    }

    /// Answer one panel `window` from the cache or one backend call made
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
    ) -> Result<Arc<PanelSeries>, WyrdError> {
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
        let panel = PanelQuery::of(window.panel);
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
        let response = Arc::new(closed(&panel, window, answer)?);
        self.remember(window.clone(), Arc::clone(&response));
        Ok(response)
    }

    /// A fresh cached answer of `window`.
    fn cached(&self, window: &Window) -> Option<Arc<PanelSeries>> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache
            .get(window)
            .filter(|(at, _)| at.elapsed() < METRICS_CACHE_TTL)
            .map(|(_, response)| Arc::clone(response))
    }

    /// Cache `response` for `window`, dropping expired answers first.
    fn remember(&self, window: Window, response: Arc<PanelSeries>) {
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

/// Close `matrix` to `panel`'s dimensions and the response bounds.
///
/// Labels outside the panel's keys are discarded; a series whose kept label
/// value is outside the bounded vocabulary is discarded whole. Series past
/// [`METRICS_MAX_SERIES`] are cut and reported as truncated. Values that do
/// not parse as finite numbers are omitted rather than replaced, so a gap
/// stays a gap.
///
/// # Errors
/// Returns the unavailable error when a series has more points than the
/// window can hold, which only a misbehaving backend sends.
fn closed(panel: &PanelQuery, window: &Window, matrix: Matrix) -> Result<PanelSeries, WyrdError> {
    let points_cap = usize::try_from(METRICS_MAX_POINTS).unwrap_or(usize::MAX);
    let mut series = Vec::new();
    let mut truncated = false;
    let mut latest: Option<i64> = None;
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
        if series.len() == METRICS_MAX_SERIES {
            truncated = true;
            break;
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
        latest = latest.max(points.last().map(|point| point.t));
        series.push(MetricSeries { labels, points });
    }
    let latest_sample = latest.and_then(|t| DateTime::from_timestamp(t, 0));
    // The newest point a current view can carry is at its aligned end, so a
    // point over a minute before that end is stale at any step.
    let freshness = match latest_sample {
        None => Freshness::NoData,
        Some(at)
            if window.current && window.to - at > TimeDelta::seconds(METRICS_STALE_SECONDS) =>
        {
            Freshness::Stale
        }
        Some(_) => Freshness::Live,
    };
    Ok(PanelSeries {
        unit: panel.unit,
        freshness,
        latest_sample,
        series,
        truncated,
    })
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
            let query = super::PanelQuery::of(panel);
            for replica in [None, Some("wyrd-0")] {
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
}
