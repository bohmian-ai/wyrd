//! The application side of the Bifrost experiments: public-client writes,
//! OTLP exports, and queries against the running server, and what each
//! closed loop observed.
//!
//! Every query is checked against its exact answer; every write resolves at
//! its durable acknowledgement. Server evidence for a window comes from the
//! shared [`wyrd_testing::capacity::Window`], never from this module.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arrow::array::{AsArray, RecordBatch};
use arrow::datatypes::{DataType, Int64Type};
use num_traits::ToPrimitive;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use wyrd_benchmark::Observation;
use wyrd_client::bifrost::{BifrostClientError, BifrostOptions, TableConfig};
use wyrd_client::transport::trace::{benchmark_cohort, benchmark_headers, with_benchmark_labels};
use wyrd_client::{Bifrost, WyrdClient};
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryTerminalOutcome};
use wyrd_testing::release_server::LocalServer;
use wyrd_tonic::otlp::logs_service::logs_service_client::LogsServiceClient;
use wyrd_tonic::otlp::metrics_service::metrics_service_client::MetricsServiceClient;
use wyrd_tonic::otlp::trace_service::trace_service_client::TraceServiceClient;
use wyrd_tonic::prost::Message as _;
use wyrd_tonic::tonic::Request;
use wyrd_tonic::tonic::transport::Channel;
use wyrd_tonic::tonic_types::StatusExt as _;

use crate::query::Result;
use crate::query::logs::{self, Logs};
use crate::query::telemetry::{self, Telemetry};
use crate::query::ui::fixture::{Export, Journey};
use crate::query::workload::{self, Case, Fixture, Rows};

/// Oracle's production queue places.
pub const QUEUE_PLACES: usize = 1_000;

/// Stable code of the queue-full refusal, the one admission refusal the
/// experiments declare, and only during deliberate overload.
pub const QUEUE_FULL: &str = "WYRD_VALA_429_QUERY_QUEUE_FULL";

/// Stable code a query whose rows differ from the exact answer counts under.
pub const WRONG_RESULT: &str = "wrong-result";

/// How long the queue may take to fill or to empty.
const QUEUE_SETTLE: Duration = Duration::from_secs(60);

/// How long the query sent into the full queue may take to be refused.
const OVERFLOW_WAIT: Duration = Duration::from_secs(30);

/// A closed benchmark case and the phase that admitted a request.
pub type Labels = (&'static str, &'static str);

/// What a closed loop admits under: the stop after which it admits nothing
/// and counts completions as late, and the benchmark labels its requests
/// carry.
#[derive(Debug, Clone, Copy, Default)]
pub struct Admission {
    /// The admission stop; `None` admits until the loop's own end.
    pub stop: Option<Instant>,
    /// The labels of every request, or `None` for unclassified work such
    /// as a fixture load.
    pub labels: Option<Labels>,
}

impl Admission {
    /// A measured loop's admission: until `stop`, labelled `labels`.
    pub const fn measured(stop: Instant, labels: Labels) -> Self {
        Self {
            stop: Some(stop),
            labels: Some(labels),
        }
    }

    /// Whether a request may still be admitted.
    pub fn open(&self) -> bool {
        self.stop.is_none_or(|stop| Instant::now() < stop)
    }

    /// Whether a completion now is after the stop.
    fn late(&self) -> bool {
        self.stop.is_some_and(|stop| Instant::now() >= stop)
    }

    /// Runs `future` with this admission's labels on its requests.
    pub async fn labelled<F: Future>(self, future: F) -> F::Output {
        match self.labels {
            Some((case, phase)) => with_benchmark_labels(case, phase, future).await,
            None => future.await,
        }
    }
}

/// What one closed loop observed.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Latency of every successful request, microseconds, late ones
    /// included.
    pub latencies_us: Vec<u64>,
    /// Failed requests by stable error code, `wrong-result`, or terminal.
    pub errors: BTreeMap<String, u64>,
    /// Rows durably acknowledged by a write loop, late ones included.
    pub rows: u64,
    /// Encoded OTLP protobuf bytes of the acknowledged export requests,
    /// before transport framing and without compression; zero for native
    /// writes. Late ones included.
    pub wire_bytes: u64,
    /// Busy refusals retried after the server's retry delay; each wrote
    /// nothing and its rows were sent again.
    pub busy: u64,
    /// Successful requests that completed after the admission stop.
    pub late: u64,
    /// Rows of the late requests.
    pub late_rows: u64,
    /// Encoded bytes of the late requests.
    pub late_wire_bytes: u64,
}

impl Outcome {
    /// Failed requests of every code.
    pub fn error_count(&self) -> u64 {
        self.errors.values().sum()
    }

    /// Successful requests that completed by the admission stop: the
    /// measured work.
    pub fn measured(&self) -> u64 {
        self.latencies_us.len() as u64 - self.late
    }

    /// Requests the server answered successfully, late ones included: every
    /// success and every query whose rows were wrong.
    pub fn answered(&self) -> u64 {
        self.latencies_us.len() as u64 + self.errors.get(WRONG_RESULT).copied().unwrap_or(0)
    }

    /// Records one success of `rows` rows and `wire` bytes, sent at `sent`,
    /// late when it completed after `admission`'s stop.
    pub fn succeeded(&mut self, admission: &Admission, sent: Instant, rows: u64, wire: u64) {
        self.latencies_us.push(micros(sent));
        self.rows += rows;
        self.wire_bytes += wire;
        if admission.late() {
            self.late += 1;
            self.late_rows += rows;
            self.late_wire_bytes += wire;
        }
    }

    /// Folds another client's results into this one.
    fn merge(&mut self, other: Self) {
        self.latencies_us.extend(other.latencies_us);
        self.rows += other.rows;
        self.wire_bytes += other.wire_bytes;
        self.busy += other.busy;
        self.late += other.late;
        self.late_rows += other.late_rows;
        self.late_wire_bytes += other.late_wire_bytes;
        for (code, count) in other.errors {
            *self.errors.entry(code).or_default() += count;
        }
    }
}

/// The ingest path a write loop sends through: the public Bifrost writer or
/// one OTLP collector service.
#[derive(Clone)]
pub enum Sender {
    /// Native Arrow writes of `fixture` rows, request `n` into
    /// `tables[n % tables.len()]`.
    Native {
        /// The public writer every table is registered through.
        writer: Arc<Bifrost>,
        /// The tables written, one request per table in turn.
        tables: Arc<[String]>,
        /// The rows' generator.
        fixture: Fixture,
    },
    /// Telemetry spans through the trace service into `bifrost.traces.spans`.
    Spans(Otlp, Telemetry),
    /// Bulky Kubernetes logs through the logs service into
    /// `bifrost.logs.records`.
    Logs(Otlp, Logs),
    /// The `ui-sql` journey's spans, logs and metrics, one export request
    /// per index.
    Ui(Otlp, Journey),
}

/// The most closed-loop writers any step runs, and so the HTTP/2
/// connections [`Otlp::connect`] opens: one per writer, as that many
/// independent OpenTelemetry SDK exporters would hold.
pub const OTLP_CONNECTIONS: usize = 64;

/// The server's OTLP gRPC collector, reached with the client's exchanged
/// bearer as an application's OpenTelemetry SDK exporter would.
///
/// Holds [`OTLP_CONNECTIONS`] connections opened before any window and
/// sends on the one its `slot` selects, so concurrent writers never share an
/// HTTP/2 connection's single dispatch task.
#[derive(Clone)]
pub struct Otlp {
    /// The connected gRPC channels, one HTTP/2 connection each.
    channels: Arc<[Channel]>,
    /// The index of the channel this handle sends on.
    slot: usize,
    /// The tenant clients whose bearers the exports present, one per
    /// request in turn, as one collector forwarding many tenants' telemetry.
    clients: Arc<[WyrdClient]>,
}

impl Otlp {
    /// Opens [`OTLP_CONNECTIONS`] connections to the gRPC endpoint of
    /// `clients`, each established before this returns; request `n`
    /// presents the bearer of `clients[n % clients.len()]`.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty `clients`, or the endpoint or
    /// connection failure.
    pub async fn connect(clients: &[WyrdClient]) -> Result<Self> {
        let first = clients
            .first()
            .ok_or("an OTLP collector needs a tenant client")?;
        Ok(Self {
            channels: channels(first.grpc_url(), OTLP_CONNECTIONS).await?,
            slot: 0,
            clients: clients.into(),
        })
    }

    /// This collector on its `writer`th connection, wrapping past
    /// [`OTLP_CONNECTIONS`].
    #[must_use]
    fn on_connection(&self, writer: usize) -> Self {
        Self {
            slot: writer % self.channels.len(),
            ..self.clone()
        }
    }

    /// The channel this handle sends on.
    fn channel(&self) -> Channel {
        self.channels[self.slot].clone()
    }

    /// The `x-wyrd-access-token` value of the current bearer of the tenant
    /// client that sends `request`.
    ///
    /// # Errors
    ///
    /// Returns `bearer` when no bearer can be exchanged.
    async fn token(&self, request: i64) -> std::result::Result<String, String> {
        let tenant = usize::try_from(request).unwrap_or_default() % self.clients.len();
        let bearer = self.clients[tenant]
            .auth()
            .bearer()
            .await
            .map_err(|_| "bearer".to_owned())?;
        Ok(format!("Bearer {}", bearer.expose()))
    }
}

impl Sender {
    /// A native writer of `fixture` rows into `tables`, each registered
    /// through the public client in order; request `n` writes
    /// `tables[n % tables.len()]`.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty `tables`, or the connection or
    /// registration failure.
    pub async fn native(client: &WyrdClient, tables: &[&str], fixture: Fixture) -> Result<Self> {
        if tables.is_empty() {
            return Err("a native writer needs a table".into());
        }
        let writer = Bifrost::connect_with(client, BifrostOptions::default()).await?;
        for table in tables {
            writer.use_table(TableConfig::from_arrow(table, workload::schema())?);
            writer.register().await?;
        }
        Ok(Self::Native {
            writer: Arc::new(writer),
            tables: tables.iter().map(|table| (*table).to_owned()).collect(),
            fixture,
        })
    }

    /// Rows per request: [`workload::REQUEST_ROWS`] for native writes, the
    /// SDK batch processors' export size for OTLP.
    #[must_use]
    pub const fn request_rows(&self) -> i64 {
        match self {
            Self::Native { .. } => workload::REQUEST_ROWS,
            Self::Spans(..) => telemetry::REQUEST_SPANS,
            Self::Logs(..) => logs::REQUEST_RECORDS,
            Self::Ui(..) => 1,
        }
    }

    /// This sender on its `writer`th OTLP connection; a native writer is
    /// unchanged.
    #[must_use]
    fn on_connection(&self, writer: usize) -> Self {
        match self {
            Self::Native { .. } => self.clone(),
            Self::Spans(otlp, fixture) => Self::Spans(otlp.on_connection(writer), *fixture),
            Self::Logs(otlp, fixture) => Self::Logs(otlp.on_connection(writer), *fixture),
            Self::Ui(otlp, journey) => Self::Ui(otlp.on_connection(writer), *journey),
        }
    }

    /// Sends rows `first..last` as one request and resolves at their durable
    /// acknowledgement with the encoded OTLP bytes sent (zero for native).
    ///
    /// # Errors
    ///
    /// Returns the refusal: its stable code (the client error code, the gRPC
    /// status code, or `partial-success` when an export dropped rows) and,
    /// for a retryable busy refusal, the delay the server asked for.
    pub async fn send(&self, first: i64, last: i64) -> std::result::Result<u64, Refused> {
        match self {
            Self::Native {
                writer,
                tables,
                fixture,
            } => {
                let batch = fixture
                    .batch(first, last)
                    .map_err(|_| Refused::from("fixture".to_owned()))?;
                let request = usize::try_from(first / self.request_rows()).unwrap_or_default();
                writer
                    .write_batch(&tables[request % tables.len()], &batch)
                    .await
                    .map_err(|error| Refused::native(code(&error)))?;
                Ok(0)
            }
            Self::Spans(otlp, fixture) => {
                let mut observation = Observation::start(OTLP_EXPORT_ROOT, benchmark_cohort);
                let started = observation.now();
                let body = fixture.request(first, last);
                let encoded = body.encoded_len();
                observation.since("build", started);
                let started = observation.now();
                let token = otlp.token(first / self.request_rows()).await?;
                observation.since("token", started);
                let request = authorized(body, &token)?;
                let started = observation.now();
                let response = TraceServiceClient::new(otlp.channel())
                    .export(request)
                    .await;
                observation.since("export", started);
                observation.settle(&response);
                let rejected = response
                    .map_err(|status| Refused::otlp(&status))?
                    .into_inner()
                    .partial_success
                    .map_or(0, |partial| partial.rejected_spans);
                Ok(accepted(encoded, rejected)?)
            }
            Self::Logs(otlp, fixture) => {
                let mut observation = Observation::start(OTLP_EXPORT_ROOT, benchmark_cohort);
                let started = observation.now();
                let body = fixture.request(first, last);
                let encoded = body.encoded_len();
                observation.since("build", started);
                let started = observation.now();
                let token = otlp.token(first / self.request_rows()).await?;
                observation.since("token", started);
                let request = authorized(body, &token)?;
                let started = observation.now();
                let response = LogsServiceClient::new(otlp.channel()).export(request).await;
                observation.since("export", started);
                observation.settle(&response);
                let rejected = response
                    .map_err(|status| Refused::otlp(&status))?
                    .into_inner()
                    .partial_success
                    .map_or(0, |partial| partial.rejected_log_records);
                Ok(accepted(encoded, rejected)?)
            }
            Self::Ui(otlp, journey) => {
                let token = otlp.token(first / self.request_rows()).await?;
                let channel = otlp.channel();
                let (encoded, rejected) = match journey.export(first) {
                    Export::Spans(body) => (
                        body.encoded_len(),
                        TraceServiceClient::new(channel)
                            .export(authorized(body, &token)?)
                            .await
                            .map_err(|status| Refused::otlp(&status))?
                            .into_inner()
                            .partial_success
                            .map_or(0, |partial| partial.rejected_spans),
                    ),
                    Export::Logs(body) => (
                        body.encoded_len(),
                        LogsServiceClient::new(channel)
                            .export(authorized(body, &token)?)
                            .await
                            .map_err(|status| Refused::otlp(&status))?
                            .into_inner()
                            .partial_success
                            .map_or(0, |partial| partial.rejected_log_records),
                    ),
                    Export::Metrics(body) => (
                        body.encoded_len(),
                        MetricsServiceClient::new(channel)
                            .export(authorized(body, &token)?)
                            .await
                            .map_err(|status| Refused::otlp(&status))?
                            .into_inner()
                            .partial_success
                            .map_or(0, |partial| partial.rejected_data_points),
                    ),
                };
                Ok(accepted(encoded, rejected)?)
            }
        }
    }

    /// Sends from `writers` concurrent closed-loop senders, each taking the
    /// next [`Self::request_rows`] rows from the shared `cursor`, until the
    /// cursor reaches `end` or `admission` stops; each request carries
    /// `admission`'s labels on every attempt, and one completing after its
    /// stop is late.
    ///
    /// The cursor only grows, so every request carries fresh identities and
    /// a later loop never repeats an earlier one's rows as a retry. A busy
    /// refusal wrote nothing, so the sender waits the server's retry delay
    /// and sends the same rows again, as an OTLP exporter or an application
    /// does; it is counted in [`Outcome::busy`], never as an error.
    pub async fn closed_loop(
        &self,
        cursor: &Arc<AtomicI64>,
        end: i64,
        writers: usize,
        admission: Admission,
    ) -> Outcome {
        let chunk = self.request_rows();
        let mut tasks = JoinSet::new();
        for writer in 0..writers {
            let (sender, cursor) = (self.on_connection(writer), Arc::clone(cursor));
            tasks.spawn(async move {
                let mut outcome = Outcome::default();
                while admission.open() {
                    let first = cursor.fetch_add(chunk, Ordering::Relaxed);
                    if first >= end {
                        break;
                    }
                    let last = (first + chunk).min(end);
                    loop {
                        let sent = Instant::now();
                        match admission.labelled(sender.send(first, last)).await {
                            Ok(wire) => outcome.succeeded(
                                &admission,
                                sent,
                                (last - first).cast_unsigned(),
                                wire,
                            ),
                            Err(Refused {
                                retry_after: Some(delay),
                                ..
                            }) if admission.open() => {
                                outcome.busy += 1;
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            Err(refused) => {
                                *outcome.errors.entry(refused.code).or_default() += 1;
                            }
                        }
                        break;
                    }
                }
                outcome
            });
        }
        join(tasks).await
    }
}

/// The driver's benchmark root of one OTLP export attempt, from building its
/// request until its decoded response or refusal.
pub const OTLP_EXPORT_ROOT: &str = "client.otlp.export";

/// [`OTLP_EXPORT_ROOT`] with its disjoint components, as a driver root a
/// write window diagnoses: `build` makes the fixture's request and sizes it,
/// `token` reads the cached bearer token, and `export` is the gRPC call from
/// handing the request to the channel until its decoded response, so it
/// holds encoding, transmission, the server's handling, and response delivery.
pub const OTLP_DRIVER_ROOT: (&str, bool, &[&str]) =
    (OTLP_EXPORT_ROOT, false, &["build", "token", "export"]);

/// The delay the server advertises for a busy ingest refusal (`Retry-After`
/// and `retry-after-ms`), used once the native client's own bounded busy
/// retries are spent.
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(1);

/// The stable code of a busy ingest refusal.
const INGEST_BUSY: &str = "WYRD_VALA_429_INGEST_BUSY";

/// One request the server refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The stable code the refusal is counted by.
    pub code: String,
    /// The delay the server asked the client to wait before resending the
    /// same rows; `None` when the refusal is not a retryable busy one.
    pub retry_after: Option<Duration>,
}

impl Refused {
    /// A native client refusal; busy carries the server's advertised delay.
    fn native(code: String) -> Self {
        let retry_after = (code == INGEST_BUSY).then_some(BUSY_RETRY_DELAY);
        Self { code, retry_after }
    }

    /// An OTLP export refusal, retryable exactly when the status carries
    /// `google.rpc.RetryInfo`, as the OTLP exporter specification reads it.
    fn otlp(status: &wyrd_tonic::tonic::Status) -> Self {
        Self {
            code: format!("{:?}", status.code()),
            retry_after: status
                .get_details_retry_info()
                .and_then(|retry| retry.retry_delay),
        }
    }
}

impl From<String> for Refused {
    fn from(code: String) -> Self {
        Self {
            code,
            retry_after: None,
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.code)
    }
}

/// The encoded size of an acknowledged export, or `partial-success` when it
/// dropped rows.
fn accepted(encoded: usize, rejected: i64) -> std::result::Result<u64, String> {
    if rejected > 0 {
        Err("partial-success".to_owned())
    } else {
        Ok(encoded.to_u64().unwrap_or(u64::MAX))
    }
}

/// What the deliberate overload observed.
#[derive(Debug, Default)]
pub struct Overload {
    /// Highest `oracle_queries_queued` seen while filling.
    pub queued: usize,
    /// Whether the query sent into the full queue was refused with
    /// [`QUEUE_FULL`].
    pub overflow_refused: bool,
    /// What the overflow query observed: its error code, `answered`, or
    /// `queued` when it waited past [`OVERFLOW_WAIT`].
    pub overflow: String,
    /// Seconds for the queue to empty after the waiters disconnected and
    /// the holders released their slots, or
    /// `None` when it did not within [`QUEUE_SETTLE`].
    pub drained_seconds: Option<f64>,
}

/// The public query handle, the fixture under test, and its exact answers.
pub struct Bench {
    /// Public query handle every query client shares.
    queries: Arc<Bifrost>,
    /// Fixture size under test.
    fixture: Fixture,
    /// Exact answer of every aggregate variant, computed once.
    answers: Arc<BTreeMap<Case, Vec<Rows>>>,
}

impl Bench {
    /// Opens the query handle and computes the exact answers of `cases`.
    pub fn new(client: &WyrdClient, fixture: Fixture, cases: &[Case]) -> Self {
        let answers = cases
            .iter()
            .filter(|case| **case != Case::Selective)
            .map(|case| {
                let variants = (0..case.variants())
                    .map(|variant| case.expected(fixture, variant))
                    .collect();
                (*case, variants)
            })
            .collect();
        Self {
            queries: Arc::new(Bifrost::query_only(client)),
            fixture,
            answers: Arc::new(answers),
        }
    }

    /// The public query handle.
    pub fn queries(&self) -> Arc<Bifrost> {
        Arc::clone(&self.queries)
    }

    /// The statement and exact answer of `case` for `sequence`: selective
    /// answers are computed per id, aggregate answers come from the
    /// precomputed table.
    pub fn question(&self, case: Case, sequence: u64) -> (String, Rows) {
        let expected = match self.answers.get(&case) {
            Some(variants) => {
                variants[(sequence % case.variants()).to_usize().unwrap_or(0)].clone()
            }
            None => case.expected(self.fixture, sequence),
        };
        (case.sql(self.fixture, sequence), expected)
    }

    /// Runs `clients` closed-loop clients of `case` under `admission`, each
    /// taking the next statement from the shared `sequence`.
    pub async fn drive(
        self: &Arc<Self>,
        case: Case,
        clients: usize,
        admission: Admission,
        sequence: &Arc<AtomicU64>,
    ) -> Outcome {
        let bench = Arc::clone(self);
        self.drive_with(clients, admission, sequence, move |next| {
            bench.question(case, next)
        })
        .await
    }

    /// Runs `clients` closed-loop clients until `admission` stops, each
    /// asking, under its labels, the statement and exact answer `question`
    /// gives the next value of the shared `sequence`; an answer after the
    /// stop is late.
    pub async fn drive_with(
        &self,
        clients: usize,
        admission: Admission,
        sequence: &Arc<AtomicU64>,
        question: impl Fn(u64) -> (String, Rows) + Send + Sync + 'static,
    ) -> Outcome {
        let question = Arc::new(question);
        let mut tasks = JoinSet::new();
        for _ in 0..clients {
            let (queries, sequence, question) = (
                Arc::clone(&self.queries),
                Arc::clone(sequence),
                Arc::clone(&question),
            );
            tasks.spawn(async move {
                let mut outcome = Outcome::default();
                while admission.open() {
                    let next = sequence.fetch_add(1, Ordering::Relaxed);
                    let (sql, expected) = question(next);
                    let sent = Instant::now();
                    match admission.labelled(ask(&queries, sql, &expected)).await {
                        Ok(()) => outcome.succeeded(&admission, sent, 0, 0),
                        Err(error) => *outcome.errors.entry(error).or_default() += 1,
                    }
                }
                outcome
            });
        }
        join(tasks).await
    }

    /// Fills Oracle's queue and sends one more query.
    ///
    /// Holders first occupy every execution slot with a streaming scan they
    /// stop reading; waiters then queue until `oracle_queries_queued` reaches
    /// [`QUEUE_PLACES`]; one more query must be refused as queue-full.
    /// Once the waiters disconnect and the holders release their slots, the
    /// load has stopped, and the queue, including whatever other clients
    /// queued behind the holders meanwhile, must empty.
    ///
    /// # Errors
    ///
    /// Returns scrape failures.
    pub async fn overload_queue(&self, server: &LocalServer) -> Result<Overload> {
        let slots = server
            .metrics()
            .await?
            .sum("bifrost_oracle_local_slot_units", &["kind=\"limit\""])
            .to_usize()
            .unwrap_or(0);
        let release = CancellationToken::new();
        let mut holders = JoinSet::new();
        for _ in 0..slots {
            let (queries, release) = (Arc::clone(&self.queries), release.clone());
            holders.spawn(async move {
                let request = BifrostQueryRequest {
                    sql: format!("SELECT event_id FROM {}", workload::TABLE),
                    deadline_ms: None,
                    params: Vec::new(),
                };
                if let Ok(mut stream) = queries.query(&request).await {
                    let _ = stream.next_batch().await;
                    release.cancelled().await;
                }
            });
        }
        // A waiter that reaches a free slot before the holders take them all
        // is answered and never queues, so seat every holder first.
        let seating = Instant::now();
        while seating.elapsed() < QUEUE_SETTLE {
            let used = server
                .metrics()
                .await?
                .sum("bifrost_oracle_local_slot_units", &["kind=\"used\""])
                .to_usize()
                .unwrap_or(0);
            if used >= slots {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut waiters = JoinSet::new();
        for sequence in 0..QUEUE_PLACES as u64 {
            let (queries, (sql, expected)) = (
                Arc::clone(&self.queries),
                self.question(Case::Selective, sequence),
            );
            waiters.spawn(async move { ask(&queries, sql, &expected).await });
        }
        let mut overload = Overload::default();
        let filling = Instant::now();
        while overload.queued < QUEUE_PLACES && filling.elapsed() < QUEUE_SETTLE {
            tokio::time::sleep(Duration::from_millis(100)).await;
            overload.queued = overload.queued.max(queued(server).await?);
        }
        let (sql, expected) = self.question(Case::Selective, u64::MAX);
        overload.overflow =
            match tokio::time::timeout(OVERFLOW_WAIT, ask(&self.queries, sql, &expected)).await {
                Ok(Ok(())) => "answered".to_owned(),
                Ok(Err(error)) => error,
                Err(_) => "queued".to_owned(),
            };
        overload.overflow_refused = overload.overflow == QUEUE_FULL;
        waiters.abort_all();
        while waiters.join_next().await.is_some() {}
        release.cancel();
        let draining = Instant::now();
        while draining.elapsed() < QUEUE_SETTLE {
            if queued(server).await? == 0 {
                overload.drained_seconds = Some(draining.elapsed().as_secs_f64());
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        while holders.join_next().await.is_some() {}
        Ok(overload)
    }
}

/// Queries Oracle reports waiting.
///
/// # Errors
///
/// Returns scrape failures.
async fn queued(server: &LocalServer) -> Result<usize> {
    Ok(server
        .metrics()
        .await?
        .sum("oracle_queries_queued", &[])
        .to_usize()
        .unwrap_or(0))
}

/// Sends one query with the server's default deadline, reads it to its
/// terminal, and compares its rows with `expected`.
///
/// # Errors
///
/// Returns the stable error code, the failed terminal's code, or
/// [`WRONG_RESULT`].
pub async fn ask(
    queries: &Bifrost,
    sql: String,
    expected: &Rows,
) -> std::result::Result<(), String> {
    let request = BifrostQueryRequest {
        sql,
        deadline_ms: None,
        params: Vec::new(),
    };
    let mut stream = queries
        .query(&request)
        .await
        .map_err(|error| code(&error))?;
    let mut rows = Vec::new();
    while let Some(batch) = stream.next_batch().await.map_err(|error| code(&error))? {
        rows.extend(int_rows(&batch).map_err(|_| "non-integer column".to_owned())?);
    }
    match stream.terminal() {
        Some(terminal) if terminal.outcome == QueryTerminalOutcome::Success => {
            if rows == *expected {
                Ok(())
            } else {
                Err(WRONG_RESULT.to_owned())
            }
        }
        Some(terminal) => Err(match &terminal.error {
            Some(error) => format!("{:?}", error.code),
            None => format!("{:?}", terminal.outcome),
        }),
        None => Err("no-terminal".to_owned()),
    }
}

/// The stable code a client error projects to.
pub fn code(error: &BifrostClientError) -> String {
    tracing::debug!(%error, "benchmark request failed");
    wyrd_spec::error::WyrdError::from(error).code().to_owned()
}

/// Casts every column of `batch` to `i64` and returns its rows.
///
/// # Errors
///
/// Returns the cast error for a column that is not integral.
fn int_rows(batch: &RecordBatch) -> std::result::Result<Rows, arrow::error::ArrowError> {
    let columns = batch
        .columns()
        .iter()
        .map(|column| arrow::compute::cast(column, &DataType::Int64))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let columns: Vec<_> = columns
        .iter()
        .map(AsArray::as_primitive::<Int64Type>)
        .collect();
    Ok((0..batch.num_rows())
        .map(|row| columns.iter().map(|column| column.value(row)).collect())
        .collect())
}

/// Waits for every task and merges their results; a panicked task counts as
/// one `panicked` error.
pub async fn join(mut tasks: JoinSet<Outcome>) -> Outcome {
    let mut total = Outcome::default();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(outcome) => total.merge(outcome),
            Err(_) => *total.errors.entry("panicked".to_owned()).or_default() += 1,
        }
    }
    total
}

/// Microseconds since `sent`.
pub fn micros(sent: Instant) -> u64 {
    u64::try_from(sent.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// `count` channels to `url`, each its own eagerly connected HTTP/2
/// connection.
///
/// # Errors
///
/// Returns the endpoint or connection failure.
async fn channels(url: &str, count: usize) -> Result<Arc<[Channel]>> {
    let endpoint = Channel::from_shared(url.to_owned())?;
    let mut channels = Vec::with_capacity(count);
    for _ in 0..count {
        channels.push(endpoint.connect().await?);
    }
    Ok(channels.into())
}

/// Wraps `body` in a gRPC request carrying the `x-wyrd-access-token` bearer
/// and, inside [`with_benchmark_labels`], the benchmark case and phase the
/// server classifies its timing by; outside a labelled scope it carries
/// only the bearer.
///
/// # Errors
///
/// Returns `bearer` when it is not a valid metadata value, or `benchmark
/// labels` when a label is not one.
fn authorized<T>(body: T, token: &str) -> std::result::Result<Request<T>, String> {
    let mut request = Request::new(body);
    let metadata = request.metadata_mut();
    metadata.insert(
        "x-wyrd-access-token",
        token.parse().map_err(|_| "bearer".to_owned())?,
    );
    for (name, value) in benchmark_headers() {
        metadata.insert(
            name,
            value.parse().map_err(|_| "benchmark labels".to_owned())?,
        );
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use wyrd_client::transport::trace::with_benchmark_labels;
    use wyrd_tonic::otlp::logs_service::ExportLogsServiceRequest;
    use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
    use wyrd_tonic::tonic::Request;

    use super::{Admission, Outcome, accepted, authorized, channels};

    /// The OTLP sender set opens one distinct HTTP/2 connection per writer,
    /// every one established before it returns, so concurrent writers never
    /// share a connection's dispatch task.
    ///
    /// # Panics
    ///
    /// Panics when the endpoint accepts fewer or more connections than
    /// channels were opened.
    #[tokio::test]
    async fn otlp_channels_are_distinct_eager_connections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local listener");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let opened = channels(&url, 8).await.expect("eight connections");
        let mut accepted = Vec::new();
        while let Ok(Ok((socket, _))) =
            tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
        {
            accepted.push(socket);
        }
        assert_eq!((opened.len(), accepted.len()), (8, 8));
    }

    /// The `(bearer, case, phase)` metadata `request` carries.
    fn metadata<T>(request: &Request<T>) -> [Option<String>; 3] {
        [
            "x-wyrd-access-token",
            "x-wyrd-benchmark-case",
            "x-wyrd-benchmark-phase",
        ]
        .map(|name| {
            request
                .metadata()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
    }

    /// Raw OTLP span and log exports carry the bearer plus the case and
    /// phase their labelled scope declares, in every phase, so the server
    /// times them in the cohort the driver expects; outside a scope they
    /// carry the bearer alone.
    ///
    /// # Panics
    ///
    /// Panics when a label is dropped, altered, or leaks out of its scope.
    #[tokio::test]
    async fn otlp_exports_carry_their_scoped_labels() {
        let owned = |values: [&str; 3]| values.map(|value| Some(value.to_owned()));
        for phase in ["warmup", "repetition-2", "capacity", "overload", "recovery"] {
            let spans = with_benchmark_labels("otlp-spans", phase, async {
                authorized(ExportTraceServiceRequest::default(), "bearer-1")
            })
            .await
            .expect("a spans request");
            assert_eq!(metadata(&spans), owned(["bearer-1", "otlp-spans", phase]));
            let logs = with_benchmark_labels("otlp-logs", phase, async {
                authorized(ExportLogsServiceRequest::default(), "bearer-1")
            })
            .await
            .expect("a logs request");
            assert_eq!(metadata(&logs), owned(["bearer-1", "otlp-logs", phase]));
        }
        let bare = authorized(ExportLogsServiceRequest::default(), "bearer-1").expect("a request");
        assert_eq!(metadata(&bare), [Some("bearer-1".to_owned()), None, None]);
    }

    /// A request completing after the admission stop is late: its work
    /// leaves the measured counts while its latency stays in the cohort.
    ///
    /// # Panics
    ///
    /// Panics when a late completion is measured or dropped.
    #[test]
    fn completions_after_the_stop_are_late_and_kept() {
        let stopped = Admission::measured(Instant::now(), ("native-write", "repetition-1"));
        assert!(!stopped.open());
        let mut outcome = Outcome::default();
        outcome.succeeded(&Admission::default(), Instant::now(), 2, 20);
        outcome.succeeded(&stopped, Instant::now(), 3, 30);
        assert_eq!(
            (outcome.measured(), outcome.late, outcome.answered()),
            (1, 1, 2)
        );
        assert_eq!(
            (
                outcome.rows - outcome.late_rows,
                outcome.wire_bytes - outcome.late_wire_bytes
            ),
            (2, 20)
        );
    }

    /// Merged client outcomes keep every sample, row, wire byte, and error
    /// code, and an export that dropped rows is a `partial-success` failure.
    ///
    /// # Panics
    ///
    /// Panics when a merge loses evidence or a partial export is accepted.
    #[test]
    fn outcomes_merge_and_partial_exports_fail() {
        let mut total = Outcome {
            latencies_us: vec![1, 2],
            errors: [("wrong-result".to_owned(), 1)].into(),
            rows: 10,
            wire_bytes: 100,
            ..Outcome::default()
        };
        total.merge(Outcome {
            latencies_us: vec![3],
            errors: [
                ("wrong-result".to_owned(), 2),
                ("Unavailable".to_owned(), 1),
            ]
            .into(),
            rows: 5,
            wire_bytes: 50,
            ..Outcome::default()
        });
        assert_eq!(total.latencies_us, [1, 2, 3]);
        assert_eq!(
            (total.rows, total.wire_bytes, total.error_count()),
            (15, 150, 4)
        );
        assert_eq!(accepted(64, 0), Ok(64));
        assert_eq!(accepted(64, 1), Err("partial-success".to_owned()));
    }

    /// Busy refusals are retried after the server's delay and nothing else
    /// is: OTLP only with `RetryInfo`, native on the busy code once the
    /// client's own retries are spent.
    ///
    /// # Panics
    ///
    /// Panics when a refusal is classified against the server's contract.
    #[test]
    fn only_busy_refusals_carry_a_retry_delay() {
        use std::time::Duration;

        use super::{BUSY_RETRY_DELAY, INGEST_BUSY, Refused};
        use wyrd_tonic::tonic::{Code, Status};
        use wyrd_tonic::tonic_types::{ErrorDetails, StatusExt as _};

        let mut details = ErrorDetails::new();
        details.set_retry_info(Some(Duration::from_secs(1)));
        let busy = Status::with_error_details(Code::ResourceExhausted, "busy", details);
        assert_eq!(
            Refused::otlp(&busy).retry_after,
            Some(Duration::from_secs(1))
        );
        let full = Status::resource_exhausted("payload too large");
        assert_eq!(Refused::otlp(&full).retry_after, None);
        assert_eq!(
            Refused::native(INGEST_BUSY.to_owned()).retry_after,
            Some(BUSY_RETRY_DELAY)
        );
        assert_eq!(
            Refused::native("WYRD_VALA_413_PAYLOAD_TOO_LARGE".to_owned()).retry_after,
            None
        );
    }
}
