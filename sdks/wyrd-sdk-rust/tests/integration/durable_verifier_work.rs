//! Queued Verifier work is acknowledged only once it is recoverable: a
//! `202` from `enqueue` means the execution is durably admitted, so a
//! response lost after it is recovered by replaying the same key, even on a
//! restarted server, and work that never reached the queue is never
//! acknowledged.

use serde_json::json;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, ResponseTemplate};
use wyrd_ai::VerificationVerdict;
use wyrd_ai::verify::Execution;

use wyrd_testing::verification::VerificationFixture;

use crate::support::{declare, declared};
use crate::verifier_building_blocks::step;
use crate::verify_in_real_time::{Assistant, enqueue_as, enqueue_response};

/// How long a test waits for a queued execution to settle.
const WAIT: std::time::Duration = std::time::Duration::from_secs(90);

/// An acknowledged submission survives losing its response and a restart:
/// the replay under its key names the same execution, which settles once.
/// While its input record is held before Scribe acknowledges it, a
/// submission is not acknowledged, and replaying it once released admits it
/// once. A different request under
/// an admitted key is refused at once.
///
/// # Panics
/// Panics when an acknowledgement precedes admission, a replay names
/// another execution, or a conflict is not refused.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn queued_acceptance_survives_response_loss() {
    let assistant = Assistant::start().await;
    let service = assistant
        .deployment
        .service_client(&assistant.service)
        .await;
    let (verifier, subject) = (
        assistant.answer_check.uid.clone(),
        assistant.agent.uid.clone(),
    );
    let body = |answer: &str| {
        json!({
            "verifier_card_uid": verifier,
            "card_uid": subject,
            "inputs": {"answer": {"kind": "json", "value": answer}},
        })
    };
    let accepted = enqueue_as(&service, &assistant.deployment, "durable-0001", &body("no")).await;

    let assistant = assistant.restart().await;
    let service = assistant
        .deployment
        .service_client(&assistant.service)
        .await;
    let replayed = enqueue_as(&service, &assistant.deployment, "durable-0001", &body("no")).await;
    assert_eq!(
        replayed, accepted,
        "the replay names the admitted execution"
    );
    let result = Execution::connect_with(accepted, &service)
        .await
        .expect("the execution handle connects")
        .wait(WAIT)
        .await
        .expect("the admitted execution settles");
    assert_eq!(result.outcome.verdict, VerificationVerdict::Failed);
    let (status, conflict) = enqueue_response(
        &service,
        &assistant.deployment,
        "durable-0001",
        &body("yes"),
    )
    .await
    .expect("the server answers");
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["code"], "WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT");

    let held = assistant
        .deployment
        .server()
        .stall_next_bifrost_write_into("bifrost.verification.execution_history")
        .expect("the server runs Scribe");
    let unacknowledged =
        enqueue_response(&service, &assistant.deployment, "durable-0002", &body("no")).await;
    assert!(
        unacknowledged.is_err(),
        "a submission whose input is not yet durable is not acknowledged: {unacknowledged:?}"
    );
    held.release();
    let admitted = enqueue_as(&service, &assistant.deployment, "durable-0002", &body("no")).await;
    Execution::connect_with(admitted, &service)
        .await
        .expect("the execution handle connects")
        .wait(WAIT)
        .await
        .expect("the replayed submission settles");
    assistant.deployment.shutdown().await;
}

/// Every judge call so far whose body contains `marker`.
///
/// # Panics
/// Panics when the judge stops recording requests.
async fn calls(assistant: &Assistant, marker: &str) -> usize {
    assistant
        .judge
        .received_requests()
        .await
        .expect("the judge records requests")
        .iter()
        .filter(|request| String::from_utf8_lossy(&request.body).contains(marker))
        .count()
}

/// A restart after a step action committed but before its requirement
/// settled restores the action without calling its Agent again and judges
/// the requirement once more, and a restart after the final commit returns
/// the committed result without calling either again.
///
/// The `reviewed-verifier` review step's Agent answers at once, and the
/// first judgment of its requirement is held at the judge while the server
/// restarts without releasing its lease, as a crash does; the lease is then
/// expired on the database clock so the new server reclaims the execution.
/// Nothing is flushed first: the held call keeps the shutdown from draining
/// within its budget, and the restarted pod recovers the acknowledged
/// checkpoint from the data root it keeps.
///
/// # Panics
/// Panics when a committed action runs again, the result differs, or a
/// settled execution calls the judge again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lane"]
async fn action_checkpoint_survives_unfinished_requirements() {
    /// Text only the review action's model request carries, counting its calls.
    const REVIEW: &str = "Review the answer";
    /// Text only the judge's model request carries, holding and counting its
    /// calls.
    const JUDGE: &str = "Claim: The review agrees";
    let assistant = Assistant::start().await;
    let reviewed = declare(
        &assistant.deployment.cards().await,
        "cards/verify_in_real_time/reviewed.yaml",
    )
    .await;
    Mock::given(method("POST"))
        .and(body_string_contains(JUDGE))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(600)))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&assistant.judge)
        .await;
    let body = json!({
        "verifier_card_uid": declared(&reviewed, "reviewed-verifier").uid,
        "card_uid": assistant.agent.uid,
        "inputs": {"answer": {"kind": "json", "value": "yes"}},
    });
    let service = assistant.deployment.service_client(&reviewed.root).await;
    let execution = enqueue_as(&service, &assistant.deployment, "reviewed-0001", &body).await;
    let deadline = std::time::Instant::now() + WAIT;
    while calls(&assistant, JUDGE).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the requirement was never judged"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(calls(&assistant, REVIEW).await, 1, "the action committed");

    let assistant = assistant.restart().await;
    let server = assistant.deployment.server();
    VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("the tenant provisions")
        .expire_deadlines(execution)
        .await
        .expect("the crashed process's lease expires");
    let service = assistant.deployment.service_client(&reviewed.root).await;
    let result = Execution::connect_with(execution, &service)
        .await
        .expect("the execution handle connects")
        .wait(WAIT)
        .await
        .expect("the recovered execution settles");
    assert_eq!(result.outcome.verdict, VerificationVerdict::Passed);
    let review = step(&assistant.deployment, &result, "review").await;
    assert_eq!((review.id.as_str(), review.attempts), ("review", 1));
    let judged = (
        calls(&assistant, REVIEW).await,
        calls(&assistant, JUDGE).await,
    );
    assert_eq!(judged, (1, 2), "only the unsettled requirement ran again");

    let assistant = assistant.restart().await;
    let service = assistant.deployment.service_client(&reviewed.root).await;
    let committed = Execution::connect_with(execution, &service)
        .await
        .expect("the execution handle connects")
        .wait(WAIT)
        .await
        .expect("the committed execution reads back");
    assert_eq!(committed.outcome, result.outcome);
    assert_eq!(
        (
            calls(&assistant, REVIEW).await,
            calls(&assistant, JUDGE).await
        ),
        judged,
        "a settled execution calls nothing again"
    );
    assistant.deployment.shutdown().await;
}

/// A direct verification of a publication-free Verifier, a judged one
/// included, never queues: it writes no execution or invocation checkpoint
/// row, and its final outcome still reads back by its ID once published.
///
/// # Panics
/// Panics when a verify fails, a direct request leaves execution
/// coordination behind, or the read-back result differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lane"]
async fn direct_verification_avoids_execution_coordination() {
    let assistant = Assistant::start().await;
    let state = assistant.state().await;
    let run = state.run_for_card("agent").expect("agent run opens");
    let mut results = Vec::new();
    for verifier in ["answer-check", "answer-judged"] {
        results.push(
            run.observe()
                .verify(verifier, json!("yes"))
                .await
                .expect("the answer is judged"),
        );
    }
    let server = assistant.deployment.server();
    let executions = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("the tenant provisions")
        .executions()
        .await
        .expect("executions read");
    assert_eq!(
        executions,
        [],
        "direct work writes no execution, so no invocation checkpoint either"
    );
    server.flush_bifrost().await.expect("rows publish");
    for result in results {
        let resumed = Execution::connect_with(result.execution_id, &assistant.deployment.admin())
            .await
            .expect("the handle rebuilds from its ID")
            .wait(WAIT)
            .await
            .expect("the direct execution reads back");
        assert_eq!(resumed, result);
    }
    assistant.deployment.shutdown().await;
}

/// A direct execution keeps its retained status after its subject Card is
/// deleted, and again after its Verifier is deleted: the administrator and a
/// reader of the subject's family read the same outcome and its details, and
/// a reader of another family still cannot tell it from an unknown
/// execution.
///
/// # Panics
/// Panics when a verify, flush or delete fails, the retained execution stops
/// reading back, or the other family's refusal is not `EXECUTION_NOT_FOUND`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lane"]
async fn a_direct_execution_survives_deleting_its_cards() {
    use wyrd_ai::cards::CardSelector;

    let assistant = Assistant::start().await;
    let deployment = &assistant.deployment;
    let result = assistant
        .state()
        .await
        .run_for_card("agent")
        .expect("agent run opens")
        .observe()
        .verify("answer-check", json!("yes"))
        .await
        .expect("the answer is judged");
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let reader = |family: String| async move {
        let grants = [
            json!({"resource": "executions", "action": "read", "scope": {"card": {
                "family": {"kind": "Agent", "name": family}
            }}}),
        ];
        let key = deployment
            .granted_key(&format!("retained_{family}").replace('-', "_"), &grants)
            .await;
        deployment.client(&key)
    };
    let family = reader(assistant.agent.name.to_string()).await;
    let unrelated = reader("unrelated-agent".to_owned()).await;
    let cards = deployment.cards().await;
    // The assistant Service references the Agent, so it goes first.
    cards
        .delete(CardSelector::Exact(assistant.service.clone()))
        .await
        .expect("the referencing Service deletes");

    for deleted in [assistant.agent.clone(), assistant.answer_check.clone()] {
        cards
            .delete(CardSelector::Exact(deleted.clone()))
            .await
            .expect("the Card deletes");
        for client in [deployment.admin(), family.clone()] {
            let retained = Execution::connect_with(result.execution_id, &client)
                .await
                .expect("the retained execution connects");
            let read = retained.wait(WAIT).await.expect("its outcome reads back");
            assert_eq!(read, result, "after deleting {}", deleted.name);
            retained.details().await.expect("its details read back");
        }
        let hidden = Execution::connect_with(result.execution_id, &unrelated)
            .await
            .expect("the handle connects")
            .status()
            .await;
        assert_eq!(
            refused(hidden),
            "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
            "after deleting {}",
            deleted.name
        );
    }
    assistant.deployment.shutdown().await;
}

/// The `code` of a refused call.
///
/// # Panics
/// Panics when the call succeeded.
fn refused<T: std::fmt::Debug>(result: Result<T, wyrd_ai::WyrdError>) -> String {
    result.expect_err("the call is refused").code().to_owned()
}

/// A reader of a Repository family downloads the publication of an execution
/// whose trusted parent is that Repository, and a reader of another
/// Repository family cannot tell the same download from an unknown one.
///
/// # Panics
/// Panics when the family reader's download plan differs from the manifest
/// or the other family's refusal is not `EXECUTION_NOT_FOUND`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lane"]
async fn a_repository_family_reader_downloads_its_execution_publications() {
    use wyrd_ai::verify::{PublicationContent, PublicationName, PublicationSelector, TaskId};
    use wyrd_testing::verification::Published;

    let deployment = crate::support::Deployment::start().await;
    let server = deployment.server();
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("the tenant provisions");
    let repository = fixture
        .declare("Repository", "payments", &json!({"repository_id": "41"}))
        .await
        .expect("the Repository registers");
    fixture
        .declare("Repository", "ledger", &json!({"repository_id": "42"}))
        .await
        .expect("another Repository registers");
    let verifier = fixture.drift_verifier("downloads").await.expect("verifier");
    fixture
        .submit(&verifier, &repository, std::collections::BTreeMap::new())
        .await
        .expect("the execution is admitted");
    let id = fixture
        .publish(
            server.state(),
            &[("draft", "report", Published::File(b"# Report\n".to_vec()))],
        )
        .await
        .expect("the held execution publishes");

    let step = TaskId::new("draft").expect("step");
    let name = PublicationName::new("report").expect("name");
    let attempt = PublicationSelector {
        attempt: 1,
        item_index: None,
        iteration_index: None,
        path: None,
    };
    let reader = |family: &'static str| {
        let deployment = &deployment;
        async move {
            let grants = [
                json!({"resource": "executions", "action": "read", "scope": {"card": {
                    "family": {"kind": "Repository", "name": family}
                }}}),
            ];
            let key = deployment
                .granted_key(&format!("downloads_{family}"), &grants)
                .await;
            Execution::connect_with(id, &deployment.client(&key))
                .await
                .expect("the execution handle connects")
        }
    };
    let payments = reader("payments").await;
    let PublicationContent::File { manifest } = payments
        .publication(&step, &name, &attempt)
        .await
        .expect("the Repository-family reader reads the publication")
        .content
    else {
        panic!("the report is a file publication");
    };
    let planned = payments
        .download(&step, &name, &attempt)
        .await
        .expect("the Repository-family reader downloads");
    let digest = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(manifest.files[0].sha256.as_bytes())
    };
    assert_eq!(
        (planned.size_bytes, planned.sha256),
        (manifest.files[0].size_bytes, digest)
    );

    let ledger = reader("ledger").await;
    assert_eq!(
        refused(ledger.download(&step, &name, &attempt).await),
        "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"
    );
    deployment.shutdown().await;
}

/// A queued execution's invocations and publications read back as stable,
/// authorized pages, each publication by its exact producer attempt, and
/// cancelling it is durable and repeatable.
///
/// With no runtime, the fixture holds the execution's lease, begins two
/// steps, and accepts a JSON value, JSON `null`, a file, and a directory.
/// Pages of one entry follow their cursors in insertion order to the end;
/// a cursor is refused on another listing, and a limit outside 1–200 is
/// refused. Each publication reads back with its value or manifest, a file
/// and a listed directory file plan their downloads with the manifest's size
/// and digest, and a JSON or unlisted download, a path on a read, and
/// another attempt are refused. Tenant-wide `cards:read` reads; a caller holding only
/// `verifier:run` is refused, and one holding `executions:read` on another subject
/// Card only reads and downloads it as unknown; one scoped to this execution's
/// subject Card version reads, and one scoped to its family also downloads.
/// Another tenant sees no such execution. A viewer cannot cancel; the
/// administrator's cancel and its repeat both answer `cancelled`, and the
/// publications stay listed. The `wyrd execution` command lists, reads,
/// plans, refuses, cancels, and reads status with the same answers.
///
/// # Panics
/// Panics when any read, refusal, or cancellation differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lane"]
async fn execution_pages_are_stable_and_tenant_scoped() {
    use wyrd_ai::cli::{ExecutionArg, ExecutionVerb, PageArgs, PublicationArgs};
    use wyrd_ai::verify::{
        ExecutionPageQuery, InvocationProgress, PublicationContent, PublicationKind,
        PublicationName, PublicationSelector, TaskId, VerificationExecutionStatus,
    };
    use wyrd_testing::verification::Published;

    let deployment = crate::support::Deployment::start().await;
    let server = deployment.server();
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("the tenant provisions");
    let (subject, _) = fixture.service("pages-subject").await.expect("service");
    let verifier = fixture.drift_verifier("pages").await.expect("verifier");
    let (other, _) = fixture
        .service("pages-other-subject")
        .await
        .expect("service");
    fixture
        .submit(&verifier, &subject, std::collections::BTreeMap::new())
        .await
        .expect("the execution is admitted");
    let tree = vec![
        ("a.md".to_owned(), b"alpha".to_vec()),
        ("nested/b.md".to_owned(), b"beta".to_vec()),
    ];
    let id = fixture
        .publish(
            server.state(),
            &[
                ("review", "verdict", Published::Json(json!({"ok": true}))),
                (
                    "review",
                    "nothing",
                    Published::Json(serde_json::Value::Null),
                ),
                ("draft", "report", Published::File(b"# Report\n".to_vec())),
                ("draft", "tree", Published::Directory(tree)),
            ],
        )
        .await
        .expect("the held execution publishes");
    let admin = deployment.admin();
    let execution = Execution::connect_with(id, &admin)
        .await
        .expect("the execution handle connects");

    let page = |cursor: Option<String>| ExecutionPageQuery {
        limit: Some(1),
        cursor,
    };
    let mut invocations = Vec::new();
    let mut cursor = None;
    loop {
        let read = execution
            .invocations(&page(cursor))
            .await
            .expect("an invocation page reads");
        assert_eq!(read.execution_id, id);
        assert_eq!(read.status, VerificationExecutionStatus::Running);
        invocations.extend(read.items);
        cursor = read.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let steps: Vec<_> = invocations
        .iter()
        .map(|item| {
            (
                item.producer.step_id.as_str(),
                item.producer.attempt,
                item.progress,
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("review", 1, InvocationProgress::Started),
            ("draft", 1, InvocationProgress::Started),
        ]
    );

    let mut publications = Vec::new();
    let mut cursor = None;
    loop {
        let read = execution
            .publications(&page(cursor))
            .await
            .expect("a publication page reads");
        publications.extend(read.items);
        cursor = read.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let listed: Vec<_> = publications
        .iter()
        .map(|item| {
            (
                item.producer.step_id.as_str(),
                item.name.as_str(),
                item.kind,
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("review", "verdict", PublicationKind::Json),
            ("review", "nothing", PublicationKind::Json),
            ("draft", "report", PublicationKind::File),
            ("draft", "tree", PublicationKind::Directory),
        ]
    );
    let first = execution
        .invocations(&page(None))
        .await
        .expect("an invocation page reads");
    let foreign_cursor = ExecutionPageQuery {
        limit: Some(1),
        cursor: first.next_cursor,
    };
    assert_eq!(
        refused(execution.publications(&foreign_cursor).await),
        "WYRD_SPEC_400_VALIDATION",
        "an invocation cursor does not continue the publication listing"
    );
    for limit in [0, 201] {
        let query = ExecutionPageQuery {
            limit: Some(limit),
            cursor: None,
        };
        assert_eq!(
            refused(execution.invocations(&query).await),
            "WYRD_SPEC_400_VALIDATION"
        );
    }

    let step = |name: &str| TaskId::new(name).expect("step");
    let name = |name: &str| PublicationName::new(name).expect("name");
    let attempt = |path: Option<&str>| PublicationSelector {
        attempt: 1,
        item_index: None,
        iteration_index: None,
        path: path.map(str::to_owned),
    };
    let content = |publication: wyrd_ai::verify::Publication| publication.content;
    assert_eq!(
        content(
            execution
                .publication(&step("review"), &name("verdict"), &attempt(None))
                .await
                .expect("the JSON publication reads")
        ),
        PublicationContent::Json {
            value: json!({"ok": true})
        }
    );
    assert_eq!(
        content(
            execution
                .publication(&step("review"), &name("nothing"), &attempt(None))
                .await
                .expect("the null publication reads")
        ),
        PublicationContent::Json {
            value: serde_json::Value::Null
        }
    );
    let PublicationContent::File { manifest: file } = content(
        execution
            .publication(&step("draft"), &name("report"), &attempt(None))
            .await
            .expect("the file publication reads"),
    ) else {
        panic!("the report is a file publication");
    };
    let PublicationContent::Directory {
        manifest: directory,
    } = content(
        execution
            .publication(&step("draft"), &name("tree"), &attempt(None))
            .await
            .expect("the directory publication reads"),
    )
    else {
        panic!("the tree is a directory publication");
    };
    let paths: Vec<_> = directory
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(paths, ["a.md", "nested/b.md"]);

    let digest = |file: &wyrd_ai::verify::PublicationFile| {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(file.sha256.as_bytes())
    };
    let plan = execution
        .download(&step("draft"), &name("report"), &attempt(None))
        .await
        .expect("the file download plans");
    assert_eq!(
        (plan.size_bytes, plan.sha256),
        (file.files[0].size_bytes, digest(&file.files[0]))
    );
    let plan = execution
        .download(&step("draft"), &name("tree"), &attempt(Some("nested/b.md")))
        .await
        .expect("the directory file download plans");
    assert_eq!(
        (plan.size_bytes, plan.sha256),
        (directory.files[1].size_bytes, digest(&directory.files[1]))
    );
    for (publication, selector) in [
        ("verdict", attempt(None)),
        ("tree", attempt(None)),
        ("tree", attempt(Some("missing.md"))),
        ("report", attempt(Some("a.md"))),
    ] {
        let step = if publication == "verdict" {
            "review"
        } else {
            "draft"
        };
        assert_eq!(
            refused(
                execution
                    .download(
                        &TaskId::new(step).expect("step"),
                        &name(publication),
                        &selector
                    )
                    .await
            ),
            "WYRD_SPEC_400_VALIDATION",
            "{publication} {selector:?}"
        );
    }
    assert_eq!(
        refused(
            execution
                .publication(&step("review"), &name("verdict"), &attempt(Some("a.md")))
                .await
        ),
        "WYRD_SPEC_400_VALIDATION"
    );
    let second = PublicationSelector {
        attempt: 2,
        ..attempt(None)
    };
    assert_eq!(
        refused(
            execution
                .publication(&step("review"), &name("verdict"), &second)
                .await
        ),
        "WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND"
    );

    let grant = |name: &str, uid: &dyn std::fmt::Display| {
        json!({"resource": "executions", "action": "read", "scope": {"card": {"version": {
            "kind": "Service", "name": name, "uid": uid.to_string()
        }}}})
    };
    let session = &deployment;
    let as_key = |key: String| async move {
        Execution::connect_with(id, &session.client(&key))
            .await
            .expect("the execution handle connects")
    };
    let cards_only = json!({"resource": "cards", "action": "read", "scope": "all"});
    let cards_reader = as_key(deployment.granted_key("pages_cards", &[cards_only]).await).await;
    assert_eq!(
        refused(
            cards_reader
                .invocations(&ExecutionPageQuery::default())
                .await
        ),
        "WYRD_PERMISSION_403_DENIED_RBAC",
        "cards:read never implies executions:read"
    );
    let all_executions = json!({"resource": "executions", "action": "read", "scope": "all"});
    let reader = as_key(
        deployment
            .granted_key("pages_executions_all", &[all_executions])
            .await,
    )
    .await;
    assert!(
        reader
            .invocations(&ExecutionPageQuery::default())
            .await
            .is_ok(),
        "tenant-wide executions:read includes every parent's executions"
    );
    let run_only = json!({"resource": "verifier", "action": "run", "scope": "all"});
    let nobody = as_key(deployment.granted_key("pages_run", &[run_only]).await).await;
    assert_eq!(
        refused(nobody.invocations(&ExecutionPageQuery::default()).await),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );
    let elsewhere = as_key(
        deployment
            .granted_key("pages_elsewhere", &[grant("pages-other-subject", &other)])
            .await,
    )
    .await;
    // Without the parent the execution reads as unknown.
    assert_eq!(
        refused(elsewhere.publications(&ExecutionPageQuery::default()).await),
        "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"
    );
    let exact = as_key(
        deployment
            .granted_key("pages_exact", &[grant("pages-subject", &subject)])
            .await,
    )
    .await;
    assert_eq!(
        exact
            .publications(&ExecutionPageQuery::default())
            .await
            .expect("an exact executions:read grant reads")
            .items,
        publications
    );
    // A family grant reads and downloads exactly as the exact grant does;
    // another family's reader cannot tell the download from an unknown one.
    let family = as_key(
        deployment
            .granted_key(
                "pages_family",
                &[json!({"resource": "executions", "action": "read", "scope": {"card": {"family": {
                    "kind": "Service", "name": "pages-subject"
                }}}})],
            )
            .await,
    )
    .await;
    let planned = family
        .download(&step("draft"), &name("report"), &attempt(None))
        .await
        .expect("a family executions:read grant downloads");
    assert_eq!(
        (planned.size_bytes, planned.sha256),
        (file.files[0].size_bytes, digest(&file.files[0]))
    );
    assert_eq!(
        refused(
            elsewhere
                .download(&step("draft"), &name("report"), &attempt(None))
                .await
        ),
        "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"
    );
    let foreign = as_key(deployment.other_tenant_admin("pages-foreign").await).await;
    assert_eq!(
        refused(foreign.invocations(&ExecutionPageQuery::default()).await),
        "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND"
    );
    let viewer = as_key(deployment.key("pages_viewer", &["viewer"]).await).await;
    viewer
        .invocations(&ExecutionPageQuery::default())
        .await
        .expect("a viewer reads");
    assert_eq!(
        refused(viewer.cancel().await),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );

    let target = ExecutionArg { execution_id: id };
    let cli = |verb: ExecutionVerb, client: wyrd_ai::WyrdClient| {
        wyrd_ai::cli::execution(verb, Some(client))
    };
    let listed_by_cli = cli(
        ExecutionVerb::Publications(PageArgs {
            execution: target.clone(),
            limit: None,
            cursor: None,
        }),
        deployment.admin(),
    )
    .await
    .expect("the CLI lists publications");
    assert_eq!(
        listed_by_cli["items"],
        serde_json::to_value(&publications).expect("items")
    );
    let selected = |name: &str, path: Option<&str>| PublicationArgs {
        execution: target.clone(),
        step_id: TaskId::new("draft").expect("step"),
        name: PublicationName::new(name).expect("name"),
        attempt: 1,
        item_index: None,
        iteration_index: None,
        path: path.map(str::to_owned),
    };
    let tree = cli(
        ExecutionVerb::Publication(selected("tree", None)),
        deployment.admin(),
    )
    .await
    .expect("the CLI reads a directory publication");
    assert_eq!(
        tree["manifest"],
        serde_json::to_value(&directory).expect("manifest")
    );
    let plan = cli(
        ExecutionVerb::Download(selected("tree", Some("a.md"))),
        deployment.admin(),
    )
    .await
    .expect("the CLI plans a directory file download");
    assert_eq!(plan["size_bytes"], directory.files[0].size_bytes);
    let too_many = PageArgs {
        execution: target.clone(),
        limit: Some(201),
        cursor: None,
    };
    assert_eq!(
        refused(cli(ExecutionVerb::Invocations(too_many), deployment.admin()).await),
        "WYRD_SPEC_400_VALIDATION"
    );
    let viewer_key = deployment.key("pages_cli_viewer", &["viewer"]).await;
    assert_eq!(
        refused(
            cli(
                ExecutionVerb::Cancel(target.clone()),
                deployment.client(&viewer_key)
            )
            .await
        ),
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );

    let cancelled = execution.cancel().await.expect("the cancel commits");
    assert_eq!(
        (cancelled.execution_id, cancelled.status),
        (id, VerificationExecutionStatus::Cancelled)
    );
    let repeated = cli(ExecutionVerb::Cancel(target.clone()), deployment.admin())
        .await
        .expect("the CLI repeats the cancel");
    assert_eq!(repeated, serde_json::to_value(cancelled).expect("cancel"));
    let status = cli(ExecutionVerb::Status(target), deployment.admin())
        .await
        .expect("the CLI reads the status");
    assert_eq!(status["status"], "cancelled");
    assert_eq!(
        execution
            .publications(&ExecutionPageQuery::default())
            .await
            .expect("a cancelled execution's publications read")
            .items,
        publications
    );
    deployment.shutdown().await;
}
