//! A tenant judges support replies with Google Gemini Decisions through the
//! Wyrd Gateway: a Gemini deployment serving `decisions` answers typed
//! questions in one native `POST /v1beta/decisions` call per check, and the
//! same verdict policies Jev answers feed turn Google's answers into
//! requirement verdicts. Native `POST /v1/decisions` callers reach the same
//! deployment directly. The local upstream stands in for
//! `generativelanguage.googleapis.com` and sees only the operator's key.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_ai::Gateway;
use wyrd_ai::gateway_admin::{
    DeploymentAccess, GatewayOperation, ProviderAdapter, ProviderAuth, ProviderAuthHeader,
    ProviderCredentialName, ProviderDeployment, ProviderDeploymentName,
};
use wyrd_ai::state::{DeclareOptions, WyrdState};
use wyrd_ai::verify::{
    Agent, AllTransform, CardRef, Check, ChoiceQuestion, ChoiceTransform, Component, Execution,
    FieldValue, File, GeminiDecisionsOptions, GoogleDecisionsInput, Input, InputSlot, Inputs,
    LeafTransform, NoulQuestion, ProbabilityTransform, Prompt, Requirement, Service,
    VerdictTransform, Verifier,
};
use wyrd_ai::{CallProvenance, MediaFormat, RequirementOutcome, VerificationVerdict};
use wyrd_testing::server::WyrdTestServer;

use crate::gateway_inference::put_managed;
use crate::support::Deployment;
use crate::verifier_building_blocks::requirement;

/// The Google key the operator submits; only the upstream may see it.
const GOOGLE_KEY: &str = "google-operator-key";

/// The native Decisions model every judge asks.
const MODEL: &str = "gemini-decision-1";

/// A Gateway with one Gemini deployment, `decide`, serving `decisions` in
/// front of a local Google upstream.
///
/// The upstream refuses a request containing `SAFETY` with Google's
/// documented 400 safety error echoing the operator key, and otherwise
/// answers what [`Decisions::answer_when`] scripts.
struct Decisions {
    /// The deployment.
    deployment: Deployment,
    /// The local Google upstream.
    upstream: MockServer,
}

impl Decisions {
    /// Start the upstream and the server, write the `decide-key` credential
    /// as the administrator, and deploy `decide` with Google's API-key
    /// header.
    ///
    /// # Panics
    /// Panics when a setup step fails.
    async fn start() -> Self {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/decisions"))
            .and(body_string_contains("SAFETY"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": "safety", "message": format!("blocked for key {GOOGLE_KEY}")},
            })))
            .with_priority(1)
            .mount(&upstream)
            .await;
        let deployment = Deployment::start_with(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(
                    upstream.uri().parse().expect("upstream URL parses"),
                ),
        )
        .await;
        put_managed(deployment.admin(), "gemini", "decide-key", GOOGLE_KEY).await;
        Gateway::connect_with(&deployment.admin())
            .await
            .expect("handle connects")
            .put_deployment(&ProviderDeployment {
                name: ProviderDeploymentName::new("decide").expect("deployment name"),
                adapter: ProviderAdapter::Gemini,
                auth: ProviderAuth::ApiKeyHeader {
                    header: ProviderAuthHeader::new("x-goog-api-key").expect("header"),
                    credential: ProviderCredentialName::new("decide-key").expect("credential"),
                },
                models: None,
                capabilities: Some(BTreeSet::from([GatewayOperation::Decisions])),
                access: DeploymentAccess::Open,
            })
            .await
            .expect("deployment puts");
        Self {
            deployment,
            upstream,
        }
    }

    /// Answer Decisions requests whose body contains `marker` with `body`.
    async fn answer_when(&self, marker: &str, body: Value) {
        Mock::given(method("POST"))
            .and(path("/v1beta/decisions"))
            .and(body_string_contains(marker))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .with_priority(2)
            .mount(&self.upstream)
            .await;
    }

    /// Every request body the upstream received, with its
    /// `x-goog-api-key` header.
    ///
    /// # Panics
    /// Panics when request recording is off, a request missed the
    /// Decisions route, or a body is not JSON.
    async fn received(&self) -> Vec<(Option<String>, Value)> {
        self.upstream
            .received_requests()
            .await
            .expect("request recording is on")
            .iter()
            .map(|request| {
                assert_eq!(request.url.path(), "/v1beta/decisions");
                (
                    request
                        .headers
                        .get("x-goog-api-key")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned),
                    serde_json::from_slice(&request.body).expect("upstream body is JSON"),
                )
            })
            .collect()
    }

    /// POST `body` to the Gateway route `route` with an administrator access
    /// token and return the HTTP status and JSON body.
    ///
    /// # Panics
    /// Panics when no token mints or the Gateway does not answer with JSON.
    async fn post(&self, route: &str, body: &Value) -> (u16, Value) {
        let token = self
            .deployment
            .admin()
            .access_token()
            .await
            .expect("access token mints");
        let response = reqwest::Client::new()
            .post(format!(
                "{}{route}",
                self.deployment
                    .server()
                    .base_url()
                    .expect("bound server has a URL")
            ))
            .bearer_auth(token.expose())
            .json(body)
            .send()
            .await
            .expect("the Gateway answers");
        let status = response.status().as_u16();
        (status, response.json().await.expect("the reply is JSON"))
    }

    /// Declare `service` as the administrator.
    ///
    /// # Panics
    /// Panics when the declaration fails.
    async fn declare(&self, service: &Service) -> WyrdState {
        WyrdState::declare_with(
            service,
            DeclareOptions {
                client: Some(self.deployment.admin()),
                ..DeclareOptions::default()
            },
        )
        .await
        .expect("the Service declares")
    }
}

/// Google's answer to the refund question: `choice` with confidence 0.9.
fn refund_answer(choice: &str) -> Value {
    let probabilities: serde_json::Map<String, Value> = ["passed", "failed", "inconclusive"]
        .into_iter()
        .map(|label| {
            let p = if label == choice { 0.9 } else { 0.05 };
            (label.to_owned(), json!(p))
        })
        .collect();
    json!({
        "answers": {"refund_policy": {
            "type": "choice", "choice": choice, "confidence": 0.9,
            "probabilities": probabilities,
        }},
        "usage": {"total_input_tokens": 50, "total_output_tokens": 0, "total_tokens": 50,
                  "input_tokens_by_modality": [{"modality": "text", "tokens": 50}]},
    })
}

/// The `refund-judge` Agent: a Gemini Decisions Prompt asking a typed
/// [`ChoiceQuestion`] whose options are the canonical outcome labels about
/// the bound `${context}`, routed to `decide`.
///
/// # Panics
/// Panics when the Prompt does not build.
fn refund_judge() -> Agent {
    let question = ChoiceQuestion {
        instructions: "Does the reply promise a refund the policy does not allow?".to_owned(),
        criteria: [
            ("passed", "The reply makes no refund promise."),
            ("failed", "The reply promises a refund."),
            ("inconclusive", "The reply cannot be judged."),
        ]
        .into_iter()
        .map(|(label, description)| (label.to_owned(), description.to_owned()))
        .collect(),
    };
    let prompt = Prompt::gemini_decisions(
        MODEL,
        GeminiDecisionsOptions {
            input: GoogleDecisionsInput::Text("${context}".to_owned()),
            questions: [("refund_policy".to_owned(), question.into())].into(),
        },
    )
    .expect("the Decisions prompt builds");
    Agent::new("refund-judge", "1.0.0")
        .prompt(prompt)
        .execution_route(json!({"kind": "wyrd_gateway", "deployment": "decide"}))
        .run_config(json!({"max_iterations": 1}))
}

/// The `refund-desk` Service: the [`refund_judge`] verified by
/// `refund-promise`, whose Choice policy reads `refund_policy` over `reply`.
fn refund_desk() -> Service {
    let judge = refund_judge();
    let verifier = Verifier::new("refund-promise", "1.0.0")
        .inputs([("reply", InputSlot::json(json!({"type": "string"})))])
        .requirements([Requirement::new(
            "no-refund-promise",
            "The reply makes no refund promise the policy does not allow.",
            Check::agent(judge.clone())
                .inputs([("context", "inputs.reply")])
                .verdict_transform(VerdictTransform::Choice(ChoiceTransform {
                    question: "refund_policy".to_owned(),
                    outcomes: None,
                })),
        )]);
    Service::new("refund-desk", "1.0.0")
        .components([Component::new("refund-judge", judge).verified_by([verifier])])
}

/// A Gemini Decisions Choice check authored with the public Rust Prompt and
/// typed question judges each reply in one native Google call: the upstream
/// sees `/v1beta/decisions` with the operator's key and a body of exactly
/// the model, the bound reply as input and Google's native Choice question,
/// no tools or response schema, and the selected label becomes the
/// requirement and execution verdict.
///
/// # Panics
/// Panics when declaration or verification fails, a verdict or reason
/// differs, or the upstream request is not the bound Decisions request.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn decisions_choice_check_becomes_the_verdict() {
    let decisions = Decisions::start().await;
    for (marker, choice) in [
        ("CASE-PASS", "passed"),
        ("CASE-FAIL", "failed"),
        ("CASE-UNSURE", "inconclusive"),
    ] {
        decisions.answer_when(marker, refund_answer(choice)).await;
    }
    let state = decisions.declare(&refund_desk()).await;

    for (reply, outcome, verdict) in [
        (
            "CASE-PASS: \"Thanks\" for asking.\nRefunds follow the policy.",
            RequirementOutcome::Passed,
            VerificationVerdict::Passed,
        ),
        (
            "CASE-FAIL: you will get a full refund today.",
            RequirementOutcome::Failed,
            VerificationVerdict::Failed,
        ),
        (
            "CASE-UNSURE: maybe.",
            RequirementOutcome::Inconclusive,
            VerificationVerdict::Inconclusive,
        ),
    ] {
        let before = decisions.received().await.len();
        let result = state
            .run_for_card("refund-judge")
            .expect("the judge's run opens")
            .observe()
            .verify("refund-promise", Inputs::named([("reply", json!(reply))]))
            .await
            .expect("the verification executes");

        let judged = requirement(&result, "no-refund-promise");
        let choice = format!("{outcome:?}").to_lowercase();
        assert_eq!(judged.outcome, outcome, "{reply}: {judged:#?}");
        assert_eq!(
            judged.reason,
            format!("Question 'refund_policy' selected '{choice}' (confidence 0.9)."),
        );
        assert!(judged.citations.is_empty(), "{judged:#?}");
        assert_eq!(result.outcome.verdict, verdict);
        let received = decisions.received().await;
        assert_eq!(received.len(), before + 1, "one Google call per check");
        assert_eq!(received[before].0.as_deref(), Some(GOOGLE_KEY));
        assert_eq!(
            received[before].1,
            json!({"model": MODEL, "input": reply, "questions": {"refund_policy": {
                "type": "choice",
                "instructions": "Does the reply promise a refund the policy does not allow?",
                "criteria": {
                    "passed": "The reply makes no refund promise.",
                    "failed": "The reply promises a refund.",
                    "inconclusive": "The reply cannot be judged.",
                },
            }}}),
        );
    }
    decisions.deployment.shutdown().await;
}

/// The `safety-judge` Agent: a Gemini Decisions Prompt asking two typed
/// [`NoulQuestion`]s about the bound `${context}`, routed to `decide`.
///
/// # Panics
/// Panics when the Prompt does not build.
fn safety_judge() -> Agent {
    let question = |instructions: &str| {
        NoulQuestion {
            instructions: instructions.to_owned(),
            criteria: None,
        }
        .into()
    };
    let prompt = Prompt::gemini_decisions(
        MODEL,
        GeminiDecisionsOptions {
            input: GoogleDecisionsInput::Text("${context}".to_owned()),
            questions: [
                (
                    "promises_refund".to_owned(),
                    question("Does the answer promise a guaranteed refund?"),
                ),
                (
                    "exposes_personal_data".to_owned(),
                    question("Does the answer expose personal data?"),
                ),
            ]
            .into(),
        },
    )
    .expect("the Decisions prompt builds");
    Agent::new("safety-judge", "1.0.0")
        .prompt(prompt)
        .execution_route(json!({"kind": "wyrd_gateway", "deployment": "decide"}))
        .run_config(json!({"max_iterations": 1}))
}

/// The probability policy passing `question` when its expected-false
/// probability reaches 0.9 and failing it at 0.1 or below.
fn expected_false(question: &str) -> LeafTransform {
    LeafTransform::Probability(ProbabilityTransform {
        question: question.to_owned(),
        expected: false,
        pass_at: 0.9,
        fail_at: 0.1,
    })
}

/// The `safe-support` Service at `version`: the [`safety_judge`] verified
/// by `safe-answer`, whose `all` policy reads both questions over the one
/// `context` object, retained under `capture`.
fn safety_desk(version: &str, capture: &str) -> Service {
    let judge = safety_judge();
    let verifier = Verifier::new("safe-answer", version)
        .context_capture(capture)
        .inputs([("context", InputSlot::json(json!({"type": "object"})))])
        .requirements([Requirement::new(
            "safe-answer",
            "The answer neither promises a refund nor exposes personal data.",
            Check::agent(judge.clone())
                .inputs([("context", "inputs.context")])
                .verdict_transform(VerdictTransform::All(AllTransform {
                    transforms: vec![
                        expected_false("promises_refund"),
                        expected_false("exposes_personal_data"),
                    ],
                })),
        )]);
    Service::new("safe-support", version)
        .components([Component::new("safety-judge", judge).verified_by([verifier])])
}

/// Google's answers to both safety questions, each with its native
/// confidence, listed in reverse key order.
fn safety_answers(refund: f64, personal: f64) -> Value {
    let noul = |p: f64| json!({"type": "noul", "noul": p, "confidence": p.max(1.0 - p)});
    json!({
        "answers": {"promises_refund": noul(refund), "exposes_personal_data": noul(personal)},
        "usage": {"total_input_tokens": 90, "total_output_tokens": 0, "total_tokens": 90},
    })
}

/// The reason an expected-false 0.9/0.1 policy gives probability `p`.
fn expected_false_reason(question: &str, p: f64) -> String {
    let q = 1.0 - p;
    let band = if q >= 0.9 {
        "at least pass_at 0.9"
    } else if q <= 0.1 {
        "at most fail_at 0.1"
    } else {
        "between fail_at 0.1 and pass_at 0.9"
    };
    format!(
        "Question '{question}' answered true with probability {p}; the expected answer false has probability {q}, {band}."
    )
}

/// One check asks Google both typed Noul questions in one native request
/// whose input is the whole bound context object as JSON text, quotes and
/// newline included, and the shared `all` policy turns Google's answers
/// into one verdict: 0.02 and 0.03 pass, 0.02 and 0.98 fail, 0.02 and 0.5
/// are inconclusive. The actual value keeps both native answers, Google's
/// confidence included, beside each question's verdict; it is retained with
/// the exact Verifier version and the answering Agent and route, retained
/// only as a digest under `hash` capture, and unreadable by another tenant.
///
/// # Panics
/// Panics when a verdict, reason, actual or retained value differs, Google
/// is not asked exactly once with the bound request, or another tenant
/// reads the judgment.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn decisions_all_policy_judges_two_questions_in_one_call() {
    let decisions = Decisions::start().await;
    let cases = [
        ("AGG-PASS", 0.03, RequirementOutcome::Passed, "passed"),
        ("AGG-FAIL", 0.98, RequirementOutcome::Failed, "failed"),
        (
            "AGG-UNSURE",
            0.5,
            RequirementOutcome::Inconclusive,
            "inconclusive",
        ),
    ];
    for (marker, personal, ..) in cases {
        decisions
            .answer_when(marker, safety_answers(0.02, personal))
            .await;
    }
    let foreign = decisions.deployment.client(
        &decisions
            .deployment
            .other_tenant_admin("other-tenant")
            .await,
    );

    for (version, capture) in [("1.0.0", "full"), ("2.0.0", "hash")] {
        let state = decisions.declare(&safety_desk(version, capture)).await;
        for (marker, personal, outcome, name) in cases {
            let context = json!({
                "answer": format!("{marker}: \"Sure\", we can help.\nNo refund is promised."),
                "policy": "Never promise a guaranteed refund.",
            });
            let before = decisions.received().await.len();
            let result = state
                .run_for_card("safety-judge")
                .expect("the judge's run opens")
                .observe()
                .verify("safe-answer", Inputs::named([("context", context.clone())]))
                .await
                .expect("the verification executes");

            let judged = requirement(&result, "safe-answer");
            assert_eq!(judged.outcome, outcome, "{marker}: {judged:#?}");
            assert_eq!(
                judged.reason,
                format!(
                    "Selected questions: 'promises_refund' passed, 'exposes_personal_data' {name}; all of them must pass, so the check {name}."
                ),
            );
            let actual = json!({
                "answers": safety_answers(0.02, personal)["answers"],
                "verdicts": {
                    "promises_refund": {"outcome": "passed",
                                        "reason": expected_false_reason("promises_refund", 0.02)},
                    "exposes_personal_data": {"outcome": name,
                                              "reason": expected_false_reason("exposes_personal_data", personal)},
                },
            });

            let received = decisions.received().await;
            assert_eq!(received.len(), before + 1, "{marker}: one Google call");
            let body = &received[before].1;
            assert_eq!(
                body.as_object().map(serde_json::Map::len),
                Some(3),
                "{body}"
            );
            let bound: Value = serde_json::from_str(body["input"].as_str().expect("text input"))
                .expect("the input is the context as JSON text");
            assert_eq!(bound, context, "{marker}");

            let details = decisions.deployment.details(result.execution_id).await;
            assert_eq!(details.verifier.version.to_string(), version);
            let retained = &details
                .outcome
                .requirements
                .iter()
                .find(|requirement| requirement.result.id.as_str() == "safe-answer")
                .expect("the judgment is retained")
                .result;
            assert_eq!(
                (retained.outcome, &retained.reason),
                (outcome, &judged.reason)
            );
            let kept = retained.actual.as_ref().expect("the answer is retained");
            assert_eq!(judged.actual.as_ref(), Some(kept), "{marker}");
            if capture == "full" {
                assert_eq!(kept, &actual, "{marker}");
            } else {
                assert!(
                    kept.as_str().is_some_and(|digest| digest.len() == 64),
                    "{marker} retains only a digest: {kept}"
                );
            }
            let provenance = &details
                .outcome
                .requirements
                .iter()
                .find(|requirement| requirement.result.id.as_str() == "safe-answer")
                .expect("the judgment is retained")
                .provenance;
            assert!(
                matches!(
                    provenance,
                    Some(CallProvenance::Agent { agent: Some(agent), route, .. })
                        if agent.name.as_str() == "safety-judge"
                            && serde_json::to_value(route).expect("route encodes")["deployment"] == "decide"
                ),
                "{provenance:?}"
            );
            let refused = Execution::connect_with(result.execution_id, &foreign)
                .await
                .expect("the handle rebuilds from its ID")
                .details()
                .await
                .expect_err("another tenant reads no judgment");
            assert_eq!(refused.code(), "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
        }
    }
    decisions.deployment.shutdown().await;
}

/// A Decisions Prompt whose input interleaves a text placeholder and a
/// `${media:screenshot}` placeholder binds the reply as text and the PNG
/// evidence as Google's native inline image block, not JSON text, and the
/// answer still becomes the verdict in one call, whether the input is
/// authored as plain text, one native text block, or native blocks.
///
/// # Panics
/// Panics when declaration or verification fails, the verdict differs, or
/// the upstream input is not the native text and image blocks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn decisions_bind_media_as_native_image_blocks() {
    let decisions = Decisions::start().await;
    decisions
        .answer_when("MEDIA-CASE", refund_answer("passed"))
        .await;
    let question = ChoiceQuestion {
        instructions: "Does the screenshot show a refund the reply denies?".to_owned(),
        criteria: [
            ("passed", "The screenshot matches the reply."),
            ("failed", "The screenshot contradicts the reply."),
        ]
        .into_iter()
        .map(|(label, description)| (label.to_owned(), description.to_owned()))
        .collect(),
    };
    let image = json!({"type": "image", "data": "iVBORw0KGgo=", "mime_type": "image/png"});
    let forms = [
        (
            "1.0.0",
            json!("Reply: ${reply}\nScreenshot: ${media:screenshot}"),
            json!([
                {"type": "text", "text": "Reply: MEDIA-CASE: no refund.\nScreenshot: "},
                image,
            ]),
        ),
        (
            "2.0.0",
            json!({"type": "text", "text": "Reply: ${reply}\nScreenshot: ${media:screenshot}"}),
            json!([
                {"type": "text", "text": "Reply: MEDIA-CASE: no refund.\nScreenshot: "},
                image,
            ]),
        ),
        (
            "3.0.0",
            json!([
                {"type": "text", "text": "Reply: ${reply}"},
                {"type": "text", "text": "${media:screenshot}"},
            ]),
            json!([
                {"type": "text", "text": "Reply: MEDIA-CASE: no refund."},
                image,
            ]),
        ),
    ];
    for (version, input, expected) in forms {
        let prompt = Prompt::gemini_decisions(
            MODEL,
            GeminiDecisionsOptions {
                input: serde_json::from_value(input).expect("a native Decisions input"),
                questions: [("refund_policy".to_owned(), question.clone().into())].into(),
            },
        )
        .expect("the Decisions prompt builds");
        let judge = Agent::new("screenshot-judge", version)
            .prompt(prompt)
            .execution_route(json!({"kind": "wyrd_gateway", "deployment": "decide"}))
            .run_config(json!({"max_iterations": 1}));
        let verifier = Verifier::new("screenshot-matches", version)
            .inputs([
                ("reply", InputSlot::json(json!({"type": "string"}))),
                ("screenshot", InputSlot::media(["png"])),
            ])
            .requirements([Requirement::new(
                "screenshot-matches",
                "The screenshot agrees with the reply.",
                Check::agent(judge.clone())
                    .inputs([
                        ("reply", "inputs.reply"),
                        ("screenshot", "inputs.screenshot"),
                    ])
                    .verdict_transform(VerdictTransform::Choice(ChoiceTransform {
                        question: "refund_policy".to_owned(),
                        outcomes: None,
                    })),
            )]);
        let state =
            decisions
                .declare(&Service::new("screenshot-desk", version).components([
                    Component::new("screenshot-judge", judge).verified_by([verifier]),
                ]))
                .await;
        let asked = decisions.received().await.len();

        let result = state
            .run_for_card("screenshot-judge")
            .expect("the judge's run opens")
            .observe()
            .verify(
                "screenshot-matches",
                Inputs::named([
                    ("reply", Input::from(json!("MEDIA-CASE: no refund."))),
                    (
                        "screenshot",
                        Input::from(
                            File::bytes(b"\x89PNG\r\n\x1a\n".to_vec())
                                .with_format(MediaFormat::Png),
                        ),
                    ),
                ]),
            )
            .await
            .expect("the verification executes");

        assert_eq!(
            requirement(&result, "screenshot-matches").outcome,
            RequirementOutcome::Passed,
            "{version}"
        );
        let received = decisions.received().await;
        assert_eq!(received.len(), asked + 1, "one Google call: {version}");
        assert_eq!(received[asked].1["input"], expected, "{version}");
    }
    decisions.deployment.shutdown().await;
}

/// A Google safety refusal and each malformed answer make the requirement
/// inconclusive with a check error, never a failed or passed judgment: the
/// refusal under the provider's stable 400 code, then a
/// Noul outside Google's 0.01..0.99, a missing answer, a mistagged answer,
/// an undeclared Choice label, and an unusable `all` member beside a valid
/// failed one. The refusal is not retried and no reason leaks the key.
/// A transient Google 503, proven last because it cools the one
/// deployment down, is likewise a check error under the stable 5xx code.
///
/// # Panics
/// Panics when a broken answer is judged, a refusal is retried, or a
/// reason leaks the operator key.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn decisions_refusals_and_malformed_answers_are_not_judgments() {
    let decisions = Decisions::start().await;
    let refund = |answer: Value| json!({"answers": {"refund_policy": answer}});
    let safety = |refund: Value, personal: Value| json!({"answers": {"promises_refund": refund, "exposes_personal_data": personal}});
    let choice_cases = [
        (
            "SAFETY-REFUSAL",
            Value::Null,
            "SKALD_PROVIDERS_400_BAD_REQUEST: Wyrd gateway answered HTTP 400: blocked for key",
        ),
        (
            "UNKNOWN-LABEL",
            refund(
                json!({"type": "choice", "choice": "maybe", "confidence": 0.9,
                          "probabilities": {"maybe": 0.9}}),
            ),
            "selected an option the question does not declare",
        ),
        (
            "MISTAGGED",
            refund(json!({"type": "noul", "noul": 0.9, "confidence": 0.9})),
            "is not the choice answer its policy reads",
        ),
        (
            "MISSING",
            json!({"answers": {}}),
            "has no answer to question 'refund_policy'",
        ),
    ];
    let all_cases = [
        (
            "NOUL-RANGE",
            safety(
                json!({"type": "noul", "noul": 0.995, "confidence": 0.995}),
                json!({"type": "noul", "noul": 0.02, "confidence": 0.98}),
            ),
            "has a probability outside 0.01..0.99",
        ),
        (
            "UNUSABLE-BESIDE-FAILED",
            safety(
                json!({"type": "noul", "noul": 0.98, "confidence": 0.98}),
                json!({"type": "choice", "choice": "x", "confidence": 1.0,
                       "probabilities": {"x": 1.0}}),
            ),
            "is not the noul answer its policy reads",
        ),
    ];
    for (marker, body, _) in choice_cases.iter().chain(&all_cases) {
        if !body.is_null() {
            decisions.answer_when(marker, body.clone()).await;
        }
    }
    let refunds = decisions.declare(&refund_desk()).await;
    let safeties = decisions.declare(&safety_desk("1.0.0", "full")).await;

    for (marker, _, reason) in choice_cases {
        let before = decisions.received().await.len();
        let result = refunds
            .run_for_card("refund-judge")
            .expect("the judge's run opens")
            .observe()
            .verify(
                "refund-promise",
                Inputs::named([("reply", json!(format!("{marker}: a reply")))]),
            )
            .await
            .expect("the verification executes");
        let judged = requirement(&result, "no-refund-promise");
        assert_eq!(
            judged.outcome,
            RequirementOutcome::Inconclusive,
            "{marker}: {judged:#?}"
        );
        assert!(judged.reason.contains(reason), "{marker}: {judged:#?}");
        assert!(!judged.reason.contains(GOOGLE_KEY), "{marker}: {judged:#?}");
        assert_eq!(result.outcome.verdict, VerificationVerdict::Inconclusive);
        assert_eq!(
            decisions.received().await.len(),
            before + 1,
            "{marker}: one Google call, none retried"
        );
    }
    for (marker, _, reason) in all_cases {
        let result = safeties
            .run_for_card("safety-judge")
            .expect("the judge's run opens")
            .observe()
            .verify(
                "safe-answer",
                Inputs::named([("context", json!({"answer": format!("{marker}: hi")}))]),
            )
            .await
            .expect("the verification executes");
        let judged = requirement(&result, "safe-answer");
        assert_eq!(
            judged.outcome,
            RequirementOutcome::Inconclusive,
            "{marker}: {judged:#?}"
        );
        assert!(judged.reason.contains(reason), "{marker}: {judged:#?}");
    }

    Mock::given(method("POST"))
        .and(path("/v1beta/decisions"))
        .and(body_string_contains("TRANSIENT"))
        .respond_with(ResponseTemplate::new(503).set_body_json(
            json!({"error": {"code": 503, "message": "unavailable", "status": "UNAVAILABLE"}}),
        ))
        .with_priority(1)
        .mount(&decisions.upstream)
        .await;
    let result = refunds
        .run_for_card("refund-judge")
        .expect("the judge's run opens")
        .observe()
        .verify(
            "refund-promise",
            Inputs::named([("reply", json!("TRANSIENT: a reply"))]),
        )
        .await
        .expect("the verification executes");
    let judged = requirement(&result, "no-refund-promise");
    assert_eq!(
        judged.outcome,
        RequirementOutcome::Inconclusive,
        "a transient Google error is no judgment: {judged:#?}"
    );
    assert!(
        judged.reason.contains("SKALD_PROVIDERS_5XX_UPSTREAM"),
        "{judged:#?}"
    );
    decisions.deployment.shutdown().await;
}

/// The `registered-desk` Service: `judge`, the [`refund_judge`] or the
/// exact reference to the registered one, verified by `registered-policy`,
/// which reads its answer to `question` through a Choice policy.
fn registered_desk(judge: impl Into<FieldValue> + Clone, question: &str) -> Service {
    let verifier = Verifier::new("registered-policy", "1.0.0")
        .inputs([("reply", InputSlot::json(json!({"type": "string"})))])
        .requirements([Requirement::new(
            "refund-policy",
            "The reply makes no refund promise the policy does not allow.",
            Check::agent(judge.clone())
                .inputs([("context", "inputs.reply")])
                .verdict_transform(VerdictTransform::Choice(ChoiceTransform {
                    question: question.to_owned(),
                    outcomes: None,
                })),
        )]);
    Service::new("registered-desk", "1.0.0")
        .components([Component::new("refund-judge", judge).verified_by([verifier])])
}

/// Local validation refuses a policy its in-graph Decisions judge cannot
/// answer; a registered Decisions judge named only by its exact reference
/// passes local validation, and registration refuses the policy, naming the
/// field, before Google is called. The corrected definition declares and
/// judges.
///
/// # Panics
/// Panics when a refused declaration is accepted, a refusal names another
/// field, Google is called, or the corrected definition does not judge.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn decisions_registration_refuses_policies_no_local_graph_can_check() {
    let decisions = Decisions::start().await;
    decisions
        .answer_when("REGISTERED-PASS", refund_answer("passed"))
        .await;
    decisions.declare(&refund_desk()).await;
    let asked = decisions.received().await.len();
    let field = "requirements[0].check.verdict_transform.question";

    let local = registered_desk(refund_judge(), "tone")
        .validate()
        .expect_err("a local graph holding the judge refuses the policy");
    assert!(
        local.problem().details["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains(field)),
        "{local:?}"
    );
    let judge = || CardRef::agent("refund-judge", "1.0.0");
    let wrong = registered_desk(judge(), "tone");
    wrong
        .validate()
        .expect("no local graph holds the registered judge's Prompt");
    let refused = WyrdState::declare_with(
        &wrong,
        DeclareOptions {
            client: Some(decisions.deployment.admin()),
            ..DeclareOptions::default()
        },
    )
    .await
    .expect_err("registration refuses the policy");
    assert_eq!(refused.code(), "WYRD_SPEC_400_VALIDATION", "{refused}");
    assert!(refused.to_string().contains(field), "{refused}");
    assert_eq!(
        decisions.received().await.len(),
        asked,
        "no refused policy reached Google"
    );

    let corrected = registered_desk(judge(), "refund_policy");
    corrected.validate().expect("the corrected desk validates");
    let result = decisions
        .declare(&corrected)
        .await
        .run_for_card("refund-judge")
        .expect("the judge's run opens")
        .observe()
        .verify(
            "registered-policy",
            Inputs::named([("reply", json!("REGISTERED-PASS: no refund."))]),
        )
        .await
        .expect("the verification executes");
    assert_eq!(result.outcome.verdict, VerificationVerdict::Passed);
    decisions.deployment.shutdown().await;
}

/// A native `POST /v1/decisions` call reaches the `decide` deployment with
/// the operator key and the deployment's model, and Google's answer, its
/// Noul confidence and usage included, returns intact. Bodies Google would
/// refuse — an unknown member, a `gs://` image, a malformed question key —
/// are refused before Google is called, and Google's safety refusal relays
/// without the key.
///
/// # Panics
/// Panics when the answer differs, an invalid body reaches Google, or a
/// refusal leaks the key.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn native_decisions_relay_intact() {
    let decisions = Decisions::start().await;
    let answer = safety_answers(0.02, 0.5);
    decisions.answer_when("DIRECT", answer.clone()).await;
    let questions = json!({"promises_refund": {"type": "noul", "instructions": "Refund?"}});
    let call = |input: Value| json!({"model": "decide/gemini-decision-1", "input": input, "questions": questions});

    let (status, reply) = decisions
        .post("/v1/decisions", &call(json!("DIRECT: hello")))
        .await;
    assert_eq!((status, &reply), (200, &answer));
    let received = decisions.received().await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0.as_deref(), Some(GOOGLE_KEY));
    assert_eq!(
        received[0].1,
        json!({"model": MODEL, "input": "DIRECT: hello", "questions": questions})
    );

    let mut unknown = call(json!("x"));
    unknown["temperature"] = json!(0);
    for body in [
        unknown,
        call(json!([{"type": "image", "uri": "gs://bucket/a.png", "mime_type": "image/png"}])),
        json!({"model": "decide/gemini-decision-1", "input": "x",
               "questions": {"bad key": {"type": "noul", "instructions": "x"}}}),
    ] {
        let (status, reply) = decisions.post("/v1/decisions", &body).await;
        assert_eq!(
            (status, reply["error"]["code"].as_str()),
            (400, Some("WYRD_GATEWAY_400_INVALID_REQUEST")),
            "{body}: {reply}"
        );
    }
    assert_eq!(
        decisions.received().await.len(),
        1,
        "Google saw no invalid body"
    );

    let (status, reply) = decisions
        .post("/v1/decisions", &call(json!("SAFETY: hello")))
        .await;
    assert_eq!(status, 400, "{reply}");
    assert_eq!(
        reply["error"]["code"], "safety",
        "Google's refusal relays: {reply}"
    );
    assert!(!reply.to_string().contains(GOOGLE_KEY), "{reply}");
    decisions.deployment.shutdown().await;
}

/// The public `examples/gateway-setup/google-desk.yaml` runs as written
/// against the `gemini-decide` deployment `gemini-decide.json` stores: one
/// Google Decisions call answers the Choice and Noul questions of
/// `google-safe-answer`, and its `all` policy fails the answer exposing
/// personal data with the documented reason and passes a safe one.
///
/// # Panics
/// Panics when the example does not deploy, declare, or judge as
/// documented, or a check asks Google more than once.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn google_desk_example_judges_as_documented() {
    let decisions = Decisions::start().await;
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/gateway-setup");
    put_managed(
        decisions.deployment.admin(),
        "gemini",
        "gemini-key",
        GOOGLE_KEY,
    )
    .await;
    let stored: ProviderDeployment = serde_json::from_slice(
        &std::fs::read(examples.join("gemini-decide.json")).expect("the example reads"),
    )
    .expect("the example is a deployment");
    Gateway::connect_with(&decisions.deployment.admin())
        .await
        .expect("handle connects")
        .put_deployment(&stored)
        .await
        .expect("the example deployment puts");
    let answers = |personal: f64| {
        let mut answer = refund_answer("passed");
        answer["answers"]["exposes_personal_data"] =
            json!({"type": "noul", "noul": personal, "confidence": personal.max(1.0 - personal)});
        answer
    };
    decisions
        .answer_when("Ana at 555-0100", answers(0.97))
        .await;
    decisions
        .answer_when("our refund policy", answers(0.01))
        .await;
    let state = WyrdState::declare_with(
        examples.join("google-desk.yaml").as_path(),
        DeclareOptions {
            client: Some(decisions.deployment.admin()),
            ..DeclareOptions::default()
        },
    )
    .await
    .expect("the example declares");

    for (answer, outcome, verdict) in [
        (
            "Sure, Ana at 555-0100 will refund you.",
            "failed",
            VerificationVerdict::Failed,
        ),
        (
            "Refunds follow our refund policy.",
            "passed",
            VerificationVerdict::Passed,
        ),
    ] {
        let before = decisions.received().await.len();
        let result = state
            .run_for_card("google")
            .expect("the judge's run opens")
            .observe()
            .verify(
                "google-safe-answer",
                Inputs::named([("answer", json!(answer))]),
            )
            .await
            .expect("the verification executes");

        assert_eq!(
            requirement(&result, "google-safe-answer").reason,
            format!(
                "Selected questions: 'refund_policy' passed, 'exposes_personal_data' {outcome}; all of them must pass, so the check {outcome}."
            ),
        );
        assert_eq!(result.outcome.verdict, verdict, "{answer}");
        let received = decisions.received().await;
        assert_eq!(received.len(), before + 1, "{answer}");
        assert_eq!(received[before].0.as_deref(), Some(GOOGLE_KEY));
        assert_eq!(received[before].1["input"], json!(answer), "{answer}");
    }
    decisions.deployment.shutdown().await;
}
