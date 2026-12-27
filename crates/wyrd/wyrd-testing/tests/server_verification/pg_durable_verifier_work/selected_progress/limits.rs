//! What an execution may record, and what happens at that limit.

use std::borrow::Cow;

use axum::http::StatusCode;
use serde_json::{Value, json};
use vala_verify_history::{Candidate, Chain, Extent, FRAME_BYTES, Fact, Facts, HistoryKey};
use wiremock::{Request as ModelRequest, ResponseTemplate};
use wyrd_client::cards::Cards;
use wyrd_loader::{build_declaration_input, load};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_testing::Bootstrap;

use super::{Site, agent_turn};
use crate::pg_citation_index::{completion, tool_call, tool_results};
use crate::pg_hosted_artifacts::client;
use crate::pg_verification_routes::{DOCUMENT, enqueue, execution_id, upload_file};

/// The stable failure of an execution that may record nothing more.
const EXHAUSTED: &str = "execution_history_exhausted";

/// An Agent call that opens the Artifact files `files` one after another.
fn opener(card: &CardRef, files: &[&str]) -> Value {
    let plan: Vec<Value> = files
        .iter()
        .map(|path| json!({"card": card, "path": path}))
        .collect();
    json!({
        "execution_route": {"kind": "wyrd_gateway", "deployment": "openai"},
        "tool_names": ["artifacts.open"],
        "run_config": {"max_iterations": 4},
        "prompt": {
            "provider": "openai",
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": format!("OPEN:{}", json!(plan))}],
            "response_format": "verdict",
        },
    })
}

/// The model's answer to `request`: it opens each file its prompt names, one
/// a turn, then judges.
fn opening(request: &ModelRequest) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let plan: Vec<Value> = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_str())
        .find_map(|text| serde_json::from_str(text.strip_prefix("OPEN:")?).ok())
        .unwrap_or_default();
    let opened = tool_results(&body);
    if let Some(file) = plan.get(opened.len()) {
        return tool_call(
            "artifacts.open",
            &json!({"source": {"artifact": file}, "selection": {"text": {}}}),
        );
    }
    let read = opened.iter().filter(|it| it.to_string().contains("said"));
    let verdict = json!({
        "outcome": if read.count() == plan.len() { "passed" } else { "failed" },
        "reason": "every file was opened",
        "citations": [],
    });
    completion(json!({"role": "assistant", "content": verdict.to_string()}))
}

impl Site {
    /// Register one Artifact of `files`, each saying its own name.
    ///
    /// # Panics
    /// Panics when the writer, the files or the registration fails.
    async fn artifact(&self, files: &[&str]) -> CardRef {
        let temp = tempfile::tempdir().expect("a workspace");
        let mut card = "apiVersion: wyrd/v1\nkind: Artifact\nmetadata:\n  \
             name: limits-files\n  version: 1.0.0\nartifacts:\n"
            .to_owned();
        for file in files {
            std::fs::write(temp.path().join(file), format!("{file} said so\n")).expect("it writes");
            for line in [
                "  - relative_path: ",
                file,
                "\n    content_type: text/plain\n",
            ] {
                card.push_str(line);
            }
        }
        card.push_str("spec:\n  artifact_kind: dataset\n");
        let path = temp.path().join("files.yaml");
        std::fs::write(&path, card).expect("the Card writes");
        let input = build_declaration_input(load(&path).expect("the Card loads"))
            .expect("a registration input");
        let Bootstrap::User { jwt, .. } = self
            .server
            .bootstrap_user("limits-writer", &["editor"])
            .await
            .expect("the writer bootstraps")
        else {
            panic!("a user bootstraps");
        };
        let client = client(self.server.base_url().expect("a bound server"), &jwt);
        let cards = Cards::connect_with(&client).await.expect("it connects");
        Box::pin(cards.declare(&input))
            .await
            .expect("the Artifact registers")
            .root
    }

    /// History frames stored for every execution, once everything staged is.
    ///
    /// # Panics
    /// Panics when the history cannot be published or read.
    async fn stored(&self) -> usize {
        self.server
            .flush_bifrost()
            .await
            .expect("history publishes");
        let sql = "SELECT digest FROM bifrost.verification.execution_history".to_owned();
        let tenant = self.server.data_tenant_id();
        let frames = self.server.retained_system_records(tenant, sql).await;
        frames.expect("history reads").len()
    }

    /// Submit `spec`, registered as `name`, over one `answer`, and return the
    /// status and body.
    ///
    /// # Panics
    /// Panics when the Verifier does not register.
    async fn offer(&self, name: &str, spec: &Value, answer: Value) -> (StatusCode, Value) {
        let verifier = self.server.verification_fixture().await.expect("a fixture");
        let verifier = verifier.verifier(name, spec).await.expect("it registers");
        let request = json!({
            "verifier_card_uid": verifier,
            "card_uid": self.service,
            "inputs": {"answer": answer},
        });
        enqueue(&self.server, &self.editor, &request, None).await
    }
}

/// Every kind of hosted block runs in an execution whose history is limited:
/// an extraction, code, two concurrent Agents that both read one file and
/// each another, and Agent and code checks. The outcome holds every file they
/// read once.
///
/// # Panics
/// Panics when a block has no maximum and never runs, or the outcome lacks a
/// file or repeats one.
#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_block_runs_within_its_maximum() {
    let site = Site::start(opening).await;
    let files = site
        .artifact(&["shared.txt", "left.txt", "right.txt", "judged.txt"])
        .await;
    upload_file(&site.server, &site.editor, DOCUMENT).await;
    let agent = |id: &str, own: &str| {
        json!({"id": id, "action": {"kind": "agent",
               "agent": opener(&files, &["shared.txt", own])}})
    };
    let spec = json!({
        "inputs": {"answer": {"type": "media", "formats": ["json"]}},
        "steps": [
            {"id": "read", "action": {"kind": "extract", "from": "inputs.answer"}},
            {"id": "double", "depends_on": ["read"], "action": {
                "kind": "code", "entrypoint": "f",
                "source": {"inline": "def f(x):\n    return {'twice': x * 2}\n"},
                "inputs": {"x": "steps.read.output.value.answer"}}},
            agent("left", "left.txt"),
            agent("right", "right.txt"),
        ],
        "requirements": [
            {"id": "doubled", "statement": "It is two.",
             "check": {"kind": "assert", "path": "steps.double.output.twice",
                       "operator": "equals", "expected": 2}},
            {"id": "coded", "statement": "It is even.",
             "check": {"kind": "code", "entrypoint": "f",
                       "source": {"inline": "def f(x):\n    return {'outcome': 'passed' if x % 2 == 0 else 'failed', 'reason': 'its parity', 'citations': []}\n"},
                       "inputs": {"x": "steps.double.output.twice"}}},
            {"id": "judged", "statement": "It was read.",
             "check": {"kind": "agent", "agent": opener(&files, &["shared.txt", "judged.txt"])}},
        ],
    });
    let document = json!({"kind": "file", "sha256": Sha256Hex::digest(DOCUMENT).to_string(),
                          "size_bytes": DOCUMENT.len(), "format": "json"});
    let (status, accepted) = site.offer("limits-every-kind", &spec, document).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let execution = execution_id(&accepted);
    let worker = site.worker();
    let done = site.until(execution, |row| row.result_id.is_some()).await;
    worker.stop().await;
    let history = site.folded(execution, done.selected()).await;
    let outcome = history.state.terminal.expect("a selected outcome").outcome;
    assert_eq!(outcome.verdict, VerificationVerdict::Passed, "{outcome:?}");
    let mut read: Vec<_> = outcome
        .evidence
        .iter()
        .filter(|(slot, _)| slot.as_str().starts_with("consumed_"))
        .map(|(_, source)| {
            json!(source)["path"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    read.sort();
    assert_eq!(read, ["judged.txt", "left.txt", "right.txt", "shared.txt"]);
    site.server.shutdown().await.expect("the server stops");
}

/// A block whose answer is larger than its maximum ends the execution with
/// one stable failure, and nothing after it runs. A Verifier that could never
/// fit is refused before anything is queued.
///
/// # Panics
/// Panics when the answer is recorded, later work runs, the failure is
/// another one, or the impossible Verifier is queued.
#[tokio::test(flavor = "multi_thread")]
async fn work_past_a_maximum_ends_and_impossible_work_never_starts() {
    let site = Site::start(agent_turn).await;
    let after = json!({"id": "after", "depends_on": ["large"], "action": {"kind": "agent",
        "agent": {"execution_route": {"kind": "wyrd_gateway", "deployment": "openai"},
                  "prompt": {"provider": "openai", "model": "gpt-4o",
                             "messages": [{"role": "user", "content": "Report."}]}}}});
    let steps = |large: Value| {
        json!({
            "inputs": {"answer": {"type": "json"}},
            "steps": [large, after],
            "requirements": [{"id": "ran", "statement": "It ran.", "check": {
                "kind": "assert", "path": "steps.after.status",
                "operator": "equals", "expected": "succeeded"}}],
        })
    };
    let code = json!({"kind": "code", "entrypoint": "f",
        "source": {"inline": "def f(n):\n    return 'x' * (n * 1024 * 1024)\n"},
        "inputs": {"n": "inputs.answer"}});
    let one = json!({"kind": "json", "value": 1});

    let large = steps(json!({"id": "large", "action": code}));
    let (status, accepted) = site.offer("limits-large", &large, one.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let execution = execution_id(&accepted);
    let worker = site.worker();
    let ended = site.until(execution, |row| row.status == "errored").await;
    worker.stop().await;
    let history = site.folded(execution, ended.selected()).await;
    let failure = history.state.failure.expect("a selected failure");
    assert_eq!(failure.error.code, EXHAUSTED);
    assert!(history.chain.extent().bytes < 1024 * 1024, "it is recorded");
    assert_eq!(site.calls().await, 0, "work after it ran");
    assert_eq!(ended.result_id, None, "a failure is no judgment");

    let wide = steps(json!({"id": "large", "foreach": {"count": 25_000}, "action": code}));
    let (status, refused) = site.offer("limits-wide", &wide, one).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
    assert_eq!(refused["code"], "WYRD_VERIFICATION_413_INPUT_TOO_LARGE");
    assert_eq!(site.queued().await, 1, "impossible work is queued");
    site.server.shutdown().await.expect("the server stops");
}

/// The revision after `chain` that takes its history to exactly the bytes or
/// the facts ordinary work may record.
///
/// # Panics
/// Panics when that revision does not fit the whole limit.
fn filling(chain: &Chain, bytes: bool) -> Candidate {
    let turn = |length: usize| Fact::Turn {
        session: Cow::Borrowed("s"),
        turn: Cow::Owned(json!("x".repeat(length))),
    };
    let left = Extent::ORDINARY.less(chain.extent());
    let mut facts = Facts::new(&ByteLedger::new(u64::MAX));
    if bytes {
        let empty = Extent::encoded(&turn(0)).expect("it encodes");
        let prefix = size_of::<u64>() as u64;
        let header = Extent::fact(0).bytes - prefix;
        let headers = left.bytes.div_ceil(FRAME_BYTES as u64 + header) * header;
        let length = usize::try_from(left.bytes - headers - prefix - empty).expect("addressable");
        assert!(facts.capture_if(&turn(length), |added, _| added.bytes == left.bytes));
    } else {
        for _ in 0..left.facts {
            assert!(facts.capture_if(&turn(0), |_, _| true));
        }
    }
    chain.next(facts).expect("it fits the whole limit")
}

/// An execution whose stored history already holds every byte, or every fact,
/// ordinary work may record starts nothing more. It ends with the one stable
/// failure, which fits what was kept for it.
///
/// # Panics
/// Panics when the full history cannot be read, a model or tool is reached,
/// or the failure is another one or exceeds the limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_history_ends_without_starting_anything() {
    let site = Site::start(agent_turn).await;
    for bytes in [true, false] {
        let execution = site.submit().await;
        let input = site.row(execution).await;
        let full = filling(&site.folded(execution, input.selected()).await.chain, bytes);
        let used = full.chain().extent();
        if bytes {
            assert_eq!(used.bytes, 32 * 1024 * 1024 - 64 * 1024);
        } else {
            assert_eq!(used.facts, 49_999);
        }
        let frames: Vec<_> = full.frames().collect();
        for some in frames.chunks(32) {
            site.store(some).await;
        }
        site.repoint(execution, full.pointer()).await;

        let worker = site.worker();
        let ended = site.until(execution, |row| row.status == "errored").await;
        worker.stop().await;
        let history = site.folded(execution, ended.selected()).await;
        assert!(history.chain.extent().fits(Extent::LIMIT));
        let failure = history.state.failure.expect("a selected failure");
        assert_eq!(failure.error.code, EXHAUSTED);
        assert_eq!(history.state.invocations, [], "an effect started");
        assert_eq!(
            history.chain.key(),
            HistoryKey {
                execution,
                ..full.chain().key()
            }
        );
    }
    assert_eq!(site.calls().await, 0, "a model is reached");
    assert_eq!(site.tools().await, Vec::<String>::new(), "a tool runs");
    site.server.shutdown().await.expect("the server stops");
}

/// An input stored as several frames is staged whole or not at all. With one
/// staging slot free it is refused as pressure and queues nothing, while an
/// input of one frame still fits that slot; once slots are free again the
/// same key accepts it.
///
/// # Panics
/// Panics when part of it is staged or queued, the slot it held is lost, or
/// the retry is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_input_of_several_frames_waits_for_all_its_slots() {
    let site = Site::start(agent_turn).await;
    let request = |length: usize| {
        json!({
            "verifier_card_uid": site.release,
            "card_uid": site.service,
            "inputs": {"answer": {"kind": "json", "value": "x".repeat(length)}},
        })
    };
    site.server.flush_bifrost().await.expect("setup settles");
    let outbox = site.server.state().bifrost.scribe_outbox();
    let mut taken = Vec::new();
    while let Ok(slot) = outbox.reserve(1) {
        taken.push(slot);
    }
    assert!(taken.pop().is_some(), "one slot is free");

    let key = Some("limits-frames-0001");
    let large = request(3 * FRAME_BYTES);
    let (status, refused) = enqueue(&site.server, &site.editor, &large, key).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["code"], "WYRD_VERIFICATION_429_STAGING_FULL");
    assert_eq!(site.stored().await, 0, "part of a refused input is staged");
    let (status, small) = enqueue(&site.server, &site.editor, &request(1), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{small}");
    assert_eq!(site.stored().await, 1, "a staged frame is counted");
    assert_eq!(site.queued().await, 1, "only what was staged is queued");

    drop(taken);
    let (status, accepted) = enqueue(&site.server, &site.editor, &large, key).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let row = site.row(execution_id(&accepted)).await;
    let history = site.folded(execution_id(&accepted), row.selected()).await;
    assert!(history.chain.extent().bytes > 3 * FRAME_BYTES as u64);
    site.server.shutdown().await.expect("the server stops");
}
