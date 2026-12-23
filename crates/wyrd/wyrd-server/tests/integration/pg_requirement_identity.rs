//! Exact requirement provenance through registration, reverse lookup and execution.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use wyrd_client::cards::Cards;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::{RelatedCardsRequest, RelatedDirection};
use wyrd_spec::verification::execution::{RequirementHistoryEntry, RequirementHistoryRequest};
use wyrd_testing::WyrdTestServer;

use super::pg_card_declaration_route::{submit, user_jwt};
use super::pg_protected_requirements::{call, register};
use super::pg_requirements::cards;
use super::pg_verification_routes::execute;

/// Build an exact declaration with no client-supplied relationships.
fn card(kind: &str, name: &str, version: &str, spec: Value) -> Value {
    json!({"apiVersion":"wyrd/v1", "kind":kind,
           "metadata":{"name":name,"version":version}, "spec":spec})
}

/// Bind one check to either a selected set member or a direct rule.
fn binding(rule: &CardRef, set: Option<&CardRef>) -> Value {
    let mut bindings = json!({"checks":[{"id":"answer","requirement":rule,
        "check":{"kind":"assert","path":"inputs.answer","operator":"equals","expected":1}}]});
    if let Some(source) = set {
        bindings["requirement_sets"] = json!([source]);
    } else {
        bindings["requirements"] = json!([rule]);
    }
    json!({"inputs":{"answer":{"type":"json"}}, "requirement_bindings":bindings})
}

/// Execute the registered version and read the same occurrence from retained history.
///
/// # Panics
/// Panics if the invocation is missing, duplicated or attributed to a different source.
async fn run_and_read(
    server: &WyrdTestServer,
    jwt: &str,
    registry: &Cards,
    verifier: &CardRef,
    subject: &CardRef,
    rule: &CardRef,
    set: Option<&CardRef>,
) -> RequirementHistoryEntry {
    let (status, result) = execute(
        server,
        jwt,
        json!({
            "verifier_card_uid":verifier.uid, "card_uid":subject.uid,
            "inputs":{"answer":{"kind":"json","value":1}}
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["outcome"]["verdict"], "passed");
    let checks = result["outcome"]["requirements"]
        .as_array()
        .expect("checks");
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["id"], "answer");
    assert_eq!(checks[0]["statement"], "The answer equals one.");
    let lineage = &checks[0]["lineage"];
    assert_eq!(lineage["rule"], json!(rule));
    assert_eq!(lineage["verifier"], json!(verifier));
    assert_eq!(lineage["subject"], json!(subject));
    assert_eq!(lineage["execution_id"], result["execution_id"]);
    assert_eq!(lineage["direct"], set.is_none());
    assert_eq!(lineage["set_refs"], json!(set.as_slice()));
    let request = RequirementHistoryRequest {
        rule: rule.clone(),
        subject: Some(subject.clone()),
        limit: None,
        after: None,
    };
    server.flush_bifrost().await.expect("flush result");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let page = registry
            .requirement_history(&request)
            .await
            .expect("history");
        assert!(page.next.is_none());
        let mut matches = page
            .entries
            .into_iter()
            .filter(|row| json!(row.lineage.execution_id) == result["execution_id"]);
        if let Some(row) = matches.next() {
            assert!(matches.next().is_none());
            assert_eq!(row.id.as_str(), "answer");
            // The direct response omits the digest retained in authorized history.
            let mut public = row.lineage.clone();
            assert!(public.configuration_digest.take().is_some());
            assert_eq!(json!(public), *lineage);
            assert_eq!(json!(row.outcome), checks[0]["outcome"]);
            return row;
        }
        assert!(tokio::time::Instant::now() < deadline, "missing occurrence");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A set substitution and a same-text rule version change each require a fresh
/// Verifier version. Old occurrences and incoming edges keep their original pins.
///
/// # Panics
/// Panics on setup failure, accepted drift, lost history or an incorrect reverse edge.
#[tokio::test(flavor = "current_thread")]
async fn rebindings_preserve_exact_history_and_reverse_edges() {
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server");
    let jwt = user_jwt(&server, "pin-author", &["editor"]).await;
    let client = cards(server.base_url().expect("server URL"), &jwt);
    let registry = Cards::connect_with(&client).await.expect("cards");
    let subject = register(
        &server,
        &jwt,
        "pin-subject",
        card("Service", "pin-subject", "1.0.0", json!({})),
    )
    .await;
    let rule = |version| {
        card(
            "Requirement",
            "same-answer",
            version,
            json!({"statement":"The answer equals one."}),
        )
    };
    let first = register(&server, &jwt, "rule-one", rule("1.0.0")).await;
    let second = register(&server, &jwt, "rule-two", rule("2.0.0")).await;
    let set = |name| card("RequirementSet", name, "1.0.0", json!({"members":[first]}));
    let core = register(&server, &jwt, "set-core", set("core")).await;
    let review = register(&server, &jwt, "set-review", set("review")).await;
    for (name, old_set, new_set, new_rule) in [
        ("set-rebind", Some(&core), Some(&review), &first),
        ("rule-rebind", None, None, &second),
    ] {
        let original = card("Verifier", name, "1.0.0", binding(&first, old_set));
        let old = register(&server, &jwt, &format!("{name}-original"), original).await;
        let before = run_and_read(&server, &jwt, &registry, &old, &subject, &first, old_set).await;
        let changed = binding(new_rule, new_set);
        let (status, problem) = submit(
            &server,
            &jwt,
            &format!("{name}-drift"),
            vec![card("Verifier", name, "1.0.0", changed.clone())],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{problem}");
        assert_eq!(problem["code"], "WYRD_REGISTRY_409_SPEC_DRIFT", "{problem}");
        let new = register(
            &server,
            &jwt,
            &format!("{name}-new"),
            card("Verifier", name, "2.0.0", changed),
        )
        .await;
        assert_ne!(old.uid, new.uid);
        let after = run_and_read(&server, &jwt, &registry, &new, &subject, new_rule, new_set).await;
        assert_ne!(before.lineage.execution_id, after.lineage.execution_id);
        let history = registry
            .requirement_history(&RequirementHistoryRequest {
                rule: first.clone(),
                subject: Some(subject.clone()),
                limit: None,
                after: None,
            })
            .await
            .expect("original history");
        let previous: Vec<_> = history
            .entries
            .iter()
            .filter(|e| e.lineage.execution_id == before.lineage.execution_id)
            .collect();
        assert_eq!(previous, [&before]);
        assert_eq!(history.entries.contains(&after), new_rule == &first);
        for (source, target) in [
            (old_set.unwrap_or(&first), &old),
            (new_set.unwrap_or(new_rule), &new),
        ] {
            let page = registry
                .related(&RelatedCardsRequest {
                    card_ref: source.clone(),
                    direction: RelatedDirection::Inbound,
                    kinds: vec![CardKind::Verifier],
                    include_spec: false,
                    include_inbound: false,
                    cursor: None,
                })
                .await
                .expect("incoming declarations");
            assert!(page.next_cursor.is_none());
            let pins: Vec<_> = page
                .items
                .iter()
                .filter(|item| item.card.name == target.name)
                .map(|item| &item.card.card_uid)
                .collect();
            assert_eq!(pins, [target.uid.as_ref().expect("registered UID")]);
        }
    }
    server.shutdown().await.expect("shutdown");
}

/// A rejected set or binding must leave no registered Card, including when a
/// supplied member is real but missing from the selected set.
///
/// # Panics
/// Panics if a malformed declaration succeeds or its exact pin becomes readable.
#[tokio::test(flavor = "current_thread")]
async fn invalid_rule_graphs_leave_no_registered_root() {
    let server = WyrdTestServer::builder()
        .with_requirement_writes()
        .start_bound()
        .await
        .expect("server");
    let jwt = user_jwt(&server, "invalid-author", &["editor"]).await;
    let rule = |name, version| {
        card(
            "Requirement",
            name,
            version,
            json!({"statement":"The answer equals one."}),
        )
    };
    let first = register(&server, &jwt, "rule-one", rule("answer", "1.0.0")).await;
    let later = register(&server, &jwt, "rule-two", rule("answer", "2.0.0")).await;
    let other = register(&server, &jwt, "rule-other", rule("other-answer", "1.0.0")).await;
    let source = register(
        &server,
        &jwt,
        "set-control",
        card(
            "RequirementSet",
            "answer-set",
            "1.0.0",
            json!({"members":[first]}),
        ),
    )
    .await;
    let valid = binding(&first, Some(&source));
    let control = register(
        &server,
        &jwt,
        "valid-control",
        card("Verifier", "valid-control", "1.0.0", valid.clone()),
    )
    .await;
    let mut invalid = vec![
        ("RequirementSet", "nested-set", json!({"members":[source]})),
        ("RequirementSet", "wrong-kind", json!({"members":[control]})),
        (
            "RequirementSet",
            "mixed-versions",
            json!({"members":[first,later]}),
        ),
        ("RequirementSet", "empty-set", json!({"members":[]})),
    ];
    let check = &valid["requirement_bindings"]["checks"][0];
    for (name, path, value) in [
        (
            "unselected-rule",
            "/requirement_bindings/checks",
            json!([check,{"id":"extra","requirement":other,"check":check["check"]}]),
        ),
        (
            "duplicate-block",
            "/requirement_bindings/checks",
            json!([check, check]),
        ),
        (
            "wrong-pin",
            "/requirement_bindings/checks/0/requirement/uid",
            json!(other.uid),
        ),
        (
            "incompatible-input",
            "/requirement_bindings/checks/0/check/path",
            json!("inputs.undeclared"),
        ),
    ] {
        let mut spec = valid.clone();
        *spec.pointer_mut(path).expect("control field") = value;
        invalid.push(("Verifier", name, spec));
    }
    let mut missing = valid.clone();
    missing["requirement_bindings"]["requirements"] = json!([other]);
    invalid.push(("Verifier", "missing-mapping", missing));
    let mut conflicting = valid.clone();
    conflicting["requirements"] =
        json!([{"id":"other","requirement":later,"check":check["check"]}]);
    invalid.push(("Verifier", "conflicting-rule-versions", conflicting));
    let mut forged = valid.clone();
    forged["requirements"] = json!([{"id":"other","requirement":first,"statement":"Changed by caller","check":check["check"]}]);
    invalid.push(("Verifier", "forged-statement", forged));
    for (kind, name, spec) in invalid {
        let (status, problem) =
            submit(&server, &jwt, name, vec![card(kind, name, "1.0.0", spec)]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {problem}");
        if name == "forged-statement" {
            // The exclusive claim form fails during typed Card decoding.
            assert_eq!(
                problem["code"], "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
                "{problem}"
            );
            let detail = problem["detail"].as_str().expect("Card decode diagnostic");
            assert!(
                detail.contains("requirements[0]") && detail.contains("statement or requirement"),
                "{problem}"
            );
        } else {
            let (rule, path, reason) = match name {
                "nested-set" | "wrong-kind" => {
                    ("requirement", "members[0]", "member must be a Requirement")
                }
                "mixed-versions" => ("requirement", "members[1]", "conflicting rule versions"),
                "empty-set" => ("requirement", "members", "must have members"),
                "unselected-rule" => ("requirement", "checks", "check must name a selected rule"),
                "missing-mapping" => ("requirement", "checks", "each selected rule needs a check"),
                "wrong-pin" => ("requirement", "selection", "dependency is unavailable"),
                "conflicting-rule-versions" => ("requirement", "selection", "conflicting versions"),
                "duplicate-block" => ("duplicate_id", "answer", "unique"),
                "incompatible-input" => (
                    "unknown_reference",
                    "requirements[0].check",
                    "inputs.undeclared",
                ),
                _ => panic!("missing expected diagnostic for {name}"),
            };
            assert_eq!(
                problem["code"], "WYRD_SPEC_400_VALIDATION",
                "{name}: {problem}"
            );
            assert_eq!(problem["details"]["rule"], rule, "{name}: {problem}");
            assert_eq!(problem["details"]["path"], path, "{name}: {problem}");
            assert!(
                problem["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains(reason)),
                "{name}: {problem}"
            );
        }
        let (status, _) = call(
            &server,
            &jwt,
            "GET",
            &format!("/v1/cards/by-ref?kind={kind}&name={name}&version=1.0.0"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name} persisted");
    }
    server.shutdown().await.expect("shutdown");
}
