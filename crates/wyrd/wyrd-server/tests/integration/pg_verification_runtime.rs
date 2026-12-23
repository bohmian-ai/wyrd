//! Integration coverage for the supervised verification runtime against real
//! Postgres and a real bound server's Bifrost write path.
//!
//! Every test boots the production bound server (gRPC, Gate, Scribe), seeds
//! one tenant through [`VerificationFixture`], and composes a
//! [`VerificationRuntime`] on that server's own state with a scripted engine.
//! Coordination deadlines are PostgreSQL's, so a test that needs one to elapse
//! places the row itself in the past through the fixture. Results are staged
//! on a Scribe outbox writing to the server's own Scribe, wrapped in a
//! [`PublicationFault`] that records every submitted batch; execution state is
//! read back from `wyrd.verifier_executions` and audit from the tenant's retained
//! `bifrost.system.audit_log` history.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::Float64Array;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use datafusion::parquet::arrow::ArrowWriter;
use sha2::{Digest as _, Sha256};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::{Permission, PermissionSet};
use wyrd_server::scribe_outbox::ScribeWrite;
use wyrd_server::verification::authority::BackgroundAuthority;
use wyrd_server::verification::drift::DRIFT_INVALID;
use wyrd_server::verification::drift::DriftEngine;
use wyrd_server::verification::engines::EngineOutcome;
use wyrd_server::verification::fault::{PublicationFault, SentBatch};
use wyrd_server::verification::fitter::{BaselineFitter, FitGate};
use wyrd_server::verification::groups::GroupPoller;
use wyrd_server::verification::health::RuntimeCapability;
use wyrd_server::verification::results::{ResultPayloadBuilder, ResultRun};
use wyrd_server::verification::runner::{EngineScript, VERIFIER_UNAVAILABLE};
use wyrd_server::verification::scheduler::{GroupHandoff, VerificationScheduler};
use wyrd_server::verification::{CapabilityCrash, RuntimeLimits, VerificationRuntime};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::card::drift::DriftMethod;
use wyrd_spec::card::trigger::TriggerDuration;
use wyrd_spec::card::verifier::{Check, DriftBaselineState, OWNER_OCCURRENCE_KEY};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, FeatureName, GroupId, SlotName};
use wyrd_spec::vala::ids::TraceId;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::InputDeclaration;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, ExecutedRequirement, RequirementDetail, RequirementOutcome, RequirementResult,
};
use wyrd_spec::verification::state::ExecutionState;
use wyrd_spec::verification::{
    DriftReport, DriftVerdict, FeatureDriftReport, GroupEndSettings, GroupSource,
    VerificationError, VerificationVerdict,
};
use wyrd_sql::queries::drift_baselines::DriftBaselineQueue;
use wyrd_sql::queries::verification::{
    BindingActivation, BindingActivity, FrozenTarget, InactivityTimeout, NewBinding,
    binding_activity, project_bindings, record_machine_authentication,
};
use wyrd_sql::queries::verifier_executions::{
    GroupActivity, ScheduleOutcome, ScheduleTick, TerminalStatus, VerifierExecutionQueue,
};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::logs::LogCapture;
use wyrd_testing::verification::{ExecutionRow, VerificationFixture};

/// Upper bound on every wait for the runtime to make progress.
///
/// A due binding's occurrence is claimed only 30 seconds after its window
/// ends, so a scheduled-execution wait must outlast that claim delay.
const WAIT: Duration = Duration::from_mins(1);

/// Summary table every completed result ends with.
const RESULTS: &str = "bifrost.verification.results";

/// Output table every completed result's summary follows.
const OUTPUTS: &str = "bifrost.verification.execution_outputs";

/// History table execution events are projected into beside results.
const EVENTS: &str = "bifrost.verification.execution_events";

/// One bound server, one seeded tenant, and the controls a runtime is built with.
struct Harness {
    /// The production bound server whose Scribe receives results.
    server: WyrdTestServer,
    /// Seeded verification state of the fixture tenant.
    seed: VerificationFixture,
    /// Active Service Card the executions verify.
    subject: CardUid,
    /// Active Custom Drift Verifier Card the executions run.
    verifier: CardUid,
    /// Superuser pool for execution-state assertions and fault injection.
    assertion: PgPool,
    /// Faults and the submitted-batch record every runtime writes through.
    fault: PublicationFault,
}

impl Harness {
    /// Boot a bound server and seed its fixture tenant with one subject and
    /// one Verifier.
    ///
    /// # Panics
    /// Panics when the server, seeding, or the audit floor read fails.
    async fn start() -> Self {
        Self::start_with(true).await
    }

    /// Boot a bound server and seed its fixture tenant, with every built-in
    /// table when `tables` holds and with none otherwise, so a test can
    /// observe a tenant whose span table no export has created yet.
    ///
    /// # Panics
    /// Panics when the server, seeding, or the audit floor read fails.
    async fn start_with(tables: bool) -> Self {
        let server = WyrdTestServer::builder()
            .start_bound()
            .await
            .expect("bound server starts");
        let tenant = server.pg_fixture().data_tenant_id();
        let (seed, subject, verifier) = seed_tenant(&server, tenant, tables).await;
        let assertion = server
            .pg_fixture()
            .superuser_pool()
            .expect("fixture exposes a superuser pool");
        Self {
            server,
            seed,
            subject,
            verifier,
            assertion,
            fault: PublicationFault::default(),
        }
    }

    /// Runtime bounds fast enough for tests: short polls and backoff, and a
    /// one-minute lease a test can expire in the database.
    fn limits() -> RuntimeLimits {
        RuntimeLimits {
            lease: Duration::from_mins(1),
            execution_timeout: Duration::from_secs(20),
            drain_grace: Duration::from_secs(10),
            poll_interval: Duration::from_millis(50),
            restart_backoff: Duration::from_millis(300),
            ..RuntimeLimits::default()
        }
    }

    /// Compose a full runtime writing results through this server's Scribe
    /// wrapped in the harness's [`PublicationFault`].
    ///
    /// # Panics
    /// Panics when the runtime cannot compose.
    fn runtime(
        &self,
        limits: &RuntimeLimits,
        script: &EngineScript,
        crash: &CapabilityCrash,
    ) -> VerificationRuntime {
        VerificationRuntime::builder(self.server.state())
            .limits(*limits)
            .engine_script(script.clone())
            .publication_fault(self.fault.clone())
            .crash_switch(crash.clone())
            .build()
            .expect("the runtime composes")
    }

    /// Spawn a full runtime with `script` and no crash; returns its stop
    /// token and task.
    fn spawn(&self, limits: &RuntimeLimits, script: &EngineScript) -> RunningRuntime {
        RunningRuntime::spawn(self.runtime(limits, script, &CapabilityCrash::default()))
    }

    /// Accept one caller submission of the harness Verifier about the
    /// harness subject, with no inputs, into the queue.
    ///
    /// Scripted engine outcomes replace the engine, so the inputs are never
    /// read.
    ///
    /// # Panics
    /// Panics when the queue does not accept the submission.
    async fn submit(&self) -> ExecutionId {
        self.seed
            .submit(&self.verifier, &self.subject, BTreeMap::new())
            .await
            .expect("submission is accepted")
    }

    /// Schedule `verifier` for a fresh active owner and return the execution
    /// the scheduler creates for its now-due occurrence.
    ///
    /// The scheduler claims an occurrence 30 seconds after its window ends,
    /// so this waits up to [`WAIT`]; a runtime must be running.
    ///
    /// # Panics
    /// Panics when the owner, binding, or activation write fails, or no new
    /// execution appears within [`WAIT`].
    async fn schedule(&self, owner: &str, verifier: &CardUid) -> ExecutionId {
        let before = self.seed.executions().await.expect("executions read");
        let (owner, principal) = self.seed.service(owner).await.expect("owner registers");
        let binding = self
            .seed
            .bind_schedule(&owner, &owner, verifier, "0 2 * * *", Vec::new())
            .await
            .expect("binding projects");
        self.seed
            .activate(principal, &owner)
            .await
            .expect("owner activates");
        self.make_due(binding).await;
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let created = self
                .seed
                .executions()
                .await
                .expect("executions read")
                .into_iter()
                .find(|execution| !before.contains(execution));
            if let Some(execution) = created {
                return execution;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the scheduled occurrence never created an execution"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Bring `binding`'s schedule cursor due in the database.
    ///
    /// # Panics
    /// Panics when the update fails.
    async fn make_due(&self, binding: BindingId) {
        self.seed
            .make_binding_due(binding)
            .await
            .expect("binding is due");
    }

    /// Bring `execution`'s lease or retry deadline due in the database.
    ///
    /// The queue's deadlines are PostgreSQL's, so a test that needs one to
    /// elapse moves the row instead of a process clock.
    ///
    /// # Panics
    /// Panics when the update fails.
    async fn expire(&self, execution: ExecutionId) {
        self.seed
            .expire_deadlines(execution)
            .await
            .expect("deadlines expire");
    }

    /// Poll `execution` until `done` holds, returning its final state.
    ///
    /// # Panics
    /// Panics when `done` never holds within [`WAIT`].
    async fn wait_execution(
        &self,
        execution: ExecutionId,
        done: impl Fn(&ExecutionRow) -> bool,
    ) -> ExecutionRow {
        wait_execution_in(&self.seed, execution, done).await
    }

    /// The destination table of every result batch the runtime submitted to
    /// Scribe once its outbox settles, in submission order, resends included.
    /// Execution history batches are projected independently of results and
    /// are left out.
    async fn writes(&self) -> Vec<String> {
        self.fault
            .sent()
            .await
            .into_iter()
            .map(|sent| sent.table)
            .filter(|table| table != EVENTS)
            .collect()
    }

    /// The status words the runtime recorded for `execution` once the outbox
    /// settles, ordered by occurrence, each submitted batch counted once.
    ///
    /// # Panics
    /// Panics when a submitted execution-events batch does not decode.
    async fn statuses(&self, execution: ExecutionId) -> Vec<String> {
        let mut batches = std::collections::HashSet::new();
        let mut statuses = Vec::new();
        for sent in sent_to(&self.fault, EVENTS).await {
            if !batches.insert(sent.batch_id) {
                continue;
            }
            let reader =
                arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(&sent.bytes), None)
                    .expect("a sent batch is an Arrow IPC stream");
            for batch in reader {
                let batch = batch.expect("the stream decodes");
                let text = |column: &str, row: usize| {
                    arrow::util::display::array_value_to_string(
                        batch.column_by_name(column).expect("the column is present"),
                        row,
                    )
                    .expect("the value renders")
                };
                for row in 0..batch.num_rows() {
                    if text("event", row) == "status"
                        && text("execution_id", row) == execution.to_string()
                    {
                        statuses.push((text("occurred_at", row), text("status", row)));
                    }
                }
            }
        }
        statuses.sort();
        statuses.into_iter().map(|(_, status)| status).collect()
    }

    /// Settle the runtime's result outbox, flush the server's Scribe, and
    /// count the tenant's durable rows per `namespace.table`.
    ///
    /// The runtime writes results through the fault outbox, which the
    /// server flush does not settle, so it settles first. Counts come from
    /// the published file list, so a replay Scribe deduplicated contributes
    /// no rows while a fresh batch does.
    ///
    /// # Panics
    /// Panics when staged results stay unwritten, or the flush or the
    /// file-list read fails.
    async fn durable_rows(&self) -> BTreeMap<String, i64> {
        self.fault.sent().await;
        self.server
            .flush_bifrost()
            .await
            .expect("Scribe flushes the published results");
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT namespace || '.' || table_name, SUM(row_count)::bigint \
             FROM vala.file_list WHERE data_tenant_id = $1 GROUP BY 1",
        )
        .bind(self.seed.tenant().as_uuid())
        .fetch_all(&self.assertion)
        .await
        .expect("durable row counts");
        rows.into_iter().collect()
    }

    /// Open a superuser transaction holding `SHARE` on `table`.
    ///
    /// Reads still proceed, but every insert or update of `table` blocks until
    /// the returned transaction ends. On `wyrd.verifier_executions` this parks
    /// a scheduler occurrence transaction at its enqueue and a runner claim
    /// transaction at its first update; on `wyrd.drift_baselines` it parks a
    /// fitter claim transaction. Each stays inside its uncommitted tenant
    /// transaction.
    ///
    /// # Panics
    /// Panics when the transaction or lock cannot be taken.
    async fn block_writes(&self, table: &'static str) -> Transaction<'static, Postgres> {
        let mut blocker = self.assertion.begin().await.expect("blocker begins");
        // `table` is a test-constant identifier, not caller input.
        sqlx::query(AssertSqlSafe(format!("LOCK TABLE {table} IN SHARE MODE")))
            .execute(&mut *blocker)
            .await
            .expect("table locks");
        blocker
    }

    /// Wait until a backend is blocked writing `table` and return its PID.
    ///
    /// Polls `pg_locks` for an ungranted `RowExclusiveLock`, so the caller
    /// knows the runtime is parked inside its tenant transaction.
    ///
    /// # Panics
    /// Panics when no writer blocks within [`WAIT`].
    async fn wait_blocked_writer(&self, table: &'static str) -> i32 {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_locks \
                 WHERE relation = $1::text::regclass \
                   AND mode = 'RowExclusiveLock' AND NOT granted \
                 LIMIT 1",
            )
            .bind(table)
            .fetch_optional(&self.assertion)
            .await
            .expect("lock waiters read");
            if let Some(pid) = pid {
                return pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no runtime write blocked on {table}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait until backend `pid` has left its transaction: it is idle in the
    /// pool or its connection is closed.
    ///
    /// Every open transaction holds its own `virtualxid` lock, which
    /// `pg_locks` shows to any role, so its absence proves the parked
    /// transaction ended by commit or rollback.
    ///
    /// # Panics
    /// Panics when the backend stays in a transaction past [`WAIT`].
    async fn wait_backend_settled(&self, pid: i32) {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let open: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks \
                 WHERE pid = $1 AND locktype = 'virtualxid')",
            )
            .bind(pid)
            .fetch_one(&self.assertion)
            .await
            .expect("backend locks read");
            if !open {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "backend {pid} never left its transaction"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The stored schedule cursor of `binding`.
    ///
    /// # Panics
    /// Panics when the binding cannot be read.
    async fn cursor(&self, binding: BindingId) -> Option<DateTime<Utc>> {
        sqlx::query_scalar(
            "SELECT next_run_at FROM wyrd.verification_bindings WHERE binding_id = $1",
        )
        .bind(binding.as_uuid())
        .fetch_one(&self.assertion)
        .await
        .expect("binding cursor reads")
    }

    /// Wait until a backend is blocked acquiring advisory lock `key` and
    /// return its PID.
    ///
    /// # Panics
    /// Panics when no backend blocks on `key` within [`WAIT`].
    async fn wait_advisory_waiter(&self, key: i64) -> i32 {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_locks \
                 WHERE locktype = 'advisory' AND classid = 0 AND objid = $1::oid \
                   AND NOT granted \
                 LIMIT 1",
            )
            .bind(key)
            .fetch_optional(&self.assertion)
            .await
            .expect("advisory waiters read");
            if let Some(pid) = pid {
                return pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no backend blocked on advisory lock {key}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The stored lease of `execution`: `(lease_token, lease_expires_at)`.
    ///
    /// # Panics
    /// Panics when the execution cannot be read.
    async fn lease(&self, execution: ExecutionId) -> (Option<Uuid>, Option<DateTime<Utc>>) {
        sqlx::query_as(
            "SELECT lease_token, lease_expires_at FROM wyrd.verifier_executions \
             WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.assertion)
        .await
        .expect("execution lease reads")
    }

    /// Record every committed update of a queue row from now on, as its
    /// status, through a test-only trigger. A
    /// rolled-back update records nothing, so [`Self::commits`] reads the
    /// transactions that actually committed.
    ///
    /// # Panics
    /// Panics when the log or its trigger cannot be installed.
    async fn log_commits(&self) {
        for statement in [
            "CREATE TABLE public.queue_commits (seq bigserial PRIMARY KEY, \
             execution_id uuid NOT NULL, status text NOT NULL)",
            "CREATE FUNCTION public.log_queue_commit() RETURNS trigger LANGUAGE plpgsql \
             SECURITY DEFINER AS $$ BEGIN INSERT INTO public.queue_commits \
             (execution_id, status) VALUES (NEW.execution_id, NEW.status); \
             RETURN NEW; END $$",
            "CREATE TRIGGER log_queue_commit AFTER UPDATE ON wyrd.verifier_executions \
             FOR EACH ROW EXECUTE FUNCTION public.log_queue_commit()",
        ] {
            sqlx::query(statement)
                .execute(&self.assertion)
                .await
                .expect("the commit log installs");
        }
    }

    /// Every update of `execution` [`Self::log_commits`] recorded, in commit
    /// order.
    ///
    /// # Panics
    /// Panics when the log cannot be read.
    async fn commits(&self, execution: ExecutionId) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT status FROM public.queue_commits WHERE execution_id = $1 ORDER BY seq",
        )
        .bind(execution.as_uuid())
        .fetch_all(&self.assertion)
        .await
        .expect("the commit log reads")
    }

    /// The accepted Bifrost state of `execution`.
    ///
    /// # Panics
    /// Panics when the state cannot be read or none was accepted.
    async fn state(&self, execution: ExecutionId) -> ExecutionState {
        self.seed
            .execution_state(self.server.state(), execution)
            .await
            .expect("the execution state reads")
            .expect("the execution has accepted state")
    }

    /// Assert `state` records a failure of `status` and `code` for the
    /// harness Verifier and subject, and no selected outcome.
    ///
    /// # Panics
    /// Panics when the state holds another decision or identity.
    fn assert_failure(&self, state: &ExecutionState, status: &str, code: &str) {
        let failure = state.failure.as_ref().expect("a failure is recorded");
        assert_eq!(
            (<&str>::from(failure.status), failure.error.code.as_str()),
            (status, code),
            "the canonical failure is recorded"
        );
        assert_eq!(state.terminal, None, "no outcome beside the failure");
        let identity = state.identity.as_ref().expect("the identity is recorded");
        assert_eq!(
            (
                identity.verifier.uid.as_ref(),
                identity.subject.uid.as_ref()
            ),
            (Some(&self.verifier), Some(&self.subject)),
            "the failure records the execution's identity"
        );
    }

    /// The number of retained outputs and the verdict of every retained
    /// summary naming `result_id`, once the result outbox has settled and
    /// Scribe has flushed.
    ///
    /// # Panics
    /// Panics when the outbox does not settle or a retained read fails.
    async fn retained_result(&self, result_id: &str) -> (usize, Vec<String>) {
        self.durable_rows().await;
        let read = async |sql: String| {
            self.server
                .retained_records(self.seed.tenant(), sql)
                .await
                .expect("the retained result reads")
        };
        let outputs = read(format!(
            "SELECT CAST(result_id AS VARCHAR) FROM {OUTPUTS} \
             WHERE CAST(result_id AS VARCHAR) = '{result_id}'"
        ))
        .await;
        let summaries = read(format!(
            "SELECT verdict FROM {RESULTS} WHERE CAST(result_id AS VARCHAR) = '{result_id}'"
        ))
        .await;
        (
            outputs.len(),
            summaries
                .into_iter()
                .map(|row| row[0].clone().unwrap_or_default())
                .collect(),
        )
    }
}

/// A spawned runtime and the token that stops it.
struct RunningRuntime {
    /// Cancels the runtime.
    stop: CancellationToken,
    /// The supervised runtime task.
    task: JoinHandle<()>,
}

impl RunningRuntime {
    /// Spawn `runtime` on the test's Tokio runtime.
    fn spawn(runtime: VerificationRuntime) -> Self {
        let stop = CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Self { stop, task }
    }

    /// Cancel the runtime and wait for its drain to finish.
    ///
    /// # Panics
    /// Panics when the runtime panics or does not return within [`WAIT`].
    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("the runtime drains within the wait")
            .expect("the runtime task does not panic");
    }
}

/// Provision `tenant`, with every built-in table when `tables` holds, and
/// register one subject Service and one Drift Verifier.
///
/// # Panics
/// Panics when any seed write fails.
async fn seed_tenant(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    tables: bool,
) -> (VerificationFixture, CardUid, CardUid) {
    if tables {
        server
            .ensure_builtin_tables_for_test(tenant)
            .await
            .expect("tenant receives every built-in table");
    }
    let seed = VerificationFixture::provision(server.state(), tenant)
        .await
        .expect("tenant provisions");
    let (subject, _) = seed.service("svc").await.expect("subject registers");
    let verifier = seed
        .drift_verifier("drift")
        .await
        .expect("verifier registers");
    (seed, subject, verifier)
}

/// Poll `execution` in `seed` until `done` holds.
///
/// An execution not yet readable counts as not done, so a caller can wait on
/// an identity the queue accepts asynchronously, such as an enqueue's.
///
/// # Panics
/// Panics when `done` never holds within [`WAIT`].
async fn wait_execution_in(
    seed: &VerificationFixture,
    execution: ExecutionId,
    done: impl Fn(&ExecutionRow) -> bool,
) -> ExecutionRow {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let row = seed.execution(execution).await.ok();
        if let Some(row) = row.as_ref().filter(|row| done(row)) {
            return row.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "execution never reached the expected state; last {row:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Poll `ready` until it holds.
///
/// # Panics
/// Panics when `ready` never holds within [`WAIT`].
async fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !ready() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// An outcome of the fixture Verifier's one `drift` requirement judged
/// `outcome` from `report`.
///
/// # Panics
/// Panics when the static requirement ID or drift check is invalid.
fn drift_outcome(
    verdict: VerificationVerdict,
    outcome: RequirementOutcome,
    report: DriftReport,
) -> ExecutedOutcome {
    ExecutedOutcome {
        verdict,
        requirements: vec![ExecutedRequirement {
            result: RequirementResult {
                lineage: None,
                id: drift_requirement(),
                step: None,
                item_index: None,
                iteration_index: None,
                statement: "The window does not drift.".to_owned(),
                outcome,
                reason: "scripted".to_owned(),
                actual: None,
                citations: Vec::new(),
                rejected_citations: Vec::new(),
                data: None,
                detail: Some(RequirementDetail::Drift(report)),
            },
            check: serde_json::from_value::<Check>(serde_json::json!({
                "kind": "drift", "on": "inputs.samples", "method": "Custom",
                "signal": { "kind": "Metric", "name": "latency_ms" },
                "condition": { "kind": "Above", "limit": 250.0 }
            }))
            .expect("the fixture drift check decodes"),
            provenance: None,
            tool_calls: Vec::new(),
        }],
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    }
}

/// A failed Drift outcome over two scored features, one drifting.
///
/// # Panics
/// Panics when a static feature name is invalid.
fn drifting_report() -> vala_verify::blocks::Retained<ExecutedOutcome> {
    let features = [
        ("latency", 3.0, DriftVerdict::Drift),
        ("tokens", 0.1, DriftVerdict::NoDrift),
    ]
    .into_iter()
    .map(|(name, score, verdict)| {
        let feature = FeatureName::new(name).expect("feature name");
        (
            feature.clone(),
            FeatureDriftReport {
                feature,
                score: Some(score),
                threshold: Some(1.0),
                verdict,
                evidence: None,
            },
        )
    })
    .collect::<BTreeMap<_, _>>();
    drift_outcome(
        VerificationVerdict::Failed,
        RequirementOutcome::Failed,
        DriftReport {
            method: DriftMethod::Custom,
            features,
            verdict: DriftVerdict::Drift,
        },
    )
    .into()
}

/// An inconclusive Drift outcome that scored no feature.
///
/// # Panics
/// Panics when the static drift check is invalid.
fn unscored_report() -> vala_verify::blocks::Retained<ExecutedOutcome> {
    drift_outcome(
        VerificationVerdict::Inconclusive,
        RequirementOutcome::Inconclusive,
        DriftReport {
            method: DriftMethod::Custom,
            features: BTreeMap::new(),
            verdict: DriftVerdict::Inconclusive,
        },
    )
    .into()
}

/// The requirement ID of the fixture Verifier's one drift check.
///
/// # Panics
/// Panics when the static ID is invalid.
fn drift_requirement() -> TaskId {
    TaskId::new("drift").expect("the fixture requirement ID is valid")
}

/// Whether `row` has reached `status`.
fn status(status: &'static str) -> impl Fn(&ExecutionRow) -> bool {
    move |row| row.status == status
}

/// The batches `fault` recorded for `table` once the outbox settles, in send
/// order.
async fn sent_to(fault: &PublicationFault, table: &str) -> Vec<SentBatch> {
    fault
        .sent()
        .await
        .into_iter()
        .filter(|sent| sent.table == table)
        .collect()
}

/// A completed Drift run writes its output and then its summary
/// through the internal result writer, completes with a result, and
/// records the runtime metrics.
///
/// # Panics
/// Panics when the run does not complete, the writes differ in order, kind,
/// or count, or a metric is missing.
#[tokio::test]
async fn completed_run_publishes_details_then_summary_and_records_metrics() {
    let metrics = wyrd_server::app::metrics::install_recorder().expect("recorder installs");
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(drifting_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let run = harness.submit().await;

    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 1);
    assert!(
        row.result_id.is_some(),
        "a completed run points at its result"
    );
    assert_eq!(row.error_code, None);
    assert_eq!(
        harness.writes().await,
        vec![OUTPUTS.to_owned(), RESULTS.to_owned()]
    );
    runtime.stop().await;

    let rendered = metrics.render();
    for name in [
        "wyrd_verification_queue_depth",
        "wyrd_verification_active_runs",
        "wyrd_verification_run_attempts_total",
        "wyrd_verification_run_duration_seconds",
        "wyrd_verification_capability_up",
    ] {
        assert!(rendered.contains(name), "{name} is exported:\n{rendered}");
    }
    assert!(
        rendered.contains(r#"wyrd_verification_run_attempts_total{mode="queued"} 1"#),
        "{rendered}"
    );
}

/// Every attempt records its PostgreSQL-measured queue wait and its owned
/// phase durations, every terminal settlement records trigger-to-terminal
/// latency once, and each attempt is one correlated `verification.attempt`
/// trace spanning claim, load, evidence read, engine, and settlement with only bounded, scrubbed attributes.
///
/// Submission one retries and then completes, submission two is cancelled by
/// the engine, and a scheduled occurrence executes the real Drift engine,
/// which reads its evidence through Bifrost.
///
/// # Panics
/// Panics when a series count differs from the attempts that produced it,
/// a retry records a terminal latency, an attempt trace lacks a phase span,
/// or any span attribute carries the tenant ID.
#[tokio::test]
async fn attempts_record_queue_wait_phases_terminal_latency_and_one_trace() {
    let (telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Retry(VerificationError {
        code: "engine_unavailable".to_owned(),
        message: "the engine did not respond".to_owned(),
    }));
    script.push(EngineOutcome::Completed(drifting_report()));
    script.push(EngineOutcome::Terminal(
        TerminalStatus::Cancelled,
        VerificationError {
            code: "cancelled".to_owned(),
            message: "the engine was cancelled".to_owned(),
        },
    ));
    let runtime = harness.spawn(&Harness::limits(), &script);

    let retried = harness.submit().await;
    harness.wait_execution(retried, status("retrying")).await;
    harness.expire(retried).await;
    harness.wait_execution(retried, status("completed")).await;
    let cancelled = harness.submit().await;
    harness.wait_execution(cancelled, status("cancelled")).await;
    let profiled = harness
        .seed
        .custom_drift_verifier("telemetry-drift", "score", 1.0, 0.5)
        .await
        .expect("profiled verifier registers");
    let real = harness.schedule("telemetry-owner", &profiled).await;
    let real_row = harness
        .wait_execution(real, |row| {
            !matches!(row.status.as_str(), "pending" | "running" | "retrying")
        })
        .await;
    runtime.stop().await;

    let rendered = telemetry
        .prometheus()
        .expect("the capture runtime installs Prometheus")
        .render();
    let count = |series: &str| -> u64 {
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
            .map_or(0, |value| value.parse().expect("a count is an integer"))
    };
    // The scripted attempts are manual submissions; the real attempt is the
    // scheduled occurrence, the only one that reads evidence and prepares.
    let real_published = u64::from(real_row.result_id.is_some());
    let queued = r#"mode="queued""#;
    for (origin, attempts, completed) in [("manual", 3, 1), ("schedule", 1, real_published)] {
        assert_eq!(
            count(&format!(
                r#"wyrd_verification_queue_wait_seconds_count{{origin="{origin}"}}"#
            )),
            attempts,
            "one queue wait per {origin} attempt:\n{rendered}"
        );
        assert_eq!(
            count(&format!(
                r#"wyrd_verification_trigger_to_terminal_seconds_count{{origin="{origin}",outcome="completed"}}"#
            )),
            completed,
            "{rendered}"
        );
    }
    assert_eq!(
        count(&format!("wyrd_verification_run_attempts_total{{{queued}}}")),
        4,
        "one attempt per claim:\n{rendered}"
    );
    for phase in ["load", "engine", "settlement"] {
        assert_eq!(
            count(&format!(
                r#"wyrd_verification_phase_duration_seconds_count{{{queued},phase="{phase}"}}"#
            )),
            4,
            "{phase} is timed once per attempt:\n{rendered}"
        );
    }
    for phase in ["input_read", "prepare"] {
        assert_eq!(
            count(&format!(
                r#"wyrd_verification_phase_duration_seconds_count{{{queued},phase="{phase}"}}"#
            )),
            1,
            "only the real engine reads evidence and prepares:\n{rendered}"
        );
    }
    let overhead: u64 = ["completed", "retrying", "cancelled"]
        .iter()
        .map(|outcome| {
            count(&format!(
                r#"wyrd_verification_overhead_seconds_count{{{queued},outcome="{outcome}"}}"#
            ))
        })
        .sum();
    assert_eq!(
        overhead, 4,
        "every engine execution reports its overhead once:\n{rendered}"
    );
    assert!(
        rendered
            .lines()
            .any(|line| line == format!("wyrd_verification_active_runs{{{queued}}} 0")),
        "the active gauge returns to zero:\n{rendered}"
    );
    for outcome in ["retrying", "cancelled"] {
        assert_eq!(
            count(&format!(
                r#"wyrd_verification_run_failures_total{{{queued},outcome="{outcome}"}}"#
            )),
            1,
            "{outcome} is an unsuccessful execution outcome:\n{rendered}"
        );
    }
    let terminal = |outcome: &str| {
        count(&format!(
            r#"wyrd_verification_trigger_to_terminal_seconds_count{{origin="manual",outcome="{outcome}"}}"#
        ))
    };
    assert_eq!(terminal("cancelled"), 1, "{rendered}");
    assert_eq!(
        terminal("retrying"),
        0,
        "a retry is not terminal:\n{rendered}"
    );
    assert!(
        !rendered.contains("implementation="),
        "the pooled implementation label is gone:\n{rendered}"
    );
    assert!(
        rendered
            .lines()
            .filter(|line| line.starts_with("wyrd_verification_"))
            .all(|line| !line.contains("tenant")),
        "no verification series carries a tenant label:\n{rendered}"
    );

    let spans = traces.finished_since(0);
    let attempt = |execution: ExecutionId, attempt: &str| {
        spans
            .iter()
            .find(|span| {
                span.name == "verification.attempt"
                    && span.attributes.get("execution_id") == Some(&execution.to_string())
                    && span.attributes.get("attempt").map(String::as_str) == Some(attempt)
                    && span.attributes.get("outcome").map(String::as_str) != Some("deferred")
            })
            .unwrap_or_else(|| panic!("attempt {attempt} of {execution} is traced: {spans:#?}"))
    };
    let children = |root: &wyrd_telemetry::CapturedSpan| -> Vec<&str> {
        spans
            .iter()
            .filter(|span| span.trace_id == root.trace_id && span.span_id != root.span_id)
            .map(|span| span.name.as_str())
            .collect()
    };

    let first = attempt(retried, "1");
    assert_eq!(
        first.attributes.get("outcome").map(String::as_str),
        Some("retrying")
    );
    assert_eq!(
        first.attributes.get("error_code").map(String::as_str),
        Some("engine_unavailable")
    );
    assert!(matches!(
        first.status,
        wyrd_telemetry::CapturedSpanStatus::Error(_)
    ));
    let completed = attempt(retried, "2");
    assert_ne!(
        first.trace_id, completed.trace_id,
        "each attempt is its own trace"
    );
    assert_eq!(
        completed.attributes.get("outcome").map(String::as_str),
        Some("completed")
    );
    assert_eq!(
        completed.attributes.get("origin").map(String::as_str),
        Some("manual")
    );
    assert_eq!(
        completed.attributes.get("mode").map(String::as_str),
        Some("queued")
    );
    assert!(
        completed.attributes.contains_key("task_start_delay_us"),
        "the queued attempt records its spawn-to-first-execution delay: {completed:?}"
    );
    assert!(!matches!(
        completed.status,
        wyrd_telemetry::CapturedSpanStatus::Error(_)
    ));
    let names = children(completed);
    for phase in [
        "claim",
        "verification.load",
        "verification.engine",
        "verification.settle",
        "complete_many",
    ] {
        assert!(
            names.contains(&phase),
            "{phase} joins the attempt trace: {names:?}"
        );
    }
    let cancel = attempt(cancelled, "1");
    assert_eq!(
        cancel.attributes.get("outcome").map(String::as_str),
        Some("cancelled")
    );
    assert_eq!(
        cancel.attributes.get("error_code").map(String::as_str),
        Some("cancelled")
    );
    assert!(matches!(
        cancel.status,
        wyrd_telemetry::CapturedSpanStatus::Error(_)
    ));
    let real_attempt = attempt(real, "1");
    assert_eq!(
        real_attempt.attributes.get("origin").map(String::as_str),
        Some("schedule")
    );
    let real_children = children(real_attempt);
    for child in ["verification.evidence_read", "verification.prepare"] {
        assert!(
            real_children.contains(&child),
            "the real engine's {child} joins its attempt trace: {real_children:?}"
        );
    }

    let tenant = harness.server.pg_fixture().data_tenant_id().to_string();
    for span in spans
        .iter()
        .filter(|span| span.name.starts_with("verification."))
    {
        for value in span.attributes.values() {
            assert!(
                !value.contains(&tenant),
                "{} leaks the tenant: {span:?}",
                span.name
            );
        }
    }
}

/// An unscored Drift execution still publishes its output, then its summary.
///
/// # Panics
/// Panics when the run does not complete or anything but one output and one
/// summary is written.
#[tokio::test]
async fn unscored_drift_publishes_its_output_then_summary() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(unscored_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let run = harness.submit().await;

    harness.wait_execution(run, status("completed")).await;
    assert_eq!(
        harness.writes().await,
        vec![OUTPUTS.to_owned(), RESULTS.to_owned()]
    );
    runtime.stop().await;
}

/// Every execution origin publishes each fact once: one input record, one
/// output record, and one payload-free summary, with no input payload in
/// PostgreSQL.
///
/// A direct execution records its supplied declaration, a submission its
/// accepted declarations, and a scheduled drift window its frozen selector,
/// here an empty population. Each output names its summary's result ID, and
/// the status read reassembles every completed result, including the direct
/// execution, which has no queue row and resolves through its records.
///
/// # Panics
/// Panics when an execution does not complete, a table holds other than one
/// record per execution, a record's origin or payload differs, the queue
/// keeps an input column, or a status read does not return the result.
#[tokio::test]
async fn verification_records_have_one_payload_owner() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(drifting_report()));
    script.push(EngineOutcome::Completed(drifting_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let assertion = harness
        .seed
        .verifier("records-assertion", &assertion_spec())
        .await
        .expect("assertion Verifier registers");
    let wyrd_testing::Bootstrap::User { jwt, .. } = harness
        .server
        .bootstrap_user("records-writer", &["admin"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let call = async |method: axum::http::Method, uri: String, body: serde_json::Value| {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request builds");
        let response = harness
            .server
            .oneshot_authenticated(&jwt, request)
            .await
            .expect("request responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("body is JSON");
        (status, body)
    };
    let (code, executed) = call(
        axum::http::Method::POST,
        "/v1/verification/execute".to_owned(),
        serde_json::json!({
            "verifier_card_uid": assertion,
            "card_uid": harness.subject,
            "inputs": { "x": { "kind": "json", "value": 1 } },
        }),
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::OK, "{executed}");
    let direct = executed["execution_id"]
        .as_str()
        .expect("a direct execution ID")
        .to_owned();
    let submitted = harness.submit().await;
    harness.wait_execution(submitted, status("completed")).await;
    let scheduled = harness.schedule("records-owner", &harness.verifier).await;
    harness.wait_execution(scheduled, status("completed")).await;
    runtime.stop().await;
    harness
        .server
        .flush_bifrost()
        .await
        .expect("Scribe flushes");

    let tenant = harness.server.pg_fixture().data_tenant_id();
    let ids = [direct.clone(), submitted.to_string(), scheduled.to_string()];
    let listed = ids.map(|id| format!("'{id}'")).join(", ");
    let rows = async |sql: String| {
        harness
            .server
            .retained_records(tenant, sql)
            .await
            .expect("records read")
    };
    let inputs = rows(format!(
        "SELECT CAST(execution_id AS VARCHAR) AS execution, origin, inputs \
         FROM bifrost.verification.execution_inputs WHERE execution_id IN ({listed}) \
         ORDER BY origin"
    ))
    .await;
    let origins: Vec<_> = inputs
        .iter()
        .map(|row| {
            (
                row[0].clone().unwrap_or_default(),
                row[1].clone().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        origins,
        [
            (direct.clone(), "direct".to_owned()),
            (scheduled.to_string(), "schedule".to_owned()),
            (submitted.to_string(), "submitted".to_owned()),
        ],
        "one input record per execution"
    );
    let payload = |row: &Vec<Option<String>>| -> serde_json::Value {
        serde_json::from_str(row[2].as_deref().expect("a non-null inputs record"))
            .expect("inputs are JSON")
    };
    assert_eq!(payload(&inputs[0])["x"]["value"], 1, "{inputs:?}");
    assert_eq!(
        payload(&inputs[1])["record_ids"],
        serde_json::json!([]),
        "an empty window freezes an empty population: {inputs:?}"
    );
    let outputs = rows(format!(
        "SELECT CAST(o.execution_id AS VARCHAR) AS execution, \
         CAST(o.result_id AS VARCHAR) AS output, CAST(r.result_id AS VARCHAR) AS summary \
         FROM bifrost.verification.execution_outputs o \
         LEFT JOIN bifrost.verification.results r ON r.result_id = o.result_id \
         WHERE o.execution_id IN ({listed})"
    ))
    .await;
    assert_eq!(outputs.len(), 3, "one output per execution: {outputs:?}");
    assert!(
        outputs
            .iter()
            .all(|row| row[1].is_some() && row[1] == row[2]),
        "each output names its one summary: {outputs:?}"
    );
    let summaries = rows(format!(
        "SELECT CAST(result_id AS VARCHAR) FROM bifrost.verification.results \
         WHERE execution_id IN ({listed})"
    ))
    .await;
    assert_eq!(
        summaries.len(),
        3,
        "one summary per execution: {summaries:?}"
    );

    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = 'wyrd' AND table_name = 'verifier_executions' \
           AND column_name IN ('inputs', 'route_overrides', 'group_sources')",
    )
    .fetch_all(&harness.assertion)
    .await
    .expect("columns read");
    assert_eq!(
        columns,
        Vec::<String>::new(),
        "the queue keeps no input payload"
    );

    for (id, verdict) in [
        (direct, "passed"),
        (submitted.to_string(), "failed"),
        (scheduled.to_string(), "failed"),
    ] {
        let (code, state) = call(
            axum::http::Method::GET,
            format!("/v1/verification/executions/{id}"),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(code, axum::http::StatusCode::OK, "{id}: {state}");
        assert_eq!(state["status"], "completed", "{id}: {state}");
        assert_eq!(
            state["result"]["outcome"]["verdict"], verdict,
            "{id}: {state}"
        );
        let (code, details) = call(
            axum::http::Method::GET,
            format!("/v1/verification/executions/{id}/details"),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(code, axum::http::StatusCode::OK, "{id}: {details}");
        assert!(
            details["outcome"]["requirements"][0]["check"].is_object(),
            "the output reassembles its requirement detail: {id}: {details}"
        );
    }
}

/// Without a scripted outcome the real Drift engine refuses a scheduled
/// occurrence of a registered PSI Verifier whose stored fitted baseline does
/// not decode, settling the execution `errored` with `drift_invalid` and
/// publishing nothing.
///
/// # Panics
/// Panics when the Verifier does not register, or the execution is not
/// errored with that code or anything is written.
#[tokio::test]
async fn unscorable_verifier_errors_without_publishing() {
    let harness = Harness::start().await;
    let verifier = harness
        .seed
        .fitted_verifier(
            "unscorable",
            &serde_json::json!({
                "inputs": { "samples": { "type": "samples", "features": ["value"] } },
                "requirements": [{
                    "id": "drift",
                    "statement": "The window does not drift.",
                    "check": {
                        "kind": "drift", "on": "inputs.samples", "method": "Psi",
                        "signal": { "kind": "Distribution",
                                    "baseline_ref": { "kind": "Data", "name": "unscorable-baseline",
                                                      "version": "1.0.0" },
                                    "features": ["value"] },
                        "condition": { "kind": "Statistical" },
                        "profile": { "kind": "Psi",
                                     "binning_strategy": { "kind": "EqualWidth", "n_bins": 10 },
                                     "threshold": { "kind": "Fixed", "value": 0.25 } }
                    }
                }]
            }),
            &serde_json::json!({ "Psi": { "format": 2 } }),
        )
        .await
        .expect("the PSI Verifier registers with a baseline that does not decode");
    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    let run = harness.schedule("unscorable-owner", &verifier).await;

    let row = harness.wait_execution(run, status("errored")).await;
    assert_eq!(row.error_code.as_deref(), Some(DRIFT_INVALID));
    assert_eq!(row.result_id, None, "no verdict is fabricated");
    assert!(harness.writes().await.is_empty());
    runtime.stop().await;
}

/// A run commits `completed` only once Scribe acknowledges its result: while
/// the result is held before Scribe the run stays `running` with no selected
/// result, and completes on its first attempt once released. A result Scribe
/// rejects retries the run within its attempt budget, and the next claim
/// delivers the same selected result; a result still unacknowledged at the
/// deadline keeps the run waiting for it rather than timing out an outcome
/// its state already selected.
///
/// # Panics
/// Panics when a run completes before its result is acknowledged, a
/// rejected result is not delivered again under its identity, or an
/// unacknowledged one ends the run at its deadline.
#[tokio::test]
async fn completion_waits_for_the_durable_result() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    for _ in 0..4 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_timeout: Duration::from_secs(5),
            ..Harness::limits()
        },
        &script,
    );

    let hold = harness.fault.hold_next(OUTPUTS);
    let run = harness.submit().await;
    tokio::time::timeout(WAIT, hold.arrived())
        .await
        .expect("the result reaches Scribe");
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.result_id),
        ("running", None),
        "no run completes before its result is durable"
    );
    hold.release();
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 1);
    assert!(row.result_id.is_some());

    harness.fault.reject_next(OUTPUTS);
    let run = harness.submit().await;
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 2, "the rejected delivery is retried");
    let outputs = sent_to(&harness.fault, OUTPUTS).await;
    let delivered: Vec<_> = outputs[1..].iter().map(sent_result_id).collect();
    assert_eq!(
        delivered,
        vec![row.result_id.expect("a result").to_string(); 2],
        "the rejected result is delivered again under its identity"
    );

    let hold = harness.fault.hold_next(OUTPUTS);
    let run = harness.submit().await;
    tokio::time::timeout(WAIT, hold.arrived())
        .await
        .expect("the result reaches Scribe");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let passed: bool = sqlx::query_scalar(
            "SELECT created_at + INTERVAL '5 seconds' < statement_timestamp() \
             FROM wyrd.verifier_executions \
             WHERE execution_id = $1",
        )
        .bind(run.as_uuid())
        .fetch_one(&harness.assertion)
        .await
        .expect("the deadline reads");
        if passed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the execution deadline"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.result_id),
        ("running", None),
        "a selected result is awaited past the deadline"
    );
    hold.release();
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!((row.attempts, row.error_code), (1, None));
    runtime.stop().await;
}

/// A result batch Scribe durably accepted but whose acknowledgement was lost
/// makes the outbox resend the identical slice: the output and summary frames
/// are resubmitted with the same table, batch ID, and Arrow bytes, and Scribe
/// acknowledges each replay without a second row. The run completes on its
/// first attempt once its result is staged.
///
/// # Panics
/// Panics when the run retries or fails, a replay differs from its original
/// batch, or Scribe keeps a duplicate summary or output row.
#[tokio::test]
async fn lost_result_ack_replays_the_identical_sealed_batch_and_scribe_deduplicates() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(drifting_report()));
    let fault = &harness.fault;
    fault.lose_ack_next(RESULTS);
    let runtime = RunningRuntime::spawn(harness.runtime(
        &Harness::limits(),
        &script,
        &CapabilityCrash::default(),
    ));
    let run = harness.submit().await;

    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 1, "staging settles the run in one attempt");
    assert!(row.result_id.is_some());
    let summaries = sent_to(fault, RESULTS).await;
    assert_eq!(
        summaries.len(),
        2,
        "the unacknowledged summary was resent once"
    );
    assert_eq!(
        summaries[0], summaries[1],
        "the replay carries the identical table, batch ID, and sealed bytes"
    );
    let details = sent_to(fault, OUTPUTS).await;
    assert_eq!(
        details.len(),
        2,
        "the retried slice resends its acknowledged output frame"
    );
    assert_eq!(details[0], details[1], "the output replay is identical");
    assert_ne!(details[0].batch_id, summaries[0].batch_id);
    assert_eq!(
        harness.writes().await,
        vec![
            OUTPUTS.to_owned(),
            RESULTS.to_owned(),
            OUTPUTS.to_owned(),
            RESULTS.to_owned()
        ],
        "each submission, replay included, is recorded in slice order"
    );
    runtime.stop().await;
    let rows = harness.durable_rows().await;
    assert_eq!(
        rows.get(RESULTS),
        Some(&1),
        "Scribe deduplicated the replayed summary: {rows:?}"
    );
    assert_eq!(
        rows.get(OUTPUTS),
        Some(&1),
        "Scribe deduplicated the replayed output: {rows:?}"
    );
}

/// Retryable engine failures back off and exhaust the attempt budget into
/// `errored` carrying the engine's code.
///
/// # Panics
/// Panics when a retry is not scheduled or the final state differs.
#[tokio::test]
async fn retryable_engine_failures_exhaust_to_errored() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    for _ in 0..3 {
        script.push(EngineOutcome::Retry(VerificationError {
            code: "engine_unavailable".to_owned(),
            message: "the engine did not respond".to_owned(),
        }));
    }
    let runtime = harness.spawn(&Harness::limits(), &script);
    let run = harness.submit().await;

    for attempt in 1..=2 {
        let row = harness
            .wait_execution(run, move |row| {
                row.status == "retrying" && row.attempts == attempt
            })
            .await;
        assert_eq!(row.error_code.as_deref(), Some("engine_unavailable"));
        harness.expire(run).await;
    }
    let row = harness.wait_execution(run, status("errored")).await;
    assert_eq!(row.attempts, 3);
    assert_eq!(row.error_code.as_deref(), Some("engine_unavailable"));
    assert!(harness.writes().await.is_empty());
    assert_eq!(
        harness.statuses(run).await,
        [
            "running", "retrying", "running", "retrying", "running", "errored"
        ],
        "each claim and settlement records its status, and exhaustion records errored"
    );
    runtime.stop().await;
}

/// A File with no completed upload record is not ready rather than judged:
/// queued work retries as `evidence_unavailable` within its attempt budget and
/// completes once the upload completes, and direct work over unreadable
/// inventory is refused as unavailable and judged on a later request.
///
/// # Panics
/// Panics when a run reaches another state or a direct request answers
/// otherwise.
#[tokio::test]
async fn inventory_readiness_preserves_execution_bounds() {
    use crate::pg_verification_routes::{DOCUMENT, document_answer_is_one, execute, upload_file};
    let harness = Harness::start().await;
    let document = harness
        .seed
        .verifier("readiness-document", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    let wyrd_testing::Bootstrap::User { jwt, .. } = harness
        .server
        .bootstrap_user("readiness-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let doc = serde_json::json!({
        "kind": "file", "sha256": wyrd_spec::auth::Sha256Hex::digest(DOCUMENT).to_string(),
        "size_bytes": DOCUMENT.len(), "format": "json"
    });
    let inputs = || {
        BTreeMap::from([(
            SlotName::new("doc").expect("slot"),
            serde_json::from_value::<InputDeclaration>(doc.clone()).expect("File declaration"),
        )])
    };
    let runtime = RunningRuntime::spawn(
        VerificationRuntime::builder(harness.server.state())
            .limits(Harness::limits())
            .build()
            .expect("the runtime composes"),
    );

    let exhausted = harness
        .seed
        .submit(&document, &harness.subject, inputs())
        .await
        .expect("submission accepted");
    for attempt in 1..=2 {
        let row = harness
            .wait_execution(exhausted, move |row| {
                row.status == "retrying" && row.attempts == attempt
            })
            .await;
        assert_eq!(row.error_code.as_deref(), Some("evidence_unavailable"));
        harness.expire(exhausted).await;
    }
    let row = harness.wait_execution(exhausted, status("errored")).await;
    assert_eq!(
        (row.attempts, row.error_code.as_deref()),
        (3, Some("evidence_unavailable"))
    );

    let recovered = harness
        .seed
        .submit(&document, &harness.subject, inputs())
        .await
        .expect("submission accepted");
    harness
        .wait_execution(recovered, |row| row.status == "retrying")
        .await;
    upload_file(&harness.server, &jwt, DOCUMENT).await;
    harness
        .seed
        .make_retry_due(recovered)
        .await
        .expect("retry is due");
    let row = harness.wait_execution(recovered, status("completed")).await;
    assert!(row.result_id.is_some(), "{row:?}");
    runtime.stop().await;

    let body = serde_json::json!({
        "verifier_card_uid": document, "card_uid": harness.subject, "inputs": { "doc": doc }
    })
    .to_string();
    harness.server.fail_next_query_after_schema();
    let (code, refused) = execute(&harness.server, &jwt, body.clone()).await;
    assert_eq!(
        code,
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "{refused}"
    );
    assert_eq!(
        refused["details"]["reason"], "input doc: the evidence inventory cannot be read now",
        "{refused}"
    );
    let (code, judged) = execute(&harness.server, &jwt, body).await;
    assert_eq!(code, axum::http::StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
}

/// Input-admission deferrals are backpressure, not failed attempts: a run
/// deferred more times than its attempt budget still completes on its first
/// charged attempt.
///
/// # Panics
/// Panics when the run does not complete or a deferral was charged.
#[tokio::test]
async fn deferred_engine_admission_requeues_without_spending_attempts() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    for _ in 0..4 {
        script.push(EngineOutcome::Deferred(VerificationError {
            code: "input_admission_refused".to_owned(),
            message: "the input read was refused at admission".to_owned(),
        }));
    }
    script.push(EngineOutcome::Completed(drifting_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let run = harness.submit().await;

    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 1, "no deferral is charged an attempt");
    assert_eq!(row.error_code, None);
    runtime.stop().await;
}

/// An engine cancellation settles `cancelled`, and an execution past its
/// deadline settles `timed_out`; neither carries a verdict.
///
/// # Panics
/// Panics when either run reaches another state or a result is written.
#[tokio::test]
async fn cancellation_and_deadline_settle_without_a_verdict() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Terminal(
        TerminalStatus::Cancelled,
        VerificationError {
            code: "cancelled".to_owned(),
            message: "the engine was cancelled".to_owned(),
        },
    ));
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_timeout: Duration::from_millis(500),
            ..Harness::limits()
        },
        &script,
    );
    let cancelled = harness.submit().await;
    let row = harness.wait_execution(cancelled, status("cancelled")).await;
    assert_eq!(row.result_id, None);

    script.hold();
    script.push(EngineOutcome::Completed(unscored_report()));
    let slow = harness.submit().await;
    let row = harness.wait_execution(slow, status("timed_out")).await;
    assert_eq!(row.error_code.as_deref(), Some("execution_timed_out"));
    assert_eq!(row.result_id, None);
    script.release();
    assert!(harness.writes().await.is_empty());
    runtime.stop().await;
}

/// An execution whose engine reaches its deadline while host work it
/// started still runs stays `running` until that work settles, then settles
/// `timed_out` without a verdict.
///
/// # Panics
/// Panics when the run settles before its host work, reaches another state,
/// or writes a result.
#[tokio::test]
async fn deadline_terminal_waits_for_started_host_work() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_timeout: Duration::from_millis(500),
            ..Harness::limits()
        },
        &script,
    );
    script.hold();
    script.hold_host_work();
    script.push(EngineOutcome::Completed(unscored_report()));
    let run = harness.submit().await;
    wait_until("the engine to start", || script.entered() == 1).await;
    let started: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&harness.assertion)
        .await
        .expect("the database clock reads");
    let waited = tokio::time::Instant::now() + WAIT;
    loop {
        let passed: bool =
            sqlx::query_scalar("SELECT $1 + INTERVAL '1 second' < statement_timestamp()")
                .bind(started)
                .fetch_one(&harness.assertion)
                .await
                .expect("the database clock reads");
        if passed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < waited,
            "timed out waiting past the execution deadline"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.result_id),
        ("running", None),
        "the deadline outcome waits for started host work"
    );
    script.release_host_work();
    let row = harness.wait_execution(run, status("timed_out")).await;
    assert_eq!(row.error_code.as_deref(), Some("execution_timed_out"));
    assert_eq!(row.result_id, None);
    script.release();
    assert!(harness.writes().await.is_empty());
    runtime.stop().await;
}

/// Target loading spends the claimed deadline: a run whose Verifier read
/// waits past its remaining time times out without dispatching its engine.
///
/// # Panics
/// Panics when the Card lock, cache flush, or deadline wait fails, or the run
/// dispatches or reaches another state.
#[tokio::test]
async fn target_loading_spends_the_claimed_deadline() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(unscored_report()));
    let run = harness.submit().await;
    let cache = harness.server.state().verification.verifier_cards();
    let before = cache.invalidations();
    sqlx::query("NOTIFY wyrd_verification_target, 'flush'")
        .execute(&harness.assertion)
        .await
        .expect("the target cache is flushed");
    wait_until("the flush reaches the cache", || {
        cache.invalidations() != before
    })
    .await;
    let mut cards = harness.assertion.begin().await.expect("lock transaction");
    sqlx::query("LOCK TABLE wyrd.cards IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *cards)
        .await
        .expect("Card reads wait");
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_timeout: Duration::from_millis(300),
            ..Harness::limits()
        },
        &script,
    );
    // The claim statement ran before the runner's blocked target read began,
    // so its deadline has passed once the database clock is a budget past
    // that read. Other Card readers, such as ingest attribution, may block
    // earlier and are not the runner.
    let wait = tokio::time::Instant::now() + WAIT;
    while !sqlx::query_scalar::<_, bool>(
        "SELECT coalesce(bool_or(statement_timestamp() > a.query_start + INTERVAL '300 milliseconds'), false) \
           FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
          WHERE NOT l.granted AND l.relation = 'wyrd.cards'::regclass \
            AND a.query LIKE '%wyrd.verification_target(%'",
    )
    .fetch_one(&harness.assertion)
    .await
    .expect("blocked read")
    {
        assert!(tokio::time::Instant::now() < wait, "the Verifier read never waits");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cards.commit().await.expect("Card reads resume");

    let row = harness
        .wait_execution(run, |row| {
            ["completed", "timed_out"].contains(&row.status.as_str())
        })
        .await;
    assert_eq!(
        (row.status.as_str(), row.error_code.as_deref()),
        ("timed_out", Some("execution_timed_out"))
    );
    assert_eq!(script.entered(), 0, "nothing dispatches after the deadline");
    runtime.stop().await;
}

/// Verifier claims exceed the former process and tenant ceilings while held,
/// and another tenant's work also starts before any execution is released.
///
/// # Panics
/// Panics when a former ceiling still blocks work or a run fails to complete.
#[tokio::test]
async fn verifier_runs_execute_beyond_the_former_permit_ceilings() {
    let harness = Harness::start().await;
    let other_tenant = DataTenantId::new_v7();
    harness
        .server
        .pg_fixture()
        .seed_additional_tenant_with_uuid(other_tenant, "verification-other")
        .await
        .expect("second tenant seeds");
    let (other, other_subject, other_verifier) =
        seed_tenant(&harness.server, other_tenant, true).await;
    let script = EngineScript::default();
    script.hold();
    for _ in 0..22 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let mut busy = Vec::new();
    for _ in 0..20 {
        busy.push(harness.submit().await);
    }
    let mut quiet = Vec::new();
    for _ in 0..2 {
        quiet.push(
            other
                .submit(&other_verifier, &other_subject, BTreeMap::new())
                .await
                .expect("second tenant run enqueues"),
        );
    }
    let runtime = harness.spawn(&Harness::limits(), &script);
    wait_until("all 22 executions before release", || {
        script.entered() == 22
    })
    .await;
    for run in &busy {
        assert_eq!(
            harness
                .seed
                .execution(*run)
                .await
                .expect("execution reads")
                .status,
            "running"
        );
    }
    for run in &quiet {
        assert_eq!(
            other.execution(*run).await.expect("execution reads").status,
            "running"
        );
    }
    script.release();
    for run in busy {
        harness.wait_execution(run, status("completed")).await;
    }
    for run in quiet {
        wait_execution_in(&other, run, status("completed")).await;
    }
    runtime.stop().await;
}

/// Two runtimes composed on one queue, as two replicas run them, claim every
/// queued run exactly once between them.
///
/// Both runtimes hold their executions, so neither can settle and free work
/// before the other has claimed; once every run is claimed, each runtime has
/// executed some and their executions sum to the run count. After release,
/// every run completes on its first attempt and exactly one summary per run
/// is durable. Integration level rather than a two-process journey: a
/// release-server replica cannot script or hold its engine, so a second
/// execution of one run would be invisible to a journey; this composes the
/// same `VerificationRuntime` each replica runs on the shared Postgres
/// queue.
///
/// # Panics
/// Panics when a run is executed twice or not at all, one runtime claims
/// nothing, a run needs a second attempt, or the durable summaries differ
/// from the run count.
#[tokio::test]
async fn two_replicas_claim_each_queued_run_exactly_once() {
    const RUNS: usize = 100;
    let harness = Harness::start().await;
    let scripts = [EngineScript::default(), EngineScript::default()];
    for script in &scripts {
        script.hold();
        for _ in 0..RUNS {
            script.push(EngineOutcome::Completed(unscored_report()));
        }
    }
    let replicas = [
        harness.spawn(&Harness::limits(), &scripts[0]),
        harness.spawn(&Harness::limits(), &scripts[1]),
    ];
    let mut runs = Vec::new();
    for _ in 0..RUNS {
        runs.push(harness.submit().await);
    }
    let executed = || scripts[0].entered() + scripts[1].entered();
    wait_until("every run claimed", || executed() == RUNS).await;
    assert!(
        scripts.iter().all(|script| script.entered() > 0),
        "both replicas claim work: {} and {}",
        scripts[0].entered(),
        scripts[1].entered()
    );
    for script in &scripts {
        script.release();
    }
    for run in runs {
        let row = harness.wait_execution(run, status("completed")).await;
        assert_eq!(row.attempts, 1, "one claim per run: {row:?}");
    }
    assert_eq!(executed(), RUNS, "no run executes twice");
    let rows = harness.durable_rows().await;
    assert_eq!(
        rows.get(RESULTS),
        Some(&i64::try_from(RUNS).expect("run count fits")),
        "one durable summary per run: {rows:?}"
    );
    for replica in replicas {
        replica.stop().await;
    }
}

/// A tenant flooding the queue does not delay another tenant's queued run:
/// each claim round takes one run per due tenant, so the quiet tenant's run,
/// enqueued after the whole flood, is claimed in the first round instead of
/// after the flood drains.
///
/// Every execution is held, so each run keeps the lease its claim set and
/// claim order is read back from PostgreSQL's lease deadlines rather than
/// from test timing. Integration level against Postgres rather than a
/// journey: the order of claims is not observable through any client
/// surface, and holding executions needs the scripted engine.
///
/// # Panics
/// Panics when more than one flood run is claimed before the quiet run, or
/// any run fails to complete after release.
#[tokio::test]
async fn a_flooding_tenant_does_not_delay_another_tenants_run() {
    const FLOOD: usize = 60;
    let harness = Harness::start().await;
    let quiet_tenant = DataTenantId::new_v7();
    harness
        .server
        .pg_fixture()
        .seed_additional_tenant_with_uuid(quiet_tenant, "verification-quiet")
        .await
        .expect("quiet tenant seeds");
    let (quiet, quiet_subject, quiet_verifier) =
        seed_tenant(&harness.server, quiet_tenant, true).await;
    let mut flood = Vec::new();
    for _ in 0..FLOOD {
        flood.push(harness.submit().await);
    }
    let quiet_run = quiet
        .submit(&quiet_verifier, &quiet_subject, BTreeMap::new())
        .await
        .expect("quiet run enqueues");
    let script = EngineScript::default();
    script.hold();
    for _ in 0..=FLOOD {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let runtime = harness.spawn(&Harness::limits(), &script);
    wait_until("every run claimed", || script.entered() == FLOOD + 1).await;

    let (_, quiet_lease) = harness.lease(quiet_run).await;
    let ahead: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM wyrd.verifier_executions \
         WHERE data_tenant_id = $1 AND lease_expires_at < $2",
    )
    .bind(harness.seed.tenant().as_uuid())
    .bind(quiet_lease.expect("the quiet run is leased"))
    .fetch_one(&harness.assertion)
    .await
    .expect("flood claims read");
    assert!(
        ahead <= 1,
        "the quiet run is claimed in the first round, behind {ahead} flood runs"
    );

    script.release();
    wait_execution_in(&quiet, quiet_run, status("completed")).await;
    for run in flood {
        harness.wait_execution(run, status("completed")).await;
    }
    runtime.stop().await;
}

/// Insert a pending baseline fit of `verifier` from `data` in `seed`'s tenant.
///
/// # Panics
/// Panics when the insert or its commit fails.
async fn pending_baseline(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    verifier: &CardUid,
    data: &CardUid,
) {
    let mut conn = server
        .state()
        .postgres
        .wyrd()
        .tenant_conn(seed.tenant())
        .await
        .expect("tenant connection opens");
    DriftBaselineQueue::default()
        .insert_pending(&mut conn, verifier, &drift_requirement(), data)
        .await
        .expect("baseline inserts");
    conn.commit().await.expect("baseline commits");
}

/// Read the baseline state of `verifier` in `seed`'s tenant.
///
/// # Panics
/// Panics when the read fails or the baseline does not exist.
async fn baseline_state(
    server: &WyrdTestServer,
    seed: &VerificationFixture,
    verifier: &CardUid,
) -> DriftBaselineState {
    let mut conn = server
        .state()
        .postgres
        .wyrd()
        .tenant_conn(seed.tenant())
        .await
        .expect("tenant connection opens");
    DriftBaselineQueue::default()
        .status(&mut conn, verifier)
        .await
        .expect("baseline reads")
        .expect("baseline exists")
        .state
}

/// Baseline fits proceed for both tenants while Verifier executions are held.
/// Each fit fails because the fixture's Data Card has no Parquet artifact;
/// leaving `pending` proves it was claimed without waiting for Verifier slots.
///
/// # Panics
/// Panics when held Verifier runs prevent a baseline claim.
#[tokio::test]
async fn baseline_fits_do_not_wait_for_verifier_executions() {
    let harness = Harness::start().await;
    let other_tenant = DataTenantId::new_v7();
    harness
        .server
        .pg_fixture()
        .seed_additional_tenant_with_uuid(other_tenant, "verification-fit-other")
        .await
        .expect("second tenant seeds");
    let (other, other_subject, other_verifier) =
        seed_tenant(&harness.server, other_tenant, true).await;
    let script = EngineScript::default();
    script.hold();
    let mut busy = Vec::new();
    for _ in 0..4 {
        script.push(EngineOutcome::Completed(unscored_report()));
        busy.push(harness.submit().await);
    }
    let runtime = harness.spawn(&Harness::limits(), &script);
    wait_until("four executions", || script.entered() == 4).await;
    pending_baseline(
        &harness.server,
        &harness.seed,
        &harness.verifier,
        &harness.subject,
    )
    .await;
    pending_baseline(&harness.server, &other, &other_verifier, &other_subject).await;
    for (seed, verifier) in [
        (&harness.seed, &harness.verifier),
        (&other, &other_verifier),
    ] {
        let deadline = tokio::time::Instant::now() + WAIT;
        let state = loop {
            let state = baseline_state(&harness.server, seed, verifier).await;
            if !matches!(
                state,
                DriftBaselineState::Pending | DriftBaselineState::Building
            ) {
                break state;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "held Verifier runs blocked a baseline fit"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(state, DriftBaselineState::Failed);
    }
    script.release();
    for run in busy {
        harness.wait_execution(run, status("completed")).await;
    }
    runtime.stop().await;
}

/// An expired lease is reclaimed by another runner that completes the run;
/// the original holder, released afterwards, cannot store a result, so its
/// work never reaches Bifrost and the run is unchanged.
///
/// # Panics
/// Panics when the run is not reclaimed, the stale holder writes a batch or
/// changes the run, or the attempts differ.
#[tokio::test]
async fn expired_lease_is_reclaimed_and_the_stale_holder_is_fenced() {
    let harness = Harness::start().await;
    let stale_script = EngineScript::default();
    stale_script.hold();
    stale_script.push(EngineOutcome::Completed(unscored_report()));
    let stale = harness.spawn(&Harness::limits(), &stale_script);
    let run = harness.submit().await;
    wait_until("the first claim", || stale_script.entered() == 1).await;

    // Close the stale runner's claim loop while its held attempt drains, so
    // only the fresh runner can reclaim the deliberately expired lease.
    stale.stop.cancel();
    harness.expire(run).await;
    let fresh_script = EngineScript::default();
    fresh_script.push(EngineOutcome::Completed(unscored_report()));
    let fresh = harness.spawn(&Harness::limits(), &fresh_script);
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 2, "the reclaim is the second attempt");

    stale_script.release();
    stale.stop().await;
    assert_eq!(
        harness.writes().await,
        vec![OUTPUTS.to_owned(), RESULTS.to_owned()],
        "only the fresh claimant's result reaches Bifrost"
    );
    assert_eq!(
        harness.seed.execution(run).await.expect("execution reads"),
        row,
        "the stale holder changes nothing"
    );
    fresh.stop().await;
}

/// The `result_id` every row of one submitted result batch carries.
///
/// # Panics
/// Panics when [`sent_values`] does, or the batch's rows name more than one
/// result.
fn sent_result_id(sent: &SentBatch) -> String {
    let mut ids = sent_values(sent, "result_id");
    assert_eq!(ids.len(), 1, "one batch names one result: {ids:?}");
    ids.pop_first().expect("one result identity")
}

/// The distinct rendered values of `column` across one submitted batch.
///
/// # Panics
/// Panics when the batch is not an Arrow IPC stream with `column`.
fn sent_values(sent: &SentBatch, column: &str) -> std::collections::BTreeSet<String> {
    let reader = arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(&sent.bytes), None)
        .expect("a sent batch is an Arrow IPC stream");
    let mut values = std::collections::BTreeSet::new();
    for batch in reader {
        let batch = batch.expect("the stream decodes");
        let array = batch
            .column_by_name(column)
            .unwrap_or_else(|| panic!("a {column} column"));
        for row in 0..batch.num_rows() {
            values.insert(
                arrow::util::display::array_value_to_string(array, row).expect("the value renders"),
            );
        }
    }
    values
}

/// An attempt whose result was staged but whose settlement never commits
/// hands its selected result to the reclaiming attempt: the reclaim runs no
/// engine, re-delivers the result under the same identity, and the status
/// read returns that selected verdict.
///
/// # Panics
/// Panics as [`redelivers_the_selected_result`] does.
#[tokio::test]
async fn reclaimed_attempt_after_a_failed_settlement_redelivers_the_selected_result() {
    redelivers_the_selected_result(false).await;
}

/// A final attempt whose result was staged but whose settlement never
/// commits is reconciled before exhaustion: the exhausted reclaim counts no
/// attempt, runs no engine, and completes with the selected result.
///
/// # Panics
/// Panics as [`redelivers_the_selected_result`] does.
#[tokio::test]
async fn final_attempt_after_a_failed_settlement_completes_instead_of_exhausting() {
    redelivers_the_selected_result(true).await;
}

/// Fail the first attempt's settlement after its result was staged, on the
/// final attempt when `final_attempt`, and prove the reclaim completes the
/// execution with that result.
///
/// A test-only deferred constraint trigger fails every completing commit made
/// under the first attempt's lease token, so its result reaches Scribe while
/// its settlement rolls back; the lease is then expired and a fresh runner,
/// scripted with a different verdict, reclaims and completes the execution.
///
/// # Panics
/// Panics when the fault cannot be installed, the execution does not complete
/// on its reclaim, the reclaim counts the wrong attempt, runs its engine, or
/// mints another result identity, or the status read returns another
/// outcome.
async fn redelivers_the_selected_result(final_attempt: bool) {
    let harness = Harness::start().await;
    let (run, stale) = stage_unsettled_result(&harness, final_attempt).await;
    harness.expire(run).await;
    let winner = EngineScript::default();
    winner.push(EngineOutcome::Completed(unscored_report()));
    let fresh = harness.spawn(&Harness::limits(), &winner);
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(
        row.attempts,
        if final_attempt { 1 } else { 2 },
        "only a reclaim within the budget counts an attempt"
    );
    stale.stop().await;
    fresh.stop().await;

    assert_eq!(winner.entered(), 0, "the reclaim runs no engine");
    let summaries = sent_to(&harness.fault, RESULTS).await;
    assert_eq!(summaries.len(), 2, "both attempts delivered the summary");
    let (first, again) = (sent_result_id(&summaries[0]), sent_result_id(&summaries[1]));
    assert_eq!(
        first, again,
        "the reclaim re-delivers the selected identity"
    );
    assert_eq!(row.result_id.map(|id| id.to_string()), Some(first.clone()));
    let outputs = sent_to(&harness.fault, OUTPUTS).await;
    assert_eq!(
        outputs.iter().map(sent_result_id).collect::<Vec<_>>(),
        [first.clone(), first],
        "each delivery wrote the output under the selected identity"
    );

    harness.durable_rows().await;
    let reader = harness
        .server
        .bootstrap_user("result-reader", &["viewer"])
        .await
        .expect("reader bootstraps");
    let wyrd_testing::Bootstrap::User { jwt, .. } = reader else {
        panic!("a user bootstraps as a user");
    };
    let response = harness
        .server
        .oneshot_authenticated(
            &jwt,
            axum::http::Request::builder()
                .uri(format!("/v1/verification/executions/{run}"))
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("status read responds");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("status body reads");
    let state: serde_json::Value = serde_json::from_slice(&body).expect("status is JSON");
    assert_eq!(
        state["result"]["outcome"]["verdict"], "failed",
        "the selected verdict is read: {state}"
    );
}

/// A final attempt whose selected result was staged but whose settlement
/// never commits is not exhausted while its state cannot be read or its
/// result cannot be staged: an exhausted reclaim that cannot read its state
/// leaves its lease to expire without computing, counting an attempt, or
/// settling, and a reclaim that meets a full outbox holds its claim and
/// waits for capacity in background, then completes the execution with the
/// selected result instead of erroring.
///
/// The source outage fails the next Bifrost query, the reclaim's read of its
/// accepted revision, so the reclaim reports the state unusable. The
/// capacity outage holds the
/// whole reservable item share of the server's shared Scribe outbox, which
/// the recovery runtime stages through; it is released once the reclaim has
/// committed its claim.
///
/// # Panics
/// Panics as [`stage_unsettled_result`] does, when the share cannot be held, a reclaim never meets its outage or settles or
/// computes while blocked, or the execution does not complete on its first
/// attempt with the selected result.
#[tokio::test]
async fn exhausted_reconciliation_survives_source_and_capacity_outage() {
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    harness.log_commits().await;
    let (run, stale) = stage_unsettled_result(&harness, true).await;
    harness.expire(run).await;
    harness.server.fail_next_query_after_schema();
    let winner = EngineScript::default();
    winner.push(EngineOutcome::Completed(unscored_report()));
    let fresh = harness.spawn(&Harness::limits(), &winner);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !logs.text().contains("the execution state cannot be used") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the reclaim to meet the outage"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fresh.stop().await;
    stale.stop().await;

    let outbox = harness.server.state().bifrost.scribe_outbox();
    let full = outbox
        .reserve(usize::MAX)
        .expect_err("no reservation holds every slot");
    let share = outbox
        .reserve(full.limit - full.admitted)
        .expect("the free reservable share is held");
    assert!(outbox.reserve(1).is_err(), "the reservable share is full");
    let before = harness.commits(run).await.len();
    harness.expire(run).await;
    let recovery = RunningRuntime::spawn(
        VerificationRuntime::builder(harness.server.state())
            .limits(Harness::limits())
            .engine_script(winner.clone())
            .build()
            .expect("the recovery runtime composes"),
    );
    let deadline = tokio::time::Instant::now() + WAIT;
    while harness.commits(run).await.len() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the reclaim to commit its claim"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.attempts),
        ("running", 1),
        "a reclaim waiting for capacity neither settles nor counts an attempt"
    );
    let commits = harness.commits(run).await;
    assert!(
        commits[before..].iter().all(|commit| commit == "running"),
        "the blocked reclaim commits only its claim: {commits:?}"
    );
    drop(share);
    let row = harness.wait_execution(run, status("completed")).await;
    recovery.stop().await;
    assert_eq!(row.attempts, 1, "no reclaim counts an attempt");
    assert_eq!(winner.entered(), 0, "no reclaim computes");
    let summaries = sent_to(&harness.fault, RESULTS).await;
    assert_eq!(
        row.result_id.map(|id| id.to_string()),
        Some(sent_result_id(&summaries[0])),
        "the execution completes with the selected result"
    );
}

/// Result delivery is mandatory drain work: it keeps progressing while
/// process pressure stays critical.
///
/// A queued execution computes its result while the result outbox's share
/// is held, so the result waits in the claim's custody. Pressure then turns
/// critical and stays critical through two samples, which select victims;
/// the waiting delivery is never one. Once the share frees, the execution
/// completes with the result Scribe received while pressure is still
/// critical.
///
/// # Panics
/// Panics when the share cannot be held, pressure is not critical, the
/// execution does not complete on its first attempt under critical pressure,
/// or Scribe did not receive its result.
#[tokio::test]
async fn result_delivery_drains_while_pressure_stays_critical() {
    use wyrd_runtime::resources::PressureState;
    let harness = Harness::start().await;
    let run = harness.submit().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(unscored_report()));
    let limits = Harness::limits();
    let composed = harness.runtime(&limits, &script, &CapabilityCrash::default());
    let outbox = harness
        .fault
        .composed_outbox()
        .expect("the runtime composed its result outbox");
    let full = outbox
        .reserve(usize::MAX)
        .expect_err("no reservation holds every slot");
    let share = outbox
        .reserve(full.limit - full.admitted)
        .expect("the free reservable share is held");
    let runtime = RunningRuntime::spawn(composed);
    wait_until("the execution computes", || script.entered() == 1).await;

    let workloads = harness.server.state().resources.workloads().clone();
    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    // The first critical sample reclaims; the next selects a victim.
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    let waiting = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (waiting.status.as_str(), waiting.result_id),
        ("running", None),
        "the result still waits in the claim's custody"
    );
    assert!(sent_to(&harness.fault, RESULTS).await.is_empty());
    drop(share);
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(
        workloads.pressure().state,
        PressureState::Critical,
        "the result drained under critical pressure"
    );
    runtime.stop().await;
    overcommitted.set(0);
    assert_eq!(row.attempts, 1, "the delivery was never cancelled");
    let sent: Vec<String> = sent_to(&harness.fault, RESULTS)
        .await
        .iter()
        .map(sent_result_id)
        .collect();
    let result = row.result_id.map(|id| id.to_string());
    assert!(
        result.as_ref().is_some_and(|id| sent.contains(id)),
        "the execution completes with a result Scribe received: {result:?} of {sent:?}"
    );
}

/// While Scribe cannot accept queued work, finished queued results are held
/// by the claims that computed them, and those claims bound how much more
/// is claimed.
///
/// Three executions are queued and the whole reservable item share of the
/// result outbox a runtime with two execution slots stages through is held
/// before it starts; the server's own outbox, which direct work stages
/// through, stays free. Both claims compute and select their results from memory, then
/// keep their claims: across ten claim rounds the third execution stays
/// queued and nothing settles, while a direct execution still answers. Once
/// the share is released, every execution completes on its first attempt
/// with a result Scribe received, and nothing computes twice.
///
/// # Panics
/// Panics when the share cannot be held, a claim settles or a third
/// computes while persistence is held, the direct execution is refused, or
/// an execution does not complete once on its first attempt.
#[tokio::test]
async fn held_persistence_bounds_queued_custody_by_claim_permits() {
    use crate::pg_verification_routes::execute;
    let harness = Harness::start().await;
    harness.log_commits().await;
    let direct = harness
        .seed
        .verifier("custody-assertion", &assertion_spec())
        .await
        .expect("assertion Verifier registers");
    let wyrd_testing::Bootstrap::User { jwt, .. } = harness
        .server
        .bootstrap_user("custody-direct", &["admin"])
        .await
        .expect("direct caller bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let mut runs = Vec::new();
    for _ in 0..3 {
        runs.push(harness.submit().await);
    }
    let script = EngineScript::default();
    for _ in 0..3 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let limits = RuntimeLimits {
        execution_slots: 2,
        ..Harness::limits()
    };
    let composed = harness.runtime(&limits, &script, &CapabilityCrash::default());
    let outbox = harness
        .fault
        .composed_outbox()
        .expect("the runtime composed its result outbox");
    let full = outbox
        .reserve(usize::MAX)
        .expect_err("no reservation holds every slot");
    let share = outbox
        .reserve(full.limit - full.admitted)
        .expect("the free reservable share is held");
    let runtime = RunningRuntime::spawn(composed);

    wait_until("both claims compute", || script.entered() == 2).await;
    // Absence is observed across ten claim rounds of the runtime.
    tokio::time::sleep(limits.poll_interval * 10).await;
    assert_eq!(script.entered(), 2, "no third execution is claimed");
    let mut statuses = Vec::new();
    for run in &runs {
        let row = harness.seed.execution(*run).await.expect("execution reads");
        statuses.push((row.status, row.attempts));
    }
    statuses.sort();
    assert_eq!(
        statuses,
        [
            ("pending".to_owned(), 0),
            ("running".to_owned(), 1),
            ("running".to_owned(), 1)
        ],
        "the finished claims hold their results and nothing settles"
    );
    let (code, answered) = execute(
        &harness.server,
        &jwt,
        serde_json::json!({
            "verifier_card_uid": direct,
            "card_uid": harness.subject,
            "inputs": { "x": { "kind": "json", "value": 1 } },
        })
        .to_string(),
    )
    .await;
    assert_eq!(
        code,
        axum::http::StatusCode::OK,
        "direct work answers: {answered}"
    );

    drop(share);
    let mut completed = Vec::new();
    for run in &runs {
        completed.push(harness.wait_execution(*run, status("completed")).await);
    }
    runtime.stop().await;
    assert_eq!(script.entered(), 3, "nothing computes twice");
    let sent: std::collections::BTreeSet<String> = sent_to(&harness.fault, RESULTS)
        .await
        .iter()
        .map(sent_result_id)
        .collect();
    for (run, row) in runs.iter().zip(&completed) {
        assert_eq!(row.attempts, 1, "{run} completes on its first attempt");
        let result = row.result_id.map(|id| id.to_string());
        assert!(
            result.as_ref().is_some_and(|id| sent.contains(id)),
            "{run} completes with a result Scribe received: {result:?} of {sent:?}"
        );
        let commits = harness.commits(*run).await;
        assert!(
            commits
                .iter()
                .all(|commit| commit == "running" || commit == "completed"),
            "{run} neither retries nor errors: {commits:?}"
        );
    }
}

/// A failed group commit retries its runs as a group rather than settling
/// each run in its own transaction.
///
/// A test-only trigger fails the first batched completion statement once
/// and records, for every completion that commits, whether the batched
/// statement or the single-run statement applied it. Three queued runs
/// compute while their claims are held, so they complete together; every
/// run then commits through the batched statement on its first attempt.
///
/// Each run records `completed` once: the failed batch rolled back and
/// staged nothing.
///
/// # Panics
/// Panics when the fault cannot be installed, no batch failed, any run
/// commits through the single-run statement or retries its attempt, or a
/// run's status history differs.
#[tokio::test]
async fn failed_group_commits_retry_as_groups() {
    let harness = Harness::start().await;
    for statement in [
        "CREATE SEQUENCE public.batch_failures",
        "CREATE TABLE public.completion_paths (execution_id uuid NOT NULL, batched boolean NOT NULL)",
        "CREATE FUNCTION public.fail_first_batch() RETURNS trigger LANGUAGE plpgsql \
         SECURITY DEFINER AS $$ DECLARE batched boolean := \
         current_query() LIKE '%complete_verifier_executions%'; BEGIN \
         IF batched AND nextval('public.batch_failures') = 1 THEN \
         RAISE EXCEPTION 'test-only batched completion failure'; END IF; \
         INSERT INTO public.completion_paths VALUES (NEW.execution_id, batched); \
         RETURN NEW; END $$",
        "CREATE TRIGGER fail_first_batch BEFORE UPDATE ON wyrd.verifier_executions \
         FOR EACH ROW WHEN (NEW.status = 'completed') \
         EXECUTE FUNCTION public.fail_first_batch()",
    ] {
        sqlx::query(statement)
            .execute(&harness.assertion)
            .await
            .expect("the batch fault installs");
    }
    let mut runs = Vec::new();
    for _ in 0..3 {
        runs.push(harness.submit().await);
    }
    let script = EngineScript::default();
    script.hold();
    for _ in 0..3 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let runtime = harness.spawn(&Harness::limits(), &script);
    wait_until("every claim computes", || script.entered() == 3).await;
    script.release();
    for run in &runs {
        let row = harness.wait_execution(*run, status("completed")).await;
        assert_eq!(row.attempts, 1, "{run} completes on its first attempt");
    }
    runtime.stop().await;
    let failures: i64 = sqlx::query_scalar("SELECT last_value FROM public.batch_failures")
        .fetch_one(&harness.assertion)
        .await
        .expect("the failure count reads");
    assert!(failures >= 1, "the first batch failed");
    let mut paths: Vec<(Uuid, bool)> =
        sqlx::query_as("SELECT execution_id, batched FROM public.completion_paths")
            .fetch_all(&harness.assertion)
            .await
            .expect("the completion paths read");
    paths.sort();
    let mut expected: Vec<(Uuid, bool)> = runs.iter().map(|run| (run.as_uuid(), true)).collect();
    expected.sort();
    assert_eq!(
        paths, expected,
        "every run commits once through the batched statement"
    );
    for run in &runs {
        assert_eq!(
            harness.statuses(*run).await,
            ["running", "completed"],
            "{run} records completed once, for its committed batch only"
        );
    }
}

/// A completion whose group-commit flush task is gone settles alone and
/// still records its `completed` status.
///
/// The test crashes the flush task holding the run's completion, so the run
/// gets no reply and completes through the runner's single settlement. A
/// test-only trigger records which statement completed it.
///
/// # Panics
/// Panics when the path recorder cannot be installed, the run does not
/// complete through the single-run statement, or it records another history.
#[tokio::test]
async fn a_completion_without_its_flush_task_settles_alone_and_records_completed() {
    let harness = Harness::start().await;
    for statement in [
        "CREATE TABLE public.completion_paths (execution_id uuid NOT NULL, batched boolean NOT NULL)",
        "CREATE FUNCTION public.record_completion_path() RETURNS trigger LANGUAGE plpgsql \
         SECURITY DEFINER AS $$ BEGIN INSERT INTO public.completion_paths VALUES \
         (NEW.execution_id, current_query() LIKE '%complete_verifier_executions%'); \
         RETURN NEW; END $$",
        "CREATE TRIGGER record_completion_path BEFORE UPDATE ON wyrd.verifier_executions \
         FOR EACH ROW WHEN (NEW.status = 'completed') \
         EXECUTE FUNCTION public.record_completion_path()",
    ] {
        sqlx::query(statement)
            .execute(&harness.assertion)
            .await
            .expect("the path recorder installs");
    }
    let script = EngineScript::default();
    let run = harness.submit().await;
    script.push(EngineOutcome::Completed(unscored_report()));
    let crash = CapabilityCrash::default();
    crash.crash_next_completion_flush();
    let runtime = RunningRuntime::spawn(harness.runtime(&Harness::limits(), &script, &crash));
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 1, "the fallback settles the same attempt");
    runtime.stop().await;
    let paths: Vec<(Uuid, bool)> =
        sqlx::query_as("SELECT execution_id, batched FROM public.completion_paths")
            .fetch_all(&harness.assertion)
            .await
            .expect("the completion paths read");
    assert_eq!(
        paths,
        [(run.as_uuid(), false)],
        "the run completed through the single-run statement"
    );
    assert_eq!(
        harness.statuses(run).await,
        ["running", "completed"],
        "the single settlement records the completion"
    );
}

/// Stage `harness`'s submitted execution's selected result while its
/// settlement never commits, on its final attempt when `final_attempt`, and
/// return the execution and its stopping runtime.
///
/// A test-only deferred constraint trigger fails every completing commit
/// made under the first attempt's lease token, so its result reaches Scribe
/// while its settlement rolls back; the runtime's claim loop is closed, so
/// only a fresh runtime reclaims the execution once its lease is expired.
///
/// # Panics
/// Panics when the fault cannot be installed or the result is never staged.
async fn stage_unsettled_result(
    harness: &Harness,
    final_attempt: bool,
) -> (ExecutionId, RunningRuntime) {
    let abandoned = EngineScript::default();
    abandoned.hold();
    abandoned.push(EngineOutcome::Completed(drifting_report()));
    let stale = harness.spawn(&Harness::limits(), &abandoned);
    let run = harness.submit().await;
    wait_until("the first claim", || abandoned.entered() == 1).await;
    let (Some(token), _) = harness.lease(run).await else {
        panic!("the first attempt holds a lease");
    };
    for statement in [
        "CREATE OR REPLACE FUNCTION public.fail_settlement() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected settlement failure'; END $$"
            .to_owned(),
        format!(
            "CREATE CONSTRAINT TRIGGER fail_settlement AFTER UPDATE ON wyrd.verifier_executions \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
             WHEN (NEW.status = 'completed' AND OLD.lease_token = '{token}'::uuid) \
             EXECUTE FUNCTION public.fail_settlement()"
        ),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&harness.assertion)
            .await
            .expect("the settlement fault installs");
    }
    if final_attempt {
        sqlx::query(
            "UPDATE wyrd.verifier_executions SET max_attempts = attempts WHERE execution_id = $1",
        )
        .bind(run.as_uuid())
        .execute(&harness.assertion)
        .await
        .expect("the attempt becomes the final one");
    }
    abandoned.release();
    let deadline = tokio::time::Instant::now() + WAIT;
    while !harness.writes().await.iter().any(|table| table == RESULTS) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the abandoned result to be staged"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stale.stop.cancel();
    (run, stale)
}

/// Assert `commits` owe no delivery at any commit and settle `terminal`
/// exactly once.
///
/// # Panics
/// Panics when a commit owes a delivery or `terminal` committed other than
/// once.
fn assert_one_settlement(commits: &[String], terminal: &str) {
    assert_eq!(
        commits.iter().filter(|status| *status == terminal).count(),
        1,
        "the attempt settles {terminal} in one commit: {commits:?}"
    );
}

/// An engine failure, a deadline, and a final attempt's retryable failure
/// each settle once their failure is acknowledged: while the failure's state
/// frame is held before Scribe the execution stays `running` with no failure
/// accepted, and once released the attempt terminates with the canonical
/// failure and identity in one commit. A retryable failure with attempts
/// left still retries.
///
/// Every committed update of the queue row is logged by a test-only trigger,
/// so a second settlement commit shows.
///
/// # Panics
/// Panics when an execution settles before its failure is acknowledged,
/// settles in more than one commit, the state records another decision or identity,
/// or a retryable failure with attempts left does not retry.
#[tokio::test]
async fn terminal_failures_use_one_acknowledged_settlement() {
    let harness = Harness::start().await;
    harness.log_commits().await;
    let script = EngineScript::default();
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_timeout: Duration::from_secs(3),
            ..Harness::limits()
        },
        &script,
    );
    let error = |code: &str| VerificationError {
        code: code.to_owned(),
        message: "the engine failed".to_owned(),
    };
    let cases = [
        (
            EngineOutcome::Terminal(TerminalStatus::Errored, error("engine_refused")),
            ("errored", "engine_refused"),
            false,
        ),
        (
            EngineOutcome::Completed(unscored_report()),
            ("timed_out", "execution_timed_out"),
            false,
        ),
        (
            EngineOutcome::Retry(error("engine_unavailable")),
            ("errored", "engine_unavailable"),
            true,
        ),
    ];
    for (outcome, (terminal, code), final_attempt) in cases {
        let timeout = terminal == "timed_out";
        let (retries, claims) = if final_attempt { (2, 3) } else { (0, 1) };
        script.hold();
        for _ in 0..retries {
            script.push_unheld(EngineOutcome::Retry(error("engine_unavailable")));
        }
        script.push(outcome);
        let entered = script.entered();
        let run = harness.submit().await;
        for attempt in 1..=retries {
            harness
                .wait_execution(run, move |row| {
                    row.status == "retrying" && row.attempts == attempt
                })
                .await;
            harness.expire(run).await;
        }
        wait_until("the claim", || script.entered() == entered + claims).await;
        // Flush the claim's `running` status row, so the hold takes the
        // failure's state revision.
        harness.fault.sent().await;
        let hold = harness.fault.hold_next(EVENTS);
        if !timeout {
            script.release();
        }
        tokio::time::timeout(WAIT, hold.arrived())
            .await
            .expect("the failure reaches Scribe");
        let row = harness.seed.execution(run).await.expect("execution reads");
        assert_eq!(row.status, "running", "{terminal} waits for its failure");
        let accepted = harness
            .seed
            .execution_state(harness.server.state(), run)
            .await
            .expect("the execution state reads");
        assert_eq!(accepted.and_then(|state| state.failure), None);
        hold.release();
        script.release();
        let row = harness.wait_execution(run, status(terminal)).await;
        assert_eq!(
            (row.attempts, row.error_code.as_deref()),
            (retries + 1, Some(code))
        );
        assert_one_settlement(&harness.commits(run).await, terminal);
        harness.assert_failure(&harness.state(run).await, terminal, code);
    }

    script.push(EngineOutcome::Retry(error("engine_unavailable")));
    let run = harness.submit().await;
    let row = harness.wait_execution(run, status("retrying")).await;
    assert_eq!(
        (row.attempts, row.error_code.as_deref()),
        (1, Some("engine_unavailable"))
    );
    runtime.stop().await;
    assert!(harness.writes().await.is_empty(), "no result is written");
}

/// A terminal failure accepted in the execution's state is never recomputed:
/// the failure is canonical in the state before its termination commit fails,
/// and the reclaim runs no engine and terminates with the recorded error in
/// one commit.
///
/// A test-only deferred constraint trigger fails every `errored` commit made
/// under the first attempt's lease token, so the failure reaches the state
/// while its termination rolls back; the lease is then expired and a fresh
/// runner, scripted to complete, reclaims the execution. Every committed
/// update of the queue row is logged, so a second settlement commit shows.
///
/// # Panics
/// Panics when the fault cannot be installed, the failure is not accepted
/// before the reclaim, the reclaim runs its engine, settles another status or
/// error, writes a result, or settles in more than one commit.
#[tokio::test]
async fn terminal_failure_reclaims_without_reentering_the_engine() {
    let harness = Harness::start().await;
    let failing = EngineScript::default();
    failing.hold();
    failing.push(EngineOutcome::Terminal(
        TerminalStatus::Errored,
        VerificationError {
            code: "engine_refused".to_owned(),
            message: "the engine refused the input".to_owned(),
        },
    ));
    let stale = harness.spawn(&Harness::limits(), &failing);
    let run = harness.submit().await;
    wait_until("the first claim", || failing.entered() == 1).await;
    let (Some(token), _) = harness.lease(run).await else {
        panic!("the first attempt holds a lease");
    };
    harness.log_commits().await;
    for statement in [
        "CREATE OR REPLACE FUNCTION public.fail_termination() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected termination failure'; END $$"
            .to_owned(),
        format!(
            "CREATE CONSTRAINT TRIGGER fail_termination AFTER UPDATE ON wyrd.verifier_executions \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
             WHEN (NEW.status = 'errored' AND OLD.lease_token = '{token}'::uuid) \
             EXECUTE FUNCTION public.fail_termination()"
        ),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&harness.assertion)
            .await
            .expect("the termination fault installs");
    }
    let claimed = sent_to(&harness.fault, EVENTS).await.len();
    failing.release();
    let deadline = tokio::time::Instant::now() + WAIT;
    while sent_to(&harness.fault, EVENTS).await.len() == claimed {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the failure to reach the state"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stale.stop.cancel();
    harness.assert_failure(&harness.state(run).await, "errored", "engine_refused");
    assert_eq!(
        harness
            .seed
            .execution(run)
            .await
            .expect("execution reads")
            .status,
        "running",
        "the termination commit failed"
    );

    harness.expire(run).await;
    let winner = EngineScript::default();
    winner.push(EngineOutcome::Completed(unscored_report()));
    let fresh = harness.spawn(&Harness::limits(), &winner);
    let row = harness.wait_execution(run, status("errored")).await;
    stale.stop().await;
    fresh.stop().await;
    assert_eq!(row.error_code.as_deref(), Some("engine_refused"));
    assert_eq!(row.result_id, None);
    assert_one_settlement(&harness.commits(run).await, "errored");
    assert_eq!(winner.entered(), 0, "the reclaim runs no engine");
    assert!(harness.writes().await.is_empty(), "no result is written");
    harness.assert_failure(&harness.state(run).await, "errored", "engine_refused");
}

/// A selected result delivered again by a later claim is retained once.
///
/// First the attempt's result is accepted while its settlement fails, and a
/// fresh runtime reclaims and completes the execution. Then another
/// execution's output is accepted while its summary is refused, the
/// runtime stops, and a fresh runtime delivers the result again. Each
/// redelivery runs no engine, resends every record under its first batch ID
/// and bytes, and leaves exactly one output and one summary retained under
/// the selected result identity. Last, different rows staged under that
/// accepted identity are refused: they are never acknowledged and the
/// retained result is unchanged.
///
/// # Panics
/// Panics when a redelivery computes, changes an identity or its rows,
/// leaves a duplicate or missing record, or a conflicting write is
/// acknowledged or replaces the retained result.
#[tokio::test]
async fn result_redelivery_is_idempotent_after_restart() {
    let harness = Harness::start().await;
    let (settled, stale) = stage_unsettled_result(&harness, false).await;
    harness.expire(settled).await;
    let reclaim = EngineScript::default();
    reclaim.push(EngineOutcome::Completed(unscored_report()));
    let fresh = harness.spawn(&Harness::limits(), &reclaim);
    let row = harness.wait_execution(settled, status("completed")).await;
    stale.stop().await;
    fresh.stop().await;
    assert_eq!(reclaim.entered(), 0, "the reclaim runs no engine");
    let id = row.result_id.expect("a completed result").to_string();
    assert_eq!(
        harness.retained_result(&id).await,
        (1, vec!["failed".to_owned()]),
        "the settled result is retained once"
    );
    for table in [OUTPUTS, RESULTS] {
        let sent = sent_to(&harness.fault, table).await;
        assert_eq!(sent.len(), 2, "both claims delivered {table}");
        assert_eq!(sent[0], sent[1], "the redelivery repeats {table}'s batch");
        assert_eq!(sent_result_id(&sent[0]), id);
    }

    let partial = EngineScript::default();
    partial.hold();
    partial.push(EngineOutcome::Completed(drifting_report()));
    let interrupted = harness.spawn(&Harness::limits(), &partial);
    let run = harness.submit().await;
    wait_until("the partial claim", || partial.entered() == 1).await;
    harness.fault.reject_next(RESULTS);
    interrupted.stop.cancel();
    partial.release();
    interrupted.stop().await;
    let selected = harness
        .state(run)
        .await
        .terminal
        .expect("the selection is accepted before its result");
    let id = selected.result_id.to_string();
    assert_eq!(
        harness.retained_result(&id).await,
        (1, Vec::new()),
        "only the output was accepted"
    );
    let redelivery = EngineScript::default();
    let restarted = harness.spawn(&Harness::limits(), &redelivery);
    let row = harness.wait_execution(run, status("completed")).await;
    restarted.stop().await;
    assert_eq!(redelivery.entered(), 0, "the redelivery runs no engine");
    assert_eq!(row.result_id.map(|id| id.to_string()), Some(id.clone()));
    assert_eq!(
        harness.retained_result(&id).await,
        (1, vec!["failed".to_owned()]),
        "the interrupted result is retained once"
    );
    for table in [OUTPUTS, RESULTS] {
        let sent = sent_to(&harness.fault, table)
            .await
            .into_iter()
            .filter(|sent| sent_result_id(sent) == id)
            .collect::<Vec<_>>();
        assert_eq!(sent.len(), 2, "both claims delivered {table}");
        assert_eq!(sent[0], sent[1], "the redelivery repeats {table}'s batch");
    }

    let now = Utc::now();
    let conflicting = ResultPayloadBuilder::new(
        ResultRun {
            execution_id: run,
            run_id: None,
            verifier_version: "0.0.0",
            card_uid: &harness.subject,
            subject: None,
            owner_card_uid: None,
            group_id: None,
            deployment_environment: None,
            binding_id: None,
            trigger: None,
            window: None,
        },
        &harness.verifier,
        now,
        now,
    )
    .build_as(selected.result_id, &unscored_report())
    .expect("the conflicting result builds");
    let (sender, acked) = tokio::sync::oneshot::channel();
    harness.server.state().bifrost.scribe_outbox().stage(
        harness.seed.tenant(),
        ScribeWrite::Result {
            payload: conflicting,
            attribution: Attribution::unresolved(),
            acked: std::sync::Mutex::new(Some(sender)),
        },
    );
    assert!(
        tokio::time::timeout(WAIT, acked)
            .await
            .expect("the conflicting write is answered")
            .is_err(),
        "different rows under an accepted identity are never acknowledged"
    );
    assert_eq!(
        harness.retained_result(&id).await,
        (1, vec!["failed".to_owned()]),
        "the accepted result is not replaced"
    );
}

/// A crashed runner degrades health, is restarted, and — once the lost lease
/// expires — reclaims and completes the run exactly once. The exit is visible
/// through health, one structured `verification capability crashed` error
/// event naming the runner, and the runtime metrics: one runner restart and
/// the runner's `capability_up` gauge back at one.
///
/// # Panics
/// Panics when health does not degrade and recover, the run is not
/// completed on its second attempt, more than one summary is written, or the
/// crash is missing from the captured trace or the rendered metrics.
#[tokio::test]
async fn crashed_runner_restarts_and_reclaims_without_duplicates() {
    let metrics = wyrd_server::app::metrics::install_recorder().expect("recorder installs");
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    script.push(EngineOutcome::Completed(unscored_report()));
    script.push(EngineOutcome::Completed(unscored_report()));
    let crash = CapabilityCrash::default();
    let runtime = RunningRuntime::spawn(harness.runtime(&Harness::limits(), &script, &crash));
    let health = std::sync::Arc::clone(&harness.server.state().verification.health);
    wait_until("runtime health", || {
        health.is_composed() && !health.is_degraded()
    })
    .await;
    let run = harness.submit().await;
    wait_until("the first claim", || script.entered() == 1).await;

    crash.crash_next(RuntimeCapability::Runner);
    wait_until("runner down", || !health.is_up(RuntimeCapability::Runner)).await;
    assert!(health.is_degraded(), "a required capability is absent");
    wait_until("runner restarted", || !health.is_degraded()).await;
    script.release();
    assert_eq!(
        harness
            .seed
            .execution(run)
            .await
            .expect("execution reads")
            .status,
        "running"
    );

    harness.expire(run).await;
    let row = harness.wait_execution(run, status("completed")).await;
    assert_eq!(row.attempts, 2);
    assert_eq!(
        harness.writes().await,
        vec![OUTPUTS.to_owned(), RESULTS.to_owned()]
    );

    let rendered = metrics.render();
    assert!(
        rendered.contains(r#"wyrd_verification_capability_restarts_total{capability="runner"} 1"#),
        "one runner restart is counted:\n{rendered}"
    );
    assert!(
        rendered.contains(r#"wyrd_verification_capability_up{capability="runner"} 1"#),
        "the restarted runner reports up:\n{rendered}"
    );
    let crashes: Vec<String> = logs
        .text()
        .lines()
        .filter(|line| line.contains("verification capability crashed"))
        .map(str::to_owned)
        .collect();
    assert_eq!(crashes.len(), 1, "one crash event: {crashes:?}");
    assert!(
        crashes[0].contains("ERROR") && crashes[0].contains(r#"capability="runner""#),
        "the crash event is an error naming the runner: {}",
        crashes[0]
    );
    runtime.stop().await;
}

/// Shutdown stops claiming the moment it begins, drains for at most the
/// grace, and leaves unfinished work recoverable under its own identity.
///
/// One run is executing when shutdown begins and a second is enqueued right
/// after: the second is never claimed, the first is released with its attempt
/// refunded once the grace elapses, and the runtime returns within the grace
/// plus settlement slack. A fresh runtime then claims both under their
/// original run IDs and completes each on one charged attempt.
///
/// # Panics
/// Panics when the late run is claimed during shutdown, the drain outlives its
/// bound, a run is not released or not recovered under its own ID, or the
/// recovered attempts differ.
#[tokio::test]
async fn shutdown_stops_claims_drains_bounded_and_restart_recovers_identity() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    for _ in 0..3 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let grace = Duration::from_secs(1);
    let runtime = harness.spawn(
        &RuntimeLimits {
            drain_grace: grace,
            ..Harness::limits()
        },
        &script,
    );
    let inflight = harness.submit().await;
    wait_until("the in-flight claim", || script.entered() == 1).await;

    let started = tokio::time::Instant::now();
    let stopping = tokio::spawn(runtime.stop());
    let late = harness.submit().await;
    stopping.await.expect("the runtime stops");
    let drained = started.elapsed();
    assert!(
        drained >= grace && drained < grace + Duration::from_secs(5),
        "shutdown waits out the grace and no longer: {drained:?}"
    );
    assert_eq!(script.entered(), 1, "no execution starts after shutdown");
    for run in [inflight, late] {
        let row = harness.seed.execution(run).await.expect("execution reads");
        assert_eq!(
            (row.status.as_str(), row.attempts),
            ("pending", 0),
            "{run} is unclaimed or released with its attempt refunded"
        );
        assert_eq!(
            harness.lease(run).await.1,
            None,
            "{run} holds no live lease"
        );
    }
    assert!(harness.writes().await.is_empty());

    script.release();
    let restarted = harness.spawn(&Harness::limits(), &script);
    for run in [inflight, late] {
        let row = harness.wait_execution(run, status("completed")).await;
        assert_eq!(row.attempts, 1, "{run} completes on one charged attempt");
        assert!(row.result_id.is_some());
    }
    assert_eq!(
        harness
            .seed
            .executions()
            .await
            .expect("executions read")
            .len(),
        2,
        "recovery reuses the durable identities rather than enqueueing anew"
    );
    restarted.stop().await;
}

/// Shutdown stops claiming and, once the drain grace elapses, releases a run
/// still executing with its attempt refunded.
///
/// # Panics
/// Panics when the runtime does not stop or the run is not released.
#[tokio::test]
async fn shutdown_releases_runs_still_in_flight_after_the_grace() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    script.push(EngineOutcome::Completed(unscored_report()));
    let runtime = harness.spawn(
        &RuntimeLimits {
            drain_grace: Duration::from_millis(300),
            ..Harness::limits()
        },
        &script,
    );
    let run = harness.submit().await;
    wait_until("the claim", || script.entered() == 1).await;

    runtime.stop().await;
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!((row.status.as_str(), row.attempts), ("pending", 0));
    assert!(
        !harness
            .server
            .state()
            .verification
            .health
            .is_up(RuntimeCapability::Runner)
    );
    assert!(harness.writes().await.is_empty());
}

/// Shutdown waits for a run that finishes within the drain grace and lets it
/// publish and complete.
///
/// # Panics
/// Panics when the run does not complete before the runtime stops.
#[tokio::test]
async fn shutdown_drains_runs_that_finish_within_the_grace() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    script.push(EngineOutcome::Completed(unscored_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let run = harness.submit().await;
    wait_until("the claim", || script.entered() == 1).await;

    let stopping = tokio::spawn(runtime.stop());
    tokio::time::sleep(Duration::from_millis(200)).await;
    script.release();
    stopping.await.expect("the runtime stops");
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(row.status, "completed");
    assert_eq!(
        harness.writes().await,
        vec![OUTPUTS.to_owned(), RESULTS.to_owned()]
    );
}

/// Concurrent runtimes ticking the same due occurrence, and a runtime
/// restarted after them, create exactly one run, accepted for the binding
/// owner with SYSTEM as actor, and health is not degraded.
///
/// # Panics
/// Panics when a duplicate run is created, the scheduler is not composed, or
/// health degrades.
#[tokio::test]
async fn schedulers_create_one_run_per_occurrence_across_ticks_and_restart() {
    let harness = Harness::start().await;
    let (owner, principal) = harness
        .seed
        .service("owner")
        .await
        .expect("owner registers");
    let binding = harness
        .seed
        .bind_schedule(&owner, &owner, &harness.verifier, "0 2 * * *", Vec::new())
        .await
        .expect("binding projects");
    harness
        .seed
        .activate(principal, &owner)
        .await
        .expect("owner activates");
    harness.make_due(binding).await;
    let runtime = || {
        VerificationRuntime::builder(harness.server.state())
            .limits(Harness::limits())
            .build()
            .expect("the runtime composes")
    };
    let first = runtime();
    assert!(first.composes(RuntimeCapability::Scheduler));
    let first = RunningRuntime::spawn(first);
    let second = RunningRuntime::spawn(runtime());
    let deadline = tokio::time::Instant::now() + WAIT;
    while harness
        .seed
        .executions()
        .await
        .expect("executions read")
        .is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the occurrence was never scheduled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!harness.server.state().verification.health.is_degraded());
    first.stop().await;
    second.stop().await;

    let restarted = RunningRuntime::spawn(runtime());
    tokio::time::sleep(Duration::from_millis(300)).await;
    restarted.stop().await;
    let runs = harness.seed.executions().await.expect("executions read");
    assert_eq!(runs.len(), 1, "one run per occurrence");
    let pair: (Uuid, Uuid) =
        sqlx::query_as("SELECT sub_principal_id, act_principal_id FROM wyrd.verifier_executions")
            .fetch_one(&harness.assertion)
            .await
            .expect("the run's pair reads");
    assert_eq!(
        pair,
        (principal.as_uuid(), harness.seed.system_principal()),
        "a scheduled run serves its owner with SYSTEM as actor"
    );
}

/// The production bound server composes the runtime when enabled, reports it
/// ready, and still shuts down cleanly; an ordinary test server composes none.
///
/// # Panics
/// Panics when composition, readiness, or shutdown differ.
#[tokio::test]
async fn bound_server_composes_the_runtime_and_reports_it_ready() {
    let plain = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("plain server starts");
    assert!(!plain.state().verification.health.is_composed());
    plain.shutdown().await.expect("plain server shuts down");

    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("server starts");
    let health = std::sync::Arc::clone(&server.state().verification.health);
    wait_until("runtime up", || {
        health.is_up(RuntimeCapability::Scheduler) && health.is_up(RuntimeCapability::Runner)
    })
    .await;
    let readiness = std::sync::Arc::clone(&server.state().health.readiness);
    wait_until("verification readiness", || {
        readiness
            .load()
            .verification
            .as_ref()
            .is_some_and(|probe| probe.ok)
    })
    .await;
    server.shutdown().await.expect("server shuts down cleanly");
    assert!(!health.is_up(RuntimeCapability::Runner));
}

/// A scheduler cancelled while the transaction settling its occurrence is
/// parked holding the due binding commits nothing: the uncommitted cursor
/// advance rolls back once the lock is released, and no run exists.
///
/// The owner is never activated, so the occurrence settles as skipped in the
/// scheduler's own transaction, the one queue write a scheduler still makes;
/// a run is admitted only by the queue writer after its input's
/// acknowledgement.
///
/// # Panics
/// Panics when the scheduler never blocks, does not stop while blocked, or a
/// run or cursor advance commits after cancellation.
#[tokio::test]
async fn cancelled_scheduler_rolls_back_its_blocked_occurrence() {
    let harness = Harness::start().await;
    let (owner, _) = harness
        .seed
        .service("owner")
        .await
        .expect("owner registers");
    let binding = harness
        .seed
        .bind_schedule(&owner, &owner, &harness.verifier, "0 2 * * *", Vec::new())
        .await
        .expect("binding projects");
    harness.make_due(binding).await;
    let armed = harness.cursor(binding).await;
    assert!(armed.is_some(), "the schedule cursor is due");

    let blocker = harness.block_writes("wyrd.verification_bindings").await;
    let runtime = RunningRuntime::spawn(
        VerificationRuntime::builder(harness.server.state())
            .limits(Harness::limits())
            .build()
            .expect("the scheduler composes"),
    );
    let pid = harness
        .wait_blocked_writer("wyrd.verification_bindings")
        .await;
    let holds_binding: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid = $1 AND granted \
         AND relation = 'wyrd.verification_bindings'::regclass)",
    )
    .bind(pid)
    .fetch_one(&harness.assertion)
    .await
    .expect("binding locks read");
    assert!(
        holds_binding,
        "the blocked occurrence holds the due binding"
    );

    runtime.stop().await;
    blocker.rollback().await.expect("blocker releases");
    harness.wait_backend_settled(pid).await;

    assert!(
        harness
            .seed
            .executions()
            .await
            .expect("executions read")
            .is_empty(),
        "no run commits after cancellation"
    );
    assert_eq!(
        harness.cursor(binding).await,
        armed,
        "the cursor advance rolled back"
    );
}

/// Fully qualified table every queued execution's input record lands in.
const INPUTS: &str = "bifrost.verification.execution_inputs";

impl Harness {
    /// A scheduler over this server's Postgres, Scribe outbox, and tenant
    /// issuer, run pass by pass by the test with no runner composed.
    fn scheduler(&self) -> VerificationScheduler {
        let state = self.server.state();
        VerificationScheduler::new(
            state.clone(),
            self.server.operator_pool(),
            VerifierExecutionQueue::default(),
            BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox())),
            DriftEngine::new(state.clone(), Duration::from_secs(30)),
            Duration::from_secs(1),
        )
    }

    /// Register a fresh active owner of a due `0 2 * * *` schedule of the
    /// harness Verifier and return its binding and armed cursor.
    ///
    /// # Panics
    /// Panics when the owner, binding, or activation write fails.
    async fn due_schedule(&self, owner: &str) -> (BindingId, Option<DateTime<Utc>>) {
        let (owner, principal) = self.seed.service(owner).await.expect("owner registers");
        let binding = self
            .seed
            .bind_schedule(&owner, &owner, &self.verifier, "0 2 * * *", Vec::new())
            .await
            .expect("binding projects");
        self.seed
            .activate(principal, &owner)
            .await
            .expect("owner activates");
        self.make_due(binding).await;
        (binding, self.cursor(binding).await)
    }

    /// Run `scheduler`'s passes until one decides an occurrence, which the
    /// queue claims only 30 seconds after its cursor, and
    /// return that pass's ticks.
    ///
    /// # Panics
    /// Panics when a pass fails or none decides an occurrence within
    /// [`WAIT`].
    async fn due_pass(scheduler: &VerificationScheduler) -> Vec<ScheduleTick> {
        let stop = CancellationToken::new();
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let ticks = scheduler.pass(&stop).await.expect("the pass runs");
            if !ticks.is_empty() {
                return ticks;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no occurrence came due"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Sets the fixture tenant's own ingress budget, with `on_exhaustion`, to 10
/// bytes and publishes 10 measured bytes, exhausting it.
///
/// # Panics
/// Panics when the usage cannot be published.
async fn exhaust_ingress(server: &WyrdTestServer, on_exhaustion: &str) {
    let state = server.state();
    let rules = serde_json::json!({ "bifrost_ingress": {
        "period": "calendar_month_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
    } });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            server.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;
}

/// An exhausted ingress `reject` budget settles a due scheduled occurrence
/// as skipped for the budget, creating no run and moving the cursor to the
/// next occurrence; a run accepted before exhaustion is still claimed and
/// completes with its outputs and result written; once the budget only
/// tracks, the next due occurrence is scheduled.
///
/// # Panics
/// Panics when the refused occurrence creates a run, is settled otherwise
/// or leaves the cursor due, the accepted run does not complete with its
/// writes, or the tracked occurrence is not scheduled.
#[tokio::test]
async fn exhausted_ingress_budget_skips_scheduled_occurrences() {
    use wyrd_sql::queries::verifier_executions::ScheduleSkip;

    let harness = Harness::start().await;
    let accepted = harness.submit().await;
    exhaust_ingress(&harness.server, "reject").await;
    // The run's timeout counts from admission, so it runs before the
    // occurrence's scheduling wait, and its runtime stops before the
    // scheduler under test passes.
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(drifting_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let row = harness.wait_execution(accepted, status("completed")).await;
    assert!(
        row.result_id.is_some(),
        "the accepted run writes its result"
    );
    assert_eq!(
        harness.writes().await,
        vec![OUTPUTS.to_owned(), RESULTS.to_owned()],
        "the budget refuses none of the accepted run's writes"
    );
    runtime.stop().await;

    let (binding, armed) = harness.due_schedule("owner").await;
    let scheduler = harness.scheduler();

    let ticks = Harness::due_pass(&scheduler).await;
    let [tick] = ticks.as_slice() else {
        panic!("one occurrence is due: {ticks:?}");
    };
    assert_eq!(tick.binding_id, binding);
    assert_eq!(
        tick.outcome,
        ScheduleOutcome::Skipped(ScheduleSkip::BudgetRejected)
    );
    assert_eq!(
        harness.seed.executions().await.expect("executions read"),
        [accepted],
        "a refused occurrence creates no run"
    );
    let advanced = harness.cursor(binding).await;
    assert_ne!(advanced, armed, "the cursor moves to the next occurrence");
    assert_eq!(advanced, tick.next_run_at);

    exhaust_ingress(&harness.server, "allow_and_report").await;
    harness.make_due(binding).await;
    let ticks = Harness::due_pass(&scheduler).await;
    assert!(
        matches!(
            ticks.as_slice(),
            [ScheduleTick {
                outcome: ScheduleOutcome::Enqueued(_),
                ..
            }]
        ),
        "a tracking budget schedules the occurrence: {ticks:?}"
    );
}

/// A scheduled run is admitted only by its own input record's
/// acknowledgement: while that record's Scribe write is held, the pass has
/// staged the run but no queue row exists, the cursor stays due, another
/// queued execution's admission does not admit it, and a later pass does not
/// prepare the occurrence again. Once the write is released, a direct
/// execution racing it returns with its state accepted, the run is admitted
/// under its staged identity, and the cursor moves to the tick's next
/// occurrence in the same commit.
///
/// # Panics
/// Panics when a run exists before its input is acknowledged, the cursor
/// moves early, the occurrence is prepared twice, the direct execution does
/// not return, or the acknowledged run or cursor differs.
#[tokio::test]
async fn queued_origins_require_their_own_input_ack() {
    let harness = Harness::start().await;
    let (binding, armed) = harness.due_schedule("owner").await;
    assert!(armed.is_some(), "activation armed the schedule cursor");
    // Registered before the stall: its storage row shares the held tenant's
    // outbox lanes and would otherwise wait behind the stalled write.
    let (verifier, subject, _, jwt) = traced_tenant(
        &harness.server,
        harness.server.pg_fixture().data_tenant_id(),
        "direct-caller",
        Registration::Declared,
    )
    .await;
    harness.server.flush_bifrost().await.expect("setup settles");
    let scheduler = harness.scheduler();
    let stop = CancellationToken::new();

    let stall = harness
        .server
        .stall_next_bifrost_write_into(INPUTS)
        .expect("Scribe stalls");
    let ticks = Harness::due_pass(&scheduler).await;
    let [tick] = ticks.as_slice() else {
        panic!("one occurrence is due: {ticks:?}");
    };
    let ScheduleOutcome::Enqueued(staged) = tick.outcome else {
        panic!("the occurrence calls for a run: {tick:?}");
    };
    stall.wait_entered().await;
    assert!(
        harness
            .seed
            .executions()
            .await
            .expect("executions read")
            .is_empty(),
        "no run exists before its input is acknowledged"
    );
    assert_eq!(harness.cursor(binding).await, armed, "the cursor stays due");
    let elsewhere = DataTenantId::new_v7();
    harness
        .server
        .pg_fixture()
        .seed_additional_tenant_with_uuid(elsewhere, "queued-elsewhere")
        .await
        .expect("second tenant seeds");
    let (queued, queued_subject, _, caller) = traced_tenant(
        &harness.server,
        elsewhere,
        "queued-caller",
        Registration::Declared,
    )
    .await;
    let other = enqueue(&harness.server, &caller, (&queued, &queued_subject)).await;
    let reader = VerificationFixture::provision(harness.server.state(), elsewhere)
        .await
        .expect("tenant provisions");
    wait_execution_in(&reader, other, status("pending")).await;
    assert!(
        harness
            .seed
            .executions()
            .await
            .expect("executions read")
            .is_empty(),
        "another execution's acknowledged admission does not admit the held run"
    );
    let again = scheduler.pass(&stop).await.expect("the pass runs");
    assert!(
        again.is_empty(),
        "the outstanding occurrence is not prepared again: {again:?}"
    );
    let (direct, ()) = tokio::join!(
        traced_execute(
            &harness.server,
            Some(&jwt),
            (&verifier, &subject),
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        ),
        async {
            stall.release();
            stall.wait_completed().await;
        }
    );
    assert_eq!(
        direct,
        axum::http::StatusCode::OK,
        "a direct execution racing a held queued input returns once Scribe accepts its state"
    );

    harness
        .server
        .flush_bifrost()
        .await
        .expect("the held input is acknowledged and admitted");
    assert_eq!(
        harness.seed.executions().await.expect("executions read"),
        vec![staged],
        "the acknowledged run is admitted under its staged identity"
    );
    assert_eq!(
        harness.cursor(binding).await,
        tick.next_run_at,
        "admission moves the cursor to the next occurrence"
    );
}

/// Advisory lock key the scheduler commit-race test's deferred trigger waits on.
const SCHEDULE_COMMIT_LOCK: i64 = 0x5752_5343;

/// A scheduler cancelled while an occurrence's `COMMIT` is in flight awaits
/// that commit to a known result before closing: exactly one cursor advance
/// is committed, no later occurrence starts, and a restart preserves it
/// while settling only the untouched binding.
///
/// Neither owner is activated, so each occurrence settles as skipped in the
/// scheduler's own transaction, the one commit a scheduler still selects; a
/// run's admission is the queue writer's. A test-scoped deferred constraint
/// trigger on binding updates makes that `COMMIT` wait on an advisory lock
/// the test holds, so the cursor advance is applied and the commit selected
/// when `stop` fires.
///
/// # Panics
/// Panics when the commit never blocks, the scheduler closes before its
/// selected commit resolves, a second occurrence starts after cancellation,
/// or restart loses the committed advance or never settles the other.
#[tokio::test]
async fn scheduler_awaits_its_selected_commit_before_closing() {
    let harness = Harness::start().await;
    let mut bindings = Vec::new();
    for name in ["first", "second"] {
        let (owner, _) = harness.seed.service(name).await.expect("owner registers");
        bindings.push(
            harness
                .seed
                .bind_schedule(&owner, &owner, &harness.verifier, "0 2 * * *", Vec::new())
                .await
                .expect("binding projects"),
        );
    }
    let mut armed = Vec::new();
    for binding in &bindings {
        harness.make_due(*binding).await;
        armed.push(harness.cursor(*binding).await);
    }
    sqlx::query(
        "CREATE FUNCTION wyrd.test_hold_schedule_commit() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM pg_advisory_xact_lock(TG_ARGV[0]::bigint); RETURN NULL; END $$",
    )
    .execute(&harness.assertion)
    .await
    .expect("hold function creates");
    sqlx::query("GRANT EXECUTE ON FUNCTION wyrd.test_hold_schedule_commit() TO PUBLIC")
        .execute(&harness.assertion)
        .await
        .expect("hold function grants");
    sqlx::query(AssertSqlSafe(format!(
        "CREATE CONSTRAINT TRIGGER test_hold_schedule_commit \
         AFTER UPDATE ON wyrd.verification_bindings \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
         EXECUTE FUNCTION wyrd.test_hold_schedule_commit('{SCHEDULE_COMMIT_LOCK}')"
    )))
    .execute(&harness.assertion)
    .await
    .expect("hold trigger creates");
    let mut holder = harness.assertion.acquire().await.expect("holder connects");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(SCHEDULE_COMMIT_LOCK)
        .execute(&mut *holder)
        .await
        .expect("commit lock holds");

    let scheduler_only = || {
        VerificationRuntime::builder(harness.server.state())
            .limits(Harness::limits())
            .build()
            .expect("the scheduler composes")
    };
    let mut runtime = RunningRuntime::spawn(scheduler_only());
    let pid = harness.wait_advisory_waiter(SCHEDULE_COMMIT_LOCK).await;
    runtime.stop.cancel();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut runtime.task)
            .await
            .is_err(),
        "the scheduler does not close while its selected commit is unresolved"
    );
    assert_eq!(
        harness.wait_advisory_waiter(SCHEDULE_COMMIT_LOCK).await,
        pid,
        "the selected commit is still in flight"
    );
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(SCHEDULE_COMMIT_LOCK)
        .execute(&mut *holder)
        .await
        .expect("commit lock releases");
    runtime.stop().await;

    let mut cursors = Vec::new();
    for binding in &bindings {
        cursors.push(harness.cursor(*binding).await);
    }
    let advanced: Vec<usize> = (0..bindings.len())
        .filter(|index| cursors[*index] != armed[*index])
        .collect();
    assert_eq!(
        advanced.len(),
        1,
        "one committed cursor advance, no later occurrence: {cursors:?} from {armed:?}"
    );

    sqlx::query("DROP TRIGGER test_hold_schedule_commit ON wyrd.verification_bindings")
        .execute(&harness.assertion)
        .await
        .expect("hold trigger drops");
    sqlx::query("DROP FUNCTION wyrd.test_hold_schedule_commit()")
        .execute(&harness.assertion)
        .await
        .expect("hold function drops");
    let committed = advanced[0];
    let untouched = 1 - committed;
    let restarted = RunningRuntime::spawn(scheduler_only());
    let deadline = tokio::time::Instant::now() + WAIT;
    while harness.cursor(bindings[untouched]).await == armed[untouched] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the untouched occurrence was never settled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    restarted.stop().await;
    assert_eq!(
        harness.cursor(bindings[committed]).await,
        cursors[committed],
        "restart preserves the committed cursor advance"
    );
    assert!(
        harness
            .seed
            .executions()
            .await
            .expect("executions read")
            .is_empty(),
        "skipped occurrences create no run"
    );
}

/// A runner cancelled while its claim transaction is parked admits nothing:
/// the uncommitted claim rolls back once the lock is released, so the run
/// stays pending with no attempt charged and never executes.
///
/// # Panics
/// Panics when the runner never blocks, does not stop while blocked, or the
/// run is leased, charged, executed, or published after cancellation.
#[tokio::test]
async fn cancelled_runner_rolls_back_its_blocked_claim() {
    let harness = Harness::start().await;
    let run = harness.submit().await;
    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(unscored_report()));

    let blocker = harness.block_writes("wyrd.verifier_executions").await;
    let runtime = harness.spawn(&Harness::limits(), &script);
    let pid = harness
        .wait_blocked_writer("wyrd.verifier_executions")
        .await;

    runtime.stop().await;
    blocker.rollback().await.expect("blocker releases");
    harness.wait_backend_settled(pid).await;

    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.attempts),
        ("pending", 0),
        "the claim rolled back: no lease and no charged attempt"
    );
    assert_eq!(script.entered(), 0, "nothing executed");
    assert!(harness.writes().await.is_empty(), "nothing published");
}

/// Advisory lock key the commit-race test's deferred trigger waits on.
const CLAIM_COMMIT_LOCK: i64 = 0x5752_4144;

/// A claim whose commit completes after shutdown began is released through
/// the fenced release transition with its attempt refunded, and never
/// executes or publishes.
///
/// A test-scoped deferred constraint trigger on the run makes the claim's
/// `COMMIT` wait on an advisory lock the test holds, so the claim is already
/// applied and its commit in flight when `stop` fires; releasing the lock lets
/// the commit win the race.
///
/// # Panics
/// Panics when the commit never blocks, the committed claim is not released
/// with its attempt refunded, or the run executes or publishes.
#[tokio::test]
async fn claim_committed_after_cancellation_is_released_unexecuted() {
    let harness = Harness::start().await;
    let run = harness.submit().await;
    assert_eq!(harness.lease(run).await, (None, None), "never claimed");
    sqlx::query(
        "CREATE FUNCTION wyrd.test_hold_claim_commit() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM pg_advisory_xact_lock(TG_ARGV[0]::bigint); RETURN NULL; END $$",
    )
    .execute(&harness.assertion)
    .await
    .expect("hold function creates");
    sqlx::query("GRANT EXECUTE ON FUNCTION wyrd.test_hold_claim_commit() TO PUBLIC")
        .execute(&harness.assertion)
        .await
        .expect("hold function grants");
    // The run ID is a typed UUID the test minted, not caller input.
    sqlx::query(AssertSqlSafe(format!(
        "CREATE CONSTRAINT TRIGGER test_hold_claim_commit \
         AFTER UPDATE ON wyrd.verifier_executions \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
         WHEN (NEW.execution_id = '{run}'::uuid AND NEW.status = 'running') \
         EXECUTE FUNCTION wyrd.test_hold_claim_commit('{CLAIM_COMMIT_LOCK}')"
    )))
    .execute(&harness.assertion)
    .await
    .expect("hold trigger creates");
    let mut holder = harness.assertion.acquire().await.expect("holder connects");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(CLAIM_COMMIT_LOCK)
        .execute(&mut *holder)
        .await
        .expect("commit lock holds");

    let script = EngineScript::default();
    script.push(EngineOutcome::Completed(unscored_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    harness.wait_advisory_waiter(CLAIM_COMMIT_LOCK).await;
    runtime.stop.cancel();
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(CLAIM_COMMIT_LOCK)
        .execute(&mut *holder)
        .await
        .expect("commit lock releases");
    runtime.stop().await;

    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.attempts),
        ("pending", 0),
        "the committed claim was released with its attempt refunded"
    );
    let (token, expires) = harness.lease(run).await;
    assert!(
        token.is_some(),
        "the claim committed: its now-fenced lease token remains"
    );
    assert_eq!(expires, None, "the released run holds no live lease");
    assert_eq!(script.entered(), 0, "the released claim never executed");
    assert!(harness.writes().await.is_empty(), "nothing published");
    assert_eq!(
        harness.statuses(run).await,
        ["running", "pending"],
        "the release records the status it returned the run to"
    );

    sqlx::query("DROP TRIGGER test_hold_claim_commit ON wyrd.verifier_executions")
        .execute(&harness.assertion)
        .await
        .expect("hold trigger drops");
    sqlx::query("DROP FUNCTION wyrd.test_hold_claim_commit()")
        .execute(&harness.assertion)
        .await
        .expect("hold function drops");
}

/// Write a small Parquet artifact for `data` and record it as a completed
/// Card file in the object inventory, so a fit of a baseline pinned to
/// `data` decodes and settles `ready`.
///
/// # Panics
/// Panics when the Parquet encode, the storage write, or the inventory
/// record fails.
async fn baseline_artifact(server: &WyrdTestServer, seed: &VerificationFixture, data: &CardUid) {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "latency_ms",
        DataType::Float64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Float64Array::from(vec![1.0, 2.0, 3.0]))],
    )
    .expect("baseline batch");
    let mut bytes = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).expect("parquet writer");
    writer.write(&batch).expect("batch writes");
    writer.close().expect("writer closes");

    let sha256 = STANDARD.encode(Sha256::digest(&bytes));
    let path = wyrd_storage::tenant_path::build(seed.tenant(), data.as_str(), "data/data.parquet");
    let storage = &server.state().storage;
    let object = wyrd_storage::tenant_path::validate(&path, seed.tenant()).expect("valid path");
    storage
        .put_object(
            &object,
            bytes.clone(),
            wyrd_spec::storage::ObjectDetail {
                sha256: Some(sha256),
                content_type: Some("application/vnd.apache.parquet".to_owned()),
                ..wyrd_spec::storage::ObjectDetail::default()
            },
        )
        .await
        .expect("artifact writes");
}

/// Read `(state, attempts)` of `verifier`'s baseline row.
///
/// # Panics
/// Panics when the read fails or the row does not exist.
async fn baseline_row(harness: &Harness, verifier: &CardUid) -> (String, i32) {
    sqlx::query_as(
        "SELECT state, attempts FROM wyrd.drift_baselines \
          WHERE data_tenant_id = $1 AND verifier_uid = $2",
    )
    .bind(harness.seed.tenant().as_uuid())
    .bind(verifier.as_uuid())
    .fetch_one(&harness.assertion)
    .await
    .expect("baseline row reads")
}

/// A fitter over `harness`'s server with `drain_grace`, holding fits at `gate`.
///
/// # Panics
/// Panics when the server has no operator pool.
fn fitter(harness: &Harness, drain_grace: Duration, gate: &FitGate) -> Arc<BaselineFitter> {
    let state = harness.server.state();
    let limits = RuntimeLimits {
        drain_grace,
        ..Harness::limits()
    };
    Arc::new(
        BaselineFitter::new(
            state.postgres.wyrd().clone(),
            state
                .postgres
                .operator_pool()
                .expect("server has an operator pool"),
            state.clone(),
            &limits,
        )
        .with_fit_gate(gate.clone()),
    )
}

/// Baseline fitting follows the runtime's shutdown drain.
///
/// A fit admitted before shutdown finishes inside the drain grace and settles
/// `ready`. A fit still running when a short grace elapses is cancelled,
/// awaited, and released to `pending` with its attempt refunded. After
/// shutdown a pass admits no claim, so the released row stays unclaimed.
///
/// # Panics
/// Panics when a fitter does not drain within [`WAIT`], an admitted fit does
/// not settle `ready`, a cut-off fit is not released, or a claim is admitted
/// after shutdown.
#[tokio::test]
async fn baseline_fit_drains_within_grace_then_releases() {
    let harness = Harness::start().await;
    baseline_artifact(&harness.server, &harness.seed, &harness.subject).await;
    let gate = FitGate::default();
    gate.hold();

    let draining = fitter(&harness, Duration::from_secs(10), &gate);
    let stop = CancellationToken::new();
    let task = tokio::spawn(Arc::clone(&draining).run(stop.clone()));
    pending_baseline(
        &harness.server,
        &harness.seed,
        &harness.verifier,
        &harness.subject,
    )
    .await;
    wait_until("the first fit is admitted", || gate.entered() == 1).await;
    stop.cancel();
    assert!(!task.is_finished(), "an admitted fit holds the drain open");
    assert_eq!(
        baseline_row(&harness, &harness.verifier).await,
        ("building".to_owned(), 1)
    );
    gate.release();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the fitter drains within the wait")
        .expect("the fitter does not panic");
    assert_eq!(
        baseline_row(&harness, &harness.verifier).await,
        ("ready".to_owned(), 1),
        "a fit admitted before shutdown settles inside the grace"
    );

    let cut_off = harness
        .seed
        .drift_verifier("drift-cut-off")
        .await
        .expect("verifier registers");
    gate.hold();
    let releasing = fitter(&harness, Duration::from_millis(100), &gate);
    let stop = CancellationToken::new();
    let task = tokio::spawn(Arc::clone(&releasing).run(stop.clone()));
    pending_baseline(&harness.server, &harness.seed, &cut_off, &harness.subject).await;
    wait_until("the second fit is admitted", || gate.entered() == 2).await;
    stop.cancel();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the fitter releases within the wait")
        .expect("the fitter does not panic");
    assert_eq!(
        baseline_row(&harness, &cut_off).await,
        ("pending".to_owned(), 0),
        "a fit past the grace is released with its attempt refunded"
    );

    let settled = releasing.pass(&stop).await.expect("pass reads due tenants");
    assert_eq!(settled, 0, "no claim is admitted after shutdown");
    assert_eq!(gate.entered(), 2, "no fit starts after shutdown");
    assert_eq!(
        baseline_row(&harness, &cut_off).await,
        ("pending".to_owned(), 0)
    );
}

/// A fitter stopped while its claim transaction is parked admits nothing:
/// the uncommitted claim rolls back once the lock is released, so the
/// baseline stays pending with no attempt charged and no fit starts.
///
/// # Panics
/// Panics when the fitter never blocks, does not stop while blocked, or the
/// baseline is leased, charged, or fitted after shutdown.
#[tokio::test]
async fn stopped_fitter_rolls_back_its_blocked_claim() {
    let harness = Harness::start().await;
    pending_baseline(
        &harness.server,
        &harness.seed,
        &harness.verifier,
        &harness.subject,
    )
    .await;
    let gate = FitGate::default();
    let blocker = harness.block_writes("wyrd.drift_baselines").await;
    let stop = CancellationToken::new();
    let task = tokio::spawn(fitter(&harness, Duration::from_secs(10), &gate).run(stop.clone()));
    let pid = harness.wait_blocked_writer("wyrd.drift_baselines").await;

    stop.cancel();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the fitter stops while its claim is blocked")
        .expect("the fitter does not panic");
    blocker.rollback().await.expect("blocker releases");
    harness.wait_backend_settled(pid).await;

    assert_eq!(
        baseline_row(&harness, &harness.verifier).await,
        ("pending".to_owned(), 0),
        "the claim rolled back: no lease and no charged attempt"
    );
    assert_eq!(gate.entered(), 0, "no fit started");
}

/// Advisory lock key the fitter commit-race test's deferred trigger waits on.
const FIT_CLAIM_COMMIT_LOCK: i64 = 0x5752_4446;

/// A fit claim whose commit completes after shutdown began is released
/// through the fenced release transition with its attempt refunded, and is
/// never fitted.
///
/// A test-scoped deferred constraint trigger on the baseline makes the
/// claim's `COMMIT` wait on an advisory lock the test holds, so the claim is
/// already applied and its commit in flight when `stop` fires; releasing the
/// lock lets the commit win the race.
///
/// # Panics
/// Panics when the commit never blocks, the committed claim is not released
/// with its attempt refunded, or the claim is fitted.
#[tokio::test]
async fn fit_claim_committed_after_shutdown_is_released_unfitted() {
    let harness = Harness::start().await;
    pending_baseline(
        &harness.server,
        &harness.seed,
        &harness.verifier,
        &harness.subject,
    )
    .await;
    sqlx::query(
        "CREATE FUNCTION wyrd.test_hold_fit_claim_commit() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN \
         PERFORM pg_advisory_xact_lock(TG_ARGV[0]::bigint); RETURN NULL; END $$",
    )
    .execute(&harness.assertion)
    .await
    .expect("hold function creates");
    sqlx::query("GRANT EXECUTE ON FUNCTION wyrd.test_hold_fit_claim_commit() TO PUBLIC")
        .execute(&harness.assertion)
        .await
        .expect("hold function grants");
    // The Verifier UID is a typed UUID the fixture minted, not caller input.
    sqlx::query(AssertSqlSafe(format!(
        "CREATE CONSTRAINT TRIGGER test_hold_fit_claim_commit \
         AFTER UPDATE ON wyrd.drift_baselines \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
         WHEN (NEW.verifier_uid = '{}'::uuid AND NEW.state = 'building') \
         EXECUTE FUNCTION wyrd.test_hold_fit_claim_commit('{FIT_CLAIM_COMMIT_LOCK}')",
        harness.verifier.as_uuid()
    )))
    .execute(&harness.assertion)
    .await
    .expect("hold trigger creates");
    let mut holder = harness.assertion.acquire().await.expect("holder connects");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(FIT_CLAIM_COMMIT_LOCK)
        .execute(&mut *holder)
        .await
        .expect("commit lock holds");

    let gate = FitGate::default();
    let stop = CancellationToken::new();
    let task = tokio::spawn(fitter(&harness, Duration::from_secs(10), &gate).run(stop.clone()));
    harness.wait_advisory_waiter(FIT_CLAIM_COMMIT_LOCK).await;
    stop.cancel();
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(FIT_CLAIM_COMMIT_LOCK)
        .execute(&mut *holder)
        .await
        .expect("commit lock releases");
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the fitter stops after its late commit")
        .expect("the fitter does not panic");

    assert_eq!(
        baseline_row(&harness, &harness.verifier).await,
        ("pending".to_owned(), 0),
        "the committed claim was released with its attempt refunded"
    );
    let token: Option<Uuid> = sqlx::query_scalar(
        "SELECT lease_token FROM wyrd.drift_baselines \
          WHERE data_tenant_id = $1 AND verifier_uid = $2",
    )
    .bind(harness.seed.tenant().as_uuid())
    .bind(harness.verifier.as_uuid())
    .fetch_one(&harness.assertion)
    .await
    .expect("lease token reads");
    assert!(
        token.is_some(),
        "the claim committed: its now-fenced lease token remains"
    );
    assert_eq!(gate.entered(), 0, "the released claim was never fitted");

    sqlx::query("DROP TRIGGER test_hold_fit_claim_commit ON wyrd.drift_baselines")
        .execute(&harness.assertion)
        .await
        .expect("hold trigger drops");
    sqlx::query("DROP FUNCTION wyrd.test_hold_fit_claim_commit()")
        .execute(&harness.assertion)
        .await
        .expect("hold function drops");
}

/// The runner's first logged claim round.
///
/// # Panics
/// Panics when the runner logged no claim round.
fn first_runner_round(logs: &LogCapture) -> String {
    logs.text()
        .lines()
        .find(|line| line.contains("claim round") && line.contains(r#"capability="runner""#))
        .map(str::to_owned)
        .expect("the runner logs its claim rounds")
}

/// With more than 64 tenants each holding a claimable run and a slot for
/// each, the runner's first claim round considers and claims every one of
/// them.
///
/// # Panics
/// Panics when seeding fails, the first round misses a tenant, or a run does
/// not complete.
#[tokio::test]
async fn every_tenant_is_claimed_in_the_first_round() {
    claim_first_round(70, 70).await;
}

/// With more due tenants than execution slots, the runner's first claim
/// round claims only as many executions as it has slots; the rest are
/// claimed once a running execution finishes.
///
/// # Panics
/// Panics when seeding fails, the first round claims past the slots, or a
/// run does not complete.
#[tokio::test]
async fn the_runner_claims_no_more_than_its_execution_slots() {
    claim_first_round(3, 2).await;
}

/// A parked attempt keeps its claim until Scribe acknowledges the parked
/// revision, and only then returns its row to the queue.
///
/// While the revision is held the row stays leased to the claim; once it is
/// acknowledged the row is pending again with its lease cleared and its
/// attempt refunded.
///
/// # Panics
/// Panics when the row returns to the queue before the acknowledgement or
/// stays leased after it.
#[tokio::test]
async fn a_parked_attempt_keeps_its_claim_until_acknowledged() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    let run = harness.submit().await;
    script.push(EngineOutcome::Parked(
        [SlotName::new("ci").expect("slot name")].into(),
        Vec::new(),
    ));
    let runtime = harness.spawn(&Harness::limits(), &script);
    wait_until("the claim", || script.entered() == 1).await;
    // Flush the claim's `running` status row, so the stall takes the park.
    harness.fault.sent().await;
    let stall = harness
        .server
        .stall_next_bifrost_write_into("bifrost.verification.execution_events")
        .expect("Scribe stalls");
    script.release();
    stall.wait_entered().await;
    let pool = harness.assertion.clone();
    let leased = || {
        sqlx::query_as::<_, (String, bool)>(
            "SELECT status, lease_expires_at IS NOT NULL
               FROM wyrd.verifier_executions WHERE execution_id = $1",
        )
        .bind(run.as_uuid())
        .fetch_one(&pool)
    };
    assert_eq!(
        leased().await.expect("lease reads"),
        ("running".to_owned(), true),
        "the held park keeps its claim"
    );

    stall.release();
    stall.wait_completed().await;
    let parked = wait_execution_in(&harness.seed, run, status("pending")).await;
    assert_eq!(parked.attempts, 0, "parking refunds its attempt");
    assert_eq!(
        leased().await.expect("lease reads"),
        ("pending".to_owned(), false),
        "the acknowledged park returns its row"
    );
    runtime.stop().await;
}

/// A burst of queued runs in one tenant is claimed in the runner's first
/// round up to its free slots, through repeated passes over the single due
/// tenant, not one run per round.
///
/// # Panics
/// Panics when a submission is refused, the first round claims another
/// count, or a run does not complete.
#[tokio::test]
async fn a_burst_in_one_tenant_is_claimed_in_one_round() {
    const BURST: usize = 5;
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    let mut runs = Vec::with_capacity(BURST);
    for _ in 0..BURST {
        runs.push(harness.submit().await);
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let limits = RuntimeLimits {
        execution_slots: BURST + 3,
        ..Harness::limits()
    };
    let runtime = harness.spawn(&limits, &script);
    wait_until("the burst executions", || script.entered() == BURST).await;
    let round = first_runner_round(&logs);
    assert!(
        round.contains("due=1") && round.contains(&format!("claimed={BURST}")),
        "the first round claims the whole burst of its one tenant: {round}"
    );
    script.release();
    for run in runs {
        wait_execution_in(&harness.seed, run, status("completed")).await;
    }
    runtime.stop().await;
}

/// A runner whose execution slots fill while its one tenant still has
/// queued runs claims the rest from the carried tenant as slots free,
/// without reading the due tenants again.
///
/// # Panics
/// Panics when a submission is refused, no runner round claims from carried
/// tenants, or a run does not complete.
#[tokio::test]
async fn a_saturated_runner_claims_from_its_carried_tenants() {
    const BURST: usize = 5;
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    let mut runs = Vec::with_capacity(BURST);
    for _ in 0..BURST {
        runs.push(harness.submit().await);
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let limits = RuntimeLimits {
        execution_slots: 2,
        poll_interval: Duration::from_secs(30),
        ..Harness::limits()
    };
    let runtime = harness.spawn(&limits, &script);
    wait_until("the slotted executions", || script.entered() == 2).await;
    script.release();
    for run in runs {
        wait_execution_in(&harness.seed, run, status("completed")).await;
    }
    let text = logs.text();
    let mut rounds = text
        .lines()
        .filter(|line| line.contains("claim round") && line.contains(r#"capability="runner""#));
    assert!(
        rounds.any(|line| line.contains("scanned=false") && !line.contains("claimed=0")),
        "a round claims from the carried tenant without a due read:\n{text}"
    );
    runtime.stop().await;
}

/// A submission accepted by this process wakes its idle runner at once, so
/// the run settles long before the 30-second poll interval would claim it.
///
/// # Panics
/// Panics when seeding or the request fails, or the run does not settle
/// within ten seconds.
#[tokio::test]
async fn a_local_submission_wakes_an_idle_runner() {
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let verifier = harness
        .seed
        .verifier("woken-assertion", &assertion_spec())
        .await
        .expect("assertion Verifier registers");
    let wyrd_testing::Bootstrap::User { jwt, .. } = harness
        .server
        .bootstrap_user("woken-run-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let limits = RuntimeLimits {
        poll_interval: Duration::from_secs(30),
        ..Harness::limits()
    };
    let runtime = harness.spawn(&limits, &EngineScript::default());
    wait_until("the runner's first empty round", || {
        logs.text()
            .lines()
            .any(|line| line.contains("claim round") && line.contains(r#"capability="runner""#))
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(10),
        traced_enqueue(
            &harness,
            &jwt,
            &verifier,
            "00-4bf92f3577b34da6a3ce929d0e0e4737-00f067aa0ba902b7-01",
        ),
    )
    .await
    .expect("the woken runner settles the run well before its poll interval");
    runtime.stop().await;
}

/// Seed `tenants` tenants with one claimable run each, hold the engine on a
/// runner with `slots` execution slots, and assert its first claim round
/// claims `min(tenants, slots)` before every run completes on release.
///
/// # Panics
/// Panics when seeding fails, the first round claims another count, or a
/// run does not complete.
async fn claim_first_round(tenants: usize, slots: usize) {
    let claimed = tenants.min(slots);
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    let mut runs = vec![(harness.seed.clone(), harness.submit().await)];
    for index in 1..tenants {
        let tenant = DataTenantId::new_v7();
        harness
            .server
            .pg_fixture()
            .seed_additional_tenant_with_uuid(tenant, &format!("claim-round-{index}"))
            .await
            .expect("tenant seeds");
        let (seed, subject, verifier) = seed_tenant(&harness.server, tenant, true).await;
        let run = seed
            .submit(&verifier, &subject, BTreeMap::new())
            .await
            .expect("run enqueues");
        runs.push((seed, run));
    }
    for _ in 0..tenants {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    // The deadline counts from admission, and seeding many tenants can
    // outlast the harness timeout before the runner starts.
    let limits = RuntimeLimits {
        execution_slots: slots,
        execution_timeout: Duration::from_mins(5),
        ..Harness::limits()
    };
    let runtime = harness.spawn(&limits, &script);
    wait_until("the slotted executions", || script.entered() == claimed).await;
    let round = first_runner_round(&logs);
    assert!(
        round.contains(&format!("due={tenants}")) && round.contains(&format!("claimed={claimed}")),
        "the first round claims one run per tenant up to the slots: {round}"
    );
    script.release();
    for (seed, run) in &runs {
        wait_execution_in(seed, *run, status("completed")).await;
    }
    runtime.stop().await;
}

/// A second run of the same target on one process resolves it from the
/// process cache without reading its Cards, and a run whose subject or
/// Verifier was deleted while it waited settles `errored` without executing
/// or writing, once the deletion's notification reaches the cache.
///
/// # Panics
/// Panics when the second run reads the target, a run of a deleted Card
/// executes or settles otherwise, or anything more is written.
#[tokio::test]
async fn verification_targets_are_cached_and_a_deleted_card_errors() {
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    for _ in 0..2 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let runtime = harness.spawn(&Harness::limits(), &script);
    for _ in 0..2 {
        let run = harness.submit().await;
        harness.wait_execution(run, status("completed")).await;
    }
    runtime.stop().await;
    let misses = logs
        .text()
        .lines()
        .filter(|line| line.contains("verification target cache miss"))
        .count();
    assert_eq!(misses, 1, "only the first run reads its target");

    let (gone, _) = harness
        .seed
        .service("gone")
        .await
        .expect("subject registers");
    let cache = &harness.server.state().verification.verifier_cards();
    for (subject, deleted, code) in [
        (&gone, &gone, "WYRD_VERIFICATION_400_INVALID_TARGET"),
        (&harness.subject, &harness.verifier, VERIFIER_UNAVAILABLE),
    ] {
        let orphan = harness
            .seed
            .submit(&harness.verifier, subject, BTreeMap::new())
            .await
            .expect("submission is accepted");
        let before = cache.invalidations();
        sqlx::query("UPDATE wyrd.cards SET status = 'deleted' WHERE card_uid = $1")
            .bind(deleted.as_uuid())
            .execute(&harness.assertion)
            .await
            .expect("the Card is deleted");
        wait_until("the deletion reaches the cache", || {
            cache.invalidations() != before
        })
        .await;
        let runtime = harness.spawn(&Harness::limits(), &script);
        let row = harness.wait_execution(orphan, status("errored")).await;
        assert_eq!(row.error_code.as_deref(), Some(code));
        runtime.stop().await;
    }
    assert_eq!(script.entered(), 2, "a deleted Card's run never executes");
    assert_eq!(
        harness.writes().await,
        [OUTPUTS, RESULTS, OUTPUTS, RESULTS].map(str::to_owned)
    );
}

/// A run executing longer than its lease keeps it through renewal on the
/// database clock, and a renewal that finds its token gone cancels the work,
/// which then stores and writes nothing.
///
/// # Panics
/// Panics when the lease is not extended, the run is reclaimed while live,
/// the taken token does not cancel the work, or anything is stored or
/// written.
#[tokio::test]
async fn renewal_keeps_a_long_run_and_a_taken_token_cancels_it() {
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    script.push(EngineOutcome::Completed(drifting_report()));
    let lease = Duration::from_secs(3);
    let runtime = harness.spawn(
        &RuntimeLimits {
            lease,
            ..Harness::limits()
        },
        &script,
    );
    let run = harness.submit().await;
    wait_until("the claim", || script.entered() == 1).await;
    let (token, claimed_expiry) = harness.lease(run).await;

    tokio::time::sleep(lease * 2).await;
    let row = harness.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (row.status.as_str(), row.attempts),
        ("running", 1),
        "renewal keeps the lease past its length"
    );
    let (renewed_token, renewed_expiry) = harness.lease(run).await;
    assert_eq!(renewed_token, token, "renewal keeps the claim's token");
    assert!(renewed_expiry > claimed_expiry, "renewal extends the lease");

    sqlx::query(
        "UPDATE wyrd.verifier_executions SET lease_token = gen_random_uuid() \
         WHERE execution_id = $1",
    )
    .bind(run.as_uuid())
    .execute(&harness.assertion)
    .await
    .expect("the token is taken");
    wait_until("the taken lease cancels the work", || {
        logs.text().contains("a held Verifier run lease was taken")
    })
    .await;
    script.release();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        harness.writes().await.is_empty(),
        "cancelled work writes nothing"
    );
    runtime.stop().await;
}

/// Two hundred held runs released at once on the eight-connection test pool
/// all complete on their first attempt with a slot each: no settlement fails and no
/// connection acquire times out, because a run holds a connection only to
/// claim, settle, and renew.
///
/// # Panics
/// Panics when a run does not complete on its first attempt, or a settlement
/// failure or pool timeout is logged.
#[tokio::test]
async fn two_hundred_released_runs_complete_on_their_first_attempt() {
    let logs = LogCapture::install();
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    let mut runs = Vec::new();
    for _ in 0..200 {
        script.push(EngineOutcome::Completed(unscored_report()));
        runs.push(harness.submit().await);
    }
    let limits = RuntimeLimits {
        execution_slots: 200,
        ..Harness::limits()
    };
    let runtime = harness.spawn(&limits, &script);
    wait_until("all 200 executions", || script.entered() == 200).await;
    script.release();
    for run in runs {
        let row = harness.wait_execution(run, status("completed")).await;
        assert_eq!(row.attempts, 1, "{row:?}");
    }
    runtime.stop().await;
    let text = logs.text();
    assert!(
        !text.contains("verification settlement failed"),
        "no settlement fails"
    );
    assert!(
        !text.contains("pool timed out"),
        "no connection acquire times out"
    );
}

/// A run refused by a full shared resource returns to the queue without
/// consuming an attempt, and the process claims nothing new until one of its
/// running runs finishes.
///
/// # Panics
/// Panics when the refused run is charged an attempt, is claimed again while
/// the other run still runs, or does not complete afterwards.
#[tokio::test]
async fn a_refused_run_pauses_claiming_until_a_running_run_finishes() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    script.push(EngineOutcome::Completed(unscored_report()));
    script.push_unheld(EngineOutcome::Deferred(VerificationError {
        code: "input_admission_refused".to_owned(),
        message: "the input read was refused at admission".to_owned(),
    }));
    script.push_unheld(EngineOutcome::Completed(unscored_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let running = harness.submit().await;
    wait_until("the running run executes", || script.entered() == 1).await;
    let refused = harness.submit().await;
    let row = harness
        .wait_execution(refused, |row| row.attempts == 0 && row.status == "pending")
        .await;
    assert_eq!(row.error_code, None, "a refusal is not a failure");

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        script.entered(),
        2,
        "nothing is claimed while the refusal pauses claiming"
    );
    script.release();
    harness.wait_execution(running, status("completed")).await;
    let row = harness.wait_execution(refused, status("completed")).await;
    assert_eq!(row.attempts, 1, "the refusal consumed no attempt");
    runtime.stop().await;
}

/// Trace id of the caller whose enqueue request the queued attempt links to.
const ENQUEUE_CALLER_TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

/// A manually enqueued execution records the span of the request that
/// enqueued it,
/// and the runner's later attempt links to that span without adopting it as
/// a parent: the attempt keeps its own trace, and the enqueuing request's
/// trace continues the caller's `traceparent`.
///
/// # Panics
/// Panics when telemetry, the server, seeding, or the runtime fails, the run
/// is not accepted or never leaves the queue, or the attempt is parented by
/// the request or does not link to it.
#[tokio::test]
async fn manual_run_links_to_its_enqueuing_request() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let harness = Harness::start().await;
    let verifier = harness
        .seed
        .verifier("linked-assertion", &assertion_spec())
        .await
        .expect("assertion Verifier registers");
    let wyrd_testing::Bootstrap::User { jwt, .. } = harness
        .server
        .bootstrap_user("linked-run-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    let checkpoint = traces.checkpoint();
    let execution_id = traced_enqueue(
        &harness,
        &jwt,
        &verifier,
        &format!("00-{ENQUEUE_CALLER_TRACE}-b7ad6b7169203333-01"),
    )
    .await;
    runtime.stop().await;

    let spans = traces.finished_since(checkpoint);
    let attempt = spans
        .iter()
        .find(|span| {
            span.name == "verification.attempt"
                && span.attributes.get("execution_id") == Some(&execution_id)
        })
        .unwrap_or_else(|| panic!("the execution's attempt is recorded: {spans:#?}"));
    assert_ne!(attempt.trace_id, ENQUEUE_CALLER_TRACE, "{attempt:#?}");
    let [(trace_id, span_id)] = attempt.links.as_slice() else {
        panic!("the attempt links once to its cause: {attempt:#?}");
    };
    assert_eq!(trace_id, ENQUEUE_CALLER_TRACE, "{attempt:#?}");
    let cause = spans
        .iter()
        .find(|span| span.trace_id == *trace_id && span.span_id == *span_id)
        .unwrap_or_else(|| panic!("the linked span is the enqueuing request's: {spans:#?}"));
    let request = spans
        .iter()
        .find(|span| span.name == "request" && span.trace_id == ENQUEUE_CALLER_TRACE)
        .unwrap_or_else(|| panic!("the enqueuing request continues the caller: {spans:#?}"));
    let mut ancestor = Some(cause);
    while let Some(span) = ancestor
        && span.span_id != request.span_id
    {
        ancestor = spans.iter().find(|parent| {
            parent.trace_id == span.trace_id && parent.span_id == span.parent_span_id
        });
    }
    assert!(
        ancestor.is_some(),
        "the linked span lies inside the enqueuing request: {cause:#?}"
    );
}

/// Enqueues the `x == 1` assertion `verifier` against the harness subject as
/// `jwt` under `traceparent`, waits until the runtime settles it, and returns
/// its execution id.
///
/// # Panics
/// Panics when the request fails, is not accepted, or the execution never
/// leaves the queue.
async fn traced_enqueue(
    harness: &Harness,
    jwt: &str,
    verifier: &CardUid,
    traceparent: &str,
) -> String {
    let body = serde_json::json!({
        "verifier_card_uid": verifier,
        "card_uid": harness.subject,
        "inputs": { "x": { "kind": "json", "value": 1 } },
    });
    let response = harness
        .server
        .oneshot_authenticated(
            jwt,
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/v1/verification/enqueue")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header("traceparent", traceparent)
                .body(axum::body::Body::from(body.to_string()))
                .expect("enqueue request builds"),
        )
        .await
        .expect("enqueue request responds");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("enqueue body reads");
    let accepted: serde_json::Value = serde_json::from_slice(&bytes).expect("enqueue body is JSON");
    let execution_id = accepted["execution_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the request is accepted: {accepted}"))
        .to_owned();
    harness
        .wait_execution(
            execution_id.parse().expect("the execution id parses"),
            |row| !matches!(row.status.as_str(), "pending" | "running" | "retrying"),
        )
        .await;
    execution_id
}

/// Under an accepting operator policy, a queued attempt inherits its
/// enqueuing caller's sampling decision through its link: a sampled caller's
/// attempt and its descendants reach the tenant's trace copy, and an
/// unsampled caller's attempt does not.
///
/// # Panics
/// Panics when [`assert_queued_copies`] does.
#[tokio::test]
async fn queued_attempt_follows_its_callers_sampling_decision() {
    assert_queued_copies(wyrd_telemetry::TelemetryConfig::default()).await;
}

/// Under a rejecting operator policy, a sampled caller's queued attempt still
/// reaches its tenant, so the operator's decision never removes the caller's.
///
/// # Panics
/// Panics when [`assert_queued_copies`] does, or the operator exports any
/// span of the queued attempts.
#[tokio::test]
async fn operator_rejected_queued_attempt_still_reaches_a_sampled_caller() {
    let operator = assert_queued_copies(wyrd_telemetry::TelemetryConfig {
        sample_ratio: Some(0.0),
        ..wyrd_telemetry::TelemetryConfig::default()
    })
    .await;
    assert!(
        operator
            .iter()
            .all(|span| !span.name.starts_with("verification.")),
        "the operator policy rejects the queued attempts: {operator:#?}"
    );
}

/// Installs telemetry under `config`, enqueues one execution under a sampled
/// and one under an unsampled caller trace, and asserts each tenant copy
/// against its caller's decision; returns the operator's captured spans.
///
/// The sampled caller's tenant copy holds exactly one `verification.attempt`
/// root, linked to the caller's trace, whose copied trace is that attempt
/// and its `verification.*` descendants plus the `bifrost.gate.*` and
/// `bifrost.oracle.query` spans of its input-record read, each stamped with
/// the enqueuing
/// writer as subject and SYSTEM as actor. The unsampled caller's trace links
/// no copied attempt. Attempts are found through their copied link, so the
/// proof holds whether or not the operator also exports them.
///
/// # Panics
/// Panics when telemetry, the server, seeding, or the runtime fails, an
/// execution never settles, or either tenant copy diverges from its caller.
async fn assert_queued_copies(
    config: wyrd_telemetry::TelemetryConfig,
) -> Vec<wyrd_telemetry::CapturedSpan> {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(config).expect("production-shaped telemetry installs");
    let harness = Harness::start().await;
    let tenant = harness.server.pg_fixture().data_tenant_id();
    let verifier = harness
        .seed
        .verifier("sampled-assertion", &assertion_spec())
        .await
        .expect("assertion Verifier registers");
    let wyrd_testing::Bootstrap::User { id, jwt } = harness
        .server
        .bootstrap_user("sampled-run-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    let checkpoint = traces.checkpoint();
    let callers = [
        ("7bf92f3577b34da6a3ce929d0e0e4736", true),
        ("8bf92f3577b34da6a3ce929d0e0e4736", false),
    ];
    for (trace, sampled) in callers {
        let flags = if sampled { "01" } else { "00" };
        traced_enqueue(
            &harness,
            &jwt,
            &verifier,
            &format!("00-{trace}-00f067aa0ba902b7-{flags}"),
        )
        .await;
    }
    runtime.stop().await;

    let system = harness.seed.system_principal().to_string();
    for (caller, sampled) in callers {
        let attempts = linked_attempts(&harness.server, tenant, caller).await;
        if !sampled {
            assert_eq!(attempts, Vec::<String>::new(), "unsampled caller {caller}");
            continue;
        }
        let [attempt_trace] = attempts.as_slice() else {
            panic!("the sampled caller links one copied attempt: {attempts:#?}");
        };
        let copy = tenant_spans(&harness.server, tenant, attempt_trace).await;
        let roots: Vec<&TenantSpan> = copy
            .iter()
            .filter(|span| span.parent_span_id.is_empty())
            .collect();
        let [root] = roots.as_slice() else {
            panic!("the copied attempt trace has one root: {copy:#?}");
        };
        assert_eq!(root.name, "verification.attempt", "{copy:#?}");
        assert!(
            copy.len() > 1,
            "the attempt's descendants are copied: {copy:#?}"
        );
        for span in &copy {
            assert!(
                span.name.starts_with("verification.")
                    || span.name.starts_with("bifrost.gate.")
                    || span.name == "bifrost.oracle.query",
                "{span:#?}"
            );
            assert_eq!(span.sub_principal_id, id.to_string(), "{span:#?}");
            assert_eq!(span.act_principal_id, system, "{span:#?}");
        }
    }
    traces.finished_since(checkpoint)
}

/// Returns the hex trace ids of `tenant`'s copied `verification.attempt`
/// spans whose first link points into caller trace `caller`.
///
/// # Panics
/// Panics when Scribe cannot flush or the tenant copy cannot be read.
async fn linked_attempts(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    caller: &str,
) -> Vec<String> {
    server.flush_bifrost().await.expect("Scribe flushes");
    server
        .retained_span_records(
            tenant,
            "encode(trace_id, 'hex')",
            &format!(
                "name = 'verification.attempt' \
                 AND get_field(array_element(links, 1), 'trace_id') = X'{caller}'"
            ),
        )
        .await
        .expect("tenant attempts read")
        .into_iter()
        .map(|row| {
            let [Some(trace)] = <[Option<String>; 1]>::try_from(row).expect("one projected column")
            else {
                panic!("a copied attempt has no trace id");
            };
            trace
        })
        .collect()
}

/// One span a tenant reads back from its own `bifrost.traces.spans`.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TenantSpan {
    /// Hex span id, equal to the operator's id for the same span.
    span_id: String,
    /// Hex parent span id; the caller's span for the request span, and empty
    /// for a root span such as a queued attempt.
    parent_span_id: String,
    /// Span name.
    name: String,
    /// Subject Scribe stamped on the row.
    sub_principal_id: String,
    /// Actor Scribe stamped on the row; the subject for a direct request.
    act_principal_id: String,
    /// Attribute keys the tenant copy kept.
    attributes: Vec<String>,
}

/// A deterministic assertion Verifier spec requiring the `x` JSON input to
/// equal 1, so an execution needs no provider or evidence.
fn assertion_spec() -> serde_json::Value {
    serde_json::json!({
        "inputs": { "x": { "type": "json" } },
        "requirements": [{
            "id": "x_is_one",
            "statement": "The input x equals one.",
            "check": { "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": 1 }
        }]
    })
}

/// How [`traced_tenant`] registers its assertion Verifier.
#[derive(Clone, Copy)]
enum Registration {
    /// Through the server's declaration, as every real Verifier is.
    Declared,
    /// Written directly, for a cluster whose Scribe is down from the start,
    /// where a declaration cannot store its Card. The assertion Verifier has
    /// no server-derived field, so the row equals the declared one.
    WithoutScribe,
}

/// Seeds a deterministic assertion Verifier and a subject in `tenant` and returns
/// a token for a caller there, so a traced execution needs no provider.
///
/// # Panics
/// Panics when the tenant, Cards, or caller cannot be provisioned.
async fn traced_tenant(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    name: &str,
    registration: Registration,
) -> (CardUid, CardUid, wyrd_spec::auth::PrincipalId, String) {
    server
        .ensure_builtin_tables_for_test(tenant)
        .await
        .expect("tenant receives every built-in table");
    let seed = VerificationFixture::provision(server.state(), tenant)
        .await
        .expect("tenant provisions");
    let (subject, _) = seed.service("traced").await.expect("subject registers");
    let verifier = match registration {
        Registration::Declared => seed.verifier("traced-assertion", &assertion_spec()).await,
        Registration::WithoutScribe => {
            seed.declare("Verifier", "traced-assertion", &assertion_spec())
                .await
        }
    }
    .expect("assertion Verifier registers");
    let wyrd_testing::Bootstrap::Machine { id, api_key, .. } = server
        .bootstrap_service_in_tenant(tenant, name, &["editor"])
        .await
        .expect("caller bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    let jwt = server
        .exchange_api_key(&api_key)
        .await
        .expect("caller key exchanges");
    (verifier, subject, id, jwt)
}

/// Executes `verifier` against `subject` as `jwt` under `traceparent`,
/// returning the response status once the body is read, so every span of the
/// request has ended.
///
/// # Panics
/// Panics when the request cannot be built or the body cannot be read.
async fn traced_execute(
    server: &WyrdTestServer,
    jwt: Option<&str>,
    (verifier, subject): (&CardUid, &CardUid),
    traceparent: &str,
) -> axum::http::StatusCode {
    let body = serde_json::json!({
        "verifier_card_uid": verifier,
        "card_uid": subject,
        "inputs": { "x": { "kind": "json", "value": 1 } },
    });
    let request = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/v1/verification/execute")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header("traceparent", traceparent)
        .body(axum::body::Body::from(body.to_string()))
        .expect("execute request builds");
    let response = match jwt {
        Some(jwt) => server.oneshot_authenticated(jwt, request).await,
        None => server.oneshot(request).await,
    }
    .expect("execute request responds");
    let status = response.status();
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("execute body reads");
    status
}

/// Flushes Scribe and reads `tenant`'s retained spans of `trace`.
///
/// # Panics
/// Panics when the flush or the read fails, or a row is malformed.
async fn tenant_spans(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    trace: &str,
) -> Vec<TenantSpan> {
    server.flush_bifrost().await.expect("Scribe flushes");
    let mut spans: Vec<TenantSpan> = server
        .retained_span_records(
            tenant,
            "encode(span_id, 'hex'), encode(parent_span_id, 'hex'), name, sub_principal_id, act_principal_id, attributes",
            &format!("trace_id = X'{trace}'"),
        )
        .await
        .expect("tenant spans read")
        .into_iter()
        .map(|row| {
            let [
                Some(span_id),
                parent_span_id,
                Some(name),
                Some(sub_principal_id),
                Some(act_principal_id),
                attributes,
            ] = <[Option<String>; 6]>::try_from(row).expect("six projected columns")
            else {
                panic!("a tenant span row is missing a column");
            };
            let parent_span_id = parent_span_id.unwrap_or_default();
            let attributes = attributes
                .map(|json| {
                    serde_json::from_str::<serde_json::Value>(&json).expect("attributes are JSON")
                })
                .and_then(|value| value.as_object().map(|map| map.keys().cloned().collect()))
                .unwrap_or_default();
            TenantSpan {
                span_id,
                parent_span_id,
                name,
                sub_principal_id,
                act_principal_id,
                attributes,
            }
        })
        .collect();
    spans.sort();
    spans
}

/// Asserts that `tenant` holds exactly the behavior spans of the request the
/// caller span `caller` parents, each with the operator's ids and, as its
/// parent, its nearest operator ancestor the tenant also holds, stamped with
/// `principal`, and keeping only safe attributes.
///
/// # Panics
/// Panics when the tenant copy is missing a behavior span, holds a span the
/// operator did not export or another request's span, names a parent other
/// than its nearest held ancestor, names another principal, or keeps an
/// attribute outside the allowlist.
fn assert_tenant_copy(
    tenant: &[TenantSpan],
    operator: &[wyrd_telemetry::CapturedSpan],
    caller: &str,
    principal: wyrd_spec::auth::PrincipalId,
) {
    let names: Vec<&str> = tenant.iter().map(|span| span.name.as_str()).collect();
    for behavior in ["request", "verification.execute"] {
        assert!(
            names.contains(&behavior),
            "{behavior} reaches the tenant: {tenant:#?}"
        );
    }
    let request = tenant
        .iter()
        .find(|span| span.name == "request")
        .expect("the request span reaches the tenant");
    assert_eq!(request.parent_span_id, caller, "{tenant:#?}");
    for key in [
        "http.request.method",
        "http.route",
        "http.response.status_code",
    ] {
        assert!(
            request.attributes.iter().any(|kept| kept == key),
            "the request span carries {key}: {request:#?}"
        );
    }
    for span in tenant {
        let exported = operator
            .iter()
            .find(|exported| exported.span_id == span.span_id && exported.name == span.name)
            .unwrap_or_else(|| panic!("the operator exported the tenant span: {span:#?}"));
        let mut parent = exported.parent_span_id.as_str();
        while parent != caller && !tenant.iter().any(|held| held.span_id == parent) {
            parent = operator
                .iter()
                .find(|ancestor| ancestor.span_id == parent)
                .map_or_else(
                    || panic!("{parent} is an operator span: {span:#?}"),
                    |ancestor| ancestor.parent_span_id.as_str(),
                );
        }
        assert_eq!(
            span.parent_span_id, parent,
            "the tenant copy names its nearest held ancestor: {span:#?}"
        );
        assert_eq!(span.sub_principal_id, principal.to_string(), "{span:#?}");
        assert_eq!(span.act_principal_id, principal.to_string(), "{span:#?}");
        for key in &span.attributes {
            assert!(
                key.starts_with("wyrd.")
                    || key.starts_with("gen_ai.")
                    || key.starts_with("http.")
                    || key.starts_with("rpc.")
                    || key == "error.type",
                "{key} is not a tenant-safe attribute: {span:#?}"
            );
        }
    }
}

/// Caller trace whose spans the export matrix asserts.
const EXPORT_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// Under an accepting operator policy, a request continuing a sampled caller
/// trace reaches both the operator and its tenant, while one continuing an
/// unsampled caller trace reaches the operator only.
///
/// # Panics
/// Panics when telemetry, the server, or seeding fails, or either export
/// diverges from the matrix.
#[tokio::test]
async fn continued_request_spans_reach_operator_and_tenant() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let server = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (verifier, subject, principal, jwt) =
        traced_tenant(&server, tenant, "traced-caller", Registration::Declared).await;
    let unsampled = "5bf92f3577b34da6a3ce929d0e0e4736";
    let checkpoint = traces.checkpoint();
    for (trace, flags) in [(EXPORT_TRACE, "01"), (unsampled, "00")] {
        let status = traced_execute(
            &server,
            Some(&jwt),
            (&verifier, &subject),
            &format!("00-{trace}-00f067aa0ba902b7-{flags}"),
        )
        .await;
        assert!(status.is_success(), "{trace}: {status}");
    }
    let operator = traces.finished_since(checkpoint);
    let sampled: Vec<_> = operator
        .iter()
        .filter(|span| span.trace_id == EXPORT_TRACE)
        .cloned()
        .collect();
    assert!(
        operator
            .iter()
            .any(|span| span.trace_id == unsampled && span.name == "request"),
        "the operator exports the unsampled caller's request: {operator:#?}"
    );
    assert_tenant_copy(
        &tenant_spans(&server, tenant, EXPORT_TRACE).await,
        &sampled,
        "00f067aa0ba902b7",
        principal,
    );
    assert_eq!(
        tenant_spans(&server, tenant, unsampled).await,
        Vec::new(),
        "an unsampled caller receives no tenant copy"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Under a rejecting operator policy, a request continuing a sampled caller
/// trace still reaches its tenant but not the operator, and one continuing an
/// unsampled caller trace reaches neither.
///
/// # Panics
/// Panics when telemetry, the server, or seeding fails, or either export
/// diverges from the matrix.
#[tokio::test]
async fn operator_rejected_requests_still_reach_a_continuing_tenant() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig {
            sample_ratio: Some(0.0),
            ..wyrd_telemetry::TelemetryConfig::default()
        })
        .expect("production-shaped telemetry installs");
    let server = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (verifier, subject, principal, jwt) =
        traced_tenant(&server, tenant, "rejected-caller", Registration::Declared).await;
    let unsampled = "6bf92f3577b34da6a3ce929d0e0e4736";
    let checkpoint = traces.checkpoint();
    for (trace, flags) in [(EXPORT_TRACE, "01"), (unsampled, "00")] {
        let status = traced_execute(
            &server,
            Some(&jwt),
            (&verifier, &subject),
            &format!("00-{trace}-00f067aa0ba902b7-{flags}"),
        )
        .await;
        assert!(status.is_success(), "{trace}: {status}");
    }
    let operator = traces.finished_since(checkpoint);
    assert!(
        operator
            .iter()
            .all(|span| span.trace_id != EXPORT_TRACE && span.trace_id != unsampled),
        "the operator policy rejects both requests: {operator:#?}"
    );
    let tenant_copy = tenant_spans(&server, tenant, EXPORT_TRACE).await;
    assert!(
        tenant_copy.iter().any(|span| span.name == "request"
            && span.parent_span_id == "00f067aa0ba902b7"
            && span.sub_principal_id == principal.to_string()
            && span.act_principal_id == principal.to_string()),
        "the sampled caller still receives its tenant copy: {tenant_copy:#?}"
    );
    assert_eq!(tenant_spans(&server, tenant, unsampled).await, Vec::new());
    server.shutdown().await.expect("test server shuts down");
}

/// Two tenants continuing the same caller trace id each receive only their
/// own request's spans, stamped with their own principal.
///
/// # Panics
/// Panics when telemetry, the server, or seeding fails, or a tenant receives
/// the other's spans.
#[tokio::test]
async fn same_inbound_trace_id_routes_each_tenant_separately() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let server = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("test server starts");
    let other = DataTenantId::new_v7();
    server
        .pg_fixture()
        .seed_additional_tenant_with_uuid(other, "traced-other")
        .await
        .expect("second tenant seeds");
    let checkpoint = traces.checkpoint();
    let mut callers = Vec::new();
    for (tenant, name, caller) in [
        (server.data_tenant_id(), "first-caller", "00f067aa0ba902b1"),
        (other, "second-caller", "00f067aa0ba902b2"),
    ] {
        let (verifier, subject, principal, jwt) =
            traced_tenant(&server, tenant, name, Registration::Declared).await;
        let status = traced_execute(
            &server,
            Some(&jwt),
            (&verifier, &subject),
            &format!("00-{EXPORT_TRACE}-{caller}-01"),
        )
        .await;
        assert!(status.is_success(), "{name}: {status}");
        callers.push((tenant, caller, principal));
    }
    let operator: Vec<_> = traces
        .finished_since(checkpoint)
        .into_iter()
        .filter(|span| span.trace_id == EXPORT_TRACE)
        .collect();
    for (tenant, caller, principal) in callers {
        let copy = tenant_spans(&server, tenant, EXPORT_TRACE).await;
        assert_eq!(
            copy.iter().filter(|span| span.name == "request").count(),
            1,
            "each tenant receives only its own request: {copy:#?}"
        );
        assert_tenant_copy(&copy, &operator, caller, principal);
    }
    server.shutdown().await.expect("test server shuts down");
}

/// A request that continues a sampled caller trace but never authenticates
/// is exported to the operator only: no tenant receives its spans.
///
/// # Panics
/// Panics when telemetry or the server fails, the request is not refused,
/// the operator misses it, or the fixture tenant receives a copy.
#[tokio::test]
async fn unrouted_spans_export_only_to_the_operator() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let server = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (verifier, subject, _, _) =
        traced_tenant(&server, tenant, "unrouted-caller", Registration::Declared).await;
    let checkpoint = traces.checkpoint();
    let status = traced_execute(
        &server,
        None,
        (&verifier, &subject),
        &format!("00-{EXPORT_TRACE}-00f067aa0ba902b7-01"),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
    let operator = traces.finished_since(checkpoint);
    assert!(
        operator
            .iter()
            .any(|span| span.trace_id == EXPORT_TRACE && span.name == "request"),
        "the operator exports the unauthenticated request: {operator:#?}"
    );
    assert_eq!(
        tenant_spans(&server, tenant, EXPORT_TRACE).await,
        Vec::new()
    );
    server.shutdown().await.expect("test server shuts down");
}

/// The tenant span permits one server holds, mirroring the server's fixed
/// per-process cap on unwritten tenant copies.
const SPAN_PERMITS: usize = 2_048;

/// The caller trace every request during the Scribe outage continues.
const OUTAGE_TRACE: &str = "7bf92f3577b34da6a3ce929d0e0e4736";

/// The caller trace of the one request after Scribe returns.
const RECOVERED_TRACE: &str = "8bf92f3577b34da6a3ce929d0e0e4736";

/// The process's count of Scribe-outbox writes lost for every reason, read
/// from the rendered production recorder; zero before the first loss.
///
/// # Panics
/// Panics when a rendered counter value is not an integer.
fn lost_scribe_writes(cluster: &wyrd_testing::bifrost::cluster::WyrdTestCluster) -> u64 {
    cluster
        .telemetry()
        .render()
        .lines()
        .filter(|line| {
            line.starts_with("outbox_events_lost_total{") && line.contains(r#"outbox="scribe""#)
        })
        .filter_map(|line| line.rsplit_once(' '))
        .map(|(_, value)| value.trim().parse::<u64>().expect("an integer counter"))
        .sum()
}

/// Calls `tools/list` on `server`'s stateless `/mcp` as `jwt`, returning the
/// status and the response body.
///
/// # Panics
/// Panics when the request cannot be built or the server does not respond.
async fn mcp_tools_list(server: &WyrdTestServer, jwt: &str) -> (axum::http::StatusCode, String) {
    let version = "2026-07-28";
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": { "name": "outage-probe", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {},
        } },
    });
    let request = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/mcp")
        .header(axum::http::header::HOST, "localhost")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(
            axum::http::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header("mcp-protocol-version", version)
        .header("mcp-method", "tools/list")
        .body(axum::body::Body::from(body.to_string()))
        .expect("MCP request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("MCP request responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("MCP body reads");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// Checks `server`'s gRPC health service answers.
///
/// # Panics
/// Panics when the server has no gRPC listener or the check fails.
async fn grpc_health_answers(server: &WyrdTestServer) {
    use wyrd_tonic::tonic_health::pb::HealthCheckRequest;
    use wyrd_tonic::tonic_health::pb::health_client::HealthClient;

    let channel = wyrd_tonic::tonic::transport::Channel::from_shared(
        server.grpc_url().expect("the pod serves gRPC"),
    )
    .expect("gRPC endpoint parses")
    .connect()
    .await
    .expect("gRPC connects");
    HealthClient::new(channel)
        .check(HealthCheckRequest::default())
        .await
        .expect("gRPC health answers during the outage");
}

/// A sustained Scribe outage caps an Oracle pod's unwritten tenant span
/// copies without starving its siblings, and the same outbox recovers.
///
/// The role-separated cluster boots its Oracle pods while its only Scribe pod
/// is held back, so the Oracle pod's peer route reaches no Scribe. Traced
/// reads continue a sampled caller until the Scribe-outbox loss counter
/// rises, proving copies past the permit pool are dropped at once, while
/// HTTP, gRPC, and MCP keep answering. Once the Scribe pod joins, that same
/// outbox drains: exactly the permitted copies publish, and a later traced
/// read publishes its copy with no loss.
///
/// # Panics
/// Panics when the cluster or seeding fails, a request is refused, the cap
/// does not hold, the outbox does not drain, or the later copy is dropped.
#[tokio::test]
async fn sustained_scribe_outage_caps_tenant_spans() {
    use wyrd_testing::bifrost::cluster::{BifrostClusterSpec, WyrdTestCluster};

    let spec = BifrostClusterSpec::role_separated();
    let scribe = spec.nodes.last().expect("a Scribe node").node_id;
    let mut cluster = WyrdTestCluster::start_spec_delayed_last(spec)
        .await
        .expect("the Oracle pods start without their Scribe");
    let tenant = cluster.data_tenant_id();
    let oracle = cluster.server(0).expect("an Oracle pod");
    let (_, _, _, jwt) =
        traced_tenant(oracle, tenant, "outage-caller", Registration::WithoutScribe).await;
    let outbox = Arc::clone(oracle.state().bifrost.scribe_outbox());

    let lost_before = lost_scribe_writes(&cluster);
    let mut requests = 0_u64;
    while lost_scribe_writes(&cluster) == lost_before {
        assert!(
            requests < 4 * SPAN_PERMITS as u64,
            "the tenant span cap never dropped a copy"
        );
        requests += 1;
        let request = axum::http::Request::builder()
            .uri("/v1/cards")
            .header(
                "traceparent",
                format!("00-{OUTAGE_TRACE}-{requests:016x}-01"),
            )
            .body(axum::body::Body::empty())
            .expect("read request builds");
        let status = oracle
            .oneshot_authenticated(&jwt, request)
            .await
            .expect("read request responds")
            .status();
        assert!(status.is_success(), "request {requests}: {status}");
    }
    assert!(
        requests > 1,
        "the cap was reached only after earlier copies held permits"
    );
    grpc_health_answers(oracle).await;
    let (status, tools) = mcp_tools_list(oracle, &jwt).await;
    assert!(
        status.is_success() && tools.contains(r#""tools":["#),
        "MCP lists tools during the outage: {status} {tools}"
    );

    cluster
        .restart_node(scribe)
        .await
        .expect("the Scribe pod joins");
    assert_eq!(
        outbox.settle(std::time::Instant::now() + WAIT).await,
        0,
        "the same outbox drains to the joined Scribe"
    );
    let scribe_pod = cluster.server_by_node(scribe).expect("the Scribe pod");
    scribe_pod.flush_bifrost().await.expect("Scribe flushes");
    let oracle = cluster.server(0).expect("an Oracle pod");
    let copies = oracle
        .retained_span_records(
            tenant,
            "encode(span_id, 'hex')",
            &format!("trace_id = X'{OUTAGE_TRACE}'"),
        )
        .await
        .expect("outage copies read");
    assert_eq!(
        copies.len(),
        SPAN_PERMITS,
        "exactly the permitted copies publish"
    );
    let lost_after_recovery = lost_scribe_writes(&cluster);
    let request = axum::http::Request::builder()
        .uri("/v1/cards")
        .header(
            "traceparent",
            format!("00-{RECOVERED_TRACE}-00f067aa0ba902b7-01"),
        )
        .body(axum::body::Body::empty())
        .expect("read request builds");
    let status = oracle
        .oneshot_authenticated(&jwt, request)
        .await
        .expect("read request responds")
        .status();
    assert!(status.is_success(), "{status}");
    assert_eq!(outbox.settle(std::time::Instant::now() + WAIT).await, 0);
    scribe_pod.flush_bifrost().await.expect("Scribe flushes");
    let recovered = oracle
        .retained_span_records(tenant, "name", &format!("trace_id = X'{RECOVERED_TRACE}'"))
        .await
        .expect("recovered copies read");
    assert!(
        recovered
            .iter()
            .flatten()
            .flatten()
            .any(|name| name == "request"),
        "a copy after recovery is accepted: {recovered:?}"
    );
    assert_eq!(lost_scribe_writes(&cluster), lost_after_recovery);
}

/// Send one request to `server` as `jwt`, with `body` as JSON when given,
/// returning the status and the JSON body, `Null` when it is empty.
///
/// # Panics
/// Panics when the request cannot be built, the route does not respond, or a
/// non-empty body is not JSON.
async fn send(
    server: &WyrdTestServer,
    jwt: &str,
    method: axum::http::Method,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (axum::http::StatusCode, serde_json::Value) {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(axum::body::Body::empty, |body| {
            axum::body::Body::from(body.to_string())
        }))
        .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body reads");
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("response body is JSON")
    };
    (status, body)
}

/// The stored accepted authority of `execution` and its subject/actor pair.
///
/// # Panics
/// Panics when the execution cannot be read.
async fn stored_authority(
    harness: &Harness,
    execution: ExecutionId,
) -> (serde_json::Value, (Uuid, Uuid)) {
    let (authority, sub, act) = sqlx::query_as(
        "SELECT authority, sub_principal_id, act_principal_id FROM wyrd.verifier_executions \
         WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&harness.assertion)
    .await
    .expect("execution authority reads");
    (authority, (sub, act))
}

/// A Service Card reference to `name` at `version`.
///
/// # Panics
/// Panics when the reference does not decode.
fn service_ref(name: &str, version: &str) -> wyrd_spec::reference::CardRef {
    serde_json::from_value(serde_json::json!({
        "kind": "Service", "name": name, "version": version
    }))
    .expect("Service reference decodes")
}

/// Accepted delegated authority is frozen at submission: live account and
/// context changes never reach claim, retry, or restart.
///
/// A User holding `admin` delegates to the subject Service's family runtime
/// account rooted at the subject, and that token enqueues one run while the
/// subject is also a component of another owner's binding. The accepted
/// snapshot is the subject/actor intersection: the actor's root and
/// credential provenance, a Card scope that carries the subject but not an
/// unrelated Service, and none of the User's
/// excess admin wildcard. The first attempt retries; the runtime stops; the
/// actor loses its role, its family restriction, and its key; a fresh
/// runtime reclaims and completes the run. The stored authority and pair are
/// byte-identical afterwards, and the published result's owner stays the
/// accepted root rather than the shared component's other owner.
///
/// # Panics
/// Panics when any route, fixture, or runtime step fails, the snapshot moves,
/// excess authority is admitted, or the result owner swaps.
#[tokio::test]
async fn accepted_authority_survives_account_and_context_changes() {
    let harness = Harness::start().await;
    let server = &harness.server;
    let (other, _) = harness
        .seed
        .service("elsewhere")
        .await
        .expect("other Service registers");
    let (shared_owner, _) = harness
        .seed
        .service("shared-owner")
        .await
        .expect("shared owner registers");
    harness
        .seed
        .bind_schedule(
            &shared_owner,
            &harness.subject,
            &harness.verifier,
            "0 2 * * *",
            Vec::new(),
        )
        .await
        .expect("the subject is a shared component");
    let wyrd_testing::Bootstrap::User {
        id: delegator,
        jwt: user,
    } = server
        .bootstrap_user("delegator", &["admin"])
        .await
        .expect("delegator bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let wyrd_testing::Bootstrap::User { jwt: admin, .. } = server
        .bootstrap_user("account-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let actor = server
        .credential_registered_service(&service_ref("svc", "1.0.0"), &["editor"])
        .await
        .expect("the subject's family account is credentialed");
    let wyrd_testing::Bootstrap::Machine {
        id: account,
        api_key,
        ..
    } = &actor
    else {
        panic!("credentialed Service returned a user principal");
    };
    let actor_jwt = server
        .exchange_api_key_for_workload(api_key, &harness.subject)
        .await
        .expect("the actor exchanges at its root");
    let delegated = server
        .delegate(&user, &actor_jwt, wyrd_spec::auth::TokenAudience::Wyrd)
        .await
        .expect("the actor acts for the User");
    let enqueue = |subject: &CardUid| {
        serde_json::json!({
            "verifier_card_uid": harness.verifier,
            "card_uid": subject,
            "inputs": {},
        })
    };
    let post = axum::http::Method::POST;

    let script = EngineScript::default();
    script.push(EngineOutcome::Retry(VerificationError {
        code: "engine_unavailable".to_owned(),
        message: "the engine did not respond".to_owned(),
    }));
    script.push(EngineOutcome::Completed(unscored_report()));
    let runtime = harness.spawn(&Harness::limits(), &script);
    let (code, accepted) = send(
        server,
        &delegated,
        post,
        "/v1/verification/enqueue",
        Some(enqueue(&harness.subject)),
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::ACCEPTED, "{accepted}");
    let run: ExecutionId = accepted["execution_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("the run is accepted: {accepted}"));
    harness
        .wait_execution(run, |row| row.status == "retrying" && row.attempts == 1)
        .await;
    runtime.stop().await;

    let snapshot = stored_authority(&harness, run).await;
    assert_eq!(snapshot.1, (delegator.as_uuid(), account.as_uuid()));
    let frozen: wyrd_runtime::AcceptedAuthority =
        serde_json::from_value(snapshot.0.clone()).expect("the stored authority decodes");
    assert_eq!(
        (
            frozen.principal.id,
            frozen.principal.kind,
            &frozen.principal.workload_uid
        ),
        (delegator, wyrd_runtime::PrincipalKind::User, &None)
    );
    let [step] = frozen.delegation_chain.as_slice() else {
        panic!("one actor step: {:?}", frozen.delegation_chain);
    };
    assert_eq!(
        (
            step.principal.id,
            step.principal.kind,
            &step.principal.workload_uid
        ),
        (
            *account,
            wyrd_runtime::PrincipalKind::Service,
            &Some(harness.subject.clone())
        ),
        "the actor's account and exact root are recorded"
    );
    let credential = step
        .principal
        .credential_id
        .expect("the actor's non-secret credential provenance is recorded");
    assert!(
        matches!(
            &frozen.principal.card_access,
            wyrd_spec::auth::CardAccess::Scoped { cards }
                if cards.contains(&harness.subject) && !cards.contains(&other)
        ),
        "{:?}",
        frozen.principal.card_access
    );
    assert!(
        !frozen
            .principal
            .effective_permissions
            .contains(&wyrd_runtime::Permission::wildcard()),
        "the User's admin wildcard never passes the actor's roles"
    );

    server
        .revoke_role(&actor, "editor")
        .await
        .expect("the actor's role is revoked");
    let (code, body) = send(
        server,
        &admin,
        axum::http::Method::PUT,
        &format!("/v1/principals/{account}/workload-restriction"),
        Some(serde_json::json!({ "mode": "unrestricted" })),
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::OK, "{body}");
    let (code, body) = send(
        server,
        &admin,
        axum::http::Method::DELETE,
        &format!("/v1/principals/{account}/credentials/{credential}"),
        None,
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::NO_CONTENT, "{body}");
    assert!(
        server.exchange_api_key(api_key).await.is_err(),
        "the revoked key mints no new authority"
    );

    harness.expire(run).await;
    let restarted = harness.spawn(&Harness::limits(), &script);
    let row = harness.wait_execution(run, status("completed")).await;
    restarted.stop().await;
    assert_eq!(row.attempts, 2, "the restarted runtime reclaims the retry");
    assert_eq!(
        stored_authority(&harness, run).await,
        snapshot,
        "claim, retry, and restart reuse exactly the accepted snapshot"
    );
    let results = sent_to(&harness.fault, RESULTS).await;
    let [result] = results.as_slice() else {
        panic!("one result is published: {}", results.len());
    };
    assert_eq!(
        sent_values(result, "workload_card_uid"),
        std::collections::BTreeSet::from([harness.subject.to_string()]),
        "the shared component's other owner never becomes the result owner"
    );
}

/// Every recorded workload activity of the harness tenant as
/// `(root, account)`, ordered.
///
/// # Panics
/// Panics when the read fails.
async fn activity(harness: &Harness) -> Vec<(Uuid, Uuid)> {
    sqlx::query_as(
        "SELECT workload_card_uid, principal_id FROM wyrd.workload_activity \
         WHERE data_tenant_id = $1 ORDER BY 1, 2",
    )
    .bind(harness.seed.tenant().as_uuid())
    .fetch_all(&harness.assertion)
    .await
    .expect("workload activity reads")
}

/// `binding`'s admission gate at database time under the default inactivity
/// window.
///
/// # Panics
/// Panics when the tenant connection or read fails, or the binding is unknown.
async fn gate(harness: &Harness, binding: BindingId) -> BindingActivity {
    let mut conn = harness
        .server
        .tenant_conn_for(harness.seed.tenant())
        .await
        .expect("tenant connection opens");
    let gate = binding_activity(&mut conn, binding, InactivityTimeout::default())
        .await
        .expect("binding activity reads")
        .expect("the binding exists");
    conn.commit().await.expect("assertion transaction commits");
    gate
}

/// Only the associated family account's own rooted key exchange activates a
/// root, and only that exact root.
///
/// Two releases of one family share its runtime account, each with a
/// scheduled binding. A User, an unrestricted Service, a delegation whose
/// actor is another family's rooted account, and the family account's
/// rootless exchange record no activity at either release. The account's
/// exchange at the second release activates only it; the first stays gated
/// until its own exchange, and a delegation by that rooted actor renews
/// nothing. Reassociating the family to a new account closes the gate until
/// the new account exchanges at the root, and two runtimes ticking the due
/// occurrence create one run, accepted for the new account.
///
/// # Panics
/// Panics when any fixture, route, or exchange step fails, a non-qualifying
/// caller records activity, a gate opens for the wrong root or account, or
/// the occurrence runs other than once.
#[tokio::test]
async fn only_associated_account_activity_activates_exact_root() {
    let harness = Harness::start().await;
    let server = &harness.server;
    let (r1, account) = harness
        .seed
        .release("fam", "1.0.0")
        .await
        .expect("R1 registers");
    let (r2, shared) = harness
        .seed
        .release("fam", "2.0.0")
        .await
        .expect("R2 registers");
    assert_eq!(shared, account, "releases of one family share its account");
    let mut bind = Vec::new();
    for root in [&r1, &r2] {
        bind.push(
            harness
                .seed
                .bind_schedule(root, root, &harness.verifier, "0 2 * * *", Vec::new())
                .await
                .expect("binding projects"),
        );
    }
    let (b1, b2) = (bind[0], bind[1]);
    let machine = |bootstrap| match bootstrap {
        wyrd_testing::Bootstrap::Machine { id, api_key, .. } => (id, api_key),
        wyrd_testing::Bootstrap::User { .. } => panic!("expected a machine principal"),
    };
    let (id, key) = machine(
        server
            .credential_registered_service(&service_ref("fam", "1.0.0"), &["editor"])
            .await
            .expect("the family account is credentialed"),
    );
    assert_eq!(id, account);
    let wyrd_testing::Bootstrap::User { jwt: user, .. } = server
        .bootstrap_user("activity-admin", &["admin"])
        .await
        .expect("User bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let (_, unrestricted) = machine(
        server
            .bootstrap_service("activity-automation", &["editor"])
            .await
            .expect("unrestricted Service bootstraps"),
    );
    let (helper, _) = harness
        .seed
        .service("helper")
        .await
        .expect("helper registers");
    let (helper_account, helper_key) = machine(
        server
            .credential_registered_service(&service_ref("helper", "1.0.0"), &["editor"])
            .await
            .expect("helper is credentialed"),
    );

    let (code, body) = send(server, &user, axum::http::Method::GET, "/v1/cards", None).await;
    assert_eq!(code, axum::http::StatusCode::OK, "{body}");
    server
        .exchange_api_key(&unrestricted)
        .await
        .expect("the unrestricted Service exchanges");
    server
        .exchange_api_key_for_workload(&unrestricted, &r1)
        .await
        .expect("the unrestricted Service may select another family's root");
    let helper_jwt = server
        .exchange_api_key_for_workload(&helper_key, &helper)
        .await
        .expect("helper exchanges at its own root");
    let baseline = activity(&harness).await;
    assert_eq!(baseline, vec![(helper.as_uuid(), helper_account.as_uuid())]);
    server
        .delegate(&user, &helper_jwt, wyrd_spec::auth::TokenAudience::Wyrd)
        .await
        .expect("helper acts for the User");
    server
        .exchange_api_key(&key)
        .await
        .expect("the family account exchanges rootless");
    assert_eq!(
        activity(&harness).await,
        baseline,
        "User, unrestricted, delegated, and rootless callers never activate"
    );
    for binding in [b1, b2] {
        assert!(!gate(&harness, binding).await.active);
    }

    server
        .exchange_api_key_for_workload(&key, &r2)
        .await
        .expect("the account exchanges at R2");
    let (g1, g2) = (gate(&harness, b1).await, gate(&harness, b2).await);
    assert!(g2.active && g2.principal_id == Some(account), "{g2:?}");
    assert!(
        !g1.active && g1.last_authenticated_at.is_none(),
        "R2 activity never activates R1: {g1:?}"
    );
    let actor = server
        .exchange_api_key_for_workload(&key, &r1)
        .await
        .expect("the account exchanges at R1");
    let g1 = gate(&harness, b1).await;
    assert!(g1.active && g1.principal_id == Some(account), "{g1:?}");
    server
        .delegate(&user, &actor, wyrd_spec::auth::TokenAudience::Wyrd)
        .await
        .expect("the rooted account acts for the User");
    assert_eq!(
        gate(&harness, b1).await.last_authenticated_at,
        g1.last_authenticated_at,
        "delegation never renews activity"
    );

    let (code, body) = send(
        server,
        &user,
        axum::http::Method::PUT,
        &format!("/v1/principals/{account}/workload-restriction"),
        Some(serde_json::json!({ "mode": "unrestricted" })),
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::OK, "{body}");
    let (code, created) = send(
        server,
        &user,
        axum::http::Method::POST,
        "/v1/principals",
        Some(serde_json::json!({
            "name": "fam-runtime-next",
            "assignments": [{ "role": "editor", "scope": "all" }],
            "workload_restriction": { "mode": "family", "kind": "Service", "name": "fam" },
        })),
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::OK, "{created}");
    let successor: Uuid = created["principal_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("successor id");
    let successor_key = secrecy::SecretString::from(
        created["credential"]
            .as_str()
            .expect("the successor's credential is returned once")
            .to_owned(),
    );
    let g1 = gate(&harness, b1).await;
    assert!(
        !g1.active && g1.principal_id.map(|id| id.as_uuid()) == Some(successor),
        "the prior account's activity never carries to its successor: {g1:?}"
    );
    server
        .exchange_api_key_for_workload(&key, &r1)
        .await
        .expect("the now-unrestricted prior account may still select the root");
    assert!(
        !gate(&harness, b1).await.active,
        "the prior account never reactivates the root"
    );
    server
        .exchange_api_key_for_workload(&successor_key, &r1)
        .await
        .expect("the successor exchanges at R1");
    assert!(gate(&harness, b1).await.active);

    harness.make_due(b1).await;
    let replicas = [
        harness.spawn(&Harness::limits(), &EngineScript::default()),
        harness.spawn(&Harness::limits(), &EngineScript::default()),
    ];
    let deadline = tokio::time::Instant::now() + WAIT;
    while harness
        .seed
        .executions()
        .await
        .expect("executions read")
        .is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the occurrence was never scheduled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    for replica in replicas {
        replica.stop().await;
    }
    let runs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT binding_id, sub_principal_id FROM wyrd.verifier_executions \
         WHERE data_tenant_id = $1",
    )
    .bind(harness.seed.tenant().as_uuid())
    .fetch_all(&harness.assertion)
    .await
    .expect("runs read");
    assert_eq!(
        runs,
        vec![(b1.as_uuid(), successor)],
        "concurrent claims accept one occurrence for the associated account"
    );
}

/// A supplied deployment environment tag is carried unchanged from
/// acceptance through restart to the stored result rows.
///
/// The root Service binds one Verifier and its Agent component another. Its
/// runtime account, rooted at the Service, enqueues the Service-bound check
/// with no tag, `prod`, and `staging`, and the Agent-bound check with
/// `staging`; every one is accepted. An empty tag is refused with
/// `WYRD_SPEC_400_VALIDATION` before any execution exists. The runtime stops
/// with every accepted execution unfinished; a fresh runtime completes them,
/// and status reads and the retained `execution_inputs`, `execution_outputs`,
/// and `results` rows
/// return each one's own subject and exactly its supplied tag, and every
/// retained row names the owning Service and its own subject by kind, name,
/// and version.
///
/// # Panics
/// Panics when the empty tag is accepted or leaves an execution, an accepted
/// execution records another tag or subject, or recovery fails.
#[tokio::test]
async fn configured_service_context_survives_acceptance_and_restart() {
    let harness = Harness::start().await;
    let server = &harness.server;
    let pinned = |kind: &str, name: &str, uid: &CardUid| serde_json::json!({ "kind": kind, "name": name, "version": "1.0.0", "uid": uid });
    let service_check = harness
        .seed
        .declare("Verifier", "service-check", &serde_json::json!({
            "requirements": [{ "id": "ok", "statement": "The Service answers.",
                "check": { "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": 1 } }]
        }))
        .await
        .expect("Service Verifier registers");
    let agent_check = harness
        .seed
        .declare("Verifier", "agent-check", &serde_json::json!({
            "requirements": [{ "id": "ok", "statement": "The Agent answers.",
                "check": { "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": 1 } }]
        }))
        .await
        .expect("Agent Verifier registers");
    harness
        .seed
        .declare(
            "Prompt",
            "ask-prompt",
            &serde_json::json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
                "messages": [{ "role": "user", "content": "Answer." }],
            }),
        )
        .await
        .expect("Prompt registers");
    let agent = harness
        .seed
        .declare(
            "Agent",
            "ask-agent",
            &serde_json::json!({
                "prompt": { "kind": "Prompt", "name": "ask-prompt", "version": "1.0.0" },
                "execution_route": { "kind": "native" },
            }),
        )
        .await
        .expect("Agent registers");
    let (service, _) = harness
        .seed
        .service_with("ask-service", &serde_json::json!({
            "verified_by": [{
                "verifier": pinned("Verifier", "service-check", &service_check),
            }],
            "components": [{
                "alias": "ask",
                "ref": pinned("Agent", "ask-agent", &agent),
                "verified_by": [{ "verifier": pinned("Verifier", "agent-check", &agent_check) }],
            }],
        }))
        .await
        .expect("Service registers");
    let account = server
        .credential_registered_service(&service_ref("ask-service", "1.0.0"), &["editor"])
        .await
        .expect("the Service's family account is credentialed");
    let wyrd_testing::Bootstrap::Machine { api_key, .. } = &account else {
        panic!("credentialed Service returned a user principal");
    };
    let jwt = server
        .exchange_api_key_for_workload(api_key, &service)
        .await
        .expect("the account exchanges at the Service root");
    let enqueue = |verifier: &CardUid, subject: &CardUid, environment: Option<&str>| {
        let mut body = serde_json::json!({
            "verifier_card_uid": verifier, "card_uid": subject, "inputs": {},
        });
        if let Some(environment) = environment {
            body["deployment_environment"] = environment.into();
        }
        body
    };
    let post = axum::http::Method::POST;
    let before = harness.seed.executions().await.expect("executions read");
    let (code, problem) = send(
        server,
        &jwt,
        post.clone(),
        "/v1/verification/enqueue",
        Some(enqueue(&service_check, &service, Some(""))),
    )
    .await;
    assert_eq!(code, axum::http::StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION");
    assert_eq!(problem["details"]["field"], "deployment_environment");

    let script = EngineScript::default();
    script.hold();
    for _ in 0..4 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let runtime = harness.spawn(
        &RuntimeLimits {
            drain_grace: Duration::from_millis(300),
            ..Harness::limits()
        },
        &script,
    );
    let mut accepted = Vec::new();
    for (verifier, subject, supplied) in [
        (&service_check, &service, None),
        (&service_check, &service, Some("prod")),
        (&service_check, &service, Some("staging")),
        (&agent_check, &agent, Some("staging")),
    ] {
        let described = if *subject == service {
            ["Service", "ask-service"]
        } else {
            ["Agent", "ask-agent"]
        };
        let (code, body) = send(
            server,
            &jwt,
            post.clone(),
            "/v1/verification/enqueue",
            Some(enqueue(verifier, subject, supplied)),
        )
        .await;
        assert_eq!(code, axum::http::StatusCode::ACCEPTED, "{body}");
        let run: ExecutionId = body["execution_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .unwrap_or_else(|| panic!("the run is accepted: {body}"));
        harness.wait_execution(run, |_| true).await;
        accepted.push((run, subject.clone(), supplied, described));
    }
    let after = harness.seed.executions().await.expect("executions read");
    assert_eq!(
        after.len(),
        before.len() + 4,
        "the refusal leaves no execution"
    );
    runtime.stop().await;

    for (run, subject, supplied, _) in &accepted {
        let (environment, card_uid): (Option<String>, Uuid) = sqlx::query_as(
            "SELECT deployment_environment, card_uid FROM wyrd.verifier_executions \
             WHERE execution_id = $1",
        )
        .bind(run.as_uuid())
        .fetch_one(&harness.assertion)
        .await
        .expect("execution reads");
        assert_eq!(
            (environment.as_deref(), card_uid),
            (*supplied, subject.as_uuid())
        );
        assert_ne!(
            harness
                .seed
                .execution(*run)
                .await
                .expect("execution reads")
                .status,
            "completed",
            "{run} is unfinished when the runtime stops"
        );
    }

    script.release();
    let restarted = harness.spawn(&Harness::limits(), &script);
    for (run, ..) in &accepted {
        harness.wait_execution(*run, status("completed")).await;
    }
    restarted.stop().await;
    harness.durable_rows().await;
    for (run, subject, supplied, [kind, name]) in &accepted {
        let (code, state) = send(
            server,
            &jwt,
            axum::http::Method::GET,
            &format!("/v1/verification/executions/{run}"),
            None,
        )
        .await;
        assert_eq!(code, axum::http::StatusCode::OK, "{state}");
        assert_eq!(
            state["result"]["deployment_environment"].as_str(),
            *supplied,
            "{state}"
        );
        assert_eq!(
            state["result"]["subject"]["uid"],
            subject.as_str(),
            "{state}"
        );
        for table in ["execution_inputs", "execution_outputs", "results"] {
            let stored = server
                .retained_records(
                    server.data_tenant_id(),
                    format!(
                        "SELECT service_name, service_version, deployment_environment, \
                         subject_kind, subject_name, subject_version \
                         FROM bifrost.verification.{table} WHERE execution_id = '{run}'"
                    ),
                )
                .await
                .expect("stored rows read");
            assert!(!stored.is_empty(), "{run} has a {table} row");
            for row in stored {
                assert_eq!(
                    row,
                    [
                        Some("ask-service"),
                        Some("1.0.0"),
                        *supplied,
                        Some(*kind),
                        Some(*name),
                        Some("1.0.0"),
                    ]
                    .map(|value| value.map(str::to_owned)),
                    "{table} row of {run}"
                );
            }
        }
    }
}

/// A trace Verifier combining `extra` requirements with `traced`, which
/// requires the first span of `inputs.trace` to be named `first`, under
/// `decide`; `inputs.x` is the extra requirements' JSON input.
fn trace_verifier(
    first: &str,
    extra: &[serde_json::Value],
    decide: &serde_json::Value,
) -> serde_json::Value {
    let mut requirements = vec![serde_json::json!({
        "id": "traced", "statement": "The trace starts as expected.",
        "check": { "kind": "trace", "on": "inputs.trace", "span_selector": "$.spans[0].name",
            "operator": "equals", "expected": first }
    })];
    requirements.extend(extra.iter().cloned());
    serde_json::json!({
        "inputs": { "trace": { "type": "trace" }, "x": { "type": "json" } },
        "requirements": requirements,
        "decide": decide,
    })
}

/// An assertion requiring `inputs.x` to equal one.
fn x_is_one() -> serde_json::Value {
    serde_json::json!({
        "id": "x_is_one", "statement": "The input x equals one.",
        "check": { "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": 1 }
    })
}

/// The evidence of [`trace_verifier`]: trace `trace` and JSON `x`.
///
/// # Panics
/// Panics when a slot name is invalid.
fn trace_inputs(trace: TraceId, x: i64) -> BTreeMap<SlotName, InputDeclaration> {
    BTreeMap::from([
        (
            SlotName::new("trace").expect("slot"),
            InputDeclaration::Trace { trace_id: trace },
        ),
        (
            SlotName::new("x").expect("slot"),
            InputDeclaration::Json {
                value: serde_json::json!(x),
            },
        ),
    ])
}

/// A fresh random trace ID.
///
/// # Panics
/// Panics when a v7 UUID is not a valid trace ID, which never happens.
fn fresh_trace() -> TraceId {
    TraceId::from_bytes(*Uuid::now_v7().as_bytes()).expect("a v7 UUID is a valid trace ID")
}

/// The permissions a submission's accepted authority needs to read traces.
fn trace_reader() -> PermissionSet {
    [Permission::bifrost_query_read()].into_iter().collect()
}

impl Harness {
    /// Export `names` as spans of `trace` through the public OTLP/HTTP
    /// collector as a tenant admin service, the n-th span starting
    /// `ages[n]` before now, then publish them.
    ///
    /// # Panics
    /// Panics when the exporter cannot bootstrap, the collector refuses the
    /// export, or publication fails.
    async fn export_spans(&self, trace: TraceId, spans: &[(&str, chrono::Duration)]) {
        use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
        use wyrd_tonic::prost::Message as _;
        let exporter = self
            .server
            .bootstrap_service(
                &format!("trace-writer-{}", Uuid::now_v7().simple()),
                &["admin"],
            )
            .await
            .expect("the exporter bootstraps");
        let token = self
            .server
            .exchange_api_key(exporter.api_key().expect("the exporter has an API key"))
            .await
            .expect("the exporter key exchanges");
        let now = Utc::now();
        let spans = spans
            .iter()
            .zip(1_u64..)
            .map(|((name, age), id)| {
                let start = u64::try_from(
                    (now - *age)
                        .timestamp_nanos_opt()
                        .expect("the span start is representable"),
                )
                .expect("the span starts after the epoch");
                Span {
                    trace_id: trace.as_bytes().to_vec(),
                    span_id: id.to_be_bytes().to_vec(),
                    name: (*name).to_owned(),
                    kind: 1,
                    start_time_unix_nano: start,
                    end_time_unix_nano: start + 1_000_000,
                    ..Span::default()
                }
            })
            .collect();
        let request = wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            }],
        };
        let response = reqwest::Client::new()
            .post(format!(
                "{}/v1/traces",
                self.server.base_url().expect("the server binds HTTP")
            ))
            .header("content-type", "application/x-protobuf")
            .header("x-wyrd-access-token", format!("Bearer {token}"))
            .body(request.encode_to_vec())
            .send()
            .await
            .expect("the collector responds");
        let status = response.status();
        assert!(
            status.is_success(),
            "the collector accepts the spans ({status}): {}",
            response.text().await.unwrap_or_default()
        );
        self.server
            .flush_bifrost()
            .await
            .expect("the exported spans publish");
    }

    /// The frozen acceptance of `execution`: its authority, attribution,
    /// idempotency, attempt budget, and exact identities.
    ///
    /// # Panics
    /// Panics when the execution cannot be read.
    async fn accepted(&self, execution: ExecutionId) -> serde_json::Value {
        sqlx::query_scalar(
            "SELECT jsonb_build_object('authority', authority, \
                    'sub', sub_principal_id, 'act', act_principal_id, \
                    'key', idempotency_key, 'sha', request_sha256, \
                    'max_attempts', max_attempts, 'verifier', verifier_card_uid, \
                    'card', card_uid, 'created_at', created_at) \
             FROM wyrd.verifier_executions WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.assertion)
        .await
        .expect("the accepted execution reads")
    }

    /// The retry delay PostgreSQL stored for `execution`'s next attempt, in
    /// whole seconds after the settlement that scheduled it.
    ///
    /// # Panics
    /// Panics when the execution cannot be read or has no next attempt.
    async fn retry_delay(&self, execution: ExecutionId) -> i64 {
        sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM next_attempt_at - updated_at)::bigint \
             FROM wyrd.verifier_executions WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.assertion)
        .await
        .expect("the retry deadline reads")
    }

    /// The verdict of every submitted result row naming `result`; one
    /// batch may carry several executions' results.
    ///
    /// # Panics
    /// Panics when a submitted batch is not an Arrow IPC stream with
    /// `result_id` and `verdict` columns.
    async fn verdicts(&self, result: Uuid) -> Vec<String> {
        let render = |batch: &arrow::record_batch::RecordBatch, column: &str, row| {
            let array = batch
                .column_by_name(column)
                .unwrap_or_else(|| panic!("a {column} column"));
            arrow::util::display::array_value_to_string(array, row).expect("the value renders")
        };
        let mut verdicts = Vec::new();
        for sent in sent_to(&self.fault, RESULTS).await {
            let reader =
                arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(&sent.bytes), None)
                    .expect("a sent batch is an Arrow IPC stream");
            for batch in reader {
                let batch = batch.expect("the stream decodes");
                for row in 0..batch.num_rows() {
                    if render(&batch, "result_id", row) == result.to_string() {
                        verdicts.push(render(&batch, "verdict", row));
                    }
                }
            }
        }
        verdicts
    }
}

/// A queued trace check whose evidence has not landed retries the same
/// execution instead of completing: first with no span table, then with an
/// empty one, across a runtime restart, and the third attempt judges the
/// spans that arrived meanwhile, including a span older than the former
/// seven-day read window (REQ-046, AC-020).
///
/// Each deferral is `retrying` with `evidence_unavailable`, due 30 and then
/// 60 seconds after its settlement by PostgreSQL's clock, and publishes no
/// result; the accepted authority, inputs, attribution, and idempotency are
/// unchanged, and only the final completed result is written.
///
/// # Panics
/// Panics when an attempt settles otherwise, a delay or accepted field
/// differs, or a result is written before completion.
#[tokio::test]
async fn missing_trace_retries_same_execution() {
    let harness = Harness::start_with(false).await;
    let verifier = harness
        .seed
        .verifier(
            "trace-retry",
            &trace_verifier("retrieve", &[], &serde_json::json!("all")),
        )
        .await
        .expect("trace Verifier registers");
    let trace = fresh_trace();
    let run = harness
        .seed
        .clone()
        .with_actor_permissions(trace_reader())
        .submit(&verifier, &harness.subject, trace_inputs(trace, 1))
        .await
        .expect("submission is accepted");
    let accepted = harness.accepted(run).await;
    let tenant = harness.seed.tenant();

    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    let row = harness
        .wait_execution(run, |row| row.status == "retrying" && row.attempts == 1)
        .await;
    assert_eq!(row.error_code.as_deref(), Some("evidence_unavailable"));
    assert_eq!(harness.retry_delay(run).await, 30);
    runtime.stop().await;

    harness
        .server
        .ensure_traces_spans_table_for_test(tenant)
        .await
        .expect("the span table is created");
    harness
        .seed
        .make_retry_due(run)
        .await
        .expect("retry is due");
    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    let row = harness
        .wait_execution(run, |row| row.status == "retrying" && row.attempts == 2)
        .await;
    assert_eq!(row.error_code.as_deref(), Some("evidence_unavailable"));
    assert_eq!(harness.retry_delay(run).await, 60);
    assert!(harness.writes().await.is_empty(), "no intermediate result");

    harness
        .export_spans(
            trace,
            &[
                ("retrieve", chrono::Duration::days(30)),
                ("rank", chrono::Duration::zero()),
            ],
        )
        .await;
    harness
        .seed
        .make_retry_due(run)
        .await
        .expect("retry is due");
    let row = harness.wait_execution(run, status("completed")).await;
    runtime.stop().await;
    assert_eq!((row.attempts, row.error_code), (3, None));
    let result = row.result_id.expect("a completed run has a result");
    assert_eq!(harness.verdicts(result).await, ["passed"]);
    assert_eq!(
        harness.writes().await,
        [OUTPUTS, RESULTS],
        "one final result"
    );
    assert_eq!(harness.accepted(run).await, accepted);
}

/// A queued trace check still unavailable after three attempts completes
/// once, its trace requirement inconclusive, under the Verifier's own
/// decision rule: trace-only is inconclusive, a definite failure beside it
/// still fails under `all`, and a pass reaching a `pass_rate` threshold
/// still passes (REQ-046, AC-020).
///
/// # Panics
/// Panics when a run retries otherwise, completes with another verdict, or
/// writes more than its final result.
#[tokio::test]
async fn missing_trace_exhaustion_keeps_decision_rule() {
    let harness = Harness::start().await;
    let reader = harness.seed.clone().with_actor_permissions(trace_reader());
    let cases = [
        (
            "trace-only",
            Vec::new(),
            serde_json::json!("all"),
            1,
            "inconclusive",
        ),
        (
            "mixed-failure",
            vec![x_is_one()],
            serde_json::json!("all"),
            2,
            "failed",
        ),
        (
            "threshold-pass",
            vec![x_is_one()],
            serde_json::json!({ "pass_rate": { "threshold": 0.5 } }),
            1,
            "passed",
        ),
    ];
    let mut runs = Vec::new();
    for (name, extra, decide, x, verdict) in cases {
        let verifier = harness
            .seed
            .verifier(name, &trace_verifier("retrieve", &extra, &decide))
            .await
            .expect("trace Verifier registers");
        let run = reader
            .submit(&verifier, &harness.subject, trace_inputs(fresh_trace(), x))
            .await
            .expect("submission is accepted");
        runs.push((run, verdict));
    }

    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    for (attempt, delay) in [(1, 30), (2, 60)] {
        for (run, _) in &runs {
            let row = harness
                .wait_execution(*run, |row| {
                    row.status == "retrying" && row.attempts == attempt
                })
                .await;
            assert_eq!(row.error_code.as_deref(), Some("evidence_unavailable"));
            assert_eq!(harness.retry_delay(*run).await, delay);
            harness
                .seed
                .make_retry_due(*run)
                .await
                .expect("retry is due");
        }
    }
    for (run, verdict) in &runs {
        let row = harness.wait_execution(*run, status("completed")).await;
        assert_eq!((row.attempts, row.error_code), (3, None));
        let result = row.result_id.expect("a completed run has a result");
        assert_eq!(harness.verdicts(result).await, [*verdict]);
    }
    runtime.stop().await;
    assert!(
        harness
            .writes()
            .await
            .iter()
            .all(|table| [OUTPUTS, RESULTS].contains(&table.as_str())),
        "only final results are written; group commit may batch them"
    );
}

/// Only queued not-yet-landed evidence retries (REQ-045/046, AC-017/020).
///
/// A direct execution over an absent trace evaluates once: one inconclusive
/// trace requirement, nothing enqueued. Queued failed judgments, denied
/// span reads, traces over the span ceiling, and nonconforming evidence each
/// settle on their first attempt through their existing handling. The
/// direct and per-attempt deadlines keep their defaults.
///
/// # Panics
/// Panics when an execution retries, a direct execution enqueues, or a
/// verdict, error, or default differs.
#[tokio::test]
async fn trace_unavailability_preserves_execution_mode() {
    assert_eq!(
        RuntimeLimits::default().execution_timeout,
        Duration::from_mins(5)
    );
    assert_eq!(
        wyrd_server::verification::hosted::HostedLimits::default().verify_timeout,
        Duration::from_mins(1)
    );
    let harness = Harness::start().await;
    let seed = &harness.seed;
    let verifier = seed
        .verifier(
            "trace-mode",
            &trace_verifier("rank", &[], &serde_json::json!("all")),
        )
        .await
        .expect("trace Verifier registers");

    harness
        .server
        .seed_role(
            "trace_direct",
            &[
                Permission::card_read(),
                Permission::verifier_run_any(),
                Permission::bifrost_query_read(),
                Permission::bifrost_table_read(),
            ],
        )
        .await
        .expect("role seeds");
    let jwt = harness
        .server
        .bootstrap_user("trace-direct", &["trace_direct"])
        .await
        .expect("user bootstraps")
        .jwt()
        .expect("a user has a token")
        .to_owned();
    let body = serde_json::json!({
        "verifier_card_uid": verifier, "card_uid": harness.subject,
        "inputs": { "trace": { "kind": "trace", "trace_id": fresh_trace().to_hex() },
                    "x": { "kind": "json", "value": 1 } },
    });
    let response = harness
        .server
        .oneshot_authenticated(
            &jwt,
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/v1/verification/execute")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("execute request builds"),
        )
        .await
        .expect("execute responds");
    let status = response.status();
    let direct: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("execute body reads"),
    )
    .expect("execute body is JSON");
    assert_eq!(status, axum::http::StatusCode::OK, "{direct}");
    assert_eq!(direct["outcome"]["verdict"], "inconclusive", "{direct}");
    let traced = &direct["outcome"]["requirements"][0];
    assert_eq!(traced["outcome"], "inconclusive", "{direct}");
    assert!(
        traced["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("not yet landed")),
        "{direct}"
    );
    assert!(
        seed.executions().await.expect("executions read").is_empty(),
        "nothing enqueued"
    );

    let landed = fresh_trace();
    harness
        .export_spans(landed, &[("retrieve", chrono::Duration::zero())])
        .await;
    let oversized = fresh_trace();
    harness
        .export_spans(
            oversized,
            &vec![("retrieve", chrono::Duration::zero()); 10_001],
        )
        .await;
    let reader = seed.clone().with_actor_permissions(trace_reader());
    let invalid = BTreeMap::from([(
        SlotName::new("x").expect("slot"),
        InputDeclaration::Trace { trace_id: landed },
    )]);
    let cases = [
        (
            "failed judgment",
            reader
                .submit(&verifier, &harness.subject, trace_inputs(landed, 1))
                .await,
            "completed",
            None,
        ),
        (
            "denied read",
            seed.submit(&verifier, &harness.subject, trace_inputs(landed, 1))
                .await,
            "completed",
            None,
        ),
        (
            "oversized trace",
            reader
                .submit(&verifier, &harness.subject, trace_inputs(oversized, 1))
                .await,
            "completed",
            None,
        ),
        (
            "invalid evidence",
            reader.submit(&verifier, &harness.subject, invalid).await,
            "errored",
            Some("input_invalid"),
        ),
    ];
    let runtime = harness.spawn(&Harness::limits(), &EngineScript::default());
    let mut verdicts = Vec::new();
    for (case, run, settled, code) in cases {
        let run = run.expect("submission is accepted");
        let row = harness
            .wait_execution(run, |row| {
                !["pending", "running"].contains(&row.status.as_str())
            })
            .await;
        assert_eq!(
            (row.status.as_str(), row.attempts, row.error_code.as_deref()),
            (settled, 1, code),
            "{case}"
        );
        if let Some(result) = row.result_id {
            verdicts.push((case, harness.verdicts(result).await));
        }
    }
    runtime.stop().await;
    assert_eq!(
        verdicts,
        [
            ("failed judgment", vec!["failed".to_owned()]),
            ("denied read", vec!["inconclusive".to_owned()]),
            ("oversized trace", vec!["inconclusive".to_owned()]),
        ]
    );
}

/// Enqueue one assertion run of `verifier` about `subject` as `jwt` through
/// the HTTP route and return the accepted execution ID, which the queue
/// writer admits once its input record is acknowledged.
///
/// # Panics
/// Panics when the request is not accepted.
async fn enqueue(
    server: &WyrdTestServer,
    jwt: &str,
    (verifier, subject): (&CardUid, &CardUid),
) -> ExecutionId {
    let body = serde_json::json!({
        "verifier_card_uid": verifier,
        "card_uid": subject,
        "inputs": { "x": { "kind": "json", "value": 1 } },
    });
    let response = server
        .oneshot_authenticated(
            jwt,
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/v1/verification/enqueue")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("enqueue request builds"),
        )
        .await
        .expect("enqueue request responds");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("enqueue body reads");
    let accepted: serde_json::Value = serde_json::from_slice(&bytes).expect("enqueue body is JSON");
    serde_json::from_value(accepted["execution_id"].clone())
        .unwrap_or_else(|_| panic!("the request is accepted: {accepted}"))
}

/// Work admitted on one replica runs on another that never hears of it: a
/// producer pod admits a submitted, a scheduled, and a grouped run through
/// its own queue writer, whose wake reaches only that pod's idle runner,
/// which it does not run. A runner on the second pod, sharing only
/// Postgres and Bifrost, finds all three by polling the queue and runs each
/// once.
///
/// # Panics
/// Panics when a producer pass does not admit its run, or the second pod
/// does not run every run exactly once.
#[tokio::test]
async fn accepted_origins_run_without_local_notification() {
    use wyrd_testing::bifrost::cluster::{BifrostClusterSpec, WyrdTestCluster};

    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::two_mixed())
        .await
        .expect("two pods start");
    let tenant = cluster.data_tenant_id();
    let producer = cluster.server(0).expect("a producer pod");
    let replica = cluster.server(1).expect("a runner pod");
    let state = producer.state();
    let (assertion, subject, _, jwt) =
        traced_tenant(producer, tenant, "producer-caller", Registration::Declared).await;
    let seed = VerificationFixture::provision(state, tenant)
        .await
        .expect("tenant provisions");
    let drift = seed
        .drift_verifier("drift")
        .await
        .expect("verifier registers");
    let (owner, principal) = seed.service("nightly").await.expect("owner registers");
    seed.bind_schedule(&owner, &owner, &drift, "0 2 * * *", Vec::new())
        .await
        .expect("binding projects");
    seed.activate(principal, &owner)
        .await
        .expect("owner activates");
    let (grouper, member) = seed.service("grouper").await.expect("owner registers");
    let source = seed
        .drift_verifier("turn")
        .await
        .expect("verifier registers");
    let mut conn = state
        .postgres
        .wyrd()
        .tenant_conn(tenant)
        .await
        .expect("tenant connection opens");
    project_bindings(
        &mut conn,
        &grouper,
        &CardKind::Service,
        &[NewBinding {
            subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
            card_uid: grouper.clone(),
            verifier_card_uid: drift.clone(),
            trigger: FrozenTarget::Digest("sha256:trigger".to_owned()),
            operators: Vec::new(),
            activation: BindingActivation::GroupEnd(GroupEndSettings {
                after: TriggerDuration::parse("1h").expect("valid duration"),
                sources: BTreeMap::from([(
                    SlotName::new("turns").expect("valid slot name"),
                    GroupSource {
                        reference: serde_json::from_value(serde_json::json!(
                            "verifiers.turn.requirements.promise.outcome"
                        ))
                        .expect("source text decodes"),
                        subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                        card_uid: grouper.clone(),
                        verifier_card_uid: source.clone(),
                    },
                )]),
                order_by: None,
            }),
        }],
    )
    .await
    .expect("group binding projects");
    record_machine_authentication(&mut conn, member, &grouper)
        .await
        .expect("group owner activates");
    VerifierExecutionQueue::default()
        .record_group_activity(
            &mut conn,
            &[GroupActivity {
                owner_card_uid: grouper.clone(),
                card_uid: grouper.clone(),
                verifier_card_uid: source,
                group_id: GroupId::new("remote").expect("valid group id"),
            }],
        )
        .await
        .expect("activity records");
    for due in [
        "UPDATE wyrd.verification_group_pending SET due_at = statement_timestamp()",
        "UPDATE wyrd.verification_bindings
            SET next_run_at = statement_timestamp() - INTERVAL '30 seconds'
          WHERE next_run_at IS NOT NULL",
    ] {
        sqlx::query(due)
            .execute(&mut **conn.transaction())
            .await
            .expect("work comes due");
    }
    conn.commit().await.expect("setup commits");

    let submitted = enqueue(producer, &jwt, (&assertion, &subject)).await;
    let scheduler = VerificationScheduler::new(
        state.clone(),
        producer.operator_pool(),
        VerifierExecutionQueue::default(),
        BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox())),
        DriftEngine::new(state.clone(), Duration::from_secs(30)),
        Duration::from_secs(1),
    )
    .with_groups(
        GroupPoller::new(state.clone(), Duration::from_secs(30)),
        Arc::new(Semaphore::new(4)),
    );
    let stop = CancellationToken::new();
    let ticks = scheduler.pass(&stop).await.expect("the pass runs");
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(scheduled),
            ..
        },
    ] = ticks[..]
    else {
        panic!("the schedule calls for a run: {ticks:?}");
    };
    let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
    let [GroupHandoff::Enqueued(grouped)] = handed[..] else {
        panic!("the due group hands off: {handed:?}");
    };
    producer
        .flush_bifrost()
        .await
        .expect("the producer admits and publishes every run");
    let runs = [submitted, scheduled, grouped];
    let mut admitted = seed.executions().await.expect("executions read");
    admitted.sort();
    let mut expected = runs.to_vec();
    expected.sort();
    assert_eq!(admitted, expected, "the producer admitted every origin");

    let script = EngineScript::default();
    for _ in runs {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let runtime = RunningRuntime::spawn(
        VerificationRuntime::builder(replica.state())
            .limits(Harness::limits())
            .engine_script(script.clone())
            .build()
            .expect("the runtime composes"),
    );
    for run in runs {
        let row = wait_execution_in(&seed, run, status("completed")).await;
        assert_eq!(row.attempts, 1, "one claim per run: {row:?}");
    }
    assert_eq!(
        script.entered(),
        runs.len(),
        "the polling pod ran each once"
    );
    runtime.stop().await;
}

/// A lost Scribe acknowledgement must replay the same result without duplicating
/// its independently indexed requirement occurrences.
///
/// # Panics
/// Panics if the native run, delivery replay, or lineage assertion fails.
#[tokio::test]
async fn requirement_lineage_survives_lost_ack() {
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("bound server starts");
    let seed = server.verification_fixture().await.expect("fixture");
    let rule_uid = seed
        .declare(
            "Requirement",
            "delivery-rule",
            &serde_json::json!({"statement":"An answer exists."}),
        )
        .await
        .expect("rule");
    let rule = serde_json::json!({
        "kind":"Requirement", "name":"delivery-rule", "version":"1.0.0", "uid":rule_uid
    });
    let set_uid = seed
        .declare(
            "RequirementSet",
            "delivery-set",
            &serde_json::json!({"members":[rule]}),
        )
        .await
        .expect("set");
    let wyrd_testing::Bootstrap::User { jwt, .. } = server
        .bootstrap_user("delivery-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("expected user");
    };
    let declaration = serde_json::json!({"submissions":[{
        "apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"delivery-verifier", "version":"1.0.0"},
        "spec":{
                "inputs":{"answer":{"type":"json"}},
                "requirement_bindings":{
                    "requirement_sets":[{"kind":"RequirementSet","name":"delivery-set","version":"1.0.0","uid":set_uid}],
                    "requirements":[rule],
                    "checks":[{"id":"check","requirement":rule,
                        "check":{"kind":"assert","path":"inputs.answer","operator":"is_not_null"}}]
                }
        }
    }]});
    let response = server
        .oneshot_authenticated(
            &jwt,
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/cards")
                .header("content-type", "application/json")
                .header("idempotency-key", "delivery-verifier")
                .body(axum::body::Body::from(declaration.to_string()))
                .expect("request"),
        )
        .await
        .expect("declaration response");
    let declaration_status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("declaration");
    assert!(declaration_status.is_success(), "{body}");
    let verifier: CardUid =
        serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone()).expect("UID");
    let (subject, _) = seed.service("delivery-subject").await.expect("subject");
    let assertion = server
        .pg_fixture()
        .superuser_pool()
        .expect("assertion pool");
    let fault = PublicationFault::default();
    fault.lose_ack_next(RESULTS);
    let runtime = RunningRuntime::spawn(
        VerificationRuntime::builder(server.state())
            .limits(Harness::limits())
            .publication_fault(fault.clone())
            .build()
            .expect("runtime composes"),
    );
    let response = server
        .oneshot_authenticated(
            &jwt,
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/verification/enqueue")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "verifier_card_uid":verifier, "card_uid":subject,
                        "inputs":{"answer":{"kind":"json", "value":1}}
                    })
                    .to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("enqueue response");
    let status_code = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("enqueue");
    assert!(status_code.is_success(), "{body}");
    let run: ExecutionId =
        serde_json::from_value(body["execution_id"].clone()).expect("execution ID");
    let row = wait_execution_in(&seed, run, status("completed")).await;
    assert_eq!(row.attempts, 1);
    assert!(row.result_id.is_some());
    let summaries = sent_to(&fault, RESULTS).await;
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0], summaries[1], "identical result replay");
    let outputs = sent_to(&fault, OUTPUTS).await;
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0], outputs[1], "identical output replay");
    runtime.stop().await;
    server.flush_bifrost().await.expect("flush results");
    let entries: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT entry FROM wyrd.requirement_history WHERE data_tenant_id = $1 AND execution_id = $2",
    )
    .bind(seed.tenant().as_uuid())
    .bind(run.as_uuid())
    .fetch_all(&assertion)
    .await
    .expect("indexed occurrences");
    assert_eq!(entries.len(), 1, "replay indexes one occurrence");
    let entry = &entries[0];
    assert_eq!(entry["id"], "check");
    assert_eq!(entry["lineage"]["rule"]["uid"], serde_json::json!(rule_uid));
    assert_eq!(
        entry["lineage"]["set_refs"][0]["uid"],
        serde_json::json!(set_uid)
    );
    assert_eq!(entry["lineage"]["direct"], true);
    let harness = Harness {
        server,
        seed,
        subject,
        verifier,
        assertion,
        fault,
    };
    let rows = harness.durable_rows().await;
    assert_eq!(rows.get(RESULTS), Some(&1));
    assert_eq!(rows.get(OUTPUTS), Some(&1));
    harness.server.shutdown().await.expect("server shuts down");
}
