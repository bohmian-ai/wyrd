//! Calls under process memory, disk, and CPU budgets.

use super::*;

/// An exhausted tenant ingress `reject` budget refuses a new standalone call
/// with the typed budget refusal before any candidate, fallback included,
/// dispatches, while a call admitted earlier completes and settles and a
/// nested call of already admitted verification work still runs; an
/// exhausted `allow_and_report` budget admits a new call.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn exhausted_resource_budget_refuses_new_calls_before_dispatch() {
    use wyrd_runtime::resources::Workload;

    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));

    dispatch.push(Step::Park(completed(100, 50)));
    let parked = tokio::spawn({
        let (state, caller, request) = (state.clone(), caller.clone(), call());
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered().await;
    exhaust_ingress(&fixture, &state, "reject").await;

    dispatch.push(Step::Return(failed(1, 1)));
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("a new call is refused");
    let WyrdError::ResourceBudgetExceeded { details, .. } = &refused else {
        panic!("a budget refusal, got {refused:?}");
    };
    assert_eq!(details["violations"][0]["resource"], "bifrost_ingress");
    assert_eq!(dispatch.seen(), ["dep-a"], "no candidate dispatched");

    dispatch.release(1);
    parked
        .await
        .expect("parked task joins")
        .expect("the admitted call completes");
    dispatch.push(Step::Return(completed(1, 1)));
    GatewayInvocation::new(&state)
        .nested(Workload::Verification)
        .invoke(&caller, call())
        .await
        .expect("dep-a's failure falls back to dep-b");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-a", "dep-b"],
        "admitted verification work still calls, fallback included"
    );
    drain_gateway(&state).await;

    exhaust_ingress(&fixture, &state, "allow_and_report").await;
    dispatch.push(Step::Return(completed(1, 1)));
    GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("a tracking budget admits");
    drain_gateway(&state).await;
}

/// Under the `Payload` capture policy a new call's record is Bifrost ingress
/// and its captured object a standalone object, so exhausted `reject` budgets
/// on both refuse it at admission naming both violations, before any
/// provider sees it; a call admitted before exhaustion still completes and
/// records both its call row and its captured object's inventory row.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_budgets_refuse_new_capturing_calls_and_keep_admitted_captures() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(state);
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));

    dispatch.push(Step::Park(media_completed(PAYLOAD_OBJECT_BYTES)));
    let parked = tokio::spawn({
        let (state, caller, request) = (state.clone(), caller.clone(), call());
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered().await;
    let rules = json!({
        "bifrost_ingress": {"period": "calendar_day_utc", "bytes": 10, "on_exhaustion": "reject"},
        "object_storage": {"bytes": 10, "on_exhaustion": "reject"},
    });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            tenant,
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;

    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("a new capturing call is refused");
    let WyrdError::ResourceBudgetExceeded { details, .. } = &refused else {
        panic!("a budget refusal, got {refused:?}");
    };
    let resources: Vec<_> = details["violations"]
        .as_array()
        .expect("violations")
        .iter()
        .map(|violation| violation["resource"].clone())
        .collect();
    assert_eq!(
        resources,
        [json!("bifrost_ingress"), json!("object_storage")]
    );
    assert_eq!(
        dispatch.seen(),
        ["dep-a"],
        "the refused call dispatched nothing"
    );

    dispatch.release(1);
    let admitted = parked
        .await
        .expect("parked task joins")
        .expect("the admitted call completes");
    drain_gateway(&state).await;
    captured(&scribe, admitted.call_id);
    let inventory = scribe
        .received()
        .iter()
        .filter(|frame| frame.table == wyrd_server_outbox::ScribeTable::Objects.fqn())
        .count();
    assert_eq!(
        inventory, 1,
        "the admitted call's captured object is inventoried"
    );
}

/// Critical process pressure pauses a standalone gateway call before any
/// quota or capture reservation: it waits as gateway work of its tenant, is
/// refused at its own deadline without dispatching, and runs once pressure
/// recovers.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, the paused call
/// dispatches or is not refused as expired, or the call does not run after
/// recovery.
#[tokio::test]
async fn critical_pressure_pauses_gateway_calls_until_recovery() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(
        workloads.sample(0).state,
        wyrd_runtime::resources::PressureState::Critical
    );

    let refused = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", None, Duration::from_millis(300)),
        )
        .await
        .expect_err("a call cannot start under critical pressure");
    assert!(
        matches!(refused, WyrdError::GatewayDeadlineExceeded { .. }),
        "{refused:?}"
    );
    assert!(
        dispatch.seen().is_empty(),
        "the paused call never dispatched"
    );

    overcommitted.set(0);
    workloads.sample(0);
    workloads.sample(0);
    dispatch.push(Step::Return(completed(1, 1)));
    GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the call runs once pressure recovers");
    assert_eq!(dispatch.seen(), ["dep-a"]);
}

/// A buffered answer's allocation, spare capacity included, counts against
/// the workload that made the call while it is held, and returns when it
/// drops: a standalone call's as gateway work, a nested Agent call's as the
/// initiating verification work, never both. A relayed answer's bytes stay
/// counted once while the HTTP consumer holds any clone or slice of them,
/// after the body itself is gone.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, a call fails, or the
/// answer's bytes are uncounted, counted against the wrong workload, counted
/// twice, released before the last delivered reference drops, or kept after
/// it does.
#[tokio::test]
async fn buffered_answers_count_against_the_calling_workload() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let bytes = |response: &GatewayCallResponse| match &response.body {
        ResponseBody::Json(answer) => answer.capacity() as u64,
        other => panic!("expected a buffered JSON answer: {other:?}"),
    };

    dispatch.push(Step::Return(completed(1, 1)));
    let standalone = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the standalone call completes");
    assert!(bytes(&standalone) > 0);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        bytes(&standalone)
    );
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);
    drop(standalone);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);

    dispatch.push(Step::Return(completed(1, 1)));
    let nested = GatewayInvocation::new(&state)
        .nested(Workload::Verification)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the nested call completes");
    assert_eq!(
        workloads.workload_bytes(Workload::Verification),
        bytes(&nested)
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    drop(nested);
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);

    dispatch.push(Step::Return(completed(1, 1)));
    let relayed = routes::chat_completions(
        State(state.clone()),
        Ok(wyrd_server_http::HttpCaller(caller.clone())),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(json!({"model": "dep-a/a", "messages": []}))),
    )
    .await;
    assert_eq!(relayed.status(), StatusCode::OK);
    let charged = workloads.workload_bytes(Workload::Gateway);
    assert!(
        charged > 0,
        "a relayed answer stays charged until its HTTP body is sent"
    );
    let delivered = axum::body::to_bytes(relayed.into_body(), usize::MAX)
        .await
        .expect("the JSON answer reads");
    serde_json::from_slice::<Value>(&delivered).expect("the delivered answer is JSON");
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        charged,
        "delivered bytes stay charged once after their body drops"
    );
    let slice = delivered.slice(1..);
    drop(delivered);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), charged);
    drop(slice);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);

    dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
    let media = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the media call completes");
    let sent = PAYLOAD_OBJECT_BYTES.len() as u64;
    assert_eq!(workloads.workload_bytes(Workload::Gateway), sent);
    let relayed = routes::relay(media.status, media.body, media.custody);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        sent,
        "a relayed media answer stays charged until its HTTP body is sent"
    );
    let delivered = axum::body::to_bytes(relayed.into_body(), usize::MAX)
        .await
        .expect("the media answer reads");
    assert_eq!(delivered.as_ref(), PAYLOAD_OBJECT_BYTES);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        sent,
        "delivered media stays charged once after its body drops"
    );
    let clone = delivered.clone();
    let slice = delivered.slice(..1);
    drop(delivered);
    drop(clone);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), sent);
    drop(slice);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
}

/// A buffered answer process memory cannot hold is refused once it is read:
/// the call fails with the capacity error, the answer is discarded uncharged,
/// and the next answer that fits is charged as usual.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, the refused call succeeds
/// or fails otherwise, its answer stays charged, or a later call that fits
/// is refused.
#[tokio::test]
async fn buffered_answer_memory_cannot_hold_is_refused_and_discarded() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone())
        .await
        .with_owners_for_test(|owners| {
            owners.resources = wyrd_runtime::resources::ProcessResources::new(
                std::num::NonZeroUsize::MIN,
                1 << 20,
                1 << 20,
            );
        });
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let memory = state.resources.memory().clone();

    let full = memory.charge_infallible(1 << 20);
    dispatch.push(Step::Return(completed(1, 1)));
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await;
    assert!(
        matches!(refused, Err(WyrdError::ServiceUnavailable { .. })),
        "an answer memory cannot hold is refused with the capacity error: {refused:?}"
    );
    assert_eq!(
        memory.used(),
        full.bytes(),
        "the refused answer holds no charge"
    );
    drop(full);

    dispatch.push(Step::Return(completed(1, 1)));
    let answered = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("an answer that fits is kept");
    assert!(memory.used() > 0, "the kept answer is charged");
    drop(answered);
    assert_eq!(memory.used(), 0);
}

/// A call's request body counts against its own workload while the call
/// runs: a nested Agent call's serialized body as verification work, and a
/// standalone call's HTTP body through the charge its ingress clock carries
/// from the body limit, counted once, as gateway work. Both return once the call settles.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, a call fails, or a body
/// is uncounted, double counted, counted against the wrong workload, or kept
/// after the call.
#[tokio::test]
async fn call_bodies_count_against_the_calling_workload_while_the_call_runs() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let held = Scripted::repeating(|| Step::Park(completed(100, 50)));
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let serialized = || {
        let mut call = request("dep-a/a", None, Duration::from_secs(10));
        call.body =
            wyrd_gateway::RequestJson::serialize(&json!({"model": "dep-a/a", "messages": []}))
                .expect("the body serializes");
        call
    };

    let nested = serialized();
    let body = nested
        .body
        .text()
        .expect("a serialized body keeps its text")
        .len() as u64;
    let running = tokio::spawn({
        let (state, caller) = (state.clone(), caller.clone());
        async move {
            GatewayInvocation::new(&state)
                .nested(Workload::Verification)
                .invoke(&caller, nested)
                .await
                .map(drop)
        }
    });
    held.entered().await;
    assert_eq!(
        workloads.workload_bytes(Workload::Verification),
        body,
        "the nested call's body is verification work"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    held.release(1);
    running
        .await
        .expect("joins")
        .expect("the nested call completes");
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);

    let custody = BodyCustody::new(state.resources.memory().charge_infallible(4096));
    let clock = IngressClock::authenticated(
        None,
        std::time::Instant::now(),
        Some(custody.clone()),
        tokio::time::Instant::now() + Duration::from_secs(30),
    );
    let running = tokio::spawn({
        let (state, caller) = (state.clone(), caller.clone());
        async move {
            GatewayInvocation::new(&state)
                .parsed(Some(clock), GatewayOperation::ChatCompletions)
                .invoke(&caller, serialized())
                .await
                .map(drop)
        }
    });
    held.entered().await;
    assert!(
        custody.take().is_none(),
        "the call took the HTTP body's charge"
    );
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        4096,
        "the HTTP body's charge is the call's, counted once"
    );
    held.release(1);
    running
        .await
        .expect("joins")
        .expect("the standalone call completes");
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    assert_eq!(
        state.resources.memory().used(),
        0,
        "no body bytes outlive the call"
    );
}

/// Sustained critical pressure cancels a running standalone call it selects:
/// the call
/// holding its request body is the largest gateway operation, its
/// cancellation ends the provider attempt, the caller sees the call refused
/// as unavailable, and every byte it held returns.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, pressure does not cancel
/// the running call, the call completes, or its bytes outlive it.
#[tokio::test]
async fn critical_pressure_cancels_a_running_gateway_call() {
    use wyrd_runtime::resources::{PressureState, Workload};
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let held = Scripted::repeating(|| Step::Park(completed(100, 50)));
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let mut call = request("dep-a/a", None, Duration::from_secs(30));
    call.body = wyrd_gateway::RequestJson::serialize(&json!({"model": "dep-a/a", "messages": []}))
        .expect("the body serializes");
    let running = tokio::spawn({
        let state = state.clone();
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, call)
                .await
                .map(drop)
        }
    });
    held.entered().await;
    assert!(workloads.workload_bytes(Workload::Gateway) > 0);

    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    // The first critical sample reclaims; the next cancels one victim.
    workloads.sample(0);
    let refused = running
        .await
        .expect("joins")
        .expect_err("pressure cancels the running call");
    assert!(
        matches!(refused, WyrdError::ServiceUnavailable { .. }),
        "{refused:?}"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    overcommitted.set(0);
}

/// A call's provider attempt is CPU work on the shared lanes: while other
/// work holds every lane the attempt queues and does not run, once a lane
/// frees it runs as the calling tenant's gateway work, and while it waits on
/// its provider it holds no lane.
///
/// # Panics
/// Panics when the attempt runs or never queues while every lane is held,
/// runs under another identity, holds a lane across its provider wait, or
/// the call does not complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_attempts_run_on_shared_cpu_lanes_and_wait_off_them() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let probe = Scripted::repeating(|| Step::Park(completed(10, 5)));
    let state = replica(&fixture, probe.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    warm(&state, [tenant]).await;
    let workloads = state.resources.workloads().clone();
    let bifrost = workloads.begin(Workload::Bifrost, None, None);
    let mut held = Vec::new();
    while workloads.lanes().free() > 0 {
        held.push(workloads.lanes().acquire(bifrost.context()).await);
    }
    let lanes = held.len();
    let waiting = workloads.lanes().waiting();

    let call = tokio::spawn({
        let state = state.clone();
        async move {
            GatewayInvocation::new(&state)
                .invoke(
                    &invoker(tenant, 1, [open_access()]),
                    request("dep-a/a", None, Duration::from_secs(30)),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while workloads.lanes().waiting() <= waiting {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call's CPU work queues for a held lane");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        probe.lanes().is_empty(),
        "no attempt runs while every lane is held"
    );

    held.clear();
    tokio::time::timeout(Duration::from_secs(10), probe.entered())
        .await
        .expect("the attempt runs once a lane frees");
    let context = probe.lanes()[0].expect("the attempt runs on a lane");
    assert_eq!(
        (context.workload, context.tenant),
        (Workload::Gateway, Some(tenant)),
        "the attempt runs as the calling tenant's gateway work"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while workloads.lanes().free() < lanes {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a provider wait holds no lane");

    probe.release(1);
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call settles")
        .expect("the call task")
        .expect("the call completes");
}

/// Serves one streaming chat answer whose headers go out at once and whose
/// `frames` follow, then end, only once the first returned [`Notify`]
/// fires; the second fires once they were written.
///
/// # Panics
///
/// Panics when the listener cannot bind, accept, read, or write.
async fn paced_upstream(frames: &'static str) -> (u16, Arc<Notify>, Arc<Notify>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (send, written) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (paced, wrote) = (Arc::clone(&send), Arc::clone(&written));
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let (mut request, mut buffer) = (Vec::new(), [0_u8; 4096]);
        loop {
            let read = socket.read(&mut buffer).await.expect("read");
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            .await
            .expect("write head");
        paced.notified().await;
        let body = format!("{:x}\r\n{frames}\r\n0\r\n\r\n", frames.len());
        socket
            .write_all(body.as_bytes())
            .await
            .expect("write frames");
        wrote.notify_one();
        let _ = socket.read(&mut buffer).await;
    });
    (port, send, written)
}

/// A relayed stream's frames are CPU work on the shared lanes: the relay
/// runs on its own task, yet while other work holds every lane the frames
/// the upstream sent wait for one, queued as the call's work, and are not
/// delivered; once a lane frees the stream is delivered through its
/// terminator.
///
/// # Panics
/// Panics when the stream does not open, a frame is relayed or never queues
/// while every lane is held, or the stream does not end after release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relayed_stream_frames_wait_for_a_shared_cpu_lane() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = wyrd_gateway::HttpProviderDispatch::new(
        skald_providers::EndpointPolicy::new(false),
        wyrd_gateway::BuiltinEndpoints::default(),
    )
    .expect("gateway dispatch builds");
    let state = replica(&fixture, dispatch).await;
    let lanes = state.resources.workloads().lanes().free();
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let (port, send, written) =
        paced_upstream("data: {\"id\":\"paced-marker\",\"choices\":[]}\n\ndata: [DONE]\n\n").await;
    GatewayAdministration::new(&state)
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("paced").expect("name"),
            serde_json::from_value(json!({
                "name": "paced",
                "adapter": {"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}},
                "auth": "none",
                "capabilities": ["chat_completions"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let mut request = request("paced/paced", None, Duration::from_secs(30));
    request.stream = true;
    let mut body = std::mem::take(&mut request.body).into_tree();
    body["stream"] = json!(true);
    request.body = body.into();
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        GatewayInvocation::new(&state).invoke(&invoker(tenant, 1, [open_access()]), request),
    )
    .await
    .expect("the stream opens on its headers")
    .expect("the stream opens");
    let ResponseBody::Events(mut events) = response.body else {
        panic!("event stream expected: {:?}", response.body);
    };

    let workloads = state.resources.workloads().clone();
    let bifrost = workloads.begin(Workload::Bifrost, None, None);
    let mut held = Vec::new();
    for _ in 0..lanes {
        held.push(workloads.lanes().acquire(bifrost.context()).await);
    }
    send.notify_one();
    tokio::time::timeout(Duration::from_secs(10), written.notified())
        .await
        .expect("the upstream sends its frames");
    tokio::time::timeout(Duration::from_secs(10), async {
        while workloads.lanes().waiting() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call's work queues for a held lane");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), events.recv())
            .await
            .is_err(),
        "no frame is relayed while every lane is held"
    );

    held.clear();
    let mut delivered = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = events.recv().await {
            delivered.extend_from_slice(&frame.expect("the stream terminates cleanly"));
        }
    })
    .await
    .expect("the stream ends once a lane frees");
    let delivered = String::from_utf8(delivered).expect("utf-8");
    assert!(
        delivered.contains("paced-marker") && delivered.ends_with("data: [DONE]\n\n"),
        "{delivered}"
    );
}
