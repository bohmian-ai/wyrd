//! The server Citation Index at the hosted boundary, against the bound
//! server, its object storage, and the repository Postgres.
//!
//! A raw uploaded policy PDF is searched, read, and cited by a gateway model
//! that only a local mock stands in for: the upload, inventory, workspace,
//! evidence tools, storage, and required-citation validator are the server's
//! own. Each journey observes the process index through
//! [`CitationIndex::counts`] of the server's hosted blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tracing::Instrument as _;
use vala_verify::blocks::{
    BlockError, CallInput, CallValue, EngineError, EvidenceReader, EvidenceReferences,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use wyrd_client::cards::Cards;
use wyrd_loader::{build_declaration_input, load};
use wyrd_runtime::Permission;
use wyrd_runtime::resources::{ByteLedger, ProcessResources};
use wyrd_server::verification::hosted::HostedLimits;
use wyrd_server::verification::hosted::blocks::HostedBlocks;
use wyrd_server::verification::hosted::evidence::TenantEvidence;
use wyrd_server::verification::hosted::index::{CitationIndex, IndexCounts};
use wyrd_server::verification::hosted::workspace::{Search, View, Workspace, Workspaces};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::{CardUid, SlotName};
use wyrd_spec::verification::execution::{Citation, InputDeclaration, Locator};
use wyrd_spec::{DataTenantId, MediaFormat};
use wyrd_storage::tenant_path::ValidatedPath;
use wyrd_storage::{BackendConfig, StorageHandle, StorageSettings};
use wyrd_testing::StatementCapture;
use wyrd_testing::bifrost::object_reads::{ObjectReadProbe, PutFault, ReadStall};
use wyrd_testing::{Bootstrap, WyrdTestServer, WyrdTestServerBuilder};

use crate::pg_hosted_artifacts::{client, user};
use crate::pg_verification_routes::{execute, upload_file};
use crate::sandbox_worker::workspaces;

/// The role the gateway deployment grants invoke on.
const MODEL_ROLE: &str = "citation_index_model";

/// The role granting the built-in evidence tools.
const TOOL_ROLE: &str = "citation_index_tools";

/// The text the judge searches for; the policy's marker follows it on the
/// same page, so only a read of that page reveals the marker.
const CLAUSE: &str = "Refund clause";

/// A PDF whose pages show `texts`, each one line of Courier text.
///
/// Written by hand with a correct cross-reference table, as any PDF writer
/// produces, so the bytes are exactly what an SDK upload would store.
fn policy_pdf(texts: &[&str]) -> Vec<u8> {
    let pages = texts.len();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            (0..pages)
                .map(|page| format!("{} 0 R", 4 + 2 * page))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_owned(),
    ];
    for (page, text) in texts.iter().enumerate() {
        let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * page
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (number, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", number + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

/// One Chat Completions reply carrying `message`.
fn completion(message: Value) -> ResponseTemplate {
    let finish = if message.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "chatcmpl-cite", "object": "chat.completion", "created": 1, "model": "gpt-4o",
        "choices": [{"index": 0, "finish_reason": finish, "message": message}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    }))
}

/// A model turn making every one of `calls`, each a provider function and
/// its arguments, in one response.
fn tool_calls(calls: &[(&str, Value)]) -> ResponseTemplate {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(at, (function, arguments))| {
            json!({
                "id": format!("call-{function}-{at}"), "type": "function",
                "function": {"name": function, "arguments": arguments.to_string()},
            })
        })
        .collect();
    completion(json!({"role": "assistant", "content": null, "tool_calls": calls}))
}

/// The call of selected tool `tool` with `arguments` through `wyrd_tool`.
fn invoke(tool: &str, arguments: &Value) -> (&'static str, Value) {
    ("wyrd_tool", json!({"tool": tool, "arguments": arguments}))
}

/// A model turn calling built-in `tool` with `arguments`.
fn tool_call(tool: &str, arguments: &Value) -> ResponseTemplate {
    tool_calls(&[invoke(tool, arguments)])
}

/// The tool results `body` carries, in call order, parsed as JSON.
fn tool_results(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "tool")
        .filter_map(|message| message["content"].as_str())
        .map(|content| serde_json::from_str(content).unwrap_or(Value::Null))
        .collect()
}

/// The judge's reply to `request`. Its first tool turn browses the tools
/// selected for it and searches the raw mounted PDF's evidence view for
/// [`CLAUSE`] together; its second reads the file the match names; then it
/// cites the read unit at the matched passage's own source by its issued
/// reference, quoting that unit's clause line exactly as the read showed it.
/// It knows no marker: whatever it quotes came from the server's index.
fn judge(request: &Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let results = tool_results(&body);
    match results.as_slice() {
        [] => tool_calls(&[
            ("wyrd_search_tools", json!({})),
            invoke(
                "fs.search",
                &json!({"query": CLAUSE, "path": "/inputs/policy.pdf", "view": "evidence"}),
            ),
        ]),
        [_, searched] => {
            let path = searched["matches"][0]["path"]
                .as_str()
                .unwrap_or("/missing")
                .to_owned();
            tool_call("fs.read", &json!({"path": path, "view": "evidence"}))
        }
        [_, searched, read, ..] => {
            let matched = &searched["matches"][0]["source"];
            let cited = read["units"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|unit| unit["source"] == *matched)
                .find_map(|unit| {
                    let line = unit["text"]
                        .as_str()?
                        .lines()
                        .find(|line| line.contains(CLAUSE))?;
                    Some(json!({"reference": unit["reference"], "quote": line}))
                });
            let verdict = cited.map_or_else(
                || json!({"outcome": "inconclusive", "reason": "no clause was read", "citations": []}),
                |cited| json!({"outcome": "passed", "reason": "the clause permits it", "citations": [cited]}),
            );
            completion(json!({"role": "assistant", "content": verdict.to_string()}))
        }
        [_] => completion(json!({"role": "assistant", "content": "unexpected turn"})),
    }
}

/// The policy judge: searches and reads exactly the evidence tools it is
/// given and returns a required-citation verdict.
fn judge_agent() -> Value {
    json!({
        "execution_route": {"kind": "wyrd_gateway", "deployment": "openai"},
        "tool_names": ["fs.search", "fs.read"],
        "run_config": {"max_iterations": 4},
        "prompt": {
            "provider": "openai",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "Decide whether the policy permits {{claim}}, citing it."}],
            "response_format": "verdict",
        },
    })
}

/// A Verifier whose one requirement is the judge's cited verdict over the
/// policy `mount`ed at `/inputs/policy.pdf`, beside the JSON `claim` input.
fn cited_policy(inputs: Value, mount: Value) -> Value {
    json!({
        "inputs": inputs,
        "requirements": [{
            "id": "policy-permits",
            "statement": "The policy permits the claim.",
            "check": {
                "kind": "agent",
                "agent": judge_agent(),
                "inputs": {"claim": "inputs.claim"},
                "workspace": {"/inputs/policy.pdf": mount},
                "citations_required": true,
            },
        }],
    })
}

/// A bound server whose gateway model is [`judge`], and the identities
/// every journey verifies with.
struct Desk {
    /// The server; dropping it stops the server.
    server: WyrdTestServer,
    /// The judge's model provider; it records every request.
    model: MockServer,
    /// A verifying editor holding the model and tool roles.
    jwt: String,
    /// The Service every execution judges.
    service: CardUid,
    /// The Verifier judging an uploaded policy File.
    file_verifier: CardUid,
    /// The index the judge snapshots at each turn, replaced on restart.
    observed: Arc<Mutex<Option<Arc<CitationIndex>>>>,
    /// The index counts at each model turn, in request order.
    turns: Arc<Mutex<Vec<IndexCounts>>>,
}

impl Desk {
    /// The server builder every start and restart uses.
    fn builder(model: &MockServer) -> WyrdTestServerBuilder {
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_gateway_provider_root_for_test(model.uri().parse().expect("model URL parses"))
    }

    /// Start the server and the [`judge`], deploy the model, and declare
    /// the Service and the File Verifier.
    ///
    /// # Panics
    /// Panics when the server, deployment, bootstrap, or a declaration fails.
    async fn start() -> Self {
        Self::start_with(judge).await
    }

    /// [`Self::start`] with `respond` answering every model request.
    ///
    /// # Panics
    /// Panics when the server, deployment, bootstrap, or a declaration fails.
    async fn start_with(
        respond: impl Fn(&Request) -> ResponseTemplate + Send + Sync + 'static,
    ) -> Self {
        let model = MockServer::start().await;
        let observed: Arc<Mutex<Option<Arc<CitationIndex>>>> = Arc::default();
        let turns: Arc<Mutex<Vec<IndexCounts>>> = Arc::default();
        let (seen, log) = (Arc::clone(&observed), Arc::clone(&turns));
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |request: &Request| {
                if let Some(index) = seen.lock().expect("observed index").as_ref() {
                    log.lock().expect("turn log").push(index.counts());
                }
                respond(request)
            })
            .mount(&model)
            .await;
        let server = Box::pin(Self::builder(&model).start_bound())
            .await
            .expect("bound test server starts");
        server
            .deploy_gateway_model_for_test("gpt-4o", MODEL_ROLE)
            .await
            .expect("the judge model deploys");
        server
            .seed_role(TOOL_ROLE, &[Permission::tool_invoke_any()])
            .await
            .expect("the tool role seeds");
        let seed = server
            .verification_fixture()
            .await
            .expect("verification fixture provisions");
        let (service, _) = seed.service("ci-desk").await.expect("Service registers");
        let file_verifier = seed
            .verifier(
                "ci-file-policy",
                &cited_policy(
                    json!({"policy": {"type": "media", "formats": ["pdf"]}, "claim": {"type": "json"}}),
                    json!("inputs.policy"),
                ),
            )
            .await
            .expect("the File Verifier registers");
        let mut desk = Self {
            server,
            model,
            jwt: String::new(),
            service,
            file_verifier,
            observed,
            turns,
        };
        desk.sign_in().await;
        desk
    }

    /// Sign a fresh verifying editor in and observe this process's index.
    ///
    /// # Panics
    /// Panics when the editor cannot bootstrap or the server hosts no
    /// Verifier blocks.
    async fn sign_in(&mut self) {
        let Bootstrap::User { jwt, .. } = self
            .server
            .bootstrap_user(
                &format!("ci-editor-{}", uuid::Uuid::now_v7()),
                &["editor", MODEL_ROLE, TOOL_ROLE],
            )
            .await
            .expect("editor bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        self.jwt = jwt;
        *self.observed.lock().expect("observed index") = Some(Arc::clone(self.index()));
    }

    /// Restart the server over the same Postgres and storage, as a crashed
    /// process comes back, and sign in again.
    ///
    /// # Panics
    /// Panics when the server does not restart.
    async fn restart(self) -> Self {
        let Self {
            server,
            model,
            service,
            file_verifier,
            observed,
            turns,
            ..
        } = self;
        *observed.lock().expect("observed index") = None;
        let server = Box::pin(server.restart_bound(Self::builder(&model)))
            .await
            .expect("server restarts");
        let mut desk = Self {
            server,
            model,
            jwt: String::new(),
            service,
            file_verifier,
            observed,
            turns,
        };
        desk.sign_in().await;
        desk
    }

    /// This process's Citation Index.
    ///
    /// # Panics
    /// Panics when the server hosts no Verifier blocks.
    fn index(&self) -> &Arc<CitationIndex> {
        self.server
            .state()
            .verification
            .blocks()
            .expect("the server hosts Verifier blocks")
            .index()
    }

    /// The index counts at each model turn since the last call.
    fn take_turns(&self) -> Vec<IndexCounts> {
        std::mem::take(&mut *self.turns.lock().expect("turn log"))
    }

    /// Upload `bytes` as a File through the public upload routes.
    async fn upload(&self, bytes: &[u8]) {
        upload_file(&self.server, &self.jwt, bytes).await;
    }

    /// Verify the Service with `verifier` over `inputs` and return the
    /// served result.
    ///
    /// # Panics
    /// Panics when the execution is refused.
    async fn verify(&self, verifier: &CardUid, inputs: Value) -> Value {
        let (status, judged) = execute(
            &self.server,
            &self.jwt,
            json!({"verifier_card_uid": verifier, "card_uid": self.service, "inputs": inputs})
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{judged}");
        judged
    }

    /// The model requests received since the start, as JSON.
    ///
    /// # Panics
    /// Panics when the model is not recording requests.
    async fn requests(&self) -> Vec<Value> {
        self.model
            .received_requests()
            .await
            .expect("requests are recorded")
            .iter()
            .map(|request| serde_json::from_slice(&request.body).expect("JSON"))
            .collect()
    }
}

/// `policy` as the File input it is uploaded as, beside the claim.
fn file_inputs(policy: &[u8]) -> Value {
    json!({
        "policy": {"kind": "file", "sha256": Sha256Hex::digest(policy).to_string(),
                   "size_bytes": policy.len(), "format": "pdf"},
        "claim": {"kind": "json", "value": "a refund"},
    })
}

/// The counts `extracted`, `storage_hit`, `memory_hit` as one value.
const fn counts(extracted: u64, storage_hit: u64, memory_hit: u64) -> IndexCounts {
    IndexCounts {
        memory_hit,
        storage_hit,
        extracted,
        waited: 0,
    }
}

/// The one requirement of `judged`, asserting it passed citing exactly one
/// original Page 2 of `slot` with a quote holding `marker`; returns that
/// citation.
///
/// # Panics
/// Panics when the requirement did not pass or cites otherwise.
fn cited_page(judged: &Value, slot: &str, marker: &str) -> Value {
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    let requirement = &judged["outcome"]["requirements"][0];
    assert_eq!(requirement["outcome"], "passed", "{judged}");
    assert!(
        requirement.get("rejected_citations").is_none(),
        "{requirement}"
    );
    let citations = requirement["citations"].as_array().expect("citations");
    assert_eq!(citations.len(), 1, "{requirement}");
    let citation = &citations[0];
    assert_eq!(citation["slot"], slot, "{citation}");
    assert_eq!(citation["locator"], json!({"page": 2}), "{citation}");
    let quote = citation["quote"].as_str().expect("an exact quote");
    assert!(quote.contains(marker), "{quote}");
    citation.clone()
}

/// The provider functions every hosted Agent request declares: tool
/// discovery and invocation, never a tool of its own.
const DECLARED: [&str; 3] = ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"];

/// Assert the judge in `requests` was declared exactly the discovery
/// functions and selected exactly `fs.read` and `fs.search`, never saw an
/// extraction tool or prepared sidecar, and that in its latest verification
/// the first tool turn's evidence search of `/inputs/policy.pdf` matched
/// exactly one passage, at original Page 2 of `slot` holding `marker`,
/// which its read then showed as the same unit; returns that passage's text.
///
/// # Panics
/// Panics when another function or tool is declared or selected, an
/// extraction tool or sidecar reaches the model, or the search matched
/// anything else.
fn evidence_turns(requests: &[Value], slot: &str, marker: &str) -> String {
    assert!(!requests.is_empty());
    for body in requests {
        let declared: Vec<&str> = body["tools"]
            .as_array()
            .expect("declared tools")
            .iter()
            .map(|tool| tool["function"]["name"].as_str().expect("function name"))
            .collect();
        assert_eq!(declared, DECLARED, "{body}");
        let text = body.to_string();
        for absent in ["fs.extract", "extracted/", "policy.json"] {
            assert!(!text.contains(absent), "{absent} reached the model: {text}");
        }
    }
    let last = requests.last().expect("a final request");
    let [catalog, searched, read] = tool_results(last)
        .try_into()
        .unwrap_or_else(|results| panic!("one catalog, search, and read: {results:?}"));
    let mut selected: Vec<&str> = catalog["tools"]
        .as_array()
        .expect("selected tools")
        .iter()
        .map(|tool| tool["tool"].as_str().expect("tool ID"))
        .collect();
    selected.sort_unstable();
    assert_eq!(selected, ["fs.read", "fs.search"], "{catalog}");
    let [matched] = searched["matches"].as_array().expect("matches").as_slice() else {
        panic!("exactly one matching passage: {searched}");
    };
    assert_eq!(matched["path"], "/inputs/policy.pdf", "{matched}");
    assert_eq!(
        matched["source"],
        json!({"slot": slot, "locator": {"page": 2}}),
        "{matched}"
    );
    let text = matched["text"].as_str().expect("passage text").to_owned();
    assert!(text.contains(marker) && text.contains(CLAUSE), "{text}");
    let shown: Vec<&Value> = read["units"]
        .as_array()
        .expect("units")
        .iter()
        .filter(|unit| unit["source"] == matched["source"])
        .collect();
    assert!(
        matches!(&shown[..], [unit] if unit["text"] == text.as_str()),
        "the read shows the matched passage as one unit: {read}"
    );
    text
}

/// A raw uploaded policy PDF is cited from one server extraction across
/// verifications, an already-uploaded Artifact holding the same bytes, and
/// a server restart.
///
/// Each verification's judge is declared only the discovery functions, and
/// the tools selected for it are exactly `fs.read` and `fs.search`: its
/// first tool turn searches `/inputs/policy.pdf`'s evidence view, whose one
/// match is the original Page 2 passage holding a fresh marker no prompt or
/// responder carries; it reads that page, and cites the unit at the match's
/// source by issued reference, quoting the matched passage; the
/// required-citation result names the slot, the original Page 2, and the
/// marker, under the File's slot or the Artifact's issued one. Snapshots taken as the
/// model is called separate the phases: the search builds the index once,
/// the read is then a memory hit, and so is each of the final answer's two
/// citation validations, the Agent's correction review and the engine's
/// classification of the accepted answer; a
/// second File verification and an Artifact mounting the same bytes extract
/// nothing. A restarted process over the same storage and tenant serves
/// the first lookup from storage, extracting nothing, and later ones from
/// memory; one extraction serves the whole lifecycle.
///
/// # Panics
/// Panics when a verification does not pass as cited, an extraction tool
/// or sidecar reaches the model, or any phase extracts, hits storage, or
/// hits memory other than as described.
#[tokio::test(flavor = "multi_thread")]
async fn a_raw_policy_pdf_is_cited_from_one_extraction_across_runs_and_a_restart() {
    let desk = Desk::start().await;
    let marker = format!("M{}", uuid::Uuid::now_v7().simple());
    let policy = policy_pdf(&[
        "Policy overview",
        &format!("{CLAUSE}: refunds within 30 days {marker}"),
    ]);
    desk.upload(&policy).await;

    let first = desk.verify(&desk.file_verifier, file_inputs(&policy)).await;
    let cited = cited_page(&first, "policy", &marker);
    assert_eq!(
        desk.take_turns(),
        [counts(0, 0, 0), counts(1, 0, 0), counts(1, 0, 1)],
        "the search builds the index, the read reuses it"
    );
    assert_eq!(
        desk.index().counts(),
        counts(1, 0, 3),
        "the review and the classification of the answer are memory hits"
    );
    let requests = desk.requests().await;
    let passage = evidence_turns(&requests, "policy", &marker);
    assert_eq!(
        cited["quote"],
        passage.as_str(),
        "the citation quotes the match"
    );
    let first_turn = &requests[0];
    assert!(
        !first_turn.to_string().contains(&marker),
        "the marker is in no prompt"
    );

    let second = desk.verify(&desk.file_verifier, file_inputs(&policy)).await;
    assert_eq!(cited_page(&second, "policy", &marker), cited);
    evidence_turns(&desk.requests().await, "policy", &marker);
    assert_eq!(desk.take_turns().len(), 3);
    assert_eq!(desk.index().counts(), counts(1, 0, 7));

    // An Artifact registered before any verification mounts the same bytes.
    let artifact = register_artifact(&desk, &policy).await;
    let artifact_verifier = desk
        .server
        .verification_fixture()
        .await
        .expect("verification fixture provisions")
        .verifier(
            "ci-artifact-policy",
            &cited_policy(
                json!({"claim": {"type": "json"}}),
                json!({"artifact": {"card": artifact, "path": "policy.pdf"}}),
            ),
        )
        .await
        .expect("the Artifact Verifier registers");
    let judged = desk
        .verify(
            &artifact_verifier,
            json!({"claim": {"kind": "json", "value": "a refund"}}),
        )
        .await;
    // The Artifact file is evidence the check reached beyond its slots, so
    // it is cited under the slot its issued references name.
    let attached = cited_page(&judged, "attachment_0", &marker);
    assert_eq!(attached["quote"], cited["quote"], "{attached}");
    assert_eq!(
        evidence_turns(&desk.requests().await, "attachment_0", &marker),
        passage
    );
    desk.take_turns();
    assert_eq!(
        desk.index().counts(),
        counts(1, 0, 11),
        "equal bytes acquired as an Artifact reuse the File's entry"
    );

    let desk = desk.restart().await;
    assert_eq!(desk.index().counts(), IndexCounts::default());
    let restarted = desk.verify(&desk.file_verifier, file_inputs(&policy)).await;
    assert_eq!(cited_page(&restarted, "policy", &marker), cited);
    assert_eq!(
        desk.take_turns(),
        [counts(0, 0, 0), counts(0, 1, 0), counts(0, 1, 1)],
        "the new process reads the index from storage once, then from memory"
    );
    assert_eq!(desk.index().counts(), counts(0, 1, 3));
    evidence_turns(&desk.requests().await, "policy", &marker);
}

/// The text of a protected field beside the selected value of a JSON input.
const PROTECTED: &str = "PROTECTED-SIBLING-c41e7";

/// The selected value's clause, the passage the record judge cites.
const PUBLIC_CLAUSE: &str = "Refund clause: refunds within 30 days";

/// Whether `body` carries the server's citation correction turn.
fn corrected(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with("Some citations"))
        })
}

/// The record judge's reply to `request`. Its first tool turn searches the
/// mounted selection's evidence view for [`PROTECTED`] and reads the mounted
/// file's plain lines; its second reads the evidence view; it then cites
/// the [`PUBLIC_CLAUSE`] unit by its issued reference, and once more with
/// [`PROTECTED`] as the quote, dropping that one when corrected.
fn record_judge(request: &Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let results = tool_results(&body);
    match results.as_slice() {
        [] => tool_calls(&[
            invoke(
                "fs.search",
                &json!({"query": PROTECTED, "path": "/inputs/record.json", "view": "evidence"}),
            ),
            invoke("fs.read", &json!({"path": "/inputs/record.json"})),
        ]),
        [_, _] => tool_call(
            "fs.read",
            &json!({"path": "/inputs/record.json", "view": "evidence"}),
        ),
        [_, _, read, ..] => {
            let reference = read["units"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|unit| unit["text"] == PUBLIC_CLAUSE)
                .map_or(Value::Null, |unit| unit["reference"].clone());
            let mut citations = vec![json!({"reference": reference, "quote": PUBLIC_CLAUSE})];
            if !corrected(&body) {
                citations.push(json!({"reference": reference, "quote": PROTECTED}));
            }
            let verdict = json!({"outcome": "passed", "reason": "the clause permits it", "citations": citations});
            completion(json!({"role": "assistant", "content": verdict.to_string()}))
        }
        [_] => completion(json!({"role": "assistant", "content": "unexpected turn"})),
    }
}

/// A workspace mounting one selected value of a JSON input confines its
/// Agent to that value through evidence access and citation validation.
///
/// The `record` input holds a `public` object beside a protected `secret`
/// field; the Verifier mounts only `inputs.record.public` at
/// `/inputs/record.json`, staged by the engine's own selection. The judge's
/// evidence search for the protected text matches nothing, the mounted
/// file's plain lines and its evidence view show only the selected value,
/// every unit cites the `record` slot under `/public`, and no tool result
/// carries the protected text. Citing the shown clause unit with the
/// protected text as its quote is refused in the correction turn, which
/// repeats no quote; the accepted answer cites the clause at its original
/// `/public/clause` pointer.
///
/// # Panics
/// Panics when the protected field reaches a tool result or the correction,
/// a unit cites outside the selection, or the citations differ.
#[tokio::test(flavor = "multi_thread")]
async fn a_selected_json_mount_confines_evidence_and_citations_to_the_selection() {
    let desk = Desk::start_with(record_judge).await;
    let verifier = desk
        .server
        .verification_fixture()
        .await
        .expect("verification fixture provisions")
        .verifier(
            "ci-selected-record",
            &json!({
                "inputs": {"record": {"type": "json"}, "claim": {"type": "json"}},
                "requirements": [{
                    "id": "record-permits",
                    "statement": "The record permits the claim.",
                    "check": {
                        "kind": "agent",
                        "agent": judge_agent(),
                        "inputs": {"claim": "inputs.claim"},
                        "workspace": {"/inputs/record.json": "inputs.record.public"},
                        "citations_required": true,
                    },
                }],
            }),
        )
        .await
        .expect("the selected-record Verifier registers");
    let judged = desk
        .verify(
            &verifier,
            json!({
                "record": {"kind": "json", "value": {
                    "public": {"clause": PUBLIC_CLAUSE, "window_days": 30},
                    "secret": PROTECTED,
                }},
                "claim": {"kind": "json", "value": "a refund"},
            }),
        )
        .await;
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    let requirement = &judged["outcome"]["requirements"][0];
    assert_eq!(
        requirement["citations"],
        json!([{"slot": "record", "locator": {"json_pointer": "/public/clause"}, "quote": PUBLIC_CLAUSE}]),
        "{requirement}"
    );
    assert!(
        requirement.get("rejected_citations").is_none(),
        "{requirement}"
    );

    let requests = desk.requests().await;
    for body in &requests {
        for result in tool_results(body) {
            assert!(
                !result.to_string().contains(PROTECTED) && !result.to_string().contains("secret"),
                "a tool result reveals the protected sibling: {result}"
            );
        }
    }
    let last = requests.last().expect("a final request");
    let [searched, plain, evidence] = tool_results(last)
        .try_into()
        .unwrap_or_else(|results| panic!("one search and two reads: {results:?}"));
    assert_eq!(searched["matches"], json!([]), "{searched}");
    let plain: String = plain["units"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|line| line["text"].as_str().expect("line text"))
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&plain).expect("the mounted file is JSON"),
        json!({"clause": PUBLIC_CLAUSE, "window_days": 30}),
        "the mounted file holds exactly the selected value"
    );
    let shown: BTreeMap<&str, &str> = evidence["units"]
        .as_array()
        .expect("units")
        .iter()
        .map(|unit| {
            assert_eq!(unit["source"]["slot"], "record", "{unit}");
            (
                unit["source"]["locator"]["json_pointer"]
                    .as_str()
                    .expect("pointer"),
                unit["text"].as_str().expect("text"),
            )
        })
        .collect();
    assert_eq!(
        shown,
        BTreeMap::from([
            ("/public/clause", PUBLIC_CLAUSE),
            ("/public/window_days", "30")
        ])
    );
    let corrections: Vec<&str> = last["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .filter(|content| content.starts_with("Some citations"))
        .collect();
    let [correction] = corrections.as_slice() else {
        panic!("one correction turn: {corrections:?}");
    };
    assert!(
        correction.contains("citations[1]") && !correction.contains("citations[0]"),
        "{correction}"
    );
    assert!(
        correction.contains("is not at the cited location") && !correction.contains(PROTECTED),
        "{correction}"
    );
}

/// Register Artifact `ci-policy` 1.0.0 holding `policy` as `policy.pdf`
/// through the Rust client, returning its exact reference as JSON.
///
/// # Panics
/// Panics when the load or registration fails.
async fn register_artifact(desk: &Desk, policy: &[u8]) -> Value {
    let temp = tempfile::tempdir().expect("loader workspace creates");
    std::fs::write(temp.path().join("policy.pdf"), policy).expect("policy writes");
    let card = temp.path().join("policy.yaml");
    std::fs::write(
        &card,
        "apiVersion: wyrd/v1\nkind: Artifact\nmetadata:\n  name: ci-policy\n  version: 1.0.0\nartifacts:\n  - relative_path: policy.pdf\n    content_type: application/pdf\nspec:\n  artifact_kind: dataset\n",
    )
    .expect("card writes");
    let input = build_declaration_input(load(&card).expect("loader tree builds"))
        .expect("registration input builds");
    let cards = Cards::connect_with(&client(
        desk.server.base_url().expect("bound server has a base URL"),
        &desk.jwt,
    ))
    .await
    .expect("handle connects");
    let root = Box::pin(cards.declare(&input))
        .await
        .expect("the Artifact registers")
        .root;
    serde_json::to_value(root).expect("reference serializes")
}

/// An in-process server over local storage rooted where the test can see
/// it, whose data plane runs through a probe that records every put and
/// fails or holds an armed one, and an editor uploading Files through the
/// public routes.
struct Files {
    /// The server; dropping it stops the server.
    server: WyrdTestServer,
    /// The editor's access token.
    jwt: String,
    /// The storage root, kept alive for the server.
    root: tempfile::TempDir,
    /// The server storage's data plane.
    probe: Arc<ObjectReadProbe>,
}

impl Files {
    /// Start the server over fresh local storage behind the probe.
    ///
    /// # Panics
    /// Panics when storage, the server, or bootstrap fails.
    async fn start() -> Self {
        let root = tempfile::tempdir().expect("storage root");
        let settings = StorageSettings {
            backend: BackendConfig::Local {
                root: root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 64 * 1024 * 1024,
        };
        let local = wyrd_storage::factory::build_signer(&settings.backend)
            .await
            .expect("local signer")
            .objects()
            .expect("local store");
        let probe = ObjectReadProbe::new(local);
        let storage = StorageHandle::from_settings_with_store(settings, Arc::clone(&probe) as _)
            .await
            .expect("probed storage");
        let server = WyrdTestServer::builder()
            .with_storage_handle(storage)
            .start_in_process()
            .await
            .expect("test server starts");
        let Bootstrap::User { jwt, .. } = server
            .bootstrap_user("citation-index-writer", &["editor"])
            .await
            .expect("writer bootstraps")
        else {
            panic!("user bootstrap returned a non-user principal");
        };
        Self {
            server,
            jwt,
            root,
            probe,
        }
    }

    /// Upload `bytes` as a File and return its declaration as `format`.
    async fn put(&self, bytes: &[u8], format: MediaFormat) -> InputDeclaration {
        upload_file(&self.server, &self.jwt, bytes).await;
        file(bytes, format)
    }

    /// An evidence reader of `tenant` under `limits` indexing through
    /// `index`, with `slots` admitted as its pinned evidence.
    ///
    /// # Panics
    /// Panics when admission fails.
    async fn reader(
        &self,
        tenant: DataTenantId,
        limits: HostedLimits,
        index: &Arc<CitationIndex>,
        slots: &Arc<BTreeMap<SlotName, InputDeclaration>>,
    ) -> Arc<TenantEvidence> {
        let evidence = Arc::new(TenantEvidence::new(
            self.server.state().clone(),
            user(tenant, []),
            limits,
            ByteLedger::new(u64::MAX),
            Arc::clone(index),
        ));
        evidence
            .admit(&BTreeMap::new(), slots)
            .await
            .expect("the slots are admitted");
        evidence
    }

    /// The index objects stored under `tenant`.
    ///
    /// # Panics
    /// Panics when storage cannot be listed.
    async fn index_objects(&self, tenant: DataTenantId) -> Vec<String> {
        let prefix = ValidatedPath {
            full: format!("{tenant}/citation-index"),
            data_tenant_id: tenant,
            card_uid: String::new(),
            relative_path: "citation-index".to_owned(),
        };
        self.server
            .state()
            .storage
            .list_objects(&prefix)
            .await
            .expect("storage lists")
    }

    /// The index writes attempted under `tenant`, failed ones included.
    fn index_puts(&self, tenant: DataTenantId) -> usize {
        self.probe.puts_under(&index_prefix(tenant))
    }
}

/// The storage prefix of `tenant`'s index objects.
fn index_prefix(tenant: DataTenantId) -> String {
    format!("{tenant}/citation-index/")
}

/// The File declaration of `bytes` read as `format`.
fn file(bytes: &[u8], format: MediaFormat) -> InputDeclaration {
    InputDeclaration::File {
        sha256: Sha256Hex::digest(bytes),
        size_bytes: bytes.len() as u64,
        format,
        filename: None,
    }
}

/// `name` as a slot.
///
/// # Panics
/// Panics when `name` is not a valid slot name.
fn slot(name: &str) -> SlotName {
    SlotName::new(name).expect("slot")
}

/// A citation of `slot` at `locator` quoting `quote`.
fn cite(name: &str, locator: Option<Locator>, quote: Option<&str>) -> Citation {
    Citation {
        slot: slot(name),
        locator,
        quote: quote.map(str::to_owned),
    }
}

/// Run `work` on the blocking pool, as hosted tools run, returning its
/// result.
///
/// # Panics
/// Panics when `work` panics.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .expect("the blocking work joins")
}

/// The sum of every `wyrd_storage_operations_total` sample for `operation`
/// in `rendered`.
fn operations(rendered: &str, operation: &str) -> u64 {
    samples(
        rendered,
        "wyrd_storage_operations_total",
        &format!("operation=\"{operation}\""),
    )
}

/// The sum of every sample of counter `name` whose labels hold `label` in
/// `rendered`.
fn samples(rendered: &str, name: &str, label: &str) -> u64 {
    rendered
        .lines()
        .filter(|line| {
            line.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('{') || rest.starts_with(' '))
                && line.contains(label)
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
        .sum()
}

/// The span every measured index access runs inside.
const BUDGET: &str = "citation_index_budget";

/// What one measured access cost.
#[derive(Debug, PartialEq, Eq)]
struct Cost {
    /// Index lookups by outcome.
    counts: IndexCounts,
    /// Storage GETs, source and index together.
    gets: u64,
    /// Storage PUTs.
    puts: u64,
    /// SQL statements run anywhere inside the access.
    statements: usize,
    /// SQL statements run inside an index lookup.
    indexing_statements: usize,
    /// Bifrost read decisions the access made.
    bifrost_reads: i64,
    /// Public HTTP requests the server served during the access.
    http: u64,
}

/// The cost of `access`, measured by the process statement `capture`,
/// storage operation `metrics`, Bifrost read decisions, and `index`.
///
/// # Panics
/// Panics when Bifrost read decisions cannot be counted.
async fn measured<T>(
    server: &WyrdTestServer,
    capture: &StatementCapture,
    metrics: &metrics_exporter_prometheus::PrometheusHandle,
    index: &CitationIndex,
    access: impl std::future::Future<Output = T>,
) -> (T, Cost) {
    let reads = server
        .bifrost_read_decision_count()
        .await
        .expect("read decisions count");
    let before = (index.counts(), metrics.render());
    capture.take();
    let value = access.instrument(tracing::info_span!(BUDGET)).await;
    let statements = capture.take();
    let after = (index.counts(), metrics.render());
    let bifrost_reads = server
        .bifrost_read_decision_count()
        .await
        .expect("read decisions count")
        - reads;
    let cost = Cost {
        counts: IndexCounts {
            extracted: after.0.extracted - before.0.extracted,
            storage_hit: after.0.storage_hit - before.0.storage_hit,
            memory_hit: after.0.memory_hit - before.0.memory_hit,
            waited: after.0.waited - before.0.waited,
        },
        gets: operations(&after.1, "get") - operations(&before.1, "get"),
        puts: operations(&after.1, "put") - operations(&before.1, "put"),
        statements: statements.len(),
        indexing_statements: statements
            .iter()
            .filter(|(span, _)| span.starts_with("verification.citation_index"))
            .count(),
        bifrost_reads,
        http: samples(&after.1, "wyrd_http_requests_total", "")
            - samples(&before.1, "wyrd_http_requests_total", ""),
    };
    (value, cost)
}

/// Index work is per document, never per unit, match, or citation, and
/// adds no SQL, Bifrost, or public HTTP work to source acquisition.
///
/// For a text File of 1 line and one of 50, each cited on every line with
/// its exact quote, source acquisition is measured on its own first, as a
/// reader's plain verified read of the File, and is equal at both sizes.
/// Each validation then costs exactly that plus the index: a cold one makes
/// one lookup that extracts, exactly one index GET (the memory miss) and
/// one index PUT (the cold build); a later reader's is one memory hit with
/// no index storage work at all. No statement runs inside an index lookup,
/// and no validation adds a statement, a Bifrost read, or a public HTTP
/// request beyond its source read. A workspace evidence search over all 50
/// lines is one memory hit with no storage, SQL, Bifrost, or HTTP work.
/// Even with index retention disabled, 50 aliases need one source GET per
/// execution and one index GET per validation.
///
/// # Panics
/// Panics when a cost grows with the units or citations, or indexing runs
/// a statement or another storage operation.
#[tokio::test(flavor = "multi_thread")]
async fn index_work_is_per_document_at_one_and_fifty_citations() {
    let capture = StatementCapture::installed(&[BUDGET, "verification.citation_index"]);
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .expect("process-local Prometheus recorder");
    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let mut sources = Vec::new();
    let mut large = None;
    for size in [1_u32, 50] {
        let lines: Vec<String> = (1..=size)
            .map(|line| format!("rule {line} of {size}"))
            .collect();
        let bytes = lines.join("\n").into_bytes();
        let declaration = files.put(&bytes, MediaFormat::Text).await;
        let slots = Arc::new(BTreeMap::from([(slot("policy"), declaration.clone())]));
        let citations: Vec<Citation> = (1..=size)
            .zip(&lines)
            .map(|(line, text)| {
                cite(
                    "policy",
                    Some(Locator::Lines {
                        start: line,
                        end: line,
                    }),
                    Some(text),
                )
            })
            .collect();
        let cited: Vec<&Citation> = citations.iter().collect();

        let reader = files
            .reader(tenant, HostedLimits::default(), &index, &slots)
            .await;
        let (read, source) = Box::pin(measured(
            &files.server,
            capture,
            &metrics,
            &index,
            reader.read(&declaration),
        ))
        .await;
        assert_eq!(read.expect("the File reads").0.bytes, bytes);
        assert_eq!(source.counts, IndexCounts::default(), "{size}: no lookup");
        assert_eq!(source.http, 0, "{size}: the read is in process");

        let mut phases = Vec::new();
        for _ in ["cold", "warm"] {
            let evidence = files
                .reader(tenant, HostedLimits::default(), &index, &slots)
                .await;
            let (reasons, cost) = measured(
                &files.server,
                capture,
                &metrics,
                &index,
                evidence.validate(&cited),
            )
            .await;
            assert_eq!(
                reasons.expect("classified"),
                vec![None; citations.len()],
                "every exact line quote is accepted"
            );
            phases.push(cost);
        }
        let [cold, warm] = <[Cost; 2]>::try_from(phases).expect("two phases");
        let beyond = |counts, gets, puts| Cost {
            counts,
            gets: source.gets + gets,
            puts: source.puts + puts,
            statements: source.statements,
            indexing_statements: 0,
            bifrost_reads: source.bifrost_reads,
            http: 0,
        };
        assert_eq!(
            cold,
            beyond(counts(1, 0, 0), 1, 1),
            "{size}: one extracting lookup, one index GET and one index PUT beyond the source read"
        );
        assert_eq!(
            warm,
            beyond(counts(0, 0, 1), 0, 0),
            "{size}: one memory hit and no index work beyond the source read"
        );
        sources.push(source);
        large = Some(slots);
    }
    let [small_source, large_source] = <[Cost; 2]>::try_from(sources).expect("two sizes");
    assert_eq!(
        small_source, large_source,
        "source work does not grow with units"
    );
    let large = large.expect("50 units");

    let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 20, 8 << 20);
    let memory = process.memory();
    let evidence = TenantEvidence::new(
        files.server.state().clone(),
        user(tenant, []),
        HostedLimits::default(),
        memory.clone(),
        Arc::clone(&index),
    );
    evidence
        .admit(&BTreeMap::new(), &large)
        .await
        .expect("admitted");
    let mounts = BTreeMap::from([(
        "/inputs/policy.txt".to_owned(),
        CallInput {
            value: CallValue::Evidence(large[&slot("policy")].clone()),
            sources: BTreeSet::from([slot("policy")]),
        },
    )]);
    let pool = Workspaces::new(HostedLimits::default(), &process, std::env::temp_dir());
    let pressure = memory
        .try_charge(memory.available())
        .expect("exhaust memory");
    assert!(
        matches!(
            pool.open(&mounts, &evidence).await,
            Err(BlockError::Busy { .. })
        ),
        "a cold download still needs chunk memory"
    );
    drop(pressure);
    assert_eq!(memory.used(), 0, "refusal retained no bytes");
    let ((first, second), staging) =
        Box::pin(measured(&files.server, capture, &metrics, &index, async {
            tokio::join!(pool.open(&mounts, &evidence), pool.open(&mounts, &evidence))
        }))
        .await;
    let workspace = Arc::new(first.expect("the workspace opens"));
    drop(second.expect("the concurrent workspace opens"));
    assert_eq!(
        staging.gets, 1,
        "concurrent mounts share the source download"
    );
    assert_eq!(staging.counts, IndexCounts::default(), "mounts are lazy");
    let original =
        std::fs::read(workspace.inputs_dir().join("policy.txt")).expect("staged original");
    assert_eq!(memory.used(), original.len() as u64);
    let pressure = memory
        .try_charge(memory.available())
        .expect("leave only the cached bytes");
    let ((left, right), reuse) =
        Box::pin(measured(&files.server, capture, &metrics, &index, async {
            tokio::join!(pool.open(&mounts, &evidence), pool.open(&mounts, &evidence))
        }))
        .await;
    assert_eq!(reuse.gets, 0, "cached mounts need no download");
    for mounted in [left, right] {
        let mounted = mounted.expect("cached staging needs no new body buffer");
        assert_eq!(
            std::fs::read(mounted.inputs_dir().join("policy.txt")).expect("cached file"),
            original
        );
    }
    drop(pressure);
    assert_eq!(memory.used(), original.len() as u64, "one shared source");
    let reader = workspace.reader().await;
    drop(workspace);
    let (found, cost) = measured(
        &files.server,
        capture,
        &metrics,
        &index,
        blocking(move || {
            reader.search(
                &Search {
                    query: "rule".to_owned(),
                    path: Some("/inputs/policy.txt".to_owned()),
                    view: View::Evidence,
                    ..Search::default()
                },
                &EvidenceReferences::new(),
            )
        }),
    )
    .await;
    let found = found.expect("the evidence view searches");
    assert!(
        !found["matches"].as_array().expect("matches").is_empty(),
        "{found}"
    );
    assert_eq!(
        cost,
        Cost {
            counts: counts(0, 0, 1),
            gets: 0,
            puts: 0,
            statements: 0,
            indexing_statements: 0,
            bifrost_reads: 0,
            http: 0,
        },
        "a search over every unit is one memory hit"
    );

    let quote = cite(
        "policy",
        Some(Locator::Lines { start: 1, end: 1 }),
        Some("rule 1 of 50"),
    );
    let (classified, validation) = measured(
        &files.server,
        capture,
        &metrics,
        &index,
        evidence.validate(&[&quote]),
    )
    .await;
    assert_eq!(
        classified.expect("validated after workspace closed"),
        [None]
    );
    assert_eq!(
        validation, cost,
        "validation reuses the staged source and index"
    );

    drop(evidence);
    assert_eq!(memory.used(), 0, "last source owner released its charge");

    Box::pin(search_mount_costs(&files, capture, &metrics)).await;
    Box::pin(alias_costs(&files, capture, &metrics)).await;
}

/// Search distinct mounts of one File without process retention. Each
/// path must issue its own reference even when the lookup is shared.
///
/// # Panics
/// Panics if a search exceeds the per-document budget, skips a mount,
/// changes result order or mixes sources or extractor profiles.
async fn search_mount_costs(
    files: &Files,
    capture: &StatementCapture,
    metrics: &metrics_exporter_prometheus::PrometheusHandle,
) {
    let tenant = files.server.data_tenant_id();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), 0));
    for size in [1_usize, 50] {
        let bytes = json!({"rule": format!("refund {size}")}).to_string();
        let declaration = files.put(bytes.as_bytes(), MediaFormat::Json).await;
        let mut slots = BTreeMap::new();
        let mut mounts = BTreeMap::new();
        let mut mount = |name: &str, path: String, input: InputDeclaration| {
            slots.insert(slot(name), input.clone());
            mounts.insert(
                path,
                CallInput {
                    value: CallValue::Evidence(input),
                    sources: BTreeSet::from([slot(name)]),
                },
            );
        };
        for i in 0..size {
            mount(
                &format!("policy_{i}"),
                format!("/inputs/docs/{i:02}.json"),
                declaration.clone(),
            );
        }
        mount(
            "text",
            "/inputs/source.txt".to_owned(),
            file(bytes.as_bytes(), MediaFormat::Text),
        );
        let slots = Arc::new(slots);
        let evidence = files
            .reader(tenant, HostedLimits::default(), &index, &slots)
            .await;
        let workspace = Arc::new(
            workspaces(HostedLimits::default())
                .open(&mounts, &evidence)
                .await
                .expect("mounted"),
        );
        for (directory, expected, gets, puts) in [
            ("/inputs/docs", counts(1, 0, 0), 1, 1),
            ("/inputs/docs", counts(0, 1, 0), 1, 0),
            ("/inputs", counts(1, 1, 0), 2, 1),
        ] {
            let reader = workspace.reader().await;
            let ((result, references), cost) = measured(
                &files.server,
                capture,
                metrics,
                &index,
                blocking(move || {
                    let references = EvidenceReferences::new();
                    let result = reader.search(
                        &Search {
                            query: "refund".to_owned(),
                            path: Some(directory.to_owned()),
                            view: View::Evidence,
                            ..Search::default()
                        },
                        &references,
                    );
                    (result, references)
                }),
            )
            .await;
            let result = result.expect("evidence search succeeds");
            assert_eq!(result["truncated"], false);
            let hits = result["matches"].as_array().expect("matches");
            assert_eq!(hits.len(), size + usize::from(directory == "/inputs"));
            for (i, hit) in hits.iter().enumerate() {
                let (path, source) = if i == size {
                    (
                        "/inputs/source.txt".to_owned(),
                        cite("text", Some(Locator::Lines { start: 1, end: 1 }), None),
                    )
                } else {
                    (
                        format!("/inputs/docs/{i:02}.json"),
                        cite(
                            &format!("policy_{i}"),
                            Some(Locator::JsonPointer("/rule".to_owned())),
                            None,
                        ),
                    )
                };
                assert_eq!(hit["path"], path);
                assert_eq!(hit["source"], json!(source));
                assert_eq!(
                    references.resolve(hit["reference"].as_str().expect("reference")),
                    Some(source)
                );
            }
            assert_eq!(
                cost,
                Cost {
                    counts: expected,
                    gets,
                    puts,
                    statements: 0,
                    indexing_statements: 0,
                    bifrost_reads: 0,
                    http: 0,
                },
                "{size} mounts in {directory}"
            );
        }
    }
}

/// Measure cold and reloaded validation of one and fifty aliases of a
/// single File. Each slot must pass its own source checks before sharing
/// index work, even when the process cannot retain the output.
///
/// # Panics
/// Panics if work grows beyond one source read per execution and one index
/// lookup, or if sharing widens access or mixes extractor profiles.
async fn alias_costs(
    files: &Files,
    capture: &StatementCapture,
    metrics: &metrics_exporter_prometheus::PrometheusHandle,
) {
    let tenant = files.server.data_tenant_id();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), 0));
    for size in [1_u32, 50] {
        let bytes = json!({"days": size}).to_string();
        let declaration = files.put(bytes.as_bytes(), MediaFormat::Json).await;
        let days = size.to_string();
        let pointer = || Some(Locator::JsonPointer("/days".to_owned()));
        let citations: Vec<_> = (0..size)
            .map(|i| cite(&format!("policy_{i}"), pointer(), Some(&days)))
            .collect();
        let mut slots: BTreeMap<_, _> = citations
            .iter()
            .map(|citation| (citation.slot.clone(), declaration.clone()))
            .collect();
        slots.insert(slot("text"), file(bytes.as_bytes(), MediaFormat::Text));
        slots.insert(slot("pdf"), file(bytes.as_bytes(), MediaFormat::Pdf));
        let slots = Arc::new(slots);
        let evidence = files
            .reader(tenant, HostedLimits::default(), &index, &slots)
            .await;
        let cited: Vec<_> = citations.iter().collect();
        for (expected, gets, puts) in [(counts(1, 0, 0), 2, 1), (counts(0, 1, 0), 1, 0)] {
            let (reasons, cost) = measured(
                &files.server,
                capture,
                metrics,
                &index,
                evidence.validate(&cited),
            )
            .await;
            assert_eq!(reasons.expect("classified"), vec![None; cited.len()]);
            assert_eq!(
                cost,
                Cost {
                    counts: expected,
                    gets,
                    puts,
                    statements: 0,
                    indexing_statements: 0,
                    bifrost_reads: 0,
                    http: 0,
                },
                "{size} aliases share one verified source across validations"
            );
        }

        // The same bytes are also valid text, but text has no JSON
        // pointers. A bogus PDF declaration fails the source check, and
        // a precise citation of an unpinned slot gains no access.
        let mixed = [
            cited[0],
            &cite("text", pointer(), Some(&days)),
            &cite(
                "text",
                Some(Locator::Lines { start: 1, end: 1 }),
                Some(&bytes),
            ),
            &cite("pdf", pointer(), Some(&days)),
            &cite("unpinned", pointer(), Some(&days)),
        ];
        let (reasons, cost) = measured(
            &files.server,
            capture,
            metrics,
            &index,
            evidence.validate(&mixed),
        )
        .await;
        let reasons = reasons.expect("classified by each slot's own format");
        assert!(
            matches!(&reasons[..], [None, Some(text), None, Some(pdf), Some(unpinned)]
                if text.contains("slot text has no location")
                    && pdf.contains("slot pdf has no location")
                    && unpinned.contains("slot unpinned is not pinned")),
            "{reasons:?}"
        );
        assert_eq!(
            cost,
            Cost {
                counts: counts(1, 1, 0),
                gets: 2,
                puts: 1,
                statements: 0,
                indexing_statements: 0,
                bifrost_reads: 0,
                http: 0,
            },
            "only JSON and text read their indexes, neither downloads the source again"
        );
    }
}

/// The canonical tree fits even under pressure, but the original JSON
/// pointer to each leaf includes the same long ancestor. Both a memory hit
/// and a stored reload must admit this additional working set. Refusal is
/// Busy, releases temporary charges and leaves the citation valid on retry.
///
/// # Panics
/// Panics when projection escapes the ledger, rejects the quote, leaks
/// memory, or rebuilds an already published document.
#[tokio::test(flavor = "multi_thread")]
async fn expanded_json_locations_are_busy_until_process_memory_recovers() {
    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let key = "k".repeat(1024);
    let bytes = json!({(key.clone()): vec![7; 512]}).to_string();
    let slots = Arc::new(BTreeMap::from([(
        slot("record"),
        files.put(bytes.as_bytes(), MediaFormat::Json).await,
    )]));
    let quoted = cite(
        "record",
        Some(Locator::JsonPointer(format!("/{key}/511"))),
        Some("7"),
    );
    let memory = ByteLedger::new(2 << 20);
    for retain in [true, false] {
        let index = Arc::new(CitationIndex::new(
            memory.clone(),
            if retain { memory.limit() } else { 0 },
        ));
        let evidence = TenantEvidence::new(
            files.server.state().clone(),
            user(tenant, []),
            HostedLimits::default(),
            memory.clone(),
            Arc::clone(&index),
        );
        evidence
            .admit(&BTreeMap::new(), &slots)
            .await
            .expect("admitted");
        if retain {
            assert_eq!(evidence.validate(&[&quoted]).await.expect("built"), [None]);
            assert_eq!(index.counts(), counts(1, 0, 0));
        }
        let retained = memory.used();
        assert_eq!(retained > 0, retain);
        // The pointers alone require over 512 KiB. Leave 128 KiB, enough
        // for the File, the stored body and its 512-element JSON array.
        let pressure = memory
            .try_charge(memory.available() - (128 << 10))
            .expect("pressure");
        let source = bytes.len() as u64;
        let newly_cached = if retain { 0 } else { source };
        let before = memory.used();
        let busy = evidence.validate(&[&quoted]).await;
        assert!(matches!(busy, Err(BlockError::Busy { .. })), "{busy:?}");
        assert_eq!(
            index.counts(),
            if retain {
                counts(1, 0, 1)
            } else {
                counts(0, 1, 0)
            }
        );
        assert_eq!(
            memory.used(),
            before + newly_cached,
            "only verified bytes survive a busy projection"
        );
        drop(pressure);
        assert_eq!(evidence.validate(&[&quoted]).await.expect("retry"), [None]);
        assert_eq!(
            index.counts(),
            if retain {
                counts(1, 0, 2)
            } else {
                counts(0, 2, 0)
            }
        );
        assert_eq!(
            memory.used(),
            retained + newly_cached,
            "retry shares the source"
        );
        drop(evidence);
        assert_eq!(
            memory.used(),
            retained + newly_cached - source,
            "execution releases the source and leaves only the index"
        );
    }
    assert_eq!(
        memory.used(),
        0,
        "the last reader and index released everything"
    );
    assert_eq!(files.index_puts(tenant), 1);
}

/// Whether `viewed` is the busy host stop a starved evidence view returns.
fn is_busy(viewed: &Result<(), skald_tool::ToolError>) -> bool {
    matches!(
        viewed,
        Err(skald_tool::ToolError::Invocation { cause: Some(cause), .. })
            if matches!(cause.downcast_ref::<BlockError>(), Some(BlockError::Busy { .. }))
    )
}

/// Index infrastructure failures stay infrastructure: an index write that
/// fails after a genuine miss or a read that fails now is retryable and
/// memory held elsewhere is busy, at the validator and the evidence view
/// alike, never a rejected citation; nothing partial is published, and the
/// same reader and index succeed once storage recovers or the memory
/// pressure is released. An output over the retention budget is still
/// served, from storage, and a lowered page limit still refuses a document
/// whose roomier extraction is already stored.
///
/// # Panics
/// Panics when a failure is classified as a citation rejection, leaves an
/// index object, or blocks recovery, or a limit is bypassed.
#[tokio::test(flavor = "multi_thread")]
async fn index_failures_are_retryable_and_never_reject_a_citation() {
    use std::os::unix::fs::PermissionsExt as _;

    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let marker = format!("M{}", uuid::Uuid::now_v7().simple());
    let pdf = policy_pdf(&["Overview", &format!("{CLAUSE} {marker}")]);
    let slots = Arc::new(BTreeMap::from([(
        slot("policy"),
        files.put(&pdf, MediaFormat::Pdf).await,
    )]));
    let quoted = cite("policy", Some(Locator::Page(2)), Some(&marker));
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));

    // The miss reaches its index write, which the backend refuses.
    files.probe.arm_put(&index_prefix(tenant), PutFault::Fail);
    let evidence = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await;
    let failed = evidence.validate(&[&quoted]).await;
    assert!(
        matches!(failed, Err(BlockError::Retryable { .. })),
        "{failed:?}"
    );
    assert_eq!(files.index_puts(tenant), 1, "the failed write ran");
    assert_eq!(index.counts(), IndexCounts::default());
    assert_eq!(files.index_objects(tenant).await, Vec::<String>::new());
    assert_eq!(
        evidence.validate(&[&quoted]).await.expect("classified"),
        [None],
        "the same reader recovers"
    );
    assert_eq!(index.counts(), counts(1, 0, 0));
    let stored = files.index_objects(tenant).await;
    assert_eq!(stored.len(), 1, "{stored:?}");

    // An unreadable object fails a new process's read.
    let object = files.root.path().join(&stored[0]);
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let restarted = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let unreadable = files
        .reader(tenant, HostedLimits::default(), &restarted, &slots)
        .await
        .validate(&[&quoted])
        .await;
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    assert!(
        matches!(unreadable, Err(BlockError::Retryable { .. })),
        "{unreadable:?}"
    );
    assert_eq!(restarted.counts(), IndexCounts::default());

    // Process memory held elsewhere leaves no room for the index: both
    // consumers are busy, until the pressure is released.
    let memory = ByteLedger::new(u64::MAX);
    let pressured = Arc::new(CitationIndex::new(memory.clone(), u64::MAX));
    let pressure = memory.try_charge(u64::MAX).expect("all process memory");
    let evidence = files
        .reader(tenant, HostedLimits::default(), &pressured, &slots)
        .await;
    let busy = evidence.validate(&[&quoted]).await;
    assert!(matches!(busy, Err(BlockError::Busy { .. })), "{busy:?}");
    let workspace = Arc::new(
        workspaces(HostedLimits::default())
            .open(&mounted_policy(&slots), &evidence)
            .await
            .expect("the workspace opens"),
    );
    let view = |workspace: Arc<Workspace>| async move {
        let reader = workspace.reader().await;
        blocking(move || {
            reader
                .read_evidence("/inputs/policy.pdf", 0, &EvidenceReferences::new())
                .map(|_| ())
        })
        .await
    };
    let viewed = view(Arc::clone(&workspace)).await;
    assert!(
        is_busy(&viewed),
        "a starved evidence view is busy: {viewed:?}"
    );
    assert_eq!(pressured.counts(), IndexCounts::default());
    assert_eq!(files.index_objects(tenant).await, stored, "nothing new");
    drop(pressure);
    assert_eq!(
        evidence.validate(&[&quoted]).await.expect("classified"),
        [None],
        "the same reader recovers once memory is free"
    );
    view(workspace).await.expect("the same view recovers");
    assert_eq!(pressured.counts(), counts(0, 1, 1));
    assert_eq!(
        files.index_puts(tenant),
        2,
        "the failed and the recovered write only; memory recovery writes nothing"
    );

    // Retaining nothing, the recovered process serves the output from
    // storage on every access.
    let unretained = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), 1));
    for _ in 0..2 {
        let evidence = files
            .reader(tenant, HostedLimits::default(), &unretained, &slots)
            .await;
        assert_eq!(
            evidence.validate(&[&quoted]).await.expect("classified"),
            [None]
        );
    }
    assert_eq!(unretained.counts(), counts(0, 2, 0));

    // A one-page limit refuses the two-page document though a roomier
    // extraction of the same bytes is stored.
    let one_page = HostedLimits {
        extract_max_pages: 1,
        ..HostedLimits::default()
    };
    let limited = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let reasons = files
        .reader(tenant, one_page, &limited, &slots)
        .await
        .validate(&[&quoted])
        .await
        .expect("classified");
    assert!(
        matches!(&reasons[..], [Some(reason)] if reason.contains("has no location")),
        "{reasons:?}"
    );
    assert_eq!(limited.counts(), IndexCounts::default());
}

/// The workspace mount of the `policy` slot at `/inputs/policy.pdf`.
fn mounted_policy(slots: &BTreeMap<SlotName, InputDeclaration>) -> BTreeMap<String, CallInput> {
    BTreeMap::from([(
        "/inputs/policy.pdf".to_owned(),
        CallInput {
            value: CallValue::Evidence(slots[&slot("policy")].clone()),
            sources: BTreeSet::from([slot("policy")]),
        },
    )])
}

/// Only bytes the server read and verified for the caller's tenant reach
/// the index, keyed by the digest the server computed.
///
/// A File whose stored body was replaced after completion by different
/// bytes of the same size, as a cloud client can store other bytes than the
/// digest it claimed since a GCS or Azure completion checks only the
/// object's size, is refused by the evidence reader's own digest check
/// before any lookup, so neither the claimed nor the actual digest gets an
/// entry. Restoring the original lets the same reader retry and index it.
/// A caller of another tenant declaring the same digest reads nothing and
/// gains nothing from the cached entry.
///
/// # Panics
/// Panics when unverified bytes, a claimed digest, or another tenant
/// reaches the index.
#[tokio::test(flavor = "multi_thread")]
async fn only_verified_tenant_bytes_reach_the_index() {
    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let index = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));

    let claimed = b"refunds within 30 days";
    let stored = upload_file(&files.server, &files.jwt, claimed).await;
    let object = wyrd_storage::tenant_path::validate_evidence(&stored, tenant)
        .expect("the recorded File location validates");
    let substituted = b"refunds within 90 days";
    files
        .server
        .state()
        .storage
        .put_object(
            &object,
            substituted.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the body is replaced");
    let slots = Arc::new(BTreeMap::from([(
        slot("policy"),
        file(claimed, MediaFormat::Text),
    )]));
    let reader = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await;
    let reasons = reader
        .validate(&[&cite(
            "policy",
            Some(Locator::Lines { start: 1, end: 1 }),
            Some("90 days"),
        )])
        .await
        .expect("an integrity refusal is classified, never an infrastructure failure");
    assert_eq!(
        reasons,
        [Some(
            "slot policy has no location {\"lines\":{\"start\":1,\"end\":1}}".to_owned()
        )],
        "the substituted bytes are refused, so they have no location to cite"
    );
    assert_eq!(index.counts(), IndexCounts::default(), "no lookup ran");
    assert_eq!(files.index_objects(tenant).await, Vec::<String>::new());

    files
        .server
        .state()
        .storage
        .put_object(
            &object,
            claimed.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("restore the uploaded bytes");
    let reasons = reader
        .validate(&[&cite(
            "policy",
            Some(Locator::Lines { start: 1, end: 1 }),
            Some("30 days"),
        )])
        .await
        .expect("classified");
    assert_eq!(
        reasons,
        [None],
        "the failed download left the source retryable"
    );
    let objects = files.index_objects(tenant).await;
    let digest = Sha256Hex::digest(claimed).to_string();
    assert!(
        matches!(&objects[..], [only] if only.ends_with(&format!("/{digest}.json"))),
        "{objects:?}"
    );

    let other = files
        .server
        .seed_tenant("citation-index-other")
        .await
        .expect("the other tenant seeds");
    let foreign = TenantEvidence::new(
        files.server.state().clone(),
        user(other, []),
        HostedLimits::default(),
        ByteLedger::new(u64::MAX),
        Arc::clone(&index),
    );
    let admitted = foreign.admit(&BTreeMap::new(), &slots).await;
    assert!(
        matches!(admitted, Err(EngineError::EvidenceUnavailable(_))),
        "another tenant cannot pin this tenant's File by its digest: {admitted:?}"
    );
    let cited = foreign
        .validate(&[&cite(
            "policy",
            Some(Locator::Lines { start: 1, end: 1 }),
            Some("30 days"),
        )])
        .await;
    assert_eq!(
        cited.expect("classified"),
        [Some(
            "slot policy is not pinned evidence of this execution".to_owned()
        )],
        "another tenant cites nothing through the cached entry"
    );
    assert_eq!(
        index.counts(),
        counts(1, 0, 0),
        "no lookup for the foreign caller"
    );
    assert_eq!(files.index_objects(other).await, Vec::<String>::new());
}

/// A validator miss arriving while the workspace evidence view's first use
/// of the same document is mid-build waits for that build instead of
/// building again; both agree on its canonical units, and no process
/// memory stays charged once both are done.
///
/// The view's lookup is held inside its index write, past extraction and
/// under the key's build lock, before the validator starts; the validator's
/// own lookup is observed begun while the view is still held, and nothing
/// has completed. Nothing is retained, so once the write is released the
/// validator reads the view's stored object: one extraction, one index
/// write.
///
/// # Panics
/// Panics when the document is extracted or written twice, the consumers
/// disagree, or memory stays charged.
#[tokio::test(flavor = "multi_thread")]
async fn a_validator_waits_for_the_evidence_views_outstanding_build() {
    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let marker = format!("M{}", uuid::Uuid::now_v7().simple());
    let pdf = policy_pdf(&["Overview", &format!("{CLAUSE} {marker}")]);
    let slots = Arc::new(BTreeMap::from([(
        slot("policy"),
        files.put(&pdf, MediaFormat::Pdf).await,
    )]));
    let memory = ByteLedger::new(u64::MAX);
    let index = Arc::new(CitationIndex::new(memory.clone(), 0));
    let evidence = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await;
    let workspace = Arc::new(
        workspaces(HostedLimits::default())
            .open(&mounted_policy(&slots), &evidence)
            .await
            .expect("the workspace opens"),
    );
    let held = Arc::new(ReadStall::default());
    files
        .probe
        .arm_put(&index_prefix(tenant), PutFault::Stall(Arc::clone(&held)));
    let references = Arc::new(EvidenceReferences::new());
    let reader = workspace.reader().await;
    let viewer = tokio::spawn(blocking({
        let references = Arc::clone(&references);
        move || reader.read_evidence("/inputs/policy.pdf", 0, &references)
    }));
    held.wait_until_reached().await;
    let validator = tokio::spawn({
        let evidence = Arc::clone(&evidence);
        async move {
            evidence
                .validate(&[&cite("policy", Some(Locator::Page(2)), Some(&marker))])
                .await
        }
    });
    let waiting = async {
        while index.counts().waited < 1 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the validator waits on the view's build");
    assert_eq!(
        index.counts(),
        IndexCounts {
            waited: 1,
            ..IndexCounts::default()
        },
        "nothing completed"
    );
    assert_eq!(files.index_puts(tenant), 1, "only the view writes");
    held.release();

    let validated = validator.await.expect("the validator joins");
    assert_eq!(validated.expect("classified"), [None]);
    let viewed = viewer
        .await
        .expect("the viewer joins")
        .expect("the evidence view reads");
    assert_eq!(
        index.counts(),
        IndexCounts {
            waited: 1,
            ..counts(1, 1, 0)
        }
    );
    assert_eq!(files.index_puts(tenant), 1, "the validator never writes");
    let page = viewed["units"]
        .as_array()
        .expect("units")
        .iter()
        .find(|unit| {
            unit["text"]
                .as_str()
                .is_some_and(|text| text.contains(CLAUSE))
        })
        .unwrap_or_else(|| panic!("the clause page: {viewed}"))
        .clone();
    let resolved = references
        .resolve(page["reference"].as_str().expect("reference"))
        .expect("the shown reference resolves");
    assert_eq!(resolved.locator, Some(Locator::Page(2)));
    let quote = page["text"].as_str().expect("text").to_owned();
    assert_eq!(
        evidence
            .validate(&[&Citation {
                quote: Some(quote),
                ..resolved
            }])
            .await
            .expect("classified"),
        [None],
        "the validator accepts the unit the view showed"
    );
    assert_eq!(
        index.counts(),
        IndexCounts {
            waited: 1,
            ..counts(1, 2, 0)
        }
    );
    drop(viewed);
    assert_eq!(memory.used(), 0, "every index charge returned");
}

/// A validation cancelled while its document's index is mid-build leaves
/// nothing partial behind: while the build is held inside its index write
/// no object exists and nothing is retained, the detached build then
/// finishes and returns every charge, and what it published is the whole
/// output, which a new process serves from storage without extracting.
///
/// # Panics
/// Panics when the cancelled build publishes early or partially, keeps
/// memory charged, or its object does not serve a later lookup.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_build_publishes_nothing_partial_and_returns_its_memory() {
    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let marker = format!("M{}", uuid::Uuid::now_v7().simple());
    let pdf = policy_pdf(&["Overview", &format!("{CLAUSE} {marker}")]);
    let slots = Arc::new(BTreeMap::from([(
        slot("policy"),
        files.put(&pdf, MediaFormat::Pdf).await,
    )]));
    let quoted = cite("policy", Some(Locator::Page(2)), Some(&marker));
    let memory = ByteLedger::new(u64::MAX);
    let index = Arc::new(CitationIndex::new(memory.clone(), 0));
    let held = Arc::new(ReadStall::default());
    files
        .probe
        .arm_put(&index_prefix(tenant), PutFault::Stall(Arc::clone(&held)));
    let evidence = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await;
    let cancelled = tokio::spawn({
        let (evidence, quoted) = (Arc::clone(&evidence), quoted.clone());
        async move { evidence.validate(&[&quoted]).await }
    });
    held.wait_until_reached().await;
    assert!(memory.used() > 0, "the build holds its working memory");
    cancelled.abort();
    assert!(
        cancelled
            .await
            .expect_err("the validation is cancelled")
            .is_cancelled(),
        "the validation ended by cancellation"
    );
    assert_eq!(files.index_objects(tenant).await, Vec::<String>::new());
    assert_eq!(index.counts(), IndexCounts::default(), "nothing published");

    held.release();
    let returned = async {
        while memory.used() > 0 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), returned)
        .await
        .expect("the detached build returns every charge");
    assert_eq!(index.counts(), counts(1, 0, 0));
    let stored = files.index_objects(tenant).await;
    assert_eq!(stored.len(), 1, "{stored:?}");
    let restarted = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    assert_eq!(
        files
            .reader(tenant, HostedLimits::default(), &restarted, &slots)
            .await
            .validate(&[&quoted])
            .await
            .expect("classified"),
        [None]
    );
    assert_eq!(restarted.counts(), counts(0, 1, 0));
}

/// Reloaded canonical outputs validate the same original locations and
/// exact quotes their evidence views showed, for PDF, PPTX, DOCX, XLSX,
/// JSON, and text Files.
///
/// One process builds each document's index through its evidence view; a
/// new process over the same storage reads every one back from storage,
/// extracting nothing. Through that process's evidence views each format
/// keeps its native locator — Page, Slide, DOCX and XLSX JSON pointers,
/// JSON pointers, inclusive Lines — and each shown unit's issued reference
/// resolves to the canonical citation the validator accepts with the unit's
/// exact text. A changed, empty, overlong, or repeated quote, a missing or
/// out-of-range location, and a coordinate of the extracted JSON form
/// instead of the original are rejected. The default file view still reads
/// a text File's actual lines and refuses a binary DOCX container.
///
/// # Panics
/// Panics when a reloaded output extracts again, changes a locator, or
/// validates differently than its view showed.
#[tokio::test(flavor = "multi_thread")]
async fn reloaded_outputs_validate_the_locations_and_quotes_they_showed() {
    let files = Files::start().await;
    let tenant = files.server.data_tenant_id();
    let sample = |name: &str| {
        std::fs::read(format!(
            "{}/../../../fixtures/cards/verifier_building_blocks/samples/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture")
    };
    let notes = b"Unique sentence.\nRepeated line.\nRepeated line.\n".to_vec();
    let documents = [
        (
            "deck",
            "deck.pdf",
            sample("three-pages.pdf"),
            MediaFormat::Pdf,
        ),
        (
            "slides",
            "slides.pptx",
            sample("sample.pptx"),
            MediaFormat::Pptx,
        ),
        (
            "memo",
            "memo.docx",
            sample("sample.docx"),
            MediaFormat::Docx,
        ),
        (
            "sheet",
            "sheet.xlsx",
            sample("sample.xlsx"),
            MediaFormat::Xlsx,
        ),
        (
            "record",
            "record.json",
            sample("sample.json"),
            MediaFormat::Json,
        ),
        ("notes", "notes.txt", notes, MediaFormat::Text),
    ];
    let mut slots = BTreeMap::new();
    let mut mounts = BTreeMap::new();
    for (name, filename, bytes, format) in &documents {
        let declaration = files.put(bytes, *format).await;
        mounts.insert(
            format!("/inputs/{filename}"),
            CallInput {
                value: CallValue::Evidence(declaration.clone()),
                sources: BTreeSet::from([slot(name)]),
            },
        );
        slots.insert(slot(name), declaration);
    }
    let slots = Arc::new(slots);
    let mounts = Arc::new(mounts);

    let mut shown = Vec::new();
    let built = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    let reloaded = Arc::new(CitationIndex::new(ByteLedger::new(u64::MAX), u64::MAX));
    for index in [&built, &reloaded] {
        let evidence = files
            .reader(tenant, HostedLimits::default(), index, &slots)
            .await;
        let workspace = Arc::new(
            workspaces(HostedLimits::default())
                .open(&mounts, &evidence)
                .await
                .expect("the workspace opens"),
        );
        let references = Arc::new(EvidenceReferences::new());
        let paths: Vec<String> = mounts.keys().cloned().collect();
        let views = {
            let references = Arc::clone(&references);
            let reader = workspace.reader().await;
            blocking(move || {
                paths
                    .iter()
                    .map(|path| {
                        reader
                            .read_evidence(path, 0, &references)
                            .unwrap_or_else(|error| panic!("{path}: {error:?}"))
                    })
                    .collect::<Vec<Value>>()
            })
        };
        let views = views.await;
        let mut cases: Vec<(Citation, Option<&str>)> = Vec::new();
        for view in &views {
            for unit in view["units"].as_array().expect("units") {
                let text = unit["text"].as_str().expect("text");
                let canonical = references
                    .resolve(unit["reference"].as_str().expect("reference"))
                    .expect("a shown reference resolves");
                assert_eq!(
                    serde_json::to_value(&canonical).expect("citation"),
                    json!({"slot": unit["source"]["slot"], "locator": unit["source"]["locator"]}),
                    "the reference resolves to the shown source"
                );
                if text.trim().is_empty() || text == "Repeated line." {
                    continue;
                }
                cases.push((
                    Citation {
                        quote: Some(text.to_owned()),
                        ..canonical.clone()
                    },
                    None,
                ));
                cases.push((
                    Citation {
                        quote: Some(format!("{text}!")),
                        ..canonical
                    },
                    Some("is not at the cited location"),
                ));
            }
        }
        let first = |name: &str| {
            cases
                .iter()
                .find(|(citation, valid)| citation.slot.as_str() == name && valid.is_none())
                .map_or_else(
                    || panic!("{name} showed a unit"),
                    |(citation, _)| citation.locator.clone(),
                )
        };
        let locators: BTreeMap<&str, Value> = documents
            .iter()
            .map(|(name, ..)| (*name, serde_json::to_value(first(name)).expect("locator")))
            .collect();
        assert_eq!(locators["deck"], json!({"page": 1}), "{locators:?}");
        assert_eq!(locators["slides"], json!({"slide": 1}), "{locators:?}");
        assert_eq!(locators["notes"], json!({"lines": {"start": 1, "end": 1}}));
        for (name, prefix) in [("memo", "/blocks/"), ("sheet", "/sheets/"), ("record", "/")] {
            let pointer = locators[name]["json_pointer"].as_str().unwrap_or_default();
            assert!(pointer.starts_with(prefix), "{name}: {locators:?}");
        }
        let lines = |start, end| Some(Locator::Lines { start, end });
        let pointer = |pointer: &str| Some(Locator::JsonPointer(pointer.to_owned()));
        cases.extend([
            (
                cite(
                    "notes",
                    lines(1, 2),
                    Some("Unique sentence.\nRepeated line."),
                ),
                None,
            ),
            (
                cite("notes", None, Some("Repeated line.")),
                Some("more than once"),
            ),
            (
                cite("notes", lines(2, 3), Some("Repeated line.")),
                Some("more than once"),
            ),
            (
                cite("notes", lines(1, 1), Some("")),
                Some("the quote is empty"),
            ),
            (
                cite("notes", lines(1, 1), Some(&"x".repeat(1001))),
                Some("longer than 1000"),
            ),
            (cite("notes", lines(4, 9), None), Some("has no location")),
            (
                cite("deck", Some(Locator::Page(99)), None),
                Some("has no location"),
            ),
            (
                cite("deck", pointer("/pages/0/text"), None),
                Some("has no location"),
            ),
            (
                cite("slides", Some(Locator::Slide(99)), None),
                Some("has no location"),
            ),
            (
                cite("memo", pointer("/blocks/99/text"), None),
                Some("has no location"),
            ),
            (
                cite("sheet", pointer("/sheets/9"), None),
                Some("has no location"),
            ),
            (
                cite("record", pointer("/value/nested"), None),
                Some("has no location"),
            ),
        ]);
        let reasons = evidence
            .validate(
                &cases
                    .iter()
                    .map(|(citation, _)| citation)
                    .collect::<Vec<_>>(),
            )
            .await
            .expect("every citation is classified");
        assert_eq!(reasons.len(), cases.len(), "one result per citation");
        for ((citation, expected), reason) in cases.iter().zip(&reasons) {
            match (expected, reason) {
                (None, None) => {}
                (Some(expected), Some(reason)) if reason.contains(expected) => {}
                _ => panic!("{citation:?} expected {expected:?}, classified {reason:?}"),
            }
        }
        // References are scoped to their attempt; the units are what must match.
        let mut units = views;
        for view in &mut units {
            for unit in view["units"].as_array_mut().expect("units") {
                unit.as_object_mut().expect("unit").remove("reference");
            }
        }
        shown.push(units);

        let reader = workspace.reader().await;
        let plain = blocking(move || {
            (
                reader.read("/inputs/notes.txt", 0),
                reader
                    .read("/inputs/memo.docx", 0)
                    .map(|_| ())
                    .map_err(|error| format!("{error:?}")),
            )
        })
        .await;
        let lines: Vec<Value> = plain.0.expect("the text file reads")["units"]
            .as_array()
            .expect("units")
            .iter()
            .map(|line| line["text"].clone())
            .collect();
        assert_eq!(
            lines,
            [
                json!("Unique sentence."),
                json!("Repeated line."),
                json!("Repeated line.")
            ]
        );
        assert!(
            plain
                .1
                .as_ref()
                .is_err_and(|error| error.contains("is not UTF-8 text")),
            "the file view refuses a binary document: {:?}",
            plain.1
        );
    }
    assert_eq!(shown[0], shown[1], "the reloaded views show the same units");
    assert_eq!(built.counts().extracted, documents.len() as u64);
    assert_eq!(
        (reloaded.counts().extracted, reloaded.counts().storage_hit),
        (0, documents.len() as u64),
        "the new process reloads every output from storage"
    );
}

/// The same required-citation policy in default and passage mode.
///
/// # Panics
/// Panics when the selected precision cannot be declared.
fn highlight_policy(passage: bool) -> Arc<wyrd_spec::card::verifier::VerifierSpec> {
    use wyrd_spec::card::verifier::VerifierSpec;
    let mut declaration = cited_policy(
        json!({"policy": {"type": "media", "formats": ["pdf"]}, "claim": {"type": "json"}}),
        json!("inputs.policy"),
    );
    // Keep a spare turn: Skald skips review on the final allowed reply.
    declaration["requirements"][0]["check"]["agent"]["run_config"]["max_iterations"] = json!(5);
    if passage {
        declaration["requirements"][0]["check"]["citation_precision"] = json!("passage");
    }
    let spec: VerifierSpec = serde_json::from_value(declaration).expect("precision decodes");
    spec.validate().expect("required precision is valid");
    Arc::new(spec)
}

impl Desk {
    /// Observe the real hosted blocks under this test's memory budget.
    ///
    /// # Panics
    /// Panics if the pool fails to start or the observation lock is poisoned.
    async fn highlight_blocks(&self, process: &ProcessResources) -> HostedBlocks {
        let blocks = HostedBlocks::start(
            crate::sandbox_worker::worker(),
            HostedLimits {
                monty_min_workers: 0,
                ..HostedLimits::default()
            },
            process,
            std::env::temp_dir(),
        )
        .await
        .expect("hosted process");
        *self.observed.lock().expect("observed index") = Some(Arc::clone(blocks.index()));
        blocks
    }

    /// Bind a fresh execution to the uploaded File and the gateway deployment.
    ///
    /// # Panics
    /// Panics if the fixture Verifier name is invalid.
    fn highlight_engine(&self, blocks: &HostedBlocks) -> vala_verify::blocks::VerificationEngine {
        use vala_verify::blocks::{BlockClock, DriftChecks};
        use wyrd_server::components::gateway::GatewayCallContext;
        use wyrd_server::verification::hosted::blocks::Execution;
        use wyrd_server::verification::telemetry::{Envelopes, ExecutionMode};
        use wyrd_spec::auth::CardPermissionScope;
        use wyrd_spec::envelope::CardKind;
        use wyrd_spec::ids::CardName;

        let caller = user(
            self.server.data_tenant_id(),
            [
                Permission::gateway_invoke_any(),
                Permission::tool_invoke_any(),
                Permission::card_read(),
            ],
        );
        let scope = CardPermissionScope::Family {
            kind: CardKind::Verifier,
            name: CardName::new("ci-file-policy").expect("Verifier name"),
        };
        blocks.engine(
            self.server.state(),
            Execution {
                suppress_gateway_payload: false,
                caller: &caller,
                verifier: &scope,
                routes: &BTreeMap::new(),
                subject: GatewayCallContext::default(),
                defer_unlanded_traces: false,
                drift: DriftChecks::new(None, BTreeMap::new(), BTreeMap::new()),
                clock: BlockClock::default(),
                envelopes: Envelopes::default(),
                execution: None,
                mode: ExecutionMode::Direct,
                pull_request: None,
            },
        )
    }
}

/// Submit a real read reference and a second invalid selection. Only repair
/// the latter after the server identifies it. Keep the first quote unchanged.
fn highlight_reply(request: &Request, automatic: bool) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let results = tool_results(&body);
    let [_, search, read] = results.as_slice() else {
        return judge(request);
    };
    let hit = &search["matches"][0];
    let unit = &read["units"][1];
    let quote = if automatic {
        &Value::Null
    } else {
        &unit["text"]
    };
    let mut citations = vec![json!({"reference": unit["reference"], "quote": quote})];
    if !corrected(&body) {
        citations.push(json!({"reference": hit["reference"], "quote": "UNSHOWN-POLICY"}));
    }
    let verdict =
        json!({"outcome": "passed", "reason": "the clause permits it", "citations": citations});
    completion(json!({"role": "assistant", "content": verdict.to_string()}))
}

/// Run the real hosted judge with a fresh index. The padded PDF has the
/// identical visible clause but exceeds this process's source retention
/// allowance. Its review and settlement must acquire the original again.
///
/// # Panics
/// Panics on missing work samples, skipped review, leaked corrections or
/// a verdict that does not cite the complete original sentence.
async fn highlight_costs(
    passage: bool,
    automatic: bool,
    capture: &StatementCapture,
    metrics: &metrics_exporter_prometheus::PrometheusHandle,
) -> Vec<Cost> {
    let spec = highlight_policy(passage);
    let boundaries = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&boundaries);
    let recorder = metrics.clone();
    let desk = Desk::start_with(move |request| {
        let rendered = recorder.render();
        observed
            .lock()
            .expect("storage observations")
            .push(operations(&rendered, "get"));
        highlight_reply(request, automatic)
    })
    .await;
    let process = crate::sandbox_worker::process(8 << 20);
    let blocks = desk.highlight_blocks(&process).await;
    let clause = "Refund clause: refunds within 30 days of receipt.";
    let policy = policy_pdf(&["Policy overview", clause]);
    let mut padded = policy.clone();
    let trailer = padded
        .windows(7)
        .position(|part| part == b"trailer")
        .expect("PDF trailer");
    padded.splice(trailer..trailer, std::iter::repeat_n(b' ', 1 << 20));
    assert!(padded.len() as u64 > process.memory().limit() / 8);
    let http_before = samples(&metrics.render(), "wyrd_http_requests_total", "");
    desk.upload(&policy).await;
    desk.upload(&padded).await;
    assert!(samples(&metrics.render(), "wyrd_http_requests_total", "") > http_before);
    capture.take();
    sqlx::query("SELECT 1")
        .execute(&desk.server.app_pool())
        .instrument(tracing::info_span!(BUDGET))
        .await
        .expect("SQL calibration");
    assert!(
        capture
            .take()
            .iter()
            .any(|(_, sql)| sql.contains("SELECT 1"))
    );
    let mut costs = Vec::new();
    for (bytes, expected) in [
        (&policy, counts(1, 0, 4)),
        (&policy, counts(0, 0, 5)),
        (&padded, counts(1, 0, 4)),
    ] {
        let engine = desk.highlight_engine(&blocks);
        let inputs = serde_json::from_value(file_inputs(bytes)).expect("pinned File inputs");
        let before = metrics.render();
        let initial_gets = operations(&before, "get");
        let (outcome, cost) = Box::pin(measured(
            &desk.server,
            capture,
            metrics,
            blocks.index(),
            engine.run(
                Arc::clone(&spec),
                inputs,
                tokio::time::Instant::now() + Duration::from_secs(30),
            ),
        ))
        .await;
        let after = metrics.render();
        let result = json!({"outcome": outcome.expect("judge runs").value});
        let cited = cited_page(&result, "policy", clause);
        assert_eq!(cited["quote"], clause);
        let requests = desk.requests().await;
        let turns = &requests[costs.len() * 4..];
        assert_eq!(turns.len(), 4);
        assert_eq!(evidence_turns(turns, "policy", clause), clause);
        let correction = turns[3]["messages"]
            .as_array()
            .expect("messages")
            .last()
            .expect("repair")["content"]
            .as_str()
            .expect("repair text");
        assert!(
            correction.contains("citations[1]") && !correction.contains("citations[0]"),
            "{correction}"
        );
        assert!(!correction.contains("UNSHOWN-POLICY") && !correction.contains(clause));
        for source in [
            &tool_results(&turns[3])[1]["matches"][0],
            &tool_results(&turns[3])[2]["units"][1],
        ] {
            assert!(!correction.contains(source["reference"].as_str().expect("issued ID")));
        }
        assert_eq!(cost.counts, expected, "{cost:?}");
        // Only the uploaded File inventory uses Bifrost. The direct engine
        // has no SQL lookup after the caller and policy have been supplied.
        assert_eq!((cost.statements, cost.bifrost_reads), (0, 1), "{cost:?}");
        // Each stage has one original. The index GET waits for staging,
        // and the repair and settlement each depend on the previous reply.
        let mut ends = std::mem::take(&mut *boundaries.lock().expect("storage observations"));
        ends.push(operations(&after, "get"));
        let mut previous = initial_gets;
        let waves: Vec<_> = ends
            .into_iter()
            .map(|end| {
                let reads = end - previous;
                previous = end;
                reads
            })
            .collect();
        let miss = u64::from(bytes == &padded);
        assert_eq!(
            waves,
            [1, expected.extracted, 0, miss, 2 * miss],
            "{cost:?}"
        );
        for operation in ["get", "put"] {
            let completed = |rendered: &str| {
                samples(
                    rendered,
                    "wyrd_storage_operation_duration_seconds_count",
                    &format!("operation=\"{operation}\""),
                )
            };
            assert_eq!(
                completed(&after) - completed(&before),
                operations(&after, operation) - operations(&before, operation),
                "each storage operation completed"
            );
        }
        assert_eq!((cost.http, cost.indexing_statements), (0, 0));
        costs.push(cost);
    }
    assert_eq!(costs[0].gets, costs[1].gets + 1);
    assert_eq!(costs[0].puts, costs[1].puts + 1);
    assert_eq!(costs[2].gets, costs[0].gets + 3);
    costs
}

/// Calibrate the access counters independently of passage declaration support.
///
/// # Panics
/// Panics if any explicit baseline cannot complete or observe real IO.
#[tokio::test(flavor = "multi_thread")]
async fn explicit_highlights_measure_cold_warm_and_unretained_originals() {
    let capture = StatementCapture::installed(&[BUDGET, "verification.citation_index"]);
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .expect("recorder");
    assert_eq!(
        highlight_costs(false, false, capture, &metrics).await.len(),
        3
    );
}

/// Selecting the displayed text costs the same through repair and final
/// classification as explicitly supplying it, even without source retention.
///
/// # Panics
/// Panics when either arm loses a result or changes the operation budget.
#[tokio::test(flavor = "multi_thread")]
async fn automatic_highlights_reuse_explicit_validation_work() {
    let capture = StatementCapture::installed(&[BUDGET, "verification.citation_index"]);
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .expect("recorder");
    let explicit = highlight_costs(true, false, capture, &metrics).await;
    let automatic = highlight_costs(true, true, capture, &metrics).await;
    assert_eq!(automatic, explicit);
}

/// Search two original CSV rows, follow the real piece cursor and attempt
/// to cite a unique suffix that the search reference never displayed.
fn csv_highlights(request: &Request, persist: bool) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let results = tool_results(&body);
    let path = "/inputs/policy.csv";
    let Some(search) = results.first() else {
        return tool_calls(&[
            invoke(
                "fs.search",
                &json!({"path": path, "view": "evidence", "query": CLAUSE}),
            ),
            invoke("fs.read", &json!({"path": path, "view": "evidence"})),
        ]);
    };
    if let Some(next) = results.last().and_then(|read| read["next"].as_u64()) {
        return tool_call(
            "fs.read",
            &json!({"path": path, "view": "evidence", "start": next}),
        );
    }
    let short = &search["matches"][0]["reference"];
    let long = &search["matches"][1]["reference"];
    let citations = if persist {
        vec![json!({"reference": long, "quote": "UNSEEN-SUFFIX"})]
    } else {
        let mut citations = vec![json!({"reference": short, "quote": null})];
        if corrected(&body) {
            citations.push(json!({"reference": long, "quote": "Refund clause 🦀"}));
        } else {
            for quote in ["UNSEEN-SUFFIX", "Refund clause 🐍", "éé"] {
                citations.push(json!({"reference": long, "quote": quote}));
            }
        }
        citations
    };
    let verdict = json!({"outcome": "passed", "reason": "refund terms apply", "citations": citations, "data": {"approved": true}});
    completion(json!({"role": "assistant", "content": verdict.to_string()}))
}

/// A short CSV hit is a complete original row. Reading the long row by
/// cursor recovers every scalar, while only the actual search window can
/// be selected with that hit's ID, even after the model sees the suffix.
///
/// # Panics
/// Panics on missing or reordered text, invalid selection, leaked evidence,
/// failure to repair or loss of original physical line attribution.
#[tokio::test(flavor = "multi_thread")]
async fn passage_selection_is_confined_to_its_displayed_csv_window() {
    csv_window(CsvSelection::Repair).await;
    csv_window(CsvSelection::Exhaust).await;
}

/// The suffix is authentic at its original line. The default source policy
/// accepts that explicit quote even though the search excerpt omits it.
///
/// # Panics
/// Panics when the explicit quote fails validation or cannot be read back.
#[tokio::test(flavor = "multi_thread")]
async fn source_precision_accepts_the_unique_suffix_of_the_original_csv_line() {
    csv_window(CsvSelection::Source).await;
}

/// What the judge submits for the long row and what precision governs it.
enum CsvSelection {
    /// The unique suffix under the default whole-location quote rules.
    Source,
    /// A displayed narrowing after one indexed correction.
    Repair,
    /// The unique but undisplayed suffix on every answer through exhaustion.
    Exhaust,
}

/// Compare an exact narrowing with persistent selection outside the search
/// window, including the final answer which bypasses the correction loop.
///
/// # Panics
/// Panics when the recorded result, provider turns or evidence differ.
async fn csv_window(selection: CsvSelection) {
    let passage = !matches!(selection, CsvSelection::Source);
    let persist = !matches!(selection, CsvSelection::Repair);
    let desk = Desk::start_with(move |request| csv_highlights(request, persist)).await;
    let mut declaration = cited_policy(
        json!({"policy": {"type": "media", "formats": ["csv"]}, "claim": {"type": "json"}}),
        json!("inputs.policy"),
    );
    let check = &mut declaration["requirements"][0]["check"];
    check["workspace"] = json!({"/inputs/policy.csv": "inputs.policy"});
    if passage {
        check["citation_precision"] = json!("passage");
    }
    let budget = 8;
    check["agent"]["run_config"]["max_iterations"] = json!(budget);
    check["agent"]["prompt"]["response_format"] = json!({
        "kind": "verdict",
        "data": {"type": "object", "properties": {"approved": {"type": "boolean"}},
                 "required": ["approved"], "additionalProperties": false},
    });
    let verifier = desk
        .server
        .verification_fixture()
        .await
        .expect("fixture")
        .verifier("csv-window", &declaration)
        .await
        .expect("passage declaration");
    let short = format!("short,{CLAUSE} applies through {} days.", "2".repeat(188));
    let long = format!(
        "long,{}{CLAUSE} 🦀{}{}UNSEEN-SUFFIX",
        "é".repeat(100),
        "é".repeat(1050),
        "a".repeat(66000)
    );
    let csv = format!("code,terms\r\n{short}\r\n{long}");
    desk.upload(csv.as_bytes()).await;
    let mut inputs = file_inputs(csv.as_bytes());
    inputs["policy"]["format"] = json!("csv");
    let judged = desk.verify(&verifier, inputs).await;
    let id = serde_json::from_value(judged["execution_id"].clone()).expect("execution ID");
    let reader = client(desk.server.base_url().expect("server URL"), &desk.jwt);
    let saved = wyrd_client::verify::Execution::connect_with(id, &reader)
        .await
        .expect("execution handle")
        .wait(Duration::from_secs(30))
        .await
        .expect("recorded CSV outcome");
    assert_eq!(json!(saved.outcome), judged["outcome"]);
    let requirement = &judged["outcome"]["requirements"][0];
    let source =
        |line| json!({"slot": "policy", "locator": {"lines": {"start": line, "end": line}}});
    let requests = desk.requests().await;
    let last = requests.last().expect("final model request");
    let tools = tool_results(last);
    let (search, reads) = tools.split_first().expect("search");
    assert_eq!(search["truncated"], false);
    assert_eq!(search["matches"].as_array().expect("two rows").len(), 2);
    assert_eq!(search["matches"][1]["source"], source(3));
    let reference = search["matches"][1]["reference"]
        .as_str()
        .expect("long search ID");
    assert_eq!(long.matches("UNSEEN-SUFFIX").count(), 1);
    let window = search["matches"][1]["text"].as_str().expect("long hit");
    assert!(!window.contains("UNSEEN-SUFFIX"));
    let mut suffix = source(3);
    suffix["quote"] = json!("UNSEEN-SUFFIX");
    if !passage {
        assert_eq!(requests.len(), reads.len() + 1);
        assert_eq!(judged["outcome"]["verdict"], "passed");
        assert_eq!(requirement["citations"], json!([suffix]));
        assert_eq!(requirement["data"], json!({"approved": true}));
        return;
    }
    assert_eq!(search["matches"][0]["text"], short);
    assert_eq!(window, long.chars().skip(85).take(1000).collect::<String>());
    assert!(reads.len() >= 2, "read must resume through next");
    let mut seen = BTreeSet::new();
    let mut rows = [String::new(), String::new(), String::new()];
    for (page, read) in reads.iter().enumerate() {
        for unit in read["units"].as_array().expect("read pieces") {
            let at = usize::try_from(
                unit["source"]["locator"]["lines"]["start"]
                    .as_u64()
                    .expect("line"),
            )
            .expect("line fits in usize");
            assert_eq!(unit["source"], source(at));
            assert!(seen.insert(unit["reference"].as_str().expect("ID")));
            let piece = unit["text"].as_str().expect("piece");
            assert!((1..=1000).contains(&piece.chars().count()));
            rows[at - 1].push_str(piece);
        }
        assert_eq!(
            read["next"],
            if page + 1 == reads.len() {
                Value::Null
            } else {
                json!(seen.len())
            }
        );
    }
    assert_eq!(
        rows.each_ref().map(String::as_str),
        ["code,terms", &short, &long]
    );
    if persist {
        assert_eq!(
            requests.len(),
            budget,
            "the last answer must exhaust review"
        );
        let repairs = &requests[reads.len() + 1..];
        assert!(!repairs.is_empty(), "the first answer must be reviewed");
        for request in repairs {
            let messages = request["messages"].as_array().expect("repair messages");
            let correction = messages.last().expect("correction");
            assert_eq!(correction["role"], "user");
            let text = correction["content"].as_str().expect("correction text");
            assert!(text.contains("citations[0]:"), "{text}");
            assert!(!text.contains(reference) && !text.contains("UNSEEN-SUFFIX"));
            let answer: Value = serde_json::from_str(
                messages[messages.len() - 2]["content"]
                    .as_str()
                    .expect("previous answer"),
            )
            .expect("structured answer");
            assert_eq!(
                answer["citations"],
                json!([{"reference": reference, "quote": "UNSEEN-SUFFIX"}])
            );
        }
        assert_eq!(judged["outcome"]["verdict"], "inconclusive");
        assert_eq!(requirement["outcome"], "inconclusive");
        let classification = requirement["reason"].as_str().expect("classification");
        assert!(classification.contains("invalid citation"));
        for key in ["citations", "detail", "data"] {
            assert!(requirement.get(key).is_none(), "{requirement}");
        }
        let [rejected] = requirement["rejected_citations"]
            .as_array()
            .expect("diagnostics")
            .as_slice()
        else {
            panic!("one rejected selection: {requirement}");
        };
        assert_eq!(rejected["citation"], suffix);
        let reason = rejected["reason"].as_str().expect("rejection reason");
        assert!(!reason.trim().is_empty());
        for secret in [reference, "UNSEEN-SUFFIX", CLAUSE] {
            assert!(!reason.contains(secret) && !classification.contains(secret));
        }
        return;
    }
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    assert_eq!(requirement["data"], json!({"approved": true}));
    let citations = &requirement["citations"];
    assert_eq!(citations.as_array().expect("citations").len(), 2);
    for (i, text) in [short.as_str(), "Refund clause 🦀"].into_iter().enumerate() {
        let mut expected = source(i + 2);
        expected["quote"] = json!(text);
        assert_eq!(citations[i], expected);
    }
    assert_eq!(requests.len(), reads.len() + 2);
    let correction = last["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("repair")["content"]
        .as_str()
        .expect("repair text");
    for index in [1, 2, 3] {
        assert!(
            correction.contains(&format!("citations[{index}]")),
            "{correction}"
        );
    }
    for hidden in ["citations[0]", "UNSEEN-SUFFIX", "🐍", "éé", reference] {
        assert!(!correction.contains(hidden), "{correction}");
    }
}

// Reuse the server unit tests' allocator. Only a poll of the measured
// engine on this thread observes the independently sized PDF line.
#[path = "../../src/test_support/counting_allocator.rs"]
mod counting_allocator;

#[global_allocator]
static ALLOCATOR: counting_allocator::CountingAllocator = counting_allocator::CountingAllocator;

/// A prime length distinct from the serialized citation, page and tool envelope.
const LINE_BYTES: usize = 997;

/// Allocation observations after the provider has returned the compact IDs.
#[derive(Default, Debug)]
struct Copies {
    /// Payload-sized allocations since the provider issued the compact answer.
    count: usize,
    /// Copies that outran the reservation before a capacity refusal.
    unreserved: usize,
}

thread_local! {
    /// The provider opens the observation interval only after the real read.
    static WATCH: std::cell::RefCell<Option<(ByteLedger, Arc<std::sync::atomic::AtomicU64>, Copies)>> =
        const { std::cell::RefCell::new(None) };
}

impl counting_allocator::CountingAllocator {
    /// Sample the live ledger *before* System supplies the requested buffer.
    /// No lock, allocation, logging or panic is safe in the allocator.
    fn charge(bytes: usize) {
        if bytes != LINE_BYTES {
            return;
        }
        let _ = WATCH.try_with(|watch| {
            let Ok(mut watch) = watch.try_borrow_mut() else {
                return;
            };
            if let Some((ledger, start, copies)) = watch.as_mut() {
                let available = start.load(std::sync::atomic::Ordering::Acquire);
                if available != 0 {
                    copies.count = copies.count.saturating_add(1);
                    let required = copies.count.saturating_mul(LINE_BYTES) as u64;
                    if available.saturating_sub(ledger.available()) < required {
                        copies.unreserved = copies.unreserved.saturating_add(1);
                    }
                }
            }
        });
    }
}

/// Run the same real three-turn hosted exchange with a short or long selection.
/// In the three-turn configuration only final settlement can resolve the ID.
/// A spare turn additionally runs the correction reviewer.
///
/// # Panics
/// Panics on a skipped reply, an unobserved fitting copy or an over-limit copy.
async fn repeated_selections(include_passage: bool) {
    use std::sync::atomic::{AtomicU64, Ordering};
    const ROOM: u64 = 64 << 10;
    const MANY: usize = 128;
    let process = crate::sandbox_worker::process(32 << 20);
    let memory = process.memory().clone();
    let short = "Refund clause: short.";
    let line = format!("{CLAUSE} {}", "x".repeat(LINE_BYTES - CLAUSE.len() - 1));
    let policy = policy_pdf(&[short, &line]);
    let start = Arc::new(AtomicU64::new(0));
    let signal = Arc::clone(&start);
    let ledger = memory.clone();
    let reply = Arc::new(Mutex::new((0_usize, 0_usize, 0_u64, None)));
    let provider = Arc::clone(&reply);
    let expected = line.clone();
    let desk = Desk::start_with(move |request| {
        let body: Value = serde_json::from_slice(&request.body).expect("model request");
        let results = tool_results(&body);
        let [_, _, read] = results.as_slice() else {
            return judge(request);
        };
        assert_eq!(read["units"][0]["text"], short);
        assert_eq!(read["units"][1]["text"], expected);
        let mut current = provider.lock().expect("reply");
        assert!(current.3.is_none(), "unexpected repair");
        let id = read["units"][current.0]["reference"]
            .as_str()
            .expect("issued reference");
        let citations = vec![json!({"reference": id, "quote": null}); current.1];
        let verdict = json!({"outcome":"passed","reason":"within policy","citations":citations});
        let wire = json!({"role":"assistant","content":verdict.to_string()});
        assert!(
            serde_json::to_vec(&wire).expect("wire bytes").len()
                < usize::try_from(ROOM).expect("room fits in usize") / 4
        );
        let response = completion(wire);
        current.3 = Some(
            ledger
                .try_charge(ledger.available() - current.2)
                .expect("controlled output headroom"),
        );
        assert_eq!(ledger.available(), current.2);
        signal.store(current.2, Ordering::Release);
        response
    })
    .await;
    let blocks = desk.highlight_blocks(&process).await;
    desk.upload(&policy).await;
    assert!(MANY * LINE_BYTES > usize::try_from(ROOM).expect("room fits in usize"));
    let mut settled = None;
    let mut source_room = None;
    // Compare the same read on a warm original before the model answers.
    for (passage, turns) in [(false, 3), (false, 5), (true, 3), (true, 5)] {
        if passage && !include_passage {
            break;
        }
        let spec = highlight_policy(passage);
        let mut declaration = serde_json::to_value(&spec).expect("declaration");
        declaration["requirements"][0]["check"]["agent"]["run_config"]["max_iterations"] =
            json!(turns);
        let spec = Arc::new(serde_json::from_value(declaration).expect("turn budget"));
        for (page, copies, room) in [
            (0, MANY, ROOM),
            (1, 1, ROOM),
            (1, MANY, ROOM),
            (1, MANY, 2 << 20),
        ] {
            *reply.lock().expect("reply") = (page, copies, room, None);
            let engine = desk.highlight_engine(&blocks);
            let inputs = serde_json::from_value(file_inputs(&policy)).expect("File inputs");
            start.store(0, Ordering::Release);
            WATCH.set(Some((
                memory.clone(),
                Arc::clone(&start),
                Copies::default(),
            )));
            let outcome = Box::pin(engine.run(
                Arc::clone(&spec),
                inputs,
                tokio::time::Instant::now() + Duration::from_secs(30),
            ))
            .await;
            let (_, _, observed) = WATCH.take().expect("observation armed");
            let pressure = reply
                .lock()
                .expect("reply")
                .3
                .take()
                .expect("provider reply");
            assert_eq!(start.load(Ordering::Acquire), room);
            let at_read = pressure.bytes() + room;
            if passage {
                assert!(
                    at_read + LINE_BYTES as u64 <= source_room.expect("source control"),
                    "displayed passage was not charged"
                );
            } else {
                source_room = Some(at_read);
            }
            drop(pressure);
            let calls = desk.take_turns();
            assert_eq!(calls.len(), 3);
            let denied = passage && page == 1 && copies == MANY && room == ROOM;
            if denied {
                assert!(
                    matches!(outcome, Err(EngineError::Busy(_))),
                    "over-limit output must be refused"
                );
                assert_eq!(
                    blocks.index().counts(),
                    calls[2],
                    "no validation after refusal"
                );
                assert_eq!(observed.unreserved, 0, "{observed:?}");
                assert!(
                    observed.count * LINE_BYTES
                        <= usize::try_from(room).expect("room fits in usize"),
                    "{observed:?}"
                );
            } else {
                let judged = json!(outcome.expect("fitting selections").value);
                let requirement = &judged["requirements"][0];
                assert_eq!(requirement["outcome"], "passed");
                let citations = requirement["citations"]
                    .as_array()
                    .expect("canonical citations");
                assert_eq!(citations.len(), copies);
                for citation in citations {
                    let mut expected = json!({"slot":"policy","locator":{"page":page+1}});
                    if passage {
                        expected["quote"] = json!(if page == 0 { short } else { line.as_str() });
                    }
                    assert_eq!(citation, &expected);
                }
                assert!(blocks.index().counts().memory_hit > calls[2].memory_hit);
                if passage && page == 1 {
                    assert!(observed.count >= copies, "no payload signal: {observed:?}");
                } else {
                    assert_eq!(observed.count, 0, "non-payload noise: {observed:?}");
                }
            }
            drop(engine);
            let live = memory.used();
            assert_eq!(*settled.get_or_insert(live), live, "residual charge");
        }
    }
}

/// Compact IDs fit the same budgets without automatic quote expansion.
#[tokio::test(flavor = "multi_thread")]
async fn compact_source_references_fit_before_passage_expansion() {
    repeated_selections(false).await;
}

/// Calibrate a missed reservation and an admitted copy on this exact ledger.
#[test]
fn quote_allocations_distinguish_early_and_reserved_copies() {
    let memory = ByteLedger::new(2 * LINE_BYTES as u64);
    let line = "x".repeat(LINE_BYTES);
    WATCH.set(Some((
        memory.clone(),
        Arc::new(std::sync::atomic::AtomicU64::new(memory.available())),
        Copies::default(),
    )));
    let charge = memory.try_charge(LINE_BYTES as u64).expect("reservation");
    let admitted = std::hint::black_box(line.clone());
    // A second copy must not borrow the first one's reservation.
    let early = std::hint::black_box(line.clone());
    let (_, _, observed) = WATCH.take().expect("probe");
    assert_eq!((observed.count, observed.unreserved), (2, 1));
    drop((early, admitted, charge));
    assert_eq!(memory.used(), 0);
}

/// Both review and final resolution must refuse oversized expansion before copying.
#[tokio::test(flavor = "multi_thread")]
async fn repeated_passage_selections_respect_remaining_attempt_memory() {
    repeated_selections(true).await;
}

/// Observe the session's own ledger while the model holds an open result.
/// The file, page, gateway and cached extraction stay fixed between policies.
///
/// # Panics
/// Panics if workspace-free opening loses the selected page, fails to charge
/// for the displayed bytes, or leaks the attempt reservation after settlement.
#[tokio::test(flavor = "multi_thread")]
async fn workspace_free_passage_owns_the_opened_text_until_settlement() {
    use std::sync::OnceLock;
    let process = crate::sandbox_worker::process(32 << 20);
    let memory = process.memory().clone();
    let original = Arc::new(OnceLock::<Value>::new());
    let card = Arc::clone(&original);
    let live = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&live);
    let text = "z".repeat(LINE_BYTES);
    let displayed = text.clone();
    let desk = Desk::start_with(move |request| {
        let body: Value = serde_json::from_slice(&request.body).expect("model request");
        let tools = tool_results(&body);
        let Some(open) = tools.last() else {
            return tool_call("artifacts.open",&json!({
                "source":{"artifact":{"card":card.get().expect("registered"),"path":"policy.pdf"}},
                "selection":{"text":{"page":1}}
            }));
        };
        let unit = &open["content"]["text"]["units"][0];
        assert_eq!(unit["text"],displayed,"{open}");
        let id = unit["reference"].as_str().expect("issued ID");
        seen.lock().expect("ledger samples").push(memory.used());
        let answer = json!({"outcome":"passed","reason":"verified","citations":[{"reference":id,"quote":null}]});
        completion(json!({"role":"assistant","content":answer.to_string()}))
    }).await;
    original
        .set(register_artifact(&desk, &policy_pdf(&[&text])).await)
        .expect("one original");
    let blocks = desk.highlight_blocks(&process).await;
    let mut settled = None;
    // Warm the extraction, then compare equal resident reads.
    for passage in [false, false, true] {
        let mut declaration = serde_json::to_value(highlight_policy(passage)).expect("Verifier");
        declaration["inputs"]
            .as_object_mut()
            .expect("slots")
            .remove("policy");
        let check = &mut declaration["requirements"][0]["check"];
        check.as_object_mut().expect("check").remove("workspace");
        check["agent"]["tool_names"] = json!(["artifacts.open"]);
        let spec = serde_json::from_value(declaration).expect("workspace-free check");
        let inputs = serde_json::from_value(json!({"claim":{"kind":"json","value":"a refund"}}))
            .expect("claim only");
        let result = Box::pin(desk.highlight_engine(&blocks).run(
            Arc::new(spec),
            inputs,
            tokio::time::Instant::now() + Duration::from_secs(30),
        ))
        .await
        .expect("opened original");
        assert_eq!(desk.take_turns().len(), 2);
        let result = json!(result.value);
        let requirement = &result["requirements"][0];
        assert_eq!(requirement["outcome"], "passed", "{requirement}");
        let citation = &requirement["citations"][0];
        assert_eq!(citation["locator"], json!({"page":1}));
        assert_eq!(citation["quote"].as_str(), passage.then_some(text.as_str()));
        let after = process.memory().used();
        assert_eq!(
            *settled.get_or_insert(after),
            after,
            "settled attempt held bytes"
        );
    }
    let samples = live.lock().expect("ledger samples");
    assert_eq!(samples.len(), 3);
    assert!(samples[2] >= samples[1] + text.len() as u64, "{samples:?}");
}
