//! Requirements through the public client and native verification routes.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use secrecy::SecretString;
use serde_json::json;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::cards::{BundleMode, CardSelector, Cards};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_runtime::Permission;
use wyrd_spec::auth::{CardPermissionScope, PermissionScope};
use wyrd_spec::card::requirement::RequirementSelection;
use wyrd_spec::verification::execution::RequirementHistoryRequest;
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// The closed kind decoder used by clients before Requirement Cards existed.
#[derive(Debug, serde::Deserialize)]
enum LegacyCardKind {
    Data,
    Model,
    Experiment,
    Prompt,
    Agent,
    Verifier,
    Service,
    Policy,
    Mcp,
    Audit,
    Artifact,
    Trigger,
    Operator,
    Source,
    Repository,
    External,
}

#[test]
fn requirement_writes_require_a_rollout_gate() {
    assert!(!wyrd_server::config::WyrdServerConfig::default().allow_requirement_writes);
    assert!(serde_json::from_value::<LegacyCardKind>(json!("Verifier")).is_ok());
    for kind in ["Requirement", "RequirementSet"] {
        assert!(serde_json::from_value::<LegacyCardKind>(json!(kind)).is_err());
    }
}

/// Connect the same client used by applications to one tenant.
pub(super) fn cards(url: &str, token: &str) -> WyrdClient {
    let config = ClientConfig {
        http: HttpConfig {
            base_url: url.to_owned(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from(token.to_owned())),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    WyrdClient::from_parts(auth, transport, config.grpc)
}

/// Declare a single external graph node through the public HTTP surface.
pub(super) async fn declare(
    server: &WyrdTestServer,
    jwt: &str,
    key: &str,
    submission: serde_json::Value,
) -> axum::http::StatusCode {
    server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method("POST")
                .uri("/v1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("idempotency-key", key)
                .body(Body::from(json!({"submissions":[submission]}).to_string()))
                .expect("request"),
        )
        .await
        .expect("response")
        .status()
}

/// Read a stored execution as the current principal.
async fn read_status(server: &WyrdTestServer, jwt: &str, path: &str) -> axum::http::StatusCode {
    server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response")
        .status()
}

/// The default deployment keeps old inline declarations working while refusing
/// writes that an older reader cannot decode.
#[tokio::test(flavor = "current_thread")]
async fn rollout_gate_refuses_new_kinds_and_preserves_inline_verifiers() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("legacy-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("expected user");
    };
    let rule = json!({"apiVersion":"wyrd/v1", "kind":"Requirement",
        "metadata":{"name":"new-rule", "version":"1.0.0"},
        "spec":{"statement":"A new rule."}});
    assert!(
        !declare(&server, &jwt, "disabled-rule", rule)
            .await
            .is_success()
    );
    let inline = json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
    "metadata":{"name":"legacy-inline", "version":"1.0.0"},
    "spec":{"inputs":{"answer":{"type":"json"}}, "requirements":[{
        "id":"check", "statement":"An answer exists.",
        "check":{"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}
    }]}});
    assert!(
        declare(&server, &jwt, "legacy-inline", inline)
            .await
            .is_success()
    );
    server.shutdown().await.expect("server shuts down");
}

/// An external pin remains external even when a submitted sibling has the
/// same identity. Once the external Card exists, duplicate members collapse.
#[tokio::test(flavor = "current_thread")]
async fn external_requirement_pin_does_not_bind_to_submitted_sibling() {
    let capture = wyrd_testing::StatementCapture::installed(&["resolve_http"]);
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("mixed-requirements-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("expected user")
    };
    let identity = json!({"kind":"Requirement", "name":"shared-rule", "version":"1.0.0"});
    let rule = json!({"apiVersion":"wyrd/v1", "kind":"Requirement",
        "metadata":{"name":"shared-rule", "version":"1.0.0"},
        "spec":{"statement":"A shared rule."}});
    let set = json!({"apiVersion":"wyrd/v1", "kind":"RequirementSet",
        "metadata":{"name":"shared-set", "version":"1.0.0"},
        "spec":{"members":[{"sibling":identity}, identity, {"sibling":identity}]}});
    let submit = |key: &'static str| {
        Request::builder()
            .method("POST")
            .uri("/v1/cards")
            .header(header::CONTENT_TYPE, "application/json")
            .header("idempotency-key", key)
            .body(Body::from(json!({"submissions":[rule, set]}).to_string()))
            .expect("request")
    };
    let response = server
        .oneshot_authenticated(&jwt, submit("missing-external-rule"))
        .await
        .expect("response");
    assert!(!response.status().is_success());
    assert!(
        declare(&server, &jwt, "existing-external-rule", rule.clone())
            .await
            .is_success()
    );
    let response = server
        .oneshot_authenticated(&jwt, submit("existing-external-and-sibling"))
        .await
        .expect("response");
    assert!(response.status().is_success());
    let client = cards(server.base_url().expect("server URL"), &jwt);
    let registry = Cards::connect_with(&client).await.expect("cards connect");
    let selection: RequirementSelection = serde_json::from_value(json!({
        "requirement_sets":[{"kind":"RequirementSet", "name":"shared-set", "version":"1.0.0"}]
    }))
    .expect("selection");
    let manifest = registry
        .resolve_requirements(&selection)
        .await
        .expect("set resolves");
    assert_eq!(manifest.requirements.len(), 1);
    assert_eq!(capture.take_touching(&["wyrd.cards"]).len(), 2);

    // Each occurrence selects one set and expands one member, even when
    // PostgreSQL returns one distinct set row and the manifest deduplicates it.
    let mut repeated = RequirementSelection {
        requirement_sets: vec![manifest.requirement_sets[0].clone(); 500],
        requirements: vec![],
    };
    let exact = registry
        .resolve_requirements(&repeated)
        .await
        .expect("1,000 references including expansion");
    assert_eq!(exact, manifest);
    assert_eq!(capture.take_touching(&["wyrd.cards"]).len(), 2);
    repeated
        .requirements
        .push(manifest.requirements[0].reference.clone());
    assert!(registry.resolve_requirements(&repeated).await.is_err());
    assert_eq!(
        capture.take_touching(&["wyrd.cards"]).len(),
        1,
        "refuse 1,001 references before querying members"
    );
    repeated.requirements.clear();
    repeated.requirement_sets[499].uid = manifest.requirements[0].reference.uid.clone();
    assert!(registry.resolve_requirements(&repeated).await.is_err());
    server.shutdown().await.expect("server shuts down");
}

/// A composite pins one rule through two sets and directly. Actual executions
/// keep distinct check IDs and their sources, and another tenant cannot use the pins.
#[tokio::test(flavor = "current_thread")]
async fn composite_resolution_execution_and_history_are_tenant_scoped() {
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("bound server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("requirements-author", &["editor"])
        .await
        .expect("author bootstraps")
    else {
        panic!("expected a user");
    };
    let url = server.base_url().expect("server is bound");
    let client = cards(url, &jwt);
    let registry = Cards::connect_with(&client).await.expect("cards connect");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../examples/requirements/verifier.yaml"
    );
    let receipt = registry.declare(fixture).await.expect("graph registers");
    assert_eq!(receipt.outcomes.len(), 4);
    let directory = tempfile::tempdir().expect("bundle directory");
    let bundle = directory.path().join("bundle");
    let pulled = registry
        .pull(
            CardSelector::exact(receipt.root.clone()),
            &bundle,
            BundleMode::Complete,
        )
        .await
        .expect("pull graph");
    assert_eq!(pulled.card_count, 4);
    // Redeclaration preserves the external pins in the pulled root.
    let redeclared = registry
        .declare(&bundle)
        .await
        .expect("redeclare pulled graph");
    assert_eq!(redeclared.root, receipt.root);
    let selection: RequirementSelection = serde_json::from_value(json!({
        "requirement_sets": [
            {"kind":"RequirementSet", "name":"core-answers", "version":"1.0.0"},
            {"kind":"RequirementSet", "name":"reviewed-answers", "version":"1.0.0"}
        ],
        "requirements": [{"kind":"Requirement", "name":"answer-is-one", "version":"1.0.0"}]
    }))
    .expect("selection decodes");
    let manifest = registry
        .resolve_requirements(&selection)
        .await
        .expect("selection resolves");
    assert_eq!(manifest.schema_version, 1);
    assert_eq!(manifest.requirements.len(), 1);
    let rule = &manifest.requirements[0];
    assert!(rule.direct);
    assert_eq!(rule.set_refs.len(), 2);
    assert!(rule.reference.uid.is_some());
    let related = registry
        .related(&wyrd_spec::registry::RelatedCardsRequest {
            card_ref: rule.reference.clone(),
            direction: wyrd_spec::registry::RelatedDirection::Inbound,
            kinds: vec![],
            include_spec: false,
            include_inbound: false,
            cursor: None,
        })
        .await
        .expect("reverse lookup");
    let inbound = related
        .items
        .iter()
        .map(|item| &item.card.card_uid)
        .collect::<Vec<_>>();
    assert!(inbound.contains(&receipt.root.uid.as_ref().expect("verifier UID")));
    for set in &rule.set_refs {
        assert!(inbound.contains(&set.uid.as_ref().expect("set UID")));
    }
    let mut stale = selection.clone();
    stale.requirements[0].uid = receipt.root.uid.clone();
    assert!(registry.resolve_requirements(&stale).await.is_err());

    let seed = server
        .verification_fixture()
        .await
        .expect("fixture provisions");
    let (subject, _) = seed
        .service("requirements-subject")
        .await
        .expect("subject registers");
    for (answer, expected) in [
        (Some(1), "passed"),
        (Some(2), "failed"),
        (None, "inconclusive"),
    ] {
        let inputs = answer.map_or_else(
            || json!({}),
            |value| json!({"answer": {"kind":"json", "value":value}}),
        );
        let body = json!({"verifier_card_uid": receipt.root.uid, "card_uid": subject,
            "inputs": inputs});
        let (status, result) =
            super::pg_verification_routes::execute(&server, &jwt, body.to_string()).await;
        assert!(status.is_success(), "{result}");
        assert_eq!(result["outcome"]["verdict"], expected, "{result}");
        let checks = result["outcome"]["requirements"]
            .as_array()
            .expect("checks");
        assert_eq!(checks.len(), 3);
        assert_eq!(
            checks[1]["lineage"]["set_refs"]
                .as_array()
                .expect("sets")
                .len(),
            2
        );
        assert_eq!(checks[1]["lineage"]["direct"], true);
        assert_eq!(
            checks[1]["lineage"]["rule"],
            serde_json::to_value(&rule.reference).expect("rule")
        );
        if answer.is_some() {
            assert_eq!(checks[1]["citations"], json!([{"slot":"answer"}]));
        }
    }
    server.flush_bifrost().await.expect("results flush");
    let request = RequirementHistoryRequest {
        rule: rule.reference.clone(),
        subject: None,
        limit: Some(2),
        after: None,
    };
    let mut page = None;
    for _ in 0..100 {
        let current = registry
            .requirement_history(&request)
            .await
            .expect("history reads");
        if current.next.is_some() {
            page = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let first = page.expect("history becomes visible");
    assert_eq!(first.entries.len(), 2);
    let second = registry
        .requirement_history(&RequirementHistoryRequest {
            after: first.next.clone(),
            ..request.clone()
        })
        .await
        .expect("next page reads");
    assert_eq!(second.entries.len(), 2);
    assert_ne!(first.entries[0].id, first.entries[1].id);
    let third = registry
        .requirement_history(&RequirementHistoryRequest {
            after: second.next,
            ..request.clone()
        })
        .await
        .expect("final page reads");
    assert_eq!(third.entries.len(), 2);
    let fourth = registry
        .requirement_history(&RequirementHistoryRequest {
            after: third.next,
            ..request.clone()
        })
        .await
        .expect("fourth page reads");
    assert_eq!(fourth.entries.len(), 2);
    let fifth = registry
        .requirement_history(&RequirementHistoryRequest {
            after: fourth.next,
            ..request.clone()
        })
        .await
        .expect("final page reads");
    assert_eq!(fifth.entries.len(), 1);
    assert!(fifth.next.is_none());
    // A recovered delivery can repeat the same occurrences after the index
    // committed. Replaying them must leave both the entries and cursors stable.
    let pool = server.app_pool();
    let mut conn = wyrd_sql::TenantConn::acquire(&pool, server.data_tenant_id())
        .await
        .expect("tenant transaction");
    for _ in 0..2 {
        wyrd_sql::queries::requirement_history::record(&mut conn, &first.entries)
            .await
            .expect("redeliver history");
    }
    conn.commit().await.expect("commit redelivery");
    let replayed = registry
        .requirement_history(&request)
        .await
        .expect("replayed history reads");
    assert_eq!(replayed.entries, first.entries);
    assert_eq!(replayed.next, first.next);
    assert!(
        first
            .entries
            .iter()
            .any(|entry| !entry.evidence_slots.is_empty())
            || second
                .entries
                .iter()
                .any(|entry| !entry.evidence_slots.is_empty())
    );

    // A reader of the sets and a writer of new Cards still needs the rule.
    let scoped_read = |reference: &wyrd_spec::reference::CardRef| {
        Permission::card_read().at(PermissionScope::Card(CardPermissionScope::family(
            reference.kind.clone(),
            reference.name.clone(),
        )))
    };
    let set_permissions = manifest
        .requirement_sets
        .iter()
        .map(scoped_read)
        .collect::<Vec<_>>();
    server
        .seed_role("requirement_sets_reader", &set_permissions)
        .await
        .expect("set role");
    server
        .seed_role("requirement_rule_reader", &[scoped_read(&rule.reference)])
        .await
        .expect("rule role");
    server
        .seed_role("requirement_writer", &[Permission::card_write()])
        .await
        .expect("writer role");
    let scoped = server
        .bootstrap_user(
            "scoped-requirements",
            &["requirement_sets_reader", "requirement_writer"],
        )
        .await
        .expect("scoped user");
    let Bootstrap::User {
        jwt: scoped_jwt, ..
    } = &scoped
    else {
        panic!("expected user")
    };
    let scoped_client = cards(url, scoped_jwt);
    let scoped_registry = Cards::connect_with(&scoped_client)
        .await
        .expect("scoped cards");
    assert!(
        scoped_registry
            .resolve_requirements(&selection)
            .await
            .is_err()
    );
    server
        .grant_role(&scoped, "requirement_rule_reader")
        .await
        .expect("grant rule");
    scoped_registry
        .resolve_requirements(&selection)
        .await
        .expect("preview with rule access");
    server
        .revoke_role(&scoped, "requirement_rule_reader")
        .await
        .expect("revoke rule");
    assert!(
        scoped_registry
            .resolve_requirements(&selection)
            .await
            .is_err()
    );
    assert!(scoped_registry.requirement_history(&request).await.is_err());
    let body = json!({"submissions":[{
        "apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"scoped-check", "version":"1.0.0"},
        "spec":{"inputs":{"answer":{"type":"json"}}, "requirements":[{
            "id":"check", "requirement":rule.reference,
            "check":{"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}
        }]}
    }]});
    let response = server
        .oneshot_authenticated(
            scoped_jwt,
            Request::builder()
                .method("POST")
                .uri("/v1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("idempotency-key", "scoped-requirement-declaration")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("response");
    assert!(!response.status().is_success());
    let refusal = to_bytes(response.into_body(), 1 << 20).await.expect("body");
    assert!(!String::from_utf8_lossy(&refusal).contains(&rule.statement));
    // A successful run does not grant permanent access to its rule or output.
    let subject_ref: wyrd_spec::reference::CardRef = serde_json::from_value(json!({
        "kind":"Service", "name":"requirements-subject", "version":"1.0.0", "uid":subject
    }))
    .expect("subject reference");
    let verifier_scope = CardPermissionScope::exact(
        &receipt.root,
        receipt.root.uid.clone().expect("verifier UID"),
    );
    let subject_scope = CardPermissionScope::exact(&subject_ref, subject.clone());
    server
        .seed_role(
            "requirement_executor",
            &[
                scoped_read(&receipt.root),
                scoped_read(&subject_ref),
                Permission::verifier_run(verifier_scope),
                Permission::executions_read(subject_scope),
            ],
        )
        .await
        .expect("executor role");
    server
        .grant_role(&scoped, "requirement_executor")
        .await
        .expect("grant execution");
    server
        .grant_role(&scoped, "requirement_rule_reader")
        .await
        .expect("grant rule again");
    let run_body = json!({"verifier_card_uid": receipt.root.uid, "card_uid": subject,
        "inputs": {"answer": {"kind":"json", "value":1}}})
    .to_string();
    let (status, result) =
        super::pg_verification_routes::execute(&server, scoped_jwt, run_body.clone()).await;
    assert!(status.is_success(), "{result}");
    let execution = result["execution_id"].as_str().expect("execution ID");
    let path = format!("/v1/verification/executions/{execution}");
    server.flush_bifrost().await.expect("result flushes");
    let mut visible = false;
    for _ in 0..100 {
        if read_status(&server, scoped_jwt, &path).await.is_success() {
            visible = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(visible, "the result becomes readable");
    let details = format!("{path}/details");
    assert!(
        read_status(&server, scoped_jwt, &details)
            .await
            .is_success()
    );
    server
        .revoke_role(&scoped, "requirement_rule_reader")
        .await
        .expect("revoke rule again");
    assert!(!read_status(&server, scoped_jwt, &path).await.is_success());
    assert!(
        !read_status(&server, scoped_jwt, &details)
            .await
            .is_success()
    );
    let response = server
        .oneshot_authenticated(
            scoped_jwt,
            Request::builder()
                .method("POST")
                .uri("/v1/verification/enqueue")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(run_body.clone()))
                .expect("request"),
        )
        .await
        .expect("queue response");
    assert!(
        !response.status().is_success(),
        "queue admission requires current rule access"
    );
    let pool = server.app_pool();
    let mut conn = wyrd_sql::TenantConn::acquire(&pool, server.data_tenant_id())
        .await
        .expect("tenant transaction");
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.verifier_executions WHERE verifier_card_uid = $1",
    )
    .bind(receipt.root.uid.as_ref().expect("verifier UID").as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("queue count");
    assert_eq!(queued, 0);
    conn.commit().await.expect("commit");
    let (status, _) = super::pg_verification_routes::execute(&server, scoped_jwt, run_body).await;
    assert!(!status.is_success(), "rerun requires current rule access");
    assert_eq!(
        registry
            .resolve_requirements(&selection)
            .await
            .expect("original graph survives"),
        manifest
    );

    // Changing only the selected set changes the Verifier's identity.
    let new_set = json!({"apiVersion":"wyrd/v1", "kind":"RequirementSet",
        "metadata":{"name":"core-answers", "version":"2.0.0"},
        "spec":{"members":[rule.reference]}});
    assert!(
        declare(&server, &jwt, "new-set-version", new_set)
            .await
            .is_success()
    );
    let response = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/v1/cards/by-uid/Verifier/{}",
                    receipt.root.uid.as_ref().expect("UID")
                ))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert!(response.status().is_success());
    let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
    let card: serde_json::Value = serde_json::from_slice(&bytes).expect("card");
    let mut changed_spec = card["card"]["spec"].clone();
    changed_spec["requirement_bindings"]["requirement_sets"][0] =
        json!({"kind":"RequirementSet", "name":"core-answers", "version":"2.0.0"});
    let verifier = |version: &str| {
        json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"answer-check", "version":version}, "spec":changed_spec})
    };
    assert!(
        !declare(&server, &jwt, "reject-verifier-drift", verifier("1.0.0"))
            .await
            .is_success()
    );
    assert!(
        declare(&server, &jwt, "new-verifier-version", verifier("2.0.0"))
            .await
            .is_success()
    );
    assert_eq!(
        registry
            .resolve_requirements(&selection)
            .await
            .expect("old pins survive"),
        manifest
    );

    // A rule version alone also changes a directly bound Verifier's identity.
    let new_rule = json!({"apiVersion":"wyrd/v1", "kind":"Requirement",
        "metadata":{"name":"answer-is-one", "version":"2.0.0"},
        "spec":{"statement":rule.statement}});
    assert!(
        declare(&server, &jwt, "new-rule-version", new_rule)
            .await
            .is_success()
    );
    let direct_verifier = |version: &str, rule_version: &str| {
        json!({
        "apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"direct-version-check", "version":version},
        "spec":{"inputs":{"answer":{"type":"json"}}, "requirements":[{
            "id":"answer", "requirement":{"kind":"Requirement", "name":"answer-is-one", "version":rule_version},
            "check":{"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}
        }]}})
    };
    assert!(
        declare(
            &server,
            &jwt,
            "direct-rule-v1",
            direct_verifier("1.0.0", "1.0.0")
        )
        .await
        .is_success()
    );
    assert!(
        !declare(
            &server,
            &jwt,
            "reject-direct-rule-drift",
            direct_verifier("1.0.0", "2.0.0")
        )
        .await
        .is_success()
    );
    assert!(
        declare(
            &server,
            &jwt,
            "direct-rule-v2",
            direct_verifier("2.0.0", "2.0.0")
        )
        .await
        .is_success()
    );

    let other = server
        .seed_tenant("requirements-other")
        .await
        .expect("tenant seeds");
    let Bootstrap::User { jwt: other_jwt, .. } = server
        .bootstrap_user_in_tenant(other, "requirements-other-author", &["editor"])
        .await
        .expect("other author bootstraps")
    else {
        panic!("expected a user");
    };
    let other_client = cards(url, &other_jwt);
    let other_registry = Cards::connect_with(&other_client)
        .await
        .expect("other cards connect");
    assert!(other_registry.requirement_history(&request).await.is_err());
    let other_receipt = other_registry
        .declare(fixture)
        .await
        .expect("same names register separately");
    assert_ne!(receipt.root.uid, other_receipt.root.uid);
    let other_manifest = other_registry
        .resolve_requirements(&selection)
        .await
        .expect("other selection resolves");
    assert_ne!(
        rule.reference.uid,
        other_manifest.requirements[0].reference.uid
    );
    assert!(other_registry.requirement_history(&request).await.is_err());
    server.shutdown().await.expect("server shuts down");
}

/// Repeated checks retain all set sources without exhausting the pin lookup.
#[tokio::test]
async fn repeated_lineage_bounded_lookup() {
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("lineage-reader", &["editor"])
        .await
        .expect("user")
    else {
        panic!("expected a user");
    };
    let seed = server.verification_fixture().await.expect("fixture");
    let rule_uid = seed
        .declare(
            "Requirement",
            "lineage-rule",
            &json!({"statement":"Answer exists"}),
        )
        .await
        .expect("rule");
    let rule =
        json!({"kind":"Requirement", "name":"lineage-rule", "version":"1.0.0", "uid":rule_uid});
    let mut sets = Vec::new();
    for index in 0..100 {
        let name = format!("lineage-set-{index}");
        let uid = seed
            .declare("RequirementSet", &name, &json!({"members":[rule]}))
            .await
            .expect("set");
        sets.push(json!({"kind":"RequirementSet", "name":name, "version":"1.0.0", "uid":uid}));
    }
    let checks = (0..100)
        .map(|index| {
            json!({"id":format!("check-{index}"), "requirement":rule,
            "check":{"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}})
        })
        .collect::<Vec<_>>();
    let declaration = json!({"submissions":[{"apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"lineage-verifier", "version":"1.0.0"}, "spec":{
        "inputs":{"answer":{"type":"json"}},
        "requirement_bindings":{"requirement_sets":sets, "checks":checks}
    }}]});
    let response = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method("POST")
                .uri("/v1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("idempotency-key", "lineage-verifier")
                .body(Body::from(declaration.to_string()))
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let body = to_bytes(response.into_body(), 4 << 20).await.expect("body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("declaration");
    assert!(status.is_success(), "{body}");
    let verifier: wyrd_spec::ids::CardUid =
        serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
            .expect("verifier UID");
    let (subject, _) = seed.service("lineage-subject").await.expect("subject");
    let response = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method("POST")
                .uri("/v1/verification/execute")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"verifier_card_uid":verifier, "card_uid":subject,
            "inputs":{"answer":{"kind":"json", "value":1}}})
                    .to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("execution response");
    let status = response.status();
    let body = to_bytes(response.into_body(), 32 << 20)
        .await
        .expect("execution body");
    let result: serde_json::Value = serde_json::from_slice(&body).expect("execution");
    assert!(status.is_success(), "{result}");
    let execution = result["execution_id"].as_str().expect("execution");
    let path = format!("/v1/verification/executions/{execution}");
    server.flush_bifrost().await.expect("flush results");
    let mut response = None;
    for _ in 0..100 {
        let current = server
            .oneshot_authenticated(
                &jwt,
                Request::builder()
                    .uri(&path)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        if current.status().is_success() {
            response = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let body = to_bytes(response.expect("result readable").into_body(), 16 << 20)
        .await
        .expect("body");
    let state: serde_json::Value = serde_json::from_slice(&body).expect("state");
    let requirements = state["result"]["outcome"]["requirements"]
        .as_array()
        .expect("requirements");
    assert_eq!(requirements.len(), 100);
    assert!(requirements.iter().all(|r| {
        r["lineage"]["set_refs"]
            .as_array()
            .is_some_and(|s| s.len() == 100)
    }));
    server.shutdown().await.expect("shutdown");
}

/// Execute the maximum number of distinct registered rules and compare the
/// result with the same number of inline assertion checks.
#[tokio::test(flavor = "current_thread")]
async fn maximum_registered_checks_execute_like_inline_checks() {
    use super::pg_protected_requirements::register;
    use axum::http::StatusCode;
    use futures_util::{StreamExt as _, stream};
    use wyrd_server::verification::hosted::HostedLimits;
    use wyrd_spec::card::verifier::MAX_REQUIREMENT_CHECKS;
    use wyrd_spec::reference::CardRef;

    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .with_verification_limits_for_test(HostedLimits {
            monty_min_workers: 0,
            verify_timeout: Duration::from_secs(240),
            ..HostedLimits::default()
        })
        .start_bound()
        .await
        .expect("server");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("large-verifier-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("user");
    };
    let server_ref = &server;
    let jwt_ref = &jwt;
    // Keep fixture writes bounded, and preserve index order for exact pins.
    let rules: Vec<CardRef> = stream::iter(0..MAX_REQUIREMENT_CHECKS)
        .map(|index| async move {
            let name = format!("large-rule-{index:04}");
            register(
                server_ref,
                jwt_ref,
                &name,
                json!({"apiVersion":"wyrd/v1", "kind":"Requirement",
                    "metadata":{"name":name,"version":"1.0.0"},
                    "spec":{"statement":format!("Statement {index:04}")}}),
            )
            .await
        })
        .buffered(8)
        .collect()
        .await;
    let check = json!({"kind":"assert","path":"inputs.answer","operator":"equals","expected":1});
    let registered_checks: Vec<_> = rules
        .iter()
        .enumerate()
        .map(|(index, rule)| json!({"id":format!("check-{index:04}"),"requirement":rule,"check":check}))
        .collect();
    let inline_checks: Vec<_> = (0..MAX_REQUIREMENT_CHECKS)
        .map(|index| json!({"id":format!("check-{index:04}"),"statement":format!("Statement {index:04}"),"check":check}))
        .collect();
    let verifier = |name: &str, checks: Vec<serde_json::Value>| {
        json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
            "metadata":{"name":name,"version":"1.0.0"},
            "spec":{"inputs":{"answer":{"type":"json"}},"requirements":checks}})
    };
    let registered = register(
        &server,
        &jwt,
        "large-registered",
        verifier("large-registered", registered_checks),
    )
    .await;
    let inline = register(
        &server,
        &jwt,
        "large-inline",
        verifier("large-inline", inline_checks),
    )
    .await;
    let fixture = server.verification_fixture().await.expect("fixture");
    let (subject, _) = fixture
        .service("large-verifier-subject")
        .await
        .expect("subject");
    for (verifier, has_lineage) in [(registered.uid, true), (inline.uid, false)] {
        let started = std::time::Instant::now();
        let body = json!({"verifier_card_uid":verifier,"card_uid":subject,
            "inputs":{"answer":{"kind":"json","value":1}}});
        let response = server
            .oneshot_authenticated(
                &jwt,
                Request::builder()
                    .method("POST")
                    .uri("/v1/verification/execute")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("execution request"),
            )
            .await
            .expect("execution response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16 << 20)
            .await
            .expect("execution body");
        let result: serde_json::Value = serde_json::from_slice(&bytes).expect("execution JSON");
        eprintln!(
            "{} direct execution, {} checks: {:?}",
            if has_lineage { "registered" } else { "inline" },
            MAX_REQUIREMENT_CHECKS,
            started.elapsed()
        );
        assert_eq!(status, StatusCode::OK, "execution status");
        assert_eq!(result["outcome"]["verdict"], "passed", "overall verdict");
        let checks = result["outcome"]["requirements"]
            .as_array()
            .expect("checks");
        assert_eq!(checks.len(), MAX_REQUIREMENT_CHECKS);
        for (index, check) in checks.iter().enumerate() {
            assert_eq!(check["id"], format!("check-{index:04}"));
            assert_eq!(check["statement"], format!("Statement {index:04}"));
            assert_eq!(check["outcome"], "passed");
            assert_eq!(check["lineage"].is_object(), has_lineage);
            if has_lineage {
                assert_eq!(
                    check["lineage"]["rule"],
                    serde_json::to_value(&rules[index]).expect("rule")
                );
            }
        }
    }
    server.shutdown().await.expect("shutdown");
}

/// Distinct two-member sets reach the selection limit and refuse one more set.
#[tokio::test(flavor = "current_thread")]
async fn distinct_sets_bound_expansion_before_member_lookup() {
    use super::pg_protected_requirements::{call, register};
    use axum::http::StatusCode;
    use futures_util::{StreamExt as _, stream};
    use wyrd_spec::reference::CardRef;
    use wyrd_sql::queries::cards::lookup_requirement_cards;
    use wyrd_testing::StatementCapture;

    let capture = StatementCapture::installed(&["resolve_http"]);
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("distinct-set-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("user");
    };
    let mut rules = Vec::new();
    for name in ["first-rule", "second-rule"] {
        rules.push(register(&server, &jwt, name, json!({
            "apiVersion":"wyrd/v1", "kind":"Requirement", "metadata":{"name":name,"version":"1.0.0"},
            "spec":{"statement":format!("Statement for {name}")}
        })).await);
    }
    let server_ref = &server;
    let jwt_ref = &jwt;
    let rules_ref = &rules;
    let sets: Vec<CardRef> = stream::iter(0..334)
        .map(|index| async move {
            let name = format!("bounded-set-{index:03}");
            register(
                server_ref,
                jwt_ref,
                &name,
                json!({
                    "apiVersion":"wyrd/v1", "kind":"RequirementSet",
                    "metadata":{"name":name, "version":"1.0.0"},
                    "spec":{"members":rules_ref}
                }),
            )
            .await
        })
        .buffer_unordered(8)
        .collect()
        .await;
    assert_eq!(sets.len(), 334);
    capture.take();
    let (status, exact) = call(
        &server,
        &jwt,
        "POST",
        "/v1/cards/requirements/resolve",
        json!({"requirement_sets":sets[..333], "requirements":[rules[0]]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{exact}");
    assert_eq!(
        exact["requirement_sets"].as_array().expect("sets").len(),
        333
    );
    assert_eq!(exact["requirements"].as_array().expect("rules").len(), 2);
    assert_eq!(capture.take_touching(&["wyrd.cards"]).len(), 2);
    let (status, problem) = call(
        &server,
        &jwt,
        "POST",
        "/v1/cards/requirements/resolve",
        json!({"requirement_sets":sets, "requirements":[]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION", "{problem}");
    assert_eq!(problem["details"]["path"], "selection", "{problem}");
    assert_eq!(
        capture.take_touching(&["wyrd.cards"]).len(),
        1,
        "refuse 1,002 expanded references before querying members"
    );

    // Exercise the SQL materialization guard with small budgets. A selection
    // that exceeds the budget returns no partial Card bodies.
    let pool = server.app_pool();
    let mut conn = wyrd_sql::TenantConn::acquire(&pool, server.data_tenant_id())
        .await
        .expect("tenant transaction");
    let refs = [sets[0].clone(), sets[1].clone(), rules[0].clone()];
    let exact = lookup_requirement_cards(&mut conn, &refs, None, false, 4)
        .await
        .expect("exact budget");
    assert_eq!(exact.len(), 3);
    assert!(
        lookup_requirement_cards(&mut conn, &refs, None, false, 3)
            .await
            .expect("over budget")
            .is_empty(),
        "overflow returns no partial rows"
    );
    let direct = lookup_requirement_cards(&mut conn, &refs[2..], None, false, 0)
        .await
        .expect("direct rule needs no set budget");
    assert_eq!(direct.len(), 1);
    let scope = [CardPermissionScope::exact(
        &sets[0],
        sets[0].uid.clone().expect("set UID"),
    )];
    let visible = lookup_requirement_cards(&mut conn, &refs, Some(&scope), false, 2)
        .await
        .expect("visible budget");
    assert_eq!(visible.len(), 1, "hidden sets do not spend visible budget");
    assert_eq!(
        visible[0].card.card_uid,
        sets[0].uid.as_ref().expect("set UID").as_uuid()
    );
    assert!(
        lookup_requirement_cards(&mut conn, &refs, Some(&scope), false, 1)
            .await
            .expect("visible overflow")
            .is_empty()
    );
    conn.commit().await.expect("commit");

    let client = cards(server.base_url().expect("URL"), &jwt);
    let registry = Cards::connect_with(&client).await.expect("cards");
    registry
        .delete(CardSelector::exact(sets[0].clone()))
        .await
        .expect("retire set");
    let mut conn = wyrd_sql::TenantConn::acquire(&pool, server.data_tenant_id())
        .await
        .expect("tenant transaction");
    assert!(
        lookup_requirement_cards(&mut conn, &refs, Some(&scope), false, 2)
            .await
            .expect("live lookup")
            .is_empty(),
        "retired set is absent from live lookup"
    );
    let retained = lookup_requirement_cards(&mut conn, &refs, Some(&scope), true, 2)
        .await
        .expect("historical lookup");
    assert_eq!(retained.len(), 1);
    assert_eq!(
        retained[0].card.card_uid,
        sets[0].uid.as_ref().expect("set UID").as_uuid()
    );
    assert_eq!(retained[0].card.status, "deleted");
    assert!(
        lookup_requirement_cards(&mut conn, &refs, Some(&scope), true, 1)
            .await
            .expect("historical overflow")
            .is_empty(),
        "retained set members still spend budget"
    );
    conn.commit().await.expect("commit");
    server.shutdown().await.expect("shutdown");
}

/// A direct execution must recheck source access after its work completes.
#[tokio::test(flavor = "current_thread")]
async fn direct_execution_rechecks_source_after_sandbox_wait() {
    use super::pg_protected_requirements::register;
    use axum::http::StatusCode;
    use wyrd_server::verification::hosted::HostedLimits;
    use wyrd_spec::reference::CardRef;

    const STATEMENT: &str = "PRIVATE_DIRECT_RACE_STATEMENT_104d";
    const REASON: &str = "PRIVATE_DIRECT_RACE_REASON_17ad";
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .with_verification_runtime_for_test()
        .with_verification_worker_for_test(crate::sandbox_worker::worker())
        .with_verification_limits_for_test(HostedLimits {
            monty_min_workers: 0,
            code_timeout: Duration::from_secs(60),
            verify_timeout: Duration::from_secs(240),
            ..HostedLimits::default()
        })
        .start_bound()
        .await
        .expect("server");
    let Bootstrap::User { jwt: author, .. } = server
        .bootstrap_user("direct-race-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("user");
    };
    let rule = register(
        &server,
        &author,
        "direct-race-rule",
        json!({"apiVersion":"wyrd/v1", "kind":"Requirement",
            "metadata":{"name":"direct-race-rule","version":"1.0.0"},
            "spec":{"statement":STATEMENT}}),
    )
    .await;
    let verifier = register(
        &server,
        &author,
        "direct-race-verifier",
        json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
            "metadata":{"name":"direct-race-verifier","version":"1.0.0"},
            "spec":{"requirements":[{"id":"check","requirement":rule,
                "check":{"kind":"code","entrypoint":"check","source":{"inline":format!(
                    "def check():\n    return {{\"outcome\":\"passed\",\"reason\":\"{REASON}\",\"citations\":[]}}\n"
                )}}}]}}),
    )
    .await;
    let fixture = server.verification_fixture().await.expect("fixture");
    let (subject_uid, _) = fixture
        .service("direct-race-subject")
        .await
        .expect("subject");
    let subject: CardRef = serde_json::from_value(json!({
        "kind":"Service", "name":"direct-race-subject", "version":"1.0.0", "uid":subject_uid
    }))
    .expect("subject reference");
    let scope = |reference: &CardRef| {
        CardPermissionScope::exact(reference, reference.uid.clone().expect("UID"))
    };
    let read =
        |reference: &CardRef| Permission::card_read().at(PermissionScope::Card(scope(reference)));
    server
        .seed_role(
            "direct_race_base",
            &[
                read(&verifier),
                read(&subject),
                Permission::verifier_run(scope(&verifier)),
                Permission::executions_read(scope(&subject)),
            ],
        )
        .await
        .expect("base role");
    server
        .seed_role("direct_race_source", &[read(&rule)])
        .await
        .expect("source role");
    let runner = server
        .bootstrap_user("direct-race-runner", &["direct_race_base"])
        .await
        .expect("runner");
    server
        .grant_role(&runner, "direct_race_source")
        .await
        .expect("grant source");
    let Bootstrap::User { jwt, .. } = &runner else {
        panic!("user");
    };
    let request =
        json!({"verifier_card_uid":verifier.uid,"card_uid":subject_uid,"inputs":{}}).to_string();
    let assert_control = |result: &serde_json::Value| {
        assert_eq!(result["outcome"]["verdict"], "passed", "{result}");
        assert_eq!(
            result["outcome"]["requirements"][0]["statement"], STATEMENT,
            "{result}"
        );
    };
    let (status, control) =
        super::pg_verification_routes::execute(&server, jwt, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{control}");
    assert_control(&control);
    {
        // The native check reaches sandbox admission only after source
        // authorization and compilation have completed.
        let held = server
            .state()
            .verification
            .blocks()
            .expect("blocks")
            .sandbox()
            .hold_admission_for_test();
        let executing = super::pg_verification_routes::execute(&server, jwt, request.clone());
        tokio::pin!(executing);
        tokio::select! {
            _ = &mut executing => panic!("execution finished before reaching the sandbox"),
            result = server.wait_for_hosted_waiters(1, Duration::from_secs(30)) => {
                result.expect("direct execution reaches sandbox admission");
            }
        }
        server
            .revoke_role(&runner, "direct_race_source")
            .await
            .expect("revoke source");
        drop(held);
        let (status, refused) = executing.await;
        assert!(!status.is_success(), "revoked during execution: {refused}");
        for secret in [STATEMENT, REASON] {
            assert!(!refused.to_string().contains(secret), "{refused}");
        }
    }
    server
        .grant_role(&runner, "direct_race_source")
        .await
        .expect("restore source");
    let (status, restored) = super::pg_verification_routes::execute(&server, jwt, request).await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_control(&restored);
    server.shutdown().await.expect("shutdown");
}

/// Direct registered-rule results use the same safe projection as retained
/// results, while an ordinary inline check retains its native explanation.
#[tokio::test(flavor = "current_thread")]
async fn direct_registered_reason_is_redacted_with_inline_control() {
    use super::pg_protected_requirements::register;
    use axum::http::StatusCode;

    const REASON: &str = "PRIVATE_DIRECT_REASON_0bd2";
    const STATEMENT: &str = "PRIVATE_DIRECT_STATEMENT_c18b";
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .with_verification_runtime_for_test()
        .with_verification_worker_for_test(crate::sandbox_worker::worker())
        .start_bound()
        .await
        .expect("server");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("direct-projection-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("user");
    };
    let rule = register(
        &server,
        &jwt,
        "direct-private-rule",
        json!({"apiVersion":"wyrd/v1", "kind":"Requirement",
            "metadata":{"name":"direct-private-rule","version":"1.0.0"},
            "spec":{"statement":STATEMENT}}),
    )
    .await;
    let check = json!({"kind":"code","entrypoint":"check","source":{"inline":format!(
        "def check():\n    return {{\"outcome\":\"passed\",\"reason\":\"{REASON}\",\"citations\":[]}}\n"
    )}});
    let registered = register(
        &server,
        &jwt,
        "direct-registered-verifier",
        json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
            "metadata":{"name":"direct-registered-verifier","version":"1.0.0"},
            "spec":{"requirements":[{"id":"check","requirement":rule,"check":check}]}}),
    )
    .await;
    let inline = register(
        &server,
        &jwt,
        "direct-inline-verifier",
        json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
            "metadata":{"name":"direct-inline-verifier","version":"1.0.0"},
            "spec":{"requirements":[{"id":"check","statement":"Ordinary inline check.","check":check}]}}),
    )
    .await;
    let fixture = server.verification_fixture().await.expect("fixture");
    let (subject, _) = fixture
        .service("direct-projection-subject")
        .await
        .expect("subject");
    for (verifier, registered_rule) in [(registered.uid, true), (inline.uid, false)] {
        let (status, result) = super::pg_verification_routes::execute(
            &server,
            &jwt,
            json!({"verifier_card_uid":verifier,"card_uid":subject,"inputs":{}}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["outcome"]["verdict"], "passed", "{result}");
        let checks = result["outcome"]["requirements"]
            .as_array()
            .expect("checks");
        assert_eq!(checks.len(), 1);
        if registered_rule {
            assert_eq!(checks[0]["reason"], "Passed", "{result}");
            assert_eq!(checks[0]["statement"], STATEMENT, "authorized statement");
            assert!(!result.to_string().contains(REASON), "{result}");
            assert!(checks[0]["lineage"].is_object(), "{result}");
            assert!(
                checks[0]["lineage"]["configuration_digest"].is_null(),
                "{result}"
            );
        } else {
            assert_eq!(checks[0]["reason"], REASON, "{result}");
            assert_eq!(checks[0]["statement"], "Ordinary inline check.", "{result}");
            assert!(checks[0]["lineage"].is_null(), "{result}");
        }
    }
    server.shutdown().await.expect("shutdown");
}

/// A reader may inspect a queued execution after losing its rule, without
/// learning native reasons, downstream echoes, or the rule configuration digest.
#[tokio::test(flavor = "current_thread")]
async fn queued_invocations_and_sensitive_outputs_respect_source_visibility() {
    use super::pg_protected_requirements::{call, register};
    use axum::http::StatusCode;
    use rmcp::ClientServiceExt as _;
    use rmcp::model::CallToolRequestParams;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use wyrd_spec::reference::CardRef;

    const REASON: &str = "PRIVATE_NATIVE_REASON_792c";
    const INLINE_REASON: &str = "ORDINARY_CHECKPOINT_REASON_61a9";
    let capture = wyrd_testing::StatementCapture::installed(&["list_invocations"]);
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .with_verification_runtime_for_test()
        .with_verification_worker_for_test(crate::sandbox_worker::worker())
        .start_bound()
        .await
        .expect("server");
    let Bootstrap::User { jwt: author, .. } = server
        .bootstrap_user("visibility-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("user");
    };
    let rule = register(
        &server,
        &author,
        "visibility-rule",
        json!({
            "apiVersion":"wyrd/v1", "kind":"Requirement",
            "metadata":{"name":"visibility-rule","version":"1.0.0"},
            "spec":{"statement":"PRIVATE_RULE_STATEMENT_71f2"}
        }),
    )
    .await;
    let verifier = register(&server, &author, "visibility-verifier", json!({
        "apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"visibility-verifier","version":"1.0.0"},
        "spec":{
            "steps":[
                {"id":"draft", "action":{"kind":"code","entrypoint":"run",
                    "source":{"inline":"def run():\n    return 1\n"}},
                 "requirements":[{"id":"first","requirement":rule,
                    "check":{"kind":"code","entrypoint":"check","source":{"inline":
                        "def check():\n    return {\"outcome\":\"passed\",\"reason\":\"PRIVATE_NATIVE_REASON_792c\",\"citations\":[]}\n"}}}]},
                {"id":"review","depends_on":["draft"],
                 "action":{"kind":"code","entrypoint":"echo",
                    "inputs":{"reason":"steps.draft.requirements.first.reason"},
                    "source":{"inline":"def echo(reason):\n    return reason\n"}},
                 "requirements":[{"id":"echo-confirmed","statement":"The native reason reached the downstream action.",
                    "check":{"kind":"assert","path":"steps.review.output","operator":"equals",
                        "expected":REASON}}]}
            ]
        }
    })).await;
    let fixture = server.verification_fixture().await.expect("fixture");
    let (subject_uid, _) = fixture
        .service("visibility-subject")
        .await
        .expect("subject");
    let subject: CardRef = serde_json::from_value(json!({
        "kind":"Service","name":"visibility-subject","version":"1.0.0","uid":subject_uid
    }))
    .expect("subject ref");
    let (status, queued) = call(
        &server,
        &author,
        "POST",
        "/v1/verification/enqueue",
        json!({
            "verifier_card_uid":verifier.uid, "card_uid":subject_uid, "inputs":{}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let id = queued["execution_id"].as_str().expect("execution ID");
    let path = format!("/v1/verification/executions/{id}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let (status, state) = call(&server, &author, "GET", &path, serde_json::Value::Null).await;
        if status.is_success() && !state["result"].is_null() {
            assert_eq!(state["result"]["outcome"]["verdict"], "passed", "{state}");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "execution never settles: {state}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server.flush_bifrost().await.expect("flush");
    let client = cards(server.base_url().expect("URL"), &author);
    let registry = Cards::connect_with(&client).await.expect("cards");
    let history_request = RequirementHistoryRequest {
        rule: rule.clone(),
        subject: None,
        limit: Some(10),
        after: None,
    };
    let digest = loop {
        let history = registry
            .requirement_history(&history_request)
            .await
            .expect("authorized history");
        if let Some(entry) = history
            .entries
            .iter()
            .find(|entry| entry.lineage.execution_id.to_string() == id)
        {
            assert_eq!(entry.reason, format!("{:?}", entry.outcome));
            assert!(
                !serde_json::to_string(entry)
                    .expect("public history")
                    .contains(REASON)
            );
            break entry
                .lineage
                .configuration_digest
                .as_ref()
                .expect("authorized configuration digest")
                .to_string();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "native occurrence was not indexed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // The durable index retains the native reason for internal history, while
    // the public history projection above contains only the outcome label.
    let pool = server.app_pool();
    let mut conn = wyrd_sql::TenantConn::acquire(&pool, server.data_tenant_id())
        .await
        .expect("tenant transaction");
    let indexed_reason: String = sqlx::query_scalar(
        "SELECT entry ->> 'reason' FROM wyrd.requirement_history \
         WHERE execution_id = $1::text::uuid AND block_id = 'first'",
    )
    .bind(id)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("indexed native reason");
    assert_eq!(indexed_reason, REASON);
    conn.commit().await.expect("commit read");
    let read_rule = Permission::card_read().at(PermissionScope::Card(CardPermissionScope::exact(
        &rule,
        rule.uid.clone().expect("rule UID"),
    )));
    server
        .seed_role(
            "visibility_parent",
            &[
                Permission::executions_read(CardPermissionScope::exact(
                    &subject,
                    subject_uid.clone(),
                )),
                Permission::bifrost_query_read(),
                Permission::bifrost_table_read(),
                Permission::gateway_payload_read(),
            ],
        )
        .await
        .expect("parent and sensitive query role");
    server
        .seed_role("visibility_rule", &[read_rule])
        .await
        .expect("source role");
    let reader = server
        .bootstrap_user("visibility-reader", &["visibility_parent"])
        .await
        .expect("reader");
    server
        .grant_role(&reader, "visibility_rule")
        .await
        .expect("grant source");
    let Bootstrap::User {
        jwt: reader_jwt, ..
    } = &reader
    else {
        panic!("user");
    };
    let Bootstrap::User {
        jwt: no_source_jwt, ..
    } = server
        .bootstrap_user("visibility-no-source", &["visibility_parent"])
        .await
        .expect("reader without source")
    else {
        panic!("user");
    };
    let mut counts = Vec::new();
    for limit in [1, 200] {
        capture.take();
        let (status, page) = call(
            &server,
            reader_jwt,
            "GET",
            &format!("{path}/invocations?limit={limit}"),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let items = page["items"].as_array().expect("invocations");
        assert!(!items.is_empty(), "{page}");
        if limit == 200 {
            assert!(items.len() > 1, "multiple native invocations: {page}");
            assert!(
                items
                    .iter()
                    .any(|item| item["producer"]["step_id"] == "first"),
                "{page}"
            );
        }
        assert!(!page.to_string().contains(REASON));
        assert!(!page.to_string().contains("PRIVATE_RULE_STATEMENT"));
        let statements = capture.take_touching(&["wyrd.cards"]);
        assert!(
            !statements.is_empty(),
            "trusted verifier lookup must be observed"
        );
        counts.push(statements.len());
    }
    assert_eq!(counts[0], counts[1], "one verifier lookup per page");

    // An ordinary inline result remains queryable with the payload grant.
    let ordinary = register(
        &server,
        &author,
        "visibility-inline-control",
        json!({"apiVersion":"wyrd/v1", "kind":"Verifier",
            "metadata":{"name":"visibility-inline-control","version":"1.0.0"},
            "spec":{"inputs":{"answer":{"type":"json"}},
                "requirements":[{"id":"ordinary","statement":"Ordinary inline visible control.",
                    "check":{"kind":"assert","path":"inputs.answer","operator":"equals","expected":1}}]}}),
    )
    .await;
    let (status, control) = super::pg_verification_routes::execute(
        &server,
        &author,
        json!({"verifier_card_uid":ordinary.uid,"card_uid":subject_uid,
               "inputs":{"answer":{"kind":"json","value":1}}})
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{control}");
    assert_eq!(control["outcome"]["verdict"], "passed", "{control}");
    let control_id = control["execution_id"].as_str().expect("control execution");
    server.flush_bifrost().await.expect("flush inline control");

    // Query the real sensitive output as the same principal that retains
    // execution and payload access after revocation.
    let transport_for = |jwt: &str| {
        let mut transport = StreamableHttpClientTransportConfig::with_uri(format!(
            "{}/mcp",
            server.base_url().expect("URL")
        ));
        transport.allow_stateless = true;
        transport.custom_headers.insert(
            axum::http::HeaderName::from_static("x-wyrd-access-token"),
            axum::http::HeaderValue::from_str(&format!("Bearer {jwt}")).expect("header"),
        );
        transport
    };
    let mcp = ()
        .serve_with_lifecycle(
            StreamableHttpClientTransport::with_client(
                reqwest::Client::new(),
                transport_for(reader_jwt),
            ),
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("MCP");
    let no_source_mcp = ()
        .serve_with_lifecycle(
            StreamableHttpClientTransport::with_client(
                reqwest::Client::new(),
                transport_for(&no_source_jwt),
            ),
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("MCP without source access");
    let query = |sql: &str| {
        CallToolRequestParams::new("bifrost.query")
            .with_arguments(json!({"sql":sql}).as_object().expect("arguments").clone())
    };
    let output_table = "bifrost.verification.execution_outputs";
    let control_sql = format!(
        "SELECT variant_get_text(output, 'requirements', 0, 'statement') FROM {output_table} WHERE execution_id = '{control_id}'"
    );
    let control_result = mcp
        .call_tool(query(&control_sql))
        .await
        .expect("inline output query");
    let control_rows = control_result
        .structured_content
        .as_ref()
        .expect("inline output rows");
    assert_eq!(
        control_rows["rows"],
        json!([["Ordinary inline visible control."]]),
        "{control_rows}"
    );
    // SYSTEM recovery retains the native reason. Registered checkpoint
    // values are masked for callers, including in predicates and wildcards.
    let checkpoint = fixture
        .execution_state(
            server.state(),
            serde_json::from_value(queued["execution_id"].clone()).expect("execution ID"),
        )
        .await
        .expect("system checkpoint read")
        .expect("checkpoint exists");
    assert!(
        serde_json::to_string(&checkpoint)
            .expect("checkpoint JSON")
            .contains(REASON)
    );
    assert!(
        serde_json::to_value(&checkpoint).expect("checkpoint JSON")["registered_requirements"]
            .as_bool()
            .expect("registered checkpoint marker")
    );
    let event_query = |sql: &str| {
        CallToolRequestParams::new("bifrost.query")
            .with_arguments(json!({"sql":sql}).as_object().expect("arguments").clone())
    };
    let table = "bifrost.verification.execution_events";
    let metadata = format!(
        "SELECT execution_id, sequence, event, status FROM {table} WHERE execution_id = '{id}' AND event = 'checkpoint' ORDER BY sequence LIMIT 1"
    );
    let raw_queries = [
        format!("SELECT value FROM {table} WHERE execution_id = '{id}' LIMIT 1"),
        format!("SELECT * FROM {table} WHERE execution_id = '{id}' LIMIT 1"),
        format!(
            "SELECT sequence FROM {table} WHERE execution_id = '{id}' AND value IS NOT NULL LIMIT 1"
        ),
    ];
    for phase in 0..3 {
        if phase == 2 {
            server
                .revoke_role(&reader, "visibility_rule")
                .await
                .expect("revoke source");
        }
        let client = if phase == 1 { &no_source_mcp } else { &mcp };
        let jwt = if phase == 1 {
            &no_source_jwt
        } else {
            reader_jwt
        };
        let (status, inspected) = call(&server, jwt, "GET", &path, serde_json::Value::Null).await;
        if phase == 0 {
            assert_eq!(status, StatusCode::OK, "{inspected}");
            let first = inspected["result"]["outcome"]["requirements"]
                .as_array()
                .expect("authorized requirements")
                .iter()
                .find(|item| item["id"] == "first")
                .expect("registered requirement");
            assert_eq!(
                first["statement"], "PRIVATE_RULE_STATEMENT_71f2",
                "{inspected}"
            );
            assert_eq!(
                first["lineage"]["configuration_digest"], digest,
                "{inspected}"
            );
        } else {
            assert!(
                !status.is_success(),
                "source access is required: {inspected}"
            );
            for secret in [REASON, "PRIVATE_RULE_STATEMENT_71f2", &digest] {
                assert!(!inspected.to_string().contains(secret), "{inspected}");
            }
        }

        // Raw queries mask registered outputs before projection and predicate
        // evaluation, even for an authorized source reader.
        let rule_uid = rule.uid.as_ref().expect("rule UID").to_string();
        let projected = format!(
            "SELECT output, variant_get(output, 'requirements', 0, 'check', 'source', 'inline'), \
             variant_get_text(output, 'requirements', 0, 'lineage', 'rule', 'uid'), \
             variant_get_text(output, 'steps', 1, 'output') FROM {output_table} WHERE execution_id = '{id}'"
        );
        let result = client
            .call_tool(query(&projected))
            .await
            .expect("output projection");
        let data = result.structured_content.as_ref().expect("output rows");
        assert_eq!(
            data["rows"],
            json!([[null, null, null, null]]),
            "{result:?}"
        );
        let wildcard = format!("SELECT * FROM {output_table} WHERE execution_id = '{id}'");
        let result = client
            .call_tool(query(&wildcard))
            .await
            .expect("wildcard output");
        let data = result.structured_content.as_ref().expect("wildcard rows");
        assert_eq!(
            data["rows"].as_array().expect("rows").len(),
            1,
            "{result:?}"
        );
        assert!(data["rows"][0][3].is_null(), "{data}");
        let encoded = serde_json::to_string(&result).expect("wildcard result");
        for secret in [REASON, "PRIVATE_RULE_STATEMENT_71f2", &digest, &rule_uid] {
            assert!(!encoded.contains(secret), "{wildcard}: {encoded}");
        }
        for (field, secret) in [
            ("'requirements', 0, 'check', 'source', 'inline'", REASON),
            (
                "'requirements', 0, 'lineage', 'rule', 'uid'",
                rule_uid.as_str(),
            ),
            ("'steps', 1, 'output'", REASON),
        ] {
            let predicate = format!(
                "SELECT execution_id FROM {output_table} WHERE execution_id = '{id}' \
                 AND variant_get_text(output, {field}) LIKE '%{secret}%'"
            );
            let result = client
                .call_tool(query(&predicate))
                .await
                .expect("output predicate");
            let data = result.structured_content.as_ref().expect("predicate rows");
            assert_eq!(data["rows"], json!([]), "{predicate}: {data}");
        }
        // A predicate that would fail on the private value must not expose
        // that value through an execution error.
        let error_probe = format!(
            "SELECT execution_id FROM {output_table} WHERE execution_id = '{id}' AND \
             CAST(CASE WHEN variant_get_text(output, 'requirements', 0, 'statement') = \
             'PRIVATE_RULE_STATEMENT_71f2' THEN 'invalid' ELSE '0' END AS BIGINT) > 0"
        );
        let result = client
            .call_tool(query(&error_probe))
            .await
            .expect("error probe");
        let data = result
            .structured_content
            .as_ref()
            .expect("error probe rows");
        assert_eq!(data["rows"], json!([]), "{result:?}");
        let result = client
            .call_tool(event_query(&metadata))
            .await
            .expect("metadata query");
        let data = result.structured_content.as_ref().expect("metadata result");
        assert_eq!(data["rows"].as_array().expect("rows").len(), 1, "{data}");
        assert_eq!(data["rows"][0][0], id, "{data}");
        assert_eq!(data["rows"][0][2], "checkpoint", "{data}");
        for (index, sql) in raw_queries.iter().enumerate() {
            let result = client
                .call_tool(event_query(sql))
                .await
                .expect("checkpoint query");
            assert_ne!(result.is_error, Some(true), "{sql}: {result:?}");
            let rows = &result.structured_content.as_ref().expect("rows")["rows"];
            if index == 0 {
                assert_eq!(rows, &json!([[null]]), "{sql}: {result:?}");
            } else if index == 2 {
                assert_eq!(rows, &json!([]), "{sql}: {result:?}");
            }
            let encoded = serde_json::to_string(&result).expect("tool result JSON");
            for secret in [REASON, "PRIVATE_RULE_STATEMENT_71f2", &digest] {
                assert!(!encoded.contains(secret), "{sql}: {encoded}");
            }
        }
    }
    let (status, page) = call(
        &server,
        reader_jwt,
        "GET",
        &format!("{path}/invocations?limit=200"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(!page["items"].as_array().expect("invocations").is_empty());
    for secret in [REASON, "PRIVATE_RULE_STATEMENT_71f2", &digest] {
        assert!(!page.to_string().contains(secret), "{page}");
    }
    assert!(
        registry
            .requirement_history(&history_request)
            .await
            .expect("author history")
            .entries
            .iter()
            .any(|entry| entry
                .lineage
                .configuration_digest
                .as_ref()
                .is_some_and(|d| d.to_string() == digest))
    );
    // The same reader can still query an ordinary inline checkpoint.
    let inline = register(&server, &author, "visibility-inline", json!({
        "apiVersion":"wyrd/v1", "kind":"Verifier",
        "metadata":{"name":"visibility-inline","version":"1.0.0"},
        "spec":{"requirements":[{"id":"inline", "statement":"An ordinary rule.",
            "check":{"kind":"code","entrypoint":"check","source":{"inline":
                "def check():\n    return {\"outcome\":\"passed\",\"reason\":\"ORDINARY_CHECKPOINT_REASON_61a9\",\"citations\":[]}\n"}}}]}
    })).await;
    let (status, queued) = call(
        &server,
        &author,
        "POST",
        "/v1/verification/enqueue",
        json!({
            "verifier_card_uid":inline.uid, "card_uid":subject_uid, "inputs":{}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let inline_id = queued["execution_id"]
        .as_str()
        .expect("inline execution ID");
    let inline_path = format!("/v1/verification/executions/{inline_id}");
    loop {
        let (status, state) = call(
            &server,
            &author,
            "GET",
            &inline_path,
            serde_json::Value::Null,
        )
        .await;
        if status.is_success() && !state["result"].is_null() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "inline execution: {state}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server
        .flush_bifrost()
        .await
        .expect("flush inline checkpoint");
    let sql = format!(
        "SELECT value FROM {table} WHERE execution_id = '{inline_id}' ORDER BY sequence DESC LIMIT 1"
    );
    let result = mcp
        .call_tool(event_query(&sql))
        .await
        .expect("ordinary checkpoint query");
    assert_ne!(result.is_error, Some(true), "{result:?}");
    let encoded = serde_json::to_string(&result).expect("ordinary checkpoint JSON");
    assert!(encoded.contains(INLINE_REASON), "{encoded}");
    mcp.cancel().await.expect("MCP closes");
    no_source_mcp
        .cancel()
        .await
        .expect("MCP without source closes");
    server.shutdown().await.expect("shutdown");
}

/// Publications can carry a downstream echo. A reader must retain access to
/// the registered source when reading or downloading the accepted content.
#[tokio::test(flavor = "current_thread")]
async fn queued_publications_recheck_registered_source_access() {
    use super::pg_protected_requirements::{call, register};
    use axum::http::StatusCode;
    use wyrd_spec::reference::CardRef;
    use wyrd_testing::verification::Published;

    const ECHO: &str = "PRIVATE_PUBLICATION_ECHO_6e8d";
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server without a worker");
    let Bootstrap::User { jwt: author, .. } = server
        .bootstrap_user("publication-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("user");
    };
    let rule = register(
        &server,
        &author,
        "publication-rule",
        json!({
            "apiVersion":"wyrd/v1", "kind":"Requirement",
            "metadata":{"name":"publication-rule","version":"1.0.0"},
            "spec":{"statement":"A private source for the downstream publication."}
        }),
    )
    .await;
    let verifier = register(
        &server,
        &author,
        "publication-verifier",
        json!({
            "apiVersion":"wyrd/v1", "kind":"Verifier",
            "metadata":{"name":"publication-verifier","version":"1.0.0"},
            "spec":{"requirements":[{"id":"first","requirement":rule,
                "check":{"kind":"assert","path":"inputs.answer","operator":"is_not_null"}}],
                "inputs":{"answer":{"type":"json"}}}
        }),
    )
    .await;
    let fixture = server.verification_fixture().await.expect("fixture");
    let (subject_uid, _) = fixture
        .service("publication-subject")
        .await
        .expect("subject");
    let subject: CardRef = serde_json::from_value(json!({
        "kind":"Service","name":"publication-subject","version":"1.0.0","uid":subject_uid
    }))
    .expect("subject reference");
    let queued = fixture
        .submit(
            verifier.uid.as_ref().expect("verifier UID"),
            &subject_uid,
            [(
                wyrd_spec::ids::SlotName::new("answer").expect("slot"),
                wyrd_spec::verification::execution::InputDeclaration::Json { value: json!(ECHO) },
            )]
            .into(),
        )
        .await
        .expect("submit");
    let published = fixture
        .publish(
            server.state(),
            &[
                ("review", "echo", Published::Json(json!(ECHO))),
                ("review", "file", Published::File(ECHO.as_bytes().to_vec())),
            ],
        )
        .await
        .expect("accept downstream publications");
    assert_eq!(queued, published);
    server
        .seed_role(
            "publication_parent",
            &[Permission::executions_read(CardPermissionScope::exact(
                &subject,
                subject_uid,
            ))],
        )
        .await
        .expect("parent role");
    server
        .seed_role(
            "publication_source",
            &[
                Permission::card_read().at(PermissionScope::Card(CardPermissionScope::exact(
                    &rule,
                    rule.uid.clone().expect("rule UID"),
                ))),
            ],
        )
        .await
        .expect("source role");
    let reader = server
        .bootstrap_user("publication-reader", &["publication_parent"])
        .await
        .expect("reader");
    server
        .grant_role(&reader, "publication_source")
        .await
        .expect("grant source");
    let Bootstrap::User {
        jwt: reader_jwt, ..
    } = &reader
    else {
        panic!("user");
    };
    let base = format!("/v1/verification/executions/{queued}/publications/review");
    let list = format!("/v1/verification/executions/{queued}/publications");
    let (status, page) = call(&server, reader_jwt, "GET", &list, serde_json::Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().expect("publications").len(), 2);
    let (status, value) = call(
        &server,
        reader_jwt,
        "GET",
        &format!("{base}/echo?attempt=1"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert!(value.to_string().contains(ECHO), "{value}");
    let (status, plan) = call(
        &server,
        reader_jwt,
        "POST",
        &format!("{base}/file/download?attempt=1"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let url = plan["plan"]["get_url"]
        .as_str()
        .expect("download URL")
        .to_owned();
    let response = server
        .oneshot_authenticated(
            reader_jwt,
            Request::builder()
                .uri(&url)
                .body(Body::empty())
                .expect("content request"),
        )
        .await
        .expect("content response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("content")
            .as_ref(),
        ECHO.as_bytes()
    );
    server
        .revoke_role(&reader, "publication_source")
        .await
        .expect("revoke source");
    for (method, path) in [
        ("GET", list),
        ("GET", format!("{base}/echo?attempt=1")),
        ("GET", format!("{base}/file?attempt=1")),
        ("POST", format!("{base}/file/download?attempt=1")),
    ] {
        let (status, denial) =
            call(&server, reader_jwt, method, &path, serde_json::Value::Null).await;
        assert!(!status.is_success(), "{path}: {denial}");
        assert!(!denial.to_string().contains(ECHO), "{denial}");
    }
    let response = server
        .oneshot_authenticated(
            reader_jwt,
            Request::builder()
                .uri(&url)
                .body(Body::empty())
                .expect("content request"),
        )
        .await
        .expect("content response");
    assert!(
        !response.status().is_success(),
        "previous plan cannot bypass revocation"
    );
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("refusal body");
    assert!(!String::from_utf8_lossy(&body).contains(ECHO));
    server
        .grant_role(&reader, "publication_source")
        .await
        .expect("restore source");
    let client = cards(server.base_url().expect("URL"), &author);
    let registry = Cards::connect_with(&client).await.expect("cards");
    registry
        .delete(CardSelector::exact(verifier))
        .await
        .expect("retire verifier");
    registry
        .delete(CardSelector::exact(rule))
        .await
        .expect("retire rule");
    let (status, value) = call(
        &server,
        reader_jwt,
        "GET",
        &format!("{base}/echo?attempt=1"),
        serde_json::Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert!(
        value.to_string().contains(ECHO),
        "retained source remains authorized"
    );
    let response = server
        .oneshot_authenticated(
            reader_jwt,
            Request::builder()
                .uri(&url)
                .body(Body::empty())
                .expect("content request"),
        )
        .await
        .expect("retained content response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("retained bytes")
            .as_ref(),
        ECHO.as_bytes()
    );
    server.shutdown().await.expect("shutdown");
}

/// Retired source Cards remain readable for retained history under their grants.
#[tokio::test]
async fn retained_requirement_lifecycle() {
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("history-reader", &["editor"])
        .await
        .expect("user")
    else {
        panic!("expected a user");
    };
    let client = cards(server.base_url().expect("URL"), &jwt);
    let registry = Cards::connect_with(&client).await.expect("cards");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../examples/requirements/verifier.yaml"
    );
    let receipt = registry.declare(fixture).await.expect("graph");
    let selection: RequirementSelection = serde_json::from_value(json!({"requirement_sets":[
        {"kind":"RequirementSet", "name":"core-answers", "version":"1.0.0"},
        {"kind":"RequirementSet", "name":"reviewed-answers", "version":"1.0.0"}
    ]}))
    .expect("selection");
    let manifest = registry
        .resolve_requirements(&selection)
        .await
        .expect("manifest");
    let seed = server.verification_fixture().await.expect("fixture");
    let (subject, _) = seed.service("retained-subject").await.expect("subject");
    let (status, run) = super::pg_verification_routes::execute(
        &server,
        &jwt,
        json!({
            "verifier_card_uid":receipt.root.uid, "card_uid":subject,
            "inputs":{"answer":{"kind":"json", "value":1}}
        })
        .to_string(),
    )
    .await;
    assert!(status.is_success(), "{run}");
    server.flush_bifrost().await.expect("flush");
    let request = RequirementHistoryRequest {
        rule: manifest.requirements[0].reference.clone(),
        subject: None,
        limit: None,
        after: None,
    };
    let mut history = None;
    for _ in 0..100 {
        let page = registry
            .requirement_history(&request)
            .await
            .expect("history");
        if !page.entries.is_empty() {
            history = Some(page);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let history = history.expect("published history");
    registry
        .delete(CardSelector::exact(receipt.root))
        .await
        .expect("retire verifier");
    for set in &manifest.requirement_sets {
        registry
            .delete(CardSelector::exact(set.clone()))
            .await
            .expect("retire set");
    }
    registry
        .delete(CardSelector::exact(request.rule.clone()))
        .await
        .expect("retire rule");
    assert!(registry.resolve_requirements(&selection).await.is_err());
    assert_eq!(
        registry
            .requirement_history(&request)
            .await
            .expect("retained history"),
        history
    );
    let path = format!(
        "/v1/verification/executions/{}",
        run["execution_id"].as_str().expect("execution")
    );
    assert!(read_status(&server, &jwt, &path).await.is_success());
    server.shutdown().await.expect("shutdown");
}

/// A hidden subject or contributing set cannot consume a history page or cursor.
/// Granting the second set adds mapped checks only for the allowed subject.
///
/// # Panics
/// Panics if fixture setup fails or a page differs from the authorized occurrences.
#[tokio::test(flavor = "current_thread")]
async fn requirement_history_filters_subjects_and_sets_before_paging() {
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::verification::execution::RequirementHistoryPosition;

    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("page-author", &["editor"])
        .await
        .expect("author")
    else {
        panic!("expected user");
    };
    let url = server.base_url().expect("bound server");
    let client = cards(url, &jwt);
    let author = Cards::connect_with(&client).await.expect("author client");
    let verifier = author
        .declare(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../examples/requirements/verifier.yaml"
        ))
        .await
        .expect("graph")
        .root;
    let seed = server.verification_fixture().await.expect("fixture");
    let (visible, _) = seed.service("page-subject").await.expect("first release");
    let (hidden, _) = seed
        .release("page-subject", "2.0.0")
        .await
        .expect("second release");
    let mut runs = Vec::new();
    for uid in [&visible, &hidden, &visible, &hidden] {
        let (status, run) = super::pg_verification_routes::execute(
            &server,
            &jwt,
            json!({
                "verifier_card_uid":verifier.uid, "card_uid":uid,
                "inputs":{"answer":{"kind":"json","value":1}}
            })
            .to_string(),
        )
        .await;
        assert!(status.is_success(), "{run}");
        assert_eq!(run["subject"]["uid"], json!(uid));
        runs.push(run);
    }
    server.flush_bifrost().await.expect("results flush");
    let mut request = RequirementHistoryRequest {
        rule: serde_json::from_value(
            runs[0]["outcome"]["requirements"][0]["lineage"]["rule"].clone(),
        )
        .expect("rule"),
        subject: None,
        limit: None,
        after: None,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let all = loop {
        let page = author
            .requirement_history(&request)
            .await
            .expect("author history");
        if page.entries.len() == 12 {
            break page.entries;
        }
        assert!(tokio::time::Instant::now() < deadline, "{page:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let (chunks, remainder) = all.as_chunks::<3>();
    assert!(remainder.is_empty());
    for (entries, run) in chunks.iter().zip(&runs) {
        for entry in entries {
            assert_eq!(json!(entry.lineage.execution_id), run["execution_id"]);
            assert_eq!(json!(entry.lineage.subject), run["subject"]);
        }
    }
    let subject: CardRef = serde_json::from_value(runs[0]["subject"].clone()).expect("subject");
    let sets = &runs[0]["outcome"]["requirements"][1]["lineage"]["set_refs"];
    let sets: [CardRef; 2] = serde_json::from_value(sets.clone()).expect("both sets");
    let scope = |r: &CardRef| CardPermissionScope::exact(r, r.uid.clone().expect("UID"));
    let read = |r: &CardRef| Permission::card_read().at(PermissionScope::Card(scope(r)));
    server
        .seed_role(
            "page_reader",
            &[
                read(&request.rule),
                read(&verifier),
                read(&sets[0]),
                // Card read includes execution read at the same exact version.
                read(&subject),
            ],
        )
        .await
        .expect("scoped reader");
    server
        .seed_role("page_second_set", &[read(&sets[1])])
        .await
        .expect("set grant");
    let user = server
        .bootstrap_user("page-reader", &["page_reader"])
        .await
        .expect("reader");
    let Bootstrap::User { jwt, .. } = &user else {
        panic!("expected user");
    };
    let scoped_client = cards(url, jwt);
    let reader = Cards::connect_with(&scoped_client)
        .await
        .expect("reader client");
    let allowed = all
        .iter()
        .filter(|e| e.lineage.subject.as_ref() == Some(&subject))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(allowed.len(), 6);
    let exact = author
        .requirement_history(&RequirementHistoryRequest {
            subject: Some(subject),
            ..request.clone()
        })
        .await
        .expect("exact subject");
    assert_eq!(exact.entries, allowed);
    assert!(exact.next.is_none());
    request.limit = Some(1);
    for both_sets in [false, true] {
        if both_sets {
            server
                .grant_role(&user, "page_second_set")
                .await
                .expect("grant second set");
        }
        let expected = allowed
            .iter()
            .filter(|e| both_sets || e.id.as_str() == "direct-answer")
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), if both_sets { 6 } else { 2 });
        request.after = None;
        for (index, entry) in expected.iter().copied().enumerate() {
            let page = reader
                .requirement_history(&request)
                .await
                .expect("scoped history");
            assert_eq!(page.entries.as_slice(), std::slice::from_ref(entry));
            assert_eq!(
                page.next,
                (index + 1 < expected.len()).then(|| RequirementHistoryPosition {
                    execution_id: entry.lineage.execution_id,
                    id: entry.id.clone(),
                    item_index: entry.item_index,
                    iteration_index: entry.iteration_index,
                })
            );
            assert_eq!(
                reader
                    .requirement_history(&request)
                    .await
                    .expect("stable page"),
                page
            );
            request.after = page.next;
        }
    }
    server.shutdown().await.expect("shutdown");
}
