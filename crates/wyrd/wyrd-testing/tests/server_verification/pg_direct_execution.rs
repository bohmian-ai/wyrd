//! Direct verification through the process's one verification engine, against
//! the bound server, its Scribe outbox, and the repository Postgres.
//!
//! Covers what a caller of `POST /v1/tenants/{tenantKey}/verification/execute`
//! relies on: the exact judgment and its retained detail, a warm request that
//! reads no database, one target read shared by concurrent cold requests,
//! refusals in a fixed order that leave no staging capacity taken, and an
//! answer that never waits for its own recording.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tracing::Instrument as _;
use wyrd_server_bifrost::config::ScribeRuntimeConfig;
use wyrd_spec::ids::CardUid;
use wyrd_testing::{StatementCapture, WyrdTestServer};

use crate::pg_citation_index::{CLAUSE, Desk, cited_policy, policy_pdf, register_artifact};
use crate::pg_verification_routes::{
    Fixture, answer_is_one, compacted, decisions, execute, exhaust_ingress, input_rows,
    run_decision, user, visible_details,
};

/// The ordered requirements `answer-is-one` reports for `answer`.
fn answered(answer: i64, outcome: &str, reason: &str) -> Value {
    json!([{
        "id": "answer-is-one",
        "statement": "The answer is one.",
        "outcome": outcome,
        "reason": reason,
        "actual": answer,
    }])
}

/// Direct execution judges the assertion Verifier's inline evidence and
/// returns the exact identities, ordered requirements and verdict under a
/// fresh execution ID: a matching answer passes and a different one fails.
/// The retained detail of each reads back by that ID as the same judgment
/// over the inputs sent. Nothing is enqueued and each request audits exactly
/// one allowed `verifier:run` decision.
///
/// It is also the warm direct-verify budget. On a bound server whose
/// notification listeners are connected, the first request reads the
/// caller's authority, the tenant's route key and the target; once a request
/// is served from those caches, the next one, captured through completion,
/// issues no PostgreSQL statement in authentication and route selection
/// (outside the handler span) or in execution (inside it). No request, cold or
/// warm, reads Bifrost, which the detail reads show the capture observes.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, the cold request's execution statements are not observed, the
/// caches do not warm within the bound, the measured request issues a
/// statement, or any verdict, identity, queue, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn direct_execution_judges_inline_without_enqueueing() {
    let capture = StatementCapture::installed(&["direct.request", "verification.handle"]);
    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (caller, jwt) = user(&server, "vx-writer", &["editor"]).await;

    // One request, its verdict and identities checked, with the statements it
    // issued split into authentication and route selection, then execution.
    let replies = RefCell::new(Vec::new());
    let routed_queries = Cell::new(0);
    let judge = async |answer: i64, verdict: &str, reason: &str| {
        let body = fixture.request(&fixture.assertion, json!(answer));
        capture.take();
        let _ = capture.take_submissions();
        let (status, response) = execute(&server, &jwt, body.to_string())
            .instrument(tracing::info_span!("direct.request"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body} -> {response}");
        assert_eq!(
            response["outcome"],
            json!({ "verdict": verdict, "requirements": answered(answer, verdict, reason) }),
            "{response}"
        );
        assert_eq!(response["verifier"]["uid"], fixture.assertion.to_string());
        assert_eq!(response["subject"]["uid"], fixture.service.to_string());
        routed_queries.set(routed_queries.get() + capture.take_submissions());
        replies.borrow_mut().push((body, response));
        let (execution, routing): (Vec<_>, Vec<_>) = capture
            .take()
            .into_iter()
            .partition(|(span, _)| span == "verification.handle");
        (routing, execution)
    };

    let (_, cold) = judge(1, "passed", "the comparison held").await;
    assert!(
        cold.iter()
            .any(|(_, sql)| sql.contains("wyrd.verification_target")),
        "the cold execution's target read is observed: {cold:?}"
    );
    // The listeners connect after the server binds; until they do, every
    // resolution reads Postgres. Warm until one request is served from memory.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (routing, execution) = judge(1, "passed", "the comparison held").await;
        if routing.is_empty() && execution.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the caches never warmed: {routing:?} {execution:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (routing, execution) = judge(2, "failed", "operator Equals returned false").await;
    assert!(
        routing.is_empty(),
        "warm authentication and route selection add no statement: {routing:?}"
    );
    assert!(
        execution.is_empty(),
        "warm direct execution issues no PostgreSQL statement: {execution:?}"
    );

    assert_eq!(routed_queries.get(), 0, "no request reads Bifrost");

    let replies = replies.into_inner();
    let executions: BTreeSet<_> = replies
        .iter()
        .map(|(_, reply)| reply["execution_id"].as_str().expect("an ID"))
        .collect();
    assert_eq!(executions.len(), replies.len(), "a fresh ID per request");
    server.flush_bifrost().await.expect("Scribe flushes");
    let _ = capture.take_submissions();
    for (request, reply) in [&replies[0], &replies[replies.len() - 1]] {
        let execution = reply["execution_id"].as_str().expect("an ID");
        let details = visible_details(&server, &jwt, execution)
            .instrument(tracing::info_span!("direct.request"))
            .await;
        assert_eq!(&compacted(&details), reply, "the reply is what is recorded");
        assert_eq!(
            details["outcome"]["requirements"][0]["check"],
            answer_is_one()["requirements"][0]["check"],
            "{details}"
        );
        assert_eq!(details["outcome"]["evidence"], request["inputs"]);
    }
    assert!(
        capture.take_submissions() > 0,
        "a Bifrost read inside a request is observed"
    );

    assert_eq!(
        decisions(&server, "verification.execute", caller).await,
        vec![run_decision("allowed"); replies.len()],
        "one decision per request"
    );
    assert_eq!(fixture.queued_before_sentinel(&server, &jwt).await, 0);
    server.shutdown().await.expect("test server shuts down");
}

/// Concurrent cold requests for one target share one target read, and every
/// one of them is answered from it: judged when the target resolves, and
/// refused as not found, with no second read, when it does not.
///
/// The Cards table is locked while the requests run, so none can be answered
/// from a cache another filled: each is still waiting when the lock is seen
/// to hold back exactly one target read.
///
/// # Panics
/// Panics when the server or seeding fails, a request finishes while the read
/// is held, more than one read is made, a request for the registered target
/// does not pass, or one for the unknown target is not refused as not found.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_cold_requests_share_one_target_read() {
    const CALLERS: usize = 8;
    let capture = StatementCapture::installed(&["verification.handle"]);
    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vx-herd", &["editor"]).await;
    let cold = fixture
        .seed
        .verifier("vr-herd", &answer_is_one())
        .await
        .expect("second Verifier registers");

    // Warm the caller and the listeners on another target, so the one read
    // left to make is the cold target's.
    let warm = fixture.request(&fixture.assertion, json!(1)).to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        capture.take();
        let (status, response) = execute(&server, &jwt, warm.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        if capture.take().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the caches never warmed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    // Every reply of the callers that waited on one held read of `verifier`.
    let herd = async |verifier: &CardUid| {
        capture.take();
        let mut cards = superuser.begin().await.expect("lock transaction opens");
        sqlx::query("LOCK TABLE wyrd.cards IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *cards)
            .await
            .expect("the Cards table locks");
        let body = fixture.request(verifier, json!(1)).to_string();
        let mut callers = Box::pin(futures_util::future::join_all(
            (0..CALLERS).map(|_| execute(&server, &jwt, body.clone())),
        ));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut callers)
                .await
                .is_err(),
            "the held read keeps every caller waiting"
        );
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock' AND query LIKE '%wyrd.verification_target(%'",
        )
        .fetch_one(&mut *cards)
        .await
        .expect("lock waiters read");
        assert_eq!(waiting, 1, "one read waits for every caller");
        cards.rollback().await.expect("the Cards table is released");
        let replies = callers.await;
        let statements = capture.take();
        assert!(
            matches!(&statements[..], [(_, sql)] if sql.contains("wyrd.verification_target")),
            "one target read serves every caller: {statements:?}"
        );
        replies
    };

    let mut executions = BTreeSet::new();
    for (status, response) in herd(&cold).await {
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["outcome"]["verdict"], "passed", "{response}");
        assert_eq!(response["verifier"]["uid"], cold.to_string());
        executions.insert(response["execution_id"].to_string());
    }
    assert_eq!(
        executions.len(),
        CALLERS,
        "each caller has its own execution"
    );

    let unknown = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a Card UID");
    for (status, problem) in herd(&unknown).await {
        assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
        assert_eq!(
            problem["code"], "WYRD_VERIFICATION_404_TARGET_NOT_FOUND",
            "{problem}"
        );
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Direct refusals come in one order and leave no staging capacity taken.
///
/// With the item share full, the ingress budget exhausted and every direct
/// slot held, an unauthorized caller is refused for its permission and an
/// authorized one for staging; freeing one resource at a time then surfaces
/// the ingress and the capacity refusal in turn. Staging is refused the same
/// way when one undelivered recording fills the byte share. After each
/// refusal, a timeout, and a client that disconnects while its accepted
/// execution waits for memory, the whole item share can be reserved again,
/// and only the requests that were answered ever recorded inputs.
///
/// # Panics
/// Panics when the server or seeding fails, a refusal differs or comes out of
/// order, capacity stays taken, or an unanswered request records inputs.
#[tokio::test(flavor = "multi_thread")]
async fn direct_refusals_come_in_order_and_release_their_capacity() {
    /// Outbox bytes whose reservable three quarters one large input fills.
    const OUTBOX_BYTES: usize = 1 << 20;
    let limits = wyrd_server_verification::hosted::HostedLimits {
        monty_min_workers: 0,
        verify_timeout: Duration::from_secs(2),
        ..wyrd_server_verification::hosted::HostedLimits::default()
    };
    let server = WyrdTestServer::builder()
        .with_verification_limits_for_test(limits)
        .with_scribe_outbox_capacity_for_test(ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY)
        .with_scribe_outbox_bytes_for_test(OUTBOX_BYTES)
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vx-order", &["editor"]).await;
    let (_, viewer) = user(&server, "vx-order-viewer", &["viewer"]).await;
    let body = fixture.request(&fixture.assertion, json!(1)).to_string();
    let code = fixture
        .seed
        .verifier(
            "vx-order-code",
            &json!({
                "inputs": { "answer": { "type": "json" } },
                "requirements": [{
                    "id": "code-answers",
                    "statement": "The code answers.",
                    "check": {
                        "kind": "code", "entrypoint": "check",
                        "inputs": { "answer": "inputs.answer" },
                        "source": { "inline": "def check(answer):\n    return {'outcome': 'passed', 'reason': 'answered', 'citations': []}" }
                    }
                }]
            }),
        )
        .await
        .expect("the code Verifier registers");
    let waiting = fixture.request(&code, json!(1)).to_string();
    server.flush_bifrost().await.expect("setup settles");

    let (taken, of) = wyrd_runtime::outbox::RESERVED_SHARE;
    let outbox = server.state().bifrost.scribe_outbox();
    let whole_share = || outbox.reserve(ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY * taken / of);
    let refused = async |jwt: &str, status: StatusCode, code: &str| {
        let (actual, problem) = execute(&server, jwt, body.clone()).await;
        assert_eq!(
            (actual, problem["code"].as_str()),
            (status, Some(code)),
            "{problem}"
        );
    };

    let share = whole_share().expect("the settled share is free");
    exhaust_ingress(&server, "reject").await;
    let slots = server
        .state()
        .verification
        .blocks()
        .expect("blocks are hosted")
        .hold_direct_executions_for_test();
    let forbidden = "WYRD_PERMISSION_403_DENIED_RBAC";
    refused(&viewer, StatusCode::FORBIDDEN, forbidden).await;
    let staging_full = "WYRD_VERIFICATION_429_STAGING_FULL";
    refused(&jwt, StatusCode::TOO_MANY_REQUESTS, staging_full).await;
    drop(share);
    let over_budget = "WYRD_USAGE_429_BUDGET_EXCEEDED";
    refused(&jwt, StatusCode::TOO_MANY_REQUESTS, over_budget).await;
    drop(whole_share().expect("the ingress refusal releases its slots"));
    exhaust_ingress(&server, "allow_and_report").await;
    let (status, problem) = execute(&server, &jwt, body.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{problem}");
    assert_eq!(
        problem["details"]["reason"], "direct_executions",
        "{problem}"
    );
    drop(whole_share().expect("the capacity refusal releases its slots"));
    drop(slots);

    // Critical memory pressure keeps the code check waiting inside the
    // accepted execution, past its reservation.
    let sandbox = std::sync::Arc::clone(
        server
            .state()
            .verification
            .blocks()
            .expect("blocks are hosted")
            .sandbox(),
    );
    let workloads = server.state().resources.workloads().clone();
    let pressure = sandbox.overcommit_for_test();
    workloads.sample(0);
    let (status, problem) = execute(&server, &jwt, waiting.clone()).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::GATEWAY_TIMEOUT,
            Some("WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT")
        ),
        "{problem}"
    );
    drop(whole_share().expect("the timeout releases its slots"));

    let uri = format!(
        "{}/v1/tenants/{}/verification/execute",
        server.base_url().expect("bound URL"),
        wyrd_testing::human_login::FIXTURE_TENANT_SLUG
    );
    let client = tokio::spawn(
        reqwest::Client::new()
            .post(uri)
            .header("x-wyrd-access-token", format!("Bearer {jwt}"))
            .header("content-type", "application/json")
            .body(waiting)
            .send(),
    );
    let sent = tokio::time::Instant::now();
    while whole_share().is_ok() {
        assert!(
            sent.elapsed() < limits.verify_timeout / 2,
            "the connected request never reserved"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    client.abort();
    let gone = tokio::time::Instant::now();
    while whole_share().is_err() {
        assert!(
            gone.elapsed() < limits.verify_timeout / 4,
            "the disconnected request kept its slots"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    pressure.set(0);
    workloads.sample(0);
    workloads.sample(0);

    // One undelivered recording holds the whole byte share.
    server
        .trip_bifrost_wal_disk_full_for_test()
        .expect("the WAL breaker is reachable");
    let large = fixture.request(
        &fixture.assertion,
        json!("x".repeat(OUTBOX_BYTES * taken / of)),
    );
    let (status, judged) = execute(&server, &jwt, large.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{status}");
    assert_eq!(judged["outcome"]["verdict"], "failed");
    exhaust_ingress(&server, "reject").await;
    refused(&jwt, StatusCode::TOO_MANY_REQUESTS, staging_full).await;
    exhaust_ingress(&server, "allow_and_report").await;
    server
        .clear_bifrost_wal_disk_full_injection_for_test()
        .expect("the WAL breaker is reachable");
    server.flush_bifrost().await.expect("the recording lands");
    drop(whole_share().expect("delivery releases the byte share"));

    let (status, judged) = execute(&server, &jwt, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    let answered = serde_json::from_value(judged["execution_id"].clone()).expect("an ID");
    assert_eq!(
        input_rows(&server, answered).await,
        (2, 1),
        "only the two answered requests recorded inputs"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Scoped direct verification and a scoped Oracle query return to their
/// callers while the recording they staged is still undelivered.
///
/// Every Scribe append acknowledgement on this server waits out a fixed WAL
/// sync hold, so the process outbox cannot deliver while it lasts. The
/// positive control stages a recording and observes it still pending after
/// half the hold. A direct verification then returns its `passed` verdict
/// with its own `verifier:run` decision pending, and a scoped Oracle count of
/// verification results answers before the result it staged is delivered,
/// all before the hold ends. Before release the outbox holds exactly the
/// verification's recording plus the query's own read decision. Once
/// delivery is released the outbox settles, both decisions are retained,
/// the query's read decision under its own request id, and the result is
/// counted.
///
/// # Panics
/// Panics when the hold control does not hold, either caller waits for
/// delivery or answers wrongly, the query stages no read decision, or the
/// released recording is not retained.
#[tokio::test(flavor = "multi_thread")]
async fn scoped_callers_finish_while_recording_is_held() {
    use wyrd_client::{Bifrost, WyrdClient, environment::Environment};
    use wyrd_spec::vala::api::BifrostQueryRequest;

    const HOLD: Duration = Duration::from_secs(3);
    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .with_wal_sync_delay(HOLD)
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (caller, jwt) = user(&server, "held-recording", &["editor"]).await;
    let outbox = server.state().bifrost.scribe_outbox();
    let settled = |within: Duration| outbox.settle(std::time::Instant::now() + within);
    assert_eq!(settled(Duration::from_secs(60)).await, 0, "setup settles");

    // Positive control: a staged recording is still pending halfway through
    // the hold, so the hold delays delivery rather than dropping it.
    let held = tokio::time::Instant::now();
    let (status, response) = execute(
        &server,
        &jwt,
        fixture.request(&fixture.assertion, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["outcome"]["verdict"], "passed", "{response}");
    assert!(
        held.elapsed() < HOLD,
        "the control verdict waited for delivery"
    );
    assert!(settled(HOLD / 2).await > 0, "the hold delays delivery");
    assert_eq!(
        settled(Duration::from_secs(60)).await,
        0,
        "the control settles"
    );

    let started = tokio::time::Instant::now();
    let (status, response) = execute(
        &server,
        &jwt,
        fixture.request(&fixture.assertion, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["outcome"]["verdict"], "passed", "{response}");
    let verification = outbox.pending();
    assert!(
        verification > 0,
        "the verdict returned before its recording"
    );

    let client = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", server.base_url().expect("bound URL")),
        ("WYRD_ACCESS_TOKEN", jwt.as_str()),
    ]))
    .expect("client");
    let request = BifrostQueryRequest {
        sql: "SELECT COUNT(*) AS n FROM bifrost.verification.executions".to_owned(),
        params: Vec::new(),
        deadline_ms: Some(30000),
        profile: false,
        row_limit: None,
    };
    let count = async || {
        let mut stream = Bifrost::query_only(&client)
            .query(&request)
            .await
            .expect("scoped query");
        let rows = stream
            .next_batch()
            .await
            .expect("batch")
            .expect("count row");
        let counted = rows
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("integer")
            .value(0);
        assert!(stream.next_batch().await.expect("terminal").is_none());
        (counted, stream.request_id().to_string())
    };
    let (before, query) = count().await;
    assert_eq!(
        outbox.pending(),
        verification + 1,
        "the query answered with its read decision staged and nothing delivered"
    );
    assert!(
        started.elapsed() < HOLD,
        "both callers finished inside the hold: {:?}",
        started.elapsed()
    );

    assert_eq!(settled(Duration::from_secs(60)).await, 0, "release settles");
    server.flush_bifrost().await.expect("flush");
    assert_eq!(count().await.0, before + 1, "the held result is retained");
    assert_eq!(
        server
            .bifrost_read_decision_for_request(server.data_tenant_id(), &query)
            .await
            .expect("read decision reads"),
        1,
        "the held query's read decision is retained"
    );
    assert_eq!(
        decisions(&server, "verification.execute", caller).await,
        vec![run_decision("allowed"); 2],
        "each verdict's decision is retained"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A warm direct verification that records its execution as history and a
/// published lifecycle returns before either is stored. It issues no
/// PostgreSQL or Bifrost statement, so it takes no lease, writes no checkpoint
/// and recovers nothing, and it queues nothing.
///
/// Every Scribe append acknowledgement waits out a WAL sync hold; a settle
/// that ends inside the hold with the recording still pending shows the hold
/// works, and the detail read at the end shows the capture observes Bifrost.
/// Once delivered, the stored rows are one input revision, one outcome
/// revision that follows it and one summary that selects the outcome, all
/// under one execution and one admission instant. Nothing goes to the older
/// tables, and the details read back are the reply.
///
/// # Panics
/// Panics when the caches never warm, the reply waits for delivery or issues a
/// statement, the hold does not delay delivery, or a stored row is missing,
/// repeated or disagrees with another or with the reply.
#[tokio::test(flavor = "current_thread")]
async fn a_held_history_never_delays_the_reply() {
    /// How long every WAL sync waits, far past any warm reply.
    const HOLD: Duration = Duration::from_secs(3);
    let capture = StatementCapture::installed(&["direct.request", "verification.handle"]);
    let server = WyrdTestServer::builder()
        .with_wal_sync_delay(HOLD)
        .start_bound()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    for table in ["execution_history", "executions"] {
        server
            .ensure_builtin_table_for_test(tenant, "verification", table)
            .await
            .expect("the history tables exist");
    }
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "held-history", &["editor"]).await;
    let outbox = server.state().bifrost.scribe_outbox();
    let settled = |within: Duration| outbox.settle(std::time::Instant::now() + within);
    let body = fixture.request(&fixture.assertion, json!(1));
    let judge = async || {
        let _ = (capture.take(), capture.take_submissions());
        let (status, reply) = execute(&server, &jwt, body.to_string())
            .instrument(tracing::info_span!("direct.request"))
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        (reply, capture.take(), capture.take_submissions())
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut cold = Vec::new();
    loop {
        let (_, statements, _) = judge().await;
        if statements.is_empty() {
            break;
        }
        cold = statements;
        assert!(
            tokio::time::Instant::now() < deadline,
            "the caches never warmed: {cold:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!cold.is_empty(), "the capture sees a cold request's reads");
    assert_eq!(settled(Duration::from_secs(60)).await, 0, "setup settles");

    let started = tokio::time::Instant::now();
    let (reply, statements, submissions) = judge().await;
    let answered = started.elapsed();
    assert!(outbox.pending() > 0, "the reply left before its recording");
    assert!(settled(HOLD / 2).await > 0, "the hold delays delivery");
    assert!(answered < HOLD / 2, "the reply took {answered:?}");
    assert_eq!(statements, [], "a warm request reads no database");
    assert_eq!(submissions, 0, "a warm request reads no Bifrost");
    assert_eq!(reply["outcome"]["verdict"], "passed", "{reply}");
    let pool = server.pg_fixture().superuser_pool().expect("a pool opens");
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue")
        .fetch_one(&pool)
        .await
        .expect("the queue reads");
    assert_eq!(queued, 0, "nothing is queued");

    assert_eq!(settled(Duration::from_secs(60)).await, 0, "it is delivered");
    server.flush_bifrost().await.expect("Scribe flushes");
    let execution = reply["execution_id"].as_str().expect("an ID");
    let stored = async |columns: &str, table: &str, order: &str| {
        let columns = columns
            .split(' ')
            .map(|column| format!("CAST({column} AS VARCHAR) AS {column}_text"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {columns} FROM bifrost.verification.{table} \
             WHERE execution_id = '{execution}' ORDER BY {order}"
        );
        let rows = server.retained_system_records(tenant, sql).await;
        rows.expect("the stored rows read")
    };
    let history = stored(
        "sequence digest predecessor_digest input_digest admission_at",
        "execution_history",
        "sequence",
    )
    .await;
    let [input, outcome] = &history[..] else {
        panic!("one input and one outcome: {history:?}");
    };
    let digest = &input[1];
    assert!(digest.is_some() && outcome[1].is_some() && *digest != outcome[1]);
    assert_eq!(input[0].as_deref(), Some("0"));
    assert_eq!(input[2..4], [None, None], "the input follows nothing");
    assert_eq!(outcome[0].as_deref(), Some("1"));
    assert_eq!(outcome[2..4], [digest.clone(), digest.clone()]);
    assert_eq!(input[4], outcome[4], "one admission instant");
    let summary = stored(
        "input_digest accepted_digest admission_at lifecycle_version accepted_revision origin \
         status verdict subject_card_uid verifier_card_uid binding_id",
        "executions",
        "lifecycle_version",
    )
    .await;
    let (service, verifier) = (fixture.service.to_string(), fixture.assertion.to_string());
    let told = |value: &str| Some(value.to_owned());
    assert_eq!(
        summary,
        [vec![
            digest.clone(),
            outcome[1].clone(),
            input[4].clone(),
            told("1"),
            told("1"),
            told("direct"),
            told("completed"),
            told("passed"),
            told(&service),
            told(&verifier),
            None,
        ]]
    );

    let _ = capture.take_submissions();
    let details = visible_details(&server, &jwt, execution)
        .instrument(tracing::info_span!("direct.request"))
        .await;
    assert_eq!(compacted(&details), reply, "the reply is what is recorded");
    assert_eq!(details["outcome"]["evidence"], body["inputs"]);
    assert!(capture.take_submissions() > 0, "a Bifrost read is observed");
    server.shutdown().await.expect("test server shuts down");
}

/// A direct execution whose recording cannot be delivered still answers, and
/// once delivery recovers, its declared inputs, its detail with the evidence
/// the engine added, and its summary are each recorded exactly once, each in
/// its own record: the caller's inputs never carry engine-added evidence, nor
/// the output the caller's inputs.
///
/// The Verifier's judge cites a page of a mounted Artifact, which the engine
/// adds to the execution's evidence beside the caller's `claim`. Delivery
/// fails on the Scribe WAL breaker while the caller is answered.
///
/// # Panics
/// Panics when the caller waits for or observes the failed delivery, or the
/// recording that lands is missing, repeated, misplaced, or differs from the
/// answer.
#[tokio::test(flavor = "multi_thread")]
async fn failed_delivery_never_reaches_the_caller_and_records_once() {
    let desk = Desk::start().await;
    let server = &desk.server;
    let policy = policy_pdf(&["Policy overview", &format!("{CLAUSE}: within 30 days")]);
    let artifact = register_artifact(&desk, &policy).await;
    let verifier = server
        .verification_fixture()
        .await
        .expect("verification fixture provisions")
        .verifier(
            "vx-attached-policy",
            &cited_policy(
                json!({"claim": {"type": "json"}}),
                json!({"artifact": {"card": artifact, "path": "policy.pdf"}}),
            ),
        )
        .await
        .expect("the Artifact Verifier registers");
    server.flush_bifrost().await.expect("setup settles");

    let claim = json!({"kind": "json", "value": "a refund"});
    server
        .trip_bifrost_wal_disk_full_for_test()
        .expect("the WAL breaker is reachable");
    let judged = desk.verify(&verifier, json!({"claim": claim})).await;
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    assert!(
        server.state().bifrost.scribe_outbox().pending() > 0,
        "the answer returned before its recording"
    );
    let execution = judged["execution_id"].as_str().expect("an ID");
    server
        .clear_bifrost_wal_disk_full_injection_for_test()
        .expect("the WAL breaker is reachable");
    server.flush_bifrost().await.expect("Scribe flushes");

    let details = visible_details(server, &desk.jwt, execution).await;
    assert_eq!(
        compacted(&details),
        judged,
        "the answer is what is recorded"
    );
    let attachment = json!({"kind": "artifact", "artifact": artifact, "path": "policy.pdf"});
    assert_eq!(
        details["outcome"]["evidence"],
        json!({"claim": claim, "attachment_0": attachment}),
        "{details}"
    );
    // The details merge both records, so each is also read as stored.
    let stored = async |column: &str, records: &str| {
        let rows = server
            .retained_records(
                server.data_tenant_id(),
                format!(
                    "SELECT {column} FROM bifrost.verification.{records} \
                     AND execution_id = '{execution}'"
                ),
            )
            .await
            .expect("recorded rows read");
        assert_eq!(rows.len(), 1, "one {column}");
        rows[0][0].clone().expect("a stored value")
    };
    let inputs = stored("inputs", "execution_history WHERE kind = 'input'").await;
    let inputs: Value = serde_json::from_str(&inputs).expect("inputs are JSON");
    assert_eq!(
        inputs,
        json!({"claim": claim}),
        "only the caller's declarations"
    );
    let output = stored("output", "execution_history WHERE kind = 'output'").await;
    let output: Value = serde_json::from_str(&output).expect("the output is JSON");
    assert_eq!(
        output["evidence"],
        json!({"attachment_0": attachment}),
        "only the evidence the engine added"
    );
    assert_eq!(
        stored("verdict", "executions WHERE result_id IS NOT NULL").await,
        "passed"
    );
}
