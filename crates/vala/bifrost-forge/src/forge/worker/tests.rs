use vala_sql::row_types::forge_tasks::{
    FORGE_TASK_PAYLOAD_VERSION, ForgeTaskEstimates, ForgeTaskPlan, ForgeTaskTableIdentity,
};

use super::*;

/// The per-plan reducer applies exactly the documented priority.
///
/// Success outranks every sibling outcome, the lowest plan index decides an
/// unpublished attempt regardless of completion order, and a refusal
/// decides only when nothing was admitted — with the lowest refused index
/// separating a non-consuming capacity refusal from an invariant violation.
///
/// # Panics
///
/// Panics when any of those priorities is not the one applied.
#[test]
fn plan_reduction_applies_the_documented_priority() {
    use super::super::managed::queue::ForgePushResult;

    let published = ForgeWorker::reduce_plan_outcomes(
        vec![(2, ForgePushResult::RejectedCapacity)],
        vec![
            (
                0,
                Err(ForgeError::Invariant {
                    detail: "lower sibling failed".to_owned(),
                }),
            ),
            (
                1,
                Ok(ForgeDispatchResult::Terminal(
                    ForgeTerminal::ManifestRewritten,
                )),
            ),
        ],
        Vec::new(),
    );
    assert!(
        matches!(published, Ok(ForgeDispatchResult::Terminal(_))),
        "one publication makes the task successful whatever its siblings did"
    );

    let failed = ForgeWorker::reduce_plan_outcomes(
        Vec::new(),
        vec![
            (
                3,
                Err(ForgeError::Invariant {
                    detail: "arrived first".to_owned(),
                }),
            ),
            (
                1,
                Err(ForgeError::Capacity {
                    detail: "lowest index".to_owned(),
                }),
            ),
        ],
        Vec::new(),
    );
    assert!(
        matches!(failed, Err(ForgeError::Capacity { .. })),
        "the lowest plan index decides, never the first completion to arrive"
    );

    let refused = ForgeWorker::reduce_plan_outcomes(
        vec![
            (0, ForgePushResult::RejectedCapacity),
            (1, ForgePushResult::RejectedDuplicate),
        ],
        Vec::new(),
        Vec::new(),
    );
    assert!(
        matches!(refused, Err(ForgeError::Capacity { .. })),
        "a capacity refusal below every invariant refusal stays non-consuming"
    );

    let invariant = ForgeWorker::reduce_plan_outcomes(
        vec![
            (0, ForgePushResult::RejectedInvalidParallelism),
            (1, ForgePushResult::RejectedCapacity),
        ],
        Vec::new(),
        Vec::new(),
    );
    assert!(
        matches!(invariant, Err(ForgeError::Invariant { .. })),
        "an invariant refusal below the capacity one is still reported as one"
    );
}

/// A pending-capacity refusal ends the offer pass instead of skipping ahead.
///
/// The waiting budget is worker-wide, so the plan that did not fit it is
/// blocking a position, not failing on its own terms. Offering the next
/// plan anyway would let a smaller later sibling take the slot the blocked
/// head needs and start ahead of it, which is the head-of-line bypass the
/// FIFO exists to prevent.
///
/// # Panics
///
/// Panics when a plan after the refused one is offered, or when the refusal
/// is not recorded against exactly the plan that did not fit.
#[test]
fn pending_capacity_refusal_stops_offer_pass() {
    use super::super::managed::queue::{ForgeCompactionQueue, ForgePlanAdmission, ForgePushResult};

    let task_id = Uuid::now_v7();
    let admission = |plan_index: usize, required_parallelism: u32| ForgePlanAdmission {
        task_id,
        plan_index,
        required_parallelism,
    };
    let mut queue = ForgeCompactionQueue::new(8, 12);
    let refusals = ForgeWorker::offer_planned_rewrites(
        &mut queue,
        [
            (admission(0, 8), None),
            (admission(1, 8), None),
            (admission(2, 4), None),
        ],
    );

    assert_eq!(
        refusals,
        vec![(1, ForgePushResult::RejectedCapacity)],
        "only the plan that did not fit is refused, and no later plan is offered"
    );
    assert_eq!(
        queue.waiting_parallelism_sum(),
        8,
        "the plan behind the refused one never took the blocked head's slot"
    );
}

/// Retryable classes terminalize on the fifth failure while data refusal is immediate.
#[test]
fn failure_terminalization_obeys_attempt_bound() {
    assert!(failure_is_terminal(ForgeFailureClass::DataRefusal, 0));
    assert!(!failure_is_terminal(
        ForgeFailureClass::TransientObjectStore,
        ATTEMPT_BOUND - 2
    ));
    assert!(failure_is_terminal(
        ForgeFailureClass::TransientObjectStore,
        ATTEMPT_BOUND - 1
    ));
    assert!(failure_is_terminal(
        ForgeFailureClass::StorageHealth,
        ATTEMPT_BOUND - 1
    ));
}

/// Raw metadata evidence hashes exact bytes and uses lowercase encoding.
#[test]
fn raw_metadata_digest_contract_is_exact() {
    let raw = br#"{"format-version":2,"current-snapshot-id":7}"#;
    assert_eq!(
        format!("sha256:{}", hex::encode(Sha256::digest(raw))),
        "sha256:6467490277052fc1bcd80842434ed2ea67de45224d5adb4a6c50b7fc5a0ce727"
    );
}

/// Every worker bound is a hard invariant resolved once at composition.
///
/// Each one, violated, makes the worker unable to do the thing it exists
/// for: a zero tenant cap claims nothing, zero running parallelism runs no
/// plan, and a waiting budget below running parallelism cannot even hold
/// one maximally parallel plan.
///
/// # Panics
///
/// Panics when any of those is accepted or when the defaults change.
#[test]
fn worker_admission_bounds_must_be_positive_and_ordered() {
    let base = ForgeWorkerConfig::default();
    for invalid in [
        ForgeWorkerConfig {
            per_tenant_active_cap: 0,
            ..base
        },
        ForgeWorkerConfig {
            max_task_parallelism: 0,
            ..base
        },
        ForgeWorkerConfig {
            max_task_parallelism: 8,
            pending_task_parallelism: 4,
            ..base
        },
    ] {
        assert!(
            invalid.validate().is_err(),
            "an unusable worker bound must be refused: {invalid:?}"
        );
    }
    assert_eq!(base.per_tenant_active_cap, 1);
    assert!(base.validate().is_ok(), "the compiled defaults are usable");
}

/// Snapshot-expiry intent decodes only the canonical four-field plan.
///
/// The canonical row carries the scheduler's due flags. No two-field row
/// was ever shipped, so accepting one would be an invented compatibility
/// route, and a row filed under any other strategy must not decode because
/// the intent is what authorizes the retention pass.
#[test]
fn snapshot_expiry_intent_routes_canonical_rows_exactly() {
    let canonical = serde_json::json!({
        "kind": "maintenance",
        "trigger_commit_count": 0,
        "snapshot_expiry_due": true,
        "reconciliation_due": false,
    });
    assert_eq!(
        ForgeSnapshotExpiryIntent::parse(
            &ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry),
            canonical.as_object().expect("canonical parameters"),
        ),
        Some(ForgeSnapshotExpiryIntent {
            snapshot_expiry_due: true,
        })
    );

    let reconciliation_only = serde_json::json!({
        "kind": "maintenance",
        "trigger_commit_count": 0,
        "snapshot_expiry_due": false,
        "reconciliation_due": true,
    });
    assert_eq!(
        ForgeSnapshotExpiryIntent::parse(
            &ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry),
            reconciliation_only
                .as_object()
                .expect("reconciliation parameters"),
        ),
        Some(ForgeSnapshotExpiryIntent {
            snapshot_expiry_due: false,
        })
    );

    let two_field = serde_json::json!({
        "kind": "maintenance",
        "trigger_commit_count": 7,
    });
    assert_eq!(
        ForgeSnapshotExpiryIntent::parse(
            &ForgeClaimStrategy::Known(ForgeTaskStrategy::SnapshotExpiry),
            two_field.as_object().expect("two-field expiry parameters"),
        ),
        None,
        "an unshipped two-field payload carries no retention authority"
    );
    assert!(
        ForgeSnapshotExpiryIntent::parse(
            &ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles),
            canonical.as_object().expect("canonical parameters"),
        )
        .is_none(),
        "only a snapshot-expiry row may carry retention authority"
    );
}

/// Builds one claimed task carrying `strategy` and its own valid payload.
///
/// Every field is the shape the claim transaction would have produced, so a
/// refusal this returns comes from the validation under test rather than
/// from a malformed fixture.
fn claimed_task(strategy: ForgeTaskStrategy, parameters: Value) -> ForgeTaskClaim {
    let tenant = DataTenantId::new(Uuid::now_v7()).expect("a fixture tenant identity");
    ForgeTaskClaim {
        execution_tenant_id: tenant,
        task_id: Uuid::now_v7(),
        data_tenant_id: tenant,
        table_ref: ForgeTaskTableIdentity {
            catalog: "bifrost".to_owned(),
            namespace: "observations".to_owned(),
            table: "activation".to_owned(),
        },
        strategy: ForgeClaimStrategy::Known(strategy),
        base_snapshot_id: 1,
        plan: ForgeTaskPlan {
            version: FORGE_TASK_PAYLOAD_VERSION,
            inputs: vec!["data/one.parquet".to_owned()],
            parameters,
        },
        estimates: ForgeTaskEstimates { files: 1, bytes: 1 },
        state: ForgeTaskState::Claimed,
        attempt_id: Some(Uuid::now_v7()),
        claimed_by: Some(Uuid::now_v7()),
        claim_expires_at: None,
        watermark: None,
        evidence: None,
        attempt_count: 0,
        failure_class: None,
        next_eligible_at: chrono::Utc::now(),
        ready_at: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// The activation boundary admits every production route's exact payload.
///
/// Each closed strategy now has a reachable production owner, so the gate's
/// job is no longer refusal but payload fidelity: a row whose parameters do
/// not match its strategy contract is still refused before any catalog,
/// object store, or durable effect, and that refusal must come from the
/// payload contract rather than from activation.
#[test]
fn forge_activation_boundary_admits_every_production_payload() {
    ForgeWorker::validate_payload(&claimed_task(
        ForgeTaskStrategy::SnapshotExpiry,
        serde_json::json!({
        "kind": "maintenance",
        "trigger_commit_count": 0,
        "snapshot_expiry_due": true,
        "reconciliation_due": false,
        }),
    ))
    .expect("snapshot expiration is an activated production route");

    ForgeWorker::validate_payload(&claimed_task(
        ForgeTaskStrategy::SmallFiles,
        serde_json::json!({ "kind": LIVE_REWRITE_PARAMETER_KIND }),
    ))
    .expect("live rewrite is an activated production route");
    let mislabelled = ForgeWorker::validate_payload(&claimed_task(
        ForgeTaskStrategy::SmallFiles,
        serde_json::json!({ "kind": "maintenance" }),
    ))
    .expect_err("a rewrite row describing another workflow is still refused");
    assert!(
        !mislabelled
            .to_string()
            .contains("not activated in this phase"),
        "the refusal must come from the payload, not the activation boundary, \
         saw {mislabelled}"
    );
}

/// The per-tenant cap is independent of local compaction parallelism.
///
/// The D78 fairness bound governs durable claims; the queue's parallelism
/// governs how many plans of one claim run at once. Proving they validate
/// in either relative direction is what keeps a deployment from silently
/// re-coupling them the way the deleted executor count did.
///
/// # Panics
///
/// Panics when either combination is refused or read back changed.
#[test]
fn per_tenant_active_cap_is_independent_of_compaction_parallelism() {
    let wider = ForgeWorkerConfig {
        per_tenant_active_cap: 8,
        max_task_parallelism: 2,
        pending_task_parallelism: 8,
        ..ForgeWorkerConfig::default()
    }
    .validate()
    .expect("a per-tenant cap above running parallelism is legal");
    assert_eq!(wider.per_tenant_active_cap, 8);
    assert_eq!(wider.max_task_parallelism, 2);

    let narrower = ForgeWorkerConfig {
        per_tenant_active_cap: 1,
        max_task_parallelism: 8,
        pending_task_parallelism: 32,
        ..ForgeWorkerConfig::default()
    }
    .validate()
    .expect("a per-tenant cap below running parallelism is legal");
    assert_eq!(narrower.per_tenant_active_cap, 1);
}

/// Completion observation retains an event recorded before the waiter starts.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn completion_observer_preserves_early_completion() {
    let observer = ForgeWorkerCompletionObserver::new();
    observer.record(
        Uuid::now_v7(),
        Uuid::now_v7(),
        ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles),
    );
    observer.wait_for_at_least(1).await;
    assert_eq!(observer.completed(), 1);
}

/// A completion between waiter registration and its counter read wakes the waiter.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn completion_observer_preserves_registration_race() {
    let observer = ForgeWorkerCompletionObserver::new();
    let registered = Arc::new(tokio::sync::Barrier::new(2));
    let release = Arc::new(tokio::sync::Barrier::new(2));
    observer.install_registration_gate_for_test(Arc::clone(&registered), Arc::clone(&release));
    let observer_for_waiter = observer.clone();
    let waiter = tokio::spawn(async move {
        observer_for_waiter.wait_for_at_least(1).await;
    });
    registered.wait().await;
    observer.record(
        Uuid::now_v7(),
        Uuid::now_v7(),
        ForgeClaimStrategy::Known(ForgeTaskStrategy::SmallFiles),
    );
    release.wait().await;
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("registered completion waiter wakes")
        .expect("completion waiter task joins");
    assert_eq!(observer.completed(), 1);
}
