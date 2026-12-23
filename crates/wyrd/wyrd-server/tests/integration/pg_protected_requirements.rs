//! A public deployment talks to a separately isolated operator deployment.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_client::cards::Cards;
use wyrd_loader::{build_declaration_input, load};
use wyrd_runtime::Permission;
use wyrd_server::config::ProtectedVerifierConfig;
use wyrd_server::verification::hosted::HostedLimits;
use wyrd_spec::auth::{CardPermissionScope, PermissionScope};
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::TaskId;
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// Serve actual private responses, pausing halfway through each execution
/// response so the public server has to retain overlapping upstream bodies.
async fn buffered_upstream(
    root: Value,
    mut result: Value,
) -> (
    String,
    Arc<tokio::sync::Semaphore>,
    Arc<AtomicUsize>,
    Arc<tokio::sync::Semaphore>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use futures_util::{StreamExt as _, stream};

    result["_test_padding"] = json!("x".repeat(128 * 1024));
    let bytes = serde_json::to_vec(&result).expect("native response encodes");
    let first = Bytes::copy_from_slice(&bytes[..bytes.len() / 2]);
    let second = Bytes::copy_from_slice(&bytes[bytes.len() / 2..]);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let inspection_gate = Arc::new(tokio::sync::Semaphore::new(1));
    let inspection_started = Arc::new(AtomicUsize::new(0));
    let gate_for_route = Arc::clone(&gate);
    let started_for_route = Arc::clone(&started);
    let inspect_gate_for_route = Arc::clone(&inspection_gate);
    let inspect_started_for_route = Arc::clone(&inspection_started);
    let router = axum::Router::new()
        .route(
            "/v1/cards/by-uid/Verifier/{uid}",
            axum::routing::get(move || {
                let root = root.clone();
                let gate = Arc::clone(&inspect_gate_for_route);
                let started = Arc::clone(&inspect_started_for_route);
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    gate.acquire_owned()
                        .await
                        .expect("inspection gate")
                        .forget();
                    axum::Json(root)
                }
            }),
        )
        .route(
            "/v1/verification/execute",
            axum::routing::post(move || {
                let gate = Arc::clone(&gate_for_route);
                let started = Arc::clone(&started_for_route);
                let first = first.clone();
                let second = second.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let chunks =
                        stream::once(async move { Ok::<_, std::convert::Infallible>(first) })
                            .chain(stream::once(async move {
                                gate.acquire_owned().await.expect("response gate").forget();
                                Ok::<_, std::convert::Infallible>(second)
                            }));
                    axum::response::Response::builder()
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from_stream(chunks))
                        .expect("streaming response")
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("local listener");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    let task =
        tokio::spawn(async move { axum::serve(listener, router).await.expect("serve upstream") });
    (
        origin,
        gate,
        started,
        inspection_gate,
        inspection_started,
        task,
    )
}

/// Call the public HTTP surface without exposing the private deployment.
pub(super) async fn call(
    server: &WyrdTestServer,
    jwt: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("route responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 << 20)
        .await
        .expect("body reads");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        // Preserve non-JSON bodies for the disclosure assertions as well.
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, body)
}

/// A revoked source must hide the result just like an unknown execution.
async fn assert_result_hidden(server: &WyrdTestServer, jwt: &str, path: &str) {
    let missing = format!("/v1/protected/verifiers/results/{}", uuid::Uuid::now_v7());
    let (status, absent) = call(server, jwt, "GET", &missing, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{absent}");
    assert_eq!(absent["code"], "WYRD_REGISTRY_404_CARD_NOT_FOUND");
    let (status, denied) = call(server, jwt, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    for field in ["code", "detail", "details"] {
        assert_eq!(denied[field], absent[field], "{denied}");
    }
}

/// Register a Card through the native declaration and blob workflow.
pub(super) async fn register(
    server: &WyrdTestServer,
    jwt: &str,
    key: &str,
    card: Value,
) -> CardRef {
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method("POST")
                .uri("/v1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("idempotency-key", key)
                .body(Body::from(json!({"submissions":[card]}).to_string()))
                .expect("declaration request"),
        )
        .await
        .expect("declaration responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 << 20).await.expect("body");
    let result: Value = serde_json::from_slice(&bytes).expect("declaration JSON");
    assert!(status.is_success(), "{status}: {result}");
    serde_json::from_value(result["root"].clone()).expect("registered root")
}

/// Publish an actual code Artifact with stored bytes through the SDK.
pub(super) async fn register_artifact(server: &WyrdTestServer, jwt: &str) -> CardRef {
    let workspace = tempfile::tempdir().expect("artifact workspace");
    std::fs::write(
        workspace.path().join("check.py"),
        "def run():\n    return 'PRIVATE_ARTIFACT_c102'\n",
    )
    .expect("artifact source");
    std::fs::write(
        workspace.path().join("check.txt"),
        "PRIVATE_ARTIFACT_c102\n",
    )
    .expect("preview source");
    let card = workspace.path().join("artifact.yaml");
    std::fs::write(
        &card,
        "apiVersion: wyrd/v1\nkind: Artifact\nmetadata:\n  name: private-artifact\n  version: 1.0.0\nartifacts:\n  - relative_path: check.py\n    content_type: text/x-python\n  - relative_path: check.txt\n    content_type: text/plain\nspec:\n  artifact_kind: code\n",
    )
    .expect("artifact declaration");
    let input =
        build_declaration_input(load(&card).expect("artifact loads")).expect("artifact input");
    let client = super::pg_requirements::cards(server.base_url().expect("URL"), jwt);
    let cards = Cards::connect_with(&client).await.expect("artifact client");
    cards
        .declare(&input)
        .await
        .expect("artifact publishes")
        .root
}

/// Isolated service credentials are loaded from owner only files in production.
fn token_file(token: &str) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().expect("secret file created");
    file.write_all(token.as_bytes())
        .expect("secret file written");
    file
}

/// Exercise the shipped CLI when its binary is supplied by the test runner.
async fn check_protected_cli(
    binary: std::ffi::OsString,
    origin: String,
    token: String,
    verifier: CardRef,
    projection: Value,
) {
    tokio::task::spawn_blocking(move || {
        let home = tempfile::tempdir().expect("isolated CLI home");
        let selection = home.path().join("selection.json");
        std::fs::write(&selection, json!({"verifier":verifier}).to_string()).expect("selection");
        let run = |arguments: &[&std::ffi::OsStr]| {
            std::process::Command::new(&binary)
                .env_clear()
                .env("HOME", home.path())
                .env("WYRD_ACCESS_TOKEN", &token)
                .args(arguments)
                .output()
                .expect("CLI runs")
        };
        let id = projection["execution_id"].as_str().expect("execution ID");
        let result = run(&[
            "protected".as_ref(),
            "result".as_ref(),
            id.as_ref(),
            "--server".as_ref(),
            origin.as_ref(),
        ]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let response: Value = serde_json::from_slice(&result.stdout).expect("CLI projection");
        assert_eq!(response, projection);
        let denied = run(&[
            "protected".as_ref(),
            "inspect".as_ref(),
            selection.as_os_str(),
            "--server".as_ref(),
            origin.as_ref(),
        ]);
        assert!(!denied.status.success(), "customer cannot inspect");
        assert!(!String::from_utf8_lossy(&denied.stdout).contains("PRIVATE_"));
        assert!(!String::from_utf8_lossy(&denied.stderr).contains("PRIVATE_"));
    })
    .await
    .expect("CLI check completes");
}

/// Run a first-party SDK fixture against the live public deployment when its
/// runtime is supplied. Credentials travel over stdin and never appear in args.
async fn check_protected_sdk(payload: Value) {
    tokio::task::spawn_blocking(move || {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let home = tempfile::tempdir().expect("isolated SDK home");
        for (variable, fixture) in [
            (
                "WYRD_PROTECTED_PYTHON",
                "sdks/wyrd-sdk-python/tests/fixtures/protected_disclosure.py",
            ),
            (
                "WYRD_PROTECTED_NODE",
                "sdks/wyrd-sdk-ts/wyrd/tests/fixtures/protected-disclosure.ts",
            ),
        ] {
            let Some(runtime) = std::env::var_os(variable) else {
                continue;
            };
            let mut command = std::process::Command::new(runtime);
            command
                .arg(root.join(fixture))
                .env_clear()
                .env("HOME", home.path())
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            if let Some(path) = std::env::var_os("WYRD_PROTECTED_PYTHONPATH") {
                command.env("PYTHONPATH", path);
            }
            let mut child = command.spawn().expect("SDK runtime starts");
            child
                .stdin
                .take()
                .expect("SDK stdin")
                .write_all(payload.to_string().as_bytes())
                .expect("SDK fixture receives input");
            let output = child.wait_with_output().expect("SDK fixture completes");
            assert!(
                output.status.success(),
                "{variable} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    })
    .await
    .expect("SDK checks complete");
}

/// Wildcard tenant authority cannot publish or inspect an operator definition.
/// Provider output and statements never enter the public projection.
#[tokio::test(flavor = "current_thread")]
async fn isolated_definitions_require_operator_authority_and_project_only_approved_fields() {
    const MARKER: &str = "PRIVATE_SENTINEL_7f3d";
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"chatcmpl-protected", "object":"chat.completion", "created":1, "model":"gpt-4o",
            "choices":[{"index":0, "finish_reason":"stop", "message":{
                "role":"assistant", "content":"PRIVATE_MODEL_b182"
            }}],
            "usage":{"prompt_tokens":1, "completion_tokens":1, "total_tokens":2}
        })))
        .mount(&model)
        .await;
    let private = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .with_gateway_provider_root_for_test(model.uri().parse().expect("model URL"))
        .with_verification_limits_for_test(HostedLimits {
            monty_min_workers: 0,
            code_timeout: Duration::from_secs(60),
            verify_timeout: Duration::from_secs(240),
            ..HostedLimits::default()
        })
        .start_bound()
        .await
        .expect("private server starts");
    private
        .deploy_gateway_model_for_test("gpt-4o", "private_model")
        .await
        .expect("private model deployed");
    let Bootstrap::User { jwt: run_token, .. } = private
        .bootstrap_user("private-runner", &["editor", "private_model"])
        .await
        .expect("runner")
    else {
        panic!("user")
    };
    let Bootstrap::User {
        jwt: inspect_token, ..
    } = private
        .bootstrap_user("private-inspector", &["editor"])
        .await
        .expect("inspector")
    else {
        panic!("user")
    };
    let seed = private
        .verification_fixture()
        .await
        .expect("private fixture");
    let (private_subject, _) = seed
        .service("private-subject")
        .await
        .expect("private subject");
    let private_prompt = register(&private, &run_token, "private-prompt", json!({
        "apiVersion":"wyrd/v1", "kind":"Prompt", "metadata":{"name":"private-prompt", "version":"1.0.0"},
        "spec":{"provider":"openai", "model":"gpt-4o", "messages":[{"role":"user", "content":"PRIVATE_PROMPT_a381"}]}
    })).await;
    let private_artifact = register_artifact(&private, &run_token).await;
    let private_agent = register(&private, &run_token, "private-agent", json!({
        "apiVersion":"wyrd/v1", "kind":"Agent", "metadata":{"name":"private-agent", "version":"1.0.0"},
        "spec":{"execution_route":{"kind":"wyrd_gateway", "deployment":"openai"}, "prompt":private_prompt}
    })).await;
    let private_verifier = seed.verifier("private-verifier", &json!({
        "limits": {"concurrency": 1},
        "inputs": {"answer": {"type":"json"}, "enabled": {"type":"json"}, "items": {"type":"json"},
            "fault": {"type":"json"}},
        "steps": [
            {"id":"branch", "when":{"path":"inputs.enabled", "operator":"equals", "expected":true},
             "action":{"kind":"code", "entrypoint":"run", "inputs":{"value":"inputs.answer"},
                "source":{"inline":"def run(value):\n    return {\"marker\": \"PRIVATE_CODE_9be2\", \"value\": value}\n"}},
             "requirements":[{"id":"branch-check", "statement":"The customer branch is valid.",
                "check":{"kind":"assert", "path":"steps.branch.output.value", "operator":"is_not_null"}}]},
            {"id":"fan", "foreach":{"items":"inputs.items", "max_items":4},
             "action":{"kind":"code", "entrypoint":"run", "inputs":{"value":"item"},
                "source":{"inline":"def run(value):\n    return value\n"}},
             "requirements":[{"id":"fan-check", "statement":MARKER,
                "check":{"kind":"assert", "path":"steps.fan.output", "operator":"is_not_null"}}]},
            {"id":"skipped", "when":{"path":"inputs.enabled", "operator":"equals", "expected":false},
             "action":{"kind":"code", "entrypoint":"run", "inputs":{"value":"inputs.answer"},
                "source":{"inline":"def run(value):\n    return value\n"}},
             "requirements":[{"id":"skip-check", "statement":MARKER,
                "check":{"kind":"assert", "path":"steps.skipped.output", "operator":"is_not_null"}}]},
            {"id":"repeated", "foreach":{"items":"inputs.items", "max_items":4},
             "repeat":{"max_iterations":2, "until":{"path":"iteration.index", "operator":"greater_than_or_equals", "expected":1}},
             "action":{"kind":"code", "entrypoint":"run", "inputs":{"value":"item"},
                "source":{"inline":"def run(value):\n    return value\n"}},
             "requirements":[{"id":"repeat-check", "statement":MARKER,
                "check":{"kind":"assert", "path":"steps.repeated.output", "operator":"is_not_null"}}]},
            {"id":"failing", "when":{"path":"inputs.fault", "operator":"equals", "expected":true},
             "action":{"kind":"code", "entrypoint":"run",
                "source":{"inline":"def run():\n    raise ValueError('fixture failure')\n"}}},
            {"id":"retrying", "when":{"path":"inputs.fault", "operator":"equals", "expected":true},
             "retries":1, "action":{"kind":"code", "entrypoint":"run",
                "source":{"inline":"# retry-fixture\ndef run():\n    return 1\n"}}},
            {"id":"after-failing", "depends_on":{"any_succeeded":["failing"]},
             "action":{"kind":"code", "entrypoint":"run",
                "source":{"inline":"def run():\n    return 1\n"}},
             "requirements":[{"id":"after-failing-check", "statement":MARKER,
                "check":{"kind":"assert", "path":"steps.failing.output", "operator":"is_not_null"}}]},
            {"id":"timed", "when":{"path":"inputs.fault", "operator":"equals", "expected":true},
             "timeout_seconds":1,
             "action":{"kind":"code", "entrypoint":"run",
                "source":{"inline":"def run():\n    while True:\n        pass\n"}}},
            {"id":"after-timed", "depends_on":{"any_succeeded":["timed"]},
             "action":{"kind":"code", "entrypoint":"run",
                "source":{"inline":"def run():\n    return 1\n"}},
             "requirements":[{"id":"after-timed-check", "statement":MARKER,
                "check":{"kind":"assert", "path":"steps.timed.output", "operator":"is_not_null"}}]},
            {"id":"agent", "when":{"path":"inputs.enabled", "operator":"equals", "expected":false},
             "action":{"kind":"agent", "agent":private_agent},
             "requirements":[{"id":"agent-check", "statement":"The private agent answered.",
                "check":{"kind":"assert", "path":"steps.agent.output", "operator":"equals", "expected":"PRIVATE_MODEL_b182"}}]},
            {"id":"artifact", "when":{"path":"inputs.enabled", "operator":"equals", "expected":false},
             "action":{"kind":"code", "entrypoint":"run", "source":{"artifact":{"card":private_artifact, "path":"check.py"}}},
             "requirements":[{"id":"artifact-check", "statement":"The private artifact ran.",
                "check":{"kind":"assert", "path":"steps.artifact.output", "operator":"equals", "expected":"PRIVATE_ARTIFACT_c102"}}]}
        ],
        "requirements": [{"id":"private-check", "statement":MARKER,
            "check":{"kind":"assert", "path":"inputs.answer", "operator":"equals", "expected":MARKER}},
            {"id":"echo-check", "statement":MARKER,
            "check":{"kind":"code", "entrypoint":"check", "inputs":{"answer":"inputs.answer"},
                "source":{"inline":"def check(answer):\n    return {\"outcome\": \"passed\", \"reason\": answer, \"citations\": []}\n"}}}]
    })).await.expect("private verifier");
    // The private deployment also supports native queued execution. Cancel
    // while its protected fixture is held at admission and require a terminal
    // status with no synthetic result.
    {
        let held = private
            .state()
            .verification
            .blocks()
            .expect("private blocks are hosted")
            .sandbox()
            .hold_admission_for_test();
        let (status, queued) = call(
            &private,
            &run_token,
            "POST",
            "/v1/verification/enqueue",
            json!({
                "verifier_card_uid": private_verifier,
                "card_uid": private_subject,
                "inputs": {
                    "answer": {"kind":"json", "value":MARKER},
                    "enabled": {"kind":"json", "value":true},
                    "items": {"kind":"json", "value":[1,1]},
                    "fault": {"kind":"json", "value":false}
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
        let id = queued["execution_id"]
            .as_str()
            .expect("queued execution ID");
        private
            .wait_for_hosted_waiters(1, Duration::from_secs(30))
            .await
            .expect("queued fixture reaches admission");
        let (status, cancelled) = call(
            &private,
            &run_token,
            "POST",
            &format!("/v1/verification/executions/{id}/cancel"),
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        private
            .wait_for_hosted_waiters(0, Duration::from_secs(30))
            .await
            .expect("cancelled fixture leaves admission");
        drop(held);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (status, execution) = call(
                &private,
                &run_token,
                "GET",
                &format!("/v1/verification/executions/{id}"),
                Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{execution}");
            if execution["status"] == "cancelled" {
                assert!(execution["result"].is_null(), "{execution}");
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{execution}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let decision_spec = |check: Value, decide: Value| {
        json!({
            "inputs":{"answer":{"type":"json"}, "items":{"type":"json"}},
            "requirements":[
                {"id":"decision", "statement":"The customer branch is valid.", "check":check},
                {"id":"unknown", "statement":MARKER,
                 "check":{"kind":"assert", "each":"inputs.items[*].missing", "operator":"is_null"}}
            ],
            "decide":decide
        })
    };
    let all_verifier = seed
        .verifier(
            "private-all",
            &decision_spec(
                json!({"kind":"assert", "path":"inputs.answer", "operator":"equals", "expected":2}),
                json!("all"),
            ),
        )
        .await
        .expect("all verifier");
    let rate_verifier = seed
        .verifier(
            "private-rate",
            &decision_spec(
                json!({"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}),
                json!({"pass_rate":{"threshold":0.5}}),
            ),
        )
        .await
        .expect("rate verifier");
    let inspection = reqwest::Client::new()
        .get(format!(
            "{}/v1/cards/by-uid/Verifier/{private_verifier}",
            private.base_url().expect("private URL")
        ))
        .header("x-wyrd-access-token", format!("Bearer {inspect_token}"))
        .send()
        .await
        .expect("private inspection connects");
    let status = inspection.status();
    let inspected: Value = inspection.json().await.expect("private inspection JSON");
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "private inspection: {inspected}"
    );
    let decoded: wyrd_spec::registry::GetCardResponse = serde_json::from_value(inspected.clone())
        .expect("private inspection matches the wire contract");
    assert_eq!(decoded.card.metadata.uid.as_ref(), Some(&private_verifier));
    let private_root: CardRef = serde_json::from_value(json!({
        "kind":"Verifier", "name":"private-verifier", "version":"1.0.0", "uid":private_verifier
    }))
    .expect("private root");
    let private_service: CardRef = serde_json::from_value(json!({
        "kind":"Service", "name":"private-subject", "version":"1.0.0", "uid":private_subject
    }))
    .expect("private subject");
    let private_read = |reference: &CardRef| {
        Permission::card_read().at(PermissionScope::Card(CardPermissionScope::exact(
            reference,
            reference.uid.clone().expect("UID"),
        )))
    };
    private
        .seed_role(
            "protected_private_run",
            &[
                private_read(&private_service),
                private_read(&private_prompt),
                private_read(&private_agent),
                private_read(&private_artifact),
                Permission::verifier_run(CardPermissionScope::exact(
                    &private_root,
                    private_verifier.clone(),
                )),
            ],
        )
        .await
        .expect("private run role");
    private
        .seed_role("protected_private_inspect", &[private_read(&private_root)])
        .await
        .expect("private inspection role");
    let renewed_runner = private
        .bootstrap_user("renewed-runner", &[])
        .await
        .expect("renewed runner");
    let renewed_inspector = private
        .bootstrap_user("renewed-inspector", &[])
        .await
        .expect("renewed inspector");
    private
        .grant_role(&renewed_runner, "protected_private_run")
        .await
        .expect("grant renewed runner");
    private
        .grant_role(&renewed_runner, "private_model")
        .await
        .expect("grant renewed runner the reviewed deployment");
    private
        .grant_role(&renewed_inspector, "protected_private_inspect")
        .await
        .expect("grant renewed inspector");
    let Bootstrap::User {
        jwt: renewed_run, ..
    } = &renewed_runner
    else {
        panic!("user");
    };
    let Bootstrap::User {
        jwt: renewed_inspect,
        ..
    } = &renewed_inspector
    else {
        panic!("user");
    };
    let (status, native_result) = call(
        &private,
        &run_token,
        "POST",
        "/v1/verification/execute",
        json!({
            "verifier_card_uid":private_verifier, "card_uid":private_subject,
            "inputs":{
                "answer":{"kind":"json","value":MARKER}, "enabled":{"kind":"json","value":true},
                "items":{"kind":"json","value":[]}, "fault":{"kind":"json","value":false}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{native_result}");
    let (
        buffer_origin,
        response_gate,
        response_started,
        inspection_gate,
        inspection_started,
        upstream,
    ) = buffered_upstream(inspected, native_result).await;
    let run_file = token_file(&run_token);
    let inspect_file = token_file(&inspect_token);

    let public = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("public server starts");
    let Bootstrap::User {
        id: publisher,
        jwt: publisher_jwt,
    } = public
        .bootstrap_user("publisher", &["editor"])
        .await
        .expect("publisher")
    else {
        panic!("user")
    };
    let Bootstrap::User {
        id: inspector,
        jwt: inspector_jwt,
    } = public
        .bootstrap_user("inspector", &["editor"])
        .await
        .expect("inspector")
    else {
        panic!("user")
    };
    let Bootstrap::User { jwt: customer, .. } = public
        .bootstrap_user("customer-admin", &["admin"])
        .await
        .expect("customer")
    else {
        panic!("user")
    };
    let public_fixture = public.verification_fixture().await.expect("public fixture");
    let (public_subject, _) = public_fixture
        .service("customer-service")
        .await
        .expect("public subject");
    let rule = register(&public, &publisher_jwt, "branch-rule", json!({
        "apiVersion":"wyrd/v1", "kind":"Requirement", "metadata":{"name":"branch-rule", "version":"1.0.0"},
        "spec":{"statement":"The customer branch is valid."}
    })).await;
    // Keep the subject-retirement control independent of the rule lifecycle.
    let direct_rule = register(
        &public,
        &publisher_jwt,
        "retained-branch-rule",
        json!({
            "apiVersion":"wyrd/v1", "kind":"Requirement",
            "metadata":{"name":"retained-branch-rule", "version":"1.0.0"},
            "spec":{"statement":"The customer branch is valid."}
        }),
    )
    .await;
    let set = register(&public, &publisher_jwt, "branch-rules", json!({
        "apiVersion":"wyrd/v1", "kind":"RequirementSet", "metadata":{"name":"branch-rules", "version":"1.0.0"},
        "spec":{"members":[rule]}
    })).await;
    let set_v2 = register(&public, &publisher_jwt, "branch-rules-v2", json!({
        "apiVersion":"wyrd/v1", "kind":"RequirementSet", "metadata":{"name":"branch-rules", "version":"2.0.0"},
        "spec":{"members":[rule]}
    })).await;
    let read_exact = |reference: &CardRef| {
        Permission::card_read().at(PermissionScope::Card(CardPermissionScope::exact(
            reference,
            reference.uid.clone().expect("registered UID"),
        )))
    };
    public
        .seed_role("protected_set_publisher", &[Permission::card_write()])
        .await
        .expect("set publisher role");
    public
        .seed_role(
            "protected_set_source",
            &[read_exact(&rule), read_exact(&set)],
        )
        .await
        .expect("set source role");
    public
        .seed_role("protected_set_v2_reader", &[read_exact(&set_v2)])
        .await
        .expect("second set reader role");
    let set_publisher = public
        .bootstrap_user("set-publisher", &["protected_set_publisher"])
        .await
        .expect("set publisher");
    // Revocable roles must be direct bindings. Bootstrap assigns provider roles.
    for role in ["protected_set_source", "protected_set_v2_reader"] {
        public
            .grant_role(&set_publisher, role)
            .await
            .expect("grant publisher source");
    }
    let Bootstrap::User {
        id: set_publisher_id,
        jwt: set_publisher_jwt,
    } = &set_publisher
    else {
        panic!("user");
    };
    public
        .seed_role("protected_race_inspector", &[Permission::card_read()])
        .await
        .expect("inspector role");
    let race_inspector = public
        .bootstrap_user("race-inspector", &[])
        .await
        .expect("inspector");
    public
        .grant_role(&race_inspector, "protected_race_inspector")
        .await
        .expect("grant race inspector");
    let Bootstrap::User {
        id: race_inspector_id,
        jwt: race_inspector_jwt,
    } = &race_inspector
    else {
        panic!("user");
    };
    let verifier: CardRef = serde_json::from_value(json!({"kind":"Verifier", "name":"approved-review", "version":"1.0.0", "uid": CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")})).expect("public identity");
    let config = ProtectedVerifierConfig {
        requirements: wyrd_spec::card::requirement::RequirementSelection {
            requirement_sets: vec![set.clone()],
            requirements: vec![rule.clone()],
        },
        public_rule_checks: [(TaskId::new("branch").expect("public id"), rule.clone())].into(),
        tenant: public.data_tenant_id(),
        verifier: verifier.clone(),
        origin: private.base_url().expect("private URL").to_owned(),
        private_verifier: private_verifier.clone(),
        private_subject: private_subject.clone(),
        execution_token_file: run_file.path().to_owned(),
        inspection_token_file: inspect_file.path().to_owned(),
        publishers: vec![publisher],
        inspectors: vec![inspector],
        public_checks: [
            ("private-check", "review"),
            ("branch-check", "branch"),
            ("fan-check", "item"),
            ("skip-check", "skip"),
            ("repeat-check", "repeat"),
            ("after-failing-check", "after-failing"),
            ("after-timed-check", "after-timed"),
            ("echo-check", "echo"),
            ("agent-check", "agent"),
            ("artifact-check", "artifact"),
        ]
        .into_iter()
        .map(|(private, public)| {
            (
                TaskId::new(private).expect("private id"),
                TaskId::new(public).expect("public id"),
            )
        })
        .collect(),
    };
    let mut missing = config.clone();
    missing.verifier = serde_json::from_value(json!({"kind":"Verifier", "name":"missing-review",
        "version":"1.0.0", "uid": CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")}))
    .expect("missing public identity");
    missing.private_verifier =
        CardUid::from_uuid(uuid::Uuid::now_v7()).expect("missing private UID");
    let missing_selection = json!({"verifier":missing.verifier});
    let decision_config = |name: &str, private_verifier: CardUid| {
        let mut decision = config.clone();
        decision.verifier = serde_json::from_value(json!({
            "kind":"Verifier", "name":name, "version":"1.0.0",
            "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
        }))
        .expect("public decision identity");
        decision.private_verifier = private_verifier;
        decision.public_checks = [
            (
                TaskId::new("decision").expect("private ID"),
                TaskId::new("branch").expect("public ID"),
            ),
            (
                TaskId::new("unknown").expect("private ID"),
                TaskId::new("unknown").expect("public ID"),
            ),
        ]
        .into();
        decision
    };
    let all_config = decision_config("approved-all", all_verifier);
    let rate_config = decision_config("approved-rate", rate_verifier);
    let decision_refs = [all_config.verifier.clone(), rate_config.verifier.clone()];
    let mut set_only_v1 = config.clone();
    set_only_v1.verifier = serde_json::from_value(json!({
        "kind":"Verifier", "name":"set-only-review", "version":"1.0.0",
        "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
    }))
    .expect("first set-only identity");
    set_only_v1.requirements = wyrd_spec::card::requirement::RequirementSelection {
        requirement_sets: vec![set.clone()],
        requirements: vec![],
    };
    set_only_v1.publishers = vec![*set_publisher_id];
    let mut set_only_v2 = set_only_v1.clone();
    set_only_v2.verifier.version = "2.0.0".parse().expect("version");
    set_only_v2.verifier.uid = Some(CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID"));
    set_only_v2.requirements.requirement_sets = vec![set_v2.clone()];
    let set_only_selections = [
        json!({"verifier":set_only_v1.verifier}),
        json!({"verifier":set_only_v2.verifier}),
    ];
    let mut buffered_config = config.clone();
    buffered_config.verifier = serde_json::from_value(json!({
        "kind":"Verifier", "name":"buffered-review", "version":"1.0.0",
        "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
    }))
    .expect("buffered identity");
    buffered_config.origin = buffer_origin;
    buffered_config.publishers = vec![*set_publisher_id];
    let buffered_selection = json!({"verifier":buffered_config.verifier});
    let mut racing_config = buffered_config.clone();
    racing_config.verifier = serde_json::from_value(json!({
        "kind":"Verifier", "name":"racing-review", "version":"1.0.0",
        "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
    }))
    .expect("racing identity");
    racing_config.inspectors = vec![*race_inspector_id];
    let racing_selection = json!({"verifier":racing_config.verifier});
    let mut absent_check = config.clone();
    absent_check.verifier = serde_json::from_value(json!({
        "kind":"Verifier", "name":"absent-check-review", "version":"1.0.0",
        "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
    }))
    .expect("public identity");
    let item = absent_check
        .public_checks
        .remove(&TaskId::new("fan-check").expect("fanout ID"))
        .expect("configured fanout check");
    assert!(!absent_check.public_rule_checks.contains_key(&item));
    absent_check.public_checks.insert(
        TaskId::new("absent-private-check").expect("absent check ID"),
        item,
    );
    let absent_selection = json!({"verifier":absent_check.verifier});
    let restart_config = config.clone();
    let ordinary_spec = json!({"inputs":{"answer":{"type":"json"}},
        "requirements":[{"id":"ordinary", "statement":"An answer exists.",
            "check":{"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}}]});
    let ordinary_uid = public_fixture
        .verifier("collision-review", &ordinary_spec)
        .await
        .expect("ordinary verifier");
    let mut collision = config.clone();
    collision.verifier =
        serde_json::from_value(json!({"kind":"Verifier", "name":"collision-review",
        "version":"1.0.0", "uid": CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")}))
        .expect("collision identity");
    let collision_selection = json!({"verifier":collision.verifier});
    let replica = public
        .start_bound_replica(WyrdTestServer::builder().with_protected_verifiers(vec![
            config,
            missing,
            absent_check,
            collision,
            all_config,
            rate_config,
            set_only_v1,
            set_only_v2,
            buffered_config,
            racing_config,
        ]))
        .await
        .expect("protected replica starts");
    let selection = json!({"verifier":verifier});
    for path in [
        "/v1/protected/verifiers/publish",
        "/v1/protected/verifiers/inspect",
    ] {
        let (status, body) = call(&replica, &customer, "POST", path, selection.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(!body.to_string().contains(MARKER));
    }
    let (status, body) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/publish",
        missing_selection.clone(),
    )
    .await;
    assert!(!status.is_success(), "{body}");
    assert!(!body.to_string().contains(MARKER));
    let (status, _) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/publish",
        collision_selection.clone(),
    )
    .await;
    assert!(
        !status.is_success(),
        "an ordinary Verifier cannot become protected"
    );
    let (status, _) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/revoke",
        collision_selection,
    )
    .await;
    assert!(
        !status.is_success(),
        "a failed publication cannot be revoked"
    );
    let ordinary = json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"collision-review","version":"1.0.0"}, "spec":ordinary_spec});
    assert!(
        super::pg_requirements::declare(
            &replica,
            &customer,
            "ordinary-redeclare-after-failed-revoke",
            ordinary
        )
        .await
        .is_success()
    );
    let (status, _) = call(
        &replica,
        &customer,
        "GET",
        &format!("/v1/cards/by-uid/Verifier/{ordinary_uid}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the ordinary graph remains accessible"
    );
    let (status, _) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/inspect",
        missing_selection,
    )
    .await;
    assert!(!status.is_success());
    let other = public
        .seed_tenant("protected-other")
        .await
        .expect("other tenant");
    let Bootstrap::User { jwt: other_jwt, .. } = public
        .bootstrap_user_in_tenant(other, "other-admin", &["admin"])
        .await
        .expect("other admin")
    else {
        panic!("user")
    };
    for path in [
        "/v1/protected/verifiers/publish",
        "/v1/protected/verifiers/inspect",
    ] {
        let (status, body) = call(&replica, &other_jwt, "POST", path, selection.clone()).await;
        assert!(!status.is_success(), "{body}");
        assert!(!body.to_string().contains(MARKER));
    }
    for (kind, uid) in [
        ("Verifier", &private_verifier),
        ("Prompt", private_prompt.uid.as_ref().expect("prompt UID")),
        (
            "Artifact",
            private_artifact.uid.as_ref().expect("artifact UID"),
        ),
        ("Agent", private_agent.uid.as_ref().expect("agent UID")),
    ] {
        let path = format!("/v1/cards/by-uid/{kind}/{uid}");
        let (status, body) = call(&replica, &customer, "GET", &path, Value::Null).await;
        assert!(!status.is_success(), "{body}");
        assert!(!body.to_string().contains("PRIVATE_"));
    }
    let rebound = json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
    "metadata":{"name":"rebound-private", "version":"1.0.0"},
    "spec":{"steps":[{"id":"review", "action":{"kind":"agent", "agent":{
        "kind":"Agent", "name":"private-agent", "version":"1.0.0", "uid":private_agent.uid
    }}}]}});
    assert!(
        !super::pg_requirements::declare(&replica, &customer, "private-child-rebind", rebound)
            .await
            .is_success()
    );
    let (status, body) = call(
        &replica,
        &customer,
        "POST",
        "/v1/verification/execute",
        json!({"verifier_card_uid":private_verifier, "card_uid":public_subject, "inputs":{}}),
    )
    .await;
    assert!(!status.is_success());
    assert!(!body.to_string().contains("PRIVATE_"));
    let (status, listing) = call(
        &replica,
        &customer,
        "GET",
        "/v1/cards?limit=200",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    assert!(!listing.to_string().contains(MARKER));
    assert!(!listing.to_string().contains("PRIVATE_"));
    assert!(!listing.to_string().contains(&private_verifier.to_string()));
    let (status, body) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/publish",
        selection.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // A set-only change creates a new protected version. Preview does not
    // authorize later publication after the caller loses the new set.
    let (set_reader, v1_path, (v2_path, v2_result), v2_request) = {
        let client =
            super::pg_requirements::cards(public.base_url().expect("URL"), set_publisher_jwt);
        let registry = Cards::connect_with(&client)
            .await
            .expect("publisher client");
        let preview = |set: &CardRef| wyrd_spec::card::requirement::RequirementSelection {
            requirement_sets: vec![set.clone()],
            requirements: vec![],
        };
        let first = registry
            .resolve_requirements(&preview(&set))
            .await
            .expect("first preview");
        let second = registry
            .resolve_requirements(&preview(&set_v2))
            .await
            .expect("second preview");
        assert_eq!(first.requirements[0].set_refs, vec![set.clone()]);
        assert_eq!(second.requirements[0].set_refs, vec![set_v2.clone()]);
        assert!(!first.requirements[0].direct && !second.requirements[0].direct);
        let (status, body) = call(
            &replica,
            set_publisher_jwt,
            "POST",
            "/v1/protected/verifiers/publish",
            set_only_selections[0].clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        public
            .revoke_role(&set_publisher, "protected_set_v2_reader")
            .await
            .expect("revoke new set");
        assert!(
            registry
                .resolve_requirements(&preview(&set_v2))
                .await
                .is_err()
        );
        let (status, body) = call(
            &replica,
            set_publisher_jwt,
            "POST",
            "/v1/protected/verifiers/publish",
            set_only_selections[1].clone(),
        )
        .await;
        assert!(!status.is_success(), "revoked set published: {body}");
        let pool = public
            .pg_fixture()
            .superuser_pool()
            .expect("assertion pool");
        let second_uid = set_only_selections[1]["verifier"]["uid"]
            .as_str()
            .expect("UID");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.protected_verifier_publications WHERE data_tenant_id = $1 AND verifier_uid = $2"
        ).bind(public.data_tenant_id().as_uuid())
            .bind(uuid::Uuid::parse_str(second_uid).expect("UID"))
            .fetch_one(&pool).await.expect("publication count");
        assert_eq!(count, 0, "refused publication must not leave a row");
        public
            .grant_role(&set_publisher, "protected_set_v2_reader")
            .await
            .expect("restore new set");
        let (status, body) = call(
            &replica,
            set_publisher_jwt,
            "POST",
            "/v1/protected/verifiers/publish",
            set_only_selections[1].clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let mut results = Vec::new();
        for (selection, expected_set) in set_only_selections.iter().zip([&set, &set_v2]) {
            let (status, receipt) = call(&replica, &customer, "POST",
                "/v1/protected/verifiers/execute", json!({
                    "verifier":selection["verifier"],
                    "subject":{"kind":"Service","name":"customer-service","version":"1.0.0","uid":public_subject},
                    "inputs":{"answer":MARKER, "enabled":true, "items":[], "fault":false}
                })).await;
            assert_eq!(status, StatusCode::OK, "{receipt}");
            let result_path = format!(
                "/v1/protected/verifiers/results/{}",
                receipt["execution_id"].as_str().expect("execution ID")
            );
            let (status, result) =
                call(&replica, &customer, "GET", &result_path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{result}");
            let branch = result["requirements"]
                .as_array()
                .expect("requirements")
                .iter()
                .find(|item| item["id"] == "branch")
                .expect("branch");
            assert_eq!(branch["lineage"]["set_refs"], json!([expected_set]));
            assert_eq!(branch["lineage"]["direct"], false);
            results.push((result_path, result));
        }
        // The newer publication leaves the older execution's exact pins intact.
        let (status, old) = call(&replica, &customer, "GET", &results[0].0, Value::Null).await;
        assert_eq!((status, old), (StatusCode::OK, results[0].1.clone()));
        let first_verifier: CardRef =
            serde_json::from_value(set_only_selections[0]["verifier"].clone())
                .expect("first identity");
        public
            .seed_role(
                "protected_v1_runner",
                &[
                    read_exact(
                        &serde_json::from_value(json!({"kind":"Service","name":"customer-service",
                "version":"1.0.0","uid":public_subject}))
                        .expect("subject"),
                    ),
                    read_exact(&rule),
                    read_exact(&set),
                    Permission::verifier_run(CardPermissionScope::exact(
                        &first_verifier,
                        first_verifier.uid.clone().expect("UID"),
                    )),
                ],
            )
            .await
            .expect("run-only v1 role");
        let subject: CardRef =
            serde_json::from_value(json!({"kind":"Service","name":"customer-service",
            "version":"1.0.0","uid":public_subject}))
            .expect("subject");
        public
            .seed_role(
                "protected_result_reader",
                &[Permission::protected_results_read(
                    CardPermissionScope::exact(&subject, public_subject.clone()),
                )],
            )
            .await
            .expect("result role");
        let scoped = public
            .bootstrap_user("protected-v1-runner", &[])
            .await
            .expect("scoped user");
        let Bootstrap::User {
            jwt: scoped_jwt, ..
        } = &scoped
        else {
            panic!("user");
        };
        public
            .grant_role(&scoped, "protected_v1_runner")
            .await
            .expect("grant v1 run");
        public
            .grant_role(&scoped, "protected_set_v2_reader")
            .await
            .expect("grant separate v2 set access");
        let execute = |selection: &Value| {
            json!({
                "verifier":selection["verifier"], "subject":subject,
                "inputs":{"answer":MARKER, "enabled":true, "items":[], "fault":false}
            })
        };
        let (status, receipt) = call(
            &replica,
            scoped_jwt,
            "POST",
            "/v1/protected/verifiers/execute",
            execute(&set_only_selections[0]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let scoped_path = format!(
            "/v1/protected/verifiers/results/{}",
            receipt["execution_id"].as_str().expect("execution ID")
        );
        for (path, body) in [
            (
                "/v1/protected/verifiers/execute",
                execute(&set_only_selections[1]),
            ),
            (
                "/v1/protected/verifiers/inspect",
                set_only_selections[0].clone(),
            ),
            (
                "/v1/protected/verifiers/publish",
                set_only_selections[0].clone(),
            ),
        ] {
            let (status, denial) = call(&replica, scoped_jwt, "POST", path, body).await;
            assert!(!status.is_success(), "{path}: {denial}");
            assert!(!denial.to_string().contains("PRIVATE_"));
        }
        let (status, result) = call(&replica, scoped_jwt, "GET", &scoped_path, Value::Null).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "result before grant: {result}"
        );
        public
            .grant_role(&scoped, "protected_result_reader")
            .await
            .expect("grant result read");
        assert_eq!(
            call(&replica, scoped_jwt, "GET", &scoped_path, Value::Null)
                .await
                .0,
            StatusCode::OK
        );
        let mut wrong_uid = execute(&set_only_selections[0]);
        wrong_uid["verifier"]["uid"] = set_only_selections[1]["verifier"]["uid"].clone();
        assert!(
            !call(
                &replica,
                scoped_jwt,
                "POST",
                "/v1/protected/verifiers/execute",
                wrong_uid
            )
            .await
            .0
            .is_success()
        );
        assert!(
            !call(&replica, &other_jwt, "GET", &scoped_path, Value::Null)
                .await
                .0
                .is_success()
        );
        (
            scoped,
            scoped_path,
            results.pop().expect("second result"),
            execute(&set_only_selections[1]),
        )
    };
    for path in [
        "/v1/protected/verifiers/publish",
        "/v1/protected/verifiers/revoke",
    ] {
        let (status, body) = call(
            &replica,
            &publisher_jwt,
            "POST",
            path,
            absent_selection.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert!(!body.to_string().contains("absent-private-check"));
        assert!(!body.to_string().contains(MARKER));
    }
    let conflicting = json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"approved-review", "version":"1.0.0"}, "spec":ordinary_spec});
    assert!(
        !super::pg_requirements::declare(
            &replica,
            &customer,
            "protected-name-collision",
            conflicting.clone()
        )
        .await
        .is_success()
    );
    let (status, inspected) = call(
        &replica,
        &inspector_jwt,
        "POST",
        "/v1/protected/verifiers/inspect",
        selection.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{inspected}");
    assert!(inspected.to_string().contains(MARKER));
    let (status, _) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/inspect",
        selection.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    std::fs::write(inspect_file.path(), "invalid-inspection-token")
        .expect("rotate inspection token");
    assert!(
        !call(
            &replica,
            &inspector_jwt,
            "POST",
            "/v1/protected/verifiers/inspect",
            selection.clone()
        )
        .await
        .0
        .is_success()
    );
    std::fs::write(inspect_file.path(), &inspect_token).expect("restore inspection token");
    std::fs::write(run_file.path(), "invalid-execution-token").expect("rotate execution token");
    let request = json!({"verifier":verifier,
        "subject":{"kind":"Service", "name":"customer-service", "version":"1.0.0", "uid":public_subject},
        "inputs":{"answer":MARKER, "enabled":true, "items":[1,1], "fault":false}});
    assert!(
        !call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone()
        )
        .await
        .0
        .is_success()
    );
    std::fs::write(run_file.path(), &run_token).expect("restore execution token");
    // Eight overlapping, partially streamed responses occupy the shared
    // admission budget. Refusal and cancellation both release capacity.
    {
        use futures_util::{StreamExt as _, stream::FuturesUnordered};
        let (status, body) = call(
            &replica,
            set_publisher_jwt,
            "POST",
            "/v1/protected/verifiers/publish",
            buffered_selection.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        // The operator's remote inspection must not freeze the publisher's
        // authority. Revoke the source while inspection is in flight.
        {
            let publishing = call(
                &replica,
                set_publisher_jwt,
                "POST",
                "/v1/protected/verifiers/publish",
                racing_selection.clone(),
            );
            tokio::pin!(publishing);
            let inspecting = async {
                while inspection_started.load(Ordering::SeqCst) != 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                response = &mut publishing => panic!("publication returned before inspection: {response:?}"),
                result = tokio::time::timeout(Duration::from_secs(30), inspecting) =>
                    result.expect("remote inspection begins"),
            }
            public
                .revoke_role(&set_publisher, "protected_set_source")
                .await
                .expect("revoke source");
            inspection_gate.add_permits(1);
            let (status, denial) = publishing.await;
            assert!(!status.is_success(), "revoked publication: {denial}");
            let pool = public
                .pg_fixture()
                .superuser_pool()
                .expect("assertion pool");
            let uid = racing_selection["verifier"]["uid"].as_str().expect("UID");
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM wyrd.protected_verifier_publications WHERE data_tenant_id = $1 AND verifier_uid = $2"
            ).bind(public.data_tenant_id().as_uuid()).bind(uuid::Uuid::parse_str(uid).expect("UID"))
                .fetch_one(&pool).await.expect("publication count");
            assert_eq!(
                count, 0,
                "revocation during inspection leaves no publication"
            );
            public
                .grant_role(&set_publisher, "protected_set_source")
                .await
                .expect("restore source");
        }
        // Inspection itself also rechecks the public inspector after the
        // remote await. A revoked inspector cannot receive the private root.
        {
            let inspecting = call(
                &replica,
                race_inspector_jwt,
                "POST",
                "/v1/protected/verifiers/inspect",
                racing_selection.clone(),
            );
            tokio::pin!(inspecting);
            let started = async {
                while inspection_started.load(Ordering::SeqCst) != 3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                response = &mut inspecting => panic!("inspection returned before gate: {response:?}"),
                result = tokio::time::timeout(Duration::from_secs(30), started) =>
                    result.expect("remote inspection begins"),
            }
            public
                .revoke_role(&race_inspector, "protected_race_inspector")
                .await
                .expect("revoke inspector");
            inspection_gate.add_permits(1);
            let (status, denial) = inspecting.await;
            assert!(!status.is_success(), "revoked inspector: {denial}");
            assert!(!denial.to_string().contains(MARKER));
            public
                .grant_role(&race_inspector, "protected_race_inspector")
                .await
                .expect("restore inspector");
            inspection_gate.add_permits(1);
            let (status, root) = call(
                &replica,
                race_inspector_jwt,
                "POST",
                "/v1/protected/verifiers/inspect",
                racing_selection.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{root}");
            assert!(root.to_string().contains(MARKER), "authorized private root");
        }
        let mut buffered_request = request.clone();
        buffered_request["verifier"] = buffered_selection["verifier"].clone();
        let mut pending = (0..8)
            .map(|_| {
                call(
                    &replica,
                    &customer,
                    "POST",
                    "/v1/protected/verifiers/execute",
                    buffered_request.clone(),
                )
            })
            .collect::<FuturesUnordered<_>>();
        let started = async {
            while response_started.load(Ordering::SeqCst) != 8 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = pending.next() => panic!("a buffered response completed before the gate"),
            result = tokio::time::timeout(Duration::from_secs(30), started) =>
                result.expect("eight upstream responses begin"),
        }
        let (status, refusal) = tokio::time::timeout(
            Duration::from_secs(5),
            call(
                &replica,
                &customer,
                "POST",
                "/v1/protected/verifiers/execute",
                buffered_request.clone(),
            ),
        )
        .await
        .expect("over-budget request refuses without waiting");
        assert!(!status.is_success(), "{refusal}");
        assert_eq!(
            response_started.load(Ordering::SeqCst),
            8,
            "no ninth upstream response"
        );
        drop(pending);
        response_gate.add_permits(9);
        let (status, recovered) = tokio::time::timeout(
            Duration::from_secs(30),
            call(
                &replica,
                &customer,
                "POST",
                "/v1/protected/verifiers/execute",
                buffered_request,
            ),
        )
        .await
        .expect("cancelled capacity recovers");
        assert_eq!(status, StatusCode::OK, "{recovered}");
        assert_eq!(response_started.load(Ordering::SeqCst), 9);
        upstream.abort();
    }
    // Renew distinct scoped credentials on the same live replica.
    std::fs::write(run_file.path(), renewed_inspect).expect("swap run credential");
    std::fs::write(inspect_file.path(), renewed_run).expect("swap inspection credential");
    assert!(
        !call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone()
        )
        .await
        .0
        .is_success()
    );
    assert!(
        !call(
            &replica,
            &inspector_jwt,
            "POST",
            "/v1/protected/verifiers/inspect",
            selection.clone()
        )
        .await
        .0
        .is_success()
    );
    std::fs::write(run_file.path(), renewed_run).expect("renew run credential");
    std::fs::write(inspect_file.path(), renewed_inspect).expect("renew inspection credential");
    assert_eq!(
        call(
            &replica,
            &inspector_jwt,
            "POST",
            "/v1/protected/verifiers/inspect",
            selection.clone()
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone()
        )
        .await
        .0,
        StatusCode::OK
    );
    private
        .revoke_role(&renewed_runner, "protected_private_run")
        .await
        .expect("revoke runner");
    assert!(
        !call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone()
        )
        .await
        .0
        .is_success()
    );
    private
        .revoke_role(&renewed_inspector, "protected_private_inspect")
        .await
        .expect("revoke inspector");
    assert!(
        !call(
            &replica,
            &inspector_jwt,
            "POST",
            "/v1/protected/verifiers/inspect",
            selection.clone()
        )
        .await
        .0
        .is_success()
    );
    std::fs::write(run_file.path(), &run_token).expect("restore original runner");
    std::fs::write(inspect_file.path(), &inspect_token).expect("restore original inspector");
    let mut override_request = request.clone();
    override_request["execution_route_overrides"] = json!({});
    let (status, _) = call(
        &replica,
        &customer,
        "POST",
        "/v1/protected/verifiers/execute",
        override_request,
    )
    .await;
    assert!(!status.is_success());
    let (status, receipt) = call(
        &replica,
        &customer,
        "POST",
        "/v1/protected/verifiers/execute",
        request.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let path = format!(
        "/v1/protected/verifiers/results/{}",
        receipt["execution_id"].as_str().expect("execution id")
    );
    let (status, projection) = call(&replica, &customer, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{projection}");
    // Readers must not hold the projection transaction while waiting for
    // another pool connection to resolve the rule and its set.
    let concurrent = futures_util::future::join_all(
        (0..4).map(|_| call(&replica, &customer, "GET", &path, Value::Null)),
    )
    .await;
    for (status, result) in concurrent {
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result, projection);
    }
    let (status, result) = call(&replica, &customer, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result, projection);
    let branch = projection["requirements"]
        .as_array()
        .expect("requirements")
        .iter()
        .find(|r| r["id"] == "branch")
        .expect("mapped branch");
    assert_eq!(branch["lineage"]["rule"], json!(rule));
    assert_eq!(branch["lineage"]["set_refs"], json!([set]));
    assert_eq!(branch["lineage"]["direct"], true);
    let subject_ref: CardRef = serde_json::from_value(request["subject"].clone()).expect("subject");
    let read = |r: &CardRef| {
        Permission::card_read().at(PermissionScope::Card(CardPermissionScope::exact(
            r,
            r.uid.clone().expect("UID"),
        )))
    };
    public
        .seed_role(
            "protected_scoped",
            &[
                read(&subject_ref),
                read(&set),
                Permission::verifier_run(CardPermissionScope::exact(
                    &verifier,
                    verifier.uid.clone().expect("UID"),
                )),
                Permission::executions_read(CardPermissionScope::exact(
                    &subject_ref,
                    public_subject.clone(),
                )),
                Permission::protected_results_read(CardPermissionScope::exact(
                    &subject_ref,
                    public_subject.clone(),
                )),
            ],
        )
        .await
        .expect("scoped role");
    public
        .seed_role("protected_rule_reader", &[read(&rule)])
        .await
        .expect("rule role");
    let scoped = public
        .bootstrap_user("protected-scoped", &["protected_scoped"])
        .await
        .expect("scoped user");
    let Bootstrap::User {
        jwt: scoped_jwt, ..
    } = &scoped
    else {
        panic!("user")
    };
    assert!(
        !call(&replica, scoped_jwt, "GET", &path, Value::Null)
            .await
            .0
            .is_success()
    );
    // Abandoning the public request while native execution is gated must not
    // publish a synthetic result.
    let assertion = public
        .pg_fixture()
        .superuser_pool()
        .expect("assertion pool");
    let projection_count = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM wyrd.protected_execution_results WHERE data_tenant_id = $1",
        )
        .bind(public.data_tenant_id().as_uuid())
        .fetch_one(&assertion)
        .await
        .expect("projection count")
    };
    let before_cancel = projection_count().await;
    let held = private
        .state()
        .verification
        .blocks()
        .expect("private blocks are hosted")
        .sandbox()
        .hold_admission_for_test();
    {
        let executing = call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone(),
        );
        tokio::pin!(executing);
        tokio::select! {
            _ = &mut executing => panic!("execution finished before cancellation"),
            result = private.wait_for_hosted_waiters(1, Duration::from_secs(30)) => {
                result.expect("private execution reaches the gate");
            }
        }
    }
    drop(held);
    private
        .wait_for_hosted_waiters(0, Duration::from_secs(30))
        .await
        .expect("private gate drains");
    assert_eq!(projection_count().await, before_cancel);
    public
        .grant_role(&scoped, "protected_rule_reader")
        .await
        .expect("grant rule");
    assert_eq!(
        call(&replica, scoped_jwt, "GET", &path, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    {
        let held = private
            .state()
            .verification
            .blocks()
            .expect("private blocks are hosted")
            .sandbox()
            .hold_admission_for_test();
        let executing = call(
            &replica,
            scoped_jwt,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone(),
        );
        tokio::pin!(executing);
        tokio::select! {
            _ = &mut executing => panic!("execution finished before reaching the private gate"),
            result = private.wait_for_hosted_waiters(1, Duration::from_secs(30)) => {
                result.expect("private execution reaches the gate");
            }
        }
        public
            .revoke_role(&scoped, "protected_rule_reader")
            .await
            .expect("revoke rule");
        drop(held);
        let (status, body) = executing.await;
        assert!(!status.is_success(), "revoked in flight: {body}");
        assert!(!body.to_string().contains("PRIVATE_"));
    }
    assert!(
        !call(&replica, scoped_jwt, "GET", &path, Value::Null)
            .await
            .0
            .is_success()
    );
    assert!(
        !call(
            &replica,
            scoped_jwt,
            "POST",
            "/v1/protected/verifiers/execute",
            request.clone()
        )
        .await
        .0
        .is_success()
    );
    assert_eq!(projection["verdict"], "passed", "{projection}");
    assert!(
        projection["requirements"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|r| r["id"] == "review" && r["outcome"] == "passed")
    );
    assert!(!projection.to_string().contains(MARKER));
    assert!(!projection.to_string().contains("PRIVATE_CODE_9be2"));
    assert!(!projection.to_string().contains("PRIVATE_"));
    // Exercise the same projection and refusals through the first-party client
    // and the actual MCP listener. Native query rows provide a positive control.
    {
        use rmcp::ClientServiceExt as _;
        use rmcp::model::CallToolRequestParams;
        use rmcp::transport::StreamableHttpClientTransport;
        use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
        use wyrd_client::cards::Cards;

        let client = super::pg_requirements::cards(replica.base_url().expect("URL"), &customer);
        let cards = Cards::connect_with(&client).await.expect("SDK connects");
        let execution = serde_json::from_value(projection["execution_id"].clone()).expect("ID");
        let sdk_result = cards
            .protected_result(execution)
            .await
            .expect("SDK projection");
        assert_eq!(serde_json::to_value(sdk_result).expect("JSON"), projection);
        assert!(cards.inspect_protected(&verifier).await.is_err());
        if let Some(binary) = std::env::var_os("WYRD_TEST_CLI_BINARY") {
            check_protected_cli(
                binary,
                replica.base_url().expect("URL").to_owned(),
                customer.clone(),
                verifier.clone(),
                projection.clone(),
            )
            .await;
        }
        check_protected_sdk(json!({
            "origin": replica.base_url().expect("URL"),
            "token": customer,
            "verifier": verifier,
            "rule": rule,
            "set": set,
            "projection": projection,
        }))
        .await;

        let mut config = StreamableHttpClientTransportConfig::with_uri(format!(
            "{}/mcp",
            replica.base_url().expect("URL")
        ));
        config.allow_stateless = true;
        config.custom_headers.insert(
            axum::http::HeaderName::from_static("x-wyrd-access-token"),
            axum::http::HeaderValue::from_str(&format!("Bearer {customer}")).expect("header"),
        );
        let mcp = ()
            .serve_with_lifecycle(
                StreamableHttpClientTransport::with_client(reqwest::Client::new(), config),
                rmcp::ClientLifecycleMode::Discover {
                    preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .expect("MCP connects");
        let result = mcp
            .call_tool(
                CallToolRequestParams::new("wyrd.read").with_arguments(
                    json!({"operation":"protected.result", "arguments":{"execution_id":projection["execution_id"]}})
                        .as_object()
                        .expect("arguments")
                        .clone(),
                ),
            )
            .await
            .expect("MCP result");
        assert_eq!(result.structured_content.as_ref(), Some(&projection));
        let denied = mcp
            .call_tool(
                CallToolRequestParams::new("wyrd.read").with_arguments(
                    json!({"operation":"protected.inspect", "arguments":{"verifier":verifier}})
                        .as_object()
                        .expect("arguments")
                        .clone(),
                ),
            )
            .await;
        match denied {
            Ok(result) => {
                assert_eq!(result.is_error, Some(true));
                assert!(
                    !serde_json::to_string(&result)
                        .expect("JSON")
                        .contains("PRIVATE_")
                );
            }
            Err(error) => assert!(!error.to_string().contains("PRIVATE_")),
        }
        let mut public_views = Vec::new();
        for route in [
            "/v1/admin/gateway/views/deployments",
            "/v1/analytics/assets",
        ] {
            let (status, view) = call(&replica, &customer, "GET", route, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{route}: {view}");
            assert!(!view.to_string().contains("PRIVATE_"));
            public_views.push((route, view));
        }
        let Bootstrap::User {
            jwt: private_admin, ..
        } = private
            .bootstrap_user("private-views-admin", &["admin"])
            .await
            .expect("private admin")
        else {
            panic!("user");
        };
        for route in [
            "/v1/admin/gateway/views/deployments",
            "/v1/analytics/assets",
        ] {
            let (status, view) = call(&private, &private_admin, "GET", route, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{route}: {view}");
        }
        // Run the private Prompt, Agent and stored Artifact through the isolated
        // deployment. Their markers must remain outside every public response.
        let mut children = request.clone();
        children["inputs"]["enabled"] = json!(false);
        let (status, receipt) = call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            children,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let child_path = format!(
            "/v1/protected/verifiers/results/{}",
            receipt["execution_id"]
                .as_str()
                .expect("child execution ID")
        );
        let (status, child_result) =
            call(&replica, &customer, "GET", &child_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{child_result}");
        assert!(!child_result.to_string().contains("PRIVATE_"));
        for id in ["agent", "artifact"] {
            assert!(
                child_result["requirements"]
                    .as_array()
                    .expect("child checks")
                    .iter()
                    .any(|check| check["id"] == id && check["outcome"] == "passed"),
                "{id} did not execute successfully: {child_result}"
            );
        }
        for (route, before) in public_views {
            let (status, after) = call(&replica, &customer, "GET", route, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{route}: {after}");
            assert_eq!(
                after, before,
                "private work cannot alter public {route} or its cursors"
            );
            assert!(!after.to_string().contains("PRIVATE_"));
        }
        let requests = model
            .received_requests()
            .await
            .expect("recorded model requests");
        let chat = requests
            .iter()
            .filter(|request| request.url.path() == "/v1/chat/completions")
            .collect::<Vec<_>>();
        assert_eq!(chat.len(), 1, "the private Agent called the provider once");
        assert!(String::from_utf8_lossy(&chat[0].body).contains("PRIVATE_PROMPT_a381"));
        let private_execution: uuid::Uuid = sqlx::query_scalar(
            "SELECT private_execution_id FROM wyrd.protected_execution_results \
             WHERE data_tenant_id = $1 AND execution_id = $2",
        )
        .bind(public.data_tenant_id().as_uuid())
        .bind(
            uuid::Uuid::parse_str(child_result["execution_id"].as_str().expect("ID"))
                .expect("UUID"),
        )
        .fetch_one(&assertion)
        .await
        .expect("private correlation");
        for (route, body, field) in [
            (
                "/v1/cards/download/init",
                json!({"card_uid":private_artifact.uid,"relative_path":"check.py"}),
                "plan",
            ),
            (
                "/v1/cards/preview",
                json!({"card_uid":private_artifact.uid,"relative_path":"check.txt","selection":"auto"}),
                "content",
            ),
        ] {
            let (status, body) = call(&private, &run_token, "POST", route, body).await;
            assert_eq!(status, StatusCode::OK, "{route}: {body}");
            assert!(!body[field].is_null(), "{route}: {body}");
        }
        private
            .flush_bifrost()
            .await
            .expect("flush private execution");
        let (status, details) = call(
            &private,
            &run_token,
            "GET",
            &format!("/v1/verification/executions/{private_execution}/details"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{details}");
        assert!(!details["outcome"]["steps"].is_null(), "{details}");
        for (method, route, body) in [
            (
                "POST",
                "/v1/cards/download/init".to_owned(),
                json!({
                    "card_uid":private_artifact.uid, "relative_path":"check.py"
                }),
            ),
            (
                "POST",
                "/v1/cards/preview".to_owned(),
                json!({
                    "card_uid":private_artifact.uid, "relative_path":"check.txt", "selection":"auto"
                }),
            ),
            (
                "GET",
                format!("/v1/verification/executions/{private_execution}/details"),
                Value::Null,
            ),
            (
                "GET",
                format!(
                    "/v1/verification/executions/{private_execution}/feedback?step=artifact&finding=check"
                ),
                Value::Null,
            ),
            (
                "POST",
                "/platform/telemetry/traces/search".to_owned(),
                json!({}),
            ),
        ] {
            let (status, body) = call(&replica, &customer, method, &route, body).await;
            assert!(!status.is_success(), "{route} exposed private data: {body}");
            assert!(!body.to_string().contains("PRIVATE_"));
            assert!(body.get("get_url").is_none() && body.get("plan").is_none());
        }
        let (status, after_listing) = call(
            &replica,
            &customer,
            "GET",
            "/v1/cards?limit=200",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            after_listing, listing,
            "private execution cannot change public listings or cursors"
        );
        let (status, control) = call(
            &replica,
            &customer,
            "POST",
            "/v1/verification/execute",
            json!({"verifier_card_uid":ordinary_uid, "card_uid":public_subject,
                   "inputs":{"answer":{"kind":"json","value":"public-control"}}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{control}");
        let control_id = control["execution_id"].as_str().expect("control ID");
        replica.flush_bifrost().await.expect("flush public result");
        let query = json!({"sql":format!(
            "SELECT verdict FROM bifrost.verification.results WHERE execution_id = '{control_id}'"
        )});
        let result = mcp
            .call_tool(
                CallToolRequestParams::new("bifrost.query")
                    .with_arguments(query.as_object().expect("arguments").clone()),
            )
            .await
            .expect("MCP query");
        let rows = result.structured_content.expect("query content");
        assert_eq!(rows["rows"], json!([["passed"]]), "{rows}");
        assert!(!rows.to_string().contains("PRIVATE_"));
        let result = mcp
            .call_tool(
                CallToolRequestParams::new("bifrost.query").with_arguments(
                    json!({"sql":format!("SELECT output FROM bifrost.verification.execution_outputs WHERE execution_id = '{control_id}'")})
                        .as_object()
                        .expect("arguments")
                        .clone(),
                ),
            )
            .await
            .expect("MCP output query");
        let rows = result
            .structured_content
            .as_ref()
            .expect("structured output rows");
        assert_eq!(rows["rows"].as_array().expect("rows").len(), 1, "{rows}");
        assert!(!rows["rows"][0][0].is_null(), "{rows}");
        assert!(
            !serde_json::to_string(&result)
                .expect("JSON")
                .contains("PRIVATE_")
        );
        mcp.cancel().await.expect("MCP closes");
    }
    // Retire a public Card only after checking that private work left the public listing unchanged.
    {
        let Bootstrap::User {
            jwt: set_reader_jwt,
            ..
        } = &set_reader
        else {
            panic!("user");
        };
        // A set-only binding must continue to authorize its exact historical
        // set and members, even though the set no longer admits new work.
        let retired_set = set_v2.uid.as_ref().expect("second set UID");
        let (status, body) = call(
            &public,
            &customer,
            "DELETE",
            &format!("/v1/cards/by-uid/RequirementSet/{retired_set}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, retained) = call(&replica, set_reader_jwt, "GET", &v2_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{retained}");
        assert_eq!(retained, v2_result);
        for (actor, route, payload) in [
            (
                customer.as_str(),
                "/v1/protected/verifiers/execute",
                v2_request,
            ),
            (
                set_publisher_jwt.as_str(),
                "/v1/protected/verifiers/publish",
                set_only_selections[1].clone(),
            ),
        ] {
            let (status, denial) = call(&replica, actor, "POST", route, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{denial}");
            assert_eq!(denial["code"], "WYRD_SPEC_400_VALIDATION", "{denial}");
        }
        public
            .revoke_role(&set_reader, "protected_set_v2_reader")
            .await
            .expect("revoke retired set");
        assert_result_hidden(&replica, set_reader_jwt, &v2_path).await;
        assert_eq!(
            call(&replica, set_reader_jwt, "GET", &v1_path, Value::Null)
                .await
                .0,
            StatusCode::OK
        );
        public
            .revoke_role(&set_reader, "protected_result_reader")
            .await
            .expect("revoke result read");
        assert!(
            !call(&replica, set_reader_jwt, "GET", &v1_path, Value::Null)
                .await
                .0
                .is_success()
        );
        public
            .revoke_role(&set_publisher, "protected_set_v2_reader")
            .await
            .expect("revoke again");
        let (status, body) = call(
            &replica,
            set_publisher_jwt,
            "POST",
            "/v1/protected/verifiers/revoke",
            set_only_selections[1].clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let requirements = projection["requirements"].as_array().expect("checks");
    assert!(
        requirements
            .iter()
            .any(|r| r["id"] == "echo" && r["reason"] == "Requirement passed.")
    );
    let mut items = requirements
        .iter()
        .filter(|r| r["id"] == "item")
        .map(|r| {
            (
                r["item_index"].as_u64().expect("item index"),
                r["outcome"].clone(),
            )
        })
        .collect::<Vec<_>>();
    items.sort_by_key(|(index, _)| *index);
    assert_eq!(items, vec![(0, json!("passed")), (1, json!("passed"))]);
    let mut repeated = requirements
        .iter()
        .filter(|r| r["id"] == "repeat")
        .map(|r| {
            assert_eq!(r["outcome"], "passed");
            (
                r["item_index"].as_u64().expect("item index"),
                r["iteration_index"].as_u64().expect("iteration index"),
            )
        })
        .collect::<Vec<_>>();
    repeated.sort_unstable();
    assert_eq!(repeated, vec![(0, 0), (0, 1), (1, 0), (1, 1)]);
    assert!(
        requirements
            .iter()
            .any(|r| r["id"] == "skip" && r["outcome"] == "not_applicable")
    );
    let mut empty = request.clone();
    empty["inputs"]["items"] = json!([]);
    let (status, empty_receipt) = call(
        &replica,
        &customer,
        "POST",
        "/v1/protected/verifiers/execute",
        empty,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty_receipt}");
    let empty_path = format!(
        "/v1/protected/verifiers/results/{}",
        empty_receipt["execution_id"]
            .as_str()
            .expect("execution id")
    );
    let (status, empty_result) = call(&replica, &customer, "GET", &empty_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{empty_result}");
    assert!(
        !empty_result["requirements"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|r| r["id"] == "item")
    );
    assert!(
        !empty_result["requirements"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|r| r["id"] == "repeat")
    );
    let mut fault = request.clone();
    fault["inputs"]["items"] = json!([]);
    fault["inputs"]["fault"] = json!(true);
    private
        .state()
        .verification
        .blocks()
        .expect("private blocks are hosted")
        .sandbox()
        .retry_code_for_test("retry-fixture");
    let (status, fault_receipt) = call(
        &replica,
        &customer,
        "POST",
        "/v1/protected/verifiers/execute",
        fault,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fault_receipt}");
    let fault_path = format!(
        "/v1/protected/verifiers/results/{}",
        fault_receipt["execution_id"]
            .as_str()
            .expect("execution id")
    );
    let (status, fault_result) = call(&replica, &customer, "GET", &fault_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{fault_result}");
    assert_eq!(fault_result["verdict"], "inconclusive");
    for id in ["after-failing", "after-timed"] {
        assert!(
            fault_result["requirements"]
                .as_array()
                .expect("checks")
                .iter()
                .any(|r| r["id"] == id && r["outcome"] == "inconclusive"),
            "{fault_result}"
        );
    }
    // The operator can inspect the native execution behind the projection.
    // The public receipt never carries the private execution identity or steps.
    let private_execution: uuid::Uuid = sqlx::query_scalar(
        "SELECT private_execution_id FROM wyrd.protected_execution_results \
         WHERE data_tenant_id = $1 AND execution_id = $2",
    )
    .bind(public.data_tenant_id().as_uuid())
    .bind(
        uuid::Uuid::parse_str(
            fault_receipt["execution_id"]
                .as_str()
                .expect("execution ID"),
        )
        .expect("UUID"),
    )
    .fetch_one(&assertion)
    .await
    .expect("private correlation");
    private.flush_bifrost().await.expect("flush private result");
    let (status, details) = call(
        &private,
        &inspect_token,
        "GET",
        &format!("/v1/verification/executions/{private_execution}/details"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{details}");
    let steps = details["outcome"]["steps"]
        .as_array()
        .expect("native steps");
    for (id, attempts, status) in [
        ("retrying", 2, "succeeded"),
        ("failing", 1, "failed"),
        ("timed", 1, "failed"),
        ("after-failing", 0, "skipped"),
        ("after-timed", 0, "skipped"),
    ] {
        let step = steps.iter().find(|step| step["id"] == id).expect("step");
        assert_eq!(step["attempts"], attempts, "{step}");
        assert_eq!(step["status"], status, "{step}");
        if id == "timed" {
            assert!(
                matches!(
                    step["reason"].as_str(),
                    Some("timed out" | "Python exceeded its time limit")
                ),
                "the native step or sandbox deadline must cause the failure: {step}"
            );
        }
        if attempts == 0 {
            assert!(step["output"].is_null(), "{step}");
        }
    }
    for id in ["item", "repeat"] {
        assert!(
            !fault_result["requirements"]
                .as_array()
                .expect("checks")
                .iter()
                .any(|check| check["id"] == id),
            "empty fanout emits no {id} occurrences"
        );
    }
    for (decision, verdict, first_outcome) in [
        (&decision_refs[0], "failed", "failed"),
        (&decision_refs[1], "passed", "passed"),
    ] {
        let (status, body) = call(
            &replica,
            &publisher_jwt,
            "POST",
            "/v1/protected/verifiers/publish",
            json!({"verifier":decision}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (status, receipt) = call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            json!({"verifier":decision, "subject":subject_ref,
                   "inputs":{"answer":1, "items":[]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let result_path = format!(
            "/v1/protected/verifiers/results/{}",
            receipt["execution_id"].as_str().expect("execution ID")
        );
        let (status, result) = call(&replica, &customer, "GET", &result_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["verdict"], verdict, "{result}");
        let checks = result["requirements"].as_array().expect("checks");
        assert_eq!(checks.len(), 2, "{result}");
        assert!(
            checks
                .iter()
                .any(|check| check["id"] == "branch" && check["outcome"] == first_outcome)
        );
        assert!(
            checks
                .iter()
                .any(|check| check["id"] == "unknown" && check["outcome"] == "inconclusive")
        );
        assert!(!result.to_string().contains(MARKER));
    }
    assert!(
        !projection
            .to_string()
            .contains(&private_verifier.to_string())
    );
    let (status, body) = call(
        &replica,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/revoke",
        selection,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        !super::pg_requirements::declare(
            &replica,
            &customer,
            "revoked-name-collision",
            conflicting
        )
        .await
        .is_success()
    );
    assert!(
        !call(&replica, &customer, "GET", &path, Value::Null)
            .await
            .0
            .is_success()
    );
    assert!(
        !call(
            &replica,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            request
        )
        .await
        .0
        .is_success()
    );
    replica.shutdown().await.expect("replica shuts down");
    let mut direct_config = restart_config.clone();
    direct_config.verifier.name = "direct-retained-review".parse().expect("name");
    direct_config.verifier.uid = Some(CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID"));
    direct_config.requirements.requirement_sets.clear();
    direct_config.requirements.requirements = vec![direct_rule.clone()];
    direct_config.public_rule_checks = [(
        TaskId::new("branch").expect("public id"),
        direct_rule.clone(),
    )]
    .into();
    let direct_verifier = direct_config.verifier.clone();
    public
        .seed_role("retained_rule_reader", &[read(&direct_rule)])
        .await
        .expect("retained rule role");
    public
        .grant_role(&scoped, "retained_rule_reader")
        .await
        .expect("grant retained rule");
    let restarted = public
        .start_replica(
            WyrdTestServer::builder().with_protected_verifiers(vec![restart_config, direct_config]),
        )
        .await
        .expect("protected replica restarts");
    assert!(
        !call(&restarted, &customer, "GET", &path, Value::Null)
            .await
            .0
            .is_success()
    );
    let (status, body) = call(
        &restarted,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/publish",
        json!({"verifier":verifier}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, recovered) = call(&restarted, &customer, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{recovered}");
    assert_eq!(recovered, projection);
    let (status, body) = call(
        &restarted,
        &publisher_jwt,
        "POST",
        "/v1/protected/verifiers/publish",
        json!({"verifier":direct_verifier}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let direct_request = json!({"verifier":direct_verifier, "subject":subject_ref,
        "inputs":{"answer":MARKER, "enabled":true, "items":[], "fault":false}});
    let (status, receipt) = call(
        &restarted,
        &customer,
        "POST",
        "/v1/protected/verifiers/execute",
        direct_request.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let direct_path = format!(
        "/v1/protected/verifiers/results/{}",
        receipt["execution_id"].as_str().expect("direct execution")
    );
    let (status, original) = call(&restarted, scoped_jwt, "GET", &direct_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{original}");
    assert!(
        original["requirements"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|check| check["lineage"]["rule"] == json!(direct_rule)
                && check["lineage"]["direct"] == true)
    );
    let uid = direct_rule.uid.as_ref().expect("rule UID");
    // Deprecation is a fixture state. Restore active status before exercising
    // the registry's active-only deletion route.
    for retired in ["deprecated", "deleted"] {
        let state = if retired == "deprecated" {
            "deprecated"
        } else {
            "active"
        };
        let changed = sqlx::query("UPDATE wyrd.cards SET status = $1 WHERE card_uid = $2")
            .bind(state)
            .bind(uid.as_uuid())
            .execute(&assertion)
            .await
            .expect("set fixture state");
        assert_eq!(changed.rows_affected(), 1);
        if retired == "deleted" {
            let (status, body) = call(
                &restarted,
                &customer,
                "DELETE",
                &format!("/v1/cards/by-uid/Requirement/{uid}"),
                Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, retained) =
            call(&restarted, scoped_jwt, "GET", &direct_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{retired}: {retained}");
        assert_eq!(retained, original);
        let (status, denial) = call(
            &restarted,
            &customer,
            "POST",
            "/v1/protected/verifiers/execute",
            direct_request.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{retired}: {denial}");
        assert_eq!(denial["code"], "WYRD_SPEC_400_VALIDATION", "{denial}");
    }
    public
        .revoke_role(&scoped, "retained_rule_reader")
        .await
        .expect("revoke retired rule");
    assert_result_hidden(&restarted, scoped_jwt, &direct_path).await;
    let (status, retained) = call(&restarted, &customer, "GET", &direct_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{retained}");
    assert_eq!(retained, original);
    let subject_path = format!("/v1/cards/by-uid/Service/{public_subject}");
    let (status, body) = call(&restarted, &customer, "DELETE", &subject_path, Value::Null).await;
    assert!(status.is_success(), "{body}");
    let (status, retained) = call(&restarted, &customer, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{retained}");
    assert_eq!(retained, projection);
    let (status, _) = call(
        &restarted,
        &customer,
        "POST",
        "/v1/protected/verifiers/execute",
        json!({"verifier":verifier, "subject":subject_ref, "inputs":{}}),
    )
    .await;
    assert!(
        !status.is_success(),
        "retired subjects cannot start new runs"
    );
    restarted
        .shutdown()
        .await
        .expect("restarted replica shuts down");
    public.shutdown().await.expect("public shuts down");
    private.shutdown().await.expect("private shuts down");
}
