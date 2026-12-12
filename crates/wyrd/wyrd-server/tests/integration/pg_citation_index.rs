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

use axum::http::StatusCode;
use serde_json::{Value, json};
use tracing::Instrument as _;
use vala_verify::blocks::{BlockError, CallInput, CallValue, EvidenceReader, EvidenceReferences};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use wyrd_client::cards::Cards;
use wyrd_loader::{build_declaration_input, load};
use wyrd_runtime::Permission;
use wyrd_runtime::resources::ByteLedger;
use wyrd_server::verification::hosted::HostedLimits;
use wyrd_server::verification::hosted::evidence::TenantEvidence;
use wyrd_server::verification::hosted::index::{CitationIndex, IndexCounts};
use wyrd_server::verification::hosted::workspace::{Search, View};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::{CardUid, SlotName};
use wyrd_spec::verification::execution::{Citation, InputDeclaration, Locator};
use wyrd_spec::{DataTenantId, MediaFormat};
use wyrd_storage::tenant_path::ValidatedPath;
use wyrd_storage::{LocalSigner, StorageHandle};
use wyrd_testing::StatementCapture;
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

/// A model turn calling built-in `tool` with `arguments`.
fn tool_call(tool: &str, arguments: &Value) -> ResponseTemplate {
    completion(
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": format!("call-{tool}"), "type": "function",
            "function": {"name": "wyrd_tool", "arguments": json!({
                "tool": tool, "arguments": arguments,
            }).to_string()},
        }]}),
    )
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

/// The judge's reply to `request`. Its first tool turn searches the raw
/// mounted PDF's evidence view for [`CLAUSE`]; its second reads the file the
/// match names; then it cites the read unit holding the clause by its issued
/// reference, quoting that unit's clause line exactly as the read showed it.
/// It knows no marker: whatever it quotes came from the server's index.
fn judge(request: &Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let results = tool_results(&body);
    match results.as_slice() {
        [] => tool_call(
            "fs.search",
            &json!({"query": CLAUSE, "path": "/inputs/policy.pdf", "view": "evidence"}),
        ),
        [searched] => {
            let path = searched["matches"][0]["path"]
                .as_str()
                .unwrap_or("/missing")
                .to_owned();
            tool_call("fs.read", &json!({"path": path, "view": "evidence"}))
        }
        [.., read] => {
            let cited = read["units"]
                .as_array()
                .into_iter()
                .flatten()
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

    /// Start the server and the judge, deploy the model, and declare the
    /// Service and the File Verifier.
    ///
    /// # Panics
    /// Panics when the server, deployment, bootstrap, or a declaration fails.
    async fn start() -> Self {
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
                judge(request)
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
    }
}

/// The one requirement of `judged`, asserting it passed citing exactly one
/// original Page of the `policy` slot with a quote holding `marker`; returns
/// that citation.
///
/// # Panics
/// Panics when the requirement did not pass or cites otherwise.
fn cited_page(judged: &Value, marker: &str) -> Value {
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
    assert_eq!(citation["slot"], "policy", "{citation}");
    assert_eq!(citation["locator"], json!({"page": 2}), "{citation}");
    let quote = citation["quote"].as_str().expect("an exact quote");
    assert!(quote.contains(marker), "{quote}");
    citation.clone()
}

/// Assert the judge in `requests` was declared and called only the two
/// evidence tools, searched the raw mounted PDF's evidence view on its first
/// tool turn, and never saw a prepared sidecar.
///
/// # Panics
/// Panics when an extraction tool is declared or called, or the first turn
/// is anything else.
fn only_evidence_tools(requests: &[Value]) {
    assert!(!requests.is_empty());
    for body in requests {
        let text = body.to_string();
        for absent in ["fs.extract", "extracted/", "policy.json"] {
            assert!(!text.contains(absent), "{absent} reached the model: {text}");
        }
        assert!(
            text.contains("fs.search") && text.contains("fs.read"),
            "{text}"
        );
    }
}

/// A raw uploaded policy PDF is cited from one server extraction across
/// verifications, an already-uploaded Artifact holding the same bytes, and
/// a server restart.
///
/// Each verification's judge has exactly `fs.search` and `fs.read`: its
/// first tool turn searches `/inputs/policy.pdf`'s evidence view, it reads
/// the matched page, and cites it by issued reference with a quote holding
/// a fresh marker no prompt or responder carries; the required-citation
/// result names the original Page 2 and the marker. Snapshots taken as the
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
    let cited = cited_page(&first, &marker);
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
    only_evidence_tools(&requests);
    let first_turn = &requests[0];
    assert!(
        !first_turn.to_string().contains(&marker),
        "the marker is in no prompt"
    );

    let second = desk.verify(&desk.file_verifier, file_inputs(&policy)).await;
    assert_eq!(cited_page(&second, &marker), cited);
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
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    desk.take_turns();
    assert_eq!(
        desk.index().counts(),
        counts(1, 0, 11),
        "equal bytes acquired as an Artifact reuse the File's entry"
    );
    only_evidence_tools(&desk.requests().await);

    let desk = desk.restart().await;
    assert_eq!(desk.index().counts(), IndexCounts::default());
    let restarted = desk.verify(&desk.file_verifier, file_inputs(&policy)).await;
    assert_eq!(cited_page(&restarted, &marker), cited);
    assert_eq!(
        desk.take_turns(),
        [counts(0, 0, 0), counts(0, 1, 0), counts(0, 1, 1)],
        "the new process reads the index from storage once, then from memory"
    );
    assert_eq!(desk.index().counts(), counts(0, 1, 3));
    only_evidence_tools(&desk.requests().await);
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
/// it, and an editor uploading Files through the public routes.
struct Files {
    /// The server; dropping it stops the server.
    server: WyrdTestServer,
    /// The editor's access token.
    jwt: String,
    /// The storage root, kept alive for the server.
    root: tempfile::TempDir,
}

impl Files {
    /// Start the server over fresh local storage.
    ///
    /// # Panics
    /// Panics when storage, the server, or bootstrap fails.
    async fn start() -> Self {
        let root = tempfile::tempdir().expect("storage root");
        let signer = LocalSigner::new(root.path().to_path_buf()).expect("local signer");
        let server = WyrdTestServer::builder()
            .with_storage_handle(Arc::new(StorageHandle::new(signer)))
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
        Self { server, jwt, root }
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

    /// The local directory holding `tenant`'s index objects.
    fn index_dir(&self, tenant: DataTenantId) -> std::path::PathBuf {
        self.root
            .path()
            .join(tenant.to_string())
            .join("citation-index")
    }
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
    let label = format!("operation=\"{operation}\"");
    rendered
        .lines()
        .filter(|line| line.starts_with("wyrd_storage_operations_total{") && line.contains(&label))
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
}

/// The cost of `access`, measured by the process statement `capture`,
/// storage operation `metrics`, Bifrost read decisions, and `index`.
///
/// # Panics
/// Panics when Bifrost read decisions cannot be counted.
async fn measured<T>(
    files: &Files,
    capture: &StatementCapture,
    metrics: &metrics_exporter_prometheus::PrometheusHandle,
    index: &CitationIndex,
    access: impl std::future::Future<Output = T>,
) -> (T, Cost) {
    let reads = files
        .server
        .bifrost_read_decision_count()
        .await
        .expect("read decisions count");
    let before = (index.counts(), metrics.render());
    capture.take();
    let value = access.instrument(tracing::info_span!(BUDGET)).await;
    let statements = capture.take();
    let after = (index.counts(), metrics.render());
    let bifrost_reads = files
        .server
        .bifrost_read_decision_count()
        .await
        .expect("read decisions count")
        - reads;
    let cost = Cost {
        counts: counts(
            after.0.extracted - before.0.extracted,
            after.0.storage_hit - before.0.storage_hit,
            after.0.memory_hit - before.0.memory_hit,
        ),
        gets: operations(&after.1, "get") - operations(&before.1, "get"),
        puts: operations(&after.1, "put") - operations(&before.1, "put"),
        statements: statements.len(),
        indexing_statements: statements
            .iter()
            .filter(|(span, _)| span.starts_with("verification.citation_index"))
            .count(),
        bifrost_reads,
    };
    (value, cost)
}

/// Index work is per document, never per unit, match, or citation, and
/// adds no SQL, Bifrost, or public HTTP work to source acquisition.
///
/// A text File of 1 line and one of 50, each cited on every line with its
/// exact quote, cost the same: a cold validation makes one lookup that
/// extracts, one index GET beyond the source read, and one PUT; a later
/// reader's validation is one memory hit with only the source read; no
/// statement runs inside an index lookup and the SQL and Bifrost reads of
/// both sizes are equal. A workspace evidence search over all 50 lines is
/// one memory hit with no storage or SQL work at all.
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
    let mut costs = Vec::new();
    for size in [1_u32, 50] {
        let lines: Vec<String> = (1..=size)
            .map(|line| format!("rule {line} of {size}"))
            .collect();
        let bytes = lines.join("\n").into_bytes();
        let slots = Arc::new(BTreeMap::from([(
            slot("policy"),
            files.put(&bytes, MediaFormat::Text).await,
        )]));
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
        let mut phases = Vec::new();
        for _ in ["cold", "warm"] {
            let evidence = files
                .reader(tenant, HostedLimits::default(), &index, &slots)
                .await;
            let (reasons, cost) =
                measured(&files, capture, &metrics, &index, evidence.validate(&cited)).await;
            assert_eq!(
                reasons.expect("classified"),
                vec![None; citations.len()],
                "every exact line quote is accepted"
            );
            phases.push(cost);
        }
        let [cold, warm] = <[Cost; 2]>::try_from(phases).expect("two phases");
        assert_eq!(cold.counts, counts(1, 0, 0), "{size}: one cold lookup");
        assert_eq!(warm.counts, counts(0, 0, 1), "{size}: one warm lookup");
        assert_eq!(
            (cold.gets - warm.gets, cold.puts, warm.puts),
            (1, 1, 0),
            "{size}: one index GET on the miss and one PUT on the cold build"
        );
        assert_eq!(
            (cold.indexing_statements, warm.indexing_statements),
            (0, 0),
            "{size}: indexing runs no SQL"
        );
        assert_eq!(cold.statements, warm.statements, "{size}");
        assert_eq!(cold.bifrost_reads, warm.bifrost_reads, "{size}");
        costs.push((cold, warm, slots));
    }
    let (large_cold, large_warm, large) = costs.pop().expect("50 units");
    let (small_cold, small_warm, _) = costs.pop().expect("1 unit");
    assert_eq!(small_cold, large_cold, "cold work does not grow with units");
    assert_eq!(small_warm, large_warm, "warm work does not grow with units");

    let evidence = files
        .reader(tenant, HostedLimits::default(), &index, &large)
        .await;
    let workspace = workspaces(HostedLimits::default())
        .open(
            &BTreeMap::from([(
                "/inputs/policy.txt".to_owned(),
                CallInput {
                    value: CallValue::Evidence(large[&slot("policy")].clone()),
                    sources: BTreeSet::from([slot("policy")]),
                },
            )]),
            &evidence,
        )
        .await
        .expect("the workspace opens");
    let (found, cost) = measured(
        &files,
        capture,
        &metrics,
        &index,
        blocking(move || {
            workspace.search(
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
        },
        "a search over every unit is one memory hit"
    );
}

/// Index infrastructure failures stay infrastructure: a storage write or
/// read that fails now is retryable and a starved process memory ledger is
/// busy, at the validator and the evidence view alike, never a rejected
/// citation; nothing partial is published, and the same access succeeds
/// once storage or memory recovers. An output over the retention budget is
/// still served, from storage, and a lowered page limit still refuses a
/// document whose roomier extraction is already stored.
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

    // A file where the index directory belongs fails the write.
    let blocked = files.index_dir(tenant);
    std::fs::create_dir_all(blocked.parent().expect("tenant dir")).expect("tenant dir");
    std::fs::write(&blocked, b"x").expect("blocking file");
    let evidence = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await;
    let failed = evidence.validate(&[&quoted]).await;
    assert!(
        matches!(failed, Err(BlockError::Retryable { .. })),
        "{failed:?}"
    );
    assert_eq!(index.counts(), IndexCounts::default());
    std::fs::remove_file(&blocked).expect("storage recovers");
    assert_eq!(
        evidence.validate(&[&quoted]).await.expect("classified"),
        [None]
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

    // Process memory too small for the index is busy at both consumers.
    let starved = Arc::new(CitationIndex::new(ByteLedger::new(1), u64::MAX));
    let evidence = files
        .reader(tenant, HostedLimits::default(), &starved, &slots)
        .await;
    let busy = evidence.validate(&[&quoted]).await;
    assert!(matches!(busy, Err(BlockError::Busy { .. })), "{busy:?}");
    let workspace = workspaces(HostedLimits::default())
        .open(&mounted_policy(&slots), &evidence)
        .await
        .expect("the workspace opens");
    let viewed = blocking(move || {
        workspace
            .read_evidence("/inputs/policy.pdf", 0, &EvidenceReferences::new())
            .map(|_| ())
    })
    .await;
    assert!(viewed.is_err(), "a starved evidence view is a host stop");
    assert_eq!(starved.counts(), IndexCounts::default());
    assert_eq!(files.index_objects(tenant).await, stored, "nothing new");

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
/// entry. An honest File's one object is named by the digest of its bytes.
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
    let substituted = b"refunds within 90 days";
    files
        .server
        .state()
        .storage
        .put_object(
            &wyrd_storage::tenant_path::validate_evidence(&stored, tenant)
                .expect("the recorded File location validates"),
            substituted.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the body is replaced");
    let slots = Arc::new(BTreeMap::from([(
        slot("policy"),
        file(claimed, MediaFormat::Text),
    )]));
    let reasons = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await
        .validate(&[&cite(
            "policy",
            Some(Locator::Lines { start: 1, end: 1 }),
            Some("90 days"),
        )])
        .await;
    assert!(
        !matches!(&reasons, Ok(reasons) if reasons == &[None]),
        "the substituted bytes are never cited: {reasons:?}"
    );
    assert_eq!(index.counts(), IndexCounts::default(), "no lookup ran");
    assert_eq!(files.index_objects(tenant).await, Vec::<String>::new());

    let honest = b"refunds within 14 days";
    let slots = Arc::new(BTreeMap::from([(
        slot("policy"),
        files.put(honest, MediaFormat::Text).await,
    )]));
    let reasons = files
        .reader(tenant, HostedLimits::default(), &index, &slots)
        .await
        .validate(&[&cite(
            "policy",
            Some(Locator::Lines { start: 1, end: 1 }),
            Some("14 days"),
        )])
        .await
        .expect("classified");
    assert_eq!(reasons, [None]);
    let objects = files.index_objects(tenant).await;
    let digest = Sha256Hex::digest(honest).to_string();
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
        admitted.is_err(),
        "another tenant cannot pin this tenant's File by its digest"
    );
    let cited = foreign
        .validate(&[&cite(
            "policy",
            Some(Locator::Lines { start: 1, end: 1 }),
            Some("14 days"),
        )])
        .await;
    assert!(
        !matches!(&cited, Ok(reasons) if reasons == &[None]),
        "another tenant cites nothing through the cached entry: {cited:?}"
    );
    assert_eq!(
        index.counts(),
        counts(1, 0, 0),
        "no lookup for the foreign caller"
    );
    assert_eq!(files.index_objects(other).await, Vec::<String>::new());
}

/// Simultaneous first uses of one document by its workspace evidence view
/// and the citation validator build it once, agree on its canonical units,
/// and leave no process memory charged once both are done.
///
/// Both start together behind one barrier on the blocking pool; nothing is
/// retained, so whichever is second reads the first one's stored object.
///
/// # Panics
/// Panics when the document is extracted twice, the consumers disagree, or
/// memory stays charged.
#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_consumers_build_one_document_once() {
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
    let workspace = workspaces(HostedLimits::default())
        .open(&mounted_policy(&slots), &evidence)
        .await
        .expect("the workspace opens");
    let start = Arc::new(std::sync::Barrier::new(2));
    let references = Arc::new(EvidenceReferences::new());
    let viewer = {
        let (start, references) = (Arc::clone(&start), Arc::clone(&references));
        blocking(move || {
            start.wait();
            workspace.read_evidence("/inputs/policy.pdf", 0, &references)
        })
    };
    let validator = {
        let (start, evidence) = (Arc::clone(&start), Arc::clone(&evidence));
        let runtime = tokio::runtime::Handle::current();
        blocking(move || {
            start.wait();
            runtime.block_on(evidence.validate(&[&cite(
                "policy",
                Some(Locator::Page(2)),
                Some(&marker),
            )]))
        })
    };
    let (viewed, validated) = tokio::join!(viewer, validator);
    assert_eq!(validated.expect("classified"), [None]);
    let viewed = viewed.expect("the evidence view reads");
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
    assert_eq!(index.counts(), counts(1, 2, 0));
    drop(viewed);
    assert_eq!(memory.used(), 0, "every index charge returned");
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
        let workspace = workspaces(HostedLimits::default())
            .open(&mounts, &evidence)
            .await
            .expect("the workspace opens");
        let references = Arc::new(EvidenceReferences::new());
        let paths: Vec<String> = mounts.keys().cloned().collect();
        let views = {
            let references = Arc::clone(&references);
            blocking(move || {
                let views: Vec<Value> = paths
                    .iter()
                    .map(|path| {
                        workspace
                            .read_evidence(path, 0, &references)
                            .unwrap_or_else(|error| panic!("{path}: {error:?}"))
                    })
                    .collect();
                (views, workspace)
            })
        };
        let (views, workspace) = views.await;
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

        let plain = blocking(move || {
            (
                workspace.read("/inputs/notes.txt", 0),
                workspace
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
