//! Metrics, logs, and spans of gateway calls.

use super::*;

/// Integrated security and observability proof over a real provider adapter
/// and credential: the provider credential never appears in a response,
/// error, log, trace, metric, audit record, ledger entry, published Bifrost
/// batch, or public configuration response, even when the provider echoes
/// it in a refusal or under innocuous nested keys of a successful buffered or
/// streamed answer, whose caller bytes stay unchanged while selected capture
/// keeps the scrubbed content. An image encoding it as base64 in a value or
/// member name keeps its caller bytes but publishes no row or object, and a
/// non-JSON refusal holding it as plain base64 or a base64 `data:` URL relays
/// only its status and persists neither. Disabled capture keeps the operational traces
/// and still records metadata;
/// metrics use only closed labels and the active-calls gauge returns to zero;
/// one call's ingress, authorization, routing, admission, execution, attempt,
/// translation, accounting, and capture spans share its `gateway.call` span.
/// A stream settles to its terminal result: a completed stream succeeds, a
/// truncated one fails after output, in the ledger, metrics, and the closed
/// `outcome`, `failure_class`, and `error.code` fields of its call and attempt
/// spans. A dropped stream's cancellation is proven against a held upstream by
/// `adapter::tests::dropping_a_stream_aborts_the_upstream_request`, since a
/// finite mock body can end before the drop is observed.
///
/// # Panics
///
/// Panics when a fixture fails or a leak, label, gauge, correlation, capture,
/// or terminal-result assertion differs.
#[tokio::test]
async fn gateway_observations_are_bounded_correlated_and_secret_free() {
    use std::fmt::Write as _;
    const CANARY: &str = "sk-gateway-canary-5e1d";
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(FmtSpan::CLOSE)
            .finish(),
    );

    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"user": "echo"})))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": {
            "message": format!("Incorrect API key provided: {CANARY}"),
            "type": "invalid_request_error",
        }})))
        .with_priority(1)
        .mount(&upstream)
        .await;
    let echoing = |user: &str, template: ResponseTemplate| {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(json!({"user": user})))
            .respond_with(template)
            .with_priority(1)
    };
    echoing(
        "nested",
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "nested-marker", "object": "chat.completion", "choices": [],
            "system_fingerprint": {"note": format!("echo {CANARY}")},
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
        })),
    )
    .mount(&upstream)
    .await;
    let stream_frame = format!(
        "data: {{\"id\":\"stream-marker\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{CANARY}\"}}}}]}}\n\n"
    );
    echoing(
        "streamed",
        ResponseTemplate::new(200).set_body_raw(
            format!("{stream_frame}data: [DONE]\n\n"),
            "text/event-stream",
        ),
    )
    .mount(&upstream)
    .await;
    echoing(
        "truncated",
        ResponseTemplate::new(200).set_body_raw(stream_frame.clone(), "text/event-stream"),
    )
    .mount(&upstream)
    .await;
    let encoded = base64::engine::general_purpose::STANDARD.encode(CANARY);
    for (user, body) in [
        ("plain-refusal", encoded.clone()),
        ("url-refusal", format!("data:text/plain;base64,{encoded}")),
    ] {
        echoing(
            user,
            ResponseTemplate::new(401).set_body_raw(body, "text/plain"),
        )
        .mount(&upstream)
        .await;
    }
    let encoded_image = json!({"created": 1, "data": [{
        "b64_json": base64::engine::general_purpose::STANDARD.encode(format!("PNG{CANARY}PNG")),
        "revised_prompt": "encoded-marker",
    }]})
    .to_string();
    let keyed_image =
        json!({"created": 1, "data": [{encoded.as_str(): "keyed-marker"}]}).to_string();
    for (prompt, answer) in [("a cat", &encoded_image), ("a key", &keyed_image)] {
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(body_partial_json(json!({"prompt": prompt})))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(answer.clone(), "application/json"),
            )
            .mount(&upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", format!("Bearer {CANARY}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-1", "object": "chat.completion", "choices": [],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
        })))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), format!("{CANARY}\n")).expect("secret writes");
    let (state, scribe) = crate::state::test_support::attach_recording_scribe(
        test_state(&fixture).await.with_owners_for_test(|owners| {
            owners.gateway = Arc::new(crate::Gateway::new(
                crate::config::GatewayConfig {
                    endpoints: wyrd_gateway::BuiltinEndpoints::default(),
                    price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                    credential_bindings: std::collections::BTreeMap::from([(
                        wyrd_spec::ids::CredentialBindingName::new("canary-file").expect("binding"),
                        crate::config::GatewayCredentialBinding {
                            secret: wyrd_spec::security::SecretRef::File {
                                path: secret.path().display().to_string(),
                            },
                            assignment: wyrd_gateway::CredentialAssignment {
                                host: Some("127.0.0.1".to_owned()),
                                ..assigned(tenant, "deepseek")
                            },
                        },
                    )]),
                    secret_backends: std::collections::BTreeMap::new(),
                },
                GatewayEngine::new(
                    CredentialResolver::default(),
                    DeploymentHealth::default(),
                    wyrd_gateway::HttpProviderDispatch::new(
                        skald_providers::EndpointPolicy::new(false),
                        wyrd_gateway::BuiltinEndpoints::default(),
                    )
                    .expect("gateway dispatch builds"),
                ),
                None,
            ));
        }),
    );
    let state = serving(state).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("canary-key").expect("name"),
            serde_json::from_value(json!({
                "name": "canary-key", "provider": "deepseek",
                "source": {"environment": {"binding": "canary-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": {"bearer": {"credential": "canary-key"}},
                "capabilities": ["chat_completions", "images"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let caller = invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let call = |user: &str| GatewayCallRequest {
        operation: GatewayOperation::ChatCompletions,
        ingress: IngressDialect::OpenAi,
        model: model("deepseek/deepseek-chat"),
        fallback: None,
        body: json!({
            "model": "deepseek/deepseek-chat",
            "user": user,
            "messages": [{"role": "user", "content": "hi"}],
        })
        .into(),
        media: None,
        batch: None,
        deployment: None,
        stream: false,
        usage_bound: None,
        timeout: Duration::from_secs(10),
        subject: None,
        prompt_provider: None,
    };
    let invocation = GatewayInvocation::new(&state);

    let disabled = invocation
        .invoke(&caller, call("disabled"))
        .await
        .expect("disabled call completes");
    drain_gateway(&state).await;
    let disabled_traces = traces.text();
    for span in ["gateway.call", "gateway.attempt", "gateway.account"] {
        assert!(
            disabled_traces.contains(span),
            "Disabled capture keeps the {span} span: {disabled_traces}"
        );
    }
    assert!(
        disabled_traces.contains("gateway.capture"),
        "Disabled capture still records the call's metadata"
    );

    gateway
        .put_capture(
            &admin,
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([
                    GatewayPayloadField::Request,
                    GatewayPayloadField::Response,
                ]),
            },
        )
        .await
        .expect("payload policy stores");
    let answered = invocation
        .invoke(&caller, call("answered"))
        .await
        .expect("captured call completes");
    let echoed = invocation
        .invoke(&caller, call("echo"))
        .await
        .expect("a provider refusal is relayed");
    assert_eq!(echoed.status, 401);
    let nested = invocation
        .invoke(&caller, call("nested"))
        .await
        .expect("a nested echo answers");
    assert!(
        matches!(&nested.body, ResponseBody::Json(raw) if raw.get().contains(CANARY)),
        "the caller's successful answer is unchanged: {:?}",
        nested.body
    );
    let stream = |user: &str| {
        let mut request = call(user);
        request.stream = true;
        let mut body = std::mem::take(&mut request.body).into_tree();
        body["stream"] = json!(true);
        request.body = body.into();
        request
    };
    let mut streams = Vec::new();
    for user in ["streamed", "truncated"] {
        let response = invocation
            .invoke(&caller, stream(user))
            .await
            .expect("the stream opens");
        let ResponseBody::Events(mut events) = response.body else {
            panic!("event stream expected: {:?}", response.body);
        };
        while events.recv().await.is_some() {}
        drop(events);
        streams.push(response.call_id);
    }
    for (prompt, answer) in [("a cat", &encoded_image), ("a key", &keyed_image)] {
        let image = invocation
            .invoke(
                &caller,
                GatewayCallRequest {
                    operation: GatewayOperation::Images,
                    body: json!({"model": "deepseek/deepseek-chat", "prompt": prompt}).into(),
                    media: Some(wyrd_gateway::MediaRequest {
                        route: wyrd_gateway::OpenAiMediaRoute::ImageGenerations,
                        files: Vec::new(),
                    }),
                    ..call("image")
                },
            )
            .await
            .expect("an image encoding the credential answers");
        assert!(
            matches!(&image.body, ResponseBody::Json(raw) if raw.get() == answer.as_str()),
            "the caller's {prompt} image answer is unchanged: {:?}",
            image.body
        );
    }
    let mut encoded_refusals = String::new();
    for user in ["plain-refusal", "url-refusal"] {
        let refusal = invocation
            .invoke(&caller, call(user))
            .await
            .expect("a non-JSON refusal is relayed");
        assert_eq!(refusal.status, 401);
        let _ = write!(encoded_refusals, "{:?}", refusal.body);
    }
    assert!(
        encoded_refusals.contains("HTTP 401") && !encoded_refusals.contains(&encoded),
        "a non-JSON refusal encoding the credential relays only its status: {encoded_refusals}"
    );
    let refused = invocation
        .invoke(&invoker(tenant, 8, []), call("denied"))
        .await
        .expect_err("an unauthorized caller is refused");
    drain_gateway(&state).await;

    let published = scribe.published();
    for marker in [
        "Incorrect API key provided",
        "nested-marker",
        "stream-marker",
    ] {
        assert!(
            published.contains(marker),
            "the scrubbed {marker} content was published, so absence below is meaningful"
        );
    }
    let encoded_digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(format!("PNG{CANARY}PNG")))
    );
    let refusal_digest = format!("sha256:{}", hex::encode(Sha256::digest(CANARY)));
    assert!(
        !published.contains("encoded-marker")
            && !published.contains("keyed-marker")
            && !published.contains(&encoded)
            && !published.contains(&encoded_digest)
            && !published.contains(&refusal_digest),
        "an answer encoding the credential publishes no row or reference: {published}"
    );
    for digest in [&encoded_digest, &refusal_digest] {
        assert!(
            matches!(
                state
                    .storage
                    .get_object(&object_path(tenant, digest).expect("key derives"))
                    .await,
                Err(wyrd_storage::StorageError::ObjectNotFound { .. })
            ),
            "an answer encoding the credential stores no object {digest}"
        );
    }
    let audit: Vec<String> = scribe
        .audit_decisions()
        .iter()
        .filter(|decision| decision.tenant == tenant)
        .map(|decision| format!("{decision:?}"))
        .collect();
    assert!(!audit.is_empty(), "authorization decisions were audited");
    let configuration = serde_json::to_string(&(
        gateway.credentials(&admin).await.expect("credentials read"),
        gateway.deployments(&admin).await.expect("deployments read"),
        gateway.capture(&admin).await.expect("capture policy reads"),
    ))
    .expect("configuration serializes");
    let series = recorder
        .series
        .lock()
        .expect("series")
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let logs = traces.text();
    for (surface, text) in [
        (
            "responses other than the echoing answers",
            format!("{:?}{:?}{:?}", disabled.body, answered.body, echoed.body),
        ),
        ("errors", format!("{refused:?}{refused}")),
        ("logs and traces", logs.clone()),
        ("metrics", series.clone()),
        ("audit", audit.join("\n")),
        ("bifrost", published),
        ("configuration", configuration),
    ] {
        assert!(
            !text.contains(CANARY),
            "{surface} leak the credential: {text}"
        );
    }

    let allowed = [
        "class",
        "code",
        "currency",
        "direction",
        "operation",
        "outcome",
        "phase",
        "point",
        "result",
        "stream",
    ];
    let tenant_text = tenant.to_string();
    let call_text = answered.call_id.as_uuid().to_string();
    for line in series
        .lines()
        .filter(|line| line.starts_with("wyrd_gateway_"))
    {
        let labels = line
            .split_once('{')
            .map_or("", |(_, rest)| rest.trim_end_matches('}'));
        for label in labels.split(',').filter(|label| !label.is_empty()) {
            let (key, value) = label.split_once('=').expect("label pair");
            assert!(allowed.contains(&key), "unbounded label {key} in {line}");
            assert!(
                !value.contains(&tenant_text)
                    && !value.contains(&call_text)
                    && !value.contains("deepseek"),
                "tenant, call, or model value in {line}"
            );
        }
    }
    for name in [
        "wyrd_gateway_requests_total",
        "wyrd_gateway_attempts_total",
        "wyrd_gateway_time_to_first_byte_seconds",
        "wyrd_gateway_queue_delay_seconds",
        "wyrd_gateway_refusals_total",
        "wyrd_gateway_routing_total",
        "wyrd_gateway_tokens_total",
        "wyrd_gateway_capture_total",
    ] {
        assert!(series.contains(name), "{name} is recorded: {series}");
    }
    assert_eq!(recorder.gauge("wyrd_gateway_active_calls{}"), 0.0);

    let correlated = logs
        .lines()
        .filter(|line| line.contains(&format!("call_id={call_text}")))
        .collect::<Vec<_>>()
        .join("\n");
    for span in [
        "gateway.authorize",
        "gateway.route",
        "gateway.admit",
        "gateway.execute",
        "gateway.attempt",
        "gateway.translate",
        "gateway.account",
        "gateway.capture",
    ] {
        assert!(
            correlated.contains(span),
            "{span} is linked under the answered call's gateway.call span: {correlated}"
        );
    }

    // Close lines of `name` spans whose line contains `scope`.
    let closes = |scope: &str, name: &str| {
        logs.lines()
            .filter(|line| line.contains(scope) && line.contains(": close"))
            .filter(|line| {
                // The closing span is the last `name{fields}` group of the path.
                line.split_once("}: ")
                    .and_then(|(path, _)| path.rsplit("}:").next()?.split_once('{'))
                    .is_some_and(|(span, _)| span.rsplit([':', ' ']).next() == Some(name))
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let expected = [
        (answered.call_id, GatewayCallOutcome::Succeeded, None, None),
        (
            echoed.call_id,
            GatewayCallOutcome::Failed,
            Some("rejected"),
            Some("WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE"),
        ),
        (streams[0], GatewayCallOutcome::Succeeded, None, None),
        (
            streams[1],
            GatewayCallOutcome::Failed,
            Some("after_output"),
            Some("WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE"),
        ),
    ];
    for (call_id, outcome, class, code) in expected {
        let name = wyrd_gateway::outcome_name(outcome);
        let field = |key: &str, value: &str| format!("{key}={value:?}");
        let scope = format!("call_id={}", call_id.as_uuid());
        let attempt = closes(&scope, "gateway.attempt");
        let call = closes(&scope, "gateway.call");
        assert_eq!((attempt.len(), call.len()), (1, 1), "{logs}");
        assert!(attempt[0].contains(&field("outcome", name)), "{attempt:?}");
        assert_eq!(
            class.map(|class| attempt[0].contains(&field("failure_class", class))),
            class.map(|_| true),
            "{attempt:?}"
        );
        assert!(call[0].contains(&field("outcome", name)), "{call:?}");
        assert!(
            call[0].contains(&format!("request_id={}", caller.request_id)),
            "the call span carries the admitting request: {call:?}"
        );
        assert!(
            code.map_or(!call[0].contains("error.code"), |code| call[0]
                .contains(&field("error.code", code))),
            "{call:?}"
        );
        let row = captured(&scribe, call_id);
        assert_eq!(row["outcome"], json!(outcome), "{row}");
        assert!(
            series.contains(&format!(
                "wyrd_gateway_requests_total{{operation=chat_completions,outcome={name}}}"
            )),
            "{series}"
        );
    }
    let refused_call = closes("error.code=", "gateway.call")
        .iter()
        .any(|line| line.contains("outcome=\"failed\""));
    assert!(
        refused_call,
        "a refusal before execution records its failed outcome and code: {logs}"
    );
}

/// Every terminal call and attempt closes with classifiable span evidence:
/// refusals before execution (authorization, validation, routing, and drain)
/// close their `gateway.call` span with `failed` or, for drain,
/// `cancelled` plus the stable code; buffered and opened-stream calls that
/// time out or are cancelled in flight close both the call and the attempt
/// with that outcome and the stable code. A native stream whose provider
/// holds the connection open after `[DONE]` settles promptly as a success,
/// delivers no later byte, and records a matching captured row, request metric,
/// selected capture, and call and attempt spans.
///
/// # Panics
///
/// Panics when a fixture fails, a call returns the wrong result, or a close
/// line, captured row, metric, or capture differs from the terminal result.
#[tokio::test]
async fn gateway_terminal_spans_classify_every_call_and_attempt() {
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(FmtSpan::CLOSE)
            .finish(),
    );
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = wyrd_gateway::HttpProviderDispatch::new(
        skald_providers::EndpointPolicy::new(false),
        wyrd_gateway::BuiltinEndpoints::default(),
    )
    .expect("gateway dispatch builds");
    let (state, scribe) =
        crate::state::test_support::attach_recording_scribe(replica(&fixture, dispatch).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_capture(
            &admin,
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    // Deploys `<name>/<name>` against a provider that sends `frame` and holds.
    let held = |name: &'static str, frame: &'static str| {
        let gateway = &gateway;
        let admin = &admin;
        async move {
            let (port, upstream, received, _) = held_upstream(frame).await;
            gateway
                .put_deployment(
                    admin,
                    &ProviderDeploymentName::new(name).expect("name"),
                    serde_json::from_value(json!({
                        "name": name,
                        "adapter": {"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}},
                        "auth": "none",
                        "capabilities": ["chat_completions"],
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
            (upstream, received)
        }
    };
    let call = |name: &str, stream: bool| {
        let mut request = request(&format!("{name}/{name}"), None, Duration::from_secs(2));
        request.stream = stream;
        let mut body = std::mem::take(&mut request.body).into_tree();
        body["stream"] = json!(stream);
        request.body = body.into();
        request
    };
    let caller = |n: u128| invoker(tenant, n, [open_access()]);
    let invocation = GatewayInvocation::new(&state);
    let deadline = wyrd_gateway::outcome_error_code(GatewayCallOutcome::TimedOut);
    let unavailable = wyrd_gateway::outcome_error_code(GatewayCallOutcome::Cancelled);
    // (caller, call outcome, call code, attempt outcome when one ran)
    let mut expected = Vec::new();

    let (upstream, _) = held(
        "held-done",
        "data: {\"id\":\"held-marker\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\ndata: {\"id\":\"late-marker\"}\n\n",
    )
    .await;
    let done = caller(1);
    let response = invocation
        .invoke(&done, call("held-done", true))
        .await
        .expect("the held stream opens");
    let done_call = response.call_id;
    let ResponseBody::Events(mut events) = response.body else {
        panic!("event stream expected: {:?}", response.body);
    };
    let mut delivered = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(frame) = events.recv().await {
            delivered.extend_from_slice(&frame.expect("the stream terminates cleanly"));
        }
    })
    .await
    .expect("the stream settles at its terminator, before its deadline");
    let delivered = String::from_utf8(delivered).expect("utf-8");
    assert!(
        delivered.ends_with("data: [DONE]\n\n") && !delivered.contains("late-marker"),
        "{delivered}"
    );
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    expected.push((done, GatewayCallOutcome::Succeeded, None, Some(None)));

    let (upstream, _) = held("held-buffered-timeout", "data: {}\n\n").await;
    let timed_out = caller(2);
    let error = invocation
        .invoke(&timed_out, call("held-buffered-timeout", false))
        .await
        .expect_err("a held buffered call times out");
    assert!(
        matches!(error, WyrdError::GatewayDeadlineExceeded { .. }),
        "{error:?}"
    );
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    expected.push((
        timed_out,
        GatewayCallOutcome::TimedOut,
        deadline,
        Some(deadline),
    ));

    let (upstream, received) = held("held-buffered-cancel", "data: {}\n\n").await;
    let cancelled = caller(3);
    let token = CancellationToken::new();
    let cancelling = {
        let token = token.clone();
        tokio::spawn(async move {
            received.notified().await;
            token.cancel();
        })
    };
    let failure = invocation
        .run(&cancelled, call("held-buffered-cancel", false), &token)
        .await
        .expect_err("a cancelled buffered call fails");
    cancelling.await.expect("cancellation task");
    assert!(
        matches!(failure.error, WyrdError::ServiceUnavailable { .. }),
        "{:?}",
        failure.error
    );
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    expected.push((
        cancelled,
        GatewayCallOutcome::Cancelled,
        unavailable,
        Some(unavailable),
    ));

    for (n, name, outcome, code) in [
        (
            4,
            "held-stream-timeout",
            GatewayCallOutcome::TimedOut,
            deadline,
        ),
        (
            5,
            "held-stream-cancel",
            GatewayCallOutcome::Cancelled,
            unavailable,
        ),
    ] {
        let (upstream, _) = held(name, "data: {\"choices\":[]}\n\n").await;
        let stream_caller = caller(n);
        let token = CancellationToken::new();
        let response = invocation
            .run(&stream_caller, call(name, true), &token)
            .await
            .expect("the held stream opens");
        let ResponseBody::Events(mut events) = response.body else {
            panic!("event stream expected: {:?}", response.body);
        };
        events.recv().await.expect("first frame").expect("frame");
        if outcome == GatewayCallOutcome::Cancelled {
            token.cancel();
        }
        while events.recv().await.is_some() {}
        assert!(upstream.await.expect("upstream task"), "upstream closed");
        expected.push((stream_caller, outcome, code, Some(code)));
    }

    let unauthorized = invoker(tenant, 6, []);
    let error = invocation
        .invoke(
            &unauthorized,
            request("dep-a/a", None, Duration::from_secs(2)),
        )
        .await
        .expect_err("an unauthorized call is refused");
    expected.push((
        unauthorized,
        GatewayCallOutcome::Failed,
        Some(error.code()),
        None,
    ));
    let invalid = caller(7);
    let error = invocation
        .invoke(&invalid, request("dep-a/a", None, Duration::MAX))
        .await
        .expect_err("an out-of-range timeout is refused");
    assert!(
        matches!(error, WyrdError::GatewayInvalidRequest { .. }),
        "{error:?}"
    );
    expected.push((
        invalid,
        GatewayCallOutcome::Failed,
        Some(error.code()),
        None,
    ));
    let unroutable = caller(8);
    let mut pinned = request("dep-a/a", None, Duration::from_secs(2));
    pinned.deployment = Some(ProviderDeploymentName::new("missing").expect("name"));
    let error = invocation
        .invoke(&unroutable, pinned)
        .await
        .expect_err("a pin no deployment matches is refused");
    assert!(
        matches!(error, WyrdError::GatewayModelUnavailable { .. }),
        "{error:?}"
    );
    expected.push((
        unroutable,
        GatewayCallOutcome::Failed,
        Some(error.code()),
        None,
    ));

    drain_gateway(&state).await;
    let drained = caller(10);
    state.shutdown_token.cancel();
    let error = invocation
        .invoke(&drained, request("dep-a/a", None, Duration::from_secs(2)))
        .await
        .expect_err("a draining server refuses");
    expected.push((
        drained,
        GatewayCallOutcome::Cancelled,
        Some(error.code()),
        None,
    ));

    let logs = traces.text();
    let closes = |scope: &str, name: &str| {
        logs.lines()
            .filter(|line| line.contains(scope) && line.contains(": close"))
            .filter(|line| {
                line.split_once("}: ")
                    .and_then(|(path, _)| path.rsplit("}:").next()?.split_once('{'))
                    .is_some_and(|(span, _)| span.rsplit([':', ' ']).next() == Some(name))
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let field = |key: &str, value: &str| format!("{key}={value:?}");
    for (caller, outcome, code, attempt) in expected {
        let scope = format!("request_id={}", caller.request_id);
        let name = wyrd_gateway::outcome_name(outcome);
        let calls = closes(&scope, "gateway.call");
        assert_eq!(calls.len(), 1, "{scope}: {logs}");
        assert!(calls[0].contains(&field("outcome", name)), "{calls:?}");
        assert_eq!(
            calls[0].contains("error.code="),
            code.is_some(),
            "{calls:?}"
        );
        if let Some(code) = code {
            assert!(calls[0].contains(&field("error.code", code)), "{calls:?}");
        }
        let attempts = closes(&scope, "gateway.attempt");
        match attempt {
            None => assert!(attempts.is_empty(), "{attempts:?}"),
            Some(attempt_code) => {
                assert_eq!(attempts.len(), 1, "{scope}: {logs}");
                assert!(
                    attempts[0].contains(&field("outcome", name)),
                    "{attempts:?}"
                );
                assert_eq!(
                    attempt_code.map(|code| attempts[0].contains(&field("error.code", code))),
                    attempt_code.map(|_| true),
                    "{attempts:?}"
                );
            }
        }
    }

    let row = captured(&scribe, done_call);
    assert_eq!(row["outcome"], "succeeded", "{row}");
    let series = recorder
        .series
        .lock()
        .expect("series")
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        series
            .contains("wyrd_gateway_requests_total{operation=chat_completions,outcome=succeeded}"),
        "{series}"
    );
    let published = scribe.published();
    assert!(
        published.contains("held-marker") && !published.contains("late-marker"),
        "the capture holds exactly the delivered events"
    );
    drain_gateway(&state).await;
}
