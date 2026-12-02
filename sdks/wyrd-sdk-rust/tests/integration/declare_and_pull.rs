//! A team registers its support desk Service graph and hydrates it to run
//! offline, through `Cards` and through the in-process CLI.

use std::path::{Path, PathBuf};

use serde_json::json;
use wyrd_ai::cards::{
    CardKind, CardRef, CardSelector, Cards, DeclarationReceipt, ListCardsRequest,
};
use wyrd_ai::cli::{self, SelectorArgs};
use wyrd_ai::state::{DeclareOptions, HydratedCard, WyrdState};
use wyrd_ai::{Card, Spec, VerificationVerdict};
use wyrd_testing::server::WyrdTestServer;

use crate::support::{Deployment, declare, declared, fixture, pull};

/// The support desk Service the stories register.
const DESK: &str = "cards/declare_and_pull/support-desk.yaml";

/// Register the artifact-bearing support Model, then the desk graph that
/// references it, and return both receipts in that order.
///
/// # Panics
/// Panics when a registration is refused.
async fn declare_desk(cards: &Cards) -> (DeclarationReceipt, DeclarationReceipt) {
    let model = declare(cards, "cards/declare_and_pull/support-model.yaml").await;
    (model, declare(cards, DESK).await)
}

/// The Service whose Agents declare their Prompt inline, by path and by
/// CardRef, beside an explicit `my_prompt` alias of the shared Prompt.
const PROMPT_DESK: &str = "cards/agent_prompt/prompt-desk.yaml";

/// Register the authored Prompt the ref-form Agent pins, then the prompt
/// desk, and return the desk's receipt.
///
/// # Panics
/// Panics when a registration is refused.
async fn declare_prompt_desk(cards: &Cards) -> DeclarationReceipt {
    declare(cards, "cards/agent_prompt/desk-prompt.yaml").await;
    declare(cards, PROMPT_DESK).await
}

/// Write an unversioned Agent named `name` whose inline Prompt sends
/// `message` into `dir`, and return its path.
///
/// # Panics
/// Panics when the file cannot be written.
fn inline_agent(dir: &Path, name: &str, message: &str) -> PathBuf {
    let path = dir.join(format!("{name}-{}.yaml", message.len()));
    std::fs::write(
        &path,
        format!(
            "apiVersion: wyrd/v1
kind: Agent
metadata:
  name: {name}
spec:
  prompt:
    provider: openai
    model: gpt-4o
    messages:
      - role: user
        content: {message}
  execution_route:
    kind: native
"
        ),
    )
    .expect("inline agent writes");
    path
}

/// Register the inline Agent `name` sending `message` and return the exact
/// references the receipt records for the Agent and its Prompt.
///
/// # Panics
/// Panics when registration is refused or records either Card missing.
async fn declare_inline(
    cards: &Cards,
    dir: &Path,
    name: &str,
    message: &str,
) -> (CardRef, CardRef) {
    let receipt = cards
        .declare_from_path(inline_agent(dir, name, message))
        .await
        .expect("inline agent registers");
    (
        declared(&receipt, name),
        declared(&receipt, &format!("{name}-prompt")),
    )
}

/// The Prompt reference the registry persisted in Agent `agent`'s spec.
///
/// # Panics
/// Panics when the Agent cannot be read or pins no Card reference.
async fn persisted_prompt(cards: &Cards, agent: &CardRef) -> CardRef {
    let card = cards
        .get(CardSelector::exact(agent.clone()))
        .await
        .expect("agent reads");
    let Spec::Agent(spec) = card.spec else {
        panic!("{agent} is an Agent");
    };
    spec.prompt
        .as_card_ref()
        .expect("the persisted Agent pins a registered Prompt")
        .clone()
}

/// The CLI selector naming the Service `name` at 1.0.0.
fn service_selector(name: &str) -> SelectorArgs {
    SelectorArgs {
        kind: Some("Service".to_owned()),
        name: Some(name.to_owned()),
        version: Some("1.0.0".to_owned()),
        uid: None,
    }
}

/// The hydrated desk loads offline with its agent and the Model's artifact
/// bytes exactly as checked in.
///
/// # Panics
/// Panics when registration, hydration, or an offline read differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn service_graph_declares_and_pulls() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let (_, desk) = declare_desk(&cards).await;

    let bundle = pull(&cards, &desk.root).await;

    let state = WyrdState::from_path(bundle.path().join("bundle")).expect("bundle loads offline");
    assert_eq!(state.root_ref(), &desk.root);
    assert_eq!(
        state.card("agent").expect("agent resolves").kind,
        CardKind::Agent
    );
    assert_eq!(
        std::fs::read(
            bundle
                .path()
                .join("bundle/cards/model/artifacts/support-model.bin")
        )
        .expect("artifact reads"),
        std::fs::read(fixture("cards/declare_and_pull/support-model.bin")).expect("fixture reads")
    );
    deployment.shutdown().await;
}

/// The docsite Quickstart's Service file, which references its Verifier file.
const QUICKSTART: &str = "../examples/setup-check/support-reply.yaml";

/// Declare `path` as `client` with the state kept private.
///
/// # Errors
/// As `WyrdState::declare_with`.
async fn declare_state(
    path: &Path,
    client: wyrd_ai::WyrdClient,
) -> Result<WyrdState, wyrd_ai::WyrdError> {
    WyrdState::declare_with(
        path,
        DeclareOptions {
            client: Some(client),
            ..DeclareOptions::default()
        },
    )
    .await
}

/// One `WyrdState::declare_with` call turns the Quickstart's authored files
/// into a state that judges a passing and a failing answer; a rerun keeps
/// its identities, a pinned version with changed content, a broken reference
/// and a reader are refused with their catalog codes, and an artifact-bearing
/// graph declares into a ready state or into a caller-owned bundle that loads
/// offline.
///
/// # Panics
/// Panics when a declaration, verification, or refusal differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn declares_ready_verification_state() {
    let deployment =
        Deployment::start_with(WyrdTestServer::builder().with_verification_runtime_for_test())
            .await;
    let quickstart = fixture(QUICKSTART);

    let state = declare_state(&quickstart, deployment.admin())
        .await
        .expect("the Quickstart declares");
    let run = state.run();
    let passed = run
        .observe()
        .verify(
            "no-refund-promise",
            json!("Your refund request is approved."),
        )
        .await
        .expect("the passing reply is judged");
    let failed = run
        .observe()
        .verify("no-refund-promise", json!("You have a guaranteed refund."))
        .await
        .expect("the failing reply is judged");
    assert_eq!(state.root_ref().kind, CardKind::Service);
    assert_eq!(state.root_ref().name.as_str(), "support-reply");
    assert_eq!(passed.outcome.verdict, VerificationVerdict::Passed);
    assert_eq!(failed.outcome.verdict, VerificationVerdict::Failed);
    assert_eq!(passed.verifier.name.as_str(), "no-refund-promise");
    assert_eq!(passed.verifier, failed.verifier);

    let again = declare_state(&quickstart, deployment.admin())
        .await
        .expect("the unchanged Quickstart declares again");
    assert_eq!(again.root_ref(), state.root_ref());

    let edited = tempfile::tempdir().expect("edit directory creates");
    for file in ["support-reply.yaml", "no-refund-promise.yaml"] {
        let source = std::fs::read_to_string(quickstart.with_file_name(file)).expect("reads");
        std::fs::write(
            edited.path().join(file),
            source.replace("expected: guaranteed refund", "expected: guaranteed"),
        )
        .expect("writes");
    }
    let drift = declare_state(
        &edited.path().join("support-reply.yaml"),
        deployment.admin(),
    )
    .await
    .expect_err("changed content at the same version is refused");
    assert_eq!(drift.code(), "WYRD_REGISTRY_409_SPEC_DRIFT");

    std::fs::remove_file(edited.path().join("no-refund-promise.yaml")).expect("removes");
    let missing = declare_state(
        &edited.path().join("support-reply.yaml"),
        deployment.admin(),
    )
    .await
    .expect_err("a missing referenced file is refused");
    assert_eq!(missing.code(), "WYRD_LOADER_400_INVALID_ENVELOPE");

    let reader = deployment.client(&deployment.scoped_key("card_reader", &["cards:read"]).await);
    let refused = declare_state(&quickstart, reader)
        .await
        .expect_err("a reader cannot declare");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let cards = deployment.cards().await;
    let (_, desk) = declare_desk(&cards).await;
    let ready = declare_state(&fixture(DESK), deployment.admin())
        .await
        .expect("the artifact-bearing desk declares");
    assert_eq!(ready.root_ref(), &desk.root);
    assert_eq!(
        ready.card("model").expect("model resolves").kind,
        CardKind::Model
    );

    let kept = tempfile::tempdir().expect("bundle directory creates");
    let bundle = kept.path().join("bundle");
    let retained = WyrdState::declare_with(
        fixture(DESK),
        DeclareOptions {
            client: Some(deployment.admin()),
            bundle_dir: Some(bundle.clone()),
        },
    )
    .await
    .expect("the desk declares into the caller's bundle");
    drop(retained);
    deployment.shutdown().await;
    let offline = WyrdState::from_path(&bundle).expect("the kept bundle loads offline");
    assert_eq!(offline.root_ref(), &desk.root);
    assert_eq!(
        std::fs::read(bundle.join("cards/model/artifacts/support-model.bin"))
            .expect("artifact reads"),
        std::fs::read(fixture("cards/declare_and_pull/support-model.bin")).expect("fixture reads")
    );
}

/// The latest Active version of the registered desk resolves to its exact
/// reference, and a name never registered is not found.
///
/// # Panics
/// Panics when the resolve fails or differs, or the unknown name is not
/// refused with the not-found code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn latest_version_resolves_to_the_declared_card() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let (_, desk) = declare_desk(&cards).await;

    let latest = cards
        .resolve_latest(
            CardKind::Service,
            "support-desk".parse().expect("name parses"),
        )
        .await
        .expect("the latest desk resolves");
    let refused = cards
        .resolve_latest(
            CardKind::Service,
            "never-registered".parse().expect("name parses"),
        )
        .await
        .expect_err("an unregistered name is refused");

    assert_eq!(latest, desk.root);
    assert_eq!(refused.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND");
    deployment.shutdown().await;
}

/// A Card list names what each listed Service is from its description,
/// in the same page read; a Card of any other kind lists none.
///
/// # Panics
/// Panics when a list fails or a description differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_listed_service_names_its_description() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    declare_desk(&cards).await;
    let listed = |kind: CardKind, name: &str| ListCardsRequest {
        kind: Some(kind),
        name: Some(name.parse().expect("name parses")),
        version_range: None,
        status: None,
        filter: None,
        include_prerelease: false,
        limit: None,
        cursor: None,
        order: None,
    };

    let desk = cards
        .list(listed(CardKind::Service, "support-desk"))
        .await
        .expect("the desk lists");
    let model = cards
        .list(listed(CardKind::Model, "support-model"))
        .await
        .expect("the model lists");

    assert_eq!(desk.items[0].description.as_deref(), Some("Support agent"));
    assert_eq!(model.items[0].description, None);
    deployment.shutdown().await;
}

/// Registering the unchanged graph again keeps its root. The desk's only
/// binding has no schedule Trigger, so no binding is projected either time.
///
/// # Panics
/// Panics when the second registration or a read differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn declaring_the_graph_again_is_idempotent() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let (_, desk) = declare_desk(&cards).await;

    let again = declare(&cards, DESK).await;

    assert_eq!(again.root, desk.root);
    let status = cards
        .get(CardSelector::exact(again.root))
        .await
        .expect("desk reads")
        .status
        .expect("the desk serves status");
    assert_eq!(status.verification, None);
    deployment.shutdown().await;
}

/// `cards.get` returns each of the seven kinds the fixtures register as its
/// typed spec.
///
/// # Panics
/// Panics when a read fails or a kind or typed field differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn cards_get_returns_every_kind_typed() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let baseline = declare(&cards, "cards/latency_baseline/latency-baseline.yaml").await;
    let (model, desk) = declare_desk(&cards).await;

    let mut read = Vec::new();
    for receipt in [&baseline, &model, &desk] {
        for outcome in &receipt.outcomes {
            read.push(
                cards
                    .get(CardSelector::exact(outcome.card_ref.clone()))
                    .await
                    .expect("registered Card reads"),
            );
        }
    }

    let mut kinds = read
        .iter()
        .map(|card| card.kind.clone())
        .collect::<Vec<_>>();
    kinds.sort();
    let mut expected = vec![
        CardKind::Agent,
        CardKind::Data,
        CardKind::Model,
        CardKind::Operator,
        CardKind::Prompt,
        CardKind::Service,
        CardKind::Verifier,
    ];
    expected.sort();
    assert_eq!(kinds, expected);
    assert!(read.iter().any(|card| matches!(
        &card.spec,
        Spec::Data(data) if data.stats.row_count == Some(100)
    )));
    deployment.shutdown().await;
}

/// A Model whose artifact lists no digest registers, and the server records
/// the artifact hash it computed.
///
/// # Panics
/// Panics when registration is refused or records no artifact hash.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn artifact_without_digest_declares() {
    let deployment = Deployment::start().await;

    let model = declare(
        &deployment.cards().await,
        "cards/declare_and_pull/support-model.yaml",
    )
    .await;

    assert_eq!(model.root.kind, CardKind::Model);
    assert!(model.outcomes[0].artifact_hash.is_some());
    deployment.shutdown().await;
}

/// An artifact whose declared digest does not match its bytes is refused.
///
/// # Panics
/// Panics when registration succeeds or is refused with another code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn wrong_artifact_digest_is_refused() {
    let deployment = Deployment::start().await;

    let refused = deployment
        .cards()
        .await
        .declare_from_path(&fixture("invalid/wrong-artifact-digest/support-model.yaml"))
        .await
        .expect_err("a wrong digest is refused");

    assert_eq!(refused.code(), "WYRD_REGISTRY_400_MANIFEST_HASH_MISMATCH");
    deployment.shutdown().await;
}

/// A Card of a retired kind is refused at registration.
///
/// # Panics
/// Panics when registration succeeds or is refused with another code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn retired_card_kind_is_refused() {
    let deployment = Deployment::start().await;

    let refused = deployment
        .cards()
        .await
        .declare_from_path(&fixture("invalid/retired-drift-kind.yaml"))
        .await
        .expect_err("a retired kind is refused");

    assert_eq!(refused.code(), "WYRD_LOADER_400_INVALID_ENVELOPE");
    deployment.shutdown().await;
}

/// A caller holding only `cards:read` cannot register the graph.
///
/// # Panics
/// Panics when the registration succeeds or is refused with another code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn reader_cannot_declare_cards() {
    let deployment = Deployment::start().await;
    declare_desk(&deployment.cards().await).await;
    let reader = Cards::connect_with(
        &deployment.client(&deployment.scoped_key("card_reader", &["cards:read"]).await),
    )
    .await
    .expect("handle connects");

    let refused = reader
        .declare_from_path(&fixture(DESK))
        .await
        .expect_err("a reader cannot register");

    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    deployment.shutdown().await;
}

/// `wyrd declare`, `wyrd get`, and `wyrd pull`, run in process as the
/// administrator, declare the same graph, read its one root envelope, and
/// pull a loadable bundle.
///
/// # Panics
/// Panics when a CLI command fails or the bundle differs from the graph.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn cli_declare_get_and_pull_round_trip_the_graph() {
    let deployment = Deployment::start().await;
    let (_, desk) = declare_desk(&deployment.cards().await).await;
    let dir = tempfile::tempdir().expect("bundle directory creates");
    let bundle = dir.path().join("bundle");

    let declared = cli::declare(&fixture(DESK), Some(deployment.admin()))
        .await
        .expect("declare succeeds");
    let envelope = cli::get(&service_selector("support-desk"), Some(deployment.admin()))
        .await
        .expect("get reads the envelope");
    let summary = cli::pull(
        &service_selector("support-desk"),
        &bundle,
        false,
        Some(deployment.admin()),
    )
    .await
    .expect("pull publishes the bundle");

    assert_eq!(declared.root, desk.root);
    assert_eq!(envelope.metadata.uid, desk.root.uid);
    assert_eq!(summary.root, desk.root);
    assert_eq!(
        WyrdState::from_path(&bundle)
            .expect("bundle loads")
            .root_ref(),
        &desk.root
    );
    deployment.shutdown().await;
}

/// A CLI command the server refuses raises `WyrdError` with its catalog code.
///
/// # Panics
/// Panics when the command succeeds or is refused with another code.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn refused_cli_command_raises_its_catalog_code() {
    let deployment = Deployment::start().await;
    let dir = tempfile::tempdir().expect("bundle directory creates");

    let refused = cli::pull(
        &service_selector("no-such-service"),
        &dir.path().join("bundle"),
        false,
        Some(deployment.admin()),
    )
    .await
    .expect_err("an unknown Service is refused");

    assert_eq!(refused.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND");
    deployment.shutdown().await;
}

/// The portable Prompt spec `portable-prompt.yaml` and the inline Agent
/// prompt author, as JSON.
fn portable_spec() -> serde_json::Value {
    serde_json::json!({
        "provider": "anthropic",
        "model": "claude-sonnet-4-5",
        "system": "You answer for ${team}.",
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "${question}" },
            { "type": "image", "source": "${media:photo}" },
            { "type": "image", "source": { "type": "base64", "mime_type": "image/png", "data": "iVBORw0KGgo=" } },
            { "type": "document", "source": "${media:__wyrd_media_0}" },
        ] }],
        "settings": { "temperature": 0.2, "max_output_tokens": 256 },
        "response_format": {
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"],
        },
    })
}

/// The native Prompt spec `native-prompt.yaml` authors, as JSON.
fn native_spec() -> serde_json::Value {
    serde_json::json!({
        "provider": "openai",
        "model": "gpt-4o",
        "format": "chat_completion",
        "body": {
            "messages": [{ "role": "user", "content": "Summarize {{ticket}}." }],
            "seed": 123,
            "future_knob": { "enabled": true },
        },
    })
}

/// The authored JSON of `card`'s spec.
///
/// # Panics
/// Panics when the Card does not serialize.
fn authored_spec(card: &Card) -> serde_json::Value {
    serde_json::to_value(card).expect("Card serializes")["spec"].clone()
}

/// The sorted variables and response schema a Prompt Card derives from its
/// authored text, `None` for a text response.
///
/// # Panics
/// Panics when the Card is not a Prompt or its response type does not
/// serialize.
fn derived(card: &Card) -> (Vec<String>, Option<serde_json::Value>) {
    let Spec::Prompt(prompt) = &card.spec else {
        panic!("the Card is a Prompt");
    };
    let mut variables = prompt.prompt.variables.clone();
    variables.sort();
    let response = serde_json::to_value(&prompt.prompt.response_type).expect("response serializes");
    (variables, response["json_schema"].get("schema").cloned())
}

/// Portable and native Prompts, standalone and inline in an Agent, register,
/// read back, re-declare idempotently, and pull exactly as authored with
/// the same spec hash, which is the authored spec's canonical hash, and the
/// same derived variables and response schema; each inline Agent Prompt
/// registers as the Agent's own `<agent>-prompt` Card the hydrated Agent
/// navigates to; a Prompt carrying a removed field is refused before
/// registration.
///
/// # Panics
/// Panics when a round trip changes the authored form, hash, or derived
/// metadata, a re-registration mints a new reference, or the removed field is
/// accepted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn prompt_forms_round_trip_as_authored() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let fixture_path = "cards/declare_and_pull/authored-prompts.yaml";
    let receipt = declare(&cards, fixture_path).await;
    let again = declare(&cards, fixture_path).await;
    let bundle = pull(&cards, &receipt.root).await;
    let state = WyrdState::from_path(bundle.path().join("bundle")).expect("bundle loads offline");
    let answer_schema = Some(portable_spec()["response_format"].clone());
    let forms = [
        (
            "portable-prompt",
            portable_spec(),
            vec!["question", "team"],
            answer_schema.clone(),
        ),
        ("native-prompt", native_spec(), vec!["ticket"], None),
        (
            "inline-prompt-agent-prompt",
            portable_spec(),
            vec!["question", "team"],
            answer_schema,
        ),
        (
            "inline-native-prompt-agent-prompt",
            native_spec(),
            vec!["ticket"],
            None,
        ),
    ];

    assert_eq!(
        again.root, receipt.root,
        "the graph re-registers idempotently"
    );
    for (alias, prompt) in [
        ("agent", "inline-prompt-agent-prompt"),
        ("native-agent", "inline-native-prompt-agent-prompt"),
    ] {
        assert_eq!(
            state.agent(alias).expect("agent hydrates").prompt_ref(),
            &declared(&receipt, prompt),
            "{alias} navigates to its registered inline Prompt"
        );
    }
    for (name, authored, variables, schema) in forms {
        let card_ref = declared(&receipt, name);
        let read = cards
            .get(CardSelector::exact(card_ref.clone()))
            .await
            .expect("registered Card reads");
        let alias = &state.aliases_for(&card_ref).expect("the Prompt hydrates")[0];
        let hydrated = state.card(alias).expect("the Prompt hydrates");

        assert_eq!(authored_spec(&read), authored, "{name} reads as authored");
        assert_eq!(
            authored_spec(hydrated),
            authored,
            "{name} hydrates as authored"
        );
        assert_eq!(
            read.metadata.spec_hash,
            Some(read.spec.canonical_hash().expect("the spec hashes")),
            "{name} reads with its authored spec's hash"
        );
        assert_eq!(
            hydrated.metadata.spec_hash, read.metadata.spec_hash,
            "{name} hydrates with its registered hash"
        );
        let expected = (
            variables.into_iter().map(String::from).collect::<Vec<_>>(),
            schema,
        );
        assert_eq!(
            derived(&read),
            expected,
            "{name} reads its derived metadata"
        );
        assert_eq!(
            derived(hydrated),
            expected,
            "{name} hydrates its derived metadata"
        );
        assert_eq!(
            declared(&again, name),
            declared(&receipt, name),
            "{name} keeps its reference"
        );
    }

    let refused = cards
        .declare_from_path(&fixture("invalid/prompt-with-removed-fields.yaml"))
        .await
        .expect_err("a removed Prompt field is refused");
    assert_eq!(refused.code(), "WYRD_LOADER_400_INVALID_ENVELOPE");
    deployment.shutdown().await;
}
/// An inline Prompt registers as its own `<agent>-prompt` Card that replay
/// reuses, changed content versions while older Agents stay pinned, and
/// another Agent never shares; an independently authored line of the same
/// name and another tenant keep their own Cards; path and CardRef Prompts
/// keep their authored identity, and the generated Prompt hydrates without a
/// Service component.
///
/// # Panics
/// Panics when a registration, read, or hydration differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn agent_prompt_declaration_identity() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let dir = tempfile::tempdir().expect("fixture directory creates");

    let (agent, prompt) =
        declare_inline(&cards, dir.path(), "first-agent", "Answer briefly.").await;
    let replay = declare_inline(&cards, dir.path(), "first-agent", "Answer briefly.").await;
    let (changed_agent, changed_prompt) =
        declare_inline(&cards, dir.path(), "first-agent", "Answer at length.").await;
    let (_, other_prompt) =
        declare_inline(&cards, dir.path(), "second-agent", "Answer briefly.").await;

    assert_eq!(prompt.kind, CardKind::Prompt);
    assert_eq!(persisted_prompt(&cards, &agent).await, prompt);
    assert_eq!(replay, (agent.clone(), prompt.clone()));
    assert_ne!(changed_prompt.version, prompt.version);
    assert_eq!(
        persisted_prompt(&cards, &changed_agent).await,
        changed_prompt
    );
    assert_eq!(persisted_prompt(&cards, &agent).await, prompt);
    assert_eq!(other_prompt.name.as_str(), "second-agent-prompt");
    assert_ne!(other_prompt.uid, prompt.uid);

    let authored = dir.path().join("clash-agent-prompt.yaml");
    std::fs::write(
        &authored,
        "apiVersion: wyrd/v1
kind: Prompt
metadata:
  name: clash-agent-prompt
  version: 1.0.0
spec:
  provider: openai
  model: gpt-4o
  messages:
    - role: user
      content: Authored independently.
",
    )
    .expect("authored prompt writes");
    let independent = cards
        .declare_from_path(&authored)
        .await
        .expect("authored prompt registers");
    let (_, clash) = declare_inline(&cards, dir.path(), "clash-agent", "Answer briefly.").await;
    assert_ne!(clash.version, independent.root.version);
    assert_ne!(clash.uid, independent.root.uid);

    let tenant = Cards::connect_with(
        &deployment.client(&deployment.other_tenant_admin("prompt-tenant").await),
    )
    .await
    .expect("handle connects");
    let (_, foreign) = declare_inline(&tenant, dir.path(), "first-agent", "Answer briefly.").await;
    assert_ne!(foreign.uid, prompt.uid);
    assert_eq!(
        cards
            .get(CardSelector::exact(foreign))
            .await
            .expect_err("another tenant's Prompt is invisible")
            .code(),
        "WYRD_REGISTRY_400_CARD_REF_UID_NOT_RESOLVABLE_HERE"
    );

    let desk = declare_prompt_desk(&cards).await;
    let authored = declared(&desk, "desk-prompt");
    let inline = declared(&desk, "inline-agent-prompt");
    assert_eq!(authored.version.to_string(), "1.0.0");
    for (name, expected) in [
        ("path-agent", &authored),
        ("ref-agent", &authored),
        ("inline-agent", &inline),
    ] {
        assert_eq!(
            &persisted_prompt(&cards, &declared(&desk, name)).await,
            expected
        );
    }
    let bundle = pull(&cards, &desk.root).await;
    let state = WyrdState::from_path(bundle.path().join("bundle")).expect("bundle loads");
    let aliases = state
        .aliases_for(&inline)
        .expect("the generated Prompt hydrates");
    assert_eq!(
        state
            .prompt(&aliases[0])
            .expect("the generated Prompt reads")
            .as_card_ref()
            .expect("prompt identity is valid"),
        inline
    );
    deployment.shutdown().await;
}

/// Every Agent of the hydrated prompt desk navigates offline to its
/// registered Prompt Card; path and CardRef forms agree with the explicit
/// `my_prompt` alias, generic lookup returns kind-appropriate Cards, and
/// unknown or mismatched aliases are refused with stable codes.
///
/// # Panics
/// Panics when registration, hydration, a read, or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn pulled_agent_prompt_card_navigation() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let desk = declare_prompt_desk(&cards).await;
    let bundle = pull(&cards, &desk.root).await;
    deployment.shutdown().await;

    let state = WyrdState::from_path(bundle.path().join("bundle")).expect("bundle loads offline");
    let explicit = state.prompt("my_prompt").expect("explicit alias reads");
    let explicit_ref = explicit.as_card_ref().expect("prompt identity is valid");
    assert_eq!(explicit_ref, declared(&desk, "desk-prompt"));
    for (alias, prompt) in [
        ("inline_agent", "inline-agent-prompt"),
        ("path_agent", "desk-prompt"),
        ("ref_agent", "desk-prompt"),
    ] {
        let agent = state.agent(alias).expect("agent reads");
        let card = agent.prompt();
        assert_eq!(
            card.as_card_ref().expect("prompt identity is valid"),
            declared(&desk, prompt)
        );
        assert_eq!(agent.prompt_ref(), &declared(&desk, prompt));
        let Ok(HydratedCard::Agent(generic)) = state.get(alias) else {
            panic!("{alias} is looked up as an Agent");
        };
        assert!(std::ptr::eq(generic.prompt(), card));
    }
    assert!(std::ptr::eq(
        state.agent("path_agent").expect("agent reads").prompt(),
        explicit
    ));
    assert!(
        matches!(state.get("my_prompt"), Ok(HydratedCard::Prompt(card)) if std::ptr::eq(card, explicit))
    );
    assert_eq!(
        state
            .get("missing")
            .err()
            .expect("unknown alias is refused")
            .code(),
        "WYRD_SDK_404_UNKNOWN_ALIAS"
    );
    assert_eq!(
        state
            .agent("my_prompt")
            .err()
            .expect("a Prompt is not an Agent")
            .code(),
        "WYRD_SDK_400_CARD_KIND_MISMATCH"
    );
}

/// A Card is identified by its tenant, kind, name, and version alone: the
/// declared root renders as `Kind/name@version#uid`, resolves by name and by
/// exact reference, lists without a space, and every removed space form is
/// refused.
///
/// # Panics
/// Panics when registration or a read differs, or a removed form is accepted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn flat_card_identity_round_trip() {
    let deployment = Deployment::start().await;
    let cards = deployment.cards().await;
    let (_, desk) = declare_desk(&cards).await;
    let root = desk.root.clone();
    let uid = root.uid.clone().expect("the receipt pins the root uid");

    assert_eq!(
        root.to_string(),
        format!("Service/support-desk@1.0.0#{uid}")
    );
    assert_eq!(
        root.to_string()
            .parse::<CardRef>()
            .expect("canonical text parses"),
        root
    );
    let named = cards
        .get(
            CardSelector::named(
                CardKind::Service,
                "support-desk".parse().expect("name parses"),
            )
            .with_version("1.0.0".parse().expect("version parses")),
        )
        .await
        .expect("the desk reads by name");
    let exact = cards
        .get(CardSelector::exact(root.clone()))
        .await
        .expect("the desk reads by exact reference");
    assert_eq!(named, exact);
    assert_eq!(
        serde_json::to_value(&exact.metadata)
            .expect("metadata serializes")
            .get("space"),
        None
    );
    let listed = cards
        .list(ListCardsRequest {
            kind: Some(CardKind::Service),
            name: Some("support-desk".parse().expect("name parses")),
            version_range: None,
            status: None,
            filter: None,
            include_prerelease: false,
            limit: None,
            cursor: None,
            order: None,
        })
        .await
        .expect("the desk lists");
    assert_eq!(listed.items.len(), 1);

    assert!(
        "default/Service/support-desk@1.0.0"
            .parse::<CardRef>()
            .is_err()
    );
    assert!(
        serde_json::from_value::<CardRef>(json!({
            "kind": "Service", "space": "default", "name": "support-desk", "version": "1.0.0"
        }))
        .is_err()
    );
    let dir = tempfile::tempdir().expect("fixture directory creates");
    let spaced = dir.path().join("spaced.yaml");
    std::fs::write(
        &spaced,
        "apiVersion: wyrd/v1
kind: Prompt
metadata:
  name: spaced
  space: default
  version: 1.0.0
spec:
  provider: openai
  model: gpt-4o
  messages:
    - role: user
      content: hi
",
    )
    .expect("spaced card writes");
    let refused = cards
        .declare_from_path(&spaced)
        .await
        .expect_err("a Card naming a space is refused");
    assert_eq!(refused.code(), "WYRD_LOADER_400_INVALID_ENVELOPE");
    assert!(
        format!("{refused:?}").contains("unknown field `space`"),
        "{refused:?}"
    );
    deployment.shutdown().await;
}
