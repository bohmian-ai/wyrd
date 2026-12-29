//! GitHub delivery of `pull_request` executions: the connected tenant's
//! pull request is admitted and extracted as in
//! [`pg_github_pull_request_extraction`](super::pg_github_pull_request_extraction),
//! its Verifiers run on the queued runtime, and each execution's Check and
//! `COMMENT` review land on the local GitHub, rendered from retained
//! outputs and source, with one outcome in execution inspection.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};
use wyrd_runtime::Permission;
use wyrd_runtime::permission::{Action, Resource};
use wyrd_spec::auth::{CardPermissionScope, PermissionScope, PrincipalId};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::CardName;
use wyrd_testing::github::DeliveryFault;
use wyrd_testing::{Bootstrap, WyrdTestServerBuilder};

use super::pg_github_pull_request_extraction::{
    Deployment, HANDLER_A, INSTALLATION, PATCH_A, PR, REPOSITORY, hold_scribe, sha,
};
use wyrd_testing::server_journeys::github_pr::expire_receipts;

/// The requirement every Verifier here is judged by: the change touches a
/// file.
const CHANGES: &str = "    - id: changes\n      statement: The reviewed change touches a file\n      check: {kind: assert, path: steps.pr.output.changes.files, operator: is_non_empty}\n";

/// An Agent whose Prompt answers in the standard `code_review` format.
const REVIEWER: &str = "apiVersion: wyrd/v1\nkind: Agent\nmetadata:\n  name: reviewer\n  version: 1.0.0\nspec:\n  execution_route: {kind: wyrd_gateway, deployment: openai}\n  run_config: {max_iterations: 1}\n  prompt:\n    provider: openai\n    model: gpt-4o\n    response_format: code_review\n    messages:\n      - role: user\n        content: \"Review pull request {{pr}}.\"\n";

/// The Verifier `name`: extract the pull request, run `steps`, and judge
/// `requirements`.
fn verifier(name: &str, steps: &str, requirements: &str) -> String {
    format!(
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: {name}\n  version: 1.0.0\nspec:\n  description: {name} reviews the pull request.\n  steps:\n    - id: pr\n      action: {{kind: extract, extractor: pull_request}}\n{steps}  requirements:\n{requirements}"
    )
}

/// Code step `id` after the extraction, with step options `options`,
/// returning the Python expression `value` from `review(**inputs)`.
fn code(id: &str, options: &str, inputs: &[(&str, &str)], value: &str) -> String {
    let params: Vec<&str> = inputs.iter().map(|(name, _)| *name).collect();
    let bound: Vec<String> = inputs
        .iter()
        .map(|(name, reference)| format!("{name}: {reference}"))
        .collect();
    format!(
        "    - id: {id}\n      depends_on: [pr]\n{options}      action:\n        kind: code\n        entrypoint: review\n        inputs: {{{}}}\n        source: {{inline: \"def review({}):\\n    return {value}\\n\"}}\n",
        bound.join(", "),
        params.join(", ")
    )
}

/// A Python literal `code_review` report summarized by the Python
/// expression `summary`, with complete coverage and no findings.
fn report(summary: &str) -> String {
    format!(
        "{{'format': 'code_review', 'version': 1, 'summary': {summary}, 'coverage': {{'complete': True, 'limitations': []}}, 'findings': []}}"
    )
}

/// The Repository binding each of `verifiers` to pull requests.
fn policy(verifiers: &[&str]) -> String {
    let bound: Vec<String> = verifiers
        .iter()
        .map(|name| {
            format!("    - verifier: ./{name}.yaml\n      runs_on: {{kind: pull_request}}\n")
        })
        .collect();
    let bound = bound.concat();
    format!(
        "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.0\nspec:\n  repository_id: \"4242\"\n  verified_by:\n{bound}"
    )
}

/// Start with `verifiers` (file stem, Card) bound to pull requests beside
/// the `extra` Cards they use, serving head `a…` of PR [`PR`].
///
/// # Panics
/// Panics when the deployment does not start or its Cards do not declare.
async fn bound(verifiers: &[(&str, String)], extra: &[(&str, &str)]) -> Deployment {
    bound_on(
        verifiers,
        extra,
        WyrdTestServerBuilder::with_verification_runtime_for_test,
    )
    .await
}

/// As [`bound`], on the server `configure` describes.
///
/// # Panics
/// As [`bound`].
pub(super) async fn bound_on(
    verifiers: &[(&str, String)],
    extra: &[(&str, &str)],
    configure: impl FnOnce(WyrdTestServerBuilder) -> WyrdTestServerBuilder,
) -> Deployment {
    let names: Vec<&str> = verifiers.iter().map(|(name, _)| *name).collect();
    let files: Vec<(String, String)> = verifiers
        .iter()
        .map(|(name, card)| (format!("{name}.yaml"), card.clone()))
        .chain(
            extra
                .iter()
                .map(|(file, card)| ((*file).to_owned(), (*card).to_owned())),
        )
        .chain([("policy.yaml".to_owned(), policy(&names))])
        .collect();
    let cards: Vec<(&str, &str)> = files
        .iter()
        .map(|(file, card)| (file.as_str(), card.as_str()))
        .collect();
    let deployment = Deployment::launch(&cards, configure).await;
    deployment.head(&sha('a'), &sha('8'), HANDLER_A);
    deployment.compare(&sha('c'), &sha('a'), &sha('c'), HANDLER_A, PATCH_A);
    deployment
}

/// One execution's Check and the inspection serving its delivery outcome.
struct Delivered {
    /// The Check as GitHub holds it.
    check: Value,
    /// `GET /v1/tenants/{tenantKey}/verification/executions/{id}` of its execution.
    served: Value,
}

/// Every Check on the repository, by name, once `count` are completed and
/// each execution's outcome for its completed state is in inspection.
///
/// # Panics
/// Panics when that does not happen in two minutes.
async fn delivered(deployment: &Deployment, count: usize) -> BTreeMap<String, Delivered> {
    let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
    loop {
        let checks = deployment.mock.check_runs(REPOSITORY);
        if checks.len() == count && checks.iter().all(|check| check["status"] == "completed") {
            let mut found = BTreeMap::new();
            for check in &checks {
                let served = deployment
                    .get(&format!(
                        "/v1/tenants/test-tenant-1/verification/executions/{}",
                        check["external_id"].as_str().expect("external id")
                    ))
                    .await;
                if served["status"] != "completed"
                    || served["github_delivery"]["status"] == "pending"
                {
                    break;
                }
                let name = check["name"].as_str().expect("name").to_owned();
                found.insert(
                    name,
                    Delivered {
                        check: check.clone(),
                        served,
                    },
                );
            }
            if found.len() == count {
                return found;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{count} Checks were never all delivered: {checks:#?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The reviews on PR [`PR`] carrying `execution`'s marker.
fn reviews_of(deployment: &Deployment, execution: &str) -> Vec<Value> {
    let marker = format!("<!-- wyrd:execution:{execution} -->");
    deployment
        .mock
        .reviews(REPOSITORY, PR)
        .into_iter()
        .filter(|review| {
            review["body"]
                .as_str()
                .is_some_and(|body| body.contains(&marker))
        })
        .collect()
}

/// The reviewer's model answers every review with `report`.
async fn answers_with(deployment: &Deployment, report: &Value) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Review pull request"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-review", "object": "chat.completion", "created": 1, "model": "gpt-4o",
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": report.to_string()}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&deployment.model)
        .await;
}

/// An Agent's `code_review` report becomes the execution's one Check and
/// one `COMMENT` review on the reviewed commit: a finding inside the diff
/// is an inline comment carrying its exact suggestion, one without a
/// location stays in the summary, one in a selected unchanged context span
/// stays in the summary as valid, and anchors the retained source does not
/// hold (a file it never read, another commit, lines past the end) are
/// refused by name, never moved. An empty report is still reviewed. Every
/// severity is shown. The authored requirement alone decides the verdict:
/// a critical finding does not fail it, and an empty report with
/// incomplete coverage does not pass it.
///
/// # Panics
/// Panics when a Check, review or outcome differs.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_review_report_becomes_one_check_and_one_comment_review() {
    let at = |path: &str, commit: &str, start: u32, end: u32| json!({"path": path, "commit": commit, "start_line": start, "end_line": end});
    let head = sha('a');
    let fix = "export const handle = (id: string) => lookupUser(id.trim().toLowerCase());\n";
    let finding = |id: &str, severity: &str, locations: Value, remediation: Value| {
        json!({"id": id, "severity": severity, "confidence": "high", "title": format!("Finding {id}"),
               "explanation": format!("Explained {id}."), "locations": locations, "evidence": [],
               "remediation": remediation})
    };
    let agent_report = json!({
        "format": "code_review", "version": 1, "summary": "The handler normalizes ids.",
        "coverage": {"complete": true, "limitations": []},
        "findings": [
            finding("F-1", "critical", json!([at("src/handler.ts", &head, 3, 3)]),
                    json!({"explanation": "Lower-case it too.",
                           "suggested_edit": {"location": at("src/handler.ts", &head, 3, 3), "replacement": fix}})),
            finding("F-2", "high", json!([at("src/user.ts", &head, 2, 2)]), Value::Null),
            finding("F-3", "medium", json!([]), Value::Null),
            finding("F-4", "low", json!([at("src/handler.ts", &head, 3, 3)]),
                    json!({"explanation": "Edit another commit.",
                           "suggested_edit": {"location": at("src/handler.ts", &sha('b'), 3, 3), "replacement": fix}})),
            finding("F-5", "low", json!([at("src/handler.ts", &head, 40, 41)]), Value::Null),
            finding("F-6", "low", json!([at("src/missing.ts", &head, 1, 1)]), Value::Null),
        ],
    });
    let agent = verifier(
        "agent-review",
        "    - id: review\n      depends_on: [pr]\n      action:\n        kind: agent\n        agent: ./reviewer.yaml\n        inputs: {pr: steps.pr.output.pr}\n",
        CHANGES,
    );
    let incomplete = verifier(
        "incomplete-review",
        &code(
            "review",
            "",
            &[],
            "{'format': 'code_review', 'version': 1, 'summary': 'Nothing found.', 'coverage': {'complete': False, 'limitations': ['Tests were not read.']}, 'findings': []}",
        ),
        &format!(
            "{CHANGES}    - id: covered\n      statement: The review covered the whole change\n      check: {{kind: assert, path: steps.review.output.coverage.complete, operator: equals, expected: true}}\n"
        ),
    );
    let deployment = bound(
        &[("agent-review", agent), ("incomplete-review", incomplete)],
        &[("reviewer.yaml", REVIEWER)],
    )
    .await;
    answers_with(&deployment, &agent_report).await;
    deployment.admit(&head, "opened").await;

    let shown = delivered(&deployment, 2).await;
    let Delivered { check, served } = &shown["wyrd/agent-review"];
    let execution = served["execution_id"].as_str().expect("execution id");
    assert_eq!(check["head_sha"], head.as_str(), "{check}");
    assert_eq!(check["external_id"], execution, "{check}");
    assert_eq!(
        (&check["conclusion"], &check["output"]["title"]),
        (&json!("success"), &json!("Verdict: passed")),
        "a critical finding leaves the authored verdict alone: {check} {served}"
    );
    assert_eq!(served["result"]["outcome"]["verdict"], "passed", "{served}");
    let summary = check["output"]["summary"].as_str().expect("summary");
    for shown in [
        "The handler normalizes ids.",
        "[critical/high confidence] Finding F-1 (`F-1`) — `src/handler.ts:3-3`",
        "[high/high confidence] Finding F-2 (`F-2`) — `src/user.ts:2-2`\n  Explained F-2.",
        "[medium/high confidence] Finding F-3 (`F-3`)\n  Explained F-3.",
        "[low/high confidence] Finding F-4 (`F-4`) — not shown inline: `anchor_commit_mismatch`",
        "[low/high confidence] Finding F-5 (`F-5`) — not shown inline: `anchor_out_of_range`",
        "[low/high confidence] Finding F-6 (`F-6`) — not shown inline: `anchor_path_unknown`",
    ] {
        assert!(summary.contains(shown), "{shown:?} in {summary}");
    }
    assert!(check.get("annotations").is_none() && check["output"].get("annotations").is_none());
    assert_eq!(
        served["github_delivery"],
        json!({"status": "delivered", "problems": [
            {"finding": "F-4", "reason": "anchor_commit_mismatch"},
            {"finding": "F-5", "reason": "anchor_out_of_range"},
            {"finding": "F-6", "reason": "anchor_path_unknown"},
        ]}),
        "{served}"
    );
    let over_mcp = deployment
        .mcp_read(
            "verification.get_execution",
            execution.parse().expect("execution uuid"),
        )
        .await;
    assert_eq!(
        over_mcp["github_delivery"], served["github_delivery"],
        "MCP serves the same delivery outcome: {over_mcp}"
    );

    let reviews = reviews_of(&deployment, execution);
    assert_eq!(
        reviews.len(),
        1,
        "one review for the one report: {reviews:#?}"
    );
    let review = &reviews[0];
    assert_eq!(
        (&review["event"], &review["commit_id"]),
        (&json!("COMMENT"), &json!(head))
    );
    assert!(
        review["body"]
            .as_str()
            .is_some_and(|body| body.contains(&format!("<!-- wyrd:execution:{execution} -->"))),
        "{review}"
    );
    let comments = review["comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 1, "only F-1 lies inside the diff: {review}");
    assert_eq!(
        (
            &comments[0]["path"],
            &comments[0]["line"],
            &comments[0]["side"]
        ),
        (&json!("src/handler.ts"), &json!(3), &json!("RIGHT"))
    );
    let body = comments[0]["body"].as_str().expect("comment body");
    assert!(
        body.contains("**[critical/high confidence] Finding F-1 (`F-1`)**"),
        "{body}"
    );
    assert!(
        body.contains(&format!("```suggestion\n{fix}```")),
        "the suggestion replaces exactly the anchored line: {body}"
    );

    reads_and_assesses_the_review(&deployment, execution).await;
    assert_eq!(
        reviews_of(&deployment, execution).len(),
        1,
        "feedback never re-delivers the review"
    );

    let Delivered { check, served } = &shown["wyrd/incomplete-review"];
    assert_eq!(served["result"]["outcome"]["verdict"], "failed", "{served}");
    assert_eq!(check["conclusion"], "failure", "{check}");
    let summary = check["output"]["summary"].as_str().expect("summary");
    assert!(
        summary.contains("Nothing found.")
            && summary.contains("**Coverage incomplete.**\n- Tests were not read."),
        "{summary}"
    );
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    let reviews = reviews_of(
        &deployment,
        served["execution_id"].as_str().expect("execution id"),
    );
    assert_eq!(
        reviews.len(),
        1,
        "an empty report is still reviewed: {reviews:#?}"
    );
    assert_eq!(reviews[0]["event"], "COMMENT");
    assert_eq!(reviews[0]["comments"], json!([]), "with nothing inline");

    feedback_keeps_its_boundaries(
        &deployment,
        execution,
        served["execution_id"].as_str().expect("execution id"),
    )
    .await;
    overlapping_saves_settle_on_the_stored_feedback(&deployment, execution).await;
}

/// The user holding `roles`, bootstrapped as `name` in the deployment's
/// tenant, and their JWT.
///
/// # Panics
/// Panics when the user does not bootstrap.
pub(super) async fn user(
    deployment: &Deployment,
    name: &str,
    roles: &[&str],
) -> (PrincipalId, String) {
    let Bootstrap::User { id, jwt } = deployment
        .server
        .bootstrap_user(name, roles)
        .await
        .expect("the user bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    (id, jwt)
}

/// Retained feedback on the agent-review `execution` keeps its access
/// boundaries. An author's assessment survives queue cleanup and the
/// author's revocation. A reader holding only `executions:read` on the
/// Repository reads the review and feedback and cannot save. A reader of
/// only the shared Verifier, a reader of another Repository family, and
/// another tenant's administrator read and save it as an unknown
/// execution. An invalid target is refused before any lookup. The same
/// finding ID on `other`, whose report has no findings, is not found. Every
/// refusal leaves the feedback unchanged.
///
/// # Panics
/// Panics when a page, receipt or refusal differs.
async fn feedback_keeps_its_boundaries(deployment: &Deployment, execution: &str, other: &str) {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/feedback");
    let read = format!("{uri}?step=review&finding=F-3");
    let save = json!({"target": {"step": "review", "finding": "F-3"}, "assessment": "correct"});
    let (departing_id, departing) = user(
        deployment,
        "departing-assessor",
        &["editor", "finding_assessor"],
    )
    .await;
    let (status, receipt) = send(deployment, &departing, Method::PUT, &uri, Some(&save)).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let page = json!({"others": [receipt.clone()]});

    let id = Uuid::parse_str(execution).expect("execution id");
    after_queue_cleanup(deployment, id, &outcome(deployment, id).await).await;
    let (_, admin) = user(deployment, "feedback-admin", &["admin"]).await;
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/tenants/test-tenant-1/principals/{departing_id}/revoke"
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"principal_kind": "user", "reason": "The assessor left."}).to_string(),
        ))
        .expect("request builds");
    let revoked = deployment
        .server
        .oneshot_authenticated(&admin, request)
        .await
        .expect("request answers");
    assert!(revoked.status().is_success(), "{}", revoked.status());
    assert_eq!(
        deployment.get(&read).await,
        page,
        "a departed author's assessment stays readable after queue cleanup"
    );

    let family = |kind, name| CardPermissionScope::family(kind, CardName::new(name).expect("name"));
    for (role, grant) in [
        (
            "feedback_repository",
            family(CardKind::Repository, "policy"),
        ),
        ("feedback_elsewhere", family(CardKind::Repository, "other")),
        (
            "feedback_verifier",
            family(CardKind::Verifier, "agent-review"),
        ),
    ] {
        deployment
            .server
            .seed_role(role, &[Permission::executions_read(grant)])
            .await
            .expect("the role seeds");
    }

    let (_, reader) = user(
        deployment,
        "feedback-repository-reader",
        &["feedback_repository"],
    )
    .await;
    let (status, details) = send(
        deployment,
        &reader,
        Method::GET,
        &details_uri(execution),
        None,
    )
    .await;
    assert_eq!(
        (status, &details["review"]["state"]),
        (StatusCode::OK, &json!("selected")),
        "the Repository grant alone reads the review: {details}"
    );
    assert_eq!(
        send(deployment, &reader, Method::GET, &read, None).await,
        (StatusCode::OK, page.clone())
    );
    let (status, refused) = send(deployment, &reader, Method::PUT, &uri, Some(&save)).await;
    assert_eq!(
        (status, &refused["code"]),
        (
            StatusCode::FORBIDDEN,
            &json!("WYRD_PERMISSION_403_DENIED_RBAC")
        ),
        "reading is not authority to assess: {refused}"
    );

    let foreign = deployment
        .server
        .seed_tenant("feedback-foreign")
        .await
        .expect("another tenant seeds");
    let Bootstrap::User { jwt: foreign, .. } = deployment
        .server
        .bootstrap_user_in_tenant(foreign, "feedback-foreign-admin", &["admin"])
        .await
        .expect("the foreign admin bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let (_, verifier_only) = user(
        deployment,
        "feedback-verifier-reader",
        &["feedback_verifier"],
    )
    .await;
    let (_, other_family) = user(
        deployment,
        "feedback-elsewhere-reader",
        &["feedback_elsewhere"],
    )
    .await;
    // Each caller reaches the execution through its own tenant's mount.
    let home = format!(
        "/v1/tenants/{}/",
        deployment.server.pg_fixture().tenant_slug()
    );
    let elsewhere = |path: &str| path.replacen(&home, "/v1/tenants/feedback-foreign/", 1);
    let (foreign_uri, foreign_read) = (elsewhere(&uri), elsewhere(&read));
    for (who, jwt, uri, read) in [
        ("a reader of only the Verifier", &verifier_only, &uri, &read),
        ("a reader of another Repository", &other_family, &uri, &read),
        (
            "another tenant's administrator",
            &foreign,
            &foreign_uri,
            &foreign_read,
        ),
    ] {
        for (method, body) in [(Method::GET, None), (Method::PUT, Some(&save))] {
            let target = if body.is_some() { uri } else { read };
            let (status, refused) = send(deployment, jwt, method, target, body).await;
            assert_eq!(
                (status, &refused["code"]),
                (
                    StatusCode::NOT_FOUND,
                    &json!("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND")
                ),
                "{who} learns nothing: {refused}"
            );
        }
    }

    let (_, assessor) = user(
        deployment,
        "feedback-boundary-assessor",
        &["editor", "finding_assessor"],
    )
    .await;
    for (bad, field) in [
        (json!({"step": "", "finding": "F-3"}), "step"),
        (json!({"step": "review", "finding": ""}), "finding"),
    ] {
        let (status, refused) = send(
            deployment,
            &assessor,
            Method::PUT,
            &uri,
            Some(&json!({"target": bad, "assessment": "correct"})),
        )
        .await;
        assert_eq!(
            (status, &refused["code"]),
            (
                StatusCode::BAD_REQUEST,
                &json!("WYRD_VERIFICATION_400_INPUT_INVALID")
            ),
            "an empty {field} is refused: {refused}"
        );
    }
    let elsewhere_uri =
        format!("/v1/tenants/test-tenant-1/verification/executions/{other}/feedback");
    for (method, target, body) in [
        (
            Method::GET,
            format!("{elsewhere_uri}?step=review&finding=F-3"),
            None,
        ),
        (Method::PUT, elsewhere_uri.clone(), Some(&save)),
    ] {
        let (status, refused) = send(deployment, &assessor, method, &target, body).await;
        assert_eq!(
            (status, &refused["code"]),
            (
                StatusCode::NOT_FOUND,
                &json!("WYRD_VERIFICATION_404_FINDING_NOT_FOUND")
            ),
            "the same finding ID on another execution is its own, absent finding: {refused}"
        );
    }
    assert_eq!(
        deployment.get(&read).await,
        page,
        "no refusal changed the feedback"
    );
}

/// `method uri` with optional JSON `body` as the holder of `jwt`; the
/// status and JSON answer.
///
/// # Panics
/// Panics when the request does not answer JSON.
async fn send(
    deployment: &Deployment,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let response = deployment
        .server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 22)
        .await
        .expect("body reads");
    (status, serde_json::from_slice(&bytes).expect("JSON answer"))
}

/// The review reader of the agent-review `execution`: details name the
/// selected report and place each finding exactly as delivery did, each
/// retained anchor pointing at source text inside the extraction; then a
/// principal holding `executions:write` saves, replays, revises, and
/// conflicts on one finding, which the editor reads as another author's
/// over HTTP and MCP, while the editor's own save is refused.
///
/// # Panics
/// Panics when an inspection, receipt, page or refusal differs.
async fn reads_and_assesses_the_review(deployment: &Deployment, execution: &str) {
    let details = deployment.get(&details_uri(execution)).await;
    let review = &details["review"];
    assert_eq!(
        (&review["state"], &review["source"]),
        (&json!("selected"), &json!({"step": "review"})),
        "{review}"
    );
    let findings = review["findings"].as_array().expect("findings");
    let by_id = |id: &str| {
        findings
            .iter()
            .find(|finding| finding["id"] == id)
            .unwrap_or_else(|| panic!("{id} in {review}"))
    };
    assert_eq!(
        by_id("F-1")["comment"],
        json!({"placement": "inline", "suggestion": true})
    );
    assert_eq!(by_id("F-2")["comment"], json!({"placement": "summary"}));
    assert_eq!(by_id("F-3")["comment"], json!({"placement": "summary"}));
    assert_eq!(by_id("F-3")["anchors"], json!([]));
    for (id, reason) in [
        ("F-4", "anchor_commit_mismatch"),
        ("F-5", "anchor_out_of_range"),
        ("F-6", "anchor_path_unknown"),
    ] {
        assert_eq!(
            by_id(id)["comment"],
            json!({"placement": "refused", "reason": reason}),
            "delivery refused {id} the same way"
        );
    }
    let pr = details["outcome"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|step| step["id"] == "pr")
        .expect("the extraction step");
    let anchor = &by_id("F-1")["anchors"][0];
    assert_eq!(
        (
            &anchor["role"],
            &anchor["source"]["state"],
            &anchor["source"]["step"]
        ),
        (&json!("location"), &json!("retained"), &json!("pr")),
        "{anchor}"
    );
    let text = pr["output"]
        .pointer(anchor["source"]["pointer"].as_str().expect("pointer"))
        .and_then(Value::as_str)
        .expect("the pointer names retained source text");
    assert!(text.contains("lookupUser(id.trim())"), "{text}");

    let target = json!({"step": "review", "finding": "F-1"});
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/feedback");
    let (status, refused) = send(
        deployment,
        &deployment.jwt,
        Method::PUT,
        &uri,
        Some(&json!({"target": target, "assessment": "correct"})),
    )
    .await;
    assert_eq!(
        (status, &refused["code"]),
        (
            StatusCode::FORBIDDEN,
            &json!("WYRD_PERMISSION_403_DENIED_RBAC")
        ),
        "the editor holds executions:read only: {refused}"
    );
    deployment
        .server
        .seed_role(
            "finding_assessor",
            &[Permission {
                resource: Resource::Executions,
                action: Action::Write,
                scope: PermissionScope::All,
            }],
        )
        .await
        .expect("the assessor role seeds");
    let Bootstrap::User { jwt: assessor, .. } = deployment
        .server
        .bootstrap_user("finding-assessor", &["editor", "finding_assessor"])
        .await
        .expect("the assessor bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let saved = |status: StatusCode, answer: &Value| {
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer.clone()
    };
    let first_body =
        json!({"target": target, "assessment": "incorrect", "note": "The id is trimmed upstream."});
    let (status, answer) = send(deployment, &assessor, Method::PUT, &uri, Some(&first_body)).await;
    let first = saved(status, &answer);
    assert_eq!(
        (
            &first["revision"],
            &first["assessment"],
            &first["author"]["principal_kind"]
        ),
        (&json!(1), &json!("incorrect"), &json!("user")),
        "{first}"
    );
    let (status, answer) = send(deployment, &assessor, Method::PUT, &uri, Some(&first_body)).await;
    assert_eq!(
        saved(status, &answer),
        first,
        "an identical save replays the receipt"
    );
    let changed = json!({"target": target, "assessment": "not_actionable"});
    let (status, answer) = send(deployment, &assessor, Method::PUT, &uri, Some(&changed)).await;
    assert_eq!(
        (status, &answer["code"]),
        (
            StatusCode::CONFLICT,
            &json!("WYRD_VERIFICATION_409_FEEDBACK_CONFLICT")
        ),
        "a change must name the revision it read: {answer}"
    );
    let mut current = changed.clone();
    current["expected_revision"] = json!(1);
    let (status, answer) = send(deployment, &assessor, Method::PUT, &uri, Some(&current)).await;
    let revised = saved(status, &answer);
    assert_eq!(
        (&revised["revision"], revised.get("note")),
        (&json!(2), None),
        "{revised}"
    );
    let mut stale = first_body.clone();
    stale["expected_revision"] = json!(1);
    let (status, answer) = send(deployment, &assessor, Method::PUT, &uri, Some(&stale)).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a stale revision changes nothing: {answer}"
    );
    let (status, answer) = send(
        deployment,
        &assessor,
        Method::PUT,
        &uri,
        Some(&json!({"target": {"step": "review", "finding": "F-9"}, "assessment": "correct"})),
    )
    .await;
    assert_eq!(
        (status, &answer["code"]),
        (
            StatusCode::NOT_FOUND,
            &json!("WYRD_VERIFICATION_404_FINDING_NOT_FOUND")
        ),
        "{answer}"
    );

    let read = format!("{uri}?step=review&finding=F-1");
    let (status, mine) = send(deployment, &assessor, Method::GET, &read, None).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!((&mine["mine"], &mine["others"]), (&revised, &json!([])));
    let theirs = deployment.get(&read).await;
    assert_eq!(
        theirs,
        json!({"others": [revised.clone()]}),
        "the editor reads it as another's"
    );
    assert_eq!(
        deployment.get(&details_uri(execution)).await["outcome"],
        details["outcome"],
        "feedback never changes the report or verdict"
    );
}

/// Overlapping saves by one author of finding F-2 of `execution` settle
/// on what is stored. Two matching first saves both return the one
/// revision-1 receipt, and two matching edits of revision 1 both return the
/// one revision-2 receipt. Of two differing edits of one revision, one is
/// stored and the other conflicts without changing it. A later replay of
/// the stored value naming a stale revision returns it unchanged. Each pair
/// is held at its write by a table lock until both requests wait there, so
/// both read the same revision before either writes.
///
/// # Panics
/// Panics when a receipt, revision or conflict differs.
async fn overlapping_saves_settle_on_the_stored_feedback(deployment: &Deployment, execution: &str) {
    let (_, assessor) = user(
        deployment,
        "overlap-assessor",
        &["editor", "finding_assessor"],
    )
    .await;
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/feedback");
    let target = json!({"step": "review", "finding": "F-2"});
    let assertion = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let overlap = |first: Value, second: Value| {
        let (assertion, assessor, uri) = (&assertion, &assessor, &uri);
        async move {
            let mut blocker = assertion.begin().await.expect("blocker begins");
            sqlx::query("LOCK TABLE wyrd.verification_finding_feedback IN SHARE MODE")
                .execute(&mut *blocker)
                .await
                .expect("table locks");
            let (one, two, ()) = tokio::join!(
                send(deployment, assessor, Method::PUT, uri, Some(&first)),
                send(deployment, assessor, Method::PUT, uri, Some(&second)),
                async {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                    loop {
                        let waiting: i64 = sqlx::query_scalar(
                            "SELECT count(*) FROM pg_locks
                              WHERE relation = 'wyrd.verification_finding_feedback'::regclass
                                AND mode = 'RowExclusiveLock' AND NOT granted",
                        )
                        .fetch_one(assertion)
                        .await
                        .expect("lock waiters read");
                        if waiting == 2 {
                            break;
                        }
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "both saves never waited at their write"
                        );
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    blocker.commit().await.expect("blocker releases");
                }
            );
            (one, two)
        }
    };

    let first =
        json!({"target": target, "assessment": "incorrect", "note": "Both tabs saved this."});
    let (one, two) = overlap(first.clone(), first.clone()).await;
    assert_eq!(
        (one.0, two.0),
        (StatusCode::OK, StatusCode::OK),
        "{one:?} {two:?}"
    );
    assert_eq!(
        one.1, two.1,
        "both first saves return the one stored receipt"
    );
    assert_eq!(one.1["revision"], 1, "{}", one.1);

    let mut edit = json!({"target": target, "assessment": "correct", "expected_revision": 1});
    let (one, two) = overlap(edit.clone(), edit.clone()).await;
    assert_eq!(
        (one.0, two.0),
        (StatusCode::OK, StatusCode::OK),
        "{one:?} {two:?}"
    );
    assert_eq!(one.1, two.1, "both edits return the one stored receipt");
    assert_eq!(
        one.1["revision"], 2,
        "one write advanced the revision: {}",
        one.1
    );

    let differing =
        json!({"target": target, "assessment": "not_actionable", "expected_revision": 2});
    edit["expected_revision"] = json!(2);
    edit["note"] = json!("A different note.");
    let (one, two) = overlap(differing.clone(), edit.clone()).await;
    let mut statuses = [one.0, two.0];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CONFLICT],
        "{one:?} {two:?}"
    );
    let (winner, loser) = if one.0 == StatusCode::OK {
        (one.1, two.1)
    } else {
        (two.1, one.1)
    };
    assert_eq!(
        loser["code"], "WYRD_VERIFICATION_409_FEEDBACK_CONFLICT",
        "{loser}"
    );
    assert_eq!(winner["revision"], 3, "{winner}");
    let read = format!("{uri}?step=review&finding=F-2");
    let (_, page) = send(deployment, &assessor, Method::GET, &read, None).await;
    assert_eq!(
        page["mine"], winner,
        "the conflict left the stored save alone"
    );

    let mut replay = if winner["assessment"] == "not_actionable" {
        differing
    } else {
        edit
    };
    replay["expected_revision"] = json!(1);
    let (status, again) = send(deployment, &assessor, Method::PUT, &uri, Some(&replay)).await;
    assert_eq!(
        (status, &again),
        (StatusCode::OK, &winner),
        "a stale replay of the stored value returns it unchanged"
    );
}

/// The details route of `execution`.
fn details_uri(execution: &str) -> String {
    format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/details")
}

/// Each execution selects its report from its accepted final outputs: no
/// report renders only the verdict; two envelopes, even when the second
/// consumed the first, and each item of a fanout are ambiguous; a
/// malformed envelope is invalid; only a repeat's final iteration counts;
/// discarded speculation does not count. While the speculating execution
/// waits for approval its Check is `in_progress` with the reason, and the
/// same Check is completed in place once the gate is rejected.
///
/// # Panics
/// Panics when a selection, Check or outcome differs.
#[tokio::test(flavor = "multi_thread")]
async fn each_execution_selects_its_report_from_its_accepted_final_outputs() {
    let none = verifier(
        "report-none",
        &code("review", "", &[], "{'looked': True}"),
        CHANGES,
    );
    let twice = verifier(
        "report-twice",
        &format!(
            "{}{}",
            code("draft", "", &[], &report("'Draft'")),
            code(
                "final",
                "",
                &[("draft", "steps.draft.output")],
                &report("'Final over ' + draft['summary']"),
            )
        ),
        CHANGES,
    );
    let malformed = verifier(
        "report-malformed",
        &code(
            "review",
            "",
            &[],
            &report("'Future'").replace("'version': 1", "'version': 2"),
        ),
        CHANGES,
    );
    let fanout = verifier(
        "report-fanout",
        &code(
            "review",
            "      foreach: {count: 2}\n",
            &[("item", "item_index")],
            &report("'Item ' + str(item)"),
        ),
        CHANGES,
    );
    let repeat = verifier(
        "report-repeat",
        &code(
            "review",
            "      repeat: {max_iterations: 3, until: {path: iteration.output.summary, operator: equals, expected: Final pass}}\n",
            &[("index", "iteration.index")],
            &report("'Final pass' if index >= 1 else 'First pass'"),
        ),
        CHANGES,
    );
    let speculation = verifier(
        "report-speculation",
        &format!(
            "    - id: gate\n      action: {{kind: approval, message: Review deeper?}}\n{}{}",
            code(
                "deeper",
                "      speculative: true\n      when: {path: steps.gate.output.status, operator: equals, expected: approved}\n",
                &[],
                &report("'Speculated'"),
            ),
            code("kept", "", &[], &report("'Kept'"))
        ),
        CHANGES,
    );
    let deployment = bound(
        &[
            ("report-none", none),
            ("report-twice", twice),
            ("report-malformed", malformed),
            ("report-fanout", fanout),
            ("report-repeat", repeat),
            ("report-speculation", speculation),
        ],
        &[],
    )
    .await;
    deployment.admit(&sha('a'), "opened").await;

    let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
    let waiting = loop {
        let waiting = deployment
            .mock
            .check_runs(REPOSITORY)
            .into_iter()
            .find(|check| check["name"] == "wyrd/report-speculation");
        if let Some(check) = waiting {
            break check;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the waiting execution's Check never appeared"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        (
            &waiting["status"],
            &waiting["conclusion"],
            &waiting["output"]["title"]
        ),
        (&json!("in_progress"), &Value::Null, &json!("Waiting")),
        "{waiting}"
    );
    assert!(
        waiting["output"]["summary"].as_str().is_some_and(
            |summary| summary.contains("Waiting for approval of step `gate`: Review deeper?")
        ),
        "{waiting}"
    );
    let execution = waiting["external_id"].as_str().expect("external id");
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let served = loop {
        let served = deployment.get(&uri).await;
        if served["github_delivery"]["status"] != "pending" {
            break served;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the waiting outcome was never recorded: {served}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(served["status"], "waiting", "{served}");
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    let approval = served["approvals"][0]["approval_id"]
        .as_str()
        .expect("approval id");
    deployment
        .post(
            &format!("{uri}/approvals/{approval}"),
            &json!({"decision": "rejected"}),
        )
        .await;

    let shown = delivered(&deployment, 6).await;
    let summary = |name: &str| {
        shown[name].check["output"]["summary"]
            .as_str()
            .expect("summary")
            .to_owned()
    };
    for (name, reason) in [
        ("wyrd/report-none", None),
        ("wyrd/report-twice", Some("report_ambiguous")),
        ("wyrd/report-malformed", Some("report_invalid")),
        ("wyrd/report-fanout", Some("report_ambiguous")),
        ("wyrd/report-repeat", None),
        ("wyrd/report-speculation", None),
    ] {
        let Delivered { check, served } = &shown[name];
        assert_eq!(check["conclusion"], "success", "{name}: {check}");
        assert_eq!(served["result"]["outcome"]["verdict"], "passed", "{name}");
        let outcome = match reason {
            Some(reason) => json!({"status": "delivered", "reason": reason}),
            None => json!({"status": "delivered"}),
        };
        assert_eq!(served["github_delivery"], outcome, "{name}: {served}");
    }
    assert_eq!(
        summary("wyrd/report-none"),
        "",
        "no report shows only the verdict"
    );
    assert!(summary("wyrd/report-twice").contains(
        "**Report not shown:** more than one step returned a `code_review` report (`draft`, `final`)."
    ));
    assert!(
        summary("wyrd/report-malformed")
            .contains("**Report not shown:** the `code_review` report of `review` is unusable")
    );
    assert!(summary("wyrd/report-fanout").contains("(`review[0]`, `review[1]`)"));
    assert_eq!(summary("wyrd/report-repeat"), "Final pass\n");
    assert_eq!(summary("wyrd/report-speculation"), "Kept\n");
    assert_eq!(
        shown["wyrd/report-speculation"].check["id"], waiting["id"],
        "the waiting Check is completed in place"
    );
    for name in ["wyrd/report-repeat", "wyrd/report-speculation"] {
        let execution = shown[name].served["execution_id"]
            .as_str()
            .expect("execution id");
        let reviews = reviews_of(&deployment, execution);
        assert_eq!(reviews.len(), 1, "{name}: {reviews:#?}");
        assert_eq!(
            reviews[0]["comments"],
            json!([]),
            "{name} has nothing inline"
        );
    }
    assert_eq!(
        deployment.mock.reviews(REPOSITORY, PR).len(),
        2,
        "only the rendered reports are reviewed"
    );
}

/// The Verifier `review`, whose code step returns a report with one
/// finding inside the diff of the reviewed head.
pub(super) fn located() -> String {
    verifier(
        "review",
        &code(
            "review",
            "",
            &[("head", "steps.pr.output.pr.head.sha")],
            "{'format': 'code_review', 'version': 1, 'summary': 'One finding.', 'coverage': {'complete': True, 'limitations': []}, 'findings': [{'id': 'F-1', 'severity': 'high', 'confidence': 'high', 'title': 'Trim', 'explanation': 'The id is trimmed.', 'locations': [{'path': 'src/handler.ts', 'commit': head, 'start_line': 3, 'end_line': 3}], 'evidence': [], 'remediation': None}]}",
        ),
        CHANGES,
    )
}

/// `execution` once it completed and its delivery outcome is recorded.
///
/// # Panics
/// Panics when that does not happen in two minutes.
pub(super) async fn outcome(deployment: &Deployment, execution: Uuid) -> Value {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
    loop {
        let served = deployment.get(&uri).await;
        if served["status"] == "completed" && served["github_delivery"]["status"] != "pending" {
            return served;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{execution} never recorded a delivery outcome: {served}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How many delivery requests are `request`.
fn sent(deployment: &Deployment, request: &str) -> usize {
    deployment
        .mock
        .delivery_requests()
        .iter()
        .filter(|(_, label)| label.starts_with(request))
        .count()
}

/// `execution`'s status read once retention cleanup removed its terminal
/// scheduling row, asserting the PR association, status, selected result
/// and recorded delivery are unchanged from `before`, that no execution or
/// scheduling row is created, and that GitHub receives nothing.
///
/// # Panics
/// Panics when the row is not removed or the retained read differs.
async fn after_queue_cleanup(deployment: &Deployment, execution: Uuid, before: &Value) -> Value {
    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    // Cleanup removes a row only once its last version is published.
    deployment
        .server
        .flush_bifrost()
        .await
        .expect("the execution publishes");
    let deleted = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
        .bind(execution)
        .execute(&pool)
        .await
        .expect("the queue row deletes")
        .rows_affected();
    assert_eq!(deleted, 1, "the terminal scheduling row is removed");
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM wyrd.verification_queue")
        .fetch_one(&pool)
        .await
        .expect("executions count");
    let requests = deployment.mock.delivery_requests().len();

    let served = deployment
        .get(&format!(
            "/v1/tenants/test-tenant-1/verification/executions/{execution}"
        ))
        .await;
    for field in ["status", "pull_request", "result", "github_delivery"] {
        assert_eq!(
            served[field], before[field],
            "{field} is retained: {served}"
        );
    }
    assert!(
        served["pull_request"]["head"]["sha"].is_string(),
        "{served}"
    );
    let (after,): (i64,) = sqlx::query_as("SELECT count(*) FROM wyrd.verification_queue")
        .fetch_one(&pool)
        .await
        .expect("executions count");
    assert_eq!(after, rows, "inspection creates no execution or queue row");
    assert_eq!(
        deployment.mock.delivery_requests().len(),
        requests,
        "inspection sends GitHub nothing"
    );
    served
}

/// A delivered PR execution reads the same after its terminal scheduling
/// row is removed: its PR source pins, completed status,
/// selected result and delivered outcome all come from its retained records.
///
/// # Panics
/// Panics when the retained read loses or changes any of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivered_execution_reads_the_same_after_queue_cleanup() {
    let deployment = bound(&[("review", located())], &[]).await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    let before = outcome(&deployment, execution).await;
    assert_eq!(before["github_delivery"], json!({"status": "delivered"}));
    assert_eq!(before["pull_request"]["head"]["sha"], json!(sha('a')));

    after_queue_cleanup(&deployment, execution, &before).await;
}

/// GitHub commits the Check create and a review create but loses both
/// answers; a review create is first rate-limited. Delivery looks each up
/// again before writing: the Check is updated in place and the review is
/// found, so nothing exists twice, and the next request waits out the
/// cooldown.
///
/// # Panics
/// Panics when a Check or review is duplicated or the cooldown is cut
/// short.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_is_found_again_and_a_cooldown_is_waited_out() {
    let deployment = bound(&[("review", located())], &[]).await;
    let review = format!("POST /pulls/{PR}/reviews");
    let mock = &deployment.mock;
    mock.fail_next_delivery_request("POST /check-runs", DeliveryFault::LoseAnswer);
    mock.fail_next_delivery_request(&review, DeliveryFault::RateLimit(2));
    mock.fail_next_delivery_request(&review, DeliveryFault::LoseAnswer);
    let execution = deployment.admit(&sha('a'), "opened").await;

    let served = outcome(&deployment, execution).await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    let checks = mock.check_runs(REPOSITORY);
    assert_eq!(checks.len(), 1, "{checks:#?}");
    assert_eq!(checks[0]["status"], "completed");
    assert_eq!(mock.reviews(REPOSITORY, PR).len(), 1);
    assert_eq!(sent(&deployment, "POST /check-runs"), 1);
    assert!(
        sent(&deployment, "PATCH /check-runs/") >= 1,
        "the found Check is updated"
    );
    assert_eq!(
        sent(&deployment, &review),
        2,
        "limited once, then created once"
    );
    let requests = mock.delivery_requests();
    let limited = requests
        .iter()
        .position(|(_, label)| *label == review)
        .expect("the limited create");
    let waited = requests[limited + 1].0 - requests[limited].0;
    assert!(
        waited >= Duration::from_secs(2),
        "Retry-After is honored: {waited:?}"
    );
}

/// The process restarts after the Check and review landed but before the
/// outcome was recorded: the restarted server delivers again from the
/// retained execution, reading only GitHub's Checks and reviews, finds both,
/// creates nothing and records the outcome.
///
/// # Panics
/// Panics when the restart recomputes, creates or misses the outcome.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_before_the_outcome_finds_what_already_landed() {
    let deployment = bound(&[("review", located())], &[]).await;
    let held = deployment
        .mock
        .stall_next_delivery_request("POST /check-runs");
    let execution = deployment.admit(&sha('a'), "opened").await;
    held.arrived().await;
    let scribe = hold_scribe(&deployment.server).await;
    held.release();
    let deadline = tokio::time::Instant::now() + Duration::from_mins(1);
    while deployment.mock.reviews(REPOSITORY, PR).is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the review never landed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reads = deployment.mock.repository_reads(REPOSITORY).len();
    let posts = sent(&deployment, "POST ");

    let deployment = deployment.restart().await;
    let served = outcome(&deployment, execution).await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    assert_eq!(deployment.mock.check_runs(REPOSITORY).len(), 1);
    assert_eq!(deployment.mock.reviews(REPOSITORY, PR).len(), 1);
    assert_eq!(
        sent(&deployment, "POST "),
        posts,
        "nothing is created again"
    );
    let after = deployment.mock.repository_reads(REPOSITORY);
    assert_eq!(
        after.len(),
        reads,
        "the restart reads no source again: {:?}",
        &after[reads..]
    );
    drop(scribe);
}

/// A recorded delivery outcome outlives its retry receipts: its Bifrost
/// record stays the authority once cleanup removes the receipts.
///
/// One execution is delivered and its outcome recorded. Once every accepted
/// row is published, the execution's revision and outcome receipts are
/// removed: inspection still serves the same completed result and the
/// delivered outcome, never pending, and GitHub receives nothing more.
/// Inspection never reads receipts: while they cannot be read at all, it
/// still serves the delivered outcome.
///
/// # Panics
/// Panics when the outcome or result changes after the receipts are
/// removed, anything is sent again, or inspection depends on the receipts.
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_outcome_outlives_its_retry_receipts() {
    let deployment = bound(&[("review", located())], &[]).await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    let delivered = outcome(&deployment, execution).await;
    assert_eq!(delivered["github_delivery"], json!({"status": "delivered"}));
    let requests = deployment.mock.delivery_requests().len();

    expire_receipts(
        &deployment.server,
        &["bifrost.verification.execution_history"],
    )
    .await;
    let served = deployment
        .get(&format!(
            "/v1/tenants/test-tenant-1/verification/executions/{execution}"
        ))
        .await;
    assert_eq!(served["status"], "completed", "{served}");
    assert_eq!(served["result"], delivered["result"], "{served}");
    assert_eq!(
        served["github_delivery"],
        json!({"status": "delivered"}),
        "the recorded outcome is still found: {served}"
    );
    assert_eq!(
        deployment.mock.delivery_requests().len(),
        requests,
        "nothing is delivered again"
    );

    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let grant = |statement: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .expect("the receipt grant changes");
        }
    };
    grant("REVOKE SELECT ON vala.scribe_batch_commits FROM wyrd_tenant").await;
    let response = deployment
        .server
        .oneshot_authenticated(
            &deployment.jwt,
            axum::http::Request::builder()
                .uri(format!(
                    "/v1/tenants/test-tenant-1/verification/executions/{execution}"
                ))
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("status responds");
    grant("GRANT SELECT ON vala.scribe_batch_commits TO wyrd_tenant").await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "inspection reads no receipt"
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("status body reads");
    let served: Value = serde_json::from_slice(&body).expect("status is JSON");
    assert_eq!(
        served["github_delivery"],
        json!({"status": "delivered"}),
        "the outcome reads from Bifrost alone: {served}"
    );
}

/// A new head pushed while the Check create is in flight supersedes the
/// execution: GitHub fails that create, and delivery writes nothing more
/// for it, recording it skipped as superseded while the new head's
/// execution is delivered. Once its scheduling row is removed, the skipped
/// execution still reads as skipped, never pending.
///
/// # Panics
/// Panics when the superseded execution writes again or is not skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_head_during_delivery_skips_every_later_write() {
    let deployment = bound(&[("review", located())], &[]).await;
    deployment.serve_b();
    let held = deployment
        .mock
        .stall_next_delivery_request("POST /check-runs");
    let first = deployment.admit(&sha('a'), "opened").await;
    held.arrived().await;
    let second = deployment.admit(&sha('b'), "synchronize").await;
    held.release();

    let served = outcome(&deployment, first).await;
    assert_eq!(
        served["github_delivery"],
        json!({"status": "skipped", "reason": "superseded"}),
        "{served}"
    );
    let served = outcome(&deployment, second).await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    let checks = deployment.mock.check_runs(REPOSITORY);
    assert_eq!(checks.len(), 1, "{checks:#?}");
    assert_eq!(checks[0]["head_sha"], sha('b'));
    let reviews = deployment.mock.reviews(REPOSITORY, PR);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["commit_id"], sha('b'));

    let skipped = outcome(&deployment, first).await;
    after_queue_cleanup(&deployment, first, &skipped).await;
}

/// The App is uninstalled while the Check create is in flight: GitHub fails
/// that create, and delivery writes nothing more, recording it skipped as
/// access removed.
///
/// # Panics
/// Panics when anything is written after the uninstall or the outcome is
/// not skipped.
#[tokio::test(flavor = "multi_thread")]
async fn removed_access_during_delivery_skips_every_later_write() {
    let deployment = bound(&[("review", located())], &[]).await;
    let held = deployment
        .mock
        .stall_next_delivery_request("POST /check-runs");
    let execution = deployment.admit(&sha('a'), "opened").await;
    held.arrived().await;
    let deleted = json!({"action": "deleted", "installation": {"id": INSTALLATION}});
    let status = deployment
        .mock
        .deliver(
            deployment.server.base_url().expect("bound"),
            "installation",
            &deleted,
        )
        .await
        .expect("delivery sends");
    assert_eq!(status, StatusCode::ACCEPTED);
    held.release();

    let served = outcome(&deployment, execution).await;
    assert_eq!(
        served["github_delivery"],
        json!({"status": "skipped", "reason": "access_removed"}),
        "{served}"
    );
    assert!(deployment.mock.check_runs(REPOSITORY).is_empty());
    assert!(deployment.mock.reviews(REPOSITORY, PR).is_empty());
    assert_eq!(
        sent(&deployment, "POST "),
        1,
        "only the failed create was sent"
    );
}

/// GitHub refuses the Check create permanently: delivery stops, records a
/// failed outcome GitHub refused, and leaves the verdict alone. Once its
/// scheduling row is removed, it still reads as failed, never pending.
///
/// # Panics
/// Panics when delivery retries the refusal, writes the review, or hides
/// the failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_permanent_refusal_is_a_visible_failed_outcome() {
    let deployment = bound(&[("review", located())], &[]).await;
    deployment
        .mock
        .fail_next_delivery_request("POST /check-runs", DeliveryFault::Refuse);
    let execution = deployment.admit(&sha('a'), "opened").await;

    let served = outcome(&deployment, execution).await;
    assert_eq!(
        served["github_delivery"],
        json!({"status": "failed", "reason": "github_refused"}),
        "{served}"
    );
    assert_eq!(served["result"]["outcome"]["verdict"], "passed", "{served}");
    assert_eq!(sent(&deployment, "POST "), 1, "a refusal is not retried");
    assert!(deployment.mock.check_runs(REPOSITORY).is_empty());
    assert!(deployment.mock.reviews(REPOSITORY, PR).is_empty());

    after_queue_cleanup(&deployment, execution, &served).await;
}

/// The citations the public `examples/review-a-pull-request` requirement
/// gives every verdict: the reviewed head and the commit it compared from.
fn example_citations() -> Value {
    json!([
        {"slot": "pull_request", "locator": {"json_pointer": "/pr/head/sha"}},
        {"slot": "pull_request", "locator": {"json_pointer": "/review/comparison_base"}},
    ])
}

/// Run the public `examples/review-a-pull-request` policy, declared as
/// published, on PR [`PR`] at head `a…`. Exactly `support` independent
/// sweeps answer with `report`'s candidates; the others find none. The
/// critic groups each candidate and the authored consensus selects it.
/// Returns the deployment and the execution's delivered Check.
///
/// # Panics
/// Panics when the example does not declare, eight sweep items do not
/// succeed, or its Check is never delivered.
async fn review_example(report: &Value, support: usize) -> (Deployment, Delivered) {
    let groups: Vec<Value> = report["findings"]
        .as_array()
        .expect("report findings")
        .iter()
        .enumerate()
        .map(|(index, _)| json!({
            "primary": {"sweep": 0, "index": index},
            "support": (0..support).map(|sweep| json!({"sweep": sweep, "index": index})).collect::<Vec<_>>(),
            "accepted": true, "reason": "The pinned source confirms the candidate.",
        }))
        .collect();
    critiqued_example(report, support, &json!(groups)).await
}

/// Run the example as [`review_example`] does, with the critic answering
/// `groups` over the sweeps' candidates.
///
/// # Panics
/// As [`review_example`].
async fn critiqued_example(
    report: &Value,
    support: usize,
    groups: &Value,
) -> (Deployment, Delivered) {
    let example = |file: &str| {
        std::fs::read_to_string(format!(
            "{}/../../../examples/review-a-pull-request/{file}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("the example file reads")
    };
    let (repository, verifier, reviewer, critic) = (
        example("repository.yaml"),
        example("verifier.yaml"),
        example("reviewer.yaml"),
        example("critic.yaml"),
    );
    let deployment = Deployment::start(&[
        ("policy.yaml", &repository),
        ("verifier.yaml", &verifier),
        ("reviewer.yaml", &reviewer),
        ("critic.yaml", &critic),
    ])
    .await;
    let head = sha('a');
    deployment.head(&head, &sha('8'), HANDLER_A);
    deployment.compare(&sha('c'), &head, &sha('c'), HANDLER_A, PATCH_A);
    for sweep in 0..8 {
        let candidates = json!({
            "summary": report["summary"], "coverage": report["coverage"],
            "findings": if sweep < support { report["findings"].clone() } else { json!([]) },
        });
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(format!("REVIEW-SWEEP {sweep}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-sweep", "object": "chat.completion", "created": 1, "model": "gpt-4o",
                "choices": [{"index": 0, "finish_reason": "stop",
                             "message": {"role": "assistant", "content": candidates.to_string()}}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
            })))
            .mount(&deployment.model)
            .await;
    }
    let critique =
        json!({"summary": report["summary"], "coverage": report["coverage"], "groups": groups});
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("REVIEW-CRITIC"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-critic", "object": "chat.completion", "created": 1, "model": "gpt-4o",
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": critique.to_string()}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&deployment.model)
        .await;
    deployment.admit(&head, "opened").await;
    let mut shown = delivered(&deployment, 1).await;
    let check = shown
        .remove("wyrd/code-review")
        .expect("the example's Check");
    let details = deployment
        .get(&format!(
            "/v1/tenants/test-tenant-1/verification/executions/{}/details",
            check.check["external_id"].as_str().expect("execution id")
        ))
        .await;
    assert_eq!(
        details["outcome"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|step| step["id"].as_str().expect("step id"))
            .collect::<Vec<_>>(),
        ["pr", "sweeps", "critic", "consensus", "report"],
        "{details}"
    );
    let sweeps = details["outcome"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|step| step["id"] == "sweeps")
        .expect("the sweep step");
    assert_eq!(sweeps["status"], "succeeded", "{sweeps}");
    assert_eq!(
        sweeps["output"]
            .as_array()
            .expect("sweep item outputs")
            .len(),
        8,
        "eight sweep items execute successfully"
    );
    let calls = deployment
        .model
        .received_requests()
        .await
        .expect("model requests");
    assert_eq!(calls.len(), 9, "eight sweeps and one independent critic");
    (deployment, check)
}

/// The example requirement's verdict, reason and citations from `served`,
/// the inspection of `check`'s execution, with each
/// citation's JSON pointer resolved against the execution's retained
/// `pr` extraction.
///
/// # Panics
/// Panics when the outcome holds no requirement or a citation does not
/// resolve.
async fn example_decision(
    deployment: &Deployment,
    check: &Value,
    served: &Value,
) -> (Value, Value, Vec<Value>) {
    let requirement = &served["result"]["outcome"]["requirements"][0];
    assert_eq!(requirement["citations"], example_citations(), "{served}");
    let execution: Uuid = check["external_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("execution id");
    let extraction = deployment.extraction(execution).await;
    let resolved = example_citations()
        .as_array()
        .expect("citations")
        .iter()
        .map(|citation| {
            let pointer = citation["locator"]["json_pointer"]
                .as_str()
                .expect("pointer");
            extraction
                .pointer(pointer)
                .cloned()
                .expect("the citation resolves")
        })
        .collect();
    (
        served["result"]["outcome"]["verdict"].clone(),
        requirement["reason"].clone(),
        resolved,
    )
}

/// A complete `code_review` report with `findings`.
fn example_report(complete: bool, findings: &Value) -> Value {
    json!({
        "format": "code_review", "version": 1, "summary": "Reviewed.",
        "coverage": {"complete": complete, "limitations": if complete { json!([]) } else { json!(["Tests were not read."]) }},
        "findings": findings,
    })
}

/// A clean, complete report passes the public example with a `success`
/// Check, and an incomplete one is `inconclusive` with `action_required`;
/// each verdict cites the pinned pull request through the extraction's own
/// `pull_request` slot, resolving to the reviewed head `a…` and the
/// comparison base `c…` in that execution's retained extraction.
///
/// # Panics
/// Panics when a verdict, Check, citation, or resolved commit differs.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_example_cites_the_pinned_pull_request_it_passes() {
    for (complete, verdict, conclusion, reason) in [
        (
            true,
            "passed",
            "success",
            "The review is complete with no critical or high issues.",
        ),
        (
            false,
            "inconclusive",
            "action_required",
            "The review did not cover the whole change.",
        ),
    ] {
        let (deployment, Delivered { check, served }) =
            review_example(&example_report(complete, &json!([])), 8).await;
        assert_eq!(
            example_decision(&deployment, &check, &served).await,
            (
                json!(verdict),
                json!(reason),
                vec![json!(sha('a')), json!(sha('c'))]
            ),
            "{served}"
        );
        assert_eq!(
            (&check["head_sha"], &check["conclusion"]),
            (&json!(sha('a')), &json!(conclusion)),
            "{check}"
        );
        assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    }
}

/// The public example, declared as published: the pull request is
/// extracted, its Agent's `code_review` report with one high finding fails
/// the example's requirement, still citing the pinned pull request, and the
/// Check concludes `failure` beside one `COMMENT` review whose inline
/// comment carries the exact suggestion.
///
/// # Panics
/// Panics when the example does not declare, or its Check, review,
/// citations or outcome differs.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_example_fails_on_a_high_finding_and_comments_its_fix() {
    let head = sha('a');
    let line = json!({"path": "src/handler.ts", "commit": head, "start_line": 3, "end_line": 3});
    let fix = "export const handle = (id: string) => lookupUser(id.trim().toLowerCase());\n";
    let findings = json!([{"id": "case", "severity": "high", "confidence": "medium",
                      "title": "Mixed-case ids miss their user",
                      "explanation": "lookupUser compares lower-case ids.",
                      "locations": [line], "evidence": [],
                      "remediation": {"explanation": "Lower-case the id.",
                                      "suggested_edit": {"location": line, "replacement": fix}}}]);
    let (deployment, Delivered { check, served }) =
        review_example(&example_report(true, &findings), 8).await;
    assert_eq!(
        example_decision(&deployment, &check, &served).await,
        (
            json!("failed"),
            json!("The review found critical or high issues."),
            vec![json!(head), json!(sha('c'))]
        ),
        "{served}"
    );
    assert_eq!(
        (&check["head_sha"], &check["conclusion"]),
        (&json!(head), &json!("failure")),
        "{check}"
    );
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    let reviews = deployment.mock.reviews(REPOSITORY, PR);
    assert_eq!(reviews.len(), 1, "{reviews:#?}");
    let comments = reviews[0]["comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 1, "{reviews:#?}");
    let body = comments[0]["body"].as_str().expect("comment body");
    assert!(
        body.contains("[high/medium confidence] Mixed-case ids miss their user (`case`)")
            && body.contains(&format!("```suggestion\n{fix}```")),
        "{body}"
    );
}

/// The authored policy requires three distinct sweep supporters. Two
/// matching candidates stay in the analysis but are not published; three
/// produce the canonical high finding and the failed Check.
///
/// # Panics
/// Panics when the consensus boundary, report or delivery differs.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_example_requires_three_sweeps_to_publish_a_finding() {
    let findings = json!([{"id": "case", "severity": "high", "confidence": "high",
        "title": "Mixed-case ids miss their user", "explanation": "The lookup needs lower-case ids.",
        "locations": [], "evidence": [], "remediation": null}]);
    for (support, verdict, conclusion, published) in [
        (2, "passed", "success", false),
        (3, "failed", "failure", true),
    ] {
        let (_, Delivered { check, served }) =
            review_example(&example_report(true, &findings), support).await;
        assert_eq!(served["result"]["outcome"]["verdict"], verdict, "{served}");
        assert_eq!(check["conclusion"], conclusion, "{check}");
        assert_eq!(
            check["output"]["summary"]
                .as_str()
                .expect("Check report text")
                .contains("Mixed-case ids miss their user"),
            published,
            "{check}"
        );
        assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    }
}

/// Sweeps number their own findings, so two accepted findings can share an
/// ID. The authored consensus keeps both in the one report, renaming the
/// later one after its sweep and index, rather than dropping either or
/// discarding the review.
///
/// # Panics
/// Panics when the report does not hold both findings under distinct IDs.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_example_keeps_accepted_findings_that_share_an_id() {
    let finding = |title: &str| {
        json!({"id": "F-1", "severity": "medium", "confidence": "high",
        "title": title, "explanation": "Explained.", "locations": [], "evidence": [], "remediation": null})
    };
    let findings = json!([
        finding("Ids are not lower-cased"),
        finding("No test covers trimming")
    ]);
    let (deployment, Delivered { served, .. }) =
        review_example(&example_report(true, &findings), 3).await;
    let execution = served["execution_id"].as_str().expect("execution id");
    let details = deployment.get(&details_uri(execution)).await;
    let report = details["outcome"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|step| step["id"] == "report")
        .expect("the report step");
    let kept: Vec<(&Value, &Value)> = report["output"]["findings"]
        .as_array()
        .expect("report findings")
        .iter()
        .map(|each| (&each["id"], &each["title"]))
        .collect();
    assert_eq!(
        kept,
        [
            (&json!("F-1"), &json!("Ids are not lower-cased")),
            (&json!("F-1-s0i1"), &json!("No test covers trimming")),
        ],
        "{report}"
    );
    assert_eq!(served["result"]["outcome"]["verdict"], "passed", "{served}");
}

/// The authored consensus refuses a critic that misaccounts the sweeps'
/// candidates: a candidate in two groups, a reference to no candidate, a
/// candidate in no group, and a representative outside its own support.
/// Each fails the consensus step with its reason, leaves the verdict
/// inconclusive, and publishes no finding.
///
/// # Panics
/// Panics when a misaccounted critique reaches a report or its reason differs.
#[tokio::test(flavor = "multi_thread")]
async fn the_review_example_refuses_a_critic_that_misaccounts_candidates() {
    let findings = json!([{"id": "case", "severity": "high", "confidence": "high",
        "title": "Mixed-case ids miss their user", "explanation": "The lookup needs lower-case ids.",
        "locations": [], "evidence": [], "remediation": null}]);
    let at = |sweep: u32, index: u32| json!({"sweep": sweep, "index": index});
    let group = |primary: Value, support: Vec<Value>| json!([{"primary": primary, "support": support, "accepted": true, "reason": "Confirmed."}]);
    for (groups, reason) in [
        (
            group(at(0, 0), vec![at(0, 0), at(0, 0), at(1, 0), at(2, 0)]),
            "The critic assigned a candidate to more than one group.",
        ),
        (
            group(at(0, 0), vec![at(0, 0), at(1, 0), at(2, 0), at(0, 5)]),
            "The critic referenced an unknown candidate.",
        ),
        (
            group(at(0, 0), vec![at(0, 0), at(1, 0)]),
            "The critic must account for every sweep candidate.",
        ),
        (
            group(at(2, 0), vec![at(0, 0), at(1, 0)]),
            "The representative must belong to its support group.",
        ),
    ] {
        let (deployment, Delivered { check, served }) =
            critiqued_example(&example_report(true, &findings), 3, &groups).await;
        let execution = served["execution_id"].as_str().expect("execution id");
        let details = deployment.get(&details_uri(execution)).await;
        let consensus = details["outcome"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .find(|step| step["id"] == "consensus")
            .expect("the consensus step");
        assert_eq!(consensus["status"], "failed", "{consensus}");
        assert!(
            consensus["reason"]
                .as_str()
                .is_some_and(|text| text.contains(reason)),
            "{reason}: {consensus}"
        );
        assert_eq!(
            (
                &served["result"]["outcome"]["verdict"],
                &check["conclusion"]
            ),
            (&json!("inconclusive"), &json!("action_required")),
            "{check}"
        );
        assert!(
            !check["output"]["summary"]
                .as_str()
                .unwrap_or_default()
                .contains("Mixed-case ids miss their user"),
            "{check}"
        );
    }
}

/// A code requirement judged after an approval resumes the execution cites
/// the extraction it pinned before waiting, though GitHub now serves head
/// `b…`: the pinned head still validates and is the one the check reads.
/// A valid uncited pass and a whole-source citation of the pull request are
/// kept, while a pointer the extraction does not hold and a slot the check
/// does not reach are rejected with their reasons, never dropped, and the
/// optional-citation judgment stands. A Verifier declaring its own `pull_request`
/// input is refused, so no caller can replace the source.
///
/// # Panics
/// Panics when a requirement outcome or reason differs, the pinned head
/// moves, or the colliding Verifier is accepted.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_check_cites_the_pull_request_it_pinned() {
    let judged = |id: &str, outcome: &str, citations: &str| {
        format!(
            "    - id: {id}\n      statement: {id}\n      check:\n        kind: code\n        entrypoint: judge\n        inputs: {{pr: steps.pr.output.pr, approved: steps.hold.output}}\n        source: {{inline: \"def judge(pr, approved):\\n    return {{'outcome': {outcome}, 'reason': '{id}', 'citations': {citations}}}\\n\"}}\n"
        )
    };
    let head = format!(
        "'passed' if pr['head']['sha'] == '{}' else 'failed'",
        sha('a')
    );
    let requirements = [
        judged(
            "pinned",
            &head,
            "[{'slot': 'pull_request', 'locator': {'json_pointer': '/pr/head/sha'}}]",
        ),
        judged("uncited", "'passed'", "[]"),
        judged("whole", "'passed'", "[{'slot': 'pull_request'}]"),
        judged(
            "forged",
            "'passed'",
            "[{'slot': 'pull_request', 'locator': {'json_pointer': '/pr/forged'}}]",
        ),
        judged(
            "elsewhere",
            "'passed'",
            "[{'slot': 'attachment_0', 'locator': {'json_pointer': '/pr'}}]",
        ),
    ]
    .concat();
    let steps = "    - id: hold\n      depends_on: [pr]\n      action: {kind: approval, message: Judge the review?}\n";
    let deployment = bound(
        &[("resumed", verifier("resumed", steps, &requirements))],
        &[],
    )
    .await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let (_, approval) = waiting_for(&deployment, execution, "hold").await;
    deployment.serve_b();
    deployment
        .post(
            &format!("{uri}/approvals/{approval}"),
            &json!({"decision": "approved"}),
        )
        .await;

    let shown = delivered(&deployment, 1).await;
    let Delivered { check, served } = &shown["wyrd/resumed"];
    let decided: BTreeMap<String, (Value, Value)> = served["result"]["outcome"]["requirements"]
        .as_array()
        .expect("requirements")
        .iter()
        .map(|requirement| {
            (
                requirement["id"].as_str().expect("id").to_owned(),
                (
                    requirement["outcome"].clone(),
                    json!([requirement["citations"], requirement["rejected_citations"]]),
                ),
            )
        })
        .collect();
    let pinned = json!([{"slot": "pull_request", "locator": {"json_pointer": "/pr/head/sha"}}]);
    let rejected =
        |citation: Value, reason: &str| json!([null, [{"citation": citation, "reason": reason}]]);
    assert_eq!(
        decided,
        BTreeMap::from([
            (
                "pinned".to_owned(),
                (json!("passed"), json!([pinned, null]))
            ),
            ("uncited".to_owned(), (json!("passed"), json!([null, null]))),
            (
                "whole".to_owned(),
                (json!("passed"), json!([[{"slot": "pull_request"}], null]))
            ),
            (
                "forged".to_owned(),
                (
                    json!("passed"),
                    rejected(
                        json!({"slot": "pull_request", "locator": {"json_pointer": "/pr/forged"}}),
                        "slot pull_request has no location /pr/forged"
                    )
                )
            ),
            (
                "elsewhere".to_owned(),
                (
                    json!("passed"),
                    rejected(
                        json!({"slot": "attachment_0", "locator": {"json_pointer": "/pr"}}),
                        "slot attachment_0 is not evidence this check reaches"
                    )
                )
            ),
        ]),
        "{served}"
    );
    assert_eq!(
        deployment.extraction(execution).await["pr"]["head"]["sha"],
        json!(sha('a'))
    );
    assert_eq!(check["head_sha"], json!(sha('a')), "{check}");

    let colliding = verifier("colliding", "", CHANGES);
    let (status, refusal) = deployment
        .declaring(
            &[
                ("policy.yaml", &policy(&["colliding"])),
                ("colliding.yaml", &colliding),
            ],
            "colliding",
            |body| {
                for submission in body["submissions"].as_array_mut().expect("submissions") {
                    if submission["kind"] == "Verifier" {
                        submission["spec"]["inputs"] = json!({"pull_request": {"type": "json"}});
                    }
                }
            },
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refusal}");
    assert_eq!(
        (&refusal["code"], &refusal["details"]["rule"]),
        (&json!("WYRD_SPEC_400_VALIDATION"), &json!("source_slot")),
        "{refusal}"
    );
}

/// A Verifier whose `gates` approval steps run one after another before a
/// code step returns an empty report.
pub(super) fn gated(gates: &[&str]) -> String {
    use std::fmt::Write as _;
    let mut steps = String::new();
    let mut after = "pr";
    for gate in gates {
        let _ = write!(
            steps,
            "    - id: {gate}\n      depends_on: [{after}]\n      action: {{kind: approval, message: Ship {gate}?}}\n"
        );
        after = gate;
    }
    steps.push_str(
        &code("review", "", &[], &report("'Clean'"))
            .replace("depends_on: [pr]", &format!("depends_on: [{after}]")),
    );
    verifier("gated", &steps, CHANGES)
}

/// `execution` once it waits for approval step `step` and the outcome of
/// that waiting state is recorded; returns the inspection and the pending
/// approval's id.
///
/// # Panics
/// Panics when that does not happen in two minutes.
async fn waiting_for(deployment: &Deployment, execution: Uuid, step: &str) -> (Value, String) {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
    loop {
        let served = deployment.get(&uri).await;
        let pending = served["approvals"].as_array().and_then(|approvals| {
            approvals
                .iter()
                .find(|approval| approval["step_id"] == step && approval["status"] == "pending")
        });
        if let Some(approval) = pending
            && served["status"] == "waiting"
            && served["github_delivery"]["status"] != "pending"
        {
            let id = approval["approval_id"]
                .as_str()
                .expect("approval id")
                .to_owned();
            return (served, id);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{execution} never waited on `{step}` with an outcome: {served}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A waiting delivery creates the Check but never updates one: when the
/// execution waits again on a second approval the Check is left as the
/// first wait wrote it, with no update sent, and only the terminal delivery
/// completes it in place. A late waiting update can therefore never set a
/// completed Check back to `in_progress`.
///
/// # Panics
/// Panics when a waiting delivery updates the Check or the terminal one
/// does not complete it.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_delivery_never_updates_an_existing_check() {
    let deployment = bound(&[("gated", gated(&["first", "second"]))], &[]).await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");

    let (_, first) = waiting_for(&deployment, execution, "first").await;
    let created = deployment.mock.check_runs(REPOSITORY);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0]["status"], "in_progress");
    deployment
        .post(
            &format!("{uri}/approvals/{first}"),
            &json!({"decision": "approved"}),
        )
        .await;

    let (served, second) = waiting_for(&deployment, execution, "second").await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    assert_eq!(
        sent(&deployment, "PATCH "),
        0,
        "waiting never updates the Check"
    );
    assert_eq!(deployment.mock.check_runs(REPOSITORY), created);
    deployment
        .post(
            &format!("{uri}/approvals/{second}"),
            &json!({"decision": "approved"}),
        )
        .await;

    let shown = delivered(&deployment, 1).await;
    let Delivered { check, served } = &shown["wyrd/gated"];
    assert_eq!(
        (&check["id"], &check["conclusion"]),
        (&created[0]["id"], &json!("success"))
    );
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    assert_eq!(sent(&deployment, "PATCH "), 1);
}

/// Cancelling a waiting execution delivers once more: its same Check is
/// completed `cancelled` in place, inspection serves the cancelled
/// outcome, and a restart delivers nothing again.
///
/// # Panics
/// Panics when the Check stays `in_progress`, a second Check appears, the
/// outcome differs, or the restart writes again.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_waiting_execution_completes_its_check_cancelled() {
    let deployment = bound(&[("gated", gated(&["first"]))], &[]).await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let (_, _) = waiting_for(&deployment, execution, "first").await;
    let waiting = deployment.mock.check_runs(REPOSITORY);
    assert_eq!(waiting[0]["status"], "in_progress");

    let cancelled = deployment.post(&format!("{uri}/cancel"), &json!({})).await;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
    let served = loop {
        let served = deployment.get(&uri).await;
        if served["github_delivery"]["status"] != "pending" {
            break served;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cancellation was never delivered: {served}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(served["status"], "cancelled", "{served}");
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    let checks = deployment.mock.check_runs(REPOSITORY);
    assert_eq!(checks.len(), 1, "{checks:#?}");
    assert_eq!(
        (
            &checks[0]["id"],
            &checks[0]["status"],
            &checks[0]["conclusion"]
        ),
        (&waiting[0]["id"], &json!("completed"), &json!("cancelled"))
    );
    let writes = sent(&deployment, "PATCH ") + sent(&deployment, "POST ");

    let deployment = deployment.restart().await;
    let served = deployment.get(&uri).await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    assert_eq!(
        sent(&deployment, "PATCH ") + sent(&deployment, "POST "),
        writes
    );
}
