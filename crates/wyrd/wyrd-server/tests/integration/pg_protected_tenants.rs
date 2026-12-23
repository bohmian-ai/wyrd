//! Same-server isolation of protected executions and retained evidence.

use std::fs;

use axum::http::StatusCode;
use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use wyrd_client::Bifrost;
use wyrd_server::config::ProtectedVerifierConfig;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::TaskId;
use wyrd_testing::verification::VerificationFixture;
use wyrd_testing::{Bootstrap, WyrdTestServer};

use super::pg_protected_requirements::{call, register};
use super::pg_requirements::cards;

const CUSTOMER: &str = "CUSTOMER_EVIDENCE_4e52";
const PRIVATE: &str = "PRIVATE_FINDING_92af";
const PRIVATE_LOG: &str = "PRIVATE_LOG_132d";
const CUSTOMER_LOG: &str = "CUSTOMER_LOG_012a";
const PRIVATE_ASSET: &str = "PRIVATE_ASSET_008d";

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

async fn sql(server: &WyrdTestServer, token: &str, statement: &str) -> Vec<Value> {
    let client = cards(server.base_url().expect("URL"), token);
    Bifrost::query_only(&client)
        .sql_as(statement, &[])
        .await
        .expect("authorized query")
}

async fn log_record(server: &WyrdTestServer, token: &str, body: &str) {
    let time = chrono::Utc::now().timestamp_nanos_opt().expect("timestamp");
    let (status, result) = call(
        server,
        token,
        "POST",
        "/v1/logs",
        json!({"resourceLogs":[{"scopeLogs":[{"logRecords":[{
            "timeUnixNano":time.to_string(), "severityText":"INFO", "body":{"stringValue":body}
        }]}]}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(
        result["partialSuccess"]["rejectedLogRecords"].is_null()
            || result["partialSuccess"]["rejectedLogRecords"] == "0",
        "{result}"
    );
}

async fn asset(server: &WyrdTestServer, token: &str, title: &str) -> String {
    let (status, result) = call(
        server, token, "POST", "/v1/analytics/assets",
        json!({"title":title,"definition":{"kind":"query","spec":{
            "sql":"SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.traces.spans",
            "parameters":[{"binding":"variable","name":"n","value_type":"integer","default":7}]
        }}}),
    ).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    result["summary"]["id"]
        .as_str()
        .expect("asset ID")
        .to_owned()
}

async fn platform_session(server: &WyrdTestServer) -> String {
    let root = server
        .initialize_platform_root()
        .await
        .expect("platform root");
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        )
        .append_pair("subject_token", secrecy::ExposeSecret::expose_secret(&root))
        .append_pair("subject_token_type", "urn:wyrd:oauth:token-type:api_key")
        .finish();
    let response = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/platform/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .expect("exchange request"),
        )
        .await
        .expect("exchange response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("exchange body");
    let result: Value = serde_json::from_slice(&bytes).expect("exchange JSON");
    assert_eq!(status, StatusCode::OK, "platform exchange failed");
    result["access_token"]
        .as_str()
        .expect("platform session")
        .to_owned()
}

async fn platform_search(
    server: &WyrdTestServer,
    session: &str,
    query: Value,
) -> (StatusCode, Value) {
    let response = server
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/platform/telemetry/traces/search")
                .header("x-wyrd-access-token", format!("Bearer {session}"))
                .header("content-type", "application/json")
                .body(Body::from(query.to_string()))
                .expect("search request"),
        )
        .await
        .expect("search response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 8 << 20)
        .await
        .expect("search body");
    (status, serde_json::from_slice(&bytes).expect("search JSON"))
}

/// A real private report and its feedback live beside a customer's protected
/// binding on the same server. The customer supplies evidence that changes the
/// verdict and can read their own ordinary evidence, while native private
/// details, feedback and tenant data remain inaccessible.
#[tokio::test(flavor = "current_thread")]
async fn same_server_protected_evidence_and_feedback_are_tenant_scoped() {
    const TRACE: &str = "5bf92f3577b34da6a3ce929d0e0e4747";

    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .with_requirement_writes()
        .with_server_trace_self_collection_for_test()
        .start_bound()
        .await
        .expect("server");
    let other = server
        .seed_tenant("protected-customer")
        .await
        .expect("second tenant");
    let Bootstrap::User {
        jwt: private_token, ..
    } = server
        .bootstrap_user("private-operator", &["admin", "editor"])
        .await
        .expect("operator")
    else {
        panic!("user")
    };
    let private_executor = server
        .bootstrap_user("private-executor", &["editor"])
        .await
        .expect("private executor");
    let publisher = server
        .bootstrap_user_in_tenant(other, "publisher", &["editor"])
        .await
        .expect("publisher");
    let customer = server
        .bootstrap_user_in_tenant(other, "customer", &["admin"])
        .await
        .expect("customer");
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("private fixture");
    let (private_subject, _) = fixture
        .service("private-service")
        .await
        .expect("private subject");
    let source = format!(
        "def run(value):\n    return {{'format':'code_review','version':1,'summary':value,'coverage':{{'complete':True,'limitations':[]}},'findings':[{{'id':'F-1','severity':'medium','confidence':'high','title':'{PRIVATE}','explanation':'A private finding.','locations':[],'evidence':[],'remediation':None}}]}}\n"
    );
    let native = fixture.verifier("private-review", &json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[{"id":"review","action":{"kind":"code","entrypoint":"run",
            "inputs":{"value":"inputs.answer"},"source":{"inline":source}}}],
        "requirements":[{"id":"private-check","statement":"The answer is valid.",
            "check":{"kind":"assert","path":"steps.review.output.summary","operator":"equals","expected":CUSTOMER}}]
    })).await.expect("private verifier");
    let public_fixture = VerificationFixture::provision(server.state(), other)
        .await
        .expect("customer fixture");
    let (public_subject, _) = public_fixture
        .service("customer-service")
        .await
        .expect("customer subject");
    let ordinary = public_fixture.verifier("customer-evidence", &json!({
        "inputs":{"answer":{"type":"json"}},
        "requirements":[{"id":"answer","statement":"The customer answer is valid.",
            "check":{"kind":"assert","path":"inputs.answer","operator":"equals","expected":CUSTOMER}}]
    })).await.expect("ordinary verifier");
    let rule = register(
        &server,
        jwt(&publisher),
        "customer-rule",
        json!({
            "apiVersion":"wyrd/v1","kind":"Requirement",
            "metadata":{"name":"customer-rule","version":"1.0.0"},
            "spec":{"statement":"The answer is valid."}
        }),
    )
    .await;
    let verifier: CardRef = serde_json::from_value(json!({
        "kind":"Verifier","name":"protected-review","version":"1.0.0",
        "uid":CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UID")
    }))
    .expect("public identity");
    let run_file = token_file(jwt(&private_executor));
    let inspect_file = token_file(&private_token);
    let config = ProtectedVerifierConfig {
        tenant: other,
        verifier: verifier.clone(),
        origin: server.base_url().expect("URL").to_owned(),
        private_verifier: native.clone(),
        private_subject,
        execution_token_file: run_file.path().to_owned(),
        inspection_token_file: inspect_file.path().to_owned(),
        publishers: vec![publisher.id()],
        inspectors: vec![publisher.id()],
        public_checks: [(
            TaskId::new("private-check").expect("private check"),
            TaskId::new("review").expect("public check"),
        )]
        .into(),
        requirements: wyrd_spec::card::requirement::RequirementSelection {
            requirement_sets: vec![],
            requirements: vec![rule.clone()],
        },
        public_rule_checks: [(TaskId::new("review").expect("public check"), rule)].into(),
    };
    let replica = server
        .start_bound_replica(
            WyrdTestServer::builder()
                .with_server_trace_self_collection_for_test()
                .with_protected_verifiers(vec![config]),
        )
        .await
        .expect("protected replica");
    let (status, published) = call(
        &replica,
        jwt(&publisher),
        "POST",
        "/v1/protected/verifiers/publish",
        json!({"verifier":verifier}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{published}");
    let mut receipts = Vec::new();
    for (answer, verdict) in [(CUSTOMER, "passed"), ("wrong-customer-answer", "failed")] {
        let (status, receipt) = call(&replica, jwt(&customer), "POST",
            "/v1/protected/verifiers/execute", json!({
                "verifier":verifier,
                "subject":{"kind":"Service","name":"customer-service","version":"1.0.0","uid":public_subject},
                "inputs":{"answer":answer}
            })).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let id = receipt["execution_id"]
            .as_str()
            .expect("public execution ID");
        let path = format!("/v1/protected/verifiers/results/{id}");
        let (status, result) = call(&replica, jwt(&customer), "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        if result["verdict"] != verdict {
            let pool = server
                .pg_fixture()
                .superuser_pool()
                .expect("assertion pool");
            let native_id: uuid::Uuid = sqlx::query_scalar(
                "SELECT private_execution_id FROM wyrd.protected_execution_results \
                 WHERE data_tenant_id = $1 AND execution_id = $2",
            )
            .bind(other.as_uuid())
            .bind(uuid::Uuid::parse_str(id).expect("UUID"))
            .fetch_one(&pool)
            .await
            .expect("private correlation");
            server
                .flush_bifrost()
                .await
                .expect("flush private execution");
            let (_, details) = call(
                &server,
                &private_token,
                "GET",
                &format!("/v1/verification/executions/{native_id}/details"),
                Value::Null,
            )
            .await;
            panic!("unexpected protected verdict: {result}; operator details: {details}");
        }
        assert!(!result.to_string().contains(PRIVATE));
        let (status, denied) = call(&replica, &private_token, "GET", &path, Value::Null).await;
        assert!(!status.is_success(), "other tenant read result: {denied}");
        receipts.push(id.to_owned());
    }
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("assertion pool");
    let native_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT private_execution_id FROM wyrd.protected_execution_results \
         WHERE data_tenant_id = $1 AND execution_id = $2",
    )
    .bind(other.as_uuid())
    .bind(uuid::Uuid::parse_str(&receipts[0]).expect("UUID"))
    .fetch_one(&pool)
    .await
    .expect("private correlation");
    server
        .flush_bifrost()
        .await
        .expect("flush private execution");
    let feedback = format!("/v1/verification/executions/{native_id}/feedback");
    let save = json!({"target":{"step":"review","finding":"F-1"},
        "assessment":"correct","note":"PRIVATE_FEEDBACK_6c5d"});
    let (status, saved) = call(&server, &private_token, "PUT", &feedback, save.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["note"], "PRIVATE_FEEDBACK_6c5d");
    let read = format!("{feedback}?step=review&finding=F-1");
    let (status, page) = call(&server, &private_token, "GET", &read, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["mine"]["note"], "PRIVATE_FEEDBACK_6c5d");
    for (method, path, body) in [
        ("GET", read.clone(), Value::Null),
        ("PUT", feedback.clone(), save),
        (
            "GET",
            format!(
                "/v1/verification/executions/{}/feedback?step=review&finding=F-1",
                receipts[0]
            ),
            Value::Null,
        ),
    ] {
        let (status, denied) = call(&replica, jwt(&customer), method, &path, body).await;
        assert!(
            !status.is_success(),
            "customer accessed private feedback: {denied}"
        );
        assert!(!denied.to_string().contains("PRIVATE_"));
    }

    // A normal customer-owned execution retains its supplied input. This
    // control distinguishes the private source boundary from a blanket denial.
    let (status, ordinary_result) = call(
        &replica,
        jwt(&customer),
        "POST",
        "/v1/verification/execute",
        json!({"verifier_card_uid":ordinary,"card_uid":public_subject,
            "inputs":{"answer":{"kind":"json","value":CUSTOMER}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ordinary_result}");
    let ordinary_id = ordinary_result["execution_id"]
        .as_str()
        .expect("ordinary execution");
    replica
        .flush_bifrost()
        .await
        .expect("flush customer evidence");
    server.flush_bifrost().await.expect("flush evidence");
    let inputs = sql(&replica, jwt(&customer), &format!(
        "SELECT to_json(inputs) AS inputs FROM bifrost.verification.execution_inputs WHERE execution_id = '{ordinary_id}'"
    )).await;
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert!(inputs[0].to_string().contains(CUSTOMER), "{inputs:?}");
    assert!(!inputs[0].to_string().contains(PRIVATE));

    server
        .ensure_traces_spans_table_for_test(other)
        .await
        .expect("customer spans");
    log_record(&server, &private_token, PRIVATE_LOG).await;
    log_record(&replica, jwt(&customer), CUSTOMER_LOG).await;
    let private_asset = asset(&server, &private_token, PRIVATE_ASSET).await;
    let customer_asset = asset(&replica, jwt(&customer), "customer asset").await;
    server.flush_bifrost().await.expect("flush logs");
    replica.flush_bifrost().await.expect("flush customer logs");
    let private_logs = sql(
        &server,
        &private_token,
        "SELECT body_text FROM bifrost.logs.records",
    )
    .await;
    let customer_logs = sql(
        &replica,
        jwt(&customer),
        "SELECT body_text FROM bifrost.logs.records",
    )
    .await;
    assert_eq!(private_logs, vec![json!({"body_text":PRIVATE_LOG})]);
    assert_eq!(customer_logs, vec![json!({"body_text":CUSTOMER_LOG})]);
    let (status, own) = call(
        &replica,
        jwt(&customer),
        "GET",
        "/v1/analytics/assets",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["assets"][0]["id"], customer_asset);
    assert!(own["next_cursor"].is_null(), "{own}");
    let (status, denied) = call(
        &replica,
        jwt(&customer),
        "GET",
        &format!("/v1/analytics/assets/{private_asset}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    assert!(!denied.to_string().contains(PRIVATE_ASSET));
    let (status, operator) = call(
        &server,
        &private_token,
        "GET",
        &format!("/v1/analytics/assets/{private_asset}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{operator}");
    assert!(operator.to_string().contains(PRIVATE_ASSET));

    // A sampled, explicitly identified request has a platform diagnostic
    // record, readable by the operator and inaccessible to the tenant.
    let session = platform_session(&server).await;
    let from = chrono::Utc::now();
    let response = replica.oneshot_authenticated(jwt(&customer), Request::builder()
        .method("POST").uri("/v1/protected/verifiers/execute")
        .header("content-type", "application/json")
        .header("traceparent", format!("00-{TRACE}-00f067aa0ba902b7-01"))
        .body(Body::from(json!({"verifier":verifier,
            "subject":{"kind":"Service","name":"customer-service","version":"1.0.0","uid":public_subject},
            "inputs":{"answer":CUSTOMER}}).to_string())).expect("trace request"))
        .await.expect("trace response");
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .expect("trace response body");
    replica
        .flush_bifrost()
        .await
        .expect("flush replica diagnostics");
    server.flush_bifrost().await.expect("flush diagnostics");
    let query = json!({"from":from, "operation":"request", "limit":200});
    let (status, traces) = platform_search(&server, &session, query.clone()).await;
    assert_eq!(status, StatusCode::OK, "{traces}");
    assert!(
        traces["traces"]
            .as_array()
            .expect("traces")
            .iter()
            .any(|trace| trace["trace_id"] == TRACE),
        "missing protected request: {traces}"
    );
    assert!(!traces.to_string().contains(PRIVATE));
    let (status, denied) = call(
        &replica,
        jwt(&customer),
        "POST",
        "/platform/telemetry/traces/search",
        query,
    )
    .await;
    assert!(
        !status.is_success(),
        "tenant accessed platform traces: {denied}"
    );
    assert!(!denied.to_string().contains(TRACE));

    replica.shutdown().await.expect("replica stops");
    server.shutdown().await.expect("server stops");
}
