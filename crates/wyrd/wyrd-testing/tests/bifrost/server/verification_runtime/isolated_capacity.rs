//! Direct and queued verification share hosted capacity charged only while
//! in use, end to end: `capacity-desk` is verified by one Verifier per
//! hosted resource (an execution slot, workspace scratch, Python memory, a
//! model call), so each can be saturated alone. Execution slots stay
//! separate per mode: with the queued one held, direct verification still
//! completes. Model calls, Python memory, and workspace scratch are the
//! process's own, reserved for neither mode: an idle server holds no
//! scratch; with model calls held, a call of either mode waits; and with
//! Python memory or scratch held, direct work is refused while queued work
//! is deferred and completes once it is released.
//!
//! The process admits one model call and the runtime one queued execution
//! slot. The local upstream answers each Agent by its prompt marker. The
//! server's own log events witness waits: a model call waiting for
//! admission, and an execution deferred by admission backpressure.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use wyrd_client::bifrost::BifrostOptions;
use wyrd_client::cards::{BundleMode, CardRef, CardSelector, Cards};
use wyrd_client::gateway_admin::{
    DeploymentAccess, GatewayCaptureMode, GatewayCapturePolicyWrite, GatewayOperation,
    ProviderAdapter, ProviderAuth, ProviderCredentialName, ProviderCredentialWrite,
    ProviderCredentialWriteSource, ProviderDeployment, ProviderDeploymentName, ProviderId,
};
use wyrd_client::gateway_credential::CredentialWriter;
use wyrd_client::operator_connections::SecretBearer;
use wyrd_client::state::WyrdState;
use wyrd_client::verify::{Execution, Submission, VerificationExecutionStatus};
use wyrd_client::{Bifrost, Gateway, WyrdClient};
use wyrd_spec::error::WyrdError;
use wyrd_spec::verification::execution::{RequirementOutcome, VerificationResult};
use wyrd_testing::gateway_capture::{GatewayCapture, HeldUpstream};
use wyrd_testing::logs::LogCapture;
use wyrd_testing::server::{HostedLimits, RuntimeLimits};
use wyrd_testing::{Bootstrap, WyrdTestServer};

use super::native_client;

/// The stable code of a refusal for a full direct admission.
const UNAVAILABLE: &str = "WYRD_SERVER_503_SERVICE_UNAVAILABLE";

/// The event a model call logs while no model-call permit is free.
const MODEL_WAIT: &str = "the model call waits for its lane's admission";

/// The stable code of a direct verification past its deadline.
const TIMED_OUT: &str = "WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT";

/// The event new work logs when process pressure keeps it waiting.
const PRESSURE_WAIT: &str = "new work waits for process pressure to admit it";

/// The event the runner logs when a queued execution meets a full admission.
const DEFERRED: &str = "verification execution deferred by admission backpressure";

/// A Chat Completions answer carrying the assistant `message`.
fn completion(message: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "chatcmpl-capacity",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o",
        "choices": [{ "index": 0, "finish_reason": "stop", "message": message }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
    }))
}

/// The scripted model: the writer writes one scratch file and then
/// finishes; every other Agent finishes at once.
fn reply(request: &Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    if body["stream"] == true {
        return ResponseTemplate::new(200).set_body_raw(
            GatewayCapture::chat_events("chatcmpl-slow", SLOW_CHUNKS),
            "text/event-stream",
        );
    }
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let writes = messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .any(|content| content.contains("WRITE:"));
    let answered = messages
        .iter()
        .any(|message| message["role"] == "assistant");
    if writes && !answered {
        let arguments = json!({ "path": "/work/answer.md", "content": "answer" });
        return completion(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "w1",
                "type": "function",
                "function": {
                    "name": "wyrd_tool",
                    "arguments": json!({ "tool": "fs.write", "arguments": arguments }).to_string(),
                },
            }],
        }));
    }
    completion(json!({ "role": "assistant", "content": r#"{"done":true}"# }))
}

/// The message content whose provider answers a test holds.
const HELD_BODY: &str = "HELD-BODY";

/// The plaintext API key of a bootstrapped machine principal.
///
/// # Panics
/// Panics when `bootstrap` is a user principal.
fn api_key(bootstrap: Bootstrap) -> String {
    match bootstrap {
        Bootstrap::Machine { api_key, .. } => api_key.expose_secret().to_owned(),
        Bootstrap::User { .. } => panic!("expected a machine principal"),
    }
}

/// The capacity desk deployment: a server whose modes each admit one model
/// call and whose runtime claims one queued execution at a time, with
/// metadata capture of every gateway call and `capacity-desk` registered
/// and hydrated as a principal granted every tool.
struct CapacityDesk {
    /// The bound server.
    server: WyrdTestServer,
    /// The administrator's client.
    admin: WyrdClient,
    /// The administrator's API key, for standalone gateway calls.
    admin_key: String,
    /// The scripted model upstream; kept alive for the server.
    _upstream: MockServer,
    /// The provider the gateway calls, forwarding to the scripted upstream
    /// and holding answers a test chooses.
    provider: HeldUpstream,
    /// Notified each time a request carrying [`HELD_BODY`] reaches the
    /// scripted upstream.
    held_arrived: Arc<tokio::sync::Notify>,
    /// The hydrated bundle's directory; kept alive for `state`.
    _bundle: tempfile::TempDir,
    /// The registered `capacity-desk` Service.
    root: CardRef,
    /// The hydrated Service, as a principal granted every tool.
    state: WyrdState,
}

impl CapacityDesk {
    /// Start the scripted upstream and the server, deploy `openai` on the
    /// upstream through the public gateway administration, capture every
    /// gateway call's metadata, and declare, pull, and load `capacity-desk`.
    ///
    /// # Panics
    /// Panics when a setup step fails.
    async fn start() -> Self {
        let upstream = MockServer::start().await;
        let held_arrived = Arc::new(tokio::sync::Notify::new());
        let arrived = Arc::clone(&held_arrived);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |request: &Request| {
                if String::from_utf8_lossy(&request.body).contains(HELD_BODY) {
                    arrived.notify_one();
                }
                reply(request)
            })
            .mount(&upstream)
            .await;
        let provider = HeldUpstream::start(&upstream)
            .await
            .expect("the held provider binds");
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_verification_limits_for_test(HostedLimits {
                    monty_min_workers: 0,
                    direct_executions: 1,
                    model_calls: 1,
                    verify_timeout: Duration::from_secs(10),
                    ..HostedLimits::default()
                })
                .with_verification_runtime_limits_for_test(RuntimeLimits {
                    execution_slots: 1,
                    poll_interval: Duration::from_millis(50),
                    ..RuntimeLimits::default()
                })
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(
                    provider.uri().parse().expect("provider URL parses"),
                )
                .start_bound(),
        )
        .await
        .expect("the server starts");
        let admin_key = api_key(
            server
                .bootstrap_service("capacity_admin", &["admin"])
                .await
                .expect("the administrator bootstraps"),
        );
        let admin = native_client(&server, &admin_key).expect("the admin client builds");
        CredentialWriter::new(admin.clone())
            .put_credential(&ProviderCredentialWrite {
                name: ProviderCredentialName::new("openai-key").expect("credential name"),
                provider: ProviderId::new("openai").expect("provider"),
                source: ProviderCredentialWriteSource::ManagedSecret {
                    secret: SecretBearer::new("sk-local-upstream".to_owned()),
                },
            })
            .await
            .expect("the credential puts");
        let gateway = Gateway::connect_with(&admin)
            .await
            .expect("the gateway handle connects");
        gateway
            .put_deployment(&ProviderDeployment {
                name: ProviderDeploymentName::new("openai").expect("deployment name"),
                adapter: ProviderAdapter::OpenAi,
                auth: ProviderAuth::Bearer {
                    credential: ProviderCredentialName::new("openai-key").expect("credential"),
                },
                models: None,
                capabilities: Some(BTreeSet::from([GatewayOperation::ChatCompletions])),
                access: DeploymentAccess::Open,
            })
            .await
            .expect("the deployment puts");
        gateway
            .put_capture_policy(&GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Metadata,
                payload_fields: BTreeSet::new(),
            })
            .await
            .expect("the capture policy puts");
        let cards = Cards::connect_with(&admin)
            .await
            .expect("the Cards handle connects");
        let root = Box::pin(cards.declare_from_path(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/isolated_capacity/capacity-desk.yaml"
        ))))
        .await
        .expect("capacity-desk declares")
        .root;
        let bundle = tempfile::tempdir().expect("the bundle directory creates");
        Box::pin(cards.pull(
            CardSelector::exact(root.clone()),
            bundle.path().join("bundle"),
            BundleMode::Complete,
        ))
        .await
        .expect("the graph pulls");
        let grants = [
            json!({ "resource": "verifier", "action": "run", "scope": "all" }),
            json!({ "resource": "gateway", "action": "invoke", "scope": "all" }),
            json!({ "resource": "tool", "action": "invoke", "scope": "all" }),
            json!({ "resource": "cards", "action": "read", "scope": "all" }),
            json!({ "resource": "bifrost_query", "action": "read", "scope": "all" }),
        ];
        server
            .seed_role("every_tool", &grants)
            .await
            .expect("the role seeds");
        let key = api_key(
            server
                .bootstrap_service("every_tool", &["every_tool"])
                .await
                .expect("the principal bootstraps"),
        );
        let state = WyrdState::from_path_with(
            bundle.path().join("bundle"),
            native_client(&server, &key).expect("the client builds"),
        )
        .expect("the bundle loads offline");
        Self {
            server,
            admin,
            admin_key,
            _upstream: upstream,
            provider,
            held_arrived,
            _bundle: bundle,
            root,
            state,
        }
    }

    /// The server's hosted blocks.
    ///
    /// # Panics
    /// Panics when the server hosts no blocks.
    fn blocks(&self) -> &wyrd_server::verification::hosted::blocks::HostedBlocks {
        self.server
            .state()
            .verification
            .blocks()
            .expect("blocks are hosted")
    }

    /// Hold every free model call until the returned permit drops.
    ///
    /// # Panics
    /// Panics when the server hosts no blocks or a permit is in use.
    fn hold_model_calls(&self) -> OwnedSemaphorePermit {
        self.blocks().hold_model_calls_for_test()
    }

    /// Hold all free process memory, so every Python operation is refused,
    /// until the returned hold drops.
    ///
    /// # Panics
    /// Panics when the server hosts no blocks.
    fn hold_python(&self) -> impl Sized {
        self.blocks().sandbox().occupy_for_test(0)
    }

    /// Hold all free process scratch, so every workspace is refused, until
    /// the returned charge drops.
    ///
    /// # Panics
    /// Panics when the server hosts no blocks.
    fn hold_scratch(&self) -> impl Sized {
        let scratch = self.blocks().resources().scratch().clone();
        scratch.charge_infallible(scratch.available())
    }

    /// Verify `question` with `verifier` now.
    ///
    /// # Errors
    /// Returns the server's refusal.
    async fn verify(
        &self,
        verifier: &str,
        question: &str,
    ) -> Result<VerificationResult, WyrdError> {
        self.state
            .run()
            .observe()
            .verify(verifier, json!(question))
            .await
    }

    /// Submit `question` to `verifier` and return its queued execution, read
    /// as the administrator.
    ///
    /// # Panics
    /// Panics when the submission is refused or records instead of queuing.
    async fn submit(&self, verifier: &str, question: &str) -> Execution {
        let Submission::Queued(queued) = self
            .state
            .run()
            .observe()
            .submit(verifier, json!(question))
            .await
            .expect("the submission is accepted")
        else {
            panic!("Run evidence queues an execution");
        };
        Execution::connect_with(*queued.id(), &self.admin)
            .await
            .expect("the execution handle connects")
    }

    /// Every retained `bifrost.gateway.calls` row's subject Card UID, after
    /// publishing captured rows.
    ///
    /// # Panics
    /// Panics when the flush or the read fails.
    async fn call_subjects(&self) -> Vec<Option<String>> {
        self.server
            .settle_bifrost_outbox()
            .await
            .expect("gateway outbox settles");
        self.server.flush_bifrost().await.expect("rows publish");
        let rows: Vec<Value> = Bifrost::connect_with(&self.admin, BifrostOptions::default())
            .await
            .expect("Bifrost connects")
            .sql_as("SELECT subject_card_uid FROM bifrost.gateway.calls", &[])
            .await
            .expect("calls read back");
        rows.iter()
            .map(|row| row["subject_card_uid"].as_str().map(str::to_owned))
            .collect()
    }
}

/// `result`'s requirement `id` passed.
///
/// # Panics
/// Panics when the requirement is missing or did not pass.
fn passed(result: &VerificationResult, id: &str) {
    let requirement = result
        .outcome
        .requirements
        .iter()
        .find(|requirement| requirement.id.as_str() == id)
        .unwrap_or_else(|| panic!("requirement {id}: {result:#?}"));
    assert_eq!(
        requirement.outcome,
        RequirementOutcome::Passed,
        "{result:?}"
    );
}

/// Wait until one captured log line carries every `part`.
///
/// # Panics
/// Panics when no such line is logged within a minute.
async fn logged(logs: &LogCapture, parts: &[&str]) {
    let deadline = Instant::now() + Duration::from_mins(1);
    while !logs
        .text()
        .lines()
        .any(|line| parts.iter().all(|part| line.contains(part)))
    {
        assert!(Instant::now() < deadline, "never logged {parts:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How many times `workload` work has logged waiting for pressure.
fn pressure_waits(logs: &LogCapture, workload: &str) -> usize {
    let field = format!("workload={workload}");
    logs.text()
        .lines()
        .filter(|line| line.contains(PRESSURE_WAIT) && line.contains(&field))
        .count()
}

/// Wait until `workload` work has logged waiting for pressure `count` times.
///
/// # Panics
/// Panics when it has not within a minute.
async fn waited(logs: &LogCapture, workload: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_mins(1);
    while pressure_waits(logs, workload) < count {
        assert!(
            Instant::now() < deadline,
            "{workload} work never waited for pressure {count} times"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait for `execution` to settle and return its result.
///
/// # Panics
/// Panics when it does not settle within 90 seconds.
async fn settled(execution: &Execution) -> VerificationResult {
    execution
        .wait(Duration::from_secs(90))
        .await
        .expect("the queued execution settles")
}

/// A held queued execution slot leaves direct verification free: with the
/// model-call permit held, a queued Agent waits for admission while holding
/// the only queued execution slot, a direct assert-only Verifier completes,
/// and a second queued run stays pending; both queued runs complete once the
/// permit is released, and a direct Agent then runs. Memory and scratch are
/// reserved for neither mode: an idle server holds no scratch; under
/// critical memory pressure a queued code run is deferred before it reads
/// its input and completes once pressure recovers; with scratch held a queued workspace
/// run is deferred and completes on release; and direct work finding memory
/// or scratch full is refused with the stable unavailable code.
/// Every model call is recorded on the ordinary gateway path against the
/// verified Service, the deferred attempt's call included. A direct model call waits for the shared permit like a
/// queued one, and a wait past the direct deadline is cancelled without
/// leaking a permit.
///
/// # Panics
/// Panics when the process already has a global subscriber, or a run, wait,
/// refusal, or gateway attribution differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn direct_verification_runs_while_queued_capacity_is_held() {
    let logs = LogCapture::install_global().expect("the journey owns the process subscriber");
    let desk = CapacityDesk::start().await;

    let model_held = desk.hold_model_calls();
    let queued_model = desk.submit("model-check", "QUEUED-MODEL").await;
    logged(&logs, &[MODEL_WAIT, "queued"]).await;
    let queued_answer = desk.submit("answer-check", "QUEUED-ANSWER").await;
    let direct_answer = desk
        .verify("answer-check", "DIRECT-ANSWER")
        .await
        .expect("a direct Verifier runs while the queued execution slot is held");
    passed(&direct_answer, "answered");
    assert_eq!(
        queued_answer
            .status()
            .await
            .expect("the status reads")
            .status,
        VerificationExecutionStatus::Pending,
        "a queued run waits for the queued execution slot"
    );
    drop(model_held);
    passed(&settled(&queued_model).await, "answered");
    passed(&settled(&queued_answer).await, "answered");
    let direct_model = desk
        .verify("model-check", "DIRECT-MODEL")
        .await
        .expect("a direct Agent runs once the model call is free");
    passed(&direct_model, "answered");

    assert_eq!(
        desk.blocks().resources().scratch().used(),
        0,
        "an idle server reserves no scratch for either mode"
    );
    let workloads = desk.server.state().resources.workloads().clone();
    let pressure = desk.blocks().sandbox().overcommit_for_test();
    workloads.sample(0);
    let queued_python = desk.submit("python-check", "QUEUED-PYTHON").await;
    logged(&logs, &[DEFERRED, &queued_python.id().to_string()]).await;
    pressure.set(0);
    workloads.sample(0);
    workloads.sample(0);
    passed(&settled(&queued_python).await, "measured");

    let held = desk.hold_scratch();
    let queued_scratch = desk.submit("scratch-check", "QUEUED-SCRATCH").await;
    logged(&logs, &[DEFERRED, &queued_scratch.id().to_string()]).await;
    drop(held);
    passed(&settled(&queued_scratch).await, "written");

    let subjects = desk.call_subjects().await;
    let root = desk
        .root
        .uid
        .as_ref()
        .expect("the declared root carries its UID")
        .to_string();
    assert_eq!(
        subjects.len(),
        4,
        "two model runs, the deferred writer's first turn, and its resumed \
         retry turn: {subjects:?}"
    );
    assert!(
        subjects
            .iter()
            .all(|subject| subject.as_deref() == Some(&root)),
        "every admitted call is attributed to the verified Service: {subjects:?}"
    );

    let held = desk.hold_scratch();
    let refused = desk
        .verify("scratch-check", "FULL-SCRATCH")
        .await
        .expect_err("direct work needs free process scratch");
    assert_eq!(refused.code(), UNAVAILABLE, "scratch");
    drop(held);
    let held = desk.hold_python();
    let refused = desk
        .verify("python-check", "FULL-PYTHON")
        .await
        .expect_err("direct work needs free process memory");
    assert_eq!(refused.code(), UNAVAILABLE, "python");
    drop(held);
    let held = desk.hold_model_calls();
    let (waited, ()) = tokio::join!(desk.verify("model-check", "FULL-MODEL"), async {
        logged(&logs, &[MODEL_WAIT, "direct"]).await;
        drop(held);
    });
    passed(
        &waited.expect("the direct call proceeds once the permit frees"),
        "answered",
    );
    let held = desk.hold_model_calls();
    let refused = desk
        .verify("model-check", "STUCK-MODEL")
        .await
        .expect_err("a direct call waiting past the deadline is cancelled");
    assert_eq!(refused.code(), TIMED_OUT);
    drop(held);
    passed(
        &desk
            .verify("model-check", "AFTER-STUCK")
            .await
            .expect("the cancelled wait leaked no permit"),
        "answered",
    );

    let held = desk
        .server
        .state()
        .verification
        .blocks()
        .expect("blocks are hosted")
        .hold_direct_executions_for_test();
    let refused = desk
        .verify("answer-check", "FULL-DIRECT")
        .await
        .expect_err("a full direct execution ceiling refuses");
    assert_eq!(refused.code(), UNAVAILABLE);
    drop(held);
    desk.server.shutdown().await.expect("the server stops");
}

/// Verification, standalone gateway traffic and Bifrost work on one server
/// share process pressure: while pressure is critical a standalone chat
/// completion and a public query each reach admission and wait there, as
/// gateway and Bifrost work, a queued Agent run is deferred before it reads
/// its input, and the deferred run's status read waits for memory as
/// Bifrost work; once pressure recovers all four complete. The Agent's nested model call is recorded
/// against the verified Service and the standalone call against no subject,
/// and no request workload keeps bytes once everything settles. Bifrost's
/// governed memory, the rows its memtable retains until a flush, counts as
/// Bifrost work by design, so Bifrost is not expected to return to zero.
///
/// # Panics
/// Panics when work finishes under critical pressure, does not finish after
/// recovery, is attributed to the wrong subject, or leaves bytes charged.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn connected_work_waits_out_pressure_with_its_own_attribution() {
    use wyrd_runtime::resources::{PressureState, Workload};

    let logs = LogCapture::install_global().expect("the journey owns the process subscriber");
    let desk = CapacityDesk::start().await;
    let workloads = desk.server.state().resources.workloads().clone();
    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);

    let standalone = tokio::spawn({
        let url = format!(
            "{}/v1/chat/completions",
            desk.server.base_url().expect("the server is bound")
        );
        let key = desk.admin_key.clone();
        async move {
            reqwest::Client::new()
                .post(url)
                .bearer_auth(key)
                .json(&json!({
                    "model": "openai/gpt-4o",
                    "messages": [{"role": "user", "content": "STANDALONE"}],
                }))
                .send()
                .await
                .expect("the standalone call sends")
                .status()
                .as_u16()
        }
    });
    let query = tokio::spawn({
        let admin = desk.admin.clone();
        async move {
            Bifrost::connect_with(&admin, BifrostOptions::default())
                .await
                .expect("Bifrost connects")
                .sql_as::<Value>("SELECT count(*) AS calls FROM bifrost.gateway.calls", &[])
                .await
                .expect("the query runs")
        }
    });
    waited(&logs, "Gateway", 1).await;
    waited(&logs, "Bifrost", 1).await;
    let queued = desk.submit("model-check", "PRESSURE-MODEL").await;
    // Pressure defers the queued run before it reads its input, so the
    // read never waits out the execution's deadline.
    logged(&logs, &[DEFERRED, &queued.id().to_string()]).await;
    assert!(!standalone.is_finished(), "the standalone call waits");
    assert!(!query.is_finished(), "the query waits");
    // The deferred run was claimed, so its status reads its state from
    // Bifrost, which waits for memory like the query above.
    let reads = pressure_waits(&logs, "Bifrost");
    let status = tokio::spawn({
        let queued = queued.clone();
        async move { queued.status().await }
    });
    waited(&logs, "Bifrost", reads + 1).await;
    assert!(!status.is_finished(), "the status read waits");

    overcommitted.set(0);
    workloads.sample(0);
    workloads.sample(0);
    assert_eq!(standalone.await.expect("the standalone call"), 200);
    assert_eq!(query.await.expect("the query").len(), 1);
    status
        .await
        .expect("the status read")
        .expect("the status reads once pressure recovers");
    passed(&settled(&queued).await, "answered");

    let subjects = desk.call_subjects().await;
    assert_eq!(
        subjects.len(),
        2,
        "each call is recorded once, the nested one never also as gateway traffic: {subjects:?}"
    );
    let root = desk
        .root
        .uid
        .as_ref()
        .expect("the declared root carries its UID")
        .to_string();
    assert_eq!(
        subjects
            .iter()
            .filter(|subject| subject.as_deref() == Some(root.as_str()))
            .count(),
        1,
        "the nested call is the verified Service's: {subjects:?}"
    );
    assert_eq!(
        subjects.iter().filter(|subject| subject.is_none()).count(),
        1,
        "the standalone call has no subject: {subjects:?}"
    );
    for workload in [Workload::Gateway, Workload::Verification] {
        assert_eq!(
            workloads.workload_bytes(workload),
            0,
            "{workload:?} keeps no bytes once its work settles"
        );
    }
    desk.server.shutdown().await.expect("the server stops");
}

/// A verification that critical pressure selects as its victim ends in the
/// capacity outcome, never a judgment: while a queued Agent run's model call
/// is held at the provider, pressure stays critical through two samples, so
/// the run, which owns its nested call's bytes, is cancelled and deferred,
/// and completes with no failure recorded once pressure recovers. A direct Agent
/// verification cancelled the same way is refused with the stable
/// unavailable code.
///
/// # Panics
/// Panics when the process already has a global subscriber, the victim run
/// is not deferred, does not pass after recovery, or keeps a failure, or the
/// direct verification is answered otherwise.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn a_pressure_victim_ends_in_capacity_not_a_judgment() {
    use wyrd_runtime::resources::{PressureState, Workload};

    let logs = LogCapture::install_global().expect("the journey owns the process subscriber");
    let desk = CapacityDesk::start().await;
    let workloads = desk.server.state().resources.workloads().clone();
    let overcommitted = workloads.observe_commitment();
    let victimize = || {
        overcommitted.set(u64::MAX);
        // The first critical sample reclaims; the next selects a victim.
        assert_eq!(workloads.sample(0).state, PressureState::Critical);
        assert_eq!(workloads.sample(0).state, PressureState::Critical);
    };
    let recover = || {
        overcommitted.set(0);
        workloads.sample(0);
        workloads.sample(0);
    };

    desk.provider.hold(&[HELD_BODY]);
    let queued = desk.submit("model-check", HELD_BODY).await;
    desk.held_arrived.notified().await;
    assert!(
        workloads.workload_bytes(Workload::Verification) > 0,
        "the queued run owns its nested call's bytes"
    );
    victimize();
    // Reading the execution is Bifrost work that pressure also pauses, so
    // the runner's own deferral event witnesses the cancelled attempt.
    logged(&logs, &[DEFERRED, &queued.id().to_string()]).await;
    desk.provider.release(&[HELD_BODY]);
    recover();
    passed(&settled(&queued).await, "answered");
    let state = queued.status().await.expect("the status reads");
    assert_eq!(state.status, VerificationExecutionStatus::Completed);
    assert!(
        state.error.is_none(),
        "the victim attempt left no failure: {state:?}"
    );

    desk.provider.hold(&[HELD_BODY]);
    let (refused, ()) = tokio::join!(desk.verify("model-check", HELD_BODY), async {
        // The queued retry's arrival may have left a stored notification;
        // the direct run's own held call is the one that holds bytes.
        loop {
            desk.held_arrived.notified().await;
            if workloads.workload_bytes(Workload::Verification) > 0 {
                break;
            }
        }
        victimize();
    });
    let refused = refused.expect_err("a direct victim is refused");
    assert_eq!(
        refused.code(),
        UNAVAILABLE,
        "a direct victim gets the capacity code"
    );
    desk.provider.release(&[HELD_BODY]);
    recover();
    desk.server.shutdown().await.expect("the server stops");
}

/// A standalone chat completion's request body counts as gateway work for as
/// long as its call runs, and returns when the call settles. A charge has one
/// owner, so gateway holding exactly the body proves no other workload holds
/// it; Bifrost's own governed memory, the rows setup left in its memtable, is
/// Bifrost work by design and not part of this call.
///
/// # Panics
/// Panics when setup or the call fails, or the body is uncounted, counted as
/// another workload's, or kept after the call.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn standalone_call_bodies_count_as_gateway_work_while_the_call_runs() {
    use wyrd_runtime::resources::Workload;

    let desk = CapacityDesk::start().await;
    let workloads = desk.server.state().resources.workloads().clone();
    let body = serde_json::to_vec(&json!({
        "model": "openai/gpt-4o",
        "messages": [{"role": "user", "content": format!("{HELD_BODY} {}", "x".repeat(64 * 1024))}],
    }))
    .expect("the body serializes");
    let sent = body.len() as u64;
    desk.provider.hold(&[HELD_BODY]);
    let call = tokio::spawn({
        let url = format!(
            "{}/v1/chat/completions",
            desk.server.base_url().expect("the server is bound")
        );
        let key = desk.admin_key.clone();
        async move {
            reqwest::Client::new()
                .post(url)
                .bearer_auth(key)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .expect("the call sends")
                .status()
                .as_u16()
        }
    });
    desk.held_arrived.notified().await;
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        sent,
        "the dispatched call holds its body as gateway work"
    );
    assert_eq!(
        workloads.workload_bytes(Workload::Verification),
        0,
        "the call holds no verification bytes"
    );
    desk.provider.release(&[HELD_BODY]);
    assert_eq!(call.await.expect("the call joins"), 200);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        0,
        "the body returns when the call settles"
    );
    desk.server.shutdown().await.expect("the server stops");
}

/// Chunks of the provider's streamed answer: several MiB, more than the
/// socket buffers between the gateway and a stalled reader can absorb, so
/// the relay's own queue fills.
const SLOW_CHUNKS: usize = 100_000;

/// A raw HTTP/1.1 streamed chat completion whose client receive buffer is
/// small, so a reader that stops reading holds the stream open mid-answer.
struct SlowReader {
    /// The connection, positioned after the response head.
    socket: tokio::net::TcpStream,
}

impl SlowReader {
    /// Send `body` to the desk's chat completions route and read the
    /// response head, then stop reading.
    ///
    /// # Panics
    /// Panics when the connection fails or the answer is not a 200 stream.
    async fn open(desk: &CapacityDesk, body: &[u8]) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
        socket
            .set_recv_buffer_size(4_096)
            .expect("a small receive buffer");
        let mut socket = socket
            .connect(desk.server.bound_addr().expect("the server is bound"))
            .await
            .expect("the server accepts");
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nhost: wyrd\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            desk.admin_key,
            body.len()
        );
        socket
            .write_all(head.as_bytes())
            .await
            .expect("the head sends");
        socket.write_all(body).await.expect("the body sends");
        let mut read = Vec::new();
        while !read.ends_with(b"\r\n\r\n") {
            read.push(socket.read_u8().await.expect("the head reads"));
        }
        let head = String::from_utf8(read).expect("an ascii head");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("text/event-stream"), "{head}");
        Self { socket }
    }

    /// Read the rest of the chunked body and return its decoded bytes.
    ///
    /// # Panics
    /// Panics when the body is not well-formed chunked encoding.
    async fn finish(mut self) -> Vec<u8> {
        use tokio::io::AsyncReadExt;

        let mut raw = Vec::new();
        self.socket
            .read_to_end(&mut raw)
            .await
            .expect("the body reads");
        let mut body = Vec::new();
        let mut rest = raw.as_slice();
        loop {
            let line = rest
                .windows(2)
                .position(|pair| pair == b"\r\n")
                .expect("a chunk size line");
            let size = std::str::from_utf8(&rest[..line])
                .ok()
                .and_then(|size| usize::from_str_radix(size, 16).ok())
                .expect("a hexadecimal chunk size");
            rest = &rest[line + 2..];
            if size == 0 {
                return body;
            }
            body.extend_from_slice(&rest[..size]);
            rest = &rest[size + 2..];
        }
    }
}

/// A slow reader's streamed chat completion stays byte-bounded and charged:
/// while the reader has stopped mid-answer, the frames the gateway retains
/// for it are charged to its gateway work, within the relay's bound and far
/// below the answer; the reader then receives the whole answer. A second
/// reader that disconnects mid-answer leaves nothing charged once its call
/// settles.
///
/// # Panics
/// Panics when setup or a call fails, the stream is malformed, or the
/// gateway's charged bytes are not above the request body while frames wait,
/// exceed the bound, or remain after the calls end.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn a_slow_stream_holds_only_bounded_charged_frames() {
    use wyrd_runtime::resources::Workload;

    let desk = CapacityDesk::start().await;
    let workloads = desk.server.state().resources.workloads().clone();
    let gateway = || workloads.workload_bytes(Workload::Gateway);
    let body = serde_json::to_vec(&json!({
        "model": "openai/gpt-4o",
        "stream": true,
        "messages": [{"role": "user", "content": "SLOW-STREAM"}],
    }))
    .expect("the body serializes");
    let sent = body.len() as u64;
    let answer = GatewayCapture::chat_events("chatcmpl-slow", SLOW_CHUNKS);
    // The relay's queue of 16 frames of at most 64 KiB, plus the frames the
    // HTTP connection is still writing.
    let bound = sent + 2 * 1024 * 1024;

    let reader = SlowReader::open(&desk, &body).await;
    super::until("the stalled stream's frames to be charged", || {
        gateway() > sent
    })
    .await
    .expect("frames wait for the reader");
    let held = gateway();
    assert!(held <= bound, "{held} bytes exceed the {bound}-byte bound");
    assert!(
        held < answer.len() as u64,
        "the gateway does not buffer the whole answer"
    );
    let relayed = reader.finish().await;
    assert_eq!(relayed, answer.as_bytes(), "every frame arrives in order");
    super::until("the finished stream's charges to return", || gateway() == 0)
        .await
        .expect("a finished stream keeps nothing");

    let reader = SlowReader::open(&desk, &body).await;
    super::until("the second stream's frames to be charged", || {
        gateway() > sent
    })
    .await
    .expect("frames wait for the reader");
    drop(reader);
    super::until("the dropped stream's charges to return", || gateway() == 0)
        .await
        .expect("a dropped stream keeps nothing");
    desk.server.shutdown().await.expect("the server stops");
}
