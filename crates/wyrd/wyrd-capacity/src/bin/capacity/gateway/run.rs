//! Gateway L1 `overhead`: closed-loop calls through the real server, and
//! what every gateway window measures.
//!
//! Every repetition of a step is N closed-loop clients, each on its own
//! keep-alive connection and key, sending the next call as soon as the last
//! one is validated, for the window the lifecycle asks, each labelled with
//! its case and phase. Work, seconds, and CPU stop at the window's end;
//! calls then in flight drain into the cohort and count late, and a
//! separate drain then waits for every capture and outbox write before the
//! final correctness scrape, so neither warmup work nor post-answer work is
//! misattributed. Every call sends its own body and must get its own answer;
//! after the last drain each answered call, warmup's included, is read back
//! by request id ([`reconcile`]). The server's per-call timings land in its benchmark histograms, read as a
//! [`Population`] between two snapshots; overhead is each call's elapsed
//! time less the union of its own provider waits, before any percentile. The
//! warmup runs the same calls and discards their times, but a call it got
//! wrong fails the case; each repetition starts from the settled server the
//! previous one left.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use wyrd_capacity::release_server::PEAK_SAMPLE_INTERVAL_MS;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;
use wyrd_benchmark::Distribution;
use wyrd_capacity::capacity::{Expected, NANOS_PER_MS, Population, Usage, Window, release_binary};
use wyrd_capacity::experiment::{
    Arrivals, ExperimentError, Lateness, Phase, Reading, Repetition, Step, Workload,
};
use wyrd_capacity::gateway_upstream::{FIXTURE_ROOT, PacedUpstream, Pacing};
use wyrd_capacity::release_server::{LocalServer, Metrics};
use wyrd_client::transport::trace::with_benchmark_labels;

use crate::gateway::reconcile::{Owed, reconcile};
use crate::gateway::schedule::{Driven, MISS_AFTER, Schedule, open_loop};
use crate::gateway::workload::{
    ATTEMPT_ROOT, CALL_ROOT, Caller, CapturePolicy, HEAD_ROOT, Outcome, PREFIXES, Shape, Template,
    Tenant, Timed, call, http, marker,
};
use crate::gateway::{
    CLIENTS, Case, LARGE_BYTES, PROCESS, Result, SMALL_BYTES, STREAM_CHUNKS, shutdown,
};
use crate::verification::run::{READBACK_MARGIN, published};

/// How long in-flight calls, captures, and outbox writes may take to settle
/// once arrivals stop.
pub const DRAIN_LIMIT: Duration = Duration::from_secs(60);

/// How often a drain reads the benchmark snapshot again.
const POLL: Duration = Duration::from_millis(100);

/// How often a measured window reads the pending outbox items.
const BACKLOG_EVERY: Duration = Duration::from_secs(1);

/// The server timing of a buffered call: arrival until its answer handoff.
pub const BUFFERED: &str = "gateway.buffered";

/// The server timing of a stream's head: arrival until it is handed to the
/// response body.
pub const STREAM_HEAD: &str = "gateway.stream.head";

/// The server timing of a stream's end: arrival until its consumer took the
/// final frame.
pub const STREAM_END: &str = "gateway.stream.end";

/// The outcome of every judged gateway timing.
pub const SUCCEEDED: &str = "succeeded";

/// The server's Gateway phase histogram.
pub const PHASE_SECONDS: &str = "wyrd_gateway_phase_duration_seconds";

/// The server's Gateway receipt-to-task-start histogram.
pub const QUEUE_DELAY_SECONDS: &str = "wyrd_gateway_queue_delay_seconds";

/// The server's benchmark-only Gateway controlled-wait histogram.
pub const WAIT_SECONDS: &str = "wyrd_gateway_wait_seconds";

/// Every controlled wait a governed call records once while benchmarking.
pub const WAITS: [&str; 8] = [
    "dispatch",
    "provider_headers",
    "provider_body",
    "resume",
    "admission",
    "pressure",
    "execute",
    "settle",
];

/// The driver roots a Gateway window diagnoses, each with whether it
/// excludes waits and its components; the streamed head, last, only for a
/// stream.
pub const DRIVER_ROOTS: [(&str, bool, &[&str]); 4] = [
    (CALL_ROOT, false, &["send", "body", "decode"]),
    (ATTEMPT_ROOT, false, &[]),
    (FIXTURE_ROOT, true, &["parse", "answer"]),
    (HEAD_ROOT, false, &[]),
];

/// The server's outbox batch write histogram.
pub const OUTBOX_WRITE_SECONDS: &str = "outbox_write_seconds";

/// The server's benchmark-only Scribe outbox write-stage histogram.
pub const OUTBOX_STAGE_SECONDS: &str = "wyrd_scribe_outbox_stage_seconds";

/// Every Scribe outbox write stage the server times while benchmarking: per
/// write `frames`, per chunk the rest.
pub const OUTBOX_STAGES: [&str; 5] = ["frames", "permit", "encode_queue", "encode", "submit"];

/// Every Gateway call phase in request order, each recorded once per call
/// by a successful call without retries; `relay` only by a stream.
pub const PHASES: [&str; 11] = [
    "authenticate",
    "parse",
    "snapshot",
    "authorize",
    "route",
    "admit",
    "credential",
    "translate",
    "account",
    "relay",
    "capture",
];

/// The server timings each call records, its answer handoff first.
#[must_use]
pub const fn boundaries(stream: bool) -> &'static [&'static str] {
    if stream {
        &[STREAM_HEAD, STREAM_END]
    } else {
        &[BUFFERED]
    }
}

/// Client samples of one window, microseconds from just before each send.
#[derive(Debug, Default, Clone)]
pub struct Samples {
    /// Calls sent in the window, whatever their outcome.
    pub arrivals: u64,
    /// Validated answers: until the complete answer (a stream's EOF).
    pub completion_us: Vec<u64>,
    /// Validated streams: until the first complete data event.
    pub first_event_us: Vec<u64>,
    /// Calls that did not end validated, by outcome.
    pub errors: BTreeMap<String, u64>,
    /// Validated answers that ended at or after the admission stop; still
    /// in `completion_us`.
    pub late: u64,
    /// The request id and sequence of each validated answer.
    pub answered: Vec<(Uuid, u32)>,
    /// What the scheduler did with a paced window's arrivals.
    pub offered: Option<Driven>,
}

impl Samples {
    /// Records call `sequence`, late when it was validated at or after
    /// `stop`. An answer without a request id is an error too, because its
    /// record could not be read back.
    pub fn record(&mut self, sequence: u32, timed: &Timed, stop: Instant) {
        self.arrivals += 1;
        let since = |at: Instant| micros(at.saturating_duration_since(timed.sent));
        match &timed.outcome {
            Outcome::Answered => {
                self.completion_us.push(since(timed.done));
                self.late += u64::from(timed.done >= stop);
                if let Some(first) = timed.events.first() {
                    self.first_event_us.push(since(*first));
                }
                match timed.request {
                    Some(request) => self.answered.push((request, sequence)),
                    None => *self.errors.entry("unidentified".to_owned()).or_default() += 1,
                }
            }
            other => *self.errors.entry(outcome_key(other)).or_default() += 1,
        }
    }

    /// Folds another client's samples into these.
    fn merge(&mut self, other: Self) {
        self.arrivals += other.arrivals;
        self.late += other.late;
        self.completion_us.extend(other.completion_us);
        self.first_event_us.extend(other.first_event_us);
        self.answered.extend(other.answered);
        for (key, count) in other.errors {
            *self.errors.entry(key).or_default() += count;
        }
    }

    /// The paced window's arrivals, which invalidate it when one was missed
    /// or capped or its sends ran late; `None` for closed-loop clients.
    fn arrivals(&self) -> Option<Arrivals> {
        self.offered.as_ref().map(|driven| Arrivals {
            scheduled: driven.scheduled,
            sent: driven.sent,
            completed: self.completion_us.len() as u64,
            missed: driven.missed,
            capped: Some(driven.capped),
            lateness_p99_us: Reading::percentile(&driven.lateness_us, 0.99, 1.0).value,
        })
    }

    /// Calls that did not end validated.
    #[must_use]
    pub fn error_count(&self) -> u64 {
        self.errors.values().sum()
    }
}

/// The bounded error key of a call outcome: the refusal code, `timed_out`,
/// or the failure's class before any detail.
#[must_use]
pub fn outcome_key(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Answered => "answered".to_owned(),
        Outcome::Refused(code) => code.clone(),
        Outcome::TimedOut => "timed_out".to_owned(),
        Outcome::Failed(reason) => reason.split(':').next().unwrap_or(reason).to_owned(),
    }
}

/// Integrity counters between two scrapes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Integrity {
    /// Events every outbox counted lost, for every reason.
    pub lost: f64,
    /// The part of `lost` shed at an outbox's unreserved staging limit.
    pub shed: f64,
    /// Items the Scribe outbox wrote.
    pub written_items: f64,
    /// Captures staged.
    pub staged: f64,
    /// Captures dropped before staging, any reason.
    pub dropped: f64,
    /// Successful Scribe outbox writes, proving the writer ran.
    pub written: f64,
    /// Whether a counter went backwards, so no delta is evidence.
    pub reset: bool,
}

impl Integrity {
    /// The integrity counters `after` added to `before`.
    #[must_use]
    pub fn between(before: &Metrics, after: &Metrics) -> Self {
        let delta =
            |family: &str, labels: &[&str]| after.sum(family, labels) - before.sum(family, labels);
        let staged = delta("wyrd_gateway_capture_total", &["outcome=\"staged\""]);
        let total = delta("wyrd_gateway_capture_total", &[]);
        let lost = delta("outbox_events_lost_total", &[]);
        let shed = delta("outbox_events_lost_total", &["reason=\"shed\""]);
        let written = delta("outbox_write_seconds_count", &["outbox=\"scribe\""]);
        let written_items = delta("outbox_items_written_total", &["outbox=\"scribe\""]);
        let counters = [lost, shed, staged, total, written, written_items];
        Self {
            lost,
            shed,
            written_items,
            staged,
            dropped: total - staged,
            written,
            reset: counters.iter().any(|value| *value < 0.0)
                || !counters.iter().all(|value| value.is_finite()),
        }
    }

    /// Items lost for any reason but accounted shedding.
    #[must_use]
    pub fn unshed_loss(&self) -> f64 {
        self.lost - self.shed
    }

    /// The fraction of items handed to the outbox that were shed: shed
    /// items over written and lost ones, or zero when nothing was handed
    /// over.
    #[must_use]
    pub fn shed_fraction(&self) -> f64 {
        let handed = self.written_items + self.lost;
        if handed > 0.0 {
            self.shed / handed
        } else {
            0.0
        }
    }

    /// Why these counters cannot prove capture staged work and the Scribe
    /// writer ran for it, or `None` when they can; every case captures, so
    /// a window that staged nothing measured no capture.
    #[must_use]
    pub fn unwritten(&self) -> Option<String> {
        if self.reset {
            None
        } else if self.staged <= 0.0 {
            Some("no capture was staged in the window".to_owned())
        } else {
            (self.written <= 0.0).then(|| {
                format!(
                    "{} captures were staged but no Scribe outbox write completed",
                    self.staged
                )
            })
        }
    }
}

/// Items and accounted bytes the Scribe outbox wrote during a traffic
/// window.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Durable {
    /// Items written.
    pub items: f64,
    /// Accounted bytes written.
    pub bytes: f64,
}

impl Durable {
    /// What the Scribe outbox wrote between `before` and `after`.
    #[must_use]
    pub fn between(before: &Metrics, after: &Metrics) -> Self {
        let delta = |family: &str| {
            after.sum(family, &["outbox=\"scribe\""]) - before.sum(family, &["outbox=\"scribe\""])
        };
        Self {
            items: delta("outbox_items_written_total"),
            bytes: delta("outbox_bytes_written_total"),
        }
    }
}

/// What settling after arrivals stopped found.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Drain {
    /// Seconds from the admission stop until the last read answered, the
    /// calls then in flight included.
    pub seconds: f64,
    /// Active calls plus pending outbox items that read found: positive
    /// only when [`DRAIN_LIMIT`] passed first.
    pub remaining: f64,
}

impl Drain {
    /// Whether everything settled within [`DRAIN_LIMIT`] of the admission
    /// stop; a read finding nothing left after it proves no such thing.
    #[must_use]
    pub fn settled(&self) -> bool {
        self.remaining <= 0.0 && self.seconds <= DRAIN_LIMIT.as_secs_f64()
    }
}

/// Waits until no gateway call is active and every outbox is empty, or
/// [`DRAIN_LIMIT`] passes since `stop`, when arrivals stopped.
///
/// # Errors
///
/// Returns scrape failures.
pub async fn settle(server: &LocalServer, stop: Instant) -> Result<Drain> {
    drain_since(stop.into(), || async {
        let metrics = server.metrics().await?;
        Ok(metrics.sum("wyrd_gateway_active_calls", &[]) + metrics.sum("outbox_pending", &[]))
    })
    .await
}

/// Reads `outstanding` every [`POLL`] until it finds nothing or
/// [`DRAIN_LIMIT`] passed since `stop`.
///
/// # Errors
///
/// Returns a failed read.
async fn drain_since<F, Fut>(stop: tokio::time::Instant, mut outstanding: F) -> Result<Drain>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<f64>>,
{
    loop {
        let busy = outstanding().await?;
        let elapsed = stop.elapsed();
        if busy <= 0.0 || elapsed >= DRAIN_LIMIT {
            return Ok(Drain {
                seconds: elapsed.as_secs_f64(),
                remaining: busy.max(0.0),
            });
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Microseconds in `elapsed`.
#[must_use]
pub fn micros(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

/// What one L1 repetition observed, before it becomes a [`Repetition`].
#[derive(Debug, Clone, Default)]
pub struct Observed {
    /// Whether its calls streamed.
    pub stream: bool,
    /// Client samples.
    pub samples: Samples,
    /// Server and driver usage over the traffic window alone.
    pub usage: Usage,
    /// The server timings of every call the window sent.
    pub population: Population,
    /// The window's case and phase labels.
    pub cohort: (&'static str, &'static str),
    /// The driver's own observations of the window's calls and fixture
    /// answers, once collected.
    pub driver: Option<Population>,
    /// Integrity counters from the baseline to the post-drain scrape.
    pub integrity: Integrity,
    /// What the Scribe outbox wrote during the traffic window alone.
    pub durable: Durable,
    /// The drain after arrivals stopped.
    pub drain: Drain,
    /// The most outbox items seen pending in the window.
    pub backlog_peak: f64,
}

impl Observed {
    /// The repetition's readings by declared metric id. Every reading is a
    /// measurement or carries why it is missing or inapplicable; a reset
    /// counter leaves the capture readings missing, so their criteria are
    /// INVALID rather than a favorable zero.
    #[must_use]
    pub fn repetition(&self) -> Repetition {
        let usage = &self.usage;
        let samples = &self.samples;
        let integrity = &self.integrity;
        let mut repetition = Repetition {
            seconds: usage.seconds,
            processes: vec![PROCESS.to_owned()],
            server_cpu_seconds: usage.server_cpu_seconds,
            peak_memory_bytes: usage.peak_memory_bytes,
            opening_memory_bytes: usage.opening_memory_bytes,
            memory_interval_ms: PEAK_SAMPLE_INTERVAL_MS,
            driver_cpu_seconds: usage.driver_cpu_seconds,
            arrivals: samples.arrivals(),
            ..Repetition::default()
        };
        repetition.set(
            "requests",
            Reading::count(samples.completion_us.len() as u64 - samples.late),
        );
        repetition.set("late_requests", Reading::count(samples.late));
        repetition.set("drain_seconds", Reading::exact(usage.drain_seconds));
        repetition.set("arrivals", Reading::count(samples.arrivals));
        repetition.set("errors", Reading::count(samples.error_count()));
        for (id, q) in [
            ("client_p50_ms", 0.5),
            ("client_p95_ms", 0.95),
            ("client_p99_ms", 0.99),
        ] {
            repetition.set(id, Reading::percentile(&samples.completion_us, q, 1e3));
        }
        let population = &self.population;
        population.validate(&mut repetition, "measured");
        if let Some(driver) = &self.driver {
            driver.validate(&mut repetition, "measured");
        }
        let answer = boundaries(self.stream)[0];
        population.percentiles(
            &mut repetition,
            answer,
            SUCCEEDED,
            false,
            &[("p50_ms", 0.5), ("p95_ms", 0.95), ("p99_ms", 0.99)],
        );
        population.percentiles(
            &mut repetition,
            answer,
            SUCCEEDED,
            true,
            &[("overhead_p50_ms", 0.5), ("overhead_p99_ms", 0.99)],
        );
        repetition.set(
            "upstream_p99_ms",
            population.excluded(answer, SUCCEEDED).map_or_else(
                || Reading::missing("no succeeded call has a provider wait"),
                |upstream| Reading::quantile(&upstream, 0.99, NANOS_PER_MS),
            ),
        );
        let failures: u64 = boundaries(self.stream)
            .iter()
            .map(|boundary| population.others(boundary, SUCCEEDED))
            .sum();
        repetition.set("server_failures", Reading::count(failures));
        if self.stream {
            population.percentiles(
                &mut repetition,
                STREAM_END,
                SUCCEEDED,
                true,
                &[("overhead_end_p50_ms", 0.5), ("overhead_end_p99_ms", 0.99)],
            );
            repetition.set(
                "first_event_p99_ms",
                Reading::percentile(&samples.first_event_us, 0.99, 1e3),
            );
        } else {
            for metric in ["overhead_end_p50_ms", "overhead_end_p99_ms"] {
                repetition.set(
                    metric,
                    Reading::missing("inapplicable: a buffered call has no final stream frame"),
                );
            }
            repetition.set(
                "first_event_p99_ms",
                Reading::missing("inapplicable: a buffered call has no stream events"),
            );
        }
        let capture = |value: f64| {
            if integrity.reset {
                Reading::missing("a capture or outbox counter reset during the window")
            } else {
                Reading::exact(value)
            }
        };
        repetition.set("capture_staged", capture(integrity.staged));
        repetition.set(
            "capture_unstaged",
            capture((integrity.staged - samples.arrivals as f64).abs()),
        );
        repetition.set("capture_dropped", capture(integrity.dropped));
        repetition.set("capture_lost", capture(integrity.unshed_loss()));
        repetition.set("capture_shed", capture(integrity.shed));
        repetition.set(
            "capture_bytes",
            if integrity.reset || self.durable.bytes < 0.0 {
                Reading::missing("an outbox counter reset during the window")
            } else {
                Reading::exact(self.durable.bytes)
            },
        );
        self.diagnose(&mut repetition);
        repetition.set("backlog_peak", Reading::exact(self.backlog_peak));
        repetition.set("drain_s", Reading::exact(self.drain.seconds));
        repetition.set("undrained", Reading::exact(self.drain.remaining));
        if !samples.errors.is_empty() {
            repetition
                .observations
                .push(format!("errors by outcome: {:?}", samples.errors));
        }
        if samples.arrivals == 0 {
            repetition
                .invalid
                .push("no call was sent in the window".to_owned());
        }
        if let Some(driven) = &samples.offered {
            match Lateness::of_micros(&driven.lateness_us) {
                Ok(lateness) => repetition.lateness = Some(lateness),
                Err(error) => repetition.invalid.push(format!("send lateness: {error}")),
            }
        }
        repetition.invalid.extend(integrity.unwritten());
        if integrity.shed > 0.0 && !integrity.reset {
            let seconds = usage.seconds.max(f64::EPSILON);
            repetition.observations.push(format!(
                "capture saturated: {} items shed at the outbox limit ({:.1}% of outbox items); durable capture {:.0} items/s, {:.1} MiB/s",
                integrity.shed,
                integrity.shed_fraction() * 100.0,
                self.durable.items / seconds,
                self.durable.bytes / seconds / 1_048_576.0,
            ));
        }
        repetition
    }
}

impl Observed {
    /// Sets the repetition's diagnostic readings from the window's server
    /// histograms: each Gateway phase, the queue delay, the answer handoff's
    /// elapsed, provider, and residual distributions, and the Scribe
    /// outbox's batch writes. Each keeps its own population; an absent
    /// required one is invalid evidence, never zero. In a window without
    /// errors every call succeeded once, so each phase a call records once
    /// must have one observation per answered call, late ones included.
    fn diagnose(&self, repetition: &mut Repetition) {
        let population = &self.population;
        let answered = self.samples.completion_us.len() as u64;
        let reconcile = self.samples.error_count() == 0;
        for phase in PHASES {
            let observation = format!("phase.{phase}");
            if phase == "relay" && !self.stream {
                repetition.inapplicable(&observation, "a buffered call relays no stream");
                continue;
            }
            let distribution = population.histogram(PHASE_SECONDS, &[("phase", phase)]);
            if let Ok(recorded) = distribution.as_ref().map(Distribution::len)
                && reconcile
                && recorded != answered
            {
                repetition.invalid.push(format!(
                    "diagnostic `{observation}` recorded {recorded} observations for {answered} answered calls"
                ));
            }
            repetition.diagnose(&observation, distribution, true);
        }
        let queue = population.histogram(QUEUE_DELAY_SECONDS, &[]);
        repetition.diagnose("queue_delay", queue, true);
        let answer = boundaries(self.stream)[0];
        let missing = || format!("no `{answer}` timing observation has outcome `{SUCCEEDED}`");
        let elapsed = population.elapsed(answer, SUCCEEDED).ok_or_else(missing);
        repetition.diagnose("server_elapsed", elapsed, true);
        let provider = population.excluded(answer, SUCCEEDED).ok_or_else(missing);
        repetition.diagnose("provider_excluded", provider, true);
        let residual = population.residuals(answer, SUCCEEDED);
        repetition.diagnose("residual", residual, true);
        let writes = population.histogram(OUTBOX_WRITE_SECONDS, &[("outbox", "scribe")]);
        repetition.diagnose("outbox_write.scribe", writes, true);
        for stage in OUTBOX_STAGES {
            let distribution = population.histogram(OUTBOX_STAGE_SECONDS, &[("stage", stage)]);
            repetition.diagnose(&format!("outbox_stage.{stage}"), distribution, true);
        }
        for wait in WAITS {
            let observation = format!("wait.{wait}");
            let distribution = population.histogram(WAIT_SECONDS, &[("wait", wait)]);
            repetition.diagnose(&observation, distribution, true);
        }
        if let Some(driver) = &self.driver {
            let roots = if self.stream {
                &DRIVER_ROOTS[..]
            } else {
                &DRIVER_ROOTS[..DRIVER_ROOTS.len() - 1]
            };
            driver.diagnose_roots(
                repetition,
                self.cohort,
                roots,
                reconcile.then_some(answered),
            );
        }
    }
}

/// The L1 workload: one server, one tenant holding a key per client, and
/// the instant upstream.
pub struct Overhead {
    /// The server, once prepared.
    server: Option<LocalServer>,
    /// The instant upstreams, once prepared; held so they keep answering.
    upstream: Option<[PacedUpstream; 2]>,
    /// The provisioned tenant, once prepared.
    tenant: Option<Tenant>,
    /// The capture policy the tenant has now.
    policy: Option<CapturePolicy>,
    /// Where the server log is copied when it stops.
    log: PathBuf,
    /// The open-loop rate every window offers instead of closed-loop
    /// clients, requests/s, or `None` for the closed-loop default.
    pace: Option<f64>,
    /// Calls sent so far, warmup included; each takes the next sequence.
    sequence: Arc<AtomicU32>,
    /// Every answered call whose record is still to be read back.
    owed: Vec<Owed>,
}

impl Overhead {
    /// An unprepared workload that will copy the server log to `log`,
    /// offering `pace` requests/s open loop when one is given.
    #[must_use]
    pub fn new(log: PathBuf, pace: Option<f64>) -> Self {
        Self {
            server: None,
            upstream: None,
            tenant: None,
            policy: None,
            log,
            pace,
            sequence: Arc::default(),
            owed: Vec::new(),
        }
    }

    /// Starts the release server with one tenant, the instant upstream, and
    /// a key per client of the largest step.
    ///
    /// # Errors
    ///
    /// Returns a server, upstream, or provisioning failure.
    async fn start(&mut self) -> Result<()> {
        let binary = release_binary()?;
        let server = LocalServer::start(
            &binary,
            &["bench"],
            &[("WYRD_METRICS_BENCHMARK_SNAPSHOT", "1")],
        )
        .await?;
        let [setup] = server.tenants() else {
            return Err("setup provisioned one tenant".into());
        };
        let [small, large] = upstreams().await?;
        let (small_uri, large_uri) = (small.uri(), large.uri());
        let bases = PREFIXES.map(|prefix| {
            if prefix == Case::Buffered64KibCapturePayload.prefix() {
                large_uri.as_str()
            } else {
                small_uri.as_str()
            }
        });
        let keys = CLIENTS.iter().copied().max().unwrap_or(1);
        self.tenant = Some(Tenant::provision(setup, bases, keys).await?);
        self.upstream = Some([small, large]);
        self.server = Some(server);
        Ok(())
    }

    /// Runs `phase` of `step` for `window`.
    ///
    /// # Errors
    ///
    /// Returns an undeclared step, a capture policy, scrape, or client
    /// failure, or a warmup that got a call wrong or did not drain.
    async fn step(&mut self, step: &Step, phase: Phase, window: Duration) -> Result<Repetition> {
        let case = step
            .text("case")
            .and_then(Case::named)
            .ok_or_else(|| format!("step `{}` declares no known case", step.id))?;
        let clients = step
            .number("clients")
            .and_then(|clients| usize::try_from(clients).ok())
            .ok_or_else(|| format!("step `{}` declares no client count", step.id))?;
        let (Some(server), Some(tenant)) = (&self.server, &self.tenant) else {
            return Err("the workload was not prepared".into());
        };
        if clients > tenant.keys.len() {
            return Err(format!("{clients} clients need as many keys").into());
        }
        if self.policy != Some(case.capture()) {
            tenant.capture(case.capture()).await?;
            self.policy = Some(case.capture());
        }
        let shape = case.shape();
        let labels = (case.id(), phase.label());
        let traffic = Arc::new(Traffic {
            body: shape.template()?,
            shape: shape.clone(),
            labels,
            sequence: Arc::clone(&self.sequence),
        });
        let warmup = phase == Phase::Warmup;
        let owe = |(request, sequence): &(Uuid, u32)| Owed {
            request: *request,
            sequence: *sequence,
            case,
            warmup,
        };
        if warmup {
            let stop = Instant::now() + window;
            let samples = drive(tenant, &traffic, clients, self.pace, stop).await?;
            self.owed.extend(samples.answered.iter().map(owe));
            let drain = settle(server, stop).await?;
            warmed(&samples, drain)?;
            return Ok(Repetition::default());
        }
        let before = server.timings().await?;
        let driver_before = wyrd_benchmark::snapshot();
        let (open, baseline) = Window::open(server).await?;
        let stop = Instant::now() + window;
        let ((samples, peak), usage, stopped) = open
            .measure(server, stop, async {
                tokio::join!(
                    drive(tenant, &traffic, clients, self.pace, stop),
                    backlog_peak(server, stop)
                )
            })
            .await?;
        let samples = samples?;
        let backlog_peak = peak?.max(stopped.sum("outbox_pending", &[]));
        self.owed.extend(samples.answered.iter().map(owe));
        let drain = settle(server, stop).await?;
        let last = server.metrics().await?;
        let settled = settled(server, &last);
        let expected: Vec<Expected<'_>> = boundaries(shape.stream)
            .iter()
            .map(|boundary| Expected {
                boundary,
                outcome: SUCCEEDED,
                case: labels.0,
                phase: labels.1,
                count: samples.completion_us.len() as u64,
            })
            .collect();
        let population = Population::collect(server, &before, &expected).await;
        let answered = samples.completion_us.len() as u64;
        let mut roots = vec![CALL_ROOT, ATTEMPT_ROOT];
        roots.extend(shape.stream.then_some(HEAD_ROOT));
        roots.extend((samples.error_count() == 0).then_some(FIXTURE_ROOT));
        let owed: Vec<Expected<'_>> = roots
            .into_iter()
            .map(|boundary| Expected {
                boundary,
                outcome: wyrd_benchmark::SUCCESS,
                case: labels.0,
                phase: labels.1,
                count: answered,
            })
            .collect();
        let driver = Population::collect_driver(&driver_before, &owed).await;
        let observed = Observed {
            stream: shape.stream,
            cohort: labels,
            driver: Some(driver),
            samples,
            usage,
            population,
            integrity: Integrity::between(&baseline, &last),
            durable: Durable::between(&baseline, &stopped),
            drain,
            backlog_peak,
        };
        let mut repetition = observed.repetition();
        repetition.observations.push(settled);
        Ok(repetition)
    }
}

/// Passes a warmup whose own work was right; its times are never judged, and
/// an arrival a paced one could not send is no failure.
///
/// # Errors
///
/// Returns the calls that did not end validated, or what was left undrained
/// and how long the drain took.
fn warmed(samples: &Samples, drain: Drain) -> Result<()> {
    if samples.error_count() > 0 || !drain.settled() {
        return Err(format!(
            "the warmup's own work was wrong: errors {:?}, {} items undrained after {:.1}s",
            samples.errors, drain.remaining, drain.seconds
        )
        .into());
    }
    Ok(())
}

/// The most outbox items pending at any [`BACKLOG_EVERY`] read before `stop`.
///
/// # Errors
///
/// Returns a scrape failure.
async fn backlog_peak(server: &LocalServer, stop: Instant) -> Result<f64> {
    let mut peak = 0.0_f64;
    while Instant::now() + BACKLOG_EVERY < stop {
        tokio::time::sleep(BACKLOG_EVERY).await;
        peak = peak.max(server.metrics().await?.sum("outbox_pending", &[]));
    }
    Ok(peak)
}

/// What the server still holds once a window drained: its resident memory
/// and the governed memory each Bifrost owner reports in `metrics`, MiB.
fn settled(server: &LocalServer, metrics: &Metrics) -> String {
    let mib = |bytes: f64| bytes / 1_048_576.0;
    let resident = server.resident_memory().map_or_else(
        || "unread".to_owned(),
        |bytes| format!("{:.0}", mib(bytes as f64)),
    );
    let owners = [
        "governed_used",
        "scribe_used",
        "oracle_used",
        "forge_used",
        "transport_used",
    ]
    .map(|kind| {
        let label = format!("kind=\"{kind}\"");
        format!(
            "{kind} {:.0}",
            mib(metrics.sum("bifrost_resource_memory_bytes", &[&label]))
        )
    })
    .join(", ");
    format!("post-drain MiB: resident {resident}, {owners}")
}

#[async_trait]
impl Workload for Overhead {
    /// Starts the server, upstream, and tenant.
    ///
    /// # Errors
    ///
    /// Returns a server, upstream, or provisioning failure.
    async fn prepare(&mut self) -> std::result::Result<(), ExperimentError> {
        self.start().await.map_err(ExperimentError::workload)
    }

    /// Reads back every answered call ([`reconcile`]) within `left` and adds
    /// what it found as `reconciliation` to the server's outstanding
    /// publication and maintenance work ([`LocalServer::outstanding`]); none
    /// before the server started. Once the readback holds, it publishes the
    /// memtables, still within `left`, so the stop that follows does not
    /// depend on flushing a whole case inside the server's shutdown budget.
    ///
    /// # Errors
    ///
    /// Returns a workload error naming the counts when any answered call was
    /// not retained exactly once with the right bodies, an unanswered one
    /// was, or time ran out first; and a failed metrics read or publication.
    async fn outstanding(
        &mut self,
        left: Duration,
    ) -> std::result::Result<Option<serde_json::Value>, ExperimentError> {
        let deadline = tokio::time::Instant::now() + left.saturating_sub(READBACK_MARGIN);
        let (Some(server), Some(tenant)) = (&self.server, &self.tenant) else {
            return Ok(None);
        };
        let owed = std::mem::take(&mut self.owed);
        let found = if owed.is_empty() {
            None
        } else {
            Some(
                reconcile(tenant.reader(), owed, deadline)
                    .await
                    .map_err(ExperimentError::workload)?,
            )
        };
        let mut outstanding = server
            .outstanding()
            .await
            .map_err(ExperimentError::workload)?;
        if let Some(found) = found {
            outstanding["reconciliation"] = json!(found);
            if !found.holds() {
                return Err(ExperimentError::workload(format!(
                    "the readback does not hold: {outstanding}"
                )));
            }
            let publishing = Instant::now();
            published(|| server.publish_scribe(), deadline)
                .await
                .map_err(ExperimentError::workload)?;
            outstanding["publication_seconds"] = json!(publishing.elapsed().as_secs_f64());
        }
        Ok(Some(outstanding))
    }

    /// The server's PID while it runs.
    fn processes(&self) -> Vec<u32> {
        self.server.iter().filter_map(LocalServer::pid).collect()
    }

    fn heap_profile_url(&self) -> Option<String> {
        self.server.as_ref().map(LocalServer::heap_profile_url)
    }

    /// Runs `phase` of `step` for `window`.
    ///
    /// # Errors
    ///
    /// Returns an undeclared step, a capture policy, scrape, or client
    /// failure.
    async fn measure(
        &mut self,
        step: &Step,
        phase: Phase,
        window: Duration,
    ) -> std::result::Result<Repetition, ExperimentError> {
        self.step(step, phase, window)
            .await
            .map_err(ExperimentError::workload)
    }

    /// Settles and stops the server loss-free.
    ///
    /// # Errors
    ///
    /// Returns every reason the stop was not loss-free.
    async fn finish(&mut self) -> std::result::Result<(), ExperimentError> {
        let Some(server) = self.server.take() else {
            return Ok(());
        };
        shutdown(server, &self.log)
            .await
            .map_err(ExperimentError::workload)
    }
}

/// The calls of one window: what each sends and how it is labelled.
struct Traffic {
    /// What each call asks for and expects back.
    shape: Shape,
    /// The request body around each call's marker.
    body: Template,
    /// The case and phase every call declares.
    labels: (&'static str, &'static str),
    /// The next call's sequence, shared by every window.
    sequence: Arc<AtomicU32>,
}

impl Traffic {
    /// Sends the next call as `caller` with a body no other call has, and
    /// returns its sequence and timings.
    async fn call(&self, caller: &Caller) -> (u32, Timed) {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let marker = marker(sequence);
        let sent = call(caller, &self.shape, self.body.fill(&marker), Some(&marker));
        (
            sequence,
            with_benchmark_labels(self.labels.0, self.labels.1, sent).await,
        )
    }
}

/// Runs `clients` closed-loop clients of `tenant`, each with its own
/// connection and key, making `traffic`'s calls admitted until `stop`; a call
/// validated at or after `stop` is late. With a `pace`, the same lanes
/// instead carry arrivals offered open loop at that rate (see [`paced`]).
///
/// # Errors
///
/// Returns the HTTP client build failure.
async fn drive(
    tenant: &Tenant,
    traffic: &Arc<Traffic>,
    clients: usize,
    pace: Option<f64>,
    stop: Instant,
) -> Result<Samples> {
    let callers = tenant
        .keys
        .iter()
        .take(clients)
        .map(|key| Caller::new(http()?, key))
        .collect::<Result<Vec<_>>>()?;
    if let Some(rate) = pace {
        return Ok(paced(callers, traffic, rate, stop).await);
    }
    let mut tasks = JoinSet::new();
    for caller in callers {
        let traffic = Arc::clone(traffic);
        tasks.spawn(async move {
            let mut samples = Samples::default();
            while Instant::now() < stop {
                let (sequence, timed) = traffic.call(&caller).await;
                samples.record(sequence, &timed, stop);
            }
            samples
        });
    }
    let mut total = Samples::default();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(samples) => total.merge(samples),
            Err(_) => *total.errors.entry("panicked".to_owned()).or_default() += 1,
        }
    }
    Ok(total)
}

/// Offers `traffic`'s calls at `rate` requests/s from now until `stop`
/// through the open-loop scheduler, each on a free one of `lanes`, so at most
/// that many are open at once, and keeps what the scheduler did with every
/// arrival.
async fn paced(lanes: Vec<Caller>, traffic: &Arc<Traffic>, rate: f64, stop: Instant) -> Samples {
    let clients = lanes.len();
    let lanes = Arc::new(Mutex::new(lanes));
    let samples = Arc::new(Mutex::new(Samples::default()));
    let calls = Mutex::new(JoinSet::new());
    let start = Instant::now();
    // The scheduler drops an arrival that wakes at or after its schedule's
    // end, and timers fire on whole milliseconds, so an arrivals-free tail
    // lets the window's last arrivals wake in time; only a real miss counts.
    let schedule = Schedule::new(vec![
        (rate, stop.saturating_duration_since(start)),
        (0.0, MISS_AFTER),
    ]);
    let slots = Arc::new(Semaphore::new(clients));
    let start = tokio::time::Instant::from_std(start);
    let driven = open_loop(&schedule, start, slots, clients, &calls, |_| {
        let (lanes, samples, traffic) = (
            Arc::clone(&lanes),
            Arc::clone(&samples),
            Arc::clone(traffic),
        );
        async move {
            // A slot is held for every open call, so a lane is always free.
            let caller = lanes.lock().unwrap_or_else(PoisonError::into_inner).pop()?;
            let (sequence, timed) = traffic.call(&caller).await;
            samples
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .record(sequence, &timed, stop);
            lanes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(caller);
            Some(timed.sent.into())
        }
    })
    .await;
    let mut total = std::mem::take(&mut *samples.lock().unwrap_or_else(PoisonError::into_inner));
    total.offered = Some(driven);
    total
}

/// The instant L1 upstreams: one answering 1 KiB completions and whole
/// streams of [`STREAM_CHUNKS`] events, one answering 64 KiB completions,
/// both with no delay and recording no call, so their memory stays bounded
/// however many calls a run makes.
///
/// # Errors
///
/// Returns a bind failure.
async fn upstreams() -> std::io::Result<[PacedUpstream; 2]> {
    let instant = |buffered_bytes| Pacing {
        buffered_delay: Duration::ZERO,
        buffered_bytes,
        stream_delay: Duration::ZERO,
        chunks: STREAM_CHUNKS,
        chunk_interval: Duration::ZERO,
    };
    Ok([
        PacedUpstream::start(instant(SMALL_BYTES), 0).await?,
        PacedUpstream::start(instant(LARGE_BYTES), 0).await?,
    ])
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;

    use wyrd_benchmark::{
        BenchmarkSnapshot, Distribution, HistogramUnit, IntervalSeries, Method, MetricSnapshot,
        MetricValue,
    };
    use wyrd_capacity::capacity::{Population, UNLABELLED, Usage};
    use wyrd_capacity::experiment::{
        Allowances, Mode, Outcome as Judged, Phase, Reading, Record, Verdict,
    };

    use super::{
        BUFFERED, Drain, Integrity, OUTBOX_STAGE_SECONDS, OUTBOX_STAGES, OUTBOX_WRITE_SECONDS,
        Observed, PHASE_SECONDS, PHASES, QUEUE_DELAY_SECONDS, STREAM_END, STREAM_HEAD, Samples,
        WAIT_SECONDS, WAITS, drain_since,
    };
    use crate::cases::Category;
    use crate::gateway::schedule::{Driven, Schedule, open_loop};
    use crate::summary::{self, CaseRecord};
    use crate::sweep::print_summary;
    use crate::tests::{case_record, saved_sweep};

    /// One way a later run of a case differs from an earlier one.
    type Change = fn(&mut CaseRecord, &mut Record);

    /// A cumulative `_seconds` histogram series `name` with `labels` holding
    /// `samples` nanoseconds.
    ///
    /// # Panics
    ///
    /// Panics when a sample is outside the duration range.
    fn histogram(name: &str, labels: &[(&str, &str)], samples: &[u64]) -> MetricSnapshot {
        MetricSnapshot {
            name: name.to_owned(),
            labels: labels
                .iter()
                .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
                .collect(),
            rejected: 0,
            value: MetricValue::Histogram {
                unit: HistogramUnit::Nanoseconds,
                count: samples.len() as u64,
                buckets: Distribution::of_durations(samples)
                    .expect("in-range samples")
                    .buckets(),
            },
        }
    }

    /// The Gateway diagnostic histograms of `calls` calls, phase `i` taking
    /// `(i + 1) × 10 µs + offset_ns` each, with `writes` Scribe batch writes.
    fn diagnostics(
        calls: usize,
        offset_ns: u64,
        writes: usize,
        stream: bool,
    ) -> Vec<MetricSnapshot> {
        let mut metrics: Vec<MetricSnapshot> = PHASES
            .iter()
            .zip(1_u64..)
            .filter(|(phase, _)| stream || **phase != "relay")
            .map(|(phase, step)| {
                histogram(
                    PHASE_SECONDS,
                    &[("operation", "chat"), ("phase", phase)],
                    &vec![step * 10_000 + offset_ns; calls],
                )
            })
            .collect();
        metrics.push(histogram(
            QUEUE_DELAY_SECONDS,
            &[("operation", "chat")],
            &vec![70_000 + offset_ns; calls],
        ));
        metrics.push(histogram(
            OUTBOX_WRITE_SECONDS,
            &[("outbox", "scribe")],
            &vec![2_000_000 + offset_ns; writes],
        ));
        metrics.extend(OUTBOX_STAGES.iter().zip(1_u64..).map(|(stage, step)| {
            histogram(
                OUTBOX_STAGE_SECONDS,
                &[("stage", stage)],
                &vec![step * 100_000 + offset_ns; writes],
            )
        }));
        metrics.extend(WAITS.iter().zip(1_u64..).map(|(wait, step)| {
            histogram(
                WAIT_SECONDS,
                &[("operation", "chat"), ("wait", wait)],
                &vec![step * 1_000 + offset_ns; calls],
            )
        }));
        metrics
    }

    /// A cumulative snapshot of one process holding `metrics`.
    fn snapshot(metrics: Vec<MetricSnapshot>) -> BenchmarkSnapshot {
        BenchmarkSnapshot {
            process: "server".to_owned(),
            pid: 1,
            taken_ns: metrics.len() as u64,
            method: Method::current(),
            series: Vec::new(),
            scans: Vec::new(),
            metrics,
            held: std::collections::BTreeMap::new(),
            dropped: 0,
            invalid_labels: 0,
        }
    }

    /// The successful server timings at `boundary` of `calls`, each
    /// `(elapsed_ns, excluded_ns)` of provider wait.
    ///
    /// # Panics
    ///
    /// Panics when a duration is outside the histogram's trackable range or
    /// a wait exceeds its elapsed time.
    fn timing(boundary: &str, calls: &[(u64, u64)]) -> IntervalSeries {
        let durations =
            |samples: Vec<u64>| Distribution::of_durations(&samples).expect("in-range samples");
        IntervalSeries {
            boundary: boundary.to_owned(),
            outcome: "succeeded".to_owned(),
            case: UNLABELLED.to_owned(),
            phase: UNLABELLED.to_owned(),
            count: calls.len() as u64,
            elapsed: durations(calls.iter().map(|(elapsed, _)| *elapsed).collect()),
            excluded: Some(durations(calls.iter().map(|(_, wait)| *wait).collect())),
            residual: Some(durations(
                calls.iter().map(|(elapsed, wait)| elapsed - wait).collect(),
            )),
            missing_excluded: 0,
            out_of_range: 0,
            negative_residual: 0,
        }
    }

    /// A clean repetition of `arrivals` calls, each with one server timing
    /// per handoff of 1 ms waiting `wait_ns` on the provider, `slow` of
    /// them adding `slow_ns` of overhead.
    ///
    /// # Panics
    ///
    /// Panics when [`timing`] does.
    fn observed(stream: bool, arrivals: u64, wait_ns: u64, slow: usize, slow_ns: u64) -> Observed {
        let calls = usize::try_from(arrivals).unwrap_or(0);
        let boundaries: &[&str] = if stream {
            &[STREAM_HEAD, STREAM_END]
        } else {
            &[BUFFERED]
        };
        let series = if calls == 0 {
            Vec::new()
        } else {
            boundaries
                .iter()
                .map(|boundary| {
                    let calls: Vec<(u64, u64)> = (0..calls)
                        .map(|index| {
                            let extra = if index < slow { slow_ns } else { 0 };
                            (wait_ns + 100_000 + extra, wait_ns)
                        })
                        .collect();
                    timing(boundary, &calls)
                })
                .collect()
        };
        Observed {
            stream,
            samples: Samples {
                arrivals,
                completion_us: vec![400; calls],
                first_event_us: if stream { vec![200; calls] } else { Vec::new() },
                ..Samples::default()
            },
            usage: Usage {
                seconds: 10.0,
                server_cpu_seconds: Some(5.0),
                peak_memory_bytes: Some(1 << 30),
                driver_cpu_seconds: Some(2.0),
                ..Usage::default()
            },
            population: Population {
                series,
                metrics: snapshot(diagnostics(calls, 0, 3, stream))
                    .since(&snapshot(Vec::new()))
                    .expect("one process")
                    .metrics,
                ..Population::default()
            },
            integrity: Integrity {
                staged: arrivals as f64,
                written: 1.0,
                written_items: arrivals as f64,
                ..Integrity::default()
            },
            drain: Drain {
                seconds: 0.2,
                remaining: 0.0,
            },
            ..Observed::default()
        }
    }

    /// A reading's exact value.
    fn exact(reading: &Reading) -> Option<f64> {
        reading.above.is_none().then_some(reading.value).flatten()
    }

    /// Whether `value` lies in a reading's bucket bounds: its exclusive
    /// lower bound and inclusive upper bound, or its exact value.
    fn holds(reading: &Reading, value: f64) -> bool {
        match (reading.above, reading.value) {
            (Some(above), Some(upper)) => above < value && value <= upper,
            (None, Some(exact)) => (exact - value).abs() < 1e-9,
            _ => false,
        }
    }

    /// An L1 repetition reads overhead as each call's server elapsed time
    /// less its own provider wait, at the nearest-rank p99's bucket; server
    /// latency comes from server timings, never the client round trip; it
    /// counts errors and every capture class separately (shedding apart
    /// from loss), leaves inapplicable and reset readings missing with a
    /// reason, and observes saturation without judging it.
    ///
    /// # Panics
    ///
    /// Panics when a reading is wrong.
    #[test]
    fn overhead_repetition_subtracts_waits_per_call_and_counts_capture() {
        let clean = observed(false, 1_000, 2_000_000, 5, 400_000).repetition();
        let overhead = clean.reading("overhead_p99_ms");
        assert!(
            holds(&overhead, 0.1) && overhead.samples == Some(1_000),
            "rank 990 of 1,000 residuals is a fast call's 100 µs: {overhead:?}"
        );
        assert!(holds(&clean.reading("upstream_p99_ms"), 2.0));
        assert!(holds(&clean.reading("p99_ms"), 2.1));
        assert_eq!(exact(&clean.reading("client_p99_ms")), Some(0.4));
        let slow = observed(false, 1_000, 2_000_000, 20, 400_000).repetition();
        assert!(holds(&slow.reading("overhead_p99_ms"), 0.5));
        assert_eq!(exact(&clean.reading("requests")), Some(1_000.0));
        assert_eq!(exact(&clean.reading("capture_unstaged")), Some(0.0));
        assert!(clean.reading("overhead_end_p99_ms").reason.is_some());
        assert!(clean.invalid.is_empty(), "{:?}", clean.invalid);
        assert_eq!(
            clean.observations,
            [observed(false, 1_000, 2_000_000, 5, 400_000)
                .population
                .health()],
            "a clean window observes only its collection health"
        );
        let stream = observed(true, 1_000, 2_000_000, 5, 400_000).repetition();
        assert!(holds(&stream.reading("overhead_end_p99_ms"), 0.1));
        assert_eq!(exact(&stream.reading("first_event_p99_ms")), Some(0.2));

        let mut broken = observed(false, 1_000, 2_000_000, 5, 400_000);
        broken.samples.errors.insert("timed_out".to_owned(), 2);
        broken.integrity.staged = 998.0;
        broken.integrity.dropped = 1.0;
        broken.integrity.lost = 7.0;
        broken.integrity.shed = 4.0;
        broken.drain.remaining = 3.0;
        let broken = broken.repetition();
        for (id, value) in [
            ("errors", 2.0),
            ("capture_unstaged", 2.0),
            ("capture_dropped", 1.0),
            ("capture_lost", 3.0),
            ("capture_shed", 4.0),
            ("undrained", 3.0),
        ] {
            assert_eq!(exact(&broken.reading(id)), Some(value), "{id}");
        }
        assert_eq!(broken.observations.len(), 3, "{:?}", broken.observations);
        assert_eq!(
            broken.observations[1],
            r#"errors by outcome: {"timed_out": 2}"#
        );
        assert!(broken.observations[2].starts_with("capture saturated"));

        let mut reset = observed(false, 1_000, 2_000_000, 5, 400_000);
        reset.integrity.reset = true;
        let reset = reset.repetition();
        assert!(!reset.reading("capture_lost").is_present());
        assert!(!reset.reading("capture_bytes").is_present());
        let mut unwritten = observed(false, 1_000, 2_000_000, 5, 400_000);
        unwritten.integrity.written = 0.0;
        assert_eq!(unwritten.repetition().invalid.len(), 1);
        let empty = observed(false, 0, 0, 0, 0).repetition().invalid;
        let (diagnostics, judged): (Vec<&String>, Vec<&String>) = empty
            .iter()
            .partition(|reason| reason.starts_with("diagnostic `"));
        assert_eq!(
            judged,
            [
                "no `gateway.buffered` timing observation has outcome `succeeded`",
                "no `gateway.buffered` timing observation has outcome `succeeded`",
                "no call was sent in the window",
                "no capture was staged in the window",
            ]
        );
        assert_eq!(
            diagnostics.len(),
            3,
            "the answer handoff's components have no cohort, while registered empty histograms count zero: {diagnostics:?}"
        );
        let mut missing = observed(false, 1_000, 2_000_000, 5, 400_000);
        missing.population.series.clear();
        missing.population.invalid.push(
            "0 `gateway.buffered` timing observations of case none were recorded for 1000 requests"
                .to_owned(),
        );
        let missing = missing.repetition();
        assert!(!missing.reading("overhead_p99_ms").is_present());
        assert!(missing.invalid[0].contains("recorded for 1000 requests"));
    }

    /// Each Gateway diagnostic keeps its own measured-to-drained population:
    /// warmup observations before the window stay out, each phase keeps its
    /// own distribution and mean, the batch writes keep their batch count,
    /// and a buffered call's relay is inapplicable. An absent, refused, or
    /// unreconciled required observation is invalid evidence, never zero;
    /// with errors in the window, phase counts are not reconciled.
    ///
    /// # Panics
    ///
    /// Panics when a diagnostic reading or its invalidity is wrong.
    #[test]
    fn phase_diagnostics_preserve_window_populations_and_missing_evidence() {
        let warm = snapshot(diagnostics(50, 900_000, 7, false));
        let mut later = diagnostics(50, 900_000, 7, false);
        for (total, measured) in later.iter_mut().zip(diagnostics(1_000, 0, 3, false)) {
            let (
                MetricValue::Histogram { count, buckets, .. },
                MetricValue::Histogram {
                    count: added,
                    buckets: more,
                    ..
                },
            ) = (&mut total.value, measured.value)
            else {
                unreachable!("every diagnostic is a histogram");
            };
            *count += added;
            buckets.0.extend(more.0);
            buckets.0.sort_unstable();
        }
        let mut window = observed(false, 1_000, 2_000_000, 0, 0);
        window.population.metrics = snapshot(later).since(&warm).expect("one process").metrics;
        let repetition = window.repetition();
        assert!(repetition.invalid.is_empty(), "{:?}", repetition.invalid);
        let reading = |id: &str| repetition.reading(&format!("diagnostic.{id}"));
        for (phase, step) in PHASES.iter().zip(1_u64..).filter(|(p, _)| **p != "relay") {
            assert_eq!(
                exact(&reading(&format!("phase.{phase}.count"))),
                Some(1_000.0),
                "{phase} keeps only the window's calls"
            );
            let us = (step * 10_000) as f64 / 1e3;
            for stat in ["p50_us", "p99_us", "mean_us"] {
                let value = reading(&format!("phase.{phase}.{stat}"));
                assert!(holds(&value, us), "{phase} {stat}: {value:?}");
            }
        }
        let relay = reading("phase.relay.count");
        assert!(
            relay
                .reason
                .is_some_and(|reason| reason.starts_with("inapplicable"))
        );
        assert_eq!(exact(&reading("outbox_write.scribe.count")), Some(3.0));
        assert!(holds(&reading("outbox_write.scribe.p50_us"), 2_000.0));
        assert_eq!(exact(&reading("outbox_stage.frames.count")), Some(3.0));
        assert!(holds(&reading("outbox_stage.submit.p50_us"), 500.0));
        assert!(holds(&reading("queue_delay.p95_us"), 70.0));
        assert_eq!(exact(&reading("server_elapsed.count")), Some(1_000.0));
        assert!(holds(&reading("provider_excluded.p50_us"), 2_000.0));
        assert!(holds(&reading("residual.p50_us"), 100.0));
        for (wait, step) in WAITS.iter().zip(1_u64..) {
            assert_eq!(
                exact(&reading(&format!("wait.{wait}.count"))),
                Some(1_000.0)
            );
            let us = step as f64;
            assert!(
                holds(&reading(&format!("wait.{wait}.p50_us")), us),
                "{wait}"
            );
        }

        let mut absent = window.clone();
        absent.population.metrics.retain(|metric| {
            metric
                .labels
                .get("phase")
                .is_none_or(|phase| phase != "capture")
        });
        let absent = absent.repetition();
        assert!(
            !absent
                .reading("diagnostic.phase.capture.count")
                .is_present()
        );
        assert!(
            absent
                .invalid
                .iter()
                .any(|reason| reason.starts_with("diagnostic `phase.capture` is missing")),
            "{:?}",
            absent.invalid
        );

        let mut refused = window.clone();
        for metric in &mut refused.population.metrics {
            if metric
                .labels
                .get("phase")
                .is_some_and(|phase| phase == "admit")
            {
                metric.rejected = 2;
            }
        }
        let refused = refused.repetition();
        assert!(
            refused
                .invalid
                .iter()
                .any(|reason| reason.contains("refused 2 unrepresentable")),
            "{:?}",
            refused.invalid
        );

        let mut short = observed(false, 1_000, 2_000_000, 0, 0);
        short.population.metrics = snapshot(diagnostics(999, 0, 3, false))
            .since(&snapshot(Vec::new()))
            .expect("one process")
            .metrics;
        let unreconciled = short.clone().repetition();
        assert_eq!(
            unreconciled
                .invalid
                .iter()
                .filter(
                    |reason| reason.contains("recorded 999 observations for 1000 answered calls")
                )
                .count(),
            PHASES.len() - 1,
            "{:?}",
            unreconciled.invalid
        );
        short.samples.errors.insert("timed_out".to_owned(), 1);
        assert!(
            short
                .repetition()
                .invalid
                .iter()
                .all(|reason| !reason.contains("answered calls")),
            "a window with errors does not assume once-per-call phases"
        );

        let stream = observed(true, 1_000, 2_000_000, 0, 0).repetition();
        assert!(stream.invalid.is_empty(), "{:?}", stream.invalid);
        assert_eq!(
            exact(&stream.reading("diagnostic.phase.relay.count")),
            Some(1_000.0)
        );
    }

    /// The case record of `selector` whose second measured window reads
    /// `adjust` of an otherwise clean one.
    async fn case(selector: &str, adjust: impl Fn(&mut Observed) + Send + 'static) -> CaseRecord {
        windows(selector, move |phase, window| {
            if phase == Phase::Repetition(1) {
                adjust(window);
            }
        })
        .await
    }

    /// The case record of `selector` whose every window reads `adjust` of a
    /// clean one.
    async fn windows(
        selector: &str,
        adjust: impl Fn(Phase, &mut Observed) + Send + 'static,
    ) -> CaseRecord {
        let stream = selector.starts_with("streamed-");
        case_record(
            Category::Gateway,
            selector,
            None,
            Box::new(move |_, phase, repetition| {
                let mut window = observed(stream, 1_000, 2_000_000, 0, 0);
                adjust(phase, &mut window);
                *repetition = window.repetition();
            }),
        )
        .await
    }

    /// Every window of each handoff needs its own 1,000 server timings: one
    /// fewer in one window invalidates the case for that handoff alone, for
    /// the buffered answer and both of a stream's handoffs, at one client as
    /// at 64, however many samples the other handoff and windows hold.
    ///
    /// # Panics
    ///
    /// Panics when 1,000 samples are refused or 999 are accepted.
    #[tokio::test(start_paused = true)]
    async fn each_handoff_needs_a_thousand_samples_in_every_window() {
        for (selector, boundary, criterion) in [
            (
                "buffered-1kib-capture-metadata.c1",
                BUFFERED,
                "overhead-samples",
            ),
            (
                "streamed-1kib-capture-metadata.c64",
                STREAM_HEAD,
                "overhead-samples",
            ),
            (
                "streamed-1kib-capture-metadata.c1",
                STREAM_END,
                "overhead-end-samples",
            ),
        ] {
            let full = case(selector, |_| {}).await;
            assert_eq!(full.verdict, Verdict::Valid, "{:?}", full.reasons);
            let short = case(selector, move |window| {
                for series in &mut window.population.series {
                    if series.boundary == boundary {
                        *series = timing(boundary, &[(2_100_000, 2_000_000); 999]);
                    }
                }
            })
            .await;
            assert_eq!(short.verdict, Verdict::Invalid, "{selector} {boundary}");
            let step = &short.record.as_ref().expect("record").steps[0];
            let judged: Vec<&str> = step
                .criteria
                .iter()
                .filter(|judgment| judgment.outcome == Some(Judged::Invalid))
                .map(|judgment| judgment.criterion.as_str())
                .collect();
            assert_eq!(judged, [criterion], "{selector} {boundary}");
        }
    }

    /// A paced window is valid while its p99 start lateness is at most 5 ms
    /// and every scheduled call was sent: exactly 5 ms passes, and a later
    /// p99, one missed or one capped arrival invalidates the case.
    ///
    /// # Panics
    ///
    /// Panics when the boundary moves or an unsent arrival is accepted.
    #[tokio::test(start_paused = true)]
    async fn a_late_or_unsent_arrival_invalidates_a_paced_case() {
        let paced = |lateness_us: u64, missed: u64, capped: u64| {
            case("buffered-1kib-capture-metadata.c64", move |window| {
                window.samples.offered = Some(Driven {
                    scheduled: 1_000 + missed + capped,
                    sent: 1_000,
                    missed,
                    capped,
                    lateness_us: vec![lateness_us; 1_000],
                    peak_in_flight: 1,
                });
            })
        };
        let held = paced(5_000, 0, 0).await;
        assert_eq!(held.verdict, Verdict::Valid, "{:?}", held.reasons);
        for (late, missed, capped, reason) in [
            (5_001, 0, 0, "send-lateness p99 5001"),
            (0, 1, 0, "were never sent (1 missed, 0 capped,"),
            (0, 0, 1, "were never sent (0 missed, 1 capped,"),
        ] {
            let record = paced(late, missed, capped).await;
            assert_eq!(record.verdict, Verdict::Invalid, "{reason}");
            assert!(
                record.reasons.iter().any(|said| said.contains(reason)),
                "{reason}: {:?}",
                record.reasons
            );
            let root = tempfile::tempdir().expect("root");
            let report = crate::levels::report(&saved(root.path(), "case.json", &record))
                .expect("regenerates");
            assert!(
                report.contains(&format!(
                    "repetition 2 arrivals: {} scheduled, 1000 sent, 1000 completed, {missed} missed, {capped} capped, lateness p99 {late} µs",
                    1_000 + missed + capped
                )),
                "{report}"
            );
        }
    }

    /// The sent-arrival lateness distribution survives the saved case file
    /// and its regenerated report: a window whose sends ran 1 ms late but
    /// for the slowest 4% reads every one back from its kept histogram.
    ///
    /// # Panics
    ///
    /// Panics when the distribution is lost or misread.
    #[tokio::test(start_paused = true)]
    async fn the_lateness_distribution_survives_a_saved_case() {
        let record = case("buffered-1kib-capture-metadata.c64", |window| {
            let mut lateness_us = vec![1_000; 960];
            lateness_us.resize(1_000, 4_000);
            window.samples.offered = Some(Driven {
                scheduled: 1_000,
                sent: 1_000,
                lateness_us,
                ..Driven::default()
            });
        })
        .await;
        let root = tempfile::tempdir().expect("root");
        let path = saved(root.path(), "case.json", &record);
        let read = summary::read_case(&path).expect("reads");
        let window = &read.record.expect("record").steps[0].repetitions[1];
        let lateness = window.lateness.as_ref().expect("a kept histogram");
        let counts: Vec<u64> = lateness.buckets.0.iter().map(|[_, count]| *count).collect();
        assert_eq!(counts, [960, 40], "{lateness:?}");
        let report = crate::levels::report(&path).expect("regenerates");
        let line = report
            .lines()
            .find(|line| line.contains("repetition 2 send lateness: n 1000, p50 "))
            .expect("the distribution");
        assert!(line.contains(", max "), "{line}");
    }

    /// An arrival whose wake is on time but whose request starts more than
    /// 5 ms later, held up in its own task, is late: lateness runs to the
    /// request, so the window and case are INVALID.
    ///
    /// # Panics
    ///
    /// Panics when the delay before a request is not charged.
    #[tokio::test(start_paused = true)]
    async fn a_request_delayed_after_an_on_time_wake_invalidates_the_case() {
        for (delay_ms, verdict) in [(5, Verdict::Valid), (6, Verdict::Invalid)] {
            let driven = open_loop(
                &Schedule::new(vec![(100.0, Duration::from_secs(10))]),
                tokio::time::Instant::now(),
                Arc::new(Semaphore::new(64)),
                64,
                &Mutex::new(JoinSet::new()),
                |_| async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    Some(tokio::time::Instant::now())
                },
            )
            .await;
            assert_eq!((driven.sent, driven.missed, driven.capped), (1_000, 0, 0));
            let record = case("buffered-1kib-capture-metadata.c64", move |window| {
                window.samples.offered = Some(driven.clone());
            })
            .await;
            assert_eq!(
                record.verdict, verdict,
                "{delay_ms} ms: {:?}",
                record.reasons
            );
        }
    }

    /// A drain runs from the admission stop: calls still in flight then and
    /// the outbox behind them both count, and one over 60 s invalidates the
    /// case even when the read that ends it finds nothing left.
    ///
    /// # Panics
    ///
    /// Panics when a drain's length or the case verdict is wrong.
    #[tokio::test(start_paused = true)]
    async fn a_drain_runs_from_the_admission_stop_and_expires_at_its_limit() {
        for (calls_s, outbox_s, scrape_s, drained, remaining, verdict) in [
            (7, 0, 0, 7.0, 0.0, Verdict::Valid),
            (7, 5, 0, 12.0, 0.0, Verdict::Valid),
            (61, 0, 0, 61.0, 0.0, Verdict::Invalid),
            (7, 54, 0, 60.0, 9.0, Verdict::Invalid),
            (0, 0, 61, 61.0, 0.0, Verdict::Invalid),
        ] {
            let stop = tokio::time::Instant::now();
            tokio::time::sleep(Duration::from_secs(calls_s)).await;
            let empty = stop + Duration::from_secs(calls_s + outbox_s);
            let drain = drain_since(stop, || async {
                tokio::time::sleep(Duration::from_secs(scrape_s)).await;
                Ok(if tokio::time::Instant::now() < empty {
                    9.0
                } else {
                    0.0
                })
            })
            .await
            .expect("drains");
            assert!((drain.seconds - drained).abs() < 0.2, "{drain:?}");
            assert!(
                (drain.remaining - remaining).abs() < f64::EPSILON,
                "{drain:?}"
            );
            assert_eq!(drain.settled(), verdict == Verdict::Valid, "{drain:?}");
            let record = case("buffered-1kib-capture-metadata.c64", move |window| {
                window.drain = drain;
            })
            .await;
            assert_eq!(record.verdict, verdict, "{drain:?}: {:?}", record.reasons);
        }
    }

    /// Replaces `window`'s provider waits and overheads with 20,000 calls
    /// spread over five decades, as wide as a real run's histograms.
    fn spread(window: &mut Observed) {
        let calls: Vec<(u64, u64)> = (0..20_000_u64)
            .map(|call| {
                let (decade, step) = (u32::try_from(call % 5).unwrap_or(0), call % 900);
                (
                    100 * 10_u64.pow(decade) * (100 + step) + 1_000_000,
                    1_000_000,
                )
            })
            .collect();
        let samples: Vec<u64> = calls.iter().map(|(elapsed, _)| *elapsed).collect();
        for series in &mut window.population.series {
            let later = u64::from(series.boundary == STREAM_END) * 50_000_000;
            let calls: Vec<(u64, u64)> = calls
                .iter()
                .map(|(elapsed, wait)| (elapsed + later, *wait))
                .collect();
            *series = timing(&series.boundary.clone(), &calls);
        }
        let wide = window
            .population
            .metrics
            .iter()
            .map(|metric| {
                let labels: Vec<(&str, &str)> = metric
                    .labels
                    .iter()
                    .map(|(label, value)| (label.as_str(), value.as_str()))
                    .collect();
                histogram(&metric.name, &labels, &samples)
            })
            .collect();
        window.population.metrics = snapshot(wide)
            .since(&snapshot(Vec::new()))
            .expect("one process")
            .metrics;
        window.samples.arrivals = 20_000;
        window.samples.completion_us = samples.iter().map(|sample| sample / 1_000).collect();
        if window.stream {
            window
                .samples
                .first_event_us
                .clone_from(&window.samples.completion_us);
        }
        window.integrity.staged = 20_000.0;
        window.integrity.written_items = 20_000.0;
    }

    /// The routine cases as measured by a clean `dist` build, each window
    /// [`spread`] and the second with the largest backlog.
    async fn routine() -> Vec<CaseRecord> {
        let mut records = Vec::new();
        for registered in Category::Gateway.sweep(false) {
            let mut record = windows(&registered.selector(), |phase, window| {
                spread(window);
                window.backlog_peak = if phase == Phase::Repetition(1) {
                    9.0
                } else {
                    7.0
                };
            })
            .await;
            assert_eq!(record.verdict, Verdict::Valid, "{:?}", record.reasons);
            if let Some(engine) = record.record.as_mut() {
                engine.build["profile"] = serde_json::json!("dist");
            }
            records.push(record);
        }
        records
    }

    /// A clean soak of the routine cases enters history with every file
    /// under its limit at realistic histogram widths and renders the same
    /// table from there: the clock, both handoffs' overhead, peak backlog
    /// and longest drain. The same cases on the fast clock or paced stay
    /// local, and a paced sweep marks every reading diagnostic.
    ///
    /// # Panics
    ///
    /// Panics when a file is oversized, a published table differs, or an
    /// ineligible sweep is accepted.
    #[tokio::test(start_paused = true)]
    async fn soaks_enter_history_and_render_from_it() {
        let root = tempfile::tempdir().expect("root");
        let records = routine().await;
        let (sweep, record) =
            saved_sweep(Category::Gateway, &["--soak"], root.path(), records.clone()).await;
        assert_eq!(print_summary(&sweep, &record), 0);
        let commit = sweep.historical(&record).expect("eligible");
        let published = sweep.publish(&record, &commit).expect("under the limit");
        let read = |directory: &Path| {
            summary::report(&directory.join(summary::SWEEP_FILE))
                .expect("reads")
                .expect("a sweep")
                .replace(&directory.display().to_string(), "")
        };
        let table = read(&published);
        assert_eq!(table, read(&sweep.directory));
        assert!(table.contains("\nClock: full\n"), "{table}");
        assert!(
            table.contains("| Case | Status | Throughput | Server CPU per unit | Added overhead p99 | Final frame overhead p99 | Peak backlog | Longest drain | Target | Record |\n"),
            "{table}"
        );
        let row = |selector: &str| {
            let start = format!("| {selector} |");
            table
                .lines()
                .find(|line| line.starts_with(&start))
                .map(|line| line.split(" | ").map(str::to_owned).collect::<Vec<_>>())
                .expect("a row")
        };
        let streamed = row("streamed-1kib-capture-metadata.c64");
        for cell in [&streamed[4], &streamed[5]] {
            assert!(cell.ends_with(" ms, n=60000"), "{streamed:?}");
        }
        assert_ne!(
            streamed[4], streamed[5],
            "a relay 50 ms slower shows only in the final frame"
        );
        assert_eq!(streamed[6], "9 items", "{streamed:?}");
        assert_eq!(streamed[7], "0.200 s", "{streamed:?}");
        assert_eq!(
            row("buffered-1kib-capture-metadata.c64")[5],
            "n/a: buffered"
        );

        let (fast, record) =
            saved_sweep(Category::Gateway, &[], root.path(), records.clone()).await;
        assert!(
            fast.historical(&record)
                .expect_err("fast")
                .contains("fast clock")
        );
        let (paced, record) = saved_sweep(
            Category::Gateway,
            &["--soak", "--pace", "100"],
            root.path(),
            records,
        )
        .await;
        assert_eq!(record.mode, summary::SweepMode::Diagnostic);
        assert!(paced.historical(&record).is_err());
        let table = read(&paced.directory);
        assert!(
            table.contains("Mode: diagnostic (paced; readings are diagnostic)\n"),
            "{table}"
        );
        assert!(table.contains("| VALID (diagnostic) |"), "{table}");
    }

    /// Saves `record` as a case file under `directory`.
    ///
    /// # Panics
    ///
    /// Panics when it cannot be written.
    fn saved(directory: &Path, name: &str, record: &CaseRecord) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, serde_json::to_vec(record).expect("json")).expect("saved");
        path
    }

    /// Two runs of one case compare its own values, unrounded: throughput as
    /// the ratio of its windows' sums though one window measured far more
    /// work, the change marked only when the windows' ranges part, and a
    /// bucketed percentile given no spread verdict. Sweeps compare case by
    /// case and name the cases only one of them measured.
    ///
    /// # Panics
    ///
    /// Panics when a value, a verdict or an unmatched case is wrong.
    #[tokio::test(start_paused = true)]
    async fn comparisons_read_case_values_and_withhold_unproven_spread() {
        let root = tempfile::tempdir().expect("root");
        let selector = "buffered-1kib-capture-metadata.c64";
        let before = case(selector, |_| {}).await;
        let longer = case(selector, |window| {
            *window = observed(false, 4_000, 2_000_000, 0, 0);
        })
        .await;
        let was = saved(root.path(), "before.json", &before);
        let now = saved(root.path(), "longer.json", &longer);
        let compared = crate::levels::compare(&was, &now).expect("compares");
        let row = |id: &str| {
            compared
                .lines()
                .find(|line| line.starts_with(&format!("| {id} (")))
                .map(ToOwned::to_owned)
                .expect("a row")
        };
        let throughput = row("requests_per_cpu_s");
        assert!(
            throughput.contains("| 200 [200–200] | 400 [200–800] | +100.0% | no measured change |"),
            "6,000 requests over 15 CPU-seconds, not the median window: {throughput}"
        );
        assert!(
            row("overhead_p99_ms").ends_with("| — |"),
            "{}",
            row("overhead_p99_ms")
        );
        let mut faster = longer.clone();
        for window in &mut faster.record.as_mut().expect("record").steps {
            let summary = window
                .summary
                .get_mut("requests_per_cpu_s")
                .expect("summary");
            summary.min = Some(300.0);
        }
        let now = saved(root.path(), "faster.json", &faster);
        assert!(
            crate::levels::compare(&was, &now)
                .expect("compares")
                .contains("+100.0% | outside: higher, better |")
        );

        let one = case("buffered-1kib-capture-metadata.c1", |_| {}).await;
        let (wide, _) = saved_sweep(
            Category::Gateway,
            &[
                "--cases",
                "buffered-1kib-capture-metadata.c64,buffered-1kib-capture-metadata.c1",
            ],
            root.path(),
            vec![before, one.clone()],
        )
        .await;
        let sweep = wide.directory.join(summary::SWEEP_FILE);
        let compared = crate::levels::compare(&sweep, &was).expect("compares");
        assert!(
            compared.contains("Measured only before: buffered-1kib-capture-metadata.c1\n"),
            "{compared}"
        );
        let one = saved(root.path(), "one.json", &one);
        assert!(
            crate::levels::compare(&one, &was)
                .expect_err("no case in common")
                .contains("share no case")
        );
    }

    /// Runs of one case measured differently never compare: an INVALID
    /// run, another host, clock, workload, fixture, load, build profile or
    /// flags, run mode or sweep mode is refused and named. A new binary and
    /// another measured timer resolution are not differences.
    ///
    /// # Panics
    ///
    /// Panics when an incompatible pair compares or a compatible one is
    /// refused.
    #[tokio::test(start_paused = true)]
    async fn incompatible_runs_never_compare() {
        let root = tempfile::tempdir().expect("root");
        let base = case("buffered-1kib-capture-metadata.c64", |_| {}).await;
        let was = saved(root.path(), "before.json", &base);
        let compare = |change: &dyn Fn(&mut CaseRecord, &mut Record)| {
            let mut changed = base.clone();
            let mut engine = changed.record.take().expect("record");
            change(&mut changed, &mut engine);
            changed.record = Some(engine);
            crate::levels::compare(&was, &saved(root.path(), "after.json", &changed))
        };
        compare(&|_, engine| {
            engine.build["server"] = serde_json::json!("another binary");
            engine
                .controls
                .values
                .get_mut("timing")
                .expect("the timing control")["timer_resolution_ns"] = serde_json::json!(1_234_567);
        })
        .expect("comparable");
        let refused: [(&str, Change); 10] = [
            ("INVALID", |case, _| case.verdict = Verdict::Invalid),
            ("host", |_, engine| {
                engine.host.fingerprint = "another host".to_owned();
            }),
            ("clock", |_, engine| {
                if let Some(cycle) = engine.lifecycle.as_mut() {
                    cycle.allowances = Allowances::L1_FAST;
                }
            }),
            ("workload identity", |_, engine| {
                engine.steps[0]
                    .params
                    .insert("request_bytes".to_owned(), serde_json::json!(2_048));
            }),
            ("control `fixture`", |_, engine| {
                engine
                    .controls
                    .values
                    .insert("fixture".to_owned(), serde_json::json!("another"));
            }),
            ("control `workload`", |_, engine| {
                engine
                    .controls
                    .values
                    .insert("workload".to_owned(), serde_json::json!("paced"));
            }),
            ("build `profile`", |_, engine| {
                engine.build["profile"] = serde_json::json!("another");
            }),
            ("build `rustflags`", |_, engine| {
                engine.build["rustflags"] = serde_json::json!("another");
            }),
            ("different mode", |_, engine| engine.mode = Mode::Smoke),
            ("mode or profilers", |case, _| {
                case.mode = summary::SweepMode::Diagnostic;
            }),
        ];
        for (named, change) in refused {
            let error = compare(&change).expect_err(named);
            assert!(error.contains(named), "{named}: {error}");
        }
    }
}
