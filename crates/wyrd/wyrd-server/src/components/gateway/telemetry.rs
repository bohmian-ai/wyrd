//! Monotonic latency telemetry of governed gateway calls.
//!
//! A public gateway request is timed from its [`RequestArrival`], before
//! authentication and body decode. [`IngressClock`] carries the arrival and
//! the authentication interval from the ingress middleware to the handler,
//! which records the `authenticate` and `parse` phases once the request is
//! decoded and validated. [`CallTelemetry`] then owns the call's metric
//! lifetime through the invocation: every later phase, and at each handoff
//! point the call's total server duration, the provider exchange time it
//! waited on, and their difference, the server overhead.
//!
//! Points are handoffs to the response body: `answer` when a buffered answer
//! or a stream's head is handed over, and `end` when the stream's final frame
//! is taken by its body consumer. Neither proves the peer received anything.
//! Provider time comes from the exchanges Skald logged (see
//! [`wyrd_gateway::ExecutionTiming`]), so credential, translation, and decode
//! work stays server overhead. A call without an arrival, such as one a
//! Verifier makes, records phases only. Every label is closed; nothing here
//! is persisted, accounted, or sent on the wire.

use std::time::{Duration, Instant};

use wyrd_gateway::outcome_name;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::gateway::{GatewayCallOutcome, GatewayOperation};

use super::capture::operation_name;
use crate::app::metrics::{
    GATEWAY_DURATION_SECONDS, GATEWAY_OVERHEAD_SECONDS, GATEWAY_PHASE_DURATION_SECONDS,
    GATEWAY_UPSTREAM_SECONDS, GATEWAY_WAIT_SECONDS,
};
use crate::http::middleware::body_limit::BodyCustody;
use crate::http::middleware::metrics::RequestArrival;

/// One request-path phase of a governed call, as its `phase` label names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Credential extraction and verification or API-key exchange.
    Authenticate,
    /// Body read and decode, typed validation, and request-header parsing.
    Parse,
    /// The tenant gateway snapshot load.
    Snapshot,
    /// The requested model's invoke decision and Card attribution.
    Authorize,
    /// Candidate planning, fallback authorization, and representability.
    Route,
    /// The admission transaction.
    Admit,
    /// Provider credential resolution, summed across attempts.
    Credential,
    /// Adapter work outside provider exchanges, summed across attempts.
    Translate,
    /// The settlement statement of a call a limit or budget covered; zero
    /// for a call that charged nothing.
    Account,
    /// Relay decoding, translation, and framing of a stream's chunks.
    Relay,
    /// Capture projection and staging, after the answer.
    Capture,
}

impl Phase {
    /// The closed `phase` label.
    const fn name(self) -> &'static str {
        match self {
            Self::Authenticate => "authenticate",
            Self::Parse => "parse",
            Self::Snapshot => "snapshot",
            Self::Authorize => "authorize",
            Self::Route => "route",
            Self::Admit => "admit",
            Self::Credential => "credential",
            Self::Translate => "translate",
            Self::Account => "account",
            Self::Relay => "relay",
            Self::Capture => "capture",
        }
    }
}

/// One controlled wait of a governed call, as its `wait` label names it.
///
/// Waits are diagnostics beside the phases, never part of them: dispatch
/// and resumption are handoffs between the caller's task and the call's
/// execution task, and the provider waits split the exchanges the `answer`
/// point already subtracts. Admission, execution, and settlement time the
/// call's consecutive steps between those handoffs, executing and waiting
/// alike, so a call's own time is their sum with dispatch and resumption.
/// They overlap phases and are never summed with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// The spawn of an admitted call's execution task until it starts;
    /// admission is not part of it, unlike the queue delay.
    Dispatch,
    /// The execution task's answer send until the caller's task resumes on
    /// it.
    Resume,
    /// Ended provider exchanges' send to headers, or to failure when none
    /// arrived, plus an opened stream's send to headers; it includes local
    /// pool, connect, and runtime work.
    ProviderHeaders,
    /// Ended provider exchanges' body receipt outside every header wait.
    ProviderBody,
    /// The caller's task from receiving the call until it spawns the
    /// admitted call's execution task: every admission phase and what lies
    /// between them.
    Admission,
    /// Inside admission, the pause for process memory pressure before the
    /// call holds any reservation.
    Pressure,
    /// Inside admission, a capturing unbound call's wait for a Scribe outbox
    /// slot, item and reserved-byte limits alike.
    CaptureSlot,
    /// The execution task's provider attempts, from their start until the
    /// engine returns: the provider waits, credential and translation, and
    /// the engine's own work around them.
    Execute,
    /// The settlement step from the engine's return until the answer is sent:
    /// a buffered call's accounting, evidence facts, observation, and
    /// response, or an opened stream's response head.
    Settle,
}

impl Wait {
    /// The closed `wait` label.
    const fn name(self) -> &'static str {
        match self {
            Self::Dispatch => "dispatch",
            Self::Resume => "resume",
            Self::ProviderHeaders => "provider_headers",
            Self::ProviderBody => "provider_body",
            Self::Admission => "admission",
            Self::Pressure => "pressure",
            Self::CaptureSlot => "capture_slot",
            Self::Execute => "execute",
            Self::Settle => "settle",
        }
    }
}

/// Request-path timing the gateway ingress middleware hands to its handler,
/// with the request body's memory charge the handler's call takes over.
#[derive(Debug, Clone)]
pub(crate) struct IngressClock {
    /// When the request reached the server.
    arrival: Instant,
    /// When authentication started.
    authenticating: Instant,
    /// When authentication finished.
    authenticated: Instant,
    /// The buffered body's charge, when the body limit charged one.
    body: Option<BodyCustody>,
    /// The one deadline of the call this request carries, fixed before
    /// authentication.
    deadline: tokio::time::Instant,
}

impl IngressClock {
    /// The clock of a request authenticated from `authenticating` until now,
    /// arriving at `arrival`, or at `authenticating` when the arrival
    /// middleware did not run, whose buffered body the body limit charged
    /// to `body`, and whose call must finish by `deadline`.
    pub(crate) fn authenticated(
        arrival: Option<RequestArrival>,
        authenticating: Instant,
        body: Option<BodyCustody>,
        deadline: tokio::time::Instant,
    ) -> Self {
        Self {
            arrival: arrival.map_or(authenticating, RequestArrival::instant),
            authenticating,
            authenticated: Instant::now(),
            body,
            deadline,
        }
    }

    /// The deadline of the call this request carries.
    pub(crate) const fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }

    /// Takes the request body's memory charge; `None` once taken or when
    /// the body limit charged none.
    pub(crate) fn body(&self) -> Option<ByteCharge> {
        self.body.as_ref().and_then(BodyCustody::take)
    }

    /// Records the `authenticate` phase and the `parse` phase, which ends
    /// now, for `operation`, and returns the arrival.
    pub(crate) fn parsed(&self, operation: GatewayOperation) -> Instant {
        let telemetry = CallTelemetry::new(operation, false, None);
        telemetry.phase(
            Phase::Authenticate,
            self.authenticated
                .saturating_duration_since(self.authenticating),
        );
        telemetry.phase(Phase::Parse, self.authenticated.elapsed());
        self.arrival
    }
}

/// The metric lifetime of one governed call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallTelemetry {
    /// Closed operation label.
    operation: &'static str,
    /// Whether the caller asked for a stream.
    stream: bool,
    /// When the request reached the server; `None` records phases only.
    arrival: Option<Instant>,
}

impl CallTelemetry {
    /// Telemetry of one `operation` call, streamed when `stream`, that
    /// arrived at `arrival`.
    pub(crate) const fn new(
        operation: GatewayOperation,
        stream: bool,
        arrival: Option<Instant>,
    ) -> Self {
        Self {
            operation: operation_name(operation),
            stream,
            arrival,
        }
    }

    /// Records `elapsed` as one observation of `phase`.
    pub(crate) fn phase(&self, phase: Phase, elapsed: Duration) {
        metrics::histogram!(
            GATEWAY_PHASE_DURATION_SECONDS,
            "operation" => self.operation,
            "phase" => phase.name()
        )
        .record(elapsed.as_secs_f64());
    }

    /// Records the time from `started` until now as one observation of
    /// `phase`.
    pub(crate) fn since(&self, phase: Phase, started: Instant) {
        self.phase(phase, started.elapsed());
    }

    /// Records `elapsed` as one observation of `wait`, only while
    /// benchmarking; an ordinary server records no wait.
    pub(crate) fn wait(&self, wait: Wait, elapsed: Duration) {
        if !wyrd_benchmark::enabled() {
            return;
        }
        metrics::histogram!(
            GATEWAY_WAIT_SECONDS,
            "operation" => self.operation,
            "wait" => wait.name()
        )
        .record(elapsed.as_secs_f64());
    }

    /// Records the `answer` point now: a buffered answer, a refusal, or a
    /// stream's head handed to the response body with `outcome`, after
    /// waiting `upstream` on provider exchanges (until the stream's headers,
    /// for a stream).
    pub(crate) fn answered(&self, outcome: GatewayCallOutcome, upstream: Duration) {
        let point = if self.stream { "headers" } else { "end" };
        self.point("answer", outcome, Instant::now(), upstream, point);
    }

    /// Records the `end` point of a stream whose final frame its consumer
    /// took at `handed`, with `outcome`, after waiting `upstream` on provider
    /// exchanges until the stream's last byte.
    pub(crate) fn ended(&self, outcome: GatewayCallOutcome, handed: Instant, upstream: Duration) {
        self.point("end", outcome, handed, upstream, "end");
    }

    /// Records the server duration from arrival to `at`, the `upstream`
    /// time under `upstream_point`, and their difference at handoff `point`;
    /// nothing without an arrival.
    ///
    /// While benchmarking, the duration and provider wait are recorded
    /// instead through [`wyrd_benchmark::record_timing`] under the current
    /// span's benchmark classification, at boundary `gateway.buffered`,
    /// `gateway.stream.head`, or `gateway.stream.end`, so each is counted
    /// once; the benchmark histograms keep each call's residual beside both.
    fn point(
        &self,
        point: &'static str,
        outcome: GatewayCallOutcome,
        at: Instant,
        upstream: Duration,
        upstream_point: &'static str,
    ) {
        let Some(arrival) = self.arrival else {
            return;
        };
        let duration = at.saturating_duration_since(arrival);
        let stream = if self.stream { "true" } else { "false" };
        let outcome = outcome_name(outcome);
        wyrd_benchmark::record_timing(
            &tracing::Span::current(),
            match (self.stream, point) {
                (false, _) => "gateway.buffered",
                (true, "answer") => "gateway.stream.head",
                (true, _) => "gateway.stream.end",
            },
            outcome,
            duration,
            Some(upstream),
        );
        if wyrd_benchmark::enabled() {
            return;
        }
        metrics::histogram!(
            GATEWAY_DURATION_SECONDS,
            "operation" => self.operation,
            "stream" => stream,
            "point" => point,
            "outcome" => outcome
        )
        .record(duration.as_secs_f64());
        metrics::histogram!(
            GATEWAY_OVERHEAD_SECONDS,
            "operation" => self.operation,
            "stream" => stream,
            "point" => point,
            "outcome" => outcome
        )
        .record(duration.saturating_sub(upstream).as_secs_f64());
        metrics::histogram!(
            GATEWAY_UPSTREAM_SECONDS,
            "operation" => self.operation,
            "stream" => stream,
            "point" => upstream_point
        )
        .record(upstream.as_secs_f64());
    }
}

#[cfg(all(test, feature = "bench"))]
mod tests {
    //! Proof of the handoff boundaries' benchmark histogram observations.

    use super::*;
    use wyrd_benchmark as timing;

    /// A stream records its head and its final frame as separate
    /// observations, each with its own provider wait and residual; a
    /// buffered call whose wait exceeds its time is a negative residual,
    /// never a clamped zero; a call without an arrival records nothing; no
    /// production duration histogram counts a timed handoff again.
    ///
    /// # Panics
    /// Panics when a boundary, count, wait, or residual is wrong, or a
    /// production histogram repeats a handoff.
    #[test]
    fn histograms_preserve_head_and_final_overhead() {
        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let arrival = Instant::now()
            .checked_sub(Duration::from_millis(300))
            .expect("invariant: the monotonic clock is past 300 ms");
        let stream = CallTelemetry::new(GatewayOperation::ChatCompletions, true, Some(arrival));
        stream.answered(GatewayCallOutcome::Succeeded, Duration::from_millis(100));
        stream.ended(
            GatewayCallOutcome::Succeeded,
            arrival + Duration::from_millis(500),
            Duration::from_millis(450),
        );
        CallTelemetry::new(GatewayOperation::ChatCompletions, false, Some(arrival))
            .answered(GatewayCallOutcome::Succeeded, Duration::from_secs(1));
        CallTelemetry::new(GatewayOperation::ChatCompletions, false, None)
            .answered(GatewayCallOutcome::Succeeded, Duration::ZERO);
        let interval = timing::snapshot().since(&before).expect("one process");
        let series = |boundary: &str| {
            interval
                .series
                .iter()
                .find(|series| series.boundary == boundary)
                .unwrap_or_else(|| panic!("no {boundary} series: {:?}", interval.series))
        };
        let holds = |distribution: Option<&timing::Distribution>, ns: u64| {
            distribution
                .and_then(timing::Distribution::maximum)
                .is_some_and(|bucket| bucket.lowest <= ns && ns <= bucket.highest)
        };
        let head = series("gateway.stream.head");
        assert_eq!((head.outcome.as_str(), head.count), ("succeeded", 1));
        assert!(head.problems().is_empty(), "{:?}", head.problems());
        assert!(holds(head.excluded.as_ref(), 100_000_000));
        let end = series("gateway.stream.end");
        assert!(end.problems().is_empty(), "{:?}", end.problems());
        assert!(
            holds(Some(&end.elapsed), 500_000_000),
            "handoff to the final frame"
        );
        assert!(holds(end.excluded.as_ref(), 450_000_000));
        assert!(holds(end.residual.as_ref(), 50_000_000), "its own overhead");
        let buffered = series("gateway.buffered");
        assert_eq!((buffered.count, buffered.negative_residual), (1, 1));
        assert!(
            !buffered.problems().is_empty(),
            "a negative residual is invalid"
        );
        assert_eq!(
            interval.series.len(),
            3,
            "an unarrived call records nothing"
        );
        for family in [
            GATEWAY_DURATION_SECONDS,
            GATEWAY_OVERHEAD_SECONDS,
            GATEWAY_UPSTREAM_SECONDS,
        ] {
            assert!(
                interval.histogram(family, &[]).is_err(),
                "{family} would count a timed handoff twice"
            );
        }
    }

    /// Controlled waits are diagnostics under their own closed labels: each
    /// is one observation of its wait, none is a phase, and recording them
    /// beside a call's handoff leaves its single boundary observation,
    /// provider wait, and residual unchanged.
    ///
    /// # Panics
    /// Panics when a wait is missing, miscounted, or recorded as a phase or a
    /// boundary.
    #[test]
    fn handoff_diagnostics_preserve_request_boundaries() {
        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let arrival = Instant::now()
            .checked_sub(Duration::from_millis(300))
            .expect("invariant: the monotonic clock is past 300 ms");
        let call = CallTelemetry::new(GatewayOperation::ChatCompletions, false, Some(arrival));
        for (wait, ms) in [
            (Wait::Dispatch, 1),
            (Wait::ProviderHeaders, 80),
            (Wait::ProviderBody, 20),
            (Wait::Resume, 2),
            (Wait::Admission, 3),
            (Wait::Pressure, 5),
            (Wait::CaptureSlot, 6),
            (Wait::Execute, 101),
            (Wait::Settle, 4),
        ] {
            call.wait(wait, Duration::from_millis(ms));
        }
        call.answered(GatewayCallOutcome::Succeeded, Duration::from_millis(100));
        let interval = timing::snapshot().since(&before).expect("one process");
        for (wait, ms) in [
            ("dispatch", 1),
            ("provider_headers", 80),
            ("provider_body", 20),
            ("resume", 2),
            ("admission", 3),
            ("pressure", 5),
            ("capture_slot", 6),
            ("execute", 101),
            ("settle", 4),
        ] {
            let recorded = interval
                .histogram(
                    GATEWAY_WAIT_SECONDS,
                    &[("operation", "chat_completions"), ("wait", wait)],
                )
                .unwrap_or_else(|error| panic!("no {wait} wait: {error}"));
            assert_eq!(recorded.len(), 1, "{wait}");
            assert!(
                recorded
                    .maximum()
                    .is_some_and(|bucket| bucket.lowest <= ms * 1_000_000
                        && ms * 1_000_000 <= bucket.highest),
                "{wait}"
            );
        }
        assert!(
            interval
                .histogram(GATEWAY_PHASE_DURATION_SECONDS, &[])
                .is_err(),
            "a wait is not a phase"
        );
        assert_eq!(interval.series.len(), 1, "one boundary observation");
        let buffered = &interval.series[0];
        assert_eq!(
            (buffered.boundary.as_str(), buffered.count),
            ("gateway.buffered", 1)
        );
        assert!(buffered.problems().is_empty(), "{:?}", buffered.problems());
        assert!(
            buffered
                .residual
                .as_ref()
                .and_then(timing::Distribution::maximum)
                .is_some_and(|bucket| bucket.highest >= 200_000_000 && bucket.lowest < 290_000_000),
            "the residual still subtracts only the provider wait"
        );
    }
}
