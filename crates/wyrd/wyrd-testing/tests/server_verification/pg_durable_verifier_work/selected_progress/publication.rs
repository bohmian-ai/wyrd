//! What discovery is told of an execution: every committed lifecycle version
//! once acknowledged, whatever is lost, held, repeated or delivered late.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, SubsecRound as _, Utc};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use tracing::Instrument as _;
use vala_verify_history::{
    Disposition, HistoryKey, Lifecycle, LifecycleError, Pointer, Terminal, Won, latest,
};
use wyrd_runtime::outbox::RESERVED_SHARE;
use wyrd_server_bifrost::config::ScribeRuntimeConfig;
use wyrd_server_verification::RuntimeLimits;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::{
    VerificationError, VerificationExecutionStatus, VerificationVerdict,
};
use wyrd_testing::StatementCapture;
use wyrd_testing::logs::LogCapture;

use super::{Site, WAIT, agent_turn};
use crate::pg_verification_routes::{enqueue, execution_id};
use crate::pg_verification_runtime::Harness;

/// The table every lifecycle version is published to.
pub(super) const EXECUTIONS: &str = "bifrost.verification.executions";

/// Every column a published version is compared by.
const COLUMNS: [&str; 24] = [
    "execution_id",
    "admission_at",
    "lifecycle_version",
    "origin",
    "status",
    "input_digest",
    "verifier_card_uid",
    "verifier_version",
    "binding_id",
    "group_id",
    "subject_card_uid",
    "run_id",
    "sub_principal_id",
    "act_principal_id",
    "accepted_revision",
    "accepted_digest",
    "disposition",
    "error_code",
    "error_message",
    "result_id",
    "verdict",
    "started_at",
    "ended_at",
    "effective_at",
];

/// The columns only a winner fills.
const WON: [&str; 4] = ["result_id", "verdict", "started_at", "ended_at"];

/// One stored row, by column.
pub(super) type Row = BTreeMap<&'static str, Option<String>>;

/// The typed value of `row`'s `column`, when it has one.
///
/// # Panics
/// Panics when it is malformed.
fn value<T: serde::de::DeserializeOwned>(row: &Row, column: &str) -> Option<T> {
    row[column].as_ref().map(|text| {
        serde_json::from_value(Value::String(text.clone()))
            .unwrap_or_else(|error| panic!("{column} is malformed: {text}: {error}"))
    })
}

/// The number in `row`'s `column`, when it has one.
///
/// # Panics
/// Panics when it is malformed.
fn number(row: &Row, column: &str) -> Option<i64> {
    row[column]
        .as_ref()
        .map(|text| text.parse().expect("a number"))
}

/// The lifecycle version `row` holds.
///
/// # Panics
/// Panics when a column every version, or every ended one, needs is absent.
fn version(row: &Row) -> Lifecycle {
    let won = value(row, "result_id").map(|result_id| Won {
        result_id,
        verdict: value(row, "verdict").expect("a verdict"),
        started_at: value(row, "started_at").expect("a start"),
        ended_at: value(row, "ended_at").expect("an end"),
    });
    Lifecycle {
        execution: value(row, "execution_id").expect("an execution"),
        version: number(row, "lifecycle_version").expect("a version"),
        status: value(row, "status").expect("a status"),
        input: value(row, "input_digest"),
        terminal: row["disposition"].as_ref().map(|_| Terminal {
            selected: number(row, "accepted_revision").map(|revision| Pointer {
                revision,
                digest: value(row, "accepted_digest").expect("a digest"),
            }),
            disposition: won.map_or_else(
                || {
                    Disposition::Stopped(VerificationError {
                        code: value(row, "error_code").expect("an error code"),
                        message: value(row, "error_message").expect("an error message"),
                    })
                },
                Disposition::Won,
            ),
        }),
    }
}

impl Site {
    /// Every stored row of `execution` in `bifrost.verification.executions`,
    /// oldest version first, repeats included.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub(super) async fn published(&self, execution: ExecutionId) -> Vec<Row> {
        self.server.flush_bifrost().await.expect("Scribe flushes");
        let columns = COLUMNS.map(|column| format!("CAST({column} AS VARCHAR) AS {column}_text"));
        let rows = self
            .server
            .retained_system_records(
                self.server.data_tenant_id(),
                format!(
                    "SELECT {} FROM {EXECUTIONS} WHERE execution_id = '{execution}' \
                     ORDER BY lifecycle_version",
                    columns.join(", ")
                ),
            )
            .await
            .expect("published versions read");
        rows.into_iter()
            .map(|row| COLUMNS.into_iter().zip(row).collect())
            .collect()
    }

    /// How many executions have a stored version satisfying `predicate`, and
    /// the most rows any one of them has.
    ///
    /// # Panics
    /// Panics when the read fails or finds nothing.
    async fn version_counts(&self, predicate: &str) -> [Option<String>; 2] {
        self.server.flush_bifrost().await.expect("Scribe flushes");
        let sql = format!(
            "SELECT CAST(count(*) AS VARCHAR) AS executions, CAST(max(copies) AS VARCHAR) AS most \
             FROM (SELECT execution_id, count(*) AS copies FROM {EXECUTIONS} \
             WHERE {predicate} GROUP BY execution_id) AS stored"
        );
        let tenant = self.server.data_tenant_id();
        let rows = self.server.retained_system_records(tenant, sql).await;
        let mut rows = rows.expect("the counts read");
        let counts = rows.pop().expect("one row of counts");
        counts.try_into().expect("two counts")
    }

    /// The one current version published of `execution`.
    ///
    /// # Panics
    /// Panics when none is, or the published ones contradict each other.
    pub(super) async fn current(&self, execution: ExecutionId) -> Lifecycle {
        let mut versions: Vec<_> = self
            .published(execution)
            .await
            .iter()
            .map(version)
            .collect();
        latest(&mut versions, |version| version)
            .expect("the published versions agree")
            .expect("a version is published")
            .clone()
    }

    /// The committed version of `execution` and whether it still waits to be
    /// published.
    ///
    /// # Panics
    /// Panics when the read fails.
    pub(super) async fn lifecycle(&self, execution: ExecutionId) -> (i64, bool) {
        sqlx::query_as(
            "SELECT lifecycle_version, publication_pending FROM wyrd.verification_queue \
             WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("the lifecycle reads")
    }

    /// Wait until nothing of `execution` waits to be published and return its
    /// version.
    ///
    /// # Panics
    /// Panics when something still does after [`WAIT`].
    pub(super) async fn cleared(&self, execution: ExecutionId) -> i64 {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let (version, pending) = self.lifecycle(execution).await;
            if !pending {
                return version;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "version {version} of {execution} is never cleared"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Record the version, status and selected revision of every later
    /// committed write to the queue, and whether it cleared a publication.
    ///
    /// # Panics
    /// Panics when the log cannot be installed.
    pub(super) async fn log_versions(&self) {
        for statement in [
            "CREATE TABLE public.versions (seq bigserial PRIMARY KEY, execution_id uuid, \
             version bigint, status text, revision bigint, clears boolean)",
            "CREATE FUNCTION public.log_version() RETURNS trigger LANGUAGE plpgsql \
             SECURITY DEFINER AS $$ BEGIN INSERT INTO public.versions \
             (execution_id, version, status, revision, clears) VALUES (NEW.execution_id, \
             NEW.lifecycle_version, NEW.status, NEW.accepted_revision, TG_OP = 'UPDATE' \
             AND OLD.publication_pending AND NOT NEW.publication_pending); RETURN NULL; END $$",
            "CREATE TRIGGER log_version AFTER INSERT OR UPDATE ON wyrd.verification_queue \
             FOR EACH ROW EXECUTE FUNCTION public.log_version()",
        ] {
            sqlx::query(statement)
                .execute(&self.pool)
                .await
                .expect("the version log installs");
        }
    }

    /// Every write [`Self::log_versions`] saw committed for `execution`.
    ///
    /// # Panics
    /// Panics when the log cannot be read.
    pub(super) async fn logged(&self, execution: ExecutionId) -> Vec<(i64, String, Option<i64>)> {
        sqlx::query_as(
            "SELECT version, status, revision FROM public.versions WHERE execution_id = $1 \
             ORDER BY seq",
        )
        .bind(execution.as_uuid())
        .fetch_all(&self.pool)
        .await
        .expect("the version log reads")
    }

    /// The version of every completion [`Self::log_versions`] saw committed
    /// for `execution`. Once completed, a row is written only by the clear of
    /// its publication, which is not one.
    ///
    /// # Panics
    /// Panics when the log cannot be read.
    pub(super) async fn completions(&self, execution: ExecutionId) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT version FROM public.versions WHERE execution_id = $1 \
             AND status = 'completed' AND NOT clears ORDER BY seq",
        )
        .bind(execution.as_uuid())
        .fetch_all(&self.pool)
        .await
        .expect("the version log reads")
    }
}

/// From admission to its end, exactly what the queue committed is published:
/// each version with the status it was committed with, a rolled back change
/// and recorded progress never, and versions that followed each other
/// quickly perhaps not. Every row names the trusted parent, principals,
/// Verifier and input. Only a winner's row holds a result, whose detail its
/// history keeps with an explicit `null` apart from an absent value. One that
/// failed or was refused holds its original error.
///
/// # Panics
/// Panics when a version is invented, misreported or lost, a correlation or
/// error differs, or a loser holds a result.
#[tokio::test(flavor = "multi_thread")]
async fn exactly_the_committed_lifecycle_is_published() {
    let site = Site::start(agent_turn).await;
    site.log_versions().await;
    let worker = site.worker();
    let execution = site.submit().await;
    let parked = site.parked(execution, 0).await;
    let before = site.lifecycle(execution).await.0;
    let mut undone = site.pool.begin().await.expect("a transaction begins");
    let (version_inside, pending): (i64, bool) = sqlx::query_as(
        "UPDATE wyrd.verification_queue SET status = CASE status WHEN 'pending' THEN 'retrying' \
         ELSE 'pending' END WHERE execution_id = $1 \
         RETURNING lifecycle_version, publication_pending",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut *undone)
    .await
    .expect("the transition runs");
    assert_eq!((version_inside, pending), (before + 1, true));
    undone.rollback().await.expect("the transition rolls back");
    assert_eq!(site.lifecycle(execution).await.0, before);

    site.approve(execution).await;
    let done = site.until(execution, |row| row.status == "completed").await;
    let last = site.cleared(execution).await;
    let logged = site.logged(execution).await;
    let committed: BTreeMap<i64, String> = logged
        .iter()
        .map(|(version, status, _)| (*version, status.clone()))
        .collect();
    let changes: BTreeSet<_> = logged
        .iter()
        .map(|(version, status, _)| (*version, status))
        .collect();
    assert_eq!(changes.len(), committed.len(), "one status per version");
    assert_eq!(
        committed.keys().copied().collect::<Vec<_>>(),
        (1..=last).collect::<Vec<_>>()
    );
    assert!(
        committed
            .values()
            .zip(committed.values().skip(1))
            .all(|(a, b)| a != b),
        "a version is a change of status: {committed:?}"
    );
    assert!(
        logged.len() > committed.len() && done.accepted_revision > parked.accepted_revision,
        "progress was written too: {logged:?}"
    );

    let rows = site.published(execution).await;
    let versions: Vec<_> = rows.iter().map(version).collect();
    for published in &versions {
        // A park leaves its row claimable and is published as `waiting`.
        let row = committed[&published.version].as_str();
        assert!(
            row == <&str>::from(published.status)
                || (published.status == VerificationExecutionStatus::Waiting
                    && matches!(row, "pending" | "retrying")),
            "{row}: {published:?}"
        );
    }
    assert!(rows.len() <= committed.len(), "versions coalesce: {rows:?}");
    let history = site.folded(execution, done.selected()).await;
    let terminal = history.state.terminal.expect("an outcome");
    let end = &versions[versions.len() - 1];
    assert_eq!(end.version, last);
    assert_eq!(
        end.terminal,
        Some(Terminal {
            selected: Some(done.selected()),
            disposition: Disposition::Won(Won {
                result_id: terminal.result_id,
                verdict: terminal.outcome.verdict,
                started_at: terminal.started_at.trunc_subsecs(6),
                ended_at: terminal.ended_at.trunc_subsecs(6),
            }),
        })
    );
    let (subject, actor, system): (uuid::Uuid, uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "SELECT q.sub_principal_id, q.act_principal_id, s.id FROM wyrd.verification_queue q \
           JOIN wyrd.auth_service_accounts s ON s.data_tenant_id = q.data_tenant_id \
            AND s.principal_kind = 'system' \
         WHERE q.execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&site.pool)
    .await
    .expect("the principals read");
    let input = site
        .history(execution)
        .await
        .frames(0)
        .await
        .expect("the input reads")[0]
        .header
        .pointer
        .digest;
    for (row, version) in rows.iter().zip(&versions) {
        // SYSTEM produced the result; the submitter's pair names the rest.
        let actor = if version.terminal.is_some() {
            system
        } else {
            actor
        };
        for (column, expected) in [
            ("origin", "submitted".to_owned()),
            ("input_digest", input.to_string()),
            ("verifier_card_uid", site.release.to_string()),
            ("verifier_version", "1.0.0".to_owned()),
            ("subject_card_uid", site.service.to_string()),
            ("sub_principal_id", subject.to_string()),
            ("act_principal_id", actor.to_string()),
        ] {
            assert_eq!(row[column], Some(expected), "{column} of {row:?}");
        }
        assert_eq!(row["binding_id"], None);
        assert_eq!(row["group_id"], None);
        assert_eq!(
            value::<DateTime<Utc>>(row, "admission_at"),
            Some(done.admission_at)
        );
        if version.terminal.is_none() {
            for column in WON.into_iter().chain(["accepted_revision", "error_code"]) {
                assert_eq!(row[column], None, "{column} of unfinished {row:?}");
            }
        }
    }

    // One that failed, one refused before it had an input, one cancelled.
    let verifier = site.server.verification_fixture().await.expect("a fixture");
    let broken = verifier
        .verifier(
            "published-broken",
            &json!({
                "inputs": {"answer": {"type": "json"}},
                "steps": [{"id": "large", "action": {"kind": "code", "entrypoint": "f",
                    "source": {"inline": "def f():\n    return 'x' * (2 * 1024 * 1024)\n"},
                    "inputs": {}}}],
                "requirements": [{"id": "ran", "statement": "It ran.", "check": {
                    "kind": "assert", "path": "steps.large.status",
                    "operator": "equals", "expected": "succeeded"}}],
            }),
        )
        .await
        .expect("the Verifier registers");
    let failed = site.submit_to(&broken).await;
    let failure = site.until(failed, |row| row.status == "errored").await;
    let failure = site.folded(failed, failure.selected()).await.state.failure;
    let failure = failure.expect("a recorded failure").error;
    let request = json!({
        "verifier_card_uid": site.service,
        "card_uid": site.service,
        "inputs": {"answer": {"kind": "json", "value": 1}},
    });
    let (status, accepted) = enqueue(&site.server, &site.editor, &request, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let refused = execution_id(&accepted);
    let cancelled = site.submit().await;
    let waiting = site.parked(cancelled, 0).await;
    site.cancel(cancelled).await;
    for (execution, status, code) in [
        (
            failed,
            VerificationExecutionStatus::Errored,
            failure.code.as_str(),
        ),
        (
            refused,
            VerificationExecutionStatus::Errored,
            "WYRD_VERIFICATION_400_INVALID_TARGET",
        ),
        (
            cancelled,
            VerificationExecutionStatus::Cancelled,
            "cancelled",
        ),
    ] {
        site.cleared(execution).await;
        let row = site.published(execution).await.pop().expect("a version");
        assert_eq!(version(&row).status, status, "{row:?}");
        assert_eq!(row["error_code"].as_deref(), Some(code), "{row:?}");
        for column in WON {
            assert_eq!(row[column], None, "{column} of a loser {row:?}");
        }
    }
    let row = site.published(failed).await.pop().expect("a version");
    assert_eq!(row["error_message"], Some(failure.message));
    let refusal = site.current(refused).await;
    assert_eq!(refusal.input, None, "nothing was admitted");
    assert_eq!(refusal.terminal.expect("an end").selected, None);
    let stopped = site.current(cancelled).await.terminal.expect("an end");
    assert_eq!(stopped.selected, Some(waiting.selected()));

    // The settled detail is the history's own.
    let detailed = verifier
        .verifier("published-detail", &json!({
            "inputs": {"answer": {"type": "json"}},
            "steps": [{"id": "nothing", "action": {"kind": "code", "entrypoint": "f",
                "source": {"inline": "def f():\n    return None\n"}, "inputs": {}}}],
            "requirements": [
                {"id": "null", "statement": "It is null.", "check": {
                    "kind": "assert", "path": "steps.nothing.output",
                    "operator": "equals", "expected": null}},
                {"id": "coded", "statement": "It says so.", "check": {
                    "kind": "code", "entrypoint": "f", "inputs": {},
                    "source": {"inline": "def f():\n    return {'outcome': 'passed', 'reason': 'so', 'citations': []}\n"}}},
            ],
        }))
        .await
        .expect("the Verifier registers");
    let detail = site.submit_to(&detailed).await;
    let settled = site.until(detail, |row| row.status == "completed").await;
    site.cleared(detail).await;
    let outcome = site.folded(detail, settled.selected()).await;
    let outcome = json!(outcome.state.terminal.expect("an outcome").outcome);
    assert_eq!(outcome["verdict"], "passed", "{outcome}");
    let fields = |value: &Value, name: &str| value.as_object().map(|map| map.get(name).cloned());
    assert_eq!(
        [
            fields(&outcome["steps"][0], "output"),
            fields(&outcome["requirements"][0], "actual"),
            fields(&outcome["requirements"][1], "actual"),
        ],
        [Some(Some(Value::Null)), Some(Some(Value::Null)), Some(None)],
        "null and absent stay apart: {outcome}"
    );
    worker.stop().await;
    site.server.flush_bifrost().await.expect("Scribe flushes");
    assert!(
        site.rows_stored("executions").await > 0,
        "the ends are stored"
    );
    assert_eq!(site.queued().await, 5, "settled rows are kept");
    site.server.shutdown().await.expect("the server stops");
}

/// An execution of a producer this release has never heard of runs, completes
/// and publishes like any other, and reads the same with and without its job:
/// admission alone differs, so nothing that claims, judges, settles or reads it
/// asks who produced it.
///
/// # Panics
/// Panics when it does not complete, a published version names another
/// producer, or its detail is unreadable once the job is gone.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_producers_execution_runs_publishes_and_reads() {
    let site = Site::start(agent_turn).await;
    for statement in [
        "CREATE FUNCTION public.produce() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN NEW.origin := 'import'; RETURN NEW; END $$",
        "CREATE TRIGGER produce BEFORE INSERT ON wyrd.verification_queue \
         FOR EACH ROW EXECUTE FUNCTION public.produce()",
    ] {
        let installed = sqlx::query(statement).execute(&site.pool).await;
        installed.expect("the other producer installs");
    }
    let worker = site.worker();
    let execution = site.submit_to(&site.assertion).await;
    site.until(execution, |row| row.status == "completed").await;
    let last = site.cleared(execution).await;
    worker.stop().await;
    let versions = site.published(execution).await;
    assert!(!versions.is_empty());
    for row in &versions {
        assert_eq!(row["origin"].as_deref(), Some("import"), "{row:?}");
    }
    assert_eq!(site.current(execution).await.version, last);

    let (status, live) = site.inspect(execution).await;
    assert_eq!(
        (status, &live["status"]),
        (StatusCode::OK, &json!("completed"))
    );
    sqlx::query("DELETE FROM wyrd.verification_queue")
        .execute(&site.pool)
        .await
        .expect("the job is removed");
    let (status, retained) = site.inspect(execution).await;
    assert_eq!(
        (status, &retained["status"]),
        (StatusCode::OK, &json!("completed"))
    );
    site.server.shutdown().await.expect("the server stops");
}

/// A publisher that stored an execution's end and died before it learned so
/// leaves it pending, and the next one offers the identical batch. While that
/// one waits for its answer the queue is neither locked nor held open. The
/// graph runs nothing again.
///
/// # Panics
/// Panics when the end is forgotten, offered differently, stored twice, or
/// anything runs again.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_terminal_acknowledgement_is_offered_again() {
    let site = Site::start(agent_turn).await;
    let first = site.worker();
    let execution = site.submit().await;
    site.parked(execution, 0).await;
    let gate = site.hold().await;
    site.approve(execution).await;
    site.held().await;
    site.cleared(execution).await;
    let lost = first.fault.hold_reply_next(EXECUTIONS);
    gate.rollback().await.expect("the gate opens");
    let done = site.until(execution, |row| row.status == "completed").await;
    tokio::time::timeout(WAIT, lost.arrived())
        .await
        .expect("the end is stored");
    let offered = first.fault.sent_so_far();
    first.kill().await;
    let (last, pending) = site.lifecycle(execution).await;
    assert!(pending, "an unanswered end stays pending");
    assert_eq!(site.current(execution).await.version, last, "it is stored");
    let calls = site.calls().await;
    assert_eq!(calls, 4);

    let second = site.worker();
    let held = second.fault.hold_reply_next(EXECUTIONS);
    tokio::time::timeout(WAIT, held.arrived())
        .await
        .expect("the end is offered again");
    assert_eq!(
        second.fault.sent_so_far().last(),
        offered.last(),
        "the identical batch"
    );
    let mut control = site.pool.begin().await.expect("a transaction begins");
    sqlx::query("SELECT 1 FROM wyrd.verification_queue FOR UPDATE")
        .execute(&mut *control)
        .await
        .expect("the row locks: nobody else holds it");
    let since: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&site.pool)
        .await
        .expect("the clock reads");
    // Past every short transaction a poll was in the middle of by then.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let busy = async || -> i64 {
        sqlx::query_scalar(
            "SELECT count(DISTINCT pid) FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
             WHERE l.relation = 'wyrd.verification_queue'::regclass AND a.xact_start < $1",
        )
        .bind(since)
        .fetch_one(&site.pool)
        .await
        .expect("the locks read")
    };
    assert_eq!(busy().await, 1, "a transaction held as long is seen");
    control.rollback().await.expect("the control ends");
    assert_eq!(
        busy().await,
        0,
        "publication holds the queue across storage"
    );
    assert!(site.lifecycle(execution).await.1);
    held.release();
    assert_eq!(site.cleared(execution).await, last);
    second.stop().await;
    let ends: Vec<_> = site.published(execution).await;
    let ends = ends.iter().map(version).filter(|row| row.version == last);
    assert_eq!(ends.count(), 1, "stored once");
    assert_eq!(site.calls().await, calls, "nothing is judged again");
    assert_eq!(site.row(execution).await, done, "the settled row is kept");
    site.ran(1, 1).await;
    site.server.shutdown().await.expect("the server stops");
}

/// An acknowledgement clears only the version it answers. One of an
/// execution's admission that arrives while its end is stored but
/// unanswered, first lost with its publisher and then held from the next
/// one, clears nothing. The end's own acknowledgement does.
///
/// # Panics
/// Panics when the older acknowledgement hides the pending end, or the
/// matching one does not clear it.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_admission_acknowledgement_does_not_hide_the_end() {
    let logs = LogCapture::install_global().expect("the log capture installs");
    let clears = || {
        let text = logs.text();
        let clear = "AS u(execution_id, lifecycle_version)";
        text.lines().filter(|line| line.contains(clear)).count()
    };
    let site = Site::start(agent_turn).await;
    let execution = site.submit().await;
    site.change(
        execution,
        "next_attempt_at = statement_timestamp() + INTERVAL '1 hour'",
    )
    .await;
    let old = site.worker();
    let admission = old.fault.hold_reply_next(EXECUTIONS);
    let rest = old.fault.hold_next(EXECUTIONS);
    // The batch of the admission passes the second hold's gate first.
    rest.arrived().await;
    let after = old.fault.hold_next(EXECUTIONS);
    rest.release();
    tokio::time::timeout(WAIT, admission.arrived())
        .await
        .expect("the admission is stored");

    site.cancel(execution).await;
    let ended = site.lifecycle(execution).await;
    assert_eq!(ended, (2, true));
    let lost = site.worker();
    let unanswered = lost.fault.hold_reply_next(EXECUTIONS);
    tokio::time::timeout(WAIT, unanswered.arrived())
        .await
        .expect("the end is stored");
    lost.kill().await;
    let next = site.worker();
    let end = next.fault.hold_reply_next(EXECUTIONS);
    tokio::time::timeout(WAIT, end.arrived())
        .await
        .expect("the end is offered again");

    let seen = clears();
    admission.release();
    let deadline = tokio::time::Instant::now() + WAIT;
    while clears() == seen {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the late acknowledgement is never acted on"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::timeout(WAIT, after.arrived())
        .await
        .expect("the old publisher moves on to the end");
    assert_eq!(site.lifecycle(execution).await, ended, "it stays pending");
    end.release();
    assert_eq!(site.cleared(execution).await, 2);
    after.release();
    old.stop().await;
    next.stop().await;
    let versions: Vec<_> = site.published(execution).await;
    let versions: Vec<_> = versions.iter().map(|row| version(row).version).collect();
    assert_eq!(versions, [1, 2], "each is stored once");
    assert_eq!(site.calls().await, 0, "nothing ran");
    site.server.shutdown().await.expect("the server stops");
}

/// Versions stored late, after the end, and read more than once are the one
/// highest version, whose pair is the winner's exact history. Two ends of one
/// execution are an integrity failure, not a choice. A row that disagrees
/// with its history is never published.
///
/// # Panics
/// Panics when another version is current, its pair does not hold its result,
/// a contradiction resolves, or a mismatched row is published.
#[tokio::test(flavor = "multi_thread")]
async fn one_highest_version_is_read_whatever_order_they_arrive_in() {
    let logs = LogCapture::install_global().expect("the log capture installs");
    let site = Site::start(agent_turn).await;
    let first = site.worker();
    first.fault.withhold_after(EXECUTIONS, 0);
    let execution = site.submit().await;
    site.parked(execution, 0).await;
    site.cleared(execution).await;
    site.approve(execution).await;
    let done = site.until(execution, |row| row.status == "completed").await;
    let last = site.cleared(execution).await;
    let withheld = first.fault.clone();
    first.stop().await;
    assert_eq!(site.published(execution).await, [], "all of it is late");

    site.change(execution, "publication_pending = true").await;
    let second = site.worker();
    site.cleared(execution).await;
    let end = site.current(execution).await;
    assert_eq!(end.version, last);
    let late = site.restore(&withheld, 0).await;
    assert!(late > 1, "older versions arrive after the end");
    let rows = site.published(execution).await;
    let stored: Vec<_> = rows.iter().map(|row| version(row).version).collect();
    assert_eq!(
        stored.len(),
        late,
        "the repeated end is stored once: {stored:?}"
    );
    let mut read: Vec<_> = rows.iter().rev().chain(&rows).map(version).collect();
    assert_eq!(
        latest(&mut read, |version| version),
        Ok(Some(&end)),
        "in any order, repeated"
    );
    let Some(Terminal {
        selected: Some(pair),
        disposition: Disposition::Won(won),
    }) = end.terminal
    else {
        panic!("a winner: {end:?}");
    };
    assert_eq!(pair, done.selected());
    let resolved = site.folded(execution, pair).await.state.terminal;
    let resolved = resolved.expect("the pair holds an outcome");
    assert_eq!(
        (resolved.result_id, resolved.outcome.verdict),
        (won.result_id, VerificationVerdict::Passed)
    );

    let refusals = || {
        logs.text()
            .matches("does not hold the settled result")
            .count()
    };
    let before = refusals();
    site.change(
        execution,
        "result_id = execution_id, publication_pending = true",
    )
    .await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while refusals() == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the mismatched row is not refused"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(site.lifecycle(execution).await.1, "it stays pending");
    assert_eq!(site.published(execution).await.len(), rows.len());

    site.change(
        execution,
        "status = 'cancelled', result_id = NULL, \
         error = '{\"code\": \"cancelled\", \"message\": \"a second end\"}'",
    )
    .await;
    assert_eq!(site.cleared(execution).await, last + 1);
    second.stop().await;
    let rows = site.published(execution).await;
    let mut versions: Vec<_> = rows.iter().map(version).collect();
    assert_eq!(
        latest(&mut versions, |version| version),
        Err(LifecycleError::AfterTerminal { version: last + 1 }),
        "two ends are no lifecycle"
    );
    site.server.shutdown().await.expect("the server stops");
}

/// Versions pending beyond everything the smallest supported outbox can
/// reserve are published all the same. While Scribe is away the publisher
/// fills that share with part of its page and the rest waits in PostgreSQL;
/// once it is back every version is stored once, under one batch, and each
/// execution then runs once and has its end published too.
///
/// # Panics
/// Panics when the outbox is never filled, a version is cleared unstored,
/// never published, or stored twice, or an execution is attempted again.
#[tokio::test(flavor = "multi_thread")]
async fn more_pending_versions_than_the_outbox_reserves_all_publish() {
    /// Executions accepted before the worker starts, each leaving one pending
    /// version: more than the 29 slots the smallest supported outbox can
    /// reserve, and fewer than the 64 versions of one publication page, so a
    /// single page needs more slots than the outbox could ever reserve at once.
    const EXECUTIONS_DUE: usize = 50;
    let capacity = ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY;
    let (share, of) = RESERVED_SHARE;
    assert!(EXECUTIONS_DUE > capacity * share / of, "one page overflows");
    let site = Site::start(agent_turn).await;
    let mut executions = Vec::new();
    for _ in 0..EXECUTIONS_DUE {
        let execution = site.submit_to(&site.assertion).await;
        let later = "next_attempt_at = statement_timestamp() + INTERVAL '1 hour'";
        site.change(execution, later).await;
        executions.push(execution);
    }
    let fault = PublicationFault::bounded(capacity);
    fault.interrupt();
    let worker = site.worker_through(fault, Harness::limits());
    let outbox = worker.fault.composed_outbox().expect("a composed outbox");
    let deadline = tokio::time::Instant::now() + WAIT;
    while outbox.reserve(1).is_ok() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "part of a page never takes the share"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for &execution in &executions {
        assert_eq!(site.lifecycle(execution).await, (1, true), "unstored");
    }

    worker.fault.resume();
    for &execution in &executions {
        assert_eq!(site.cleared(execution).await, 1);
    }
    let batches: BTreeSet<_> = worker
        .fault
        .sent_so_far()
        .into_iter()
        .filter(|batch| batch.table == EXECUTIONS)
        .map(|batch| batch.batch_id)
        .collect();
    assert_eq!(batches.len(), EXECUTIONS_DUE, "every repeat is one batch");
    let stored = [Some(EXECUTIONS_DUE.to_string()), Some("1".to_owned())];
    assert_eq!(site.version_counts("lifecycle_version = 1").await, stored);

    for &execution in &executions {
        site.change(execution, "next_attempt_at = statement_timestamp()")
            .await;
    }
    for &execution in &executions {
        let done = site.until(execution, |row| row.status == "completed").await;
        assert_eq!(done.attempts, 1, "publishing never runs it again");
        site.cleared(execution).await;
    }
    worker.stop().await;
    assert_eq!(site.version_counts("disposition IS NOT NULL").await, stored);
    site.server.shutdown().await.expect("the server stops");
}

/// A sweep costs each page exactly one PostgreSQL statement in one short
/// transaction and one Bifrost statement, at one pending version, at fifty,
/// and over several pages, and clears many versions with fewer statements
/// than versions, at most half as many once they wait together. The Bifrost statement restricts its scan to the page's
/// executions, days and digests.
///
/// The worker's next sweep is an hour away, so every page counted is one that
/// had versions to publish. A lookup made where a page runs is counted first,
/// so one a page made would be too.
///
/// # Panics
/// Panics when the added lookup is not counted, a page costs any other number
/// of statements or reads anything else from PostgreSQL, a version is missed,
/// every clear is its own statement, or the scan is not restricted.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_costs_two_statements_at_any_size() {
    /// Whether `sql` only opens, binds or ends a transaction.
    fn framing(sql: &str) -> bool {
        ["set_config", "BEGIN", "COMMIT", "ROLLBACK"]
            .iter()
            .any(|framing| sql.contains(framing))
    }
    let capture = StatementCapture::installed(&["verification.publication", "clear_publications"]);
    let site = Site::start(agent_turn).await;
    let _ = (capture.take(), capture.take_tenant_bindings());
    async {
        let postgres = &site.server.state().postgres;
        let tenant = site.server.data_tenant_id();
        let mut conn = postgres.tenant_conn(tenant).await.expect("a connection");
        sqlx::query("SELECT id FROM wyrd.auth_service_accounts LIMIT 1")
            .fetch_optional(&mut **conn.transaction())
            .await
            .expect("the lookup runs");
        conn.commit().await.expect("the lookup commits");
    }
    .instrument(tracing::info_span!("verification.publication"))
    .await;
    let mut lookups = capture.take();
    lookups.retain(|(_, sql)| !framing(sql));
    assert!(
        matches!(&lookups[..], [(_, sql)] if sql.contains("auth_service_accounts")),
        "a lookup inside a page is counted: {lookups:?}"
    );
    assert_eq!(
        capture.take_tenant_bindings(),
        1,
        "and so is its transaction"
    );
    let mut executions = Vec::new();
    for _ in 0..130 {
        executions.push(site.submit_to(&site.assertion).await);
    }
    let worker = site.worker();
    let mut selected = Vec::new();
    for &execution in &executions {
        let done = site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
        let key = HistoryKey {
            tenant: site.server.data_tenant_id(),
            execution,
            admission_at: done.admission_at,
        };
        selected.push((key, done.selected()));
    }
    worker.stop().await;

    executions.sort_unstable_by_key(ExecutionId::as_uuid);
    for (count, pages, backlog) in [
        (1, 1, false),
        (50, 1, false),
        (130, 3, false),
        (130, 3, true),
    ] {
        let list: Vec<_> = executions[..count]
            .iter()
            .map(|execution| format!("'{execution}'"))
            .collect();
        let list = list.join(", ");
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE wyrd.verification_queue SET publication_pending = true \
             WHERE execution_id IN ({list})"
        )))
        .execute(&site.pool)
        .await
        .expect("the versions are pending again");
        // The last round holds the rows until every version is acknowledged,
        // so its clears pile up behind the few already waiting.
        let mut held = site.pool.begin().await.expect("a transaction begins");
        if backlog {
            sqlx::query(AssertSqlSafe(format!(
                "SELECT FROM wyrd.verification_queue WHERE execution_id IN ({list}) FOR UPDATE"
            )))
            .execute(&mut *held)
            .await
            .expect("the rows are held");
        }
        let _ = (
            capture.take(),
            capture.take_submissions(),
            capture.take_tenant_bindings(),
        );
        let worker = site.worker_within(RuntimeLimits {
            poll_interval: Duration::from_hours(1),
            ..Harness::limits()
        });
        let deadline = tokio::time::Instant::now() + WAIT;
        while worker.fault.sent_so_far().len() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{count} versions are never offered"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(worker.fault.sent().await.len(), count, "each offered once");
        held.rollback().await.expect("the clears proceed");
        for &execution in &executions[..count] {
            site.cleared(execution).await;
        }
        worker.stop().await;
        let (statements, others): (Vec<_>, Vec<_>) = capture
            .take()
            .into_iter()
            .partition(|(_, sql)| sql.contains("verification_queue"));
        assert!(
            others.iter().all(|(_, sql)| framing(sql)),
            "a page looks nothing else up: {others:?}"
        );
        let (clears, reads): (Vec<_>, Vec<_>) = statements
            .into_iter()
            .partition(|(_, sql)| sql.contains("lifecycle_version)"));
        // A clear's transaction begins in the flush task, outside the
        // captured spans.
        let costs = (
            reads.len(),
            capture.take_tenant_bindings(),
            capture.take_submissions(),
        );
        assert_eq!(costs, (pages, pages, pages), "{count} versions: {reads:?}");
        let most = if backlog { count / 2 } else { count - 1 };
        assert!(
            (1..=most.max(1)).contains(&clears.len()),
            "{count} versions take {} clears, backlog: {backlog}",
            clears.len()
        );
    }

    site.server.flush_bifrost().await.expect("Scribe flushes");
    let page = &selected[..2];
    let plan = site
        .history(executions[0])
        .await
        .plan_ends(page)
        .await
        .expect("the read plans");
    let scan = plan
        .lines()
        .find(|line| line.contains("DataSourceExec"))
        .unwrap_or_else(|| panic!("no stored files are scanned: {plan}"));
    let (_, pushed) = scan.split_once("predicate:").expect("a pushed predicate");
    for column in ["execution_id@", "admission_at@", "digest@"] {
        assert!(pushed.contains(column), "{column} is not pushed: {plan}");
    }
    assert!(plan.contains("output_rows=2,"), "{plan}");
    assert!(!plan.contains("SortExec"), "{plan}");
    site.server.shutdown().await.expect("the server stops");
}
