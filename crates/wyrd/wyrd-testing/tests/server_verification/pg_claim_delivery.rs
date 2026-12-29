//! What one queued claim owes between its result's receipt and its
//! settlement, over a bound server, its Scribe and the repository Postgres.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use vala_verify::EngineOutcome;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_server_verification::RuntimeLimits;
use wyrd_server_verification::runner::EngineScript;
use wyrd_spec::ids::ExecutionId;
use wyrd_testing::WyrdTestServer;

use crate::pg_verification_routes::{Fixture, enqueue, execution_id, user, visible_details};
use crate::pg_verification_runtime::{
    Harness, WAIT, status, unscored_report, wait_execution_in, wait_until,
};

/// The role the gateway deployment grants invoke on.
const MODEL_ROLE: &str = "claim_delivery_model";

/// Why the model says the judged answer passes.
const REASON: &str = "the answer is one";

/// The advisory lock a held settlement waits for.
const SETTLEMENT: i64 = 7_120_012;

/// A claim whose result is durable keeps its lease and its execution slot
/// until its settlement commits. While the one slot's settlement waits
/// before its write, the same token is renewed past the original lease and
/// another due execution stays unclaimed; once released, the first commits
/// one outcome and only then is the second claimed, each computing once.
///
/// A test-only statement trigger holds the group completion before it locks
/// a row, so renewal of that row still commits.
///
/// # Panics
/// Panics when the hold cannot be installed, the lease lapses or changes
/// hands, the waiting execution is claimed early, or an execution commits
/// more than one outcome.
#[tokio::test]
async fn a_held_settlement_keeps_its_lease_and_slot_until_it_commits() {
    let harness = Harness::start().await;
    harness.log_commits().await;
    for statement in [
        format!(
            "CREATE FUNCTION public.hold_settlement() RETURNS trigger LANGUAGE plpgsql \
             SECURITY DEFINER AS $$ BEGIN \
             IF current_query() LIKE '%complete_verifier_executions%' THEN \
             PERFORM pg_advisory_xact_lock({SETTLEMENT}); END IF; RETURN NULL; END $$"
        ),
        "CREATE TRIGGER hold_settlement BEFORE UPDATE ON wyrd.verification_queue \
         FOR EACH STATEMENT EXECUTE FUNCTION public.hold_settlement()"
            .to_owned(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&harness.assertion)
            .await
            .expect("the settlement hold installs");
    }
    let mut gate = harness.assertion.begin().await.expect("the gate opens");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(SETTLEMENT)
        .execute(&mut *gate)
        .await
        .expect("the gate holds settlement");
    let script = EngineScript::default();
    for _ in 0..2 {
        script.push(EngineOutcome::Completed(unscored_report()));
    }
    let (first, second) = (harness.submit().await, harness.submit().await);
    let lease = Duration::from_secs(3);
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_slots: 1,
            lease,
            ..Harness::limits()
        },
        &script,
    );

    harness.wait_advisory_waiter(SETTLEMENT).await;
    let selected = harness.state(first).await.terminal.expect("a selection");
    let (token, expiry) = harness.lease(first).await;
    assert!(token.is_some(), "the claim holds its lease");
    tokio::time::sleep(lease * 2).await;
    let (renewed, extended) = harness.lease(first).await;
    assert_eq!(renewed, token, "the same claim still holds the execution");
    assert!(extended > expiry, "its lease is renewed: {extended:?}");
    let row = |run| harness.seed.execution(run);
    let held = row(first).await.expect("execution reads");
    assert_eq!((held.status.as_str(), held.result_id), ("running", None));
    let waiting = row(second).await.expect("execution reads");
    assert_eq!((waiting.status.as_str(), waiting.attempts), ("pending", 0));
    assert_eq!(script.entered(), 1, "the slot is not reused");

    gate.rollback().await.expect("settlement resumes");
    for run in [first, second] {
        let row = harness.wait_execution(run, status("completed")).await;
        assert_eq!(row.attempts, 1, "{run} completes on its first attempt");
    }
    let published = harness.results(2).await;
    runtime.stop().await;
    assert_eq!(script.entered(), 2, "each execution computes once");
    let commits: Vec<(uuid::Uuid, String)> =
        sqlx::query_as("SELECT execution_id, status FROM public.queue_commits ORDER BY seq")
            .fetch_all(&harness.assertion)
            .await
            .expect("the commit log reads");
    let at = |run: ExecutionId, status: &str| {
        let at: Vec<usize> = (0..commits.len())
            .filter(|at| commits[*at] == (run.as_uuid(), status.to_owned()))
            .collect();
        at
    };
    let [settled] = at(first, "completed")[..] else {
        panic!("one committed outcome: {commits:?}");
    };
    assert_eq!(at(second, "completed").len(), 1, "{commits:?}");
    assert!(
        settled < at(second, "running")[0],
        "the waiting execution is claimed once the slot frees: {commits:?}"
    );
    assert_eq!(
        published[0],
        selected.result_id.as_uuid(),
        "the result selected before the settlement is the one published"
    );
}

/// A claim that loses its lease keeps its execution slot until the host work
/// it started ends. With one slot, another due execution stays unclaimed
/// while the lost claim's work runs, and completes once that work ends.
///
/// Another holder takes the first execution's token for an hour, so only the
/// second execution is ever due again.
///
/// # Panics
/// Panics when the waiting execution is claimed while the work runs or never
/// afterwards, or the lost claim changes its execution.
#[tokio::test]
async fn a_lost_lease_keeps_its_slot_until_started_host_work_ends() {
    let harness = Harness::start().await;
    let script = EngineScript::default();
    script.hold();
    script.hold_host_work();
    script.push(EngineOutcome::Completed(unscored_report()));
    script.push_unheld(EngineOutcome::Completed(unscored_report()));
    let lease = Duration::from_secs(3);
    let runtime = harness.spawn(
        &RuntimeLimits {
            execution_slots: 1,
            lease,
            ..Harness::limits()
        },
        &script,
    );
    let first = harness.submit().await;
    wait_until("the first claim", || script.entered() == 1).await;
    let second = harness.submit().await;
    sqlx::query(
        "UPDATE wyrd.verification_queue SET lease_token = gen_random_uuid(), \
         lease_expires_at = statement_timestamp() + INTERVAL '1 hour' WHERE execution_id = $1",
    )
    .bind(first.as_uuid())
    .execute(&harness.assertion)
    .await
    .expect("the token is taken");

    // Renewal ticks every sixth of a lease, so the loss is seen well before.
    tokio::time::sleep(lease).await;
    let row = |run| harness.seed.execution(run);
    let waiting = row(second).await.expect("execution reads");
    assert_eq!((waiting.status.as_str(), waiting.attempts), ("pending", 0));
    assert_eq!(script.entered(), 1, "the slot is not reused");

    script.release_host_work();
    let completed = harness.wait_execution(second, status("completed")).await;
    assert_eq!(completed.attempts, 1);
    let lost = row(first).await.expect("execution reads");
    assert_eq!((lost.status.as_str(), lost.result_id), ("running", None));
    runtime.stop().await;
}

/// An Agent judges a queued execution once, however often its result is
/// delivered. The real engine asks the model once and records the verdict;
/// the first claim's settlement never commits, so after its lease expires
/// another claim delivers the recorded selection. That claim asks the model
/// nothing, and the execution completes with the same identity, times and
/// detail, readable only then and retained once.
///
/// A test-only trigger fails every completion of the first attempt, and its
/// sequence counts them: a claim offers one only once its result is durable.
///
/// # Panics
/// Panics when the model is asked again, the redelivery changes the
/// selection or its retained rows, or the execution does not complete on
/// its second attempt.
#[tokio::test]
async fn a_redelivered_result_is_judged_once() {
    let model = MockServer::start().await;
    let verdict = json!({"outcome": "passed", "reason": REASON, "citations": []});
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-claim", "object": "chat.completion", "created": 1, "model": "gpt-4o",
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": verdict.to_string()}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&model)
        .await;
    let server = Box::pin(
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_gateway_provider_root_for_test(model.uri().parse().expect("model URL parses"))
            .start_bound(),
    )
    .await
    .expect("bound test server starts");
    server
        .deploy_gateway_model_for_test("gpt-4o", MODEL_ROLE)
        .await
        .expect("the judge model deploys");
    let fixture = Fixture::seed(&server).await;
    let judge = fixture
        .seed
        .verifier(
            "claim-delivery-judge",
            &json!({
                "inputs": {"answer": {"type": "json"}},
                "requirements": [{
                    "id": "answer-passes",
                    "statement": "The answer passes.",
                    "check": {
                        "kind": "agent",
                        "inputs": {"answer": "inputs.answer"},
                        "agent": {
                            "execution_route": {"kind": "wyrd_gateway", "deployment": "openai"},
                            "prompt": {
                                "provider": "openai",
                                "model": "gpt-4o",
                                "messages": [{"role": "user", "content": "Judge {{answer}}."}],
                                "response_format": "verdict",
                            },
                        },
                    },
                }],
            }),
        )
        .await
        .expect("the judge registers");
    let assertion = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    for statement in [
        "CREATE SEQUENCE public.failed_settlements",
        "CREATE FUNCTION public.fail_first_attempt() RETURNS trigger LANGUAGE plpgsql \
         SECURITY DEFINER AS $$ BEGIN PERFORM nextval('public.failed_settlements'); \
         RAISE EXCEPTION 'test-only settlement failure'; END $$",
        "CREATE TRIGGER fail_first_attempt BEFORE UPDATE ON wyrd.verification_queue \
         FOR EACH ROW WHEN (NEW.status = 'completed' AND NEW.attempts = 1) \
         EXECUTE FUNCTION public.fail_first_attempt()",
    ] {
        sqlx::query(statement)
            .execute(&assertion)
            .await
            .expect("the settlement fault installs");
    }
    let judgments = async || model.received_requests().await.expect("recorded").len();
    let retained = async || -> Vec<Vec<Option<String>>> {
        server.flush_bifrost().await.expect("results are retained");
        server
            .retained_records(
                fixture.seed.tenant(),
                "SELECT CAST(result_id AS VARCHAR), output \
                 FROM bifrost.verification.execution_history WHERE kind = 'output'"
                    .to_owned(),
            )
            .await
            .expect("the retained result reads")
    };
    let selection = async |run| {
        fixture
            .seed
            .execution_state(server.state(), run)
            .await
            .expect("the execution state reads")
            .and_then(|state| state.terminal)
            .expect("an outcome is selected")
    };

    let (_, jwt) = user(&server, "claim-delivery", &["editor", MODEL_ROLE]).await;
    let (code, accepted) = enqueue(
        &server,
        &jwt,
        &fixture.request(&judge, Value::from(1)),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{accepted}");
    let run = execution_id(&accepted);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !sqlx::query_scalar::<_, bool>("SELECT is_called FROM public.failed_settlements")
        .fetch_one(&assertion)
        .await
        .expect("the failure count reads")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first claim never offered its settlement"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(judgments().await, 1, "one initial judgment");
    let selected = selection(run).await;
    assert_eq!(
        retained().await,
        Vec::<Vec<Option<String>>>::new(),
        "a selected outcome nothing settled is not readable"
    );

    fixture
        .seed
        .expire_lease(run)
        .await
        .expect("the lease expires");
    let row = wait_execution_in(&fixture.seed, run, status("completed")).await;
    assert_eq!(row.attempts, 2, "another claim completes it");
    assert_eq!(judgments().await, 1, "no judgment on redelivery");
    assert_eq!(selection(run).await, selected, "the selection is unchanged");
    let delivered = retained().await;
    let [output] = delivered.as_slice() else {
        panic!("the result is retained once: {delivered:?}");
    };
    assert_eq!(output[0], Some(selected.result_id.to_string()));
    let output: Value =
        serde_json::from_str(output[1].as_deref().expect("an output")).expect("output JSON");
    assert_eq!(output["requirements"][0]["outcome"], "passed", "{output}");
    assert_eq!(row.result_id, Some(selected.result_id.as_uuid()));
    let details = visible_details(&server, &jwt, &run.to_string()).await;
    assert!(details.to_string().contains(REASON), "{details}");
    server.shutdown().await.expect("test server shuts down");
}
