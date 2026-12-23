//! Postgres-backed proofs of model calls made inside verification: adapter
//! compatibility, one budget across a lane wait and its call, and pressure
//! cancelling the execution a call belongs to.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::{AttemptResult, ProviderDispatch, ResponseBody};
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_gateway::pg_gateway_support::{
    Held, Scripted, Step, admin, assert_refused_before_admission, audit_decisions,
    capture_metadata, completed, configure, drain_gateway, failed, gateway_over, invoker, model,
    open_access, request, serving, usage, warm,
};
use wyrd_server_gateway::{GatewayAdministration, GatewayCallRequest, GatewayInvocation};
use wyrd_server_outbox::recording::RecordingScribe;
use wyrd_spec::gateway::ProviderDeployment;
use wyrd_spec::ids::ProviderDeploymentName;

use crate::VerificationState;
use crate::domain_state::test_support::test_state_over;

/// Builds one serving replica over `fixture` whose gateway engine uses
/// `dispatch` and whose records land in `scribe` when given. Verification and
/// its gateway share one ledger of four CPU lanes and 512 MiB limits.
///
/// # Panics
/// Panics when the replica's runtime pools cannot connect.
async fn replica(
    fixture: &PgFixture,
    dispatch: Arc<dyn ProviderDispatch>,
    scribe: Option<Arc<RecordingScribe>>,
) -> VerificationState {
    let (wyrd, vala) = fixture
        .fresh_runtime_handles()
        .await
        .expect("the replica's runtime pools connect");
    let state = test_state_over(
        Arc::new(ServerPostgres::from_parts(wyrd, vala)),
        gateway_over(dispatch, None),
        scribe.map(|scribe| scribe as _),
        wyrd_runtime::resources::ProcessResources::new(
            std::num::NonZeroUsize::new(4).expect("four lanes"),
            512 * 1024 * 1024,
            512 * 1024 * 1024,
        ),
    );
    serving(state.gateway_state().clone()).await;
    state
}

/// An Agent call through the in-process caller starts only on a deployment
/// whose adapter its Prompt provider is compatible with: an OpenAI Prompt is
/// refused on the Anthropic deployment before dispatch, yet the same Agent
/// call on an OpenAI-compatible deployment still falls back to that
/// Anthropic deployment by tenant policy, and a direct client's OpenAI call
/// to it keeps protocol translation.
///
/// # Panics
/// Panics when a setup step fails, the refusal differs, or a call is
/// dispatched to an unexpected deployment.
#[tokio::test]
async fn gateway_agent_calls_start_only_on_a_compatible_adapter() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone(), None).await;
    configure(
        state.gateway_state(),
        tenant,
        json!([]),
        json!([]),
        "allow_unpriced",
    )
    .await;
    let gateway = GatewayAdministration::new(state.gateway_state());
    let claude: ProviderDeployment = serde_json::from_value(json!({
        "name": "claude", "adapter": "anthropic", "auth": "none",
        "capabilities": ["chat_completions"],
    }))
    .expect("deployment decodes");
    gateway
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("claude").expect("name"),
            claude,
        )
        .await
        .expect("deployment stores");
    gateway
        .put_fallback(
            &admin(tenant),
            serde_json::from_value(
                json!({"rules": [{"scope": "global", "candidates": [model("claude/m")]}]}),
            )
            .expect("fallback decodes"),
        )
        .await
        .expect("fallback stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let agent = crate::ServerWyrdGatewayCaller::new(state.clone(), caller.clone());
    let native = skald_spec::ProviderRequest::OpenAiChatCompletion(
        serde_json::from_value(json!({"model": "m", "max_tokens": 4,
                "messages": [{"role": "user", "content": "hi"}]}))
        .expect("chat request"),
    );
    let chat = |requested: &str| skald_agent::WyrdGatewayCall {
        request: &native,
        model: model(requested),
        provider: skald_spec::ProviderName::OpenAi,
        timeout: Duration::from_secs(10),
    };
    // Dispatch answers in the caller's dialect, as a translating adapter does.
    let answer = || AttemptResult::Completed {
        body: ResponseBody::Json(
            serde_json::value::to_raw_value(&json!({
                "id": "chatcmpl-test", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}}]
            }))
            .expect("json")
            .into(),
        ),
        usage: usage(1, 1),
        capture: None,
    };

    let refused =
        skald_agent::WyrdGatewayCaller::call(&agent, chat("claude/m"), &CancellationToken::new())
            .await
            .expect_err("an OpenAI Prompt cannot start on an Anthropic deployment");
    match refused {
        skald_providers::ProviderError::RemoteProblem(problem) => {
            assert_eq!(problem.code, "WYRD_GATEWAY_400_INVALID_REQUEST");
        }
        other => panic!("unexpected refusal: {other:?}"),
    }
    assert!(dispatch.seen().is_empty(), "the refusal precedes dispatch");

    dispatch.push(Step::Return(failed(1, 0)));
    dispatch.push(Step::Return(answer()));
    skald_agent::WyrdGatewayCaller::call(&agent, chat("dep-a/a"), &CancellationToken::new())
        .await
        .expect("a compatible start falls back across adapters");
    assert_eq!(dispatch.seen(), ["dep-a", "claude"]);

    dispatch.push(Step::Return(answer()));
    GatewayInvocation::new(state.gateway_state())
        .invoke(
            &caller,
            GatewayCallRequest {
                body: json!({"model": "claude/m", "max_tokens": 4,
                    "messages": [{"role": "user", "content": "hi"}]})
                .into(),
                ..request("claude/m", None, Duration::from_secs(10))
            },
        )
        .await
        .expect("a direct client call keeps protocol translation");
    assert_eq!(dispatch.seen(), ["dep-a", "claude", "claude"]);
}

/// The chat call to `dep-a/a` sending `request` within `timeout`.
fn chat(
    request: &skald_spec::ProviderRequest,
    timeout: Duration,
) -> skald_agent::WyrdGatewayCall<'_> {
    skald_agent::WyrdGatewayCall {
        request,
        model: model("dep-a/a"),
        provider: skald_spec::ProviderName::OpenAi,
        timeout,
    }
}

/// A lane-bound Agent call spends one budget across its lane wait and its
/// gateway call. With the lane's only permit held, a short call times out
/// within its budget and nothing is dispatched. A call admitted after
/// waiting out half its budget reaches the provider with only the remainder
/// as its deadline, so a provider that never answers ends the call by the
/// original deadline rather than a full budget after admission. A cancelled
/// wait ends at once. A call admitted after a lane wait reaches the provider
/// with the deadline fixed before its lane wait. A bound that passes once
/// preparation and a capture slot are in hand refuses the
/// call before its ledger write, uncaptured, with its completed invoke
/// decisions still audited. No expiry
/// or cancellation keeps a permit, the gateway captures each expired call as
/// timed out, and the next call is answered.
///
/// # Panics
/// Panics when a setup step fails, a wait outlives its budget, a call is
/// dispatched while the lane is held or past its deadline, a dispatched
/// deadline is not the one fixed before the lane wait, a passed bound is
/// admitted, a permit is kept, an expired call is not captured, or a
/// cancelled call is not accounted as cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_wait_spends_the_agent_call_budget() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let scribe = Arc::new(RecordingScribe::default());
    let state = replica(&fixture, dispatch.clone(), Some(scribe.clone())).await;
    configure(
        state.gateway_state(),
        tenant,
        json!([]),
        json!([]),
        "allow_unpriced",
    )
    .await;
    capture_metadata(state.gateway_state(), tenant).await;
    let permits = Arc::new(Semaphore::new(1));
    let agent =
        crate::ServerWyrdGatewayCaller::new(state.clone(), invoker(tenant, 1, [open_access()]))
            .admitted("queued", Arc::clone(&permits));
    let native = Arc::new(skald_spec::ProviderRequest::OpenAiChatCompletion(
        serde_json::from_value(json!({"model": "a", "max_tokens": 4,
                "messages": [{"role": "user", "content": "hi"}]}))
        .expect("chat request"),
    ));
    let call = |timeout: Duration| {
        let (agent, native) = (agent.clone(), Arc::clone(&native));
        async move {
            skald_agent::WyrdGatewayCaller::call(
                &agent,
                chat(&native, timeout),
                &CancellationToken::new(),
            )
            .await
        }
    };

    let held = Arc::clone(&permits)
        .try_acquire_owned()
        .expect("the lane's only permit");
    let waited = tokio::time::Instant::now();
    let expired = tokio::time::timeout(Duration::from_secs(10), call(Duration::from_millis(300)))
        .await
        .expect("the lane wait ends")
        .expect_err("a call whose lane stays held times out");
    let waited = waited.elapsed();
    assert!(
        (Duration::from_millis(300)..Duration::from_secs(1)).contains(&waited),
        "the lane wait ends at the call's own budget, after {waited:?}"
    );
    assert!(
        matches!(expired, skald_providers::ProviderError::Timeout { .. }),
        "{expired:?}"
    );
    assert!(dispatch.seen().is_empty(), "nothing is dispatched");
    assert_eq!(permits.available_permits(), 0, "the wait took no permit");

    // The lane is still held, so the call waits; its cancelled token ends the
    // wait well inside its long budget.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let waited = tokio::time::Instant::now();
    let abandoned = skald_agent::WyrdGatewayCaller::call(
        &agent,
        chat(&native, Duration::from_secs(30)),
        &cancelled,
    )
    .await
    .expect_err("a cancelled lane wait ends the call");
    assert!(
        matches!(abandoned, skald_providers::ProviderError::Timeout { .. })
            && waited.elapsed() < Duration::from_secs(5),
        "{abandoned:?} after {:?}",
        waited.elapsed()
    );
    assert!(
        dispatch.seen().is_empty(),
        "a cancelled wait dispatches nothing"
    );
    assert_eq!(
        permits.available_permits(),
        0,
        "the cancelled wait took no permit"
    );

    // The lane opens halfway through the budget and the provider never
    // answers, so the call ends at the deadline fixed before its lane wait.
    let budget = Duration::from_secs(2);
    dispatch.push(Step::Hang);
    let started = tokio::time::Instant::now();
    let waiting = tokio::spawn(call(budget));
    // Elapsed time is the measured quantity: the call spends half its budget
    // waiting for the lane before it is dispatched.
    tokio::time::sleep(budget / 2).await;
    drop(held);
    let expired = waiting
        .await
        .expect("the call joins")
        .expect_err("a provider that never answers times out");
    let ended = started.elapsed();
    match expired {
        skald_providers::ProviderError::RemoteProblem(problem) => {
            assert_eq!(problem.code, "WYRD_GATEWAY_504_DEADLINE_EXCEEDED");
        }
        other => panic!("unexpected expiry: {other:?}"),
    }
    let deadlines = dispatch.deadlines();
    assert_eq!(dispatch.seen(), ["dep-a"]);
    assert!(
        (started + budget..=started + budget + budget / 8).contains(&deadlines[0]),
        "the provider's deadline is the one fixed before the lane wait, not the \
         remainder after admission"
    );
    assert!(
        ended < budget + budget / 4,
        "the call ended after {ended:?}"
    );
    assert_eq!(permits.available_permits(), 1, "the expiry kept no permit");
    drain_gateway(state.gateway_state()).await;
    let outcomes: Vec<Value> = scribe
        .calls()
        .into_iter()
        .map(|row| row["outcome"].clone())
        .collect();
    assert_eq!(
        outcomes,
        ["timed_out"],
        "GatewayInvocation accounts the expired call"
    );

    dispatch.push(Step::Return(AttemptResult::Completed {
        body: ResponseBody::Json(
            serde_json::value::to_raw_value(&json!({
                "id": "chatcmpl-test", "object": "chat.completion", "created": 0, "model": "a",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}}]
            }))
            .expect("json")
            .into(),
        ),
        usage: usage(1, 1),
        capture: None,
    }));
    call(Duration::from_secs(10))
        .await
        .expect("the next call is admitted and answered");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a"]);
    assert_eq!(permits.available_permits(), 1);
    drain_gateway(state.gateway_state()).await;

    // With the replica's snapshot and policy caches warm, preparation and an
    // open capture slot complete without waiting, so a bound that has already
    // passed reaches the check before the ledger write: the call is refused
    // there, never admitted, executed, or captured. The lane's nested calls
    // never read resource policies, so the policy cache is warmed here.
    warm(state.gateway_state(), [tenant]).await;
    let captured = scribe.calls().len();
    let decisions = audit_decisions(&scribe, tenant).len();
    let failure = GatewayInvocation::new(state.gateway_state())
        .bounded(tokio::time::Instant::now())
        .run(
            &invoker(tenant, 1, [open_access()]),
            request("dep-a/a", None, Duration::from_secs(10)),
            &CancellationToken::new(),
        )
        .await
        .expect_err("a call whose bound passed refuses");
    assert_refused_before_admission(&failure);
    drain_gateway(state.gateway_state()).await;
    assert_eq!(
        scribe.calls().len(),
        captured + 1,
        "a call refused before the ledger is recorded once, as a refusal"
    );
    assert_eq!(
        scribe.calls().last().map(|row| row["refused"].clone()),
        Some(json!(true))
    );
    assert_eq!(dispatch.seen().len(), 2, "nor dispatched");
    assert_eq!(
        audit_decisions(&scribe, tenant)[decisions..],
        [
            ("gateway.invoke".to_owned(), "allowed".to_owned()),
            ("gateway.invoke".to_owned(), "allowed".to_owned()),
        ],
        "its completed requested and fallback invoke decisions stay audited"
    );

    // A lane-bound call its caller cancels mid-attempt is accounted as
    // cancelled, not as the timeout its bound would have produced.
    dispatch.push(Step::Park(completed(1, 1)));
    let token = CancellationToken::new();
    let cancelling = {
        let (agent, native, token) = (agent.clone(), Arc::clone(&native), token.clone());
        tokio::spawn(async move {
            skald_agent::WyrdGatewayCaller::call(
                &agent,
                chat(&native, Duration::from_secs(30)),
                &token,
            )
            .await
        })
    };
    dispatch.entered.notified().await;
    token.cancel();
    cancelling
        .await
        .expect("the call joins")
        .expect_err("a cancelled call fails");
    dispatch.release.notify_one();
    assert_eq!(
        permits.available_permits(),
        1,
        "the cancelled call kept no permit"
    );
    drain_gateway(state.gateway_state()).await;
    let outcomes: Vec<Value> = scribe
        .calls()
        .into_iter()
        .map(|row| row["outcome"].clone())
        .collect();
    assert_eq!(
        outcomes.last(),
        Some(&json!("cancelled")),
        "caller cancellation stays distinct from expiry: {outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| *outcome == "timed_out")
            .count(),
        1,
        "the expired call stays timed out: {outcomes:?}"
    );
}

/// A model call made inside a verification execution joins the execution's
/// operation: the bytes it holds count as the execution's, and sustained
/// critical pressure cancels the execution as a whole, which ends the call,
/// rather than selecting the call on its own.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, the call's bytes count
/// as another operation's, pressure selects the call alone, or the call
/// outlives its execution's cancellation.
#[tokio::test]
async fn critical_pressure_cancels_the_execution_a_model_call_belongs_to() {
    use vala_verify::blocks::EngineError;
    use wyrd_runtime::resources::{PressureState, Workload};
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (entered, mut dispatched) = mpsc::unbounded_channel();
    let held = Arc::new(Held {
        entered,
        release: Semaphore::new(0),
    });
    let state = replica(&fixture, held.clone(), None).await;
    configure(
        state.gateway_state(),
        tenant,
        json!([]),
        json!([]),
        "allow_unpriced",
    )
    .await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let mut call = request("dep-a/a", None, Duration::from_secs(30));
    call.body = wyrd_gateway::RequestJson::serialize(&json!({"model": "dep-a/a", "messages": []}))
        .expect("the body serializes");
    let execution = tokio::spawn({
        let state = state.clone();
        async move {
            // The call runs as one block of the execution, as an Agent's does.
            let call = Box::pin(async {
                crate::hosted::blocks::cancellable(Box::pin(async {
                    GatewayInvocation::new(state.gateway_state())
                        .nested(Workload::Verification)
                        .invoke(&caller, call)
                        .await
                        .map(drop)
                        .map_err(|error| vala_verify::blocks::BlockError::Retryable {
                            reason: error.to_string(),
                        })
                }))
                .await
                .map_err(|error| EngineError::Busy(error.to_string()))
            });
            crate::hosted::blocks::as_one_operation(&state, tenant, None, call).await
        }
    });
    dispatched.recv().await.expect("the call dispatches");
    assert!(workloads.workload_bytes(Workload::Verification) > 0);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        0,
        "the call's bytes are the execution's, not gateway traffic"
    );

    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    // The first critical sample reclaims; the next cancels one victim.
    workloads.sample(0);
    let refused = execution
        .await
        .expect("joins")
        .expect_err("pressure cancels the execution");
    assert!(
        matches!(&refused, EngineError::Busy(reason) if reason.contains("cancelled the execution")),
        "the execution, not the call alone, was the victim: {refused:?}"
    );
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);
    overcommitted.set(0);
}
