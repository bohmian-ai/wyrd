//! Every built-in call is authorized as `tool:invoke` on its exact name
//! before it runs, and its domain owner still decides data access.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use skald_spec::MediaFormat;
use wyrd_runtime::{DelegationStep, PrincipalRef};
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::{CardUid, SlotName};
use wyrd_spec::vala::api::AuditDetail;
use wyrd_spec::verification::TaskId;

use super::super::workspace::{ScratchRoot, Staged};
use super::*;

use crate::control::service::ScribeRecording;
use crate::domain_state::test_support::{test_caller as caller, test_state as state, test_tenant};
use crate::state::stand_in_identity;
use vala_verify::{RunState, StateRow};

/// Process resources with room for every test here.
fn roomy() -> wyrd_runtime::resources::ProcessResources {
    wyrd_runtime::resources::ProcessResources::new(std::num::NonZeroUsize::MIN, 4 << 30, 4 << 30)
}

/// A sandbox that never spawns a worker; no test here runs Python.
///
/// # Panics
/// Panics when the empty pool cannot start.
async fn idle_sandbox(limits: HostedLimits) -> Arc<Sandbox> {
    Arc::new(
        Sandbox::start(
            PathBuf::from("/nonexistent/wyrd-server"),
            HostedLimits {
                monty_min_workers: 0,
                ..limits
            },
            &roomy(),
        )
        .await
        .expect("an empty pool starts"),
    )
}

/// An invocation as `caller` over a workspace holding `/inputs/notes.txt`.
///
/// # Panics
/// Panics when the workspace does not materialize or the sandbox does not
/// start.
async fn invocation(caller: Caller, limits: HostedLimits) -> Invocation {
    let workspace = Workspace::materialize(
        vec![Staged {
            path: "/inputs/notes.txt".to_owned(),
            bytes: b"alpha\nbeta\n".to_vec(),
            format: Some(MediaFormat::Text),
            sources: BTreeSet::from([SlotName::new("notes").expect("slot")]),
        }],
        limits,
        None,
    )
    .expect("workspace materializes");
    let state = state().await;
    Invocation {
        evidence: Arc::new(TenantEvidence::new(
            state.clone(),
            caller.clone(),
            limits,
            wyrd_runtime::resources::ByteLedger::new(u64::MAX),
            crate::hosted::index::CitationIndex::unbounded(),
        )),
        state,
        caller,
        workspace: Some(Arc::new(workspace)),
        sandbox: idle_sandbox(limits).await,
        deadline: Instant::now() + Duration::from_secs(30),
        code_budget: Arc::new(Mutex::new(limits.agent_code_budget)),
        publisher: None,
        limits,
        work: TaskTracker::new(),
        envelopes: Envelopes::default(),
        references: EvidenceReferences::new(),
        external: Arc::default(),
        delivered: Arc::default(),
    }
}

/// The stable code of a structured failure.
///
/// # Panics
/// Panics on success or an unstructured failure.
fn code(result: Result<Value, ToolError>) -> String {
    match result {
        Err(ToolError::StructuredInvocation(problem)) => problem.code,
        other => panic!("expected a structured failure, got {other:?}"),
    }
}

/// Only an exact or global tool grant runs a tool; the denial comes first,
/// and interleaved callers never share authority.
///
/// # Panics
/// Panics when a tool runs without its grant or a grant leaks across calls.
#[test]
fn tools_require_their_exact_invoke_grant() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let exact = invocation(
            caller([Permission::tool_invoke(BuiltinTool::FsRead)]),
            limits,
        )
        .await;
        let global = invocation(caller([Permission::tool_invoke_any()]), limits).await;
        let none = invocation(caller([]), limits).await;
        let read = json!({"path": "/inputs/notes.txt"});

        assert_eq!(
            exact
                .call(BuiltinTool::FsRead, None, read.clone(), None)
                .await
                .expect("granted")["units"][1]["text"],
            "beta"
        );
        assert_eq!(
            code(
                none.call(BuiltinTool::FsRead, None, read.clone(), None)
                    .await
            ),
            "WYRD_PERMISSION_403_DENIED_RBAC"
        );
        assert_eq!(
            code(
                exact
                    .call(BuiltinTool::FsList, None, json!({"path": "/inputs"}), None)
                    .await
            ),
            "WYRD_PERMISSION_403_DENIED_RBAC"
        );
        assert!(
            global
                .call(BuiltinTool::FsSearch, None, json!({"query": "ALPHA"}), None)
                .await
                .is_ok()
        );
        assert_eq!(
            code(
                none.call(BuiltinTool::CodeRun, None, json!({"source": "1"}), None)
                    .await
            ),
            "WYRD_PERMISSION_403_DENIED_RBAC"
        );
    });
}

/// A tool grant gives no data access and data access gives no tool grant.
///
/// The query's own table decision is Oracle's and needs a live Oracle;
/// `pg_hosted_artifacts::recovered_authority_bounds_every_agent_tool`
/// proves it. Here the query proves only that data access without a tool
/// grant is refused.
///
/// # Panics
/// Panics when either grant alone reaches Card or Bifrost data.
#[test]
fn tool_and_domain_grants_are_both_required() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let tools_only = invocation(caller([Permission::tool_invoke_any()]), limits).await;
        let data_only = invocation(
            caller([Permission::card_read(), Permission::bifrost_query_read()]),
            limits,
        )
        .await;
        let denied = |result: &Result<Value, ToolError>| {
            matches!(result, Err(ToolError::StructuredInvocation(problem)) if problem.status == 403)
        };
        for (tool, args) in [
            (BuiltinTool::CardsList, json!({})),
            (BuiltinTool::BifrostListTables, json!({})),
        ] {
            let result = tools_only.call(tool, None, args, None).await;
            assert!(denied(&result), "{tool:?}: {result:?}");
        }
        for (tool, args) in [
            (BuiltinTool::CardsList, json!({})),
            (BuiltinTool::BifrostQuery, json!({"sql": "SELECT 1"})),
        ] {
            let result = data_only.call(tool, None, args, None).await;
            assert_eq!(code(result), "WYRD_PERMISSION_403_DENIED_RBAC", "{tool:?}");
        }
    });
}

/// Arguments cannot carry authentication context, and `code.run` stops at
/// the call's spent Python budget.
///
/// # Panics
/// Panics when a forged field or a spent budget is accepted.
#[test]
fn tools_refuse_forged_arguments_and_spent_budgets() {
    wyrd_runtime::runtime().block_on(async {
        let invocation = invocation(
            caller([Permission::tool_invoke_any()]),
            HostedLimits {
                agent_code_budget: Duration::ZERO,
                ..HostedLimits::default()
            },
        )
        .await;
        for (tool, args) in [
            (BuiltinTool::FsRead, json!({"path": "/inputs/notes.txt", "principal": "admin"})),
            (BuiltinTool::BifrostQuery, json!({"sql": "SELECT 1", "tenant": "other"})),
            (BuiltinTool::CardsList, json!({"delegation_chain": []})),
        ] {
            let result = invocation.call(tool, None, args, None).await;
            assert!(matches!(result, Err(ToolError::InvalidInput(_))), "{tool:?}: {result:?}");
        }
        let spent = invocation.call(BuiltinTool::CodeRun, None, json!({"source": "1"}), None).await;
        assert!(
            matches!(&spent, Err(ToolError::Invocation { detail, .. }) if detail.contains("budget")),
            "{spent:?}"
        );
    });
}

/// A filesystem reading tool without a declared workspace or a scratch
/// writer fails before any tool is bound, and so does `publish` outside a
/// step attempt of an execution; `fs.write` and `code.run` get private
/// scratch the reading tools may read, and Card and Bifrost tools need none.
///
/// # Panics
/// Panics when a reading tool or an unbound `publish` opens, or a
/// scratch-only tool is refused.
#[test]
fn reading_tools_need_a_declared_workspace() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let tools = HostedTools::new(
            state().await,
            caller([Permission::tool_invoke_any()]),
            Arc::new(TenantEvidence::new(
                state().await,
                caller([]),
                limits,
                wyrd_runtime::resources::ByteLedger::new(u64::MAX),
                crate::hosted::index::CitationIndex::unbounded(),
            )),
            Arc::new(Workspaces::new(limits, &roomy(), std::env::temp_dir())),
            idle_sandbox(limits).await,
            limits,
        );
        let id = TaskId::new("review").expect("task id");
        let deadline = Instant::now() + Duration::from_secs(30);
        let none = BTreeMap::new();
        let producer = Producer {
            step_id: id.clone(),
            item_index: None,
            iteration_index: None,
            attempt: 1,
        };
        for (tool, producer) in [
            (BuiltinTool::FsRead, None),
            (BuiltinTool::Publish, None),
            (BuiltinTool::Publish, Some(&producer)),
        ] {
            let refused = tools
                .open(&id, &none, deadline, &[tool], &[], producer)
                .await
                .err()
                .expect("refused");
            assert!(matches!(refused, BlockError::Terminal { .. }), "{refused}");
        }
        for declared in [
            &[BuiltinTool::CardsGet, BuiltinTool::BifrostQuery][..],
            &[BuiltinTool::FsWrite, BuiltinTool::CodeRun],
            &[
                BuiltinTool::FsWrite,
                BuiltinTool::FsRead,
                BuiltinTool::FsList,
            ],
        ] {
            assert!(
                tools
                    .open(&id, &none, deadline, declared, &[], None)
                    .await
                    .is_ok(),
                "{declared:?}"
            );
        }
    });
}

/// An action's Python budget survives its attempts; other actions start
/// full.
///
/// # Panics
/// Panics when a retry restores spent time or actions share a budget.
#[test]
fn retries_keep_their_actions_spent_time() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let tools = HostedTools::new(
            state().await,
            caller([]),
            Arc::new(TenantEvidence::new(
                state().await,
                caller([]),
                limits,
                wyrd_runtime::resources::ByteLedger::new(u64::MAX),
                crate::hosted::index::CitationIndex::unbounded(),
            )),
            Arc::new(Workspaces::new(limits, &roomy(), std::env::temp_dir())),
            idle_sandbox(limits).await,
            limits,
        );
        let review = TaskId::new("review").expect("task id");
        *tools.code_budget(&review).lock().expect("budget") = Duration::from_secs(1);
        assert_eq!(
            *tools.code_budget(&review).lock().expect("budget"),
            Duration::from_secs(1)
        );
        assert_eq!(
            *tools
                .code_budget(&TaskId::new("other").expect("task id"))
                .lock()
                .expect("budget"),
            limits.agent_code_budget
        );
    });
}

/// A fresh queued execution state of Verifier `verifier` for `caller`,
/// staging its revisions on `state`'s outbox under a lease never lost.
///
/// # Panics
/// Panics when a `UUIDv7` is not a Card UID.
fn execution(
    state: &VerificationState,
    caller: &Caller,
    verifier: &CardUid,
) -> Arc<HostedRunState> {
    let subject = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("uid");
    Arc::new(RunState::new(
        ScribeRecording::new(
            Arc::clone(state.bifrost.scribe_outbox()),
            state.resources.workloads().clone(),
        ),
        test_tenant(),
        StateRow {
            execution_id: wyrd_spec::ids::ExecutionId::new_v7(),
            identity: stand_in_identity(verifier, &subject),
            verifier_uid: verifier.clone(),
            card_uid: subject,
            owner_card_uid: None,
            run_id: None,
            deployment_environment: None,
            attribution: wyrd_spec::auth::Attribution::new(
                caller.principal.id,
                caller.principal.id,
            ),
        },
        (0, wyrd_spec::verification::state::ExecutionState::fresh()),
        Instant::now() + Duration::from_secs(30),
        tokio_util::sync::CancellationToken::new(),
    ))
}

/// A `/work` file publication is a File operation of the receiving
/// boundary: a delegated caller, executed by another actor, holding
/// `verifier:run` on exactly its Verifier stages one `tool:invoke` and one
/// File decision, both allowed and both with the caller's request, subject,
/// actor, and delegation, and a replay with the scratch gone returns
/// the original receipt. A JSON value creates no File and stages only its
/// tool decision. A caller holding only the `publish` grant is denied at the
/// File decision before any File work, so a missing path answers the denial.
///
/// # Panics
/// Panics when a decision is missing, extra, or misattributed, a receipt
/// differs, or the tool-only caller reaches File work.
#[test]
fn file_publications_decide_their_file_permission() {
    wyrd_runtime::runtime().block_on(async {
        let (recorded, scribe) =
            crate::domain_state::test_support::test_state_with_recording_scribe();
        let verifier = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("uid");
        let limits = HostedLimits::default();
        let producer = Producer {
            step_id: TaskId::new("draft").expect("task id"),
            item_index: None,
            iteration_index: None,
            attempt: 1,
        };
        let publishing = async |caller: Caller| {
            let run = execution(&recorded, &caller, &verifier);
            Invocation {
                state: recorded.clone(),
                publisher: Some(
                    Publisher::bind(Some(&run), Some(&producer)).expect("a step of an execution"),
                ),
                ..invocation(caller, limits).await
            }
        };
        let decisions = async |caller: &Caller| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            assert_eq!(recorded.bifrost.scribe_outbox().settle(deadline).await, 0);
            scribe
                .audit_decisions()
                .into_iter()
                .filter(|row| row.request_id == caller.request_id.as_str())
                .map(|row| {
                    let attribution = caller.attribution();
                    assert_eq!(
                        (row.sub_principal_id, row.act_principal_id),
                        (
                            attribution.sub_principal_id.as_uuid(),
                            attribution.act_principal_id.as_uuid()
                        ),
                        "{} keeps the caller's subject and actor",
                        row.operation
                    );
                    let delegation = (!caller.delegation_chain.is_empty()).then(|| {
                        serde_json::to_value(AuditDetail::DelegationAttribution {
                            delegation_chain: wyrd_runtime::audit_delegation_chain(
                                &caller.delegation_chain,
                            ),
                        })
                        .expect("the delegation detail serializes")
                    });
                    assert_eq!(
                        row.detail, delegation,
                        "{} keeps the caller's delegation",
                        row.operation
                    );
                    (row.operation, row.resource, row.permission, row.outcome)
                })
                .collect::<Vec<_>>()
        };
        let row = |operation: &str, resource: &str, permission: Permission, outcome: &str| {
            (
                operation.to_owned(),
                resource.to_owned(),
                permission.to_string(),
                outcome.to_owned(),
            )
        };
        let invoke = |tool: BuiltinTool| {
            row(
                OPERATION,
                tool.as_str(),
                Permission::tool_invoke(tool),
                "allowed",
            )
        };
        let files = |outcome| {
            row(
                "verification.publication.files",
                "publication:tree",
                Permission::verifier_run_any(),
                outcome,
            )
        };

        let delegator = caller([]).principal;
        let granted = Caller {
            delegation_chain: vec![DelegationStep {
                principal: PrincipalRef::from_principal(&delegator),
            }],
            executed_by: Some(PrincipalId::new(uuid::Uuid::now_v7())),
            ..caller([
                Permission::tool_invoke_any(),
                Permission::verifier_run(wyrd_spec::auth::CardPermissionScope::version(
                    wyrd_spec::envelope::CardKind::Verifier,
                    wyrd_spec::ids::CardName::new("publisher").expect("name"),
                    verifier.clone(),
                )),
            ])
        };
        let publisher = publishing(granted.clone()).await;
        publisher
            .call(
                BuiltinTool::FsWrite,
                None,
                json!({"path": "/work/tree/a.md", "content": "alpha"}),
                None,
            )
            .await
            .expect("the scratch file writes");
        let tree = json!({"name": "tree", "path": "/work/tree"});
        let receipt = json!({"name": "tree", "kind": "directory"});
        assert_eq!(
            publisher
                .call(BuiltinTool::Publish, Some("p-tree"), tree.clone(), None)
                .await
                .expect("the tree publishes"),
            receipt
        );
        assert_eq!(
            publisher
                .call(
                    BuiltinTool::Publish,
                    Some("p-json"),
                    json!({"name": "j", "value": 1}),
                    None
                )
                .await
                .expect("the value publishes"),
            json!({"name": "j", "kind": "json"})
        );
        std::fs::remove_dir_all(
            publisher
                .workspace()
                .expect("scratch")
                .work_dir()
                .join("tree"),
        )
        .expect("scratch removed");
        assert_eq!(
            publisher
                .call(BuiltinTool::Publish, Some("p-tree"), tree, None)
                .await
                .expect("the replay answers its receipt"),
            receipt,
            "a replay needs no scratch and uploads nothing"
        );
        assert_eq!(
            decisions(&granted).await,
            [
                invoke(BuiltinTool::FsWrite),
                invoke(BuiltinTool::Publish),
                files("allowed"),
                invoke(BuiltinTool::Publish),
                invoke(BuiltinTool::Publish),
                files("allowed"),
            ],
            "the tool and File decisions are separate; JSON makes no File decision"
        );

        let tool_only = caller([Permission::tool_invoke(BuiltinTool::Publish)]);
        let denied = publishing(tool_only.clone())
            .await
            .call(
                BuiltinTool::Publish,
                Some("p-ghost"),
                json!({"name": "tree", "path": "/work/missing"}),
                None,
            )
            .await;
        assert_eq!(code(denied), "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(
            decisions(&tool_only).await,
            [invoke(BuiltinTool::Publish), files("denied"),],
            "the File decision precedes any File work"
        );
    });
}

/// Interrupted blocking workspace work keeps the workspace until it
/// settles.
///
/// An extraction is held after it starts and its call is dropped. Until it
/// is released, `/work` stays locked, the tracked work stays unsettled, and
/// the workspace keeps its directory and its admission. Once released, the
/// extraction completes into the still-present workspace, the work
/// settles, the last owner's drop removes the directory and returns its
/// scratch charge, and a new workspace extracts normally.
///
/// # Panics
/// Panics when the workspace is released, unlocked, or settled before the
/// interrupted work ends, or is not reusable after it.
#[test]
fn extraction_settles_before_workspace_release() {
    use futures_util::FutureExt as _;

    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let scratch = ScratchRoot {
            dir: std::env::temp_dir(),
            ledger: wyrd_runtime::resources::ByteLedger::new(1 << 30),
        };
        let workspace = |scratch: &ScratchRoot| {
            Arc::new(
                Workspace::materialize(
                    vec![Staged {
                        path: "/inputs/notes.txt".to_owned(),
                        bytes: b"alpha\nbeta\n".to_vec(),
                        format: Some(MediaFormat::Text),
                        sources: BTreeSet::from([SlotName::new("notes").expect("slot")]),
                    }],
                    limits,
                    scratch.clone(),
                )
                .expect("workspace materializes"),
            )
        };
        let held = workspace(&scratch);
        let root = held.work_dir();
        let interrupted = Invocation {
            workspace: Some(Arc::clone(&held)),
            ..invocation(caller([Permission::tool_invoke_any()]), limits).await
        };
        let (started, on_start) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        {
            let writer = held.writer().await;
            let call = interrupted.blocking(move || {
                started.send(()).expect("the test awaits the start");
                gate.recv().expect("the test releases the work");
                writer.extract("/inputs/notes.txt", "/work/notes.json")
            });
            tokio::pin!(call);
            tokio::select! {
                ended = &mut call => panic!("the work ended while held: {ended:?}"),
                started = on_start => started.expect("the work starts"),
            }
        }
        assert!(
            held.writer().now_or_never().is_none(),
            "/work stays locked by the interrupted work"
        );
        let work = interrupted.work.clone();
        work.close();
        drop(interrupted);
        let settled = work.wait();
        tokio::pin!(settled);
        drop(held);
        assert!(
            (&mut settled).now_or_never().is_none(),
            "the interrupted work is still tracked"
        );
        assert!(root.is_dir(), "the workspace outlives its interrupted work");
        assert!(scratch.ledger.used() > 0, "the scratch charge stays held");
        release.send(()).expect("the work waits for release");
        settled.await;
        assert!(!root.exists(), "the last owner removes the workspace");
        assert_eq!(scratch.ledger.used(), 0, "the scratch charge returns");

        let fresh = workspace(&scratch);
        let reused = Invocation {
            workspace: Some(Arc::clone(&fresh)),
            ..invocation(caller([Permission::tool_invoke_any()]), limits).await
        };
        let extracted = reused
            .call(
                BuiltinTool::FsExtract,
                None,
                json!({"path": "/inputs/notes.txt", "output_path": "/work/notes.json"}),
                None,
            )
            .await
            .expect("a new workspace extracts");
        assert_eq!(extracted["output_path"], json!("/work/notes.json"));
        assert!(fresh.work_dir().join("notes.json").is_file());
    });
}

/// A dropped built-in call stops its task: the tool never runs and the
/// session's tracked work settles while the tool is still waiting.
///
/// The call waits for `/work`, which the test holds. Dropping the call
/// must abort the task it runs on, so the session settles at once, and
/// releasing `/work` afterwards writes nothing.
///
/// # Panics
/// Panics when the dropped call keeps its task, or writes once released.
#[test]
fn a_dropped_call_stops_its_task() {
    wyrd_runtime::runtime().block_on(async {
        let invocation = Arc::new(
            invocation(
                caller([Permission::tool_invoke_any()]),
                HostedLimits::default(),
            )
            .await,
        );
        let workspace = Arc::clone(invocation.workspace().expect("workspace"));
        let writer = workspace.writer().await;
        {
            let call = invocation.spawn(
                BuiltinTool::FsWrite,
                None,
                json!({"path": "/work/late.txt", "content": "late"}),
            );
            tokio::pin!(call);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut call)
                    .await
                    .is_err(),
                "the call waits for /work"
            );
            assert_eq!(invocation.work.len(), 1, "the call runs on its own task");
        }
        let work = invocation.work.clone();
        work.close();
        tokio::time::timeout(Duration::from_secs(5), work.wait())
            .await
            .expect("dropping the call stops its task");
        drop(writer);
        tokio::task::yield_now().await;
        assert!(
            !workspace.work_dir().join("late.txt").exists(),
            "the dropped call never writes"
        );
    });
}

/// A `code.run` waiting for `/work` ends at its own Python deadline, not
/// the attempt's.
///
/// While another writer holds `/work` past the call's code timeout, the
/// call fails on that deadline with a typed time-limit stop, long before
/// the attempt deadline and without reaching a worker (this sandbox has
/// none to start). The waited time stays spent: the next call gets only
/// what is left and fails when it runs out, and the one after finds the
/// budget spent.
///
/// # Panics
/// Panics when the call outlives its deadline, reaches the sandbox, or a
/// waited-out call returns its time.
#[test]
fn code_workspace_wait_obeys_operation_deadline() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits {
            code_timeout: Duration::from_millis(300),
            agent_code_budget: Duration::from_millis(450),
            ..HostedLimits::default()
        };
        let invocation = invocation(caller([Permission::tool_invoke_any()]), limits).await;
        let _writer = invocation.workspace().expect("workspace").writer().await;
        let stop = |result: Result<Value, ToolError>| match result {
            Err(ToolError::Invocation {
                cause: Some(cause), ..
            }) => match cause.downcast::<BlockError>() {
                Ok(error) => *error,
                Err(cause) => panic!("an untyped stop: {cause}"),
            },
            other => panic!("expected a typed stop, got {other:?}"),
        };
        let code = json!({"source": "1"});
        let began = Instant::now();
        let first = stop(
            invocation
                .call(BuiltinTool::CodeRun, None, code.clone(), None)
                .await,
        );
        let waited = began.elapsed();
        assert!(
            matches!(&first, BlockError::Terminal { reason } if reason.contains("time limit")),
            "{first}"
        );
        assert!(
            waited >= limits.code_timeout && waited < Duration::from_secs(5),
            "the wait ends at the code deadline: {waited:?}"
        );
        let left = *invocation.code_budget.lock().expect("budget");
        assert!(
            left <= limits.agent_code_budget.saturating_sub(limits.code_timeout),
            "the waited time stays spent: {left:?}"
        );
        let second = stop(
            invocation
                .call(BuiltinTool::CodeRun, None, code.clone(), None)
                .await,
        );
        assert!(
            matches!(&second, BlockError::Terminal { reason } if reason.contains("time limit")),
            "{second}"
        );
        let spent = stop(
            invocation
                .call(BuiltinTool::CodeRun, None, code, None)
                .await,
        );
        assert!(
            matches!(&spent, BlockError::Terminal { reason } if reason.contains("budget is spent")),
            "{spent}"
        );
    });
}

/// Hosted inspection reuses the index for an original. A scratch copy
/// with identical bytes has no authority to use that index.
///
/// # Panics
/// Panics if either view changes the text or the wrong source uses storage.
#[test]
fn inspection_indexes_only_the_original_document() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let mut session = invocation(
            caller([Permission::tool_invoke(BuiltinTool::ArtifactsOpen)]),
            limits,
        )
        .await;
        let json = r#"{"policy":"refund"}"#;
        let workspace = Workspace::materialize(
            vec![Staged {
                path: "/inputs/policy.json".to_owned(),
                bytes: json.as_bytes().to_vec(),
                format: Some(MediaFormat::Json),
                sources: BTreeSet::from([SlotName::new("policy").expect("slot")]),
            }],
            limits,
            None,
        )
        .expect("workspace opens");
        let workspace = Arc::new(workspace);
        workspace
            .writer()
            .await
            .write("/work/copy.json", json)
            .expect("write scratch copy");
        session.workspace = Some(workspace);
        let index = session.evidence.index();
        for (path, builds, hits) in [
            ("/inputs/policy.json", 1, 0),
            ("/work/copy.json", 1, 0),
            ("/inputs/policy.json", 1, 1),
        ] {
            let opened = session
                .content(
                    BuiltinTool::ArtifactsOpen,
                    None,
                    json!({"source": {"workspace": {"path": path}}, "selection": {"text": {}}}),
                    None,
                )
                .await
                .expect("open document");
            assert_eq!(
                opened.value["content"]["text"]["units"][0]["text"],
                "refund"
            );
            let counts = index.index.counts();
            assert_eq!(
                (counts.extracted, counts.memory_hit, counts.storage_hit),
                (builds, hits, 0),
                "{path}"
            );
        }
    });
}

/// What `artifacts.open` returns stays charged to process memory while the
/// attempt's session keeps it for the model, after the call returns, and
/// the charge returns when the session drops, as it does whether the
/// attempt succeeds, fails, or is cancelled.
///
/// # Panics
/// Panics when the open fails, its content is held uncharged, or the
/// charge outlives the session, including a cancelled attempt's.
#[test]
fn opened_content_stays_charged_until_the_session_drops() {
    wyrd_runtime::runtime().block_on(async {
        let invocation = invocation(
            caller([Permission::tool_invoke(BuiltinTool::ArtifactsOpen)]),
            HostedLimits::default(),
        )
        .await;
        let memory = invocation.evidence.memory().clone();
        let output = invocation
            .content(
                BuiltinTool::ArtifactsOpen,
                None,
                json!({"source": {"workspace": {"path": "/inputs/notes.txt"}}, "selection": {"text": {}}}),
                None,
            )
            .await
            .expect("the workspace file opens");
        assert_eq!(output.value["content"]["text"]["units"][1]["text"], "beta");
        let held = memory.used();
        assert!(held >= "alphabeta".len() as u64, "{held} bytes charged");
        drop(output);
        assert_eq!(
            memory.used(),
            held,
            "the model's conversation still holds the content"
        );
        drop(invocation);
        assert_eq!(memory.used(), 0, "the charge returns with the session");

        // A cancelled attempt drops its session mid-run, returning the charge.
        let session = self::invocation(
            caller([Permission::tool_invoke(BuiltinTool::ArtifactsOpen)]),
            HostedLimits::default(),
        )
        .await;
        let memory = session.evidence.memory().clone();
        let (opened, held) = tokio::sync::oneshot::channel();
        let attempt = tokio::spawn(async move {
            let output = session
                .content(
                    BuiltinTool::ArtifactsOpen,
                    None,
                    json!({"source": {"workspace": {"path": "/inputs/notes.txt"}}, "selection": {"text": {}}}),
                    None,
                )
                .await
                .expect("the workspace file opens");
            drop(output);
            opened.send(()).expect("the test waits for the open");
            std::future::pending::<()>().await;
        });
        held.await.expect("the attempt opened the file");
        assert!(memory.used() > 0, "the running attempt holds the content");
        attempt.abort();
        assert!(attempt.await.expect_err("the attempt was cancelled").is_cancelled());
        assert_eq!(memory.used(), 0, "the charge returns when the attempt is cancelled");
    });
}

/// An exact original's image, table, or text open keeps the reference IDs
/// its result returns charged with the content they accompany, beside the
/// citations the workspace stores for them, and every repeated open adds
/// its own; a ledger with room for a stored citation but not its ID is
/// refused busy, with no reference issued or charge left behind.
///
/// # Panics
/// Panics when a returned ID is uncharged, a stored citation is omitted or
/// charged twice, a cramped ledger issues a reference or is not busy, or a
/// charge outlives the session.
#[test]
fn citable_results_charge_their_returned_references() {
    use wyrd_spec::registry::{
        ArtifactSelection, Crop, ImageSelection, TableSelection, TextSelection,
    };

    /// A complete one-pixel PNG.
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let png =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PIXEL).expect("base64");
    let csv = b"n,label\n1,a\n2,b\n3,c\n".to_vec();
    let original: ArtifactFileRef = serde_json::from_value(json!({
        "card": {"kind": "Artifact", "name": "desk", "version": "1.0.0"},
        "path": "data",
    }))
    .expect("an exact original");
    let ids = |content: &OpenedContent| -> Vec<Option<String>> {
        match content {
            OpenedContent::Image(image) => vec![image.reference.clone()],
            OpenedContent::Table(table) => {
                table.rows.iter().map(|row| row.reference.clone()).collect()
            }
            OpenedContent::Text(text) => text
                .units
                .iter()
                .map(|unit| unit.reference.clone())
                .collect(),
        }
    };
    let busy = |result: Result<(), ToolError>| match result {
        Err(ToolError::Invocation { cause, .. }) => assert!(
            cause
                .as_ref()
                .and_then(|cause| cause.downcast_ref::<BlockError>())
                .is_some_and(|cause| matches!(cause, BlockError::Busy { .. })),
            "{cause:?}"
        ),
        other => panic!("a cramped ledger issued references: {other:?}"),
    };

    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        for (bytes, format, selection) in [
            (
                png.clone(),
                MediaFormat::Png,
                ArtifactSelection::Image(ImageSelection {
                    crop: Some(Crop {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    }),
                    page: None,
                }),
            ),
            (
                csv.clone(),
                MediaFormat::Csv,
                ArtifactSelection::Table(TableSelection::default()),
            ),
            (
                csv.clone(),
                MediaFormat::Csv,
                ArtifactSelection::Text(TextSelection::default()),
            ),
        ] {
            let resources = wyrd_runtime::resources::ProcessResources::new(
                std::num::NonZeroUsize::MIN,
                1 << 40,
                4 << 30,
            );
            let memory = resources.memory().clone();
            let session = invocation(caller([Permission::tool_invoke_any()]), limits).await;
            let workspace = Workspaces::new(limits, &resources, std::env::temp_dir())
                .open(&BTreeMap::new(), &session.evidence)
                .await
                .expect("an empty workspace opens");
            let session = Invocation {
                workspace: Some(Arc::new(workspace)),
                ..session
            };
            let slot = session.evidence.consume(&original.card, &original.path);
            let stored = (std::mem::size_of::<Citation>() + slot.as_str().len()) as u64;
            let read = || {
                Selection {
                    index: None,
                    bytes: &bytes,
                    sha256: Sha256Hex::digest(&bytes),
                    format: Some(format),
                    result_max_bytes: limits.tool_result_max_bytes,
                    limits: limits.extract(),
                    memory: &memory,
                }
                .read(selection.clone())
                .expect("the selection reads")
            };

            // Each open's IDs grow its content charge, held until the
            // session drops, beside one stored citation per ID.
            let mut expected = 0;
            let mut seen = BTreeSet::new();
            for _ in 0..2 {
                let selected = read();
                let (mut content, mut charge) = (selected.content, selected.charge);
                let selected_bytes = charge.bytes();
                session
                    .cite(&original, &mut content, &selected.located, &mut charge)
                    .expect("the references are issued");
                let issued: Vec<String> = ids(&content)
                    .into_iter()
                    .map(|id| id.expect("every citable part is referenced"))
                    .collect();
                let id_bytes = issued.iter().map(String::len).sum::<usize>() as u64;
                assert_eq!(
                    charge.bytes(),
                    selected_bytes + id_bytes,
                    "{format}: the returned IDs are charged with the content"
                );
                expected += charge.bytes() + issued.len() as u64 * stored;
                session.delivered.keep(charge);
                assert_eq!(
                    memory.used(),
                    expected,
                    "{format}: content, IDs, and stored citations are each charged once"
                );
                assert!(
                    issued.into_iter().all(|id| seen.insert(id)),
                    "IDs are fresh"
                );
            }
            drop(session);
            assert_eq!(
                memory.used(),
                0,
                "{format}: every charge returns with the session"
            );

            // Room for the content and one stored citation, but not its ID.
            let session = invocation(caller([Permission::tool_invoke_any()]), limits).await;
            let workspace = Workspaces::new(limits, &resources, std::env::temp_dir())
                .open(&BTreeMap::new(), &session.evidence)
                .await
                .expect("an empty workspace opens");
            let session = Invocation {
                workspace: Some(Arc::new(workspace)),
                ..session
            };
            let selected = read();
            let (mut content, mut charge) = (selected.content, selected.charge);
            let filler = memory
                .try_charge(memory.limit() - memory.used() - stored)
                .expect("the filler fits");
            busy(session.cite(&original, &mut content, &selected.located, &mut charge));
            assert!(
                ids(&content).iter().all(Option::is_none),
                "{format}: no ID is copied into refused content"
            );
            assert_eq!(
                memory.used(),
                filler.bytes() + charge.bytes(),
                "{format}: the refused ID's stored citation is not kept"
            );
            drop(filler);
            session
                .cite(&original, &mut content, &selected.located, &mut charge)
                .expect("the references are issued once memory frees");
            let first = ids(&content)[0].clone().expect("referenced");
            assert!(
                first.ends_with("-1"),
                "{format}: the refusal issued nothing before {first}"
            );
            drop((charge, content, session));
            assert_eq!(memory.used(), 0, "{format}: a refused issue holds nothing");
        }
    });
}

/// A workspace-free open that can afford one ID but not two cannot leave
/// the first ID available to a model that never received the reply.
///
/// # Panics
/// Panics on an incomplete selection, a leaked reservation or a usable
/// reference from the refused opening.
#[test]
fn workspace_free_open_rolls_back_a_partly_admitted_reply() {
    use wyrd_spec::registry::{ArtifactSelection, TextSelection};

    let memory = with_judge(&roomy(), true, None, |session| {
        let limits = session.limits;
        let memory = session.evidence.memory().clone();
        let original: ArtifactFileRef = serde_json::from_value(json!({
            "card": {"kind": "Artifact", "name": "desk", "version": "1.0.0"},
            "path": "policy.txt",
        }))
        .expect("original");
        let read = |bytes: &[u8]| {
            Selection {
                index: None,
                bytes,
                sha256: Sha256Hex::digest(bytes),
                format: Some(MediaFormat::Text),
                result_max_bytes: limits.tool_result_max_bytes,
                limits: limits.extract(),
                memory: &memory,
            }
            .read(ArtifactSelection::Text(TextSelection::default()))
            .expect("text selection")
        };
        let mut single = read(b"first");
        let before = memory.used();
        session
            .cite(
                &original,
                &mut single.content,
                &single.located,
                &mut single.charge,
            )
            .expect("one line fits");
        let one = memory.used() - before;
        assert!(one > 0);
        let OpenedContent::Text(text) = &single.content else {
            panic!("text selection")
        };
        let delivered = text.units[0].reference.as_deref().expect("delivered ID");
        let prior = session
            .references
            .resolve(delivered)
            .expect("delivered reference");
        let mut pair = read(b"first\nother");
        assert_eq!(pair.located.len(), 2);
        let baseline = memory.used();
        let filler = memory
            .try_charge(memory.limit() - baseline - one)
            .expect("one admission left");
        let result = session.cite(
            &original,
            &mut pair.content,
            &pair.located,
            &mut pair.charge,
        );
        assert!(
            matches!(&result, Err(ToolError::Invocation { cause, .. })
            if matches!(cause.as_ref().and_then(|e| e.downcast_ref::<BlockError>()), Some(BlockError::Busy { .. }))),
            "{result:?}"
        );
        drop(filler);
        assert_eq!(session.references.resolve(delivered), Some(prior));
        let OpenedContent::Text(text) = &pair.content else {
            panic!("text selection")
        };
        for id in text
            .units
            .iter()
            .filter_map(|unit| unit.reference.as_deref())
        {
            assert_eq!(session.references.resolve(id), None, "undelivered ID");
        }
        let prefix = delivered.rsplit_once('-').expect("numbered reference").0;
        for suffix in [2, 3] {
            assert_eq!(
                session.references.resolve(&format!("{prefix}-{suffix}")),
                None
            );
        }
        drop(pair);
        assert_eq!(memory.used(), before + one, "no refused reference remains");
        let mut retry = read(b"first\nother");
        session
            .cite(
                &original,
                &mut retry.content,
                &retry.located,
                &mut retry.charge,
            )
            .expect("the full reply fits once capacity returns");
        let OpenedContent::Text(text) = &retry.content else {
            panic!("text selection")
        };
        for unit in &text.units {
            let id = unit.reference.as_deref().expect("retry ID");
            assert_eq!(
                session
                    .references
                    .resolve(id)
                    .expect("local ID")
                    .locator
                    .as_ref(),
                Some(&unit.locator)
            );
        }
        drop((single, retry));
        memory
    });
    assert_eq!(memory.used(), 0);
}

/// An exact opened unit remains selectable after the open result disappears.
/// Room for metadata alone must not authorize even one payload-sized copy.
///
/// # Panics
/// Panics on missing admission, a premature copy or an early or late refund.
#[test]
fn workspace_free_open_reserves_before_retaining_passage_bytes() {
    use wyrd_dev_fixtures::alloc::CountingAllocator;
    use wyrd_spec::registry::{ArtifactSelection, TextSelection};

    let (reader, id, memory, bytes) = with_judge(&roomy(), true, None, |session| {
        let limits = session.limits;
        let memory = session.evidence.memory().clone();
        let original: ArtifactFileRef = serde_json::from_value(json!({
            "card": {"kind": "Artifact", "name": "desk", "version": "1.0.0"},
            "path": "policy.txt",
        }))
        .expect("original");
        let passage = "é".repeat(16 * 1024);
        let read = |bytes: &[u8]| {
            Selection {
                index: None,
                bytes,
                sha256: Sha256Hex::digest(bytes),
                format: Some(MediaFormat::Text),
                result_max_bytes: limits.tool_result_max_bytes,
                limits: limits.extract(),
                memory: &memory,
            }
            .read(ArtifactSelection::Text(TextSelection::default()))
            .expect("whole unit")
        };
        let mut short = read(b"policy");
        let before = memory.used();
        session
            .cite(
                &original,
                &mut short.content,
                &short.located,
                &mut short.charge,
            )
            .expect("short unit fits");
        let admission = memory.used() - before;
        assert!(admission > 0 && admission < passage.len() as u64);
        let OpenedContent::Text(short_text) = &short.content else {
            panic!("text selection")
        };
        let prior = short_text.units[0].reference.as_deref().expect("short ID");
        let prefix = prior.rsplit_once('-').expect("numbered ID").0;
        let next = format!("{prefix}-2");
        let mut selected = read(passage.as_bytes());
        let OpenedContent::Text(text) = &selected.content else {
            panic!("text selection")
        };
        assert_eq!(text.units[0].text, passage);
        let (copy, copied) = CountingAllocator::measure(|| passage.clone());
        assert!(copied >= passage.len());
        drop(copy);
        let filler = memory
            .try_charge(memory.available() - (passage.len() as u64 - 1))
            .expect("room for the metadata, one byte short of the text alone");
        assert!(memory.available() >= admission);
        let baseline = memory.used();
        let (refused, allocated) = CountingAllocator::measure(|| {
            session.cite(
                &original,
                &mut selected.content,
                &selected.located,
                &mut selected.charge,
            )
        });
        assert!(
            matches!(&refused, Err(ToolError::Invocation { cause, .. })
            if matches!(cause.as_ref().and_then(|e| e.downcast_ref::<BlockError>()), Some(BlockError::Busy { .. }))),
            "{refused:?}"
        );
        assert!(
            allocated < passage.len(),
            "copied before reservation: {allocated}"
        );
        assert_eq!(memory.used(), baseline, "no retained bytes after refusal");
        assert_eq!(
            session.references.resolve(&next),
            None,
            "undelivered reference"
        );
        let OpenedContent::Text(text) = &selected.content else {
            panic!("text selection")
        };
        assert!(text.units[0].reference.is_none());
        assert!(session.references.resolve(prior).is_some());
        drop(filler);
        session
            .cite(
                &original,
                &mut selected.content,
                &selected.located,
                &mut selected.charge,
            )
            .expect("capacity returned");
        let OpenedContent::Text(text) = &selected.content else {
            panic!("text selection")
        };
        let id = text.units[0].reference.clone().expect("delivered ID");
        let reader = session.references.clone();
        drop((short, selected));
        (reader, id, memory, passage.len() as u64)
    });
    assert!(reader.resolve(&id).is_some());
    assert!(
        memory.used() >= bytes,
        "reader holds the entire displayed unit"
    );
    drop(reader);
    assert_eq!(memory.used(), 0);
}

tokio::task_local! {
    /// Observe only the execution under test, before any provider request.
    static OPENED: std::cell::Cell<Option<tokio::sync::oneshot::Sender<Arc<Invocation>>>>;
}

/// Keep the real session live until the test cancels its hosted execution.
///
/// # Panics
/// Panics if the observer disappeared before the session opened.
pub(super) async fn pause_at_open(invocation: Arc<Invocation>) -> Arc<Invocation> {
    if let Ok(Some(send)) = OPENED.try_with(std::cell::Cell::take) {
        assert!(send.send(invocation).is_ok(), "observer listening");
        return std::future::pending().await;
    }
    invocation
}

/// Run a declared Agent check up to session creation. Only the handles the
/// caller retains across cancellation can keep a reference charge alive.
///
/// # Panics
/// Panics if the declaration or the hosted engine cannot open the requested session.
fn with_judge<T>(
    process: &wyrd_runtime::resources::ProcessResources,
    passage: bool,
    policy: Option<Value>,
    inspect: impl FnOnce(&Invocation) -> T,
) -> T {
    use crate::hosted::blocks::{Execution, HostedBlocks};
    use crate::telemetry::ExecutionMode;
    use vala_verify_eval::{BlockClock, DriftChecks};
    use wyrd_server_outbox::GatewayCallContext;
    use wyrd_spec::auth::CardPermissionScope;
    use wyrd_spec::card::verifier::VerifierSpec;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    let mounted = policy.is_some();
    let tool = if mounted { "fs.read" } else { "artifacts.open" };
    let mut declaration = json!({
        "inputs":{"claim":{"type":"json"}},
        "requirements":[{"id":"policy","statement":"Check the claim against policy.","check":{
            "kind":"agent","agent":{
                "execution_route":{"kind":"wyrd_gateway","deployment":"openai"},
                "tool_names":[tool],"run_config":{"max_iterations":4},
                "prompt":{"provider":"openai","model":"gpt-4o",
                    "messages":[{"role":"user","content":"Check {{claim}} against policy."}],
                    "response_format":"verdict"}
            },
            "inputs":{"claim":"inputs.claim"},"citations_required":true
        }}]
    });
    let mut inputs = BTreeMap::from([(
        SlotName::new("claim").expect("slot"),
        InputDeclaration::Json {
            value: json!({"line":"x"}),
        },
    )]);
    if let Some(value) = policy {
        declaration["inputs"]["policy"] = json!({"type":"json"});
        declaration["requirements"][0]["check"]["workspace"] = json!({
            "/inputs/policy.json":"inputs.policy","/inputs/short.json":"inputs.claim"
        });
        inputs.insert(
            SlotName::new("policy").expect("slot"),
            InputDeclaration::Json { value },
        );
    }
    if passage {
        declaration["requirements"][0]["check"]["citation_precision"] = json!("passage");
    }
    let spec: VerifierSpec =
        serde_json::from_value(declaration).expect("declared citation precision");
    spec.validate().expect("valid judge");
    wyrd_runtime::runtime().block_on(async {
        let blocks = HostedBlocks::start(
            PathBuf::from("/nonexistent/wyrd-server"),
            HostedLimits {
                monty_min_workers: 0,
                ..HostedLimits::default()
            },
            process,
            std::env::temp_dir(),
        )
        .await
        .expect("hosted blocks");
        let state = state().await;
        let caller = caller([
            Permission::tool_invoke_any(),
            Permission::gateway_invoke_any(),
            Permission::card_read(),
        ]);
        let scope = CardPermissionScope::Family {
            kind: CardKind::Verifier,
            name: CardName::new("policy-check").expect("name"),
        };
        let engine = blocks.engine(
            &state,
            Execution {
                caller: &caller,
                verifier: &scope,
                routes: &BTreeMap::new(),
                subject: GatewayCallContext::default(),
                defer_unlanded_traces: false,
                drift: DriftChecks::default(),
                clock: BlockClock::default(),
                envelopes: Envelopes::default(),
                execution: None,
                mode: ExecutionMode::Direct,
                pull_request: None,
            },
        );
        let (send, opened) = tokio::sync::oneshot::channel();
        let mut run = Box::pin(OPENED.scope(
            std::cell::Cell::new(Some(send)),
            engine.run(
                Arc::new(spec),
                inputs,
                Instant::now() + Duration::from_secs(30),
            ),
        ));
        let mut session = tokio::select! {
            result = &mut run => panic!("execution ended before tool admission: {result:?}"),
            session = opened => session.expect("opened session"),
        };
        if !mounted {
            // artifacts.open requests scratch even without mounts. Exercise
            // cite's workspace-free branch on this same judge's registry.
            Arc::get_mut(&mut session)
                .expect("before tool registration")
                .workspace = None;
        }
        assert_eq!(session.workspace.is_some(), mounted);
        inspect(&session)
    })
}

/// Give the workspace checks the registry and ledger opened by the judge.
///
/// # Panics
/// Panics if the declared mounts do not produce a workspace.
pub(in crate::hosted) fn with_workspace<T>(
    process: &wyrd_runtime::resources::ProcessResources,
    passage: bool,
    policy: Value,
    inspect: impl FnOnce(&Workspace, &EvidenceReferences, &wyrd_runtime::resources::ByteLedger) -> T,
) -> T {
    with_judge(process, passage, Some(policy), |session| {
        inspect(
            session.workspace.as_deref().expect("mounted workspace"),
            &session.references,
            session.evidence.memory(),
        )
    })
}

/// A default judge can issue an Artifact reference without any mounts.
///
/// # Panics
/// Panics if the workspace-free session cannot resolve its delivered ID.
#[test]
fn source_judge_issues_workspace_free_reference() {
    use wyrd_spec::registry::{ArtifactSelection, TextSelection};
    with_judge(&roomy(), false, None, |session| {
        let original: ArtifactFileRef = serde_json::from_value(json!({
            "card":{"kind":"Artifact","name":"desk","version":"1.0.0"},"path":"policy.txt"
        }))
        .expect("original");
        let bytes = b"policy";
        let mut selection = Selection {
            index: None,
            bytes,
            sha256: Sha256Hex::digest(bytes),
            format: Some(MediaFormat::Text),
            result_max_bytes: session.limits.tool_result_max_bytes,
            limits: session.limits.extract(),
            memory: session.evidence.memory(),
        }
        .read(ArtifactSelection::Text(TextSelection::default()))
        .expect("text unit");
        session
            .cite(
                &original,
                &mut selection.content,
                &selection.located,
                &mut selection.charge,
            )
            .expect("issue reference");
        let OpenedContent::Text(text) = selection.content else {
            panic!("text selection")
        };
        let unit = &text.units[0];
        let id = unit.reference.as_deref().expect("issued ID");
        assert_eq!(
            session
                .references
                .resolve(id)
                .expect("local reference")
                .locator
                .as_ref(),
            Some(&unit.locator)
        );
    });
}
