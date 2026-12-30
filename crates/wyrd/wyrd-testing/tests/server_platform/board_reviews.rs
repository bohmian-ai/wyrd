//! The reviewed pull request the Board journeys read.
//!
//! One Wyrd server connects `acme/policy`, declares a policy of 51 review
//! Verifiers of which its owner may still run five, and reviews pull request
//! [`PULL_REQUEST`] twice at one head commit. The first review runs under the
//! real Verifier runtime against a gateway model; the server then restarts
//! without a runtime, so the second review cancels what the first left
//! waiting and stays queued itself.
//!
//! Verify finds an execution only once its lifecycle is published, so a second
//! runtime publishes both reviews, over a second one that is not yet due. It
//! runs until the journeys end, so a review they add is published too.

use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_runtime::Permission;
use wyrd_server_verification::{RuntimeLimits, VerificationRuntime};
use wyrd_spec::auth::{CardPermissionScope, PermissionScope};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::CardName;
use wyrd_testing::github::{PullRequest, sha};
use wyrd_testing::server_journeys::github_pr::{Deployment, REPOSITORY, review_verifier};
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// The pull request reviewed twice at one head commit.
const PULL_REQUEST: u64 = 7;
/// The tenant every journey deployment serves.
const TENANT: &str = "test-tenant-1";
/// The role invoking the gateway model.
const MODEL_ROLE: &str = "board_review_model";
/// The role running the five admitted Verifiers.
const RUN_ROLE: &str = "board_review_run";
/// The Verifiers that publish an Agent's report.
const REPORTING: [&str; 4] = ["advisory", "clean", "enforced", "partial"];
/// The Verifiers refused at admission.
const REFUSED: usize = 46;
/// The default branch's user module.
const USER: &[u8] = b"export function lookupUser(id: string): string {\n  return id;\n}\n";
/// The handler the pull request changes.
const HANDLER: &[u8] = b"import { lookupUser } from \"./user\";\n\nexport const handle = (id: string) => lookupUser(id);\n";
/// The handler at the reviewed head.
const REVIEWED: &[u8] = b"import { lookupUser } from \"./user\";\n\nexport const handle = (id: string) => lookupUser(id.trim());\n";
/// The change between the two handlers.
const PATCH: &str = "@@ -1,3 +1,3 @@\n import { lookupUser } from \"./user\";\n \n-export const handle = (id: string) => lookupUser(id);\n+export const handle = (id: string) => lookupUser(id.trim());";

/// The Agent answering the `name` review.
fn agent(name: &str) -> String {
    format!(
        "apiVersion: wyrd/v1\nkind: Agent\nmetadata:\n  name: {name}-reviewer\n  version: 1.0.0\nspec:\n  execution_route: {{kind: wyrd_gateway, deployment: openai}}\n  run_config: {{max_iterations: 1}}\n  prompt:\n    provider: openai\n    model: gpt-4o\n    response_format: code_review\n    messages:\n      - role: user\n        content: \"BOARD-REVIEW {name} of {{{{pr}}}}.\"\n"
    )
}

/// The Verifier `{name}-review`: extract the pull request, have its Agent
/// review it, and judge `requirement`.
fn verifier(name: &str, requirement: &str) -> String {
    format!(
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: {name}-review\n  version: 1.0.0\nspec:\n  description: The {name} review.\n  steps:\n    - id: pr\n      action: {{kind: extract, extractor: pull_request}}\n    - id: review\n      depends_on: [pr]\n      action:\n        kind: agent\n        agent: ./{name}-reviewer.yaml\n        inputs: {{pr: steps.pr.output.pr}}\n  requirements:\n{requirement}"
    )
}

/// The review `name`'s Agent publishes. `enforced` and `advisory` hold
/// findings; `clean` and `partial` hold none and differ in coverage.
fn report(name: &str) -> Value {
    let head = sha('a');
    let at = |path: &str, line: u32| json!({"path": path, "commit": head, "start_line": line, "end_line": line});
    let finding = |id: &str, severity: &str, title: &str, locations: Value, remediation: Value| {
        json!({"id": id, "severity": severity, "confidence": "high", "title": title,
               "explanation": format!("{title}, as the changed line shows."),
               "locations": locations, "evidence": [], "remediation": remediation})
    };
    let findings = match name {
        "enforced" => json!([
            finding(
                "F-case",
                "high",
                "Ids keep their case",
                json!([at("src/handler.ts", 3)]),
                json!({"explanation": "Lower-case the id before the lookup.",
                       "suggested_edit": {"location": at("src/handler.ts", 3),
                           "replacement": "export const handle = (id: string) => lookupUser(id.trim().toLowerCase());\n"}}),
            ),
            finding(
                "F-lookup",
                "medium",
                "The lookup trusts its caller",
                json!([at("src/user.ts", 2)]),
                Value::Null
            ),
            finding(
                "F-tests",
                "low",
                "No test covers a padded id",
                json!([]),
                Value::Null
            ),
        ]),
        "advisory" => json!([finding(
            "F-advice",
            "critical",
            "An empty id reaches the lookup",
            json!([at("src/handler.ts", 3)]),
            Value::Null
        )]),
        _ => json!([]),
    };
    let complete = name != "partial";
    json!({
        "format": "code_review", "version": 1,
        "summary": format!("The {name} review read the handler."),
        "coverage": {"complete": complete,
                     "limitations": if complete { json!([]) } else { json!(["Tests were not read."]) }},
        "findings": findings,
    })
}

/// A server holding two reviews of one head commit.
pub(crate) struct BoardReviews {
    /// GitHub and Wyrd, on which the second review is not due.
    deployment: Deployment,
    /// Stops the publishing runtime.
    stop: CancellationToken,
    /// The runtime publishing every review's lifecycles.
    publisher: JoinHandle<()>,
    /// The gateway model every review's Agents call.
    model: MockServer,
    /// How many calls the model had answered once both reviews were published.
    seeded_calls: usize,
    /// Where the browser reaches Wyrd.
    origin: String,
    /// What the journeys need to find the reviews.
    fixture: Value,
}

impl BoardReviews {
    /// Start the server, review the pull request twice, and publish both.
    ///
    /// # Panics
    /// Panics when a declaration is refused, the first review does not settle
    /// in two minutes, or the restart fails.
    pub(crate) async fn start() -> Self {
        let model = MockServer::start().await;
        for name in REPORTING {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(body_string_contains(format!("BOARD-REVIEW {name}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "chatcmpl-review", "object": "chat.completion", "created": 1, "model": "gpt-4o",
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": report(name).to_string()}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
                })))
                .mount(&model)
                .await;
        }
        let http = super::identity_ui_e2e::free_addr();
        let grpc = super::identity_ui_e2e::free_addr();
        let origin = format!("http://{http}");
        let root: Url = model.uri().parse().expect("model URL parses");
        let deployment = Box::pin(Deployment::launch(|builder| {
            builder
                .with_bind_addrs_for_test(http, grpc)
                .with_public_url_for_test(&origin)
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(root.clone())
        }))
        .await;
        let deployment = Self::declare(deployment).await;
        deployment.mock.serve_default_branch(
            REPOSITORY,
            "acme/policy",
            &sha('c'),
            &sha('7'),
            &[("src/user.ts", USER), ("src/handler.ts", HANDLER)],
        );
        deployment.mock.serve_commit(
            REPOSITORY,
            &sha('a'),
            &sha('8'),
            &[("src/user.ts", USER), ("src/handler.ts", REVIEWED)],
        );
        deployment.mock.serve_comparison(
            REPOSITORY,
            [&sha('c'), &sha('a')],
            &sha('c'),
            ("src/handler.ts", REVIEWED),
            PATCH,
        );
        deployment.mock.set_pull_request(
            REPOSITORY,
            PULL_REQUEST,
            PullRequest::open(REPOSITORY, &sha('c'), &sha('a')),
        );
        let older = Self::review(&deployment, "board-older").await;
        Self::settled(&deployment, &older).await;

        let Deployment { mock, server, .. } = deployment;
        let server = Box::pin(
            server.restart_bound(
                WyrdTestServer::builder()
                    .with_bind_addrs_for_test(http, grpc)
                    .with_public_url_for_test(&origin)
                    .with_github_app_for_test(&mock)
                    .with_gateway_provider_root_for_test(root),
            ),
        )
        .await
        .expect("the server restarts without a runtime");
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("board-review-editor", &["editor"])
            .await
            .expect("editor bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        let deployment = Deployment { mock, server, jwt };
        let newer = Self::review(&deployment, "board-newer").await;
        deployment
            .server
            .flush_bifrost()
            .await
            .expect("both reviews publish");
        let admin = deployment
            .server
            .bootstrap_service_in_tenant(
                deployment.server.data_tenant_id(),
                "board-reviews-admin",
                &["admin"],
            )
            .await
            .expect("administrator bootstraps");
        let (stop, publisher) = Self::publish(&deployment).await;
        let seeded_calls = Self::calls(&model).await;
        let fixture = json!({
            "server": origin,
            "tenantKey": TENANT,
            "adminKey": admin.api_key().expect("a service has a key").expose_secret(),
            "host": deployment.mock.host(),
            "repositoryId": REPOSITORY.to_string(),
            "number": PULL_REQUEST,
            "headSha": sha('a'),
            "older": older,
            "newer": newer,
        });
        Self {
            deployment,
            stop,
            publisher,
            model,
            seeded_calls,
            origin,
            fixture,
        }
    }

    /// Publish where every execution of both reviews stands, leaving the second
    /// one queued, and require that both published sources show it.
    ///
    /// Only a runtime publishes, and one would also run what is due, so the
    /// second review is made due tomorrow first. Returns the runtime, still
    /// running, and what stops it.
    ///
    /// # Panics
    /// Panics when the second review is not queued whole, or the lifecycles are
    /// not all published within two minutes.
    async fn publish(deployment: &Deployment) -> (CancellationToken, JoinHandle<()>) {
        let server = &deployment.server;
        let pool = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
        let mut queued: Vec<Uuid> = Vec::new();
        // One is due only once its input is acknowledged.
        while queued.len() <= REPORTING.len() {
            queued.extend(
                sqlx::query_scalar::<_, Uuid>(
                    "UPDATE wyrd.verification_queue \
                        SET next_attempt_at = statement_timestamp() + INTERVAL '1 day' \
                      WHERE status = 'pending' AND next_attempt_at <= statement_timestamp() \
                      RETURNING execution_id",
                )
                .fetch_all(&pool)
                .await
                .expect("the second review waits"),
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "the second review was never queued whole: {queued:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let runtime = VerificationRuntime::builder(server.state().verification_state())
            .limits(RuntimeLimits {
                poll_interval: Duration::from_millis(50),
                ..RuntimeLimits::default()
            })
            .build()
            .expect("the runtime composes");
        let stop = CancellationToken::new();
        let publisher = tokio::spawn(runtime.run(stop.clone()));
        while Self::unpublished(&pool).await > 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the lifecycles were never all published"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("board-review-sources", &["admin"])
            .await
            .expect("administrator bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        for execution in queued {
            let (result, kinds) = deployment.published(&jwt, execution, "pending").await;
            assert_eq!((result.as_str(), kinds), ("-", vec!["input".to_owned()]));
        }
        (stop, publisher)
    }

    /// How many calls `model` received.
    ///
    /// # Panics
    /// Panics when the model does not record its requests.
    async fn calls(model: &MockServer) -> usize {
        model
            .received_requests()
            .await
            .expect("the model records requests")
            .len()
    }

    /// How many executions stand at a version not yet published.
    ///
    /// # Panics
    /// Panics when the queue cannot be read.
    async fn unpublished(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue WHERE publication_pending")
            .fetch_one(pool)
            .await
            .expect("the queue reads")
    }

    /// Declare the 51-Verifier policy as an owner who afterwards may run only
    /// the five reviews that are to be admitted.
    ///
    /// # Panics
    /// Panics when the owner or a Card is refused.
    async fn declare(mut deployment: Deployment) -> Deployment {
        const TOUCHES: &str = "    - id: changes\n      statement: The change touches a file\n      check: {kind: assert, path: steps.pr.output.changes.files, operator: is_non_empty}\n";
        const CLEAR: &str = "    - id: no-findings\n      statement: The review leaves no finding open\n      check: {kind: assert, path: steps.review.output.findings, operator: is_empty}\n";
        const COVERED: &str = "    - id: covered\n      statement: The review covered the whole change\n      check: {kind: assert, path: steps.review.output.coverage.complete, operator: equals, expected: true}\n";
        const GATED: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: gated-review\n  version: 1.0.0\nspec:\n  description: A person signs the review off.\n  steps:\n    - id: pr\n      action: {kind: extract, extractor: pull_request}\n    - id: signoff\n      depends_on: [pr]\n      action: {kind: approval, message: Ship this change?}\n  requirements:\n    - id: changes\n      statement: The change touches a file\n      check: {kind: assert, path: steps.pr.output.changes.files, operator: is_non_empty}\n";

        let server = &deployment.server;
        server
            .deploy_gateway_model_for_test("gpt-4o", MODEL_ROLE)
            .await
            .expect("the model deploys");
        let admitted: Vec<String> = REPORTING
            .iter()
            .chain(&["gated"])
            .map(|name| format!("{name}-review"))
            .collect();
        let runs: Vec<Permission> = admitted
            .iter()
            .map(|name| {
                Permission::verifier_run_any().at(PermissionScope::Card(
                    CardPermissionScope::family(
                        CardKind::Verifier,
                        CardName::new(name.clone()).expect("a Verifier name"),
                    ),
                ))
            })
            .collect();
        server
            .seed_role(RUN_ROLE, &runs)
            .await
            .expect("the run role seeds");
        let owner = server
            .bootstrap_user("board-review-owner", &[])
            .await
            .expect("owner bootstraps");
        for role in ["editor", MODEL_ROLE, RUN_ROLE] {
            server.grant_role(&owner, role).await.expect("role grants");
        }

        let mut files = vec![("gated-review.yaml".to_owned(), GATED.to_owned())];
        for name in REPORTING {
            let requirement = match name {
                "advisory" => TOUCHES,
                "enforced" => CLEAR,
                _ => COVERED,
            };
            files.push((format!("{name}-review.yaml"), verifier(name, requirement)));
            files.push((format!("{name}-reviewer.yaml"), agent(name)));
        }
        let refused: Vec<String> = (0..REFUSED)
            .map(|index| format!("refused-{index:02}"))
            .collect();
        files.extend(
            refused
                .iter()
                .map(|name| (format!("{name}.yaml"), review_verifier(name))),
        );
        let bindings = admitted
            .iter()
            .chain(&refused)
            .map(|name| {
                format!("    - verifier: ./{name}.yaml\n      runs_on: {{kind: pull_request}}\n")
            })
            .collect::<Vec<_>>()
            .concat();
        let Bootstrap::User { jwt, .. } = &owner else {
            panic!("user bootstrap returned a non-user principal");
        };
        let editor = std::mem::replace(&mut deployment.jwt, jwt.clone());
        deployment
            .declare_files(
                &files
                    .iter()
                    .map(|(file, card)| (file.as_str(), card.clone()))
                    .collect::<Vec<_>>(),
                &format!(
                    "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.1.0\nspec:\n  repository_id: \"{REPOSITORY}\"\n  verified_by:\n{bindings}"
                ),
                "board-review-policy",
            )
            .await;
        deployment.jwt = editor;
        deployment
            .server
            .revoke_role(&owner, "editor")
            .await
            .expect("the owner loses the other Verifiers");
        deployment
    }

    /// Review the pull request once under `key` and return the review's
    /// generation.
    ///
    /// # Panics
    /// Panics when the review is not accepted.
    async fn review(deployment: &Deployment, key: &str) -> String {
        let (status, body) = deployment.review_once(PULL_REQUEST, key).await;
        assert!(status.is_success(), "{status}: {body}");
        body["generation"]
            .as_str()
            .unwrap_or_else(|| panic!("no generation in {body}"))
            .to_owned()
    }

    /// Wait until every reporting Verifier of `generation` has its verdict and
    /// the gated one waits for its approval, as the review's own members show.
    ///
    /// # Panics
    /// Panics when that takes more than two minutes.
    async fn settled(deployment: &Deployment, generation: &str) {
        let select = json!({
            "pull_request": {"host": deployment.mock.host(),
                             "repository_id": REPOSITORY.to_string(), "number": PULL_REQUEST},
            "generation": generation,
        });
        let uri = format!("/v1/tenants/{TENANT}/verification/reviews/members");
        let deadline = tokio::time::Instant::now() + Duration::from_mins(2);
        loop {
            let (_, page) = deployment.post(&deployment.jwt, &uri, &select).await;
            let count = |field: &str, wanted: &[&str]| {
                page["items"].as_array().map_or(0, |items| {
                    items
                        .iter()
                        .filter(|item| {
                            item["execution"][field]
                                .as_str()
                                .is_some_and(|value| wanted.contains(&value))
                        })
                        .count()
                })
            };
            if count("verdict", &["passed", "failed"]) == REPORTING.len()
                && count("status", &["waiting"]) == 1
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first review never settled: {page}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Where the browser reaches this server.
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    /// What the journeys need to find the reviews.
    pub(crate) const fn fixture(&self) -> &Value {
        &self.fixture
    }

    /// Stop the runtime, then the server. With `added_calls`, how many model
    /// calls the journeys' own reviews make, first wait up to 30 seconds for
    /// them, and require that this model received exactly those, so none went
    /// to another. `None` leaves them unchecked, as after a failed journey.
    ///
    /// # Panics
    /// Panics when the runtime does not drain, shutdown fails, or the model
    /// received any other number of calls.
    pub(crate) async fn shutdown(self, added_calls: Option<usize>) {
        let expected = added_calls.map(|added| self.seeded_calls + added);
        if let Some(expected) = expected {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while Self::calls(&self.model).await < expected
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        self.stop.cancel();
        self.publisher.await.expect("the runtime drains");
        self.deployment
            .server
            .shutdown()
            .await
            .expect("the review server shuts down");
        if let Some(expected) = expected {
            assert_eq!(
                Self::calls(&self.model).await,
                expected,
                "this model receives every review's calls"
            );
        }
    }
}
