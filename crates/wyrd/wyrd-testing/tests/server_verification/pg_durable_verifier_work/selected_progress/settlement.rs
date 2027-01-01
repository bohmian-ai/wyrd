//! What settling costs a claim and who wins it: PostgreSQL alone decides,
//! whatever Scribe is doing.

use std::time::Duration;

use axum::http::Method;
use chrono::{DateTime, SubsecRound as _, Utc};
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use uuid::Uuid;
use vala_verify_history::{Disposition, Terminal, Won};
use wyrd_server_outbox::keyed_lane;
use wyrd_server_verification::RuntimeLimits;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::verification::VerificationVerdict;
use wyrd_sql::queries::verifier_executions::{ScheduleOutcome, ScheduleTick};
use wyrd_testing::StatementCapture;

use super::admission::Scheduled;
use super::publication::EXECUTIONS;
use super::{HISTORY, PROMPT, Site, WAIT, agent_turn};
use crate::pg_verification_routes::user;
use crate::pg_verification_runtime::Harness;

/// The digests of the two reactions every failing schedule here has.
const REACTIONS: [&str; 2] = ["sha256:pager", "sha256:operator"];

/// What ends an execution while its success waits to commit.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Winner {
    /// A person cancels it.
    Cancel,
    /// The principal it runs as is revoked.
    Revoke,
    /// Its lease passes to another claim, which settles it.
    Takeover,
}

impl Site {
    /// A Verifier that fails any `score` far from one.
    ///
    /// # Panics
    /// Panics when it does not register.
    async fn scored(&self) -> CardUid {
        self.server
            .ensure_builtin_table_for_test(self.server.data_tenant_id(), "drift", "observations")
            .await
            .expect("the observation table exists");
        let seed = self.server.verification_fixture().await.expect("a fixture");
        seed.custom_drift_verifier("settled-score", "score", 1.0, 0.5)
            .await
            .expect("the Verifier registers")
    }

    /// Queue one execution of `verifier` that will fail and dispatch both
    /// [`REACTIONS`], for a new Service named `name`.
    ///
    /// # Panics
    /// Panics when the schedule does not become exactly one execution.
    async fn failing(&self, name: &str, verifier: &CardUid) -> (Scheduled, ExecutionId) {
        let reactions = REACTIONS.map(str::to_owned).to_vec();
        let scheduled = self.schedule(name, verifier, reactions).await;
        scheduled.observe(self, name, 100.0).await;
        let ticks = self.pass().await;
        let [
            ScheduleTick {
                outcome: ScheduleOutcome::Enqueued(execution),
                ..
            },
        ] = ticks[..]
        else {
            panic!("the schedule calls for one execution: {ticks:?}");
        };
        // Queued before any worker starts, whose own scheduler would otherwise
        // offer the same occurrence.
        self.until(execution, |_| true).await;
        (scheduled, execution)
    }

    /// Every dispatch `execution` caused.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn dispatches(&self, execution: ExecutionId) -> Vec<Uuid> {
        sqlx::query_scalar(
            "SELECT dispatch_id FROM wyrd.operator_dispatches WHERE execution_id = $1 \
             ORDER BY dispatch_id",
        )
        .bind(execution.as_uuid())
        .fetch_all(&self.pool)
        .await
        .expect("dispatches read")
    }

    /// The lease of `execution`: its token, when it ends, and the PostgreSQL
    /// time it was read at.
    ///
    /// # Panics
    /// Panics when it is not leased.
    async fn lease(&self, execution: ExecutionId) -> (Uuid, DateTime<Utc>, DateTime<Utc>) {
        sqlx::query_as(
            "SELECT lease_token, lease_expires_at, statement_timestamp() \
             FROM wyrd.verification_queue WHERE execution_id = $1 AND status = 'running'",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("a held lease")
    }
}

/// Stalled history writes delay settling and nothing else. While Scribe holds
/// a write of each of two executions, both decide, keep their lease, renewed
/// past its first end under one token, and keep their claim slots, so a third
/// that is due stays unclaimed; neither moves the revision its job selects.
/// Once stored, each completes on its first attempt with the verdict and
/// result its selected history holds.
///
/// A held write may hold only the start of the judgment, so its arrival, or
/// how many revisions follow it, says nothing about the decision. That both
/// were made during the stall is read from when they ended, on the clock the
/// worker shares with this process.
///
/// # Panics
/// Panics when a stalled write delays a decision, a lease lapses or changes
/// hands, a slot is given away, a job selects anything early, or a completed
/// job and its selected history disagree.
#[tokio::test(flavor = "multi_thread")]
async fn stalled_writes_keep_decisions_leases_and_claim_slots() {
    let site = Site::start(agent_turn).await;
    // Writes of one lane keep their order, so the second execution is one
    // written in another lane than the first; the others are never due.
    let due = "next_attempt_at = statement_timestamp()";
    let later = "next_attempt_at = statement_timestamp() + INTERVAL '1 hour'";
    let first = site.submit_to(&site.assertion).await;
    let lane = keyed_lane(&first.to_string());
    site.change(first, later).await;
    let second = loop {
        let next = site.submit_to(&site.assertion).await;
        site.change(next, later).await;
        if keyed_lane(&next.to_string()) != lane {
            break next;
        }
    };
    let lease = Duration::from_secs(3);
    let worker = site.worker_within(RuntimeLimits {
        execution_slots: 2,
        lease,
        ..Harness::limits()
    });
    let mut held = Vec::new();
    for execution in [first, second] {
        let admitted = site.row(execution).await.selected();
        assert_eq!(admitted.revision, 0, "{execution} selects its input");
        let hold = worker.fault.hold_next(HISTORY);
        site.change(execution, due).await;
        tokio::time::timeout(WAIT, hold.arrived())
            .await
            .unwrap_or_else(|_| panic!("{execution} never writes its history"));
        held.push((execution, admitted, hold));
    }
    let third = site.submit_to(&site.assertion).await;
    let before = [site.lease(first).await, site.lease(second).await];
    tokio::time::sleep(lease * 2).await;
    for ((execution, admitted, _), (token, expiry, _)) in held.iter().zip(before) {
        let (renewed, extended, now) = site.lease(*execution).await;
        assert_eq!(renewed, token, "one claim holds {execution} throughout");
        assert!(
            expiry < now && now < extended,
            "{execution} is renewed past {expiry}: until {extended} at {now}"
        );
        let row = site.row(*execution).await;
        assert_eq!(row.selected(), *admitted, "{execution} selects its input");
        let waiting = site.row(third).await;
        assert_eq!((waiting.status.as_str(), waiting.attempts), ("pending", 0));
        assert!(
            waiting.next_attempt_at.is_some_and(|due| due < now),
            "{third} is due: {waiting:?} at {now}"
        );
    }

    let cutoff = Utc::now();
    for (_, _, hold) in &held {
        hold.release();
    }
    for execution in [first, second, third] {
        let done = site.until(execution, |row| row.status == "completed").await;
        let pointer = done.selected();
        let at = format!("{execution} at {pointer:?}");
        assert_eq!(done.attempts, 1, "{at}: {done:?}");
        let state = site.folded(execution, pointer).await.state;
        let [judged] = &state.invocations[..] else {
            panic!("{at} judges once: {:?}", state.invocations);
        };
        assert_eq!(judged.producer.step_id.as_str(), "answer-is-one", "{at}");
        assert!(judged.settlement.is_some(), "{at} is settled: {judged:?}");
        let terminal = state
            .terminal
            .unwrap_or_else(|| panic!("{at} holds no decision"));
        assert_eq!(
            terminal.outcome.verdict,
            VerificationVerdict::Passed,
            "{at}"
        );
        assert_eq!(done.result_id, Some(terminal.result_id.as_uuid()), "{at}");
        if execution != third {
            assert!(
                terminal.ended_at < cutoff,
                "{at} decided at {} only after the stall ended at {cutoff}",
                terminal.ended_at
            );
        }
    }
    worker.stop().await;
    site.server.shutdown().await.expect("the server stops");
}

/// Whoever commits first ends an execution, and nobody waits for Scribe or
/// for the loser. An execution recorded a failed verdict and its completion
/// is about to commit when Scribe goes away and a cancellation, a revocation
/// or another claim takes it. That one commits at once, keeps the recorded
/// history selected, and, when it cancels, says so. The late completion then
/// changes nothing and dispatches nothing. What won is published once Scribe
/// is back.
///
/// # Panics
/// Panics when the winner waits, the loser changes the outcome or dispatches,
/// a takeover dispatches other than once, or the end is never published.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_success_loses_to_whatever_ended_its_execution() {
    let site = Site::start(agent_turn).await;
    let (_, admin) = user(&site.server, "selected-admin", &["admin"]).await;
    let verifier = site.scored().await;
    // Its own pool: a listener keeps a connection for as long as it listens.
    let listening = PgPool::connect_lazy_with((*site.pool.connect_options()).clone());
    let mut cancellations = PgListener::connect_with(&listening)
        .await
        .expect("a listener connects");
    cancellations
        .listen("wyrd_verification_cancelled")
        .await
        .expect("the listener subscribes");
    for (name, winner) in [
        ("race-cancel", Winner::Cancel),
        ("race-revoke", Winner::Revoke),
        ("race-takeover", Winner::Takeover),
    ] {
        let (scheduled, execution) = site.failing(name, &verifier).await;
        let gate = site.hold().await;
        let worker = site.worker();
        site.held().await;
        site.cleared(execution).await;
        let recorded = site.row(execution).await;
        let pair = recorded.selected();
        let terminal = site.folded(execution, pair).await.state.terminal;
        let terminal = terminal.expect("a recorded outcome");
        assert_eq!(terminal.outcome.verdict, VerificationVerdict::Failed);
        worker.fault.interrupt();

        match winner {
            Winner::Cancel => tokio::time::timeout(PROMPT, site.cancel(execution))
                .await
                .expect("cancelling waits for nothing"),
            Winner::Revoke => {
                let uri = format!(
                    "/v1/tenants/test-tenant-1/principals/{}/revoke",
                    scheduled.principal
                );
                let body = json!({"principal_kind": "service", "reason": "it leaked"});
                let revoked = site.send(&admin, (Method::POST, uri), &body);
                let (status, answer) = tokio::time::timeout(PROMPT, revoked)
                    .await
                    .expect("revoking waits for nothing");
                assert!(status.is_success(), "{status}: {answer}");
            }
            Winner::Takeover => {
                // The worker's own next claim: the first one's lease ended.
                site.change(execution, "lease_expires_at = statement_timestamp()")
                    .await;
                site.until(execution, |row| {
                    row.status == "running" && row.lease_token != recorded.lease_token
                })
                .await;
            }
        }
        if winner != Winner::Takeover {
            assert_eq!(site.row(execution).await.status, "cancelled");
            let heard = tokio::time::timeout(PROMPT, cancellations.recv())
                .await
                .expect("the cancellation is announced")
                .expect("the listener receives");
            assert_eq!(heard.payload(), site.server.data_tenant_id().to_string());
            assert_eq!(site.row(execution).await.selected(), pair);
        }
        gate.rollback().await.expect("the late success proceeds");
        let ended = site
            .until(execution, |row| {
                matches!(row.status.as_str(), "completed" | "cancelled")
            })
            .await;
        assert_eq!(ended.selected(), pair, "what was selected stays so");

        // The outage loses nothing: the end is offered and stays pending.
        let offers = || {
            let sent = worker.fault.sent_so_far();
            sent.iter()
                .filter(|batch| batch.table == EXECUTIONS)
                .count()
        };
        let (seen, deadline) = (offers(), tokio::time::Instant::now() + WAIT);
        while offers() == seen {
            assert!(tokio::time::Instant::now() < deadline, "nothing is offered");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (version, pending) = site.lifecycle(execution).await;
        assert!(pending, "an unstored end is not cleared");
        worker.fault.resume();
        assert_eq!(site.cleared(execution).await, version);
        worker.stop().await;

        // Both claims have ended, so nothing can dispatch any more.
        let end = site.current(execution).await;
        assert_eq!(end.version, version);
        let end = end.terminal.expect("an end");
        assert_eq!(end.selected, Some(pair));
        let dispatches = site.dispatches(execution).await;
        let code = match winner {
            Winner::Takeover => {
                let won = Won {
                    result_id: terminal.result_id,
                    verdict: VerificationVerdict::Failed,
                    started_at: terminal.started_at.trunc_subsecs(6),
                    ended_at: terminal.ended_at.trunc_subsecs(6),
                };
                assert_eq!(end.disposition, Disposition::Won(won));
                assert_eq!(dispatches.len(), REACTIONS.len(), "each once");
                continue;
            }
            Winner::Cancel => "cancelled",
            Winner::Revoke => "principal_revoked",
        };
        assert!(dispatches.is_empty(), "{winner:?}: the loser dispatches");
        let Disposition::Stopped(error) = end.disposition else {
            panic!("{winner:?} leaves no result");
        };
        assert_eq!(error.code, code);
    }
    site.server.shutdown().await.expect("the server stops");
}

/// A batched completion that committed and lost its reply is settled again
/// alone, and is still one completion: the repeat writes nothing, so there is
/// one version, one result and each reaction dispatched once.
///
/// # Panics
/// Panics when no reply is lost, the completion is not repeated, or the
/// repeat writes a version, result or dispatch.
#[tokio::test(flavor = "multi_thread")]
async fn a_completion_whose_reply_is_lost_settles_once() {
    let capture = StatementCapture::installed(&["verification.settle"]);
    let site = Site::start(agent_turn).await;
    site.log_versions().await;
    let verifier = site.scored().await;
    let (_, execution) = site.failing("lost-reply", &verifier).await;
    let gate = site.hold().await;
    let worker = site.worker();
    site.held().await;
    worker.crash.lose_next_completion_reply();
    assert!(
        worker.crash.awaits_completion_reply(),
        "no reply is lost yet"
    );
    gate.rollback().await.expect("the batch commits");
    let done = site.until(execution, |row| row.status == "completed").await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while capture
        .take_touching(&["complete_verifier_executions"])
        .is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the lost reply is never settled again"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!worker.crash.awaits_completion_reply(), "a reply was lost");
    let last = site.cleared(execution).await;
    worker.stop().await;
    assert_eq!(
        site.completions(execution).await,
        [last],
        "the repeat writes nothing"
    );
    assert_eq!(site.dispatches(execution).await.len(), REACTIONS.len());
    let Some(Terminal {
        disposition: Disposition::Won(won),
        ..
    }) = site.current(execution).await.terminal
    else {
        panic!("a winner is published");
    };
    assert_eq!(done.result_id, Some(won.result_id.as_uuid()));
    assert_eq!(site.row(execution).await.result_id, done.result_id);
    site.server.shutdown().await.expect("the server stops");
}

/// The benchmark boundary a queued win is credited to.
#[cfg(feature = "bench")]
const COMMITTED: &str = "verification.queued.committed";

/// Completions the server credited to a benchmark since `opened`.
///
/// # Panics
/// Panics when the two snapshots are not of one process, or a win was
/// credited that nobody saw admitted.
#[cfg(feature = "bench")]
fn credited(opened: &wyrd_benchmark::BenchmarkSnapshot) -> u64 {
    let interval = wyrd_benchmark::snapshot()
        .since(opened)
        .expect("one process");
    assert_eq!(interval.dropped, 0, "every win was seen admitted");
    interval
        .series
        .iter()
        .filter(|series| series.boundary == COMMITTED)
        .map(|series| series.count)
        .sum()
}

/// A benchmark credits a queued execution once, when its win commits. One
/// accepted and held at its commit past the end of a window earns that window
/// nothing and is credited when released, before its history is published. A
/// rolled-back commit and a completion that lost to a cancellation earn
/// nothing. A win whose reply is lost keeps its one credit when the claim
/// settles it again, and a win committed alone, without the group commit, is
/// credited too.
///
/// # Panics
/// Panics when any of these is credited early, twice, or not at all.
#[cfg(feature = "bench")]
#[tokio::test(flavor = "multi_thread")]
async fn a_benchmark_credits_each_committed_win_once() {
    wyrd_server::app::metrics::MetricsBackend::install(true)
        .expect("the benchmark backend installs first");
    let capture = StatementCapture::installed(&["verification.settle"]);
    let site = Site::start(agent_turn).await;
    let completed = async |execution| site.until(execution, |row| row.status == "completed").await;
    let opened = wyrd_benchmark::snapshot();

    let execution = site.submit_to(&site.assertion).await;
    let gate = site.hold().await;
    let worker = site.worker();
    let backend = site.held().await;
    assert_eq!(credited(&opened), 0, "accepted and judged, not committed");
    sqlx::query("SELECT pg_terminate_backend($1, 5000)")
        .bind(backend)
        .execute(&site.pool)
        .await
        .expect("the batch rolls back");
    site.held().await;
    assert_eq!(credited(&opened), 0, "a rollback earns nothing");
    worker.fault.interrupt();
    gate.rollback().await.expect("the retry commits");
    completed(execution).await;
    assert_eq!(credited(&opened), 1, "credited before it is published");
    worker.fault.resume();
    site.cleared(execution).await;

    let execution = site.submit_to(&site.assertion).await;
    let gate = site.hold().await;
    site.held().await;
    site.cancel(execution).await;
    gate.rollback().await.expect("the late success proceeds");
    worker.stop().await;
    assert_eq!(credited(&opened), 1, "a lost race earns nothing");

    let worker = site.worker();
    worker.crash.lose_next_completion_reply();
    let _ = capture.take_touching(&["complete_verifier_executions"]);
    let execution = site.submit_to(&site.assertion).await;
    completed(execution).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while capture
        .take_touching(&["complete_verifier_executions"])
        .is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the lost reply is never settled again"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!worker.crash.awaits_completion_reply(), "a reply was lost");
    worker.stop().await;
    assert_eq!(credited(&opened), 2, "the replay adds nothing");

    let worker = site.worker();
    worker.crash.crash_next_completion_flush();
    let execution = site.submit_to(&site.assertion).await;
    completed(execution).await;
    worker.stop().await;
    assert_eq!(credited(&opened), 3, "a win committed alone counts");
    site.server.shutdown().await.expect("the server stops");
}

/// Wins the group commit holds past the end of a benchmark window belong to
/// the window they commit in. Every one of them is outstanding for the whole
/// window that waits and earns it nothing; the next window is credited each
/// exactly once, and a window opened after the commits gains nothing when
/// their history is published later.
///
/// # Panics
/// Panics when the commits never share a transaction, or a win is credited
/// to another window, twice, or not at all.
#[cfg(feature = "bench")]
#[tokio::test(flavor = "multi_thread")]
async fn grouped_wins_are_credited_to_the_window_they_commit_in() {
    /// Enough to leave a queue behind every flusher, so some must share one.
    const WINS: u32 = 16;
    wyrd_server::app::metrics::MetricsBackend::install(true)
        .expect("the benchmark backend installs first");
    let site = Site::start(agent_turn).await;
    let gate = site.hold().await;
    let mut executions = Vec::new();
    for _ in 0..WINS {
        executions.push(site.submit_to(&site.assertion).await);
    }
    let worker = site.worker();
    for execution in &executions {
        site.until(*execution, |row| row.status == "running").await;
    }
    site.held().await;

    let waiting = wyrd_benchmark::snapshot();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let committing = wyrd_benchmark::snapshot();
    let held = committing.since(&waiting).expect("one process");
    assert!(
        held.series
            .iter()
            .all(|series| series.boundary != COMMITTED)
    );
    let outstanding = held.held.get(COMMITTED).copied().expect("held work");
    let whole = held.nanos * u64::from(WINS);
    assert!(
        outstanding.abs_diff(whole) < 1_000_000,
        "all {WINS} were outstanding for the whole window: {outstanding} of {whole} ns"
    );

    worker.fault.interrupt();
    gate.rollback().await.expect("the commits proceed");
    for execution in &executions {
        site.until(*execution, |row| row.status == "completed")
            .await;
    }
    let deadline = tokio::time::Instant::now() + WAIT;
    while credited(&committing) < u64::from(WINS) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a committed win is never credited"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let transactions: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT xmin::text) FROM wyrd.verification_queue")
            .fetch_one(&site.pool)
            .await
            .expect("the queue reads");
    assert!(
        transactions < i64::from(WINS),
        "{WINS} wins took {transactions} transactions, so none was grouped"
    );

    let committed = wyrd_benchmark::snapshot();
    worker.fault.resume();
    for execution in &executions {
        site.cleared(*execution).await;
    }
    worker.stop().await;
    assert_eq!(credited(&committing), u64::from(WINS), "each win once");
    assert_eq!(credited(&committed), 0, "publication earns nothing");
    site.server.shutdown().await.expect("the server stops");
}
