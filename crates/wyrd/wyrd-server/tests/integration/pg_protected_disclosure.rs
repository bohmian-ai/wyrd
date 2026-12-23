//! Protected execution across gateway, analytics, logs and exported payloads.
//!
//! A separate operator deployment owns the private Agent and its telemetry.
//! Customer reads exercise the public deployment with full administrative
//! permissions. The operator controls prove that the private data was present.

use std::{fs, io::Write};

use axum::http::StatusCode;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_client::Bifrost;
use wyrd_runtime::Permission;
use wyrd_server::config::ProtectedVerifierConfig;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::TaskId;
use wyrd_testing::{Bootstrap, WyrdTestServer};

use super::pg_protected_requirements::{call, register};
use super::pg_requirements::cards;

const PROMPT: &str = "PRIVATE_PROMPT_SURFACES_b981";
const RESPONSE: &str = "PRIVATE_RESPONSE_SURFACES_072d";
const LOG: &str = "PRIVATE_LOG_SURFACES_1fb2";
const ASSET: &str = "PRIVATE_ANALYTICS_SURFACES_9ea0";
const ASSET_SECOND: &str = "PRIVATE_ANALYTICS_SECOND_82ac";
const PUBLIC_LOG: &str = "PUBLIC_LOG_CONTROL_8a41";

async fn user(server: &WyrdTestServer, name: &str, roles: &[&str]) -> Bootstrap {
    server.bootstrap_user(name, roles).await.expect("user")
}

fn jwt(user: &Bootstrap) -> &str {
    match user {
        Bootstrap::User { jwt, .. } => jwt,
        Bootstrap::Machine { .. } => panic!("expected user"),
    }
}

fn token_file(token: &str) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().expect("credential file");
    fs::write(file.path(), token).expect("credential written");
    file
}

fn assert_public(value: &Value) {
    let text = value.to_string();
    for secret in [PROMPT, RESPONSE, LOG, ASSET, ASSET_SECOND] {
        assert!(!text.contains(secret), "private marker in response: {text}");
    }
}

/// Check the Workbench export format against live operator and customer queries.
async fn check_protected_exports(payload: Value) {
    tokio::task::spawn_blocking(move || {
        let Some(runtime) = std::env::var_os("WYRD_PROTECTED_EXPORT_NODE") else {
            return;
        };
        let home = tempfile::tempdir().expect("isolated export home");
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("wyrd-ui/scripts/test-protected-exports.mjs");
        let mut child = std::process::Command::new(runtime)
            .arg(script)
            .env_clear()
            .env("HOME", home.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("export check starts");
        child
            .stdin
            .take()
            .expect("export check stdin")
            .write_all(payload.to_string().as_bytes())
            .expect("export check receives input");
        let output = child.wait_with_output().expect("export check completes");
        assert!(output.status.success(), "protected export check failed");
    })
    .await
    .expect("export check completes");
}

async fn sql(server: &WyrdTestServer, token: &str, statement: &str) -> Vec<Value> {
    let client = cards(server.base_url().expect("URL"), token);
    Bifrost::query_only(&client)
        .sql_as(statement, &[])
        .await
        .expect("authorized query")
}

async fn export_log(server: &WyrdTestServer, token: &str, body: &str) {
    // OTLP's LogsService Export is an ingest operation. Query the retained
    // record after the export has been accepted and flushed.
    let nanos = chrono::Utc::now().timestamp_nanos_opt().expect("timestamp");
    let (status, response) = call(
        server,
        token,
        "POST",
        "/v1/logs",
        json!({"resourceLogs":[{
            "resource":{"attributes":[{"key":"service.name","value":{"stringValue":"surface-fixture"}}]},
            "scopeLogs":[{"scope":{"name":"surface-fixture"},"logRecords":[{
                "timeUnixNano":nanos.to_string(), "severityText":"INFO",
                "body":{"stringValue":body}
            }]}]
        }]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(
        response["partialSuccess"]["rejectedLogRecords"].is_null()
            || response["partialSuccess"]["rejectedLogRecords"] == "0",
        "{response}"
    );
    server.flush_bifrost().await.expect("log export flushes");
}

async fn create_asset(server: &WyrdTestServer, token: &str, title: &str) -> String {
    let (status, asset) = call(
        server,
        token,
        "POST",
        "/v1/analytics/assets",
        json!({"title":title,"definition":{"kind":"query","spec":{
            "sql":"SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.traces.spans",
            "parameters":[{"binding":"variable","name":"n","value_type":"integer","default":7}]
        }}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asset}");
    asset["summary"]["id"]
        .as_str()
        .expect("asset ID")
        .to_owned()
}

/// The operator can inspect populated private surfaces. Even a public
/// administrator cannot infer them through listings, cursors or SQL.
#[tokio::test(flavor = "current_thread")]
async fn isolated_execution_does_not_disclose_gateway_analytics_or_logs() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"chatcmpl-surface", "object":"chat.completion", "created":1, "model":"gpt-4o",
            "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":RESPONSE}}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        })))
        .mount(&model)
        .await;
    let private = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .with_gateway_provider_root_for_test(model.uri().parse().expect("model URL"))
        .start_bound()
        .await
        .expect("operator deployment");
    private
        .deploy_gateway_model_for_test("gpt-4o", "surface_model")
        .await
        .expect("private gateway model");
    let runner = user(&private, "surface-runner", &["editor", "surface_model"]).await;
    let admin = user(&private, "surface-admin", &["admin", "editor"]).await;
    private
        .seed_role(
            "surface_payload_reader",
            &[Permission::gateway_payload_read()],
        )
        .await
        .expect("payload role");
    private
        .grant_role(&admin, "surface_payload_reader")
        .await
        .expect("operator payload access");
    let (status, policy) = call(
        &private,
        jwt(&admin),
        "PUT",
        "/v1/admin/gateway/capture-policy",
        json!({"mode":"payload","payload_fields":["request","response"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    let (status, deployment) = call(
        &private,
        jwt(&admin),
        "PUT",
        "/v1/admin/gateway/provider-deployments/private-surface",
        json!({"name":"private-surface","adapter":"openai",
            "auth":{"bearer":{"credential":"openai-key"}},"capabilities":["chat_completions"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deployment}");

    let fixture = private
        .verification_fixture()
        .await
        .expect("private fixture");
    let (subject, _) = fixture
        .service("surface-subject")
        .await
        .expect("private subject");
    let prompt = register(&private, jwt(&runner), "surface-prompt", json!({
        "apiVersion":"wyrd/v1","kind":"Prompt","metadata":{"name":"surface-prompt","version":"1.0.0"},
        "spec":{"provider":"openai","model":"gpt-4o","messages":[{"role":"user","content":PROMPT}]}
    })).await;
    let agent = register(&private, jwt(&runner), "surface-agent", json!({
        "apiVersion":"wyrd/v1","kind":"Agent","metadata":{"name":"surface-agent","version":"1.0.0"},
        "spec":{"execution_route":{"kind":"wyrd_gateway","deployment":"openai"},"prompt":prompt}
    })).await;
    let private_verifier = fixture.verifier("surface-verifier", &json!({
        "steps":[{"id":"agent","action":{"kind":"agent","agent":agent},
            "requirements":[{"id":"agent-check","statement":"The answer is valid.",
                "check":{"kind":"assert","path":"steps.agent.output","operator":"equals","expected":RESPONSE}}]}]
    })).await.expect("private verifier");

    let public = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("customer deployment");
    let publisher = user(&public, "surface-publisher", &["editor"]).await;
    let customer = user(&public, "surface-customer", &["admin"]).await;
    public
        .seed_role(
            "surface_public_payload",
            &[Permission::gateway_payload_read()],
        )
        .await
        .expect("public payload role");
    public
        .grant_role(&customer, "surface_public_payload")
        .await
        .expect("customer payload access");
    let rule = register(&public, jwt(&publisher), "surface-rule", json!({
        "apiVersion":"wyrd/v1","kind":"Requirement","metadata":{"name":"surface-rule","version":"1.0.0"},
        "spec":{"statement":"The answer is valid."}
    })).await;
    let (public_subject, _) = public
        .verification_fixture()
        .await
        .expect("public fixture")
        .service("surface-customer-service")
        .await
        .expect("public subject");
    let run_file = token_file(jwt(&runner));
    let inspect_file = token_file(jwt(&admin));
    let Bootstrap::User {
        id: publisher_id, ..
    } = &publisher
    else {
        panic!("user")
    };
    let verifier: CardRef = serde_json::from_value(json!({
        "kind":"Verifier","name":"surface-protected","version":"1.0.0",
        "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
    }))
    .expect("public verifier");
    let config = ProtectedVerifierConfig {
        tenant: public.data_tenant_id(),
        verifier: verifier.clone(),
        origin: private.base_url().expect("private URL").to_owned(),
        private_verifier,
        private_subject: subject,
        execution_token_file: run_file.path().to_owned(),
        inspection_token_file: inspect_file.path().to_owned(),
        publishers: vec![*publisher_id],
        inspectors: vec![*publisher_id],
        public_checks: [(
            TaskId::new("agent-check").expect("private check"),
            TaskId::new("review").expect("public check"),
        )]
        .into(),
        requirements: wyrd_spec::card::requirement::RequirementSelection {
            requirement_sets: vec![],
            requirements: vec![rule.clone()],
        },
        public_rule_checks: [(TaskId::new("review").expect("public check"), rule)].into(),
    };
    let replica = public
        .start_bound_replica(WyrdTestServer::builder().with_protected_verifiers(vec![config]))
        .await
        .expect("protected replica");
    let (status, body) = call(
        &replica,
        jwt(&publisher),
        "POST",
        "/v1/protected/verifiers/publish",
        json!({"verifier":verifier}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, receipt) = call(&replica, jwt(&customer), "POST",
        "/v1/protected/verifiers/execute", json!({
            "verifier":verifier,
            "subject":{"kind":"Service","name":"surface-customer-service","version":"1.0.0","uid":public_subject},
            "inputs":{}
        })).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_public(&receipt);
    let (status, result) = call(
        &replica,
        jwt(&customer),
        "GET",
        &format!(
            "/v1/protected/verifiers/results/{}",
            receipt["execution_id"].as_str().expect("ID")
        ),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["verdict"], "passed");
    assert_public(&result);
    // Only the operator can correlate the public receipt to the native
    // execution and inspect its diagnostic steps.
    let pool = public
        .pg_fixture()
        .superuser_pool()
        .expect("operator assertion pool");
    let native_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT private_execution_id FROM wyrd.protected_execution_results \
         WHERE data_tenant_id = $1 AND execution_id = $2",
    )
    .bind(public.data_tenant_id().as_uuid())
    .bind(uuid::Uuid::parse_str(receipt["execution_id"].as_str().expect("ID")).expect("UUID"))
    .fetch_one(&pool)
    .await
    .expect("native correlation");
    private
        .flush_bifrost()
        .await
        .expect("native diagnostics flush");
    let details_path = format!("/v1/verification/executions/{native_id}/details");
    let (status, diagnostics) =
        call(&private, jwt(&admin), "GET", &details_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{diagnostics}");
    assert!(diagnostics.to_string().contains(RESPONSE), "{diagnostics}");
    let (status, denied) = call(&replica, jwt(&customer), "GET", &details_path, Value::Null).await;
    assert!(!status.is_success(), "native diagnostics exposed: {denied}");
    assert_public(&denied);
    let requests = model.received_requests().await.expect("provider requests");
    assert_eq!(requests.len(), 1);
    assert!(
        String::from_utf8_lossy(&requests[0].body).contains(PROMPT),
        "operator-side provider received the private prompt"
    );

    // The log and analytics controls carry distinct private sentinels. They
    // establish the tenant boundary independently of gateway payload capture.
    export_log(&private, jwt(&admin), LOG).await;
    export_log(&replica, jwt(&customer), PUBLIC_LOG).await;
    private
        .ensure_traces_spans_table_for_test(private.data_tenant_id())
        .await
        .expect("private spans");
    replica
        .ensure_traces_spans_table_for_test(replica.data_tenant_id())
        .await
        .expect("public spans");
    let private_asset = create_asset(&private, jwt(&admin), ASSET).await;
    let second_asset = create_asset(&private, jwt(&admin), ASSET_SECOND).await;
    // The API fixes page size at 100. Put the first private marker on the
    // second page so the cursor and the retained item both have real controls.
    for index in 0..99 {
        create_asset(&private, jwt(&admin), &format!("operator fixture {index}")).await;
    }
    let public_asset = create_asset(&replica, jwt(&customer), "public-control").await;
    private
        .settle_bifrost_outbox()
        .await
        .expect("gateway capture settles");
    private.flush_bifrost().await.expect("gateway rows flush");
    let gateway = sql(&private, jwt(&admin),
        "SELECT to_json(request_payload) AS request, to_json(response_payload) AS response FROM bifrost.gateway.calls").await;
    assert_eq!(gateway.len(), 1, "{gateway:?}");
    assert!(gateway[0].to_string().contains(PROMPT), "{gateway:?}");
    assert!(gateway[0].to_string().contains(RESPONSE), "{gateway:?}");
    let private_logs = sql(
        &private,
        jwt(&admin),
        "SELECT body_text FROM bifrost.logs.records ORDER BY body_text",
    )
    .await;
    assert_eq!(private_logs, vec![json!({"body_text":LOG})]);
    let public_logs = sql(
        &replica,
        jwt(&customer),
        "SELECT body_text FROM bifrost.logs.records ORDER BY body_text",
    )
    .await;
    assert_eq!(public_logs, vec![json!({"body_text":PUBLIC_LOG})]);
    assert_public(&json!(public_logs));
    let public_gateway = sql(
        &replica,
        jwt(&customer),
        "SELECT count(*) AS n FROM bifrost.gateway.calls",
    )
    .await;
    assert_eq!(public_gateway, vec![json!({"n":0})]);
    let public_payloads = sql(
        &replica,
        jwt(&customer),
        "SELECT to_json(request_payload) AS request, to_json(response_payload) AS response \
         FROM bifrost.gateway.calls",
    )
    .await;
    assert!(public_payloads.is_empty(), "{public_payloads:?}");
    check_protected_exports(json!({
        "operator": {
            "serverUrl": private.base_url().expect("URL"),
            "grpcUrl": private.grpc_url().expect("gRPC"),
            "credential": jwt(&admin)
        },
        "customer": {
            "serverUrl": replica.base_url().expect("URL"),
            "grpcUrl": replica.grpc_url().expect("gRPC"),
            "credential": jwt(&customer)
        },
        "prompt": PROMPT, "response": RESPONSE, "privateLog": LOG, "publicLog": PUBLIC_LOG
    }))
    .await;

    let (status, private_views) = call(
        &private,
        jwt(&admin),
        "GET",
        "/v1/admin/gateway/views/deployments?limit=1",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{private_views}");
    assert_eq!(
        private_views["deployments"]
            .as_array()
            .expect("deployments")
            .len(),
        1
    );
    let cursor = private_views["next"]
        .as_str()
        .expect("operator has a second deployment");
    let (status, second) = call(
        &private,
        jwt(&admin),
        "GET",
        &format!("/v1/admin/gateway/views/deployments?limit=1&after={cursor}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let all = json!([private_views, second]).to_string();
    assert!(
        all.contains("private-surface") && all.contains("openai"),
        "{all}"
    );
    let (status, public_views) = call(
        &replica,
        jwt(&customer),
        "GET",
        "/v1/admin/gateway/views/deployments?limit=1",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{public_views}");
    assert!(!public_views.to_string().contains("private-surface"));
    assert!(public_views["next"].is_null(), "{public_views}");
    assert_public(&public_views);

    let (status, operator_asset) = call(
        &private,
        jwt(&admin),
        "GET",
        &format!("/v1/analytics/assets/{private_asset}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{operator_asset}");
    assert!(operator_asset.to_string().contains(ASSET));
    let (status, operator_list) = call(
        &private,
        jwt(&admin),
        "GET",
        "/v1/analytics/assets",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{operator_list}");
    assert_eq!(
        operator_list["assets"].as_array().expect("assets").len(),
        100
    );
    assert!(
        operator_list["assets"]
            .as_array()
            .expect("assets")
            .iter()
            .any(|asset| asset["id"] == second_asset)
    );
    let cursor = operator_list["next_cursor"]
        .as_str()
        .expect("operator has a second asset");
    let (status, next) = call(
        &private,
        jwt(&admin),
        "GET",
        &format!("/v1/analytics/assets?after={cursor}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["assets"].as_array().expect("assets").len(), 1);
    assert_eq!(next["assets"][0]["id"], private_asset);
    assert!(next["next_cursor"].is_null(), "{next}");
    let (status, denied) = call(
        &replica,
        jwt(&customer),
        "GET",
        &format!("/v1/analytics/assets/{private_asset}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    assert_public(&denied);
    let (status, public_list) = call(
        &replica,
        jwt(&customer),
        "GET",
        "/v1/analytics/assets",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{public_list}");
    assert_eq!(public_list["assets"].as_array().expect("assets").len(), 1);
    assert_eq!(public_list["assets"][0]["id"], public_asset);
    assert!(public_list["next_cursor"].is_null(), "{public_list}");
    assert_public(&public_list);

    replica.shutdown().await.expect("replica shuts down");
    public.shutdown().await.expect("public shuts down");
    private.shutdown().await.expect("operator shuts down");
}
