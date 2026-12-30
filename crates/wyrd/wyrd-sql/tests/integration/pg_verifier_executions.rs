//! PgFixture coverage for the durable Verifier execution queue: batched
//! submission acceptance with keyed replay and conflict, scheduled enqueue,
//! scheduler claims, leased execution, token-fenced settlement, Operator
//! dispatch creation, status reads, and tenant isolation.
//!
//! Every test runs against the repository managed Postgres through tenant
//! connections, so forced RLS applies. Each fixture owns its own database, so
//! cross-tenant counts are exact.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{Value, json};
use tracing::Instrument as _;
use uuid::Uuid;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_dev_fixtures::statements::StatementCapture;
use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind, PrincipalRef};
use wyrd_runtime::{AcceptedAuthority, DelegationStep, PermissionSet};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, WorkloadFamily, WorkloadKind};
use wyrd_spec::card::operator::{DriftCounts, MAX_SUMMARY_CHARS, OperatorFailureContext};
use wyrd_spec::card::trigger::TriggerDuration;
use wyrd_spec::card::verifier::{OWNER_OCCURRENCE_KEY, SourceText};
use wyrd_spec::destination::DeliveryFailureReason;
use wyrd_spec::envelope::{Card, CardKind};
use wyrd_spec::ids::{
    BindingId, CardUid, ExecutionId, GroupId, RepositoryId, SlotName, VerificationResultId,
};
use wyrd_spec::registry::DeclarationOperationId;
use wyrd_spec::vala::ids::{RunId, SpanId, TraceId};
use wyrd_spec::verification::execution::{
    InputDeclaration, PullRequestActivation, PullRequestRef, VerificationRequest,
};
use wyrd_spec::verification::{
    DriftWindow, GroupEndSettings, GroupSource, OperatorDispatchStatus, VerificationError,
    VerificationExecutionStatus, VerificationVerdict, VerifierReadiness,
};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::{
    insert_service_account, provision_system_principal, suspend_service_account_principal,
};
use wyrd_sql::queries::cards::{
    NewCardRow, NewDeclarationOperation, insert_card_row, insert_declaration_operation,
};
use wyrd_sql::queries::operator_dispatches::OperatorDispatchQueue;
use wyrd_sql::queries::verification::{
    BindingActivation, FrozenTarget, NewBinding, project_bindings, record_machine_authentication,
};
use wyrd_sql::queries::verification_target::VerificationTargets;
use wyrd_sql::queries::verifier_executions::{
    AcknowledgedInput, Admitted, CancelledExecution, Cause, ClaimedExecution, Completion,
    DueSettlement, EnqueueOutcome, EnqueueRefusal, ExecutionAuthority, ExecutionInput,
    ExecutionLease, ExecutionOrigin, ExecutionStatus, GroupActivity, GroupSelection,
    GroupedAdmission, PinnedGroup, Prepared, PullRequestBaseline, PullRequestCause, PullRequestEnd,
    PullRequestGeneration, PullRequestHistory, PullRequestKey, PullRequestPins, PullRequestTarget,
    QueueCounts, RetryOutcome, ScheduleOutcome, ScheduleSkip, ScheduleTick, ScheduledAdmission,
    Settlement, Submission, SubmissionOutcome, SubmittedInput, TerminalStatus,
    VerifierExecutionQueue,
};
use wyrd_sql::row_types::cards::CardStatus;

mod admission;
mod completion;
mod reviews;

/// Counts every test completion freezes, matching a one-of-three drift report.
pub(super) const DRIFT_COUNTS: DriftCounts = DriftCounts {
    drifted_features: 1,
    total_features: 3,
};

/// Mint a fresh Card UID.
///
/// # Panics
/// Never in practice: a freshly minted `UUIDv7` is always a valid Card UID.
fn uid() -> CardUid {
    CardUid::from_uuid(Uuid::now_v7()).expect("UUIDv7 is a valid card UID")
}

/// Build one fixed UTC instant on 2026-09-`day` at `hour`:`minute`.
///
/// # Panics
/// Panics when the components do not name a valid instant.
fn at(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, day, hour, minute, 0)
        .single()
        .expect("valid instant")
}

/// The fixed window of a binding's first scheduled execution in these tests.
fn window() -> DriftWindow {
    DriftWindow {
        start: at(1, 0, 0),
        end: at(2, 0, 0),
    }
}

/// A registering user principal in `tenant`, which also serves as a
/// submitting caller.
///
/// The principal carries no permissions; persistence-level queries do not
/// authorize.
pub(super) fn actor(tenant: DataTenantId) -> Principal {
    Principal::new(
        PrincipalId::new(Uuid::now_v7()),
        PrincipalKind::User,
        tenant,
        PermissionSet::new(),
    )
}

/// A stored building-block Verifier spec with one drift check by `method`.
fn drift(method: &str) -> Value {
    json!({
        "requirements": [{
            "id": "latency_drift",
            "statement": "latency keeps its baseline distribution",
            "check": { "kind": "drift", "method": method, "on": { "input": "current" } }
        }]
    })
}

/// A ready Verifier whose one drift check needs no fitted baseline.
pub(super) fn custom_drift() -> Value {
    drift("Custom")
}

/// A PSI Verifier, never ready until its baseline is fitted.
pub(super) fn psi_drift() -> Value {
    drift("Psi")
}

/// A Verifier stored under the retired implementation contract.
pub(super) fn retired() -> Value {
    json!({ "implementation": { "kind": "eval", "spec": { "tasks": {} } } })
}

/// Insert one Card row named `name` and return its UID.
///
/// Every row starts as a Service Card because only the stored kind, spec,
/// and status matter to the queue; callers rewrite them as needed.
///
/// # Panics
/// Panics when the registration operation or Card row fails to insert.
async fn insert_card(conn: &mut TenantConn<'_>, actor: &Principal, card: &Card) -> CardUid {
    let operation_id = DeclarationOperationId::new(Uuid::now_v7());
    let key = Uuid::now_v7().to_string();
    insert_declaration_operation(
        conn,
        NewDeclarationOperation {
            operation_id,
            attribution: wyrd_spec::auth::Attribution::direct(actor.id),
            idempotency_key: &key,
            request_hash: "request-hash",
        },
    )
    .await
    .expect("operation inserts");
    insert_card_row(
        conn,
        NewCardRow {
            card,
            card_uid: uid(),
            attribution: wyrd_spec::auth::Attribution::direct(actor.id),
            operation_id,
            status: CardStatus::Pending,
            spec_hash: "spec-hash",
            artifact_hash: None,
            reconcile_delay: std::time::Duration::ZERO,
        },
    )
    .await
    .expect("card inserts")
    .card_uid
}

/// Build one Service Card fixture named `name`.
///
/// # Panics
/// Panics when the fixture JSON no longer deserializes as a [`Card`].
fn service_card(name: &str) -> Card {
    serde_json::from_value(json!({
        "apiVersion": "wyrd/v1",
        "kind": "Service",
        "metadata": { "name": name, "version": "1.0.0" },
        "spec": {},
        "relationships": { "outbound": [], "inbound": [] }
    }))
    .expect("service fixture must deserialize")
}

/// Register one active Service Card and its family's stable runtime account;
/// return (card UID, account id).
///
/// Activation is forced with a direct update because the full lifecycle
/// requires a verified blob that this persistence-level test does not need.
///
/// # Panics
/// Panics when the Card, account, or activation write fails.
pub(super) async fn declare_service(
    conn: &mut TenantConn<'_>,
    actor: &Principal,
    name: &str,
) -> (CardUid, PrincipalId) {
    let card = service_card(name);
    let card_uid = insert_card(conn, actor, &card).await;
    let principal = PrincipalId::new(Uuid::now_v7());
    let family = WorkloadFamily {
        kind: WorkloadKind::Service,
        name: card.metadata.name.clone(),
    };
    insert_service_account(
        conn,
        principal.as_uuid(),
        "service",
        Some(&family),
        name,
        None,
        Attribution::direct(actor.id),
    )
    .await
    .expect("account inserts");
    sqlx::query("UPDATE wyrd.cards SET status = 'active' WHERE card_uid = $1")
        .bind(card_uid.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("card activates");
    (card_uid, principal)
}

/// Register one active Verifier Card with the stored spec body `spec`.
///
/// # Panics
/// Panics when the Card row fails to insert or rewrite.
pub(super) async fn register_verifier(
    conn: &mut TenantConn<'_>,
    actor: &Principal,
    name: &str,
    spec: Value,
) -> CardUid {
    let card_uid = insert_card(conn, actor, &service_card(name)).await;
    sqlx::query(
        "UPDATE wyrd.cards SET kind = 'Verifier', spec = $2, status = 'active' WHERE card_uid = $1",
    )
    .bind(card_uid.as_uuid())
    .bind(spec)
    .execute(&mut **conn.transaction())
    .await
    .expect("verifier card rewrites");
    card_uid
}

/// Project one owner-level daily-at-02:00-UTC binding of `verifier` on
/// `owner` with one HTTP reaction per digest in `reactions`.
///
/// # Panics
/// Panics when the projection fails.
pub(super) async fn bind(
    conn: &mut TenantConn<'_>,
    owner: &CardUid,
    verifier: &CardUid,
    reactions: Vec<&str>,
) -> BindingId {
    project_bindings(
        conn,
        owner,
        &CardKind::Service,
        &[NewBinding {
            subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
            card_uid: owner.clone(),
            verifier_card_uid: verifier.clone(),
            trigger_digest: "sha256:trigger".to_owned(),
            reactions: reactions.into_iter().map(str::to_owned).collect(),
            activation: BindingActivation::Schedule {
                cron: "0 2 * * *".to_owned(),
                tz: None,
            },
        }],
    )
    .await
    .expect("binding projects")[0]
}

/// Overwrite one binding's schedule cursor.
///
/// # Panics
/// Panics when the update fails.
pub(super) async fn set_cursor(
    conn: &mut TenantConn<'_>,
    binding: BindingId,
    next: Option<DateTime<Utc>>,
) {
    sqlx::query("UPDATE wyrd.verification_bindings SET next_run_at = $2 WHERE binding_id = $1")
        .bind(binding.as_uuid())
        .bind(next)
        .execute(&mut **conn.transaction())
        .await
        .expect("cursor updates");
}

/// Read one binding's schedule cursor.
///
/// # Panics
/// Panics when the binding row cannot be read.
pub(super) async fn cursor(conn: &mut TenantConn<'_>, binding: BindingId) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT next_run_at FROM wyrd.verification_bindings WHERE binding_id = $1")
        .bind(binding.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("cursor reads")
}

/// REQ-186's fixed wait after a scheduled window ends before its occurrence
/// may be claimed; a cursor is due only once it is this far behind the
/// database clock.
pub(super) const SCHEDULE_CLAIM_DELAY: Duration = Duration::seconds(30);

/// Read the database's current statement instant, the queue's only clock.
///
/// # Panics
/// Panics when the instant cannot be read.
pub(super) async fn database_now(conn: &mut TenantConn<'_>) -> DateTime<Utc> {
    sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("database clock reads")
}

/// Bring `execution`'s lease and retry deadlines due by moving whichever of
/// them is set to the database's current instant.
///
/// This is how a test reaches an expired lease or an elapsed backoff without a
/// process clock to advance: the row under test is placed in the past and
/// PostgreSQL still decides whether it is due.
///
/// # Panics
/// Panics when the update fails.
async fn expire_deadlines(conn: &mut TenantConn<'_>, execution: ExecutionId) {
    sqlx::query(
        "UPDATE wyrd.verification_queue
            SET lease_expires_at = CASE WHEN lease_expires_at IS NULL
                                        THEN NULL ELSE statement_timestamp() END,
                next_attempt_at = CASE WHEN next_attempt_at IS NULL
                                       THEN NULL ELSE statement_timestamp() END
          WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("deadlines expire");
}

/// Read the backoff the queue stored for `execution`: the gap between the
/// retry's own write instant and the attempt deadline it scheduled.
///
/// Both timestamps come from the same `statement_timestamp()`, so the gap is
/// exactly the configured backoff regardless of when the test reads it.
///
/// # Panics
/// Panics when the row cannot be read or is not awaiting a retry.
async fn stored_backoff(conn: &mut TenantConn<'_>, execution: ExecutionId) -> Duration {
    let (attempt_at, updated_at): (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT next_attempt_at, updated_at FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("retry deadline reads");
    attempt_at - updated_at
}

/// Move `principal`'s recorded root activity `ago` into the past, so an
/// activity window can lapse without a process clock.
///
/// # Panics
/// Panics when the update fails.
async fn age_activity(conn: &mut TenantConn<'_>, principal: PrincipalId, ago: Duration) {
    sqlx::query(
        "UPDATE wyrd.workload_activity
            SET last_authenticated_at =
                    statement_timestamp() - ($2::bigint * INTERVAL '1 millisecond')
          WHERE principal_id = $1",
    )
    .bind(principal.as_uuid())
    .bind(ago.num_milliseconds())
    .execute(&mut **conn.transaction())
    .await
    .expect("activity ages");
}

/// Assert `cursor` is the first daily 02:00 UTC boundary strictly after
/// `after`.
///
/// Schedule arming now anchors on the database instant, so a test cannot name
/// the next boundary literally; it asserts the boundary's shape instead.
///
/// # Panics
/// Panics when the cursor is absent, not at 02:00:00 UTC, or not within the
/// day following `after`.
fn assert_next_daily_boundary(cursor: Option<DateTime<Utc>>, after: DateTime<Utc>) {
    use chrono::Timelike;

    let cursor = cursor.expect("a scheduled binding carries a cursor");
    assert_eq!(
        (cursor.hour(), cursor.minute(), cursor.second()),
        (2, 0, 0),
        "the cursor must land on the daily 02:00 UTC boundary"
    );
    assert!(
        cursor > after && cursor <= after + Duration::days(1),
        "{cursor} is not the first 02:00 boundary after {after}"
    );
}

/// Count the tenant's executions.
///
/// # Panics
/// Panics when the count cannot be read.
async fn execution_count(conn: &mut TenantConn<'_>) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("executions count")
}

/// The direct accepted authority of `principal`, with no delegation chain.
pub(super) fn authority(principal: &Principal) -> AcceptedAuthority {
    AcceptedAuthority::new(principal, &[]).expect("representable")
}

/// The accepted authority of the binding owner's family account `principal`.
///
/// Persistence does not interpret the authority, so a Service account with no
/// permissions stands in for the owner.
fn owner_authority(tenant: DataTenantId, principal: PrincipalId) -> AcceptedAuthority {
    authority(&Principal::new(
        principal,
        PrincipalKind::Service,
        tenant,
        PermissionSet::new(),
    ))
}

/// The background authority of a binding owned by `owner`, executed by the
/// tenant SYSTEM principal, provisioning SYSTEM when absent.
///
/// # Panics
/// Panics when SYSTEM cannot be provisioned.
async fn background(conn: &mut TenantConn<'_>, owner: PrincipalId) -> ExecutionAuthority {
    let system = provision_system_principal(conn, Attribution::unresolved())
        .await
        .expect("system principal provisions");
    ExecutionAuthority::background(
        owner_authority(conn.data_tenant_id(), owner),
        PrincipalId::new(system),
    )
}

/// Enqueue the next scheduled occurrence of `binding` and return its execution.
///
/// The n-th execution of a binding analyzes the n-th consecutive day starting
/// at [`window`], so repeated calls create distinct occurrences. The
/// binding's own cursor is left as it was.
///
/// # Panics
/// Panics when the enqueue fails or does not create a new execution.
async fn scheduled(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    binding: BindingId,
) -> ExecutionId {
    let earlier: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue WHERE binding_id = $1")
            .bind(binding.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("earlier executions count");
    let offset = Duration::days(earlier);
    let occurrence = DriftWindow {
        start: window().start + offset,
        end: window().end + offset,
    };
    let authority = background(conn, PrincipalId::new(Uuid::now_v7())).await;
    let armed = cursor(conn, binding).await;
    set_cursor(conn, binding, Some(occurrence.end)).await;
    let outcome = enqueue_scheduled(queue, conn, binding, occurrence, &authority).await;
    set_cursor(conn, binding, armed).await;
    match outcome {
        EnqueueOutcome::Enqueued(execution_id) => execution_id,
        other => panic!("expected a new execution, got {other:?}"),
    }
}

/// Claim and settle the next due binding the way the server scheduler does:
/// resolve the owner's authority with the tenant SYSTEM actor, then settle.
///
/// # Panics
/// Panics when the claim, SYSTEM provisioning, or settlement fails.
async fn schedule_next_due(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
) -> Option<ScheduleTick> {
    let due = queue
        .claim_due(conn, &[])
        .await
        .expect("due binding claims")?;
    let authority = match due.owner() {
        Some((owner, _root)) => Ok(background(conn, owner).await),
        None => Err(ScheduleSkip::AuthorityUnavailable),
    };
    let mut admission = match queue
        .settle_due(conn, due, authority)
        .await
        .expect("due binding settles")
    {
        DueSettlement::Settled(tick) => return Some(tick),
        DueSettlement::Candidate(admission) => admission,
    };
    admission.job.input = Some(acknowledged());
    match admit(queue, conn, &admission).await {
        EnqueueOutcome::Enqueued(id) => Some(admission.tick(ScheduleOutcome::Enqueued(id))),
        other => panic!("expected a new execution, got {other:?}"),
    }
}

/// A request to run `verifier` on `subject` with one inline JSON input.
pub(super) fn request(verifier: &CardUid, subject: &CardUid) -> VerificationRequest {
    VerificationRequest {
        verifier_card_uid: verifier.clone(),
        card_uid: subject.clone(),
        run_id: None,
        group_id: None,
        inputs: BTreeMap::from([(
            SlotName::new("answer").expect("valid slot name"),
            InputDeclaration::Json {
                value: json!({ "text": "42" }),
            },
        )]),
        execution_route_overrides: BTreeMap::new(),
        deployment_environment: None,
    }
}

/// Stage `request` by `authority` as the submit path does, under `key`.
///
/// # Panics
/// Panics when the request cannot be canonicalized.
pub(super) fn submission(
    authority: AcceptedAuthority,
    request: VerificationRequest,
    key: Option<&str>,
) -> Submission {
    let mut submission = Submission::new(authority, request, None, key.map(str::to_owned))
        .expect("request canonicalizes");
    submission.input = Some(SubmittedInput::Acknowledged(acknowledged()));
    submission
}

/// An input Scribe acknowledged, admitted at a fixed instant.
///
/// # Panics
/// Never: the instant is valid.
fn acknowledged() -> AcknowledgedInput {
    AcknowledgedInput {
        digest: [7; 32],
        admission_at: at(1, 0, 0),
    }
}

/// `executions` each with an acknowledged input, as a handoff activates them.
fn handoff(executions: &[ExecutionId]) -> Vec<(ExecutionId, AcknowledgedInput)> {
    executions.iter().map(|id| (*id, acknowledged())).collect()
}

/// Admit one scheduled candidate as its own batch.
///
/// # Panics
/// Panics when a statement fails or more than one outcome answers.
pub(super) async fn admit(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    admission: &ScheduledAdmission,
) -> EnqueueOutcome {
    let admitted = queue.accept_scheduled(conn, &[admission]).await;
    let [outcome] = admitted.expect("admission answers").outcome[..] else {
        panic!("one candidate has one outcome");
    };
    outcome
}

/// Admit one prepared group selection and return its outcome.
///
/// # Panics
/// Panics when a statement fails or the answer is not one outcome.
async fn admit_group(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    admission: &GroupedAdmission,
) -> EnqueueOutcome {
    let admitted = queue.accept_grouped(conn, &[admission]).await;
    let [outcome] = admitted.expect("admission answers").outcome[..] else {
        panic!("one candidate has one outcome");
    };
    outcome
}

/// Prepare the occurrence of `binding` due when `window` ends and admit it
/// with an acknowledged input, moving the cursor a day on.
///
/// # Panics
/// Panics when a statement fails.
async fn enqueue_scheduled(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    binding: BindingId,
    window: DriftWindow,
    authority: &ExecutionAuthority,
) -> EnqueueOutcome {
    let next = window.end + Duration::days(1);
    match queue
        .prepare_scheduled(conn, binding, window, authority, window.end, next)
        .await
        .expect("occurrence prepares")
    {
        Ok(mut admission) => {
            admission.job.input = Some(acknowledged());
            admit(queue, conn, &admission).await
        }
        Err(refusal) => EnqueueOutcome::Refused(refusal),
    }
}

/// The execution `binding`'s status says it admitted last.
///
/// # Panics
/// Panics when the binding cannot be read.
pub(super) async fn latest(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    binding: BindingId,
) -> Option<ExecutionId> {
    let status = queue.binding_status(conn, binding).await;
    let status = status.expect("status reads").expect("the binding exists");
    status.status.last_execution_id
}

/// Accept one submission as its own batch and return the writer's decision.
///
/// # Panics
/// Panics when the batch fails or returns other than one outcome.
async fn accept(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    submission: &Submission,
) -> SubmissionOutcome {
    let batch = std::slice::from_ref(submission);
    let refused = refusals(conn, batch).await;
    let outcomes = queue
        .accept_submissions(conn, batch, &refused)
        .await
        .expect("submission batch accepts")
        .outcome;
    assert_eq!(outcomes.len(), 1, "one outcome per submission");
    outcomes[0]
}

/// Resolve every target of `submissions` through `wyrd.verification_target`
/// as the server's writer does, keeping the refused ones.
///
/// # Panics
/// Panics when a target read fails.
async fn refusals(
    conn: &mut TenantConn<'_>,
    submissions: &[Submission],
) -> HashMap<(Uuid, Uuid), EnqueueRefusal> {
    let tenant = conn.data_tenant_id();
    let mut refused = HashMap::new();
    for submission in submissions {
        let request = &submission.request;
        let target = VerificationTargets::new(conn.transaction(), tenant)
            .read(&request.verifier_card_uid, &request.card_uid)
            .await
            .expect("target reads");
        if let Some(refusal) = target.refusal() {
            refused.insert(
                (
                    request.verifier_card_uid.as_uuid(),
                    request.card_uid.as_uuid(),
                ),
                refusal,
            );
        }
    }
    refused
}

/// Accept one valid submission and return its execution.
///
/// # Panics
/// Panics when the submission is not accepted.
pub(super) async fn submitted(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    submission: &Submission,
) -> ExecutionId {
    assert_eq!(
        accept(queue, conn, submission).await,
        SubmissionOutcome::Accepted
    );
    submission.execution_id
}

/// Read one execution's status, which must exist.
///
/// # Panics
/// Panics when the read fails or the execution is not visible.
pub(super) async fn status(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    execution: ExecutionId,
) -> ExecutionStatus {
    queue
        .execution_status(conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists")
}

/// A retryable engine error.
pub(super) fn engine_error() -> VerificationError {
    VerificationError {
        code: "engine_unavailable".to_owned(),
        message: "the analysis engine did not respond".to_owned(),
    }
}

/// Claim the next runnable execution, which must exist.
///
/// # Panics
/// Panics when the claim fails or nothing is runnable.
pub(super) async fn claim(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
) -> ClaimedExecution {
    queue
        .claim(conn, Duration::minutes(5), Duration::minutes(5), 1)
        .await
        .expect("claim runs")
        .pop()
        .expect("an execution is runnable")
}

/// A scheduled execution freezes the owner, binding, Trigger, Operators,
/// window, and the binding's samples selectors; a submission freezes only the
/// Verifier, subject, optional Run, inputs, route overrides, and the caller's
/// authority. Both claims expose exactly those identities.
///
/// # Panics
/// Panics when an execution is refused or any frozen identity differs.
#[tokio::test]
async fn scheduled_and_submitted_executions_freeze_their_inputs() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, vec!["sha256:pager"]).await;

    let bound = scheduled(&queue, &mut conn, binding).await;
    let mut direct_request = request(&verifier, &owner);
    direct_request.run_id = Some(RunId::from_string("app-run-1".to_owned()));
    let direct_submission = submission(authority(&actor), direct_request.clone(), None);
    let direct = submitted(&queue, &mut conn, &direct_submission).await;
    assert_ne!(bound, direct);

    let first = claim(&queue, &mut conn).await;
    let second = claim(&queue, &mut conn).await;
    let (bound_claim, direct_claim) = if first.lease.execution_id == bound {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(bound_claim.origin, ExecutionOrigin::Schedule);
    assert_eq!(bound_claim.binding_id, Some(binding));
    assert_eq!(bound_claim.owner_card_uid, Some(owner.clone()));
    assert_eq!(
        bound_claim.trigger,
        Some(FrozenTarget::Digest("sha256:trigger".to_owned()))
    );
    assert_eq!(bound_claim.verifier_card_uid, verifier);
    assert_eq!(bound_claim.verifier_version, "1.0.0");
    assert_eq!(bound_claim.card_uid, owner);
    assert_eq!(
        bound_claim.input,
        ExecutionInput::Scheduled { window: window() }
    );
    assert_eq!((bound_claim.attempt, bound_claim.max_attempts), (1, 3));

    assert_eq!(direct_claim.lease.execution_id, direct);
    assert_eq!(direct_claim.origin, ExecutionOrigin::Manual);
    assert_eq!(direct_claim.binding_id, None);
    assert_eq!(direct_claim.owner_card_uid, None);
    assert_eq!(direct_claim.trigger, None);
    assert_eq!(
        direct_claim.input,
        ExecutionInput::Submitted {
            run_id: direct_request.run_id,
        }
    );
    assert_eq!(direct_claim.attribution, Attribution::direct(actor.id));
    assert_eq!(direct_claim.authority, authority(&actor));
    let operators: Value =
        sqlx::query_scalar("SELECT operators FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(direct.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("operators read");
    assert_eq!(operators, json!([]), "a submission has no Operators");
}

/// Unknown bindings and unready PSI baselines refuse a scheduled occurrence
/// without writing. A submission whose Verifier is missing, not a Verifier,
/// deleted, or stored under the retired contract, whose PSI baseline is not
/// ready, or whose subject is unavailable settles `errored` with the public
/// catalog code and never runs; a Card the tenant does not hold at all
/// leaves no row.
///
/// # Panics
/// Panics when any request is accepted or refused for the wrong reason.
#[tokio::test]
async fn unrunnable_targets_are_refused() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, owner_principal) = declare_service(&mut conn, &actor, "svc").await;
    let custom = register_verifier(&mut conn, &actor, "custom", custom_drift()).await;
    let psi = register_verifier(&mut conn, &actor, "psi", psi_drift()).await;
    let old = register_verifier(&mut conn, &actor, "old", retired()).await;
    let psi_binding = bind(&mut conn, &owner, &psi, Vec::new()).await;
    let owner_authority = background(&mut conn, owner_principal).await;
    for (binding, refusal) in [
        (BindingId::new_v7(), EnqueueRefusal::BindingNotFound),
        (
            psi_binding,
            EnqueueRefusal::NotReady(VerifierReadiness::BaselineNotReady),
        ),
    ] {
        assert_eq!(
            enqueue_scheduled(&queue, &mut conn, binding, window(), &owner_authority).await,
            EnqueueOutcome::Refused(refusal)
        );
    }
    assert_eq!(execution_count(&mut conn).await, 0);

    let (dormant, _) = declare_service(&mut conn, &actor, "dormant").await;
    sqlx::query("UPDATE wyrd.cards SET status = 'deleted' WHERE card_uid = $1")
        .bind(dormant.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("subject deletes");
    let cases = [
        (
            &psi,
            &owner,
            EnqueueRefusal::NotReady(VerifierReadiness::BaselineNotReady),
            "WYRD_VERIFICATION_409_BASELINE_NOT_READY",
        ),
        (
            &owner,
            &owner,
            EnqueueRefusal::NotReady(VerifierReadiness::VerifierUnavailable),
            "WYRD_VERIFICATION_400_INVALID_TARGET",
        ),
        (
            &old,
            &owner,
            EnqueueRefusal::NotReady(VerifierReadiness::VerifierUnavailable),
            "WYRD_VERIFICATION_400_INVALID_TARGET",
        ),
        (
            &custom,
            &dormant,
            EnqueueRefusal::SubjectUnavailable,
            "WYRD_VERIFICATION_400_INVALID_TARGET",
        ),
    ];
    for (verifier, subject, refusal, code) in cases {
        let refused = submission(authority(&actor), request(verifier, subject), None);
        assert_eq!(
            accept(&queue, &mut conn, &refused).await,
            SubmissionOutcome::Refused(refusal)
        );
        let state = status(&queue, &mut conn, refused.execution_id).await.state;
        assert_eq!(state.status, VerificationExecutionStatus::Errored);
        assert_eq!(state.error.map(|error| error.code), Some(code.to_owned()));
    }
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
            .await
            .expect("claim runs")
            .is_empty(),
        "a refused submission never runs"
    );

    let unknown = submission(authority(&actor), request(&uid(), &owner), None);
    assert_eq!(
        accept(&queue, &mut conn, &unknown).await,
        SubmissionOutcome::TargetNotFound
    );
    assert!(
        queue
            .execution_status(&mut conn, unknown.execution_id)
            .await
            .expect("status reads")
            .is_none(),
        "a Verifier the tenant does not hold leaves no row"
    );
}

/// A keyed submission replays its execution for the same request, which
/// arrives under an ID of its own, and answers a different request under the
/// same key with the original, writing nothing for either. Keys are scoped to
/// the subject and actor together. A retried batch changes nothing, and a
/// refused keyed request replays its refusal. One that names a Card the tenant
/// does not hold queues nothing and leaves its key free.
///
/// # Panics
/// Panics when any keyed outcome, row count, or state differs.
async fn keys_replay_conflict_and_scope(fixture: PgFixture) {
    let tenant = fixture.data_tenant_id();
    let (alice, bob, carol) = (actor(tenant), actor(tenant), actor(tenant));
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let psi = register_verifier(&mut conn, &alice, "psi", psi_drift()).await;
    let through = |subject: &Principal, actor: &Principal| {
        AcceptedAuthority::new(
            subject,
            &[DelegationStep {
                principal: PrincipalRef::from_principal(actor),
            }],
        )
    };
    let original_request = request(&custom, &owner);
    let mut changed_request = original_request.clone();
    changed_request.run_id = Some(RunId::from_string("app-run-2".to_owned()));

    let original = submission(authority(&alice), original_request.clone(), Some("retry-1"));
    let execution = submitted(&queue, &mut conn, &original).await;
    let retry = submission(authority(&alice), original_request.clone(), Some("retry-1"));
    assert_ne!(
        retry.execution_id, execution,
        "no execution ID is derived from its key"
    );
    assert_eq!(
        queue
            .accept_submissions(&mut conn, &[original.clone(), retry], &HashMap::new())
            .await
            .expect("replayed batch accepts")
            .outcome,
        vec![
            SubmissionOutcome::Replayed(execution),
            SubmissionOutcome::Replayed(execution)
        ]
    );

    let conflicting = submission(authority(&alice), changed_request.clone(), Some("retry-1"));
    for _ in 0..2 {
        assert_eq!(
            accept(&queue, &mut conn, &conflicting).await,
            SubmissionOutcome::Conflict {
                original: execution
            }
        );
    }
    assert_eq!(
        status(&queue, &mut conn, execution).await.state.status,
        VerificationExecutionStatus::Pending,
        "a conflict never changes the original execution"
    );

    let mut pairs = Vec::new();
    for accepted in [through(&alice, &bob), through(&carol, &bob)] {
        let accepted = accepted.expect("representable");
        let pair = accepted.attribution();
        let keyed = submission(accepted, original_request.clone(), Some("retry-1"));
        let execution_id = submitted(&queue, &mut conn, &keyed).await;
        let stored: (Uuid, Uuid) = sqlx::query_as(
            "SELECT sub_principal_id, act_principal_id FROM wyrd.verification_queue \
              WHERE execution_id = $1",
        )
        .bind(execution_id.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("stored pair reads");
        assert_eq!(
            stored,
            (
                pair.sub_principal_id.as_uuid(),
                pair.act_principal_id.as_uuid()
            )
        );
        pairs.push(execution_id);
    }
    assert_ne!(pairs[0], pairs[1]);
    assert!(!pairs.contains(&execution));

    let unready = submission(authority(&alice), request(&psi, &owner), Some("refused"));
    assert_eq!(
        accept(&queue, &mut conn, &unready).await,
        SubmissionOutcome::Refused(EnqueueRefusal::NotReady(
            VerifierReadiness::BaselineNotReady
        ))
    );
    assert_eq!(
        accept(&queue, &mut conn, &unready).await,
        SubmissionOutcome::Replayed(unready.execution_id),
        "a retried refusal replays the refused execution"
    );
    assert_eq!(
        execution_count(&mut conn).await,
        4,
        "a replay or conflict has no execution"
    );

    let keyed = |verifier, subject, key| {
        submission(authority(&alice), request(verifier, subject), Some(key))
    };
    let batch = [
        keyed(&uid(), &owner, "missing"),
        keyed(&custom, &uid(), "missing"),
        keyed(&uid(), &owner, "retry-1"),
        keyed(&custom, &owner, "missing"),
    ];
    let refused = refusals(&mut conn, &batch).await;
    let decided = queue.accept_submissions(&mut conn, &batch, &refused).await;
    assert_eq!(
        decided.expect("the batch accepts").outcome,
        [
            SubmissionOutcome::TargetNotFound,
            SubmissionOutcome::TargetNotFound,
            SubmissionOutcome::Conflict {
                original: execution
            },
            SubmissionOutcome::Accepted,
        ],
        "a missing Card takes no key, and a held key still answers"
    );
    assert_eq!(execution_count(&mut conn).await, 5, "only one is queued");
}

/// [`keys_replay_conflict_and_scope`] on the installed schema.
///
/// # Panics
/// As [`keys_replay_conflict_and_scope`].
#[tokio::test]
async fn keyed_submissions_replay_conflict_and_scope_to_subject_and_actor() {
    keys_replay_conflict_and_scope(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`keys_replay_conflict_and_scope`] on the retirement schema.
///
/// # Panics
/// As [`keys_replay_conflict_and_scope`].
#[tokio::test]
async fn keyed_submissions_replay_conflict_and_scope_to_subject_and_actor_after_retirement() {
    keys_replay_conflict_and_scope(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("fixture starts"),
    )
    .await;
}

/// Another tenant's keyed submission, or one that names another tenant's
/// Cards, never replays or conflicts with this tenant's executions.
///
/// # Panics
/// Panics when a foreign submission observes or reuses a local execution.
#[tokio::test]
async fn keyed_submissions_are_tenant_scoped() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let other = fixture
        .seed_additional_tenant("verifier-executions-keys")
        .await
        .expect("second tenant seeds");
    let tenant = fixture.data_tenant_id();
    let alice = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let local = submission(
        authority(&alice),
        request(&custom, &owner),
        Some("shared-key"),
    );
    submitted(&queue, &mut conn, &local).await;
    conn.commit().await.expect("tenant A commits");

    let mut foreign = fixture
        .tenant_conn_for(other)
        .await
        .expect("tenant B opens");
    let replayed_elsewhere = Submission {
        execution_id: local.execution_id,
        ..local.clone()
    };
    assert_eq!(
        accept(&queue, &mut foreign, &replayed_elsewhere).await,
        SubmissionOutcome::TargetNotFound,
        "another tenant's execution ID is invisible, and so are its Cards"
    );
    assert_eq!(execution_count(&mut foreign).await, 0);
}

/// Concurrent writers accepting the same subject, actor, and key serialize:
/// the later writer waits for the uncommitted earlier one, then replays an
/// identical request and refuses a different one, leaving one execution.
///
/// # Panics
/// Panics when the later writer does not wait, decides without seeing the
/// committed original, or queues an execution.
async fn keyed_writers_serialize(fixture: PgFixture) {
    let tenant = fixture.data_tenant_id();
    let alice = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut setup = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut setup, &alice, "svc").await;
    let custom = register_verifier(&mut setup, &alice, "custom", custom_drift()).await;
    setup.commit().await.expect("setup commits");
    let original = submission(authority(&alice), request(&custom, &owner), Some("race"));
    let repeated = submission(authority(&alice), request(&custom, &owner), Some("race"));
    let mut changed = request(&custom, &owner);
    changed.run_id = Some(RunId::from_string("app-run-3".to_owned()));
    let conflicting = submission(authority(&alice), changed, Some("race"));

    let mut earlier = fixture.tenant_conn().await.expect("earlier opens");
    submitted(&queue, &mut earlier, &original).await;
    let mut later = fixture.tenant_conn().await.expect("later opens");
    let mut probe = fixture.tenant_conn().await.expect("probe opens");
    let later_accept = async {
        let outcome = queue
            .accept_submissions(
                &mut later,
                &[repeated.clone(), conflicting.clone()],
                &HashMap::new(),
            )
            .await
            .expect("later batch accepts")
            .outcome;
        later.commit().await.expect("later commits");
        outcome
    };
    tokio::pin!(later_accept);
    let raced = tokio::select! {
        outcome = &mut later_accept => Some(outcome),
        () = await_blocked_backend(&mut probe) => None,
    };
    assert_eq!(
        raced, None,
        "a later writer under the same key waits for the uncommitted earlier one"
    );
    earlier.commit().await.expect("earlier commits");
    assert_eq!(
        later_accept.await,
        vec![
            SubmissionOutcome::Replayed(original.execution_id),
            SubmissionOutcome::Conflict {
                original: original.execution_id
            }
        ]
    );
    assert_eq!(execution_count(&mut probe).await, 1);
}

/// [`keyed_writers_serialize`] on the installed schema.
///
/// # Panics
/// As [`keyed_writers_serialize`].
#[tokio::test]
async fn concurrent_keyed_writers_serialize_on_the_key() {
    keyed_writers_serialize(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`keyed_writers_serialize`] on the retirement schema.
///
/// # Panics
/// As [`keyed_writers_serialize`].
#[tokio::test]
async fn concurrent_keyed_writers_serialize_on_the_key_after_retirement() {
    keyed_writers_serialize(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("fixture starts"),
    )
    .await;
}

/// Settle `execution` as having ended `ago` before PostgreSQL's time now, and
/// return the stored instant.
///
/// # Panics
/// Panics when it cannot be cancelled or its settlement cannot be moved.
async fn settled_ago(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    execution: ExecutionId,
    ago: Duration,
) -> DateTime<Utc> {
    queue.cancel(conn, execution).await.expect("cancel runs");
    sqlx::query_scalar(
        "UPDATE wyrd.verification_queue \
            SET settled_at = statement_timestamp() - $2 * INTERVAL '1 second' \
          WHERE execution_id = $1 RETURNING settled_at",
    )
    .bind(execution.as_uuid())
    .bind(ago.num_seconds())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("the settlement moves")
}

/// A key names its execution however long that runs and for five minutes after
/// it settles, which neither a replay nor a conflict extends. Then its next
/// request, matching or not, gets a new execution though the old job is still
/// there. Removing the old job leaves the key with the new one, and removing
/// that one frees it.
///
/// # Panics
/// Panics when a key is held or freed at any other time.
#[tokio::test]
async fn a_key_is_held_until_five_minutes_after_settlement() {
    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("fixture starts");
    let alice = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let matching = || submission(authority(&alice), request(&custom, &owner), Some("k"));
    let different = || {
        let mut changed = request(&custom, &owner);
        changed.run_id = Some(RunId::from_string("app-run-4".to_owned()));
        submission(authority(&alice), changed, Some("k"))
    };

    let first = submitted(&queue, &mut conn, &matching()).await;
    sqlx::query(
        "UPDATE wyrd.verification_queue SET created_at = created_at - INTERVAL '1 day' \
          WHERE execution_id = $1",
    )
    .bind(first.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the job ages");
    assert_eq!(
        accept(&queue, &mut conn, &matching()).await,
        SubmissionOutcome::Replayed(first),
        "an unsettled execution keeps its key"
    );

    let ended = settled_ago(&queue, &mut conn, first, Duration::seconds(240)).await;
    for (submission, outcome) in [
        (matching(), SubmissionOutcome::Replayed(first)),
        (different(), SubmissionOutcome::Conflict { original: first }),
    ] {
        assert_eq!(accept(&queue, &mut conn, &submission).await, outcome);
    }
    let kept: DateTime<Utc> = sqlx::query_scalar(
        "SELECT settled_at FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(first.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("the settlement reads");
    assert_eq!(kept, ended, "an answer extends nothing");

    settled_ago(&queue, &mut conn, first, Duration::seconds(300)).await;
    let second = submitted(&queue, &mut conn, &different()).await;
    assert_ne!(second, first);
    assert_eq!(
        accept(&queue, &mut conn, &matching()).await,
        SubmissionOutcome::Conflict { original: second },
        "the new window answers with its own execution"
    );
    conn.commit().await.expect("both windows commit");

    let superuser = fixture.superuser_pool().expect("superuser pool");
    for (removed, held) in [(first, true), (second, false)] {
        sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(removed.as_uuid())
            .execute(&superuser)
            .await
            .expect("the job is removed");
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let outcome = accept(&queue, &mut conn, &different()).await;
        let expected = if held {
            SubmissionOutcome::Replayed(second)
        } else {
            SubmissionOutcome::Accepted
        };
        assert_eq!(outcome, expected, "after {removed} is removed");
    }
}

/// One keyed submission and fifty cost the same statements, whether they are
/// all new, all replays or all name a Card the tenant does not hold, and the
/// keys and the missing Cards are each looked up in one. Every replay names
/// the execution its own key holds.
///
/// # Panics
/// Panics when a statement count depends on the batch, or an outcome differs.
#[tokio::test]
async fn keyed_batches_cost_the_same_statements_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("fixture starts");
    let alice = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let mut costs = Vec::new();
    let mut holders = HashMap::new();
    for (count, replayed, missing) in [
        (1, false, false),
        (50, false, false),
        (1, true, false),
        (50, true, false),
        (1, false, true),
        (50, false, true),
    ] {
        let batch: Vec<_> = (0..count)
            .map(|n| {
                let (verifier, key) = if missing {
                    (uid(), format!("missing-{count}-{n}"))
                } else {
                    (custom.clone(), format!("{count}-{n}"))
                };
                submission(authority(&alice), request(&verifier, &owner), Some(&key))
            })
            .collect();
        let refused = refusals(&mut conn, &batch).await;
        capture.take();
        let outcomes = queue
            .accept_submissions(&mut conn, &batch, &refused)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the batch accepts")
            .outcome;
        let statements = capture.take();
        let expected: Vec<_> = batch
            .iter()
            .enumerate()
            .map(|(n, submission)| {
                if missing {
                    SubmissionOutcome::TargetNotFound
                } else if replayed {
                    SubmissionOutcome::Replayed(holders[&(count, n)])
                } else {
                    holders.insert((count, n), submission.execution_id);
                    SubmissionOutcome::Accepted
                }
            })
            .collect();
        assert_eq!(outcomes, expected, "{count} keys");
        let lookups = statements
            .iter()
            .filter(|(_, sql)| sql.contains("FROM wyrd.verification_submission_keys"))
            .count();
        assert_eq!(lookups, 1, "{count} keys: {statements:?}");
        costs.push(statements.len());
    }
    assert_eq!(costs[0], costs[1], "new submissions");
    assert_eq!(costs[2], costs[3], "replays");
    assert_eq!(costs[4], costs[5], "missing Cards");
}

/// The current versions of one execution and of fifty are read in one
/// statement, which returns exactly those. One the queue does not hold is left
/// out.
///
/// # Panics
/// Panics when the read costs more, or returns another execution or misses
/// one.
#[tokio::test]
async fn current_lifecycles_cost_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let alice = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let batch: Vec<_> = (0..50)
        .map(|_| submission(authority(&alice), request(&custom, &owner), None))
        .collect();
    let accepted = queue
        .accept_submissions(&mut conn, &batch, &HashMap::new())
        .await;
    accepted.expect("the batch accepts");
    let queued: Vec<_> = batch.iter().map(|queued| queued.execution_id).collect();
    for count in [1, 50] {
        capture.take();
        let current = queue
            .current_lifecycles(&mut conn, &queued[..count])
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the versions read");
        assert_eq!(capture.take().len(), 1, "{count} executions");
        let mut read: Vec<_> = current.rows.iter().map(|row| row.execution_id).collect();
        read.sort_unstable_by_key(ExecutionId::as_uuid);
        let mut held = queued[..count].to_vec();
        held.sort_unstable_by_key(ExecutionId::as_uuid);
        assert_eq!(read, held, "{count} executions");
    }
    let absent = submission(authority(&alice), request(&custom, &owner), None).execution_id;
    let current = queue
        .current_lifecycles(&mut conn, &[absent, queued[0]])
        .await
        .expect("the versions read");
    let read: Vec<_> = current.rows.iter().map(|row| row.execution_id).collect();
    assert_eq!(read, [queued[0]], "one the queue does not hold is left out");
}

/// Revoke `principal` the way its revocation does: suspend the account, then
/// cancel its unfinished executions, returning each one cancelled.
///
/// # Panics
/// Panics when the suspension or cancellation fails.
async fn revoke(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    principal: PrincipalId,
) -> Vec<CancelledExecution> {
    assert!(
        suspend_service_account_principal(conn, principal.as_uuid())
            .await
            .expect("account suspends"),
        "the account exists"
    );
    queue
        .cancel_principal(conn, principal)
        .await
        .expect("executions cancel")
}

/// Assert that `execution` is cancelled because its principal was revoked.
///
/// # Panics
/// Panics when the execution is runnable or settled otherwise.
async fn assert_revoked(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    execution: ExecutionId,
) {
    let state = status(queue, conn, execution).await.state;
    assert_eq!(state.status, VerificationExecutionStatus::Cancelled);
    assert_eq!(
        state.error.map(|error| error.code),
        Some("principal_revoked".to_owned())
    );
}

/// A submission and its principal's revocation order on the principal row
/// whichever commits first: an admission racing an uncommitted revocation
/// waits for it and commits cancelled, and a revocation racing an
/// uncommitted admission waits for it and cancels the committed execution.
/// Neither order leaves runnable work for a revoked principal.
///
/// # Panics
/// Panics when either contender does not wait, or a revoked principal's
/// execution stays runnable.
#[tokio::test]
async fn revocation_and_admission_order_on_the_principal() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let alice = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut setup = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (first_card, first) = declare_service(&mut setup, &alice, "first").await;
    let (second_card, second) = declare_service(&mut setup, &alice, "second").await;
    let custom = register_verifier(&mut setup, &alice, "custom", custom_drift()).await;
    setup.commit().await.expect("setup commits");
    let mut probe = fixture.tenant_conn().await.expect("probe opens");

    let mut revoker = fixture.tenant_conn().await.expect("revoker opens");
    assert_eq!(revoke(&queue, &mut revoker, first).await, []);
    let late = submission(
        owner_authority(tenant, first),
        request(&custom, &first_card),
        None,
    );
    let mut admitter = fixture.tenant_conn().await.expect("admitter opens");
    let admission = async {
        let admitted = queue
            .accept_submissions(&mut admitter, std::slice::from_ref(&late), &HashMap::new())
            .await
            .expect("submission batch accepts");
        admitter.commit().await.expect("admission commits");
        admitted
    };
    tokio::pin!(admission);
    let raced = tokio::select! {
        outcome = &mut admission => Some(outcome),
        () = await_blocked_backend(&mut probe) => None,
    };
    assert_eq!(
        raced, None,
        "an admission waits for an uncommitted revocation"
    );
    revoker.commit().await.expect("revocation commits");
    assert_eq!(
        admission.await,
        Admitted {
            outcome: vec![SubmissionOutcome::Accepted],
            cancelled: vec![CancelledExecution {
                execution_id: late.execution_id,
                verifier_card_uid: custom.clone(),
                card_uid: first_card.clone(),
                attribution: late.authority.attribution(),
                error: Some(revoked()),
            }],
        },
        "the admission returns what its fence cancelled"
    );
    let mut reader = fixture.tenant_conn().await.expect("reader opens");
    assert_revoked(&queue, &mut reader, late.execution_id).await;
    reader.rollback().await.expect("reader rolls back");

    let early = submission(
        owner_authority(tenant, second),
        request(&custom, &second_card),
        None,
    );
    let mut admitter = fixture.tenant_conn().await.expect("admitter opens");
    submitted(&queue, &mut admitter, &early).await;
    let mut revoker = fixture.tenant_conn().await.expect("revoker opens");
    let revocation = async {
        let cancelled = revoke(&queue, &mut revoker, second).await;
        revoker.commit().await.expect("revocation commits");
        cancelled
    };
    tokio::pin!(revocation);
    let raced = tokio::select! {
        cancelled = &mut revocation => Some(cancelled),
        () = await_blocked_backend(&mut probe) => None,
    };
    assert_eq!(
        raced, None,
        "a revocation waits for an uncommitted admission"
    );
    admitter.commit().await.expect("admission commits");
    assert_eq!(
        revocation.await,
        [CancelledExecution {
            execution_id: early.execution_id,
            verifier_card_uid: custom,
            card_uid: second_card,
            attribution: early.authority.attribution(),
            error: Some(revoked()),
        }],
        "the revocation cancels the admitted execution"
    );
    let mut reader = fixture.tenant_conn().await.expect("reader opens");
    assert_revoked(&queue, &mut reader, early.execution_id).await;
}

/// A scheduled occurrence and a group end prepared before their owner's
/// revocation are admitted cancelled once it is suspended, so a delayed
/// background admission never revives a revoked owner's work.
///
/// # Panics
/// Panics when either admission is refused or its execution stays runnable.
#[tokio::test]
async fn background_admission_of_a_revoked_owner_is_cancelled() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    provision_system_principal(&mut conn, Attribution::unresolved())
        .await
        .expect("the tenant SYSTEM principal provisions");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("owner activates");
    let due = database_now(&mut conn).await - SCHEDULE_CLAIM_DELAY;
    set_cursor(&mut conn, binding, Some(due)).await;
    let (group_binding, activity) = group_end(&mut conn, &actor, &owner, &[]).await;
    let authority = background(&mut conn, principal).await;
    queue
        .record_group_activity(&mut conn, &[activity])
        .await
        .expect("activity records");
    sqlx::query(
        "UPDATE wyrd.verification_group_pending
            SET due_at = statement_timestamp() - INTERVAL '1 second'
          WHERE binding_id = $1",
    )
    .bind(group_binding.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("group expires");
    let occurrence = scheduled_candidate(&queue, &mut conn, principal).await;
    let group = queue
        .claim_due_group(&mut conn, &[])
        .await
        .expect("group claims")
        .expect("an expired group is due");
    let snapshot = pinned(group_binding, "order-1", &[(ExecutionId::new_v7(), None)]);
    let Prepared::Candidate(mut group) = queue
        .prepare_group(
            &mut conn,
            group_binding,
            &snapshot,
            &authority,
            Some(group.generation),
        )
        .await
        .expect("group prepares")
    else {
        panic!("expected a group candidate");
    };
    group.job.input = Some(acknowledged());

    assert_eq!(revoke(&queue, &mut conn, principal).await, []);
    let scheduled = queue
        .accept_scheduled(&mut conn, &[&occurrence])
        .await
        .expect("occurrence admits");
    assert_eq!(
        scheduled.outcome,
        [EnqueueOutcome::Enqueued(occurrence.job.execution_id)]
    );
    assert_eq!(
        scheduled.cancelled,
        [CancelledExecution {
            execution_id: occurrence.job.execution_id,
            verifier_card_uid: verifier,
            card_uid: owner,
            attribution: authority.attribution(),
            error: Some(revoked()),
        }],
        "the admission returns what its fence cancelled"
    );
    let grouped = queue
        .accept_grouped(&mut conn, &[&group])
        .await
        .expect("group admits");
    assert_eq!(
        grouped.outcome,
        [EnqueueOutcome::Enqueued(group.job.execution_id)]
    );
    assert_eq!(
        grouped
            .cancelled
            .iter()
            .map(|cancelled| (cancelled.execution_id, cancelled.attribution))
            .collect::<Vec<_>>(),
        [(group.job.execution_id, authority.attribution())]
    );
    assert_revoked(&queue, &mut conn, occurrence.job.execution_id).await;
    assert_revoked(&queue, &mut conn, group.job.execution_id).await;
}

/// Wait until some backend of this fixture's database is blocked behind
/// another transaction's lock.
///
/// Clears the activity snapshot on every poll, because Postgres otherwise
/// keeps the first read's backend list for the rest of `conn`'s transaction.
///
/// # Panics
/// Panics when the probe query fails or nothing blocks within 30 seconds.
async fn await_blocked_backend(conn: &mut TenantConn<'_>) {
    await_blocked_backends(conn, 1).await;
}

/// Wait until at least `count` backends of this fixture's database are
/// blocked behind other transactions' locks, as [`await_blocked_backend`]
/// waits for one.
///
/// # Panics
/// Panics when the probe query fails or too few block within 30 seconds.
async fn await_blocked_backends(conn: &mut TenantConn<'_>, count: i64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        sqlx::query("SELECT pg_stat_clear_snapshot()")
            .execute(&mut **conn.transaction())
            .await
            .expect("snapshot clears");
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("blocked backends count");
        if blocked >= count {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no backend blocked within 30 seconds"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Two schedulers ticking the same due binding concurrently create exactly one
/// execution: the second skips the locked row. The committed cursor moves to the
/// next future boundary, a restarted scheduler on fresh handles finds nothing
/// due, and re-enqueueing the same occurrence returns the existing execution. The
/// cursor sits one claim delay behind the database clock, and the claimed
/// window still ends at the cursor. Another due binding is decided by the
/// second scheduler meanwhile: each has one execution, which it names, and its
/// own cursor.
///
/// # Panics
/// Panics when an occurrence produces zero or two executions, the window or cursor
/// is wrong, or a restarted scheduler executes the occurrence again.
async fn schedulers_create_one_run_per_occurrence(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut setup = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let system = provision_system_principal(&mut setup, Attribution::unresolved())
        .await
        .expect("the tenant SYSTEM principal provisions");
    let (owner, principal) = declare_service(&mut setup, &actor, "svc").await;
    let verifier = register_verifier(&mut setup, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut setup, &owner, &verifier, Vec::new()).await;
    let armed_after = database_now(&mut setup).await;
    record_machine_authentication(&mut setup, principal, &owner)
        .await
        .expect("owner activates");
    assert_next_daily_boundary(cursor(&mut setup, binding).await, armed_after);
    let now = database_now(&mut setup).await;
    let due = now - SCHEDULE_CLAIM_DELAY - Duration::minutes(1);
    set_cursor(&mut setup, binding, Some(due)).await;
    let (peer, peer_principal) = declare_service(&mut setup, &actor, "peer").await;
    let independent = bind(&mut setup, &peer, &verifier, Vec::new()).await;
    record_machine_authentication(&mut setup, peer_principal, &peer)
        .await
        .expect("the other owner activates");
    let peer_due = due + Duration::minutes(1);
    set_cursor(&mut setup, independent, Some(peer_due)).await;
    setup.commit().await.expect("setup commits");

    let mut first = fixture.tenant_conn().await.expect("first scheduler opens");
    let mut second = fixture.tenant_conn().await.expect("second scheduler opens");
    let tick = schedule_next_due(&queue, &mut first)
        .await
        .expect("the binding is due");
    let other = schedule_next_due(&queue, &mut second)
        .await
        .expect("the other binding is due");
    assert_eq!(
        (other.binding_id, other.due_at),
        (independent, peer_due),
        "a locked due binding is skipped and another is not held up by it"
    );
    assert!(
        schedule_next_due(&queue, &mut second).await.is_none(),
        "nothing else is due"
    );
    assert_eq!(tick.binding_id, binding);
    assert_eq!(tick.due_at, due);
    assert_next_daily_boundary(tick.next_run_at, due);
    let ScheduleOutcome::Enqueued(execution) = tick.outcome else {
        panic!("expected a scheduled execution, got {:?}", tick.outcome);
    };
    first.commit().await.expect("first scheduler commits");
    assert!(
        schedule_next_due(&queue, &mut second).await.is_none(),
        "the committed cursor is no longer due"
    );
    second.commit().await.expect("second scheduler commits");

    let (restarted, _) = fixture
        .fresh_runtime_handles()
        .await
        .expect("fresh handles open");
    let mut conn = restarted
        .tenant_conn(fixture.data_tenant_id())
        .await
        .expect("restarted scheduler opens");
    assert!(schedule_next_due(&queue, &mut conn).await.is_none());
    assert_next_daily_boundary(cursor(&mut conn, binding).await, due);
    let claimed = claim(&queue, &mut conn).await;
    assert_eq!(claimed.lease.execution_id, execution);
    assert_eq!(claimed.origin, ExecutionOrigin::Schedule);
    assert_eq!(
        claimed.attribution,
        Attribution::new(principal, PrincipalId::new(system)),
        "a scheduled execution serves the owner with the SYSTEM actor"
    );
    assert_eq!(
        claimed.authority,
        owner_authority(fixture.data_tenant_id(), principal)
    );
    let ExecutionInput::Scheduled { window: occurrence } = claimed.input else {
        panic!(
            "a scheduled execution analyzes a window, got {:?}",
            claimed.input
        );
    };
    assert_eq!(
        occurrence.end, due,
        "the occurrence closes at its due instant"
    );
    let replay = background(&mut conn, principal).await;
    assert_eq!(
        enqueue_scheduled(&queue, &mut conn, binding, occurrence, &replay).await,
        EnqueueOutcome::AlreadyEnqueued(execution)
    );
    let ScheduleOutcome::Enqueued(peer_execution) = other.outcome else {
        panic!("expected a scheduled execution, got {:?}", other.outcome);
    };
    assert_ne!(execution, peer_execution);
    assert_eq!(execution_count(&mut conn).await, 2);
    for (binding, execution, due) in [
        (binding, execution, due),
        (independent, peer_execution, peer_due),
    ] {
        assert_eq!(latest(&queue, &mut conn, binding).await, Some(execution));
        assert_next_daily_boundary(cursor(&mut conn, binding).await, due);
    }
}

/// [`schedulers_create_one_run_per_occurrence`] on the installed schema.
///
/// # Panics
/// As [`schedulers_create_one_run_per_occurrence`].
#[tokio::test]
async fn concurrent_schedulers_create_one_run_per_occurrence() {
    schedulers_create_one_run_per_occurrence(PgFixture::start().await.expect("fixture starts"))
        .await;
}

/// [`schedulers_create_one_run_per_occurrence`] on the retirement schema.
///
/// # Panics
/// As [`schedulers_create_one_run_per_occurrence`].
#[tokio::test]
async fn concurrent_schedulers_create_one_run_per_occurrence_after_retirement() {
    schedulers_create_one_run_per_occurrence(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("fixture starts"),
    )
    .await;
}

/// Inactive owners, unready PSI Verifiers, and missed occurrences create no
/// execution, and every cursor still advances to the first boundary after the
/// schedule clock (database time minus the claim delay) without backfill.
///
/// # Panics
/// Panics when a skipped occurrence creates a execution, reports the wrong reason,
/// or leaves its cursor anywhere but the next future boundary.
#[tokio::test]
async fn scheduler_skips_inactive_unready_and_missed_occurrences() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let custom = register_verifier(&mut conn, &actor, "custom", custom_drift()).await;
    let psi = register_verifier(&mut conn, &actor, "psi", psi_drift()).await;
    let now = database_now(&mut conn).await;
    let due = now - SCHEDULE_CLAIM_DELAY;

    let (stale_owner, stale) = declare_service(&mut conn, &actor, "stale").await;
    let inactive = bind(&mut conn, &stale_owner, &custom, Vec::new()).await;
    record_machine_authentication(&mut conn, stale, &stale_owner)
        .await
        .expect("stale activation records");
    age_activity(&mut conn, stale, Duration::days(2)).await;
    set_cursor(&mut conn, inactive, Some(due)).await;

    let (live_owner, live) = declare_service(&mut conn, &actor, "live").await;
    let unready = bind(&mut conn, &live_owner, &psi, Vec::new()).await;
    let missed = bind(&mut conn, &live_owner, &custom, Vec::new()).await;
    record_machine_authentication(&mut conn, live, &live_owner)
        .await
        .expect("live activation records");
    set_cursor(&mut conn, unready, Some(due)).await;
    set_cursor(&mut conn, missed, Some(due - Duration::days(2))).await;

    let mut outcomes = Vec::new();
    while let Some(tick) = schedule_next_due(&queue, &mut conn).await {
        assert_next_daily_boundary(tick.next_run_at, due);
        outcomes.push((tick.binding_id, tick.outcome));
    }
    outcomes.sort_by_key(|(binding, _)| *binding);
    let mut expected = vec![
        (inactive, ScheduleOutcome::Skipped(ScheduleSkip::Inactive)),
        (
            unready,
            ScheduleOutcome::Skipped(ScheduleSkip::Refused(EnqueueRefusal::NotReady(
                VerifierReadiness::BaselineNotReady,
            ))),
        ),
        (missed, ScheduleOutcome::Skipped(ScheduleSkip::Missed)),
    ];
    expected.sort_by_key(|(binding, _)| *binding);
    assert_eq!(outcomes, expected);
    for binding in [inactive, unready, missed] {
        assert_next_daily_boundary(cursor(&mut conn, binding).await, due);
    }
    assert_eq!(execution_count(&mut conn).await, 0);
}

/// The stored lease expiry of `execution`.
///
/// # Panics
/// Panics when the execution cannot be read or holds no lease.
async fn lease_expiry(conn: &mut TenantConn<'_>, execution: ExecutionId) -> DateTime<Utc> {
    sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "SELECT lease_expires_at FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("lease reads")
    .expect("the execution holds a lease")
}

/// One renewal statement leaves a lease younger than a third of its length
/// as it is, extends an older one from the database clock, and returns only
/// tokens that still hold an unexpired lease: a reclaimed token and an
/// expired lease are absent, so their work stops.
///
/// # Panics
/// Panics when a young lease moves, an old lease is not extended, or a
/// reclaimed or expired token is returned.
#[tokio::test]
async fn leases_renew_once_a_third_has_passed_and_never_revive() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let execution = scheduled(&queue, &mut conn, binding).await;
    let lease = Duration::minutes(5);
    let stale = claim(&queue, &mut conn).await;
    expire_deadlines(&mut conn, execution).await;
    let held = claim(&queue, &mut conn).await;
    let young = lease_expiry(&mut conn, execution).await;
    let renewed = queue
        .renew(&mut conn, &[stale.lease.token, held.lease.token], lease)
        .await
        .expect("renewal runs");
    assert_eq!(renewed, vec![held.lease.token], "a reclaimed token is gone");
    assert_eq!(
        lease_expiry(&mut conn, execution).await,
        young,
        "a young lease stays"
    );

    sqlx::query(
        "UPDATE wyrd.verification_queue \
         SET lease_expires_at = statement_timestamp() + INTERVAL '1 minute' WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("lease ages");
    let now = database_now(&mut conn).await;
    let renewed = queue
        .renew(&mut conn, &[held.lease.token], lease)
        .await
        .expect("renewal runs");
    assert_eq!(renewed, vec![held.lease.token]);
    assert!(
        lease_expiry(&mut conn, execution).await >= now + lease,
        "a lease past a third of its length is extended from the database clock"
    );

    expire_deadlines(&mut conn, execution).await;
    assert!(
        queue
            .renew(&mut conn, &[held.lease.token], lease)
            .await
            .expect("renewal runs")
            .is_empty(),
        "an expired lease is never revived"
    );
}

/// An expired lease is reclaimed under a new token with the attempt counted;
/// the old holder's completion affects nothing, while the new holder's
/// completion applies and re-applies idempotently.
///
/// # Panics
/// Panics when a live lease is reclaimable, the stale token settles, or the
/// current token's settlement is not idempotent.
#[tokio::test]
async fn reclaimed_lease_fences_the_stale_token() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let execution = scheduled(&queue, &mut conn, binding).await;

    let claimed_at = database_now(&mut conn).await;
    let stale = claim(&queue, &mut conn).await;
    assert!(
        stale.lease_expires_at >= claimed_at + Duration::minutes(5),
        "the database dates the lease from its own clock"
    );
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
            .await
            .expect("claim runs")
            .is_empty(),
        "a live lease is not reclaimable"
    );
    expire_deadlines(&mut conn, execution).await;
    let current = claim(&queue, &mut conn).await;
    assert_eq!(current.lease.execution_id, execution);
    assert_eq!(current.attempt, 2);
    assert_ne!(current.lease.token, stale.lease.token);

    let result = VerificationResultId::new_v7();
    assert_eq!(
        queue
            .complete(
                &mut conn,
                &Completion {
                    lease: stale.lease,
                    result_id: result,
                    verdict: VerificationVerdict::Passed,
                    summary: "drift detected".into(),
                    drift: Some(DRIFT_COUNTS),
                    pr_source_extracted: false
                },
            )
            .await
            .expect("stale completion answers"),
        Settlement::StaleLease
    );
    assert_eq!(
        queue
            .release(&mut conn, stale.lease, Duration::zero())
            .await
            .expect("stale release answers"),
        None
    );
    for settlement in [Settlement::Applied, Settlement::Replayed] {
        assert_eq!(
            queue
                .complete(
                    &mut conn,
                    &Completion {
                        lease: current.lease,
                        result_id: result,
                        verdict: VerificationVerdict::Passed,
                        summary: "drift detected".into(),
                        drift: Some(DRIFT_COUNTS),
                        pr_source_extracted: false
                    },
                )
                .await
                .expect("completion answers"),
            settlement
        );
    }
    assert_eq!(
        queue
            .complete(
                &mut conn,
                &Completion {
                    lease: current.lease,
                    result_id: VerificationResultId::new_v7(),
                    verdict: VerificationVerdict::Passed,
                    summary: "drift detected".into(),
                    drift: Some(DRIFT_COUNTS),
                    pr_source_extracted: false
                },
            )
            .await
            .expect("conflicting completion answers"),
        Settlement::StaleLease,
        "a settled execution cannot point at a different result"
    );
    let status = queue
        .execution_status(&mut conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists");
    assert_eq!(status.state.status, VerificationExecutionStatus::Completed);
    assert_eq!(status.result_id, Some(result));
    assert_eq!(status.state.error, None);
}

/// A reclaim under the same execution timeout keeps the deadline its
/// admission fixed and never replenishes what remains of it: a minute after
/// admission, at most four of its five minutes remain.
///
/// # Panics
/// Panics when a reclaim replenishes the deadline.
#[tokio::test]
async fn reclaims_keep_the_admission_deadline() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let execution = scheduled(&queue, &mut conn, binding).await;
    let stale = claim(&queue, &mut conn).await;
    expire_deadlines(&mut conn, execution).await;
    sqlx::query(
        "UPDATE wyrd.verification_queue SET created_at = created_at - INTERVAL '1 minute' \
          WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the admission is backdated");
    let current = claim(&queue, &mut conn).await;
    assert_eq!(current.lease.execution_id, execution);
    assert!(
        current.remaining <= std::time::Duration::from_mins(4)
            && current.remaining < stale.remaining,
        "a reclaim never replenishes the deadline"
    );
}

/// A submission's enqueuing cause, including the caller's sampling
/// decision, is returned unchanged by its first claim and by the reclaim of
/// an expired lease, so every attempt links back to the same caller.
///
/// # Panics
/// Panics when the submission is refused, nothing is claimable, or either
/// claim returns a different cause.
#[tokio::test]
async fn every_attempt_claims_the_submissions_cause() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (subject, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "custom", custom_drift()).await;
    let cause = Cause {
        trace_id: TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").expect("trace id parses"),
        span_id: SpanId::from_hex("00f067aa0ba902b7").expect("span id parses"),
        sampled: true,
    };
    let caused = Submission {
        cause: Some(cause),
        ..submission(authority(&actor), request(&verifier, &subject), None)
    };
    let execution = submitted(&queue, &mut conn, &caused).await;

    let first = claim(&queue, &mut conn).await;
    assert_eq!(first.cause, Some(cause));
    expire_deadlines(&mut conn, execution).await;
    let reclaimed = claim(&queue, &mut conn).await;
    assert_eq!(reclaimed.attempt, 2);
    assert_eq!(reclaimed.cause, Some(cause));
}

/// A retryable failure backs off 30 then 60 seconds on the same execution and input;
/// the third failure exhausts the budget and settles `errored` with the
/// structured error, no result, and no dispatch.
///
/// # Panics
/// Panics when a retry is claimable early, the backoff differs, or exhaustion
/// does not settle the execution as a verdict-free error.
#[tokio::test]
async fn retries_back_off_then_exhaust_to_errored() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, vec!["sha256:pager"]).await;
    let execution = scheduled(&queue, &mut conn, binding).await;

    for (attempt, delay) in [(1, 30), (2, 60)] {
        let claimed = claim(&queue, &mut conn).await;
        assert_eq!(
            (claimed.lease.execution_id, claimed.attempt),
            (execution, attempt)
        );
        assert!(
            matches!(claimed.input, ExecutionInput::Scheduled { window: w, .. } if w == window()),
            "every attempt judges the same frozen window"
        );
        let retried_at = database_now(&mut conn).await;
        let RetryOutcome::Scheduled(due) = queue
            .retry(&mut conn, claimed.lease, &engine_error())
            .await
            .expect("retry answers")
        else {
            panic!("attempt {attempt} must schedule another attempt");
        };
        assert!(
            due >= retried_at,
            "the database dates the next attempt from its own clock"
        );
        assert_eq!(
            stored_backoff(&mut conn, execution).await,
            Duration::seconds(delay),
            "attempt {attempt} backs off {delay} seconds"
        );
        let status = queue
            .execution_status(&mut conn, execution)
            .await
            .expect("status reads")
            .expect("execution exists");
        assert_eq!(status.state.status, VerificationExecutionStatus::Retrying);
        assert_eq!(status.state.error, Some(engine_error()));
        assert!(
            queue
                .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
                .await
                .expect("early claim runs")
                .is_empty(),
            "a retry is not claimable before its backoff"
        );
        expire_deadlines(&mut conn, execution).await;
    }
    let last = claim(&queue, &mut conn).await;
    assert_eq!(last.attempt, 3);
    assert_eq!(
        queue
            .retry(&mut conn, last.lease, &engine_error())
            .await
            .expect("final retry answers"),
        RetryOutcome::Exhausted
    );
    assert_eq!(
        queue
            .retry(&mut conn, last.lease, &engine_error())
            .await
            .expect("settled retry answers"),
        RetryOutcome::StaleLease
    );
    let status = queue
        .execution_status(&mut conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists");
    assert_eq!(status.state.status, VerificationExecutionStatus::Errored);
    assert_eq!(status.state.error, Some(engine_error()));
    assert_eq!(status.result_id, None);
    assert!(status.state.dispatches.is_empty());
}

/// Cancelled and timed-out executions settle with their error and no result, and a
/// crash on the final attempt is claimed once more as exhausted, counting no
/// attempt, so its claimant can deliver an already selected outcome or
/// settle the exhaustion; only a counted attempt computes.
///
/// # Panics
/// Panics when a terminal status carries a result or dispatch, or an
/// exhausted expired lease is claimed as a counted attempt.
#[tokio::test]
async fn terminal_failures_and_expired_final_attempts_carry_no_verdict() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, vec!["sha256:pager"]).await;
    let error = engine_error();

    for (terminal, expected) in [
        (
            TerminalStatus::Cancelled,
            VerificationExecutionStatus::Cancelled,
        ),
        (
            TerminalStatus::TimedOut,
            VerificationExecutionStatus::TimedOut,
        ),
    ] {
        let execution = scheduled(&queue, &mut conn, binding).await;
        let claimed = claim(&queue, &mut conn).await;
        assert_eq!(
            queue
                .terminate(&mut conn, claimed.lease, terminal, &error)
                .await
                .expect("terminate answers"),
            Settlement::Applied
        );
        let status = queue
            .execution_status(&mut conn, execution)
            .await
            .expect("status reads")
            .expect("execution exists");
        assert_eq!(status.state.status, expected);
        assert_eq!(status.result_id, None);
        assert_eq!(status.state.error, Some(error.clone()));
        assert!(status.state.dispatches.is_empty());
    }

    let execution = scheduled(&queue, &mut conn, binding).await;
    for attempt in 1..=3 {
        let claimed = claim(&queue, &mut conn).await;
        assert_eq!(
            (claimed.attempt, claimed.exhausted),
            (attempt, false),
            "each attempt within the budget computes"
        );
        expire_deadlines(&mut conn, execution).await;
    }
    for _ in 0..2 {
        let claimed = claim(&queue, &mut conn).await;
        assert_eq!(
            (claimed.attempt, claimed.exhausted),
            (3, true),
            "an expired final attempt is claimed again without counting one"
        );
        expire_deadlines(&mut conn, execution).await;
    }
    let claimed = claim(&queue, &mut conn).await;
    let exhausted = VerificationError {
        code: "lease_expired".to_owned(),
        message: "the execution's lease expired after its final attempt".to_owned(),
    };
    assert_eq!(
        queue
            .terminate(
                &mut conn,
                claimed.lease,
                TerminalStatus::Errored,
                &exhausted
            )
            .await
            .expect("terminate answers"),
        Settlement::Applied
    );
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
            .await
            .expect("claim runs")
            .is_empty(),
        "a settled exhaustion is not claimed again"
    );
    let status = queue
        .execution_status(&mut conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists");
    assert_eq!(status.state.status, VerificationExecutionStatus::Errored);
    assert_eq!(
        status.state.error.map(|error| error.code),
        Some("lease_expired".to_owned())
    );
}

/// Releasing a leased execution for shutdown makes it immediately claimable again
/// with the same input and without consuming an attempt.
///
/// # Panics
/// Panics when the released execution is not claimable at once or its attempt
/// counter advanced.
#[tokio::test]
async fn release_requeues_without_consuming_an_attempt() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let execution = scheduled(&queue, &mut conn, binding).await;

    let first = claim(&queue, &mut conn).await;
    assert_eq!(
        queue
            .release(&mut conn, first.lease, Duration::zero())
            .await
            .expect("release answers"),
        Some(VerificationExecutionStatus::Pending)
    );
    let status = queue
        .execution_status(&mut conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists");
    assert_eq!(status.state.status, VerificationExecutionStatus::Pending);
    let again = claim(&queue, &mut conn).await;
    assert_eq!(again.lease.execution_id, execution);
    assert_eq!(again.attempt, 1);
    assert_eq!(again.input, first.input);
}

/// Only an execution no claim ever leased reads as unclaimed.
///
/// A release refunds the attempt and returns the row to `pending`, so its
/// status and attempt number look like a fresh execution's; whether it was
/// claimed must still read `true` in both its status and its next claim,
/// because the released attempt may have saved state.
///
/// # Panics
/// Panics when a claim or status read fails, or either reports the wrong
/// claim history.
#[tokio::test]
async fn a_released_execution_still_reads_as_claimed() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let execution = scheduled(&queue, &mut conn, binding).await;
    assert!(!status(&queue, &mut conn, execution).await.claimed);

    let first = claim(&queue, &mut conn).await;
    assert!(
        !first.claimed_before,
        "the first claim finds no earlier lease"
    );
    assert!(status(&queue, &mut conn, execution).await.claimed);
    queue
        .release(&mut conn, first.lease, Duration::zero())
        .await
        .expect("release answers");

    let released = status(&queue, &mut conn, execution).await;
    assert_eq!(released.state.status, VerificationExecutionStatus::Pending);
    assert!(released.claimed, "a released execution was still claimed");
    let again = claim(&queue, &mut conn).await;
    assert_eq!(again.attempt, 1);
    assert!(again.claimed_before, "the reclaim sees the released lease");
}

/// A claim reports how long its execution waited past its due time and how long
/// ago its trigger created it, both measured by the claim statement's
/// PostgreSQL instant, and a reclaim measures its wait from the lease expiry.
///
/// # Panics
/// Panics when a reported interval does not cover the interval the test
/// placed in the database, or exceeds it by more than the test's own runtime.
#[tokio::test]
async fn claim_reports_postgres_measured_queue_wait_and_age() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let execution = scheduled(&queue, &mut conn, binding).await;
    sqlx::query(
        "UPDATE wyrd.verification_queue
            SET created_at = statement_timestamp() - INTERVAL '30 seconds',
                next_attempt_at = statement_timestamp() - INTERVAL '10 seconds'
          WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("execution is backdated");
    let slack = std::time::Duration::from_secs(5);

    let first = claim(&queue, &mut conn).await;
    assert!(
        (std::time::Duration::from_secs(10)..std::time::Duration::from_secs(10) + slack)
            .contains(&first.queue_wait),
        "{:?}",
        first.queue_wait
    );
    assert!(
        (std::time::Duration::from_secs(30)..std::time::Duration::from_secs(30) + slack)
            .contains(&first.age),
        "{:?}",
        first.age
    );

    sqlx::query(
        "UPDATE wyrd.verification_queue
            SET lease_expires_at = statement_timestamp() - INTERVAL '20 seconds'
          WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("lease expires");
    let reclaimed = claim(&queue, &mut conn).await;
    assert_eq!(reclaimed.attempt, 2);
    assert!(
        (std::time::Duration::from_secs(20)..std::time::Duration::from_secs(20) + slack)
            .contains(&reclaimed.queue_wait),
        "{:?}",
        reclaimed.queue_wait
    );
}

/// Runs, dispatches, and status reads are invisible to another tenant, which
/// can neither claim nor settle them; cross-tenant discovery names only the
/// owning tenant, and queue depth counts every tenant's non-terminal work.
///
/// # Panics
/// Panics when tenant B can read, claim, or settle tenant A's execution, or
/// discovery and depth differ from the committed queue.
#[tokio::test]
async fn queue_state_is_tenant_isolated() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let other = fixture
        .seed_additional_tenant("verifier-executions-other")
        .await
        .expect("second tenant seeds");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, vec!["sha256:pager"]).await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("owner activates");
    let failed = scheduled(&queue, &mut conn, binding).await;
    let claimed = claim(&queue, &mut conn).await;
    queue
        .complete(
            &mut conn,
            &Completion {
                lease: claimed.lease,
                result_id: VerificationResultId::new_v7(),
                verdict: VerificationVerdict::Failed,
                summary: "drift detected".into(),
                drift: Some(DRIFT_COUNTS),
                pr_source_extracted: false,
            },
        )
        .await
        .expect("execution completes");
    let pending = scheduled(&queue, &mut conn, binding).await;
    conn.commit().await.expect("tenant A commits");

    let mut foreign = fixture
        .tenant_conn_for(other)
        .await
        .expect("tenant B opens");
    for execution in [failed, pending] {
        assert!(
            queue
                .execution_status(&mut foreign, execution)
                .await
                .expect("foreign status reads")
                .is_none()
        );
    }
    assert!(
        queue
            .binding_status(&mut foreign, binding)
            .await
            .expect("foreign binding reads")
            .is_none()
    );
    assert_eq!(
        enqueue_scheduled(
            &queue,
            &mut foreign,
            binding,
            window(),
            &ExecutionAuthority::background(authority(&actor), actor.id),
        )
        .await,
        EnqueueOutcome::Refused(EnqueueRefusal::BindingNotFound)
    );
    assert!(
        queue
            .claim(&mut foreign, Duration::minutes(5), Duration::minutes(5), 1)
            .await
            .expect("foreign claim runs")
            .is_empty()
    );
    assert!(schedule_next_due(&queue, &mut foreign).await.is_none());
    let dispatches: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.operator_dispatches")
        .fetch_one(&mut **foreign.transaction())
        .await
        .expect("foreign dispatches count");
    assert_eq!(dispatches, 0);
    drop(foreign);

    let operator = fixture.operator_pool();
    assert_eq!(
        queue
            .tenants_with_runnable_executions(operator)
            .await
            .expect("runnable tenants read"),
        vec![tenant]
    );
    assert!(
        queue
            .tenants_with_due_bindings(operator, 10)
            .await
            .expect("early due tenants read")
            .is_empty(),
        "a cursor armed at the next future boundary is not yet due"
    );
    let mut due_now = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let now = database_now(&mut due_now).await;
    set_cursor(&mut due_now, binding, Some(now - SCHEDULE_CLAIM_DELAY)).await;
    due_now.commit().await.expect("cursor commits");
    assert_eq!(
        queue
            .tenants_with_due_bindings(operator, 10)
            .await
            .expect("due tenants read"),
        vec![tenant]
    );
    let depth = queue.queue_depth(operator).await.expect("depth reads");
    assert_eq!(
        depth.executions,
        QueueCounts {
            pending: 1,
            retrying: 0,
            running: 0
        }
    );
    assert_eq!(
        depth.dispatches,
        QueueCounts {
            pending: 1,
            retrying: 0,
            running: 0
        }
    );
}

/// Binding GET reports the owner gate, generic readiness, cursor, last
/// qualifying exchange, and latest execution; activity lapses after the inactivity
/// window and PSI readiness stays fail-closed.
///
/// # Panics
/// Panics when any reported field differs from the durable state.
#[tokio::test]
async fn binding_status_reports_activity_readiness_and_latest_run() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let custom = register_verifier(&mut conn, &actor, "custom", custom_drift()).await;
    let psi = register_verifier(&mut conn, &actor, "psi", psi_drift()).await;
    let ready = bind(&mut conn, &owner, &custom, Vec::new()).await;
    let unready = bind(&mut conn, &owner, &psi, Vec::new()).await;

    let dormant = queue
        .binding_status(&mut conn, ready)
        .await
        .expect("status reads")
        .expect("binding exists")
        .status;
    assert!(!dormant.active);
    assert_eq!(dormant.next_run_at, None);
    assert_eq!(dormant.last_activated_at, None);
    assert_eq!(dormant.last_execution_id, None);

    let activated_after = database_now(&mut conn).await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("owner activates");
    let earlier = scheduled(&queue, &mut conn, ready).await;
    let later = scheduled(&queue, &mut conn, ready).await;
    assert!(
        earlier.as_uuid() < later.as_uuid(),
        "identities are minted in order"
    );
    let status = queue
        .binding_status(&mut conn, ready)
        .await
        .expect("status reads")
        .expect("binding exists")
        .status;
    assert_eq!(status.binding_id, ready);
    assert_eq!(status.owner_card_uid, owner);
    assert_eq!(status.card_uid, owner);
    assert_eq!(status.verifier_card_uid, custom);
    assert!(status.active);
    assert_eq!(status.readiness, VerifierReadiness::Ready);
    assert_next_daily_boundary(status.next_run_at, activated_after);
    assert!(
        status
            .last_activated_at
            .is_some_and(|at| at >= activated_after),
        "the exchange is stamped by the database clock"
    );
    assert_eq!(status.last_execution_id, Some(later));
    // A server whose clock lags mints a lower identity for a later admission,
    // so admission time decides and identity only breaks a tie.
    for (admitted_later, latest) in [("1 minute", earlier), ("0", later)] {
        sqlx::query(
            "UPDATE wyrd.verification_queue e SET created_at = l.created_at + $3::text::interval
               FROM wyrd.verification_queue l WHERE e.execution_id = $1 AND l.execution_id = $2",
        )
        .bind(earlier.as_uuid())
        .bind(later.as_uuid())
        .bind(admitted_later)
        .execute(&mut **conn.transaction())
        .await
        .expect("admission time is arranged");
        let reread = queue
            .binding_status(&mut conn, ready)
            .await
            .expect("status reads")
            .expect("binding exists")
            .status;
        assert_eq!(reread.last_execution_id, Some(latest), "{admitted_later}");
    }

    let psi_status = queue
        .binding_status(&mut conn, unready)
        .await
        .expect("status reads")
        .expect("binding exists")
        .status;
    assert_eq!(psi_status.readiness, VerifierReadiness::BaselineNotReady);
    age_activity(&mut conn, principal, Duration::days(2)).await;
    let lapsed = queue
        .binding_status(&mut conn, ready)
        .await
        .expect("status reads")
        .expect("binding exists")
        .status;
    assert!(
        !lapsed.active,
        "activity lapses after the inactivity window"
    );
}

/// Every coordination instant the queue writes — creation, availability,
/// lease expiry, retry deadline, settlement, and dispatch creation — is
/// PostgreSQL's own statement instant, and due discovery compares against that
/// same clock rather than a caller-supplied one.
///
/// The queue exposes no way to supply a coordination instant, so the proof is
/// that each stored deadline falls inside a bracket read from the database
/// around the call, offset only by the relative duration the caller asked for.
///
/// # Panics
/// Panics when a stored instant falls outside its database bracket, a backoff
/// differs from the configured delay, a future cursor or one whose window
/// ended less than the claim delay ago is reported due, or a due occurrence's
/// window does not end at its cursor.
#[tokio::test]
async fn database_clock_owns_verifier_queue_deadlines() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, vec!["sha256:pager"]).await;

    let before_enqueue = database_now(&mut conn).await;
    let execution = scheduled(&queue, &mut conn, binding).await;
    let after_enqueue = database_now(&mut conn).await;
    let (created_at, next_attempt_at, updated_at): (DateTime<Utc>, DateTime<Utc>, DateTime<Utc>) =
        sqlx::query_as(
            "SELECT created_at, next_attempt_at, updated_at \
             FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("execution timestamps read");
    for (field, stamp) in [
        ("created_at", created_at),
        ("next_attempt_at", next_attempt_at),
        ("updated_at", updated_at),
    ] {
        assert!(
            (before_enqueue..=after_enqueue).contains(&stamp),
            "{field} {stamp} is outside the database bracket \
             {before_enqueue}..={after_enqueue}"
        );
    }

    let before_claim = database_now(&mut conn).await;
    let claimed = claim(&queue, &mut conn).await;
    let after_claim = database_now(&mut conn).await;
    assert!(
        (before_claim + Duration::minutes(5)..=after_claim + Duration::minutes(5))
            .contains(&claimed.lease_expires_at),
        "the lease deadline is the database instant plus the requested lease"
    );

    let before_retry = database_now(&mut conn).await;
    let RetryOutcome::Scheduled(next_attempt_at) = queue
        .retry(&mut conn, claimed.lease, &engine_error())
        .await
        .expect("retry answers")
    else {
        panic!("the first failure must schedule another attempt");
    };
    let after_retry = database_now(&mut conn).await;
    assert!(
        (before_retry + Duration::seconds(30)..=after_retry + Duration::seconds(30))
            .contains(&next_attempt_at),
        "the retry deadline is the database instant plus the configured backoff"
    );
    assert_eq!(
        stored_backoff(&mut conn, execution).await,
        Duration::seconds(30),
        "the stored backoff is derived entirely inside the database"
    );
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
            .await
            .expect("early claim runs")
            .is_empty(),
        "the database refuses a execution whose own backoff has not elapsed"
    );

    expire_deadlines(&mut conn, execution).await;
    let settled = claim(&queue, &mut conn).await;
    let before_complete = database_now(&mut conn).await;
    assert_eq!(
        queue
            .complete(
                &mut conn,
                &Completion {
                    lease: settled.lease,
                    result_id: VerificationResultId::new_v7(),
                    verdict: VerificationVerdict::Failed,
                    summary: "drift detected".into(),
                    drift: Some(DRIFT_COUNTS),
                    pr_source_extracted: false
                },
            )
            .await
            .expect("completion answers"),
        Settlement::Applied
    );
    let after_complete = database_now(&mut conn).await;
    let settled_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT settled_at FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("settled instant reads");
    assert!(
        (before_complete..=after_complete).contains(&settled_at),
        "settlement is stamped by the database clock"
    );
    let dispatched_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT created_at FROM wyrd.operator_dispatches WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("dispatch instant reads");
    assert!(
        (before_complete..=after_complete).contains(&dispatched_at),
        "a dispatch created by settlement is stamped by the database clock"
    );

    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("owner activates");
    set_cursor(
        &mut conn,
        binding,
        Some(after_complete + Duration::hours(1)),
    )
    .await;
    assert!(
        schedule_next_due(&queue, &mut conn).await.is_none(),
        "a cursor ahead of the database clock is not due"
    );
    sqlx::query(
        "UPDATE wyrd.verification_bindings SET next_run_at = statement_timestamp() \
          WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("cursor reaches the database clock");
    assert!(
        schedule_next_due(&queue, &mut conn).await.is_none(),
        "a window that has just ended waits out the claim delay"
    );
    let due = database_now(&mut conn).await - SCHEDULE_CLAIM_DELAY;
    set_cursor(&mut conn, binding, Some(due)).await;
    let tick = schedule_next_due(&queue, &mut conn)
        .await
        .expect("a cursor the claim delay behind the database clock is due");
    assert_eq!(tick.due_at, due);
}

/// Settle one failed binding execution of `verifier` on `owner` with two reactions
/// and return the execution.
///
/// # Panics
/// Panics when the execution cannot be enqueued, claimed, or completed.
async fn failed_execution_with_two_dispatches(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    actor: &Principal,
) -> ExecutionId {
    let (owner, _) = declare_service(conn, actor, "svc").await;
    let verifier = register_verifier(conn, actor, "drift", custom_drift()).await;
    let binding = bind(
        conn,
        &owner,
        &verifier,
        vec!["sha256:pager", "sha256:operator"],
    )
    .await;
    let execution = scheduled(queue, conn, binding).await;
    let claimed = claim(queue, conn).await;
    let summary = "x".repeat(2 * MAX_SUMMARY_CHARS);
    queue
        .complete(
            conn,
            &Completion {
                lease: claimed.lease,
                result_id: VerificationResultId::new_v7(),
                verdict: VerificationVerdict::Failed,
                summary: summary.clone(),
                drift: Some(DRIFT_COUNTS),
                pr_source_extracted: false,
            },
        )
        .await
        .expect("failed completion settles");
    execution
}

/// A failed settlement freezes the bounded failure context on each dispatch,
/// built from the settled execution and its exact Cards.
///
/// # Panics
/// Panics when the stored context is missing a field, carries another
/// verdict, or exceeds the summary bound.
#[tokio::test]
async fn failed_settlement_freezes_the_bounded_failure_context() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let execution = failed_execution_with_two_dispatches(&queue, &mut conn, &actor).await;

    let contexts: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT dispatch_id, failure_context FROM wyrd.operator_dispatches WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("contexts read");
    assert_eq!(contexts.len(), 2);
    for (dispatch_id, context) in contexts {
        let context: OperatorFailureContext =
            serde_json::from_value(context).expect("context is the closed shape");
        assert_eq!(context.dispatch_id.as_uuid(), dispatch_id);
        assert_eq!(context.execution_id, execution);
        assert_eq!(context.verdict, VerificationVerdict::Failed);
        assert_eq!(context.verifier_ref, "Verifier/drift@1.0.0");
        assert_eq!(context.subject_ref, "Service/svc@1.0.0");
        assert_eq!(context.summary.chars().count(), MAX_SUMMARY_CHARS);
        assert_eq!(context.drift, Some(DRIFT_COUNTS));
    }
}

/// The largest decimal `Retry-After` a provider can send (`u64::MAX`
/// seconds) settles the retry durably: the delay is bounded by the deadline
/// before PostgreSQL builds the interval, so the dispatch is scheduled exactly
/// at its database-owned deadline with its lease cleared instead of erroring
/// and waiting for lease expiry.
///
/// # Panics
/// Panics when the retry errors, schedules past the deadline, or leaves the
/// dispatch leased.
#[tokio::test]
async fn maximum_retry_after_settles_at_the_deadline() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let executions = VerifierExecutionQueue::default();
    let dispatches = OperatorDispatchQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    failed_execution_with_two_dispatches(&executions, &mut conn, &actor).await;
    let claimed = dispatches
        .claim(&mut conn)
        .await
        .expect("claim runs")
        .expect("a dispatch is due");

    let RetryOutcome::Scheduled(at) = dispatches
        .retry(
            &mut conn,
            claimed.lease,
            &engine_error(),
            std::time::Duration::from_secs(u64::MAX),
        )
        .await
        .expect("the maximum Retry-After settles without an interval error")
    else {
        panic!("a first failure within budget schedules a retry");
    };
    let (status, created, lease): (String, DateTime<Utc>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT status, created_at, lease_expires_at
               FROM wyrd.operator_dispatches WHERE dispatch_id = $1",
    )
    .bind(claimed.lease.dispatch_id.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("dispatch reads");
    assert_eq!(status, "retrying");
    assert_eq!(
        at - created,
        Duration::minutes(5),
        "clipped to the deadline"
    );
    assert!(lease.is_none(), "settlement clears the lease");
}

/// One pinned snapshot of `group` for `binding` whose one `turns` list
/// holds `executions` with their selected results.
///
/// # Panics
/// Never in practice: the literals match the slot, group, and source grammars.
fn pinned(
    binding: BindingId,
    group: &str,
    executions: &[(ExecutionId, Option<VerificationResultId>)],
) -> PinnedGroup {
    let slot = SlotName::new("turns").expect("valid slot name");
    PinnedGroup::new(
        binding,
        GroupId::new(group).expect("valid group id"),
        BTreeMap::from([(
            slot,
            GroupSelection {
                reference: source_text(),
                executions: executions.to_vec(),
            },
        )]),
    )
    .expect("snapshot pins")
}

/// The authored source declaration every test group slot reads.
///
/// # Panics
/// Never in practice: the literal matches the source grammar.
fn source_text() -> SourceText {
    serde_json::from_value(json!("verifiers.turn.requirements.promise.outcome"))
        .expect("source text decodes")
}

/// A verification's target reads both Cards, the Verifier's readiness, and
/// the SYSTEM principal in one statement, only within the bound tenant, and
/// refuses a connection already bound to another tenant.
///
/// # Panics
/// Panics when the read misses a Card, the readiness, or the principal, sees
/// another tenant's rows, or rebinds a connection bound to another tenant.
#[tokio::test]
async fn a_verification_target_reads_its_tenant_in_one_statement() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let mut setup = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let system = provision_system_principal(&mut setup, Attribution::unresolved())
        .await
        .expect("the tenant SYSTEM principal provisions");
    let (owner, _) = declare_service(&mut setup, &actor, "svc").await;
    let verifier = register_verifier(&mut setup, &actor, "assert", drift("psi")).await;
    setup.commit().await.expect("setup commits");

    let mut conn = fixture
        .wyrd_postgres()
        .conn()
        .await
        .expect("plain connection");
    let target = VerificationTargets::new(&mut conn, tenant)
        .read(&verifier, &owner)
        .await
        .expect("target reads");
    assert_eq!(target.readiness, VerifierReadiness::Ready);
    assert_eq!(target.refusal(), None);
    assert_eq!(
        target.verifier.map(|row| row.card_uid),
        Some(verifier.as_uuid())
    );
    assert_eq!(
        target.subject.map(|row| row.card_uid),
        Some(owner.as_uuid())
    );
    assert_eq!(target.system_principal, Some(system));

    let itself = VerificationTargets::new(&mut conn, tenant)
        .read(&verifier, &verifier)
        .await
        .expect("a self-target reads");
    assert!(itself.verifier.is_some() && itself.subject.is_some());

    let other = fixture
        .seed_additional_tenant(&format!("target-{}", Uuid::now_v7()))
        .await
        .expect("second tenant seeds");
    let foreign = VerificationTargets::new(&mut conn, other)
        .read(&verifier, &owner)
        .await
        .expect("another tenant reads");
    assert!(foreign.verifier.is_none() && foreign.subject.is_none());
    assert_eq!(
        foreign.refusal(),
        Some(EnqueueRefusal::NotReady(
            VerifierReadiness::VerifierUnavailable
        ))
    );

    let mut bound = fixture
        .tenant_conn()
        .await
        .expect("bound transaction opens");
    let refused = VerificationTargets::new(bound.transaction(), other)
        .read(&verifier, &owner)
        .await;
    assert!(
        refused.is_err(),
        "a connection bound to another tenant is refused"
    );
}

/// One claim statement takes up to its limit of runnable executions, each
/// under its own lease token, and never more than are runnable.
///
/// # Panics
/// Panics when a claim takes more than its limit, repeats an execution or a
/// lease token, or leaves a runnable execution unclaimed.
#[tokio::test]
async fn a_claim_takes_up_to_its_limit_in_one_statement() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let mut submitted_ids = BTreeSet::new();
    for _ in 0..3 {
        let sub = submission(authority(&actor), request(&verifier, &owner), None);
        submitted_ids.insert(submitted(&queue, &mut conn, &sub).await);
    }

    let first = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 2)
        .await
        .expect("claim runs");
    let rest = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 5)
        .await
        .expect("claim runs");
    let drained = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 5)
        .await
        .expect("claim runs");

    assert_eq!((first.len(), rest.len()), (2, 1));
    assert!(drained.is_empty(), "nothing is left to claim");
    let leases: Vec<_> = first.iter().chain(&rest).map(|c| c.lease).collect();
    let claimed_ids: BTreeSet<_> = leases.iter().map(|l| l.execution_id).collect();
    assert_eq!(
        claimed_ids, submitted_ids,
        "every execution is claimed once"
    );
    for (i, lease) in leases.iter().enumerate() {
        assert!(
            leases[i + 1..]
                .iter()
                .all(|other| other.token != lease.token),
            "each claim carries its own lease token"
        );
    }
}

/// One batch decides its submissions in order against each other, not only
/// against committed rows: a later submission reusing an earlier one's key
/// for a different request conflicts with it, and a repeated execution ID
/// replays, though neither earlier row was written when they were decided.
///
/// # Panics
/// Panics when an outcome, stored status, or row count differs.
#[tokio::test]
async fn a_batch_decides_its_submissions_against_each_other() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let mut changed = request(&verifier, &owner);
    changed.run_id = Some(RunId::from_string("app-run-batch".to_owned()));
    let keyed = submission(authority(&actor), request(&verifier, &owner), Some("k"));
    let conflicting = submission(authority(&actor), changed, Some("k"));
    let unkeyed = submission(authority(&actor), request(&verifier, &owner), None);

    let outcomes = queue
        .accept_submissions(
            &mut conn,
            &[
                keyed.clone(),
                conflicting.clone(),
                unkeyed.clone(),
                unkeyed.clone(),
            ],
            &HashMap::new(),
        )
        .await
        .expect("batch accepts")
        .outcome;

    assert_eq!(
        outcomes,
        vec![
            SubmissionOutcome::Accepted,
            SubmissionOutcome::Conflict {
                original: keyed.execution_id
            },
            SubmissionOutcome::Accepted,
            SubmissionOutcome::Replayed(unkeyed.execution_id),
        ]
    );
    for pending in [keyed.execution_id, unkeyed.execution_id] {
        assert_eq!(
            status(&queue, &mut conn, pending).await.state.status,
            VerificationExecutionStatus::Pending
        );
    }
    assert_eq!(
        execution_count(&mut conn).await,
        2,
        "a conflict has no execution"
    );
}

/// Claim and decide the next due binding, owned by `owner`, into a
/// scheduled candidate the way the server scheduler does, writing nothing.
///
/// # Panics
/// Panics when nothing is due or the tick settles without a candidate.
pub(super) async fn scheduled_candidate(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    owner: PrincipalId,
) -> ScheduledAdmission {
    let due = queue
        .claim_due(conn, &[])
        .await
        .expect("due binding claims")
        .expect("the binding is due");
    let authority = background(conn, owner).await;
    match queue
        .settle_due(conn, due, Ok(authority))
        .await
        .expect("due binding settles")
    {
        DueSettlement::Candidate(mut admission) => {
            admission.job.input = Some(acknowledged());
            *admission
        }
        DueSettlement::Settled(tick) => panic!("expected a candidate, got {tick:?}"),
    }
}

/// Count `binding`'s pending group rows.
///
/// # Panics
/// Panics when the count cannot be read.
async fn pending_groups(conn: &mut TenantConn<'_>, binding: BindingId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_group_pending WHERE binding_id = $1")
        .bind(binding.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("pending groups count")
}

/// Register a source and a group Verifier and project `owner`'s one
/// `group_end` binding over that source and with `reactions`, replacing its
/// other bindings;
/// returns the binding and the source activity that schedules its group
/// `order-1`.
///
/// # Panics
/// Panics when registration or projection fails.
async fn group_end(
    conn: &mut TenantConn<'_>,
    actor: &Principal,
    owner: &CardUid,
    reactions: &[&str],
) -> (BindingId, GroupActivity) {
    let source = register_verifier(conn, actor, "turn", custom_drift()).await;
    let judge = register_verifier(conn, actor, "conversation", custom_drift()).await;
    let bindings = project_bindings(
        conn,
        owner,
        &CardKind::Service,
        &[NewBinding {
            subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
            card_uid: owner.clone(),
            verifier_card_uid: judge,
            trigger_digest: "sha256:trigger".to_owned(),
            reactions: reactions.iter().map(|&digest| digest.to_owned()).collect(),
            activation: BindingActivation::GroupEnd(GroupEndSettings {
                after: TriggerDuration::parse("1h").expect("valid duration"),
                sources: BTreeMap::from([(
                    SlotName::new("turns").expect("valid slot name"),
                    GroupSource {
                        reference: source_text(),
                        subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                        card_uid: owner.clone(),
                        verifier_card_uid: source.clone(),
                    },
                )]),
                order_by: None,
            }),
        }],
    )
    .await
    .expect("group binding projects");
    let activity = GroupActivity {
        owner_card_uid: owner.clone(),
        card_uid: owner.clone(),
        verifier_card_uid: source,
        group_id: GroupId::new("order-1").expect("valid group id"),
    };
    (bindings[0], activity)
}

/// Admission is confined to the candidate's own tenant and identity. Another
/// tenant's connection sees none of this tenant's due bindings or pending
/// groups, and admitting this tenant's scheduled or group candidate there
/// creates nothing, moves no cursor, and consumes no pending row: the
/// binding is not found under that tenant's row security. In its own tenant
/// each candidate is admitted under exactly the execution ID its input
/// record was staged with.
///
/// # Panics
/// Panics when another tenant observes, admits, or mutates this tenant's
/// scheduling state, or a candidate is admitted under another identity.
#[tokio::test]
async fn queued_admission_preserves_tenant_and_input_identity() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let other = fixture
        .seed_additional_tenant("verifier-executions-admission")
        .await
        .expect("second tenant seeds");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut setup = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    provision_system_principal(&mut setup, Attribution::unresolved())
        .await
        .expect("the tenant SYSTEM principal provisions");
    let (owner, principal) = declare_service(&mut setup, &actor, "svc").await;
    let verifier = register_verifier(&mut setup, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut setup, &owner, &verifier, Vec::new()).await;
    let (grouper, member) = declare_service(&mut setup, &actor, "grouper").await;
    let (group_binding, activity) = group_end(&mut setup, &actor, &grouper, &[]).await;
    record_machine_authentication(&mut setup, principal, &owner)
        .await
        .expect("owner activates");
    record_machine_authentication(&mut setup, member, &grouper)
        .await
        .expect("group owner activates");
    let due = database_now(&mut setup).await - SCHEDULE_CLAIM_DELAY;
    set_cursor(&mut setup, binding, Some(due)).await;
    queue
        .record_group_activity(&mut setup, std::slice::from_ref(&activity))
        .await
        .expect("activity records");
    sqlx::query(
        "UPDATE wyrd.verification_group_pending
            SET due_at = statement_timestamp() - INTERVAL '1 second'",
    )
    .execute(&mut **setup.transaction())
    .await
    .expect("the group comes due");
    setup.commit().await.expect("setup commits");

    let mut foreign = fixture
        .tenant_conn_for(other)
        .await
        .expect("tenant B opens");
    assert!(
        queue
            .claim_due(&mut foreign, &[])
            .await
            .expect("due bindings read")
            .is_none(),
        "another tenant's due binding is invisible"
    );
    assert!(
        queue
            .claim_due_group(&mut foreign, &[])
            .await
            .expect("due groups read")
            .is_none(),
        "another tenant's pending group is invisible"
    );
    drop(foreign);

    let mut conn = fixture.tenant_conn().await.expect("poller opens");
    let scheduled = scheduled_candidate(&queue, &mut conn, principal).await;
    let pending = queue
        .claim_due_group(&mut conn, &[])
        .await
        .expect("due groups read")
        .expect("the group is due");
    let authority = background(&mut conn, member).await;
    let Prepared::Candidate(mut grouped) = queue
        .prepare_group(
            &mut conn,
            group_binding,
            &pinned(group_binding, "order-1", &[(ExecutionId::new_v7(), None)]),
            &authority,
            Some(pending.generation),
        )
        .await
        .expect("group prepares")
    else {
        panic!("the group calls for a run");
    };
    grouped.job.input = Some(acknowledged());
    conn.rollback().await.expect("poller rolls back");

    let mut foreign = fixture
        .tenant_conn_for(other)
        .await
        .expect("tenant B opens");
    assert_eq!(
        admit(&queue, &mut foreign, &scheduled).await,
        EnqueueOutcome::Refused(EnqueueRefusal::BindingNotFound)
    );
    assert_eq!(
        admit_group(&queue, &mut foreign, &grouped).await,
        EnqueueOutcome::Refused(EnqueueRefusal::BindingNotFound)
    );
    assert_eq!(execution_count(&mut foreign).await, 0);
    foreign.commit().await.expect("tenant B commits");

    let mut conn = fixture.tenant_conn().await.expect("writer opens");
    assert_eq!(execution_count(&mut conn).await, 0);
    assert_eq!(
        cursor(&mut conn, binding).await,
        Some(due),
        "another tenant moves no cursor"
    );
    assert_eq!(
        pending_groups(&mut conn, group_binding).await,
        1,
        "another tenant consumes no pending group"
    );
    assert_eq!(
        admit(&queue, &mut conn, &scheduled).await,
        EnqueueOutcome::Enqueued(scheduled.job.execution_id)
    );
    assert_eq!(
        admit_group(&queue, &mut conn, &grouped).await,
        EnqueueOutcome::Enqueued(grouped.job.execution_id)
    );
    assert_eq!(pending_groups(&mut conn, group_binding).await, 0);
    conn.commit().await.expect("writer commits");
}

/// Register one active Repository Card owning `count` `pull_request`
/// bindings of one ready Verifier; return the Repository and its bindings.
///
/// # Panics
/// Panics when a Card or binding write fails.
pub(super) async fn repository_with_bindings(
    conn: &mut TenantConn<'_>,
    actor: &Principal,
    count: usize,
) -> (CardUid, Vec<BindingId>) {
    let repository = insert_card(conn, actor, &service_card("acme-api")).await;
    sqlx::query("UPDATE wyrd.cards SET kind = 'Repository', status = 'active' WHERE card_uid = $1")
        .bind(repository.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("repository card rewrites");
    let mut bindings = Vec::new();
    for index in 0..count {
        let verifier =
            register_verifier(conn, actor, &format!("review-{index}"), custom_drift()).await;
        bindings.extend(
            project_bindings(
                conn,
                &repository,
                &CardKind::Repository,
                &[NewBinding {
                    subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                    card_uid: repository.clone(),
                    verifier_card_uid: verifier,
                    trigger_digest: "sha256:pull-request".to_owned(),
                    reactions: Vec::new(),
                    activation: BindingActivation::PullRequest,
                }],
            )
            .await
            .expect("binding projects"),
        );
    }
    (repository, bindings)
}

/// The pins of PR 7 of repository 42 at head `head`.
///
/// # Panics
/// Panics when the fixed repository id is rejected.
pub(super) fn pins(head: &str) -> PullRequestPins {
    PullRequestPins {
        source: PullRequestActivation {
            host: "github.com".to_owned(),
            repository_id: RepositoryId::new("42").expect("valid repository id"),
            number: 7,
            base: PullRequestRef {
                ref_name: "main".to_owned(),
                sha: "b".repeat(40),
            },
            head: PullRequestRef {
                ref_name: "feature".to_owned(),
                sha: head.repeat(40),
            },
            head_repository_id: Some(RepositoryId::new("42").expect("valid repository id")),
        },
        delivery_id: Some(Uuid::now_v7().to_string()),
        request_key: None,
        generation: Uuid::now_v7(),
        cause: PullRequestCause::Synchronize,
        title: "Add a feature".to_owned(),
        full_name: "acme/app".to_owned(),
    }
}

/// The key of every PR these tests admit.
pub(super) fn pr_key(repository: &RepositoryId) -> PullRequestKey<'_> {
    PullRequestKey {
        host: "github.com",
        repository_id: repository,
        number: 7,
    }
}

/// The error a principal revocation or admission fence records.
fn revoked() -> VerificationError {
    VerificationError {
        code: "principal_revoked".to_owned(),
        message: "the principal the execution acts for was revoked".to_owned(),
    }
}

/// What a cancellation of `executions` must return: each execution with the
/// Verifier and attribution its stored row holds, in execution order.
///
/// # Panics
/// Panics when an execution's status cannot be read or does not exist.
async fn stored_cancellations(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    executions: &[ExecutionId],
) -> Vec<CancelledExecution> {
    let mut expected = Vec::new();
    for execution in executions {
        let stored = status(queue, conn, *execution).await;
        expected.push(CancelledExecution {
            execution_id: *execution,
            verifier_card_uid: stored.verifier_card_uid,
            card_uid: stored.card_uid,
            attribution: stored.attribution,
            error: stored.state.error,
        });
    }
    expected.sort_by_key(|cancelled| cancelled.execution_id);
    expected
}

/// Every binding admitted under `owner`'s background authority.
///
/// # Panics
/// Panics when the tenant's SYSTEM principal cannot be provisioned.
pub(super) async fn pr_targets(
    conn: &mut TenantConn<'_>,
    owner: PrincipalId,
    bindings: &[BindingId],
) -> Vec<PullRequestTarget> {
    let authority = background(conn, owner).await;
    bindings
        .iter()
        .map(|binding| PullRequestTarget {
            binding_id: *binding,
            authority: Ok(authority.clone()),
        })
        .collect()
}

/// A reserved generation is frozen but unclaimable until its handoff
/// activates it; activation is idempotent and a replay completes a partial
/// fanout; a new source cancels the queued
/// and the running executions of the old one, fencing the running worker,
/// and keeps their pins; an observation older than the newest generation is
/// obsolete.
///
/// # Panics
/// Panics when a reservation, activation, claim or supersession differs.
async fn generations_supersede(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (repository, bindings) = repository_with_bindings(&mut conn, &actor, 2).await;
    assert_eq!(
        queue
            .pull_request_bindings(&mut conn, &repository)
            .await
            .expect("bindings read")
            .iter()
            .map(|binding| binding.binding_id)
            .collect::<Vec<_>>(),
        bindings
    );
    let repository_id = RepositoryId::new("42").expect("valid repository id");
    let first = pins("a");
    let t1 = database_now(&mut conn).await;
    let history = queue
        .lock_pull_request(&mut conn, pr_key(&repository_id))
        .await
        .expect("PR locks");
    assert_eq!(history, PullRequestHistory::default());
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let (a, superseded) = queue
        .reserve_pull_request(&mut conn, &first, t1, &targets)
        .await
        .expect("generation reserves")
        .outcome;
    assert_eq!((a.len(), superseded.len()), (2, 0));
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
            .await
            .expect("claim runs")
            .is_empty(),
        "a reserved generation is not claimable"
    );
    let state = status(&queue, &mut conn, a[0]).await.state;
    assert_eq!(state.status, VerificationExecutionStatus::Pending);
    assert_eq!(state.pull_request.as_ref(), Some(&first.source));

    let history = queue
        .lock_pull_request(&mut conn, pr_key(&repository_id))
        .await
        .expect("PR locks");
    let current = history.current.clone().expect("a current generation");
    assert!(current.reviews(&first.source) && !current.deactivated);
    assert_eq!(current.pins, first, "the generation keeps what admitted it");
    sqlx::query("UPDATE wyrd.cards SET name = 'edited' WHERE card_uid = $1")
        .bind(repository.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("the Repository Card is edited");
    let frozen = queue
        .lock_pull_request(&mut conn, pr_key(&repository_id))
        .await
        .expect("PR locks")
        .current
        .expect("a current generation");
    assert_eq!(
        (
            frozen.repository.kind,
            frozen.repository.name.as_str(),
            frozen.repository.uid.as_ref()
        ),
        (CardKind::Repository, "acme-api", Some(&repository)),
        "the Repository ref is frozen at admission"
    );
    assert_eq!(
        frozen
            .executions
            .iter()
            .map(|execution| execution.verifier.name.as_str())
            .collect::<Vec<_>>(),
        ["review-0", "review-1"],
        "each member keeps its Verifier ref"
    );
    assert!(
        current
            .executions
            .iter()
            .all(|execution| execution.reserved)
    );
    assert!(history.obsolete(t1), "the same observation is not newer");

    assert_eq!(
        queue
            .activate_pull_requests(&mut conn, &handoff(&a[..1]))
            .await
            .expect("activates"),
        a[..1],
        "a partial handoff activates only what reached the queue"
    );
    assert_eq!(
        queue
            .activate_pull_requests(&mut conn, &handoff(&a))
            .await
            .expect("replay activates"),
        a[1..],
        "a replay completes the fanout without activating a binding twice"
    );
    assert!(
        queue
            .activate_pull_requests(&mut conn, &handoff(&a))
            .await
            .expect("replay activates")
            .is_empty(),
        "a replayed handoff activates nothing"
    );
    let running = claim(&queue, &mut conn).await;
    assert_eq!(running.input, ExecutionInput::PullRequest);
    assert_eq!(running.origin, ExecutionOrigin::PullRequest);

    let second = pins("c");
    let t2 = database_now(&mut conn).await;
    let (b, superseded) = queue
        .reserve_pull_request(&mut conn, &second, t2, &targets)
        .await
        .expect("new generation reserves")
        .outcome;
    assert_eq!(b.len(), 2);
    let mut superseded = superseded;
    superseded.sort_by_key(|cancelled| cancelled.execution_id);
    assert_eq!(
        superseded,
        stored_cancellations(&queue, &mut conn, &a).await,
        "supersession returns each cancelled execution's Verifier and attribution"
    );
    for execution in &a {
        let state = status(&queue, &mut conn, *execution).await.state;
        assert_eq!(state.status, VerificationExecutionStatus::Cancelled);
        assert_eq!(
            state.error.map(|error| error.code).as_deref(),
            Some("pull_request_superseded")
        );
        assert_eq!(
            state.pull_request.as_ref(),
            Some(&first.source),
            "pins are kept"
        );
    }
    assert_eq!(
        queue
            .terminate(
                &mut conn,
                running.lease,
                TerminalStatus::Errored,
                &engine_error()
            )
            .await
            .expect("settlement runs"),
        Settlement::StaleLease,
        "the superseded worker is fenced"
    );
    let history = queue
        .lock_pull_request(&mut conn, pr_key(&repository_id))
        .await
        .expect("PR locks");
    assert!(
        history.obsolete(t1),
        "an observation older than B is obsolete"
    );
    assert!(history.current.expect("current").reviews(&second.source));
}

/// [`generations_supersede`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_generations_reserve_activate_and_supersede() {
    generations_supersede(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`generations_supersede`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_generations_reserve_activate_and_supersede_after_retirement() {
    generations_supersede(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// A PR generation reserved for a Repository owner revoked after its
/// authority was resolved is cancelled by the admission's principal fence,
/// and the reservation returns each cancelled execution with its Verifier and
/// attribution.
///
/// # Panics
/// Panics when the reservation fails, its execution stays runnable, or the
/// returned cancellation differs.
#[tokio::test]
async fn pull_request_reservation_of_a_revoked_owner_is_cancelled() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("owner activates");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 1).await;
    let targets = pr_targets(&mut conn, principal, &bindings).await;
    assert_eq!(revoke(&queue, &mut conn, principal).await, []);

    let repository_id = RepositoryId::new("42").expect("valid repository id");
    queue
        .lock_pull_request(&mut conn, pr_key(&repository_id))
        .await
        .expect("PR locks");
    let observed = database_now(&mut conn).await;
    let Admitted {
        outcome: (reserved, superseded),
        cancelled,
    } = queue
        .reserve_pull_request(&mut conn, &pins("a"), observed, &targets)
        .await
        .expect("generation reserves");
    assert_eq!((reserved.len(), superseded.len()), (1, 0));
    assert_revoked(&queue, &mut conn, reserved[0]).await;
    assert_eq!(
        cancelled,
        stored_cancellations(&queue, &mut conn, &reserved).await,
        "the reservation returns what its fence cancelled"
    );
}

/// Closing a PR cancels its unfinished executions with the close code and
/// deactivates its generation, keeping settled history; access loss does
/// the same for the repository's PRs, and a reservation it cancels is never
/// activated; a binding refused at admission settles errored with its pins
/// and runs nothing.
///
/// # Panics
/// Panics when a cancellation, deactivation, activation or refusal differs.
async fn ends_settle_durably(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 2).await;
    let repository_id = RepositoryId::new("42").expect("valid repository id");
    let mut targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let refusal = VerificationError {
        code: "WYRD_PERMISSION_403_DENIED_RBAC".to_owned(),
        message: "the Repository owner may not run this Verifier".to_owned(),
    };
    targets[1].authority = Err((Attribution::direct(actor.id), refusal.clone()));
    let observed = database_now(&mut conn).await;
    let (executions, _) = queue
        .reserve_pull_request(&mut conn, &pins("a"), observed, &targets)
        .await
        .expect("generation reserves")
        .outcome;
    let refused = status(&queue, &mut conn, executions[1]).await.state;
    assert_eq!(refused.status, VerificationExecutionStatus::Errored);
    assert_eq!(refused.error, Some(refusal));
    assert!(refused.pull_request.is_some());

    let closed_at = database_now(&mut conn).await;
    let cancelled = queue
        .deactivate_pull_request(
            &mut conn,
            pr_key(&repository_id),
            closed_at,
            PullRequestEnd::Closed,
        )
        .await
        .expect("PR deactivates");
    assert_eq!(
        cancelled,
        stored_cancellations(&queue, &mut conn, &executions[..1]).await,
        "closing returns the cancelled execution's Verifier and attribution"
    );
    let state = status(&queue, &mut conn, executions[0]).await.state;
    assert_eq!(
        state.error.map(|error| error.code).as_deref(),
        Some("pull_request_closed")
    );
    assert_eq!(
        status(&queue, &mut conn, executions[1]).await.state.status,
        VerificationExecutionStatus::Errored,
        "settled history keeps its status"
    );
    let history = queue
        .lock_pull_request(&mut conn, pr_key(&repository_id))
        .await
        .expect("PR locks");
    assert!(history.current.expect("current").deactivated);
    assert_eq!(history.latest_at, Some(closed_at));

    let reopened = database_now(&mut conn).await;
    let (reopened_executions, _) = queue
        .reserve_pull_request(&mut conn, &pins("a"), reopened, &targets[..1])
        .await
        .expect("reopened generation reserves")
        .outcome;
    queue
        .activate_pull_requests(&mut conn, &handoff(&reopened_executions))
        .await
        .expect("activates");
    assert_eq!(
        queue
            .cancel_pull_request_repositories(&mut conn, "github.com", Some(&["9".to_owned()]))
            .await
            .expect("other repository cancels"),
        Vec::new(),
        "another repository's loss cancels nothing here"
    );
    queue
        .cancel_pull_request_repositories(&mut conn, "github.com", Some(&["42".to_owned()]))
        .await
        .expect("repository cancels");
    let state = status(&queue, &mut conn, reopened_executions[0])
        .await
        .state;
    assert_eq!(state.status, VerificationExecutionStatus::Cancelled);
    assert_eq!(
        state.error.map(|error| error.code).as_deref(),
        Some("repository_access_lost")
    );

    let reserved_at = database_now(&mut conn).await;
    let (reserved, _) = queue
        .reserve_pull_request(&mut conn, &pins("d"), reserved_at, &targets[..1])
        .await
        .expect("a generation reserves")
        .outcome;
    queue
        .cancel_pull_request_repositories(&mut conn, "github.com", Some(&["42".to_owned()]))
        .await
        .expect("repository cancels");
    assert!(
        queue
            .activate_pull_requests(&mut conn, &handoff(&reserved))
            .await
            .expect("activation runs")
            .is_empty(),
        "a reservation cancelled by access loss is never activated"
    );
}

/// [`ends_settle_durably`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_ends_access_loss_and_refusals_settle_durably() {
    ends_settle_durably(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`ends_settle_durably`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_ends_access_loss_and_refusals_settle_durably_after_retirement() {
    ends_settle_durably(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// Reserve and activate a generation of the test PR at `head` for
/// `targets`, claim each execution, and return the claims in binding order.
///
/// # Panics
/// Panics when the generation cannot be reserved, activated or claimed.
async fn running_generation(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    head: &str,
    targets: &[PullRequestTarget],
) -> Vec<ClaimedExecution> {
    let observed = database_now(conn).await;
    let (reserved, _) = queue
        .reserve_pull_request(conn, &pins(head), observed, targets)
        .await
        .expect("generation reserves")
        .outcome;
    queue
        .activate_pull_requests(conn, &handoff(&reserved))
        .await
        .expect("generation activates");
    let mut claims = Vec::new();
    for _ in &reserved {
        claims.push(claim(queue, conn).await);
    }
    claims.sort_by_key(|claim| {
        reserved
            .iter()
            .position(|id| *id == claim.lease.execution_id)
    });
    claims
}

/// The completion of `claimed` with `verdict`, recording whether its pull
/// request source was `extracted`.
fn completion(
    claimed: &ClaimedExecution,
    verdict: VerificationVerdict,
    extracted: bool,
) -> Completion {
    Completion {
        lease: claimed.lease,
        result_id: VerificationResultId::new_v7(),
        verdict,
        summary: "verification".to_owned(),
        drift: None,
        pr_source_extracted: extracted,
    }
}

/// Whether reviews are kept by their members, not by their jobs' rows.
///
/// # Panics
/// Panics when the read fails.
async fn members_kept(conn: &mut TenantConn<'_>) -> bool {
    sqlx::query_scalar("SELECT to_regclass('wyrd.verification_pr_members') IS NOT NULL")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the schema reads")
}

/// Whether `execution`'s source is recorded as extracted.
///
/// # Panics
/// Panics when the read fails or `execution` has no row visible to `conn`.
async fn source_extracted(conn: &mut TenantConn<'_>, execution: ExecutionId) -> bool {
    let read = if members_kept(conn).await {
        "SELECT source_extracted FROM wyrd.verification_pr_members WHERE execution_id = $1"
    } else {
        "SELECT pr_source_extracted FROM wyrd.verification_queue WHERE execution_id = $1"
    };
    sqlx::query_scalar(read)
        .bind(execution.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("execution reads")
}

/// A PR execution's baseline is the latest completed execution of the same
/// PR under the exact same Verifier that extracted its source: with none it
/// is the first review, and
/// when only another version of the Verifier completed, the policy changed.
/// Work that never completed is never a baseline, and a later generation
/// reviews against the newest completed one, not the one it superseded.
///
/// Where members keep the reviews, every settled job is removed before it is
/// compared with, and an older review under the exact Verifier is preferred to
/// a newer one under another version.
///
/// # Panics
/// Panics when a selected baseline differs.
async fn baseline_keeps_the_policy(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 1).await;
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let complete = async |conn: &mut TenantConn<'_>, claimed: &ClaimedExecution| {
        queue
            .complete(
                conn,
                &completion(claimed, VerificationVerdict::Passed, true),
            )
            .await
            .expect("execution settles");
    };

    let p = running_generation(&queue, &mut conn, "a", &targets)
        .await
        .remove(0);
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, p.lease.execution_id)
            .await
            .expect("baseline reads"),
        PullRequestBaseline::FirstReview
    );
    complete(&mut conn, &p).await;
    let members = members_kept(&mut conn).await;

    let a = running_generation(&queue, &mut conn, "c", &targets)
        .await
        .remove(0);
    let b = running_generation(&queue, &mut conn, "d", &targets)
        .await
        .remove(0);
    if members {
        assert_eq!(reviews::remove_settled(&mut conn).await, 2, "P and A end");
    }
    let previous = PullRequestBaseline::Previous {
        execution_id: p.lease.execution_id,
        head: "a".repeat(40),
    };
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, b.lease.execution_id)
            .await
            .expect("baseline reads"),
        previous,
        "B, admitted while A ran, reviews from P"
    );
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, a.lease.execution_id)
            .await
            .expect("baseline reads"),
        previous
    );

    let mut next = service_card("review-0");
    next.metadata.version = Some("2.0.0".parse().expect("version"));
    let other_version = insert_card(&mut conn, &actor, &next).await;
    sqlx::query("UPDATE wyrd.cards SET kind = 'Verifier', status = 'active' WHERE card_uid = $1")
        .bind(other_version.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("another version of the Verifier registers");
    if members {
        sqlx::query(
            "UPDATE wyrd.verification_pr_members
                SET review = jsonb_set(review, '{verifier,uid}', to_jsonb($1::uuid)),
                    source_extracted = true
              WHERE execution_id = $2",
        )
        .bind(other_version.as_uuid())
        .bind(a.lease.execution_id.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("A extracted under another version of the Verifier");
        assert_eq!(
            queue
                .pull_request_baseline(&mut conn, b.lease.execution_id)
                .await
                .expect("baseline reads"),
            previous,
            "the exact version is preferred to a newer review"
        );
        sqlx::query("UPDATE wyrd.verification_pr_members SET source_extracted = false WHERE execution_id = $1")
            .bind(a.lease.execution_id.as_uuid())
            .execute(&mut **conn.transaction())
            .await
            .expect("A extracted nothing");
    }
    sqlx::query(if members {
        "UPDATE wyrd.verification_pr_members
            SET review = jsonb_set(review, '{verifier,uid}', to_jsonb($1::uuid))
          WHERE execution_id = $2"
    } else {
        "UPDATE wyrd.verification_queue SET verifier_card_uid = $1 WHERE execution_id = $2"
    })
    .bind(other_version.as_uuid())
    .bind(p.lease.execution_id.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("P ran another version of the Verifier");
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, b.lease.execution_id)
            .await
            .expect("baseline reads"),
        PullRequestBaseline::PolicyChanged
    );

    sqlx::query(if members {
        "UPDATE wyrd.verification_pr_members SET source_extracted = false WHERE execution_id = $1"
    } else {
        "UPDATE wyrd.verification_queue SET pr_source_extracted = false WHERE execution_id = $1"
    })
    .bind(p.lease.execution_id.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("P extracted nothing");
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, b.lease.execution_id)
            .await
            .expect("baseline reads"),
        PullRequestBaseline::FirstReview,
        "an unextracted review under another version is no policy change"
    );
}

/// [`baseline_keeps_the_policy`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_baseline_is_the_latest_extracted_review_under_the_same_policy() {
    baseline_keeps_the_policy(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`baseline_keeps_the_policy`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_baseline_is_the_latest_extracted_review_under_the_same_policy_after_retirement()
 {
    baseline_keeps_the_policy(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// Another tenant's extracted review is never a baseline: tenant B reviews
/// the same pull request of the same repository id under a Verifier of the
/// same name after tenant A completed one, and starts from a first review.
///
/// # Panics
/// Panics when tenant B's baseline sees tenant A's history.
#[tokio::test]
async fn pull_request_baseline_is_tenant_isolated() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let other = fixture
        .seed_additional_tenant("pull-request-baseline-other")
        .await
        .expect("second tenant seeds");
    let queue = VerifierExecutionQueue::default();
    let tenant_a = actor(fixture.data_tenant_id());
    let mut conn = fixture.tenant_conn().await.expect("tenant A connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &tenant_a, 1).await;
    let targets = pr_targets(&mut conn, tenant_a.id, &bindings).await;
    let reviewed = running_generation(&queue, &mut conn, "a", &targets)
        .await
        .remove(0);
    queue
        .complete(
            &mut conn,
            &completion(&reviewed, VerificationVerdict::Passed, true),
        )
        .await
        .expect("tenant A's extracted review completes");
    conn.commit().await.expect("tenant A commits");

    let tenant_b = actor(other);
    let mut foreign = fixture
        .tenant_conn_for(other)
        .await
        .expect("tenant B connection");
    let (_, bindings) = repository_with_bindings(&mut foreign, &tenant_b, 1).await;
    let targets = pr_targets(&mut foreign, tenant_b.id, &bindings).await;
    let next = running_generation(&queue, &mut foreign, "c", &targets)
        .await
        .remove(0);
    assert_eq!(
        queue
            .pull_request_baseline(&mut foreign, next.lease.execution_id)
            .await
            .expect("baseline reads"),
        PullRequestBaseline::FirstReview,
        "tenant A's review is invisible to tenant B"
    );
}

/// A completed review whose extraction failed is never a baseline, while a
/// failed or inconclusive judgment after a successful extraction is: the
/// baseline follows the extracted source, not the verdict.
///
/// # Panics
/// Panics when a selected baseline differs.
async fn baseline_follows_the_source(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 1).await;
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let reviewed = running_generation(&queue, &mut conn, "a", &targets)
        .await
        .remove(0);
    queue
        .complete(
            &mut conn,
            &completion(&reviewed, VerificationVerdict::Passed, true),
        )
        .await
        .expect("the extracted review completes");
    let unreadable = running_generation(&queue, &mut conn, "c", &targets)
        .await
        .remove(0);
    queue
        .complete(
            &mut conn,
            &completion(&unreadable, VerificationVerdict::Inconclusive, false),
        )
        .await
        .expect("the review whose extraction failed completes");
    let members = members_kept(&mut conn).await;
    if members {
        assert_eq!(reviews::remove_settled(&mut conn).await, 2);
    }

    let next = running_generation(&queue, &mut conn, "d", &targets)
        .await
        .remove(0);
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, next.lease.execution_id)
            .await
            .expect("baseline reads"),
        PullRequestBaseline::Previous {
            execution_id: reviewed.lease.execution_id,
            head: "a".repeat(40),
        },
        "the review that could not read its source is skipped"
    );

    queue
        .complete(
            &mut conn,
            &completion(&next, VerificationVerdict::Inconclusive, true),
        )
        .await
        .expect("the extracted but inconclusive review completes");
    if members {
        assert_eq!(reviews::remove_settled(&mut conn).await, 1);
    }
    let last = running_generation(&queue, &mut conn, "e", &targets)
        .await
        .remove(0);
    assert_eq!(
        queue
            .pull_request_baseline(&mut conn, last.lease.execution_id)
            .await
            .expect("baseline reads"),
        PullRequestBaseline::Previous {
            execution_id: next.lease.execution_id,
            head: "d".repeat(40),
        },
        "an inconclusive judgment of extracted source still advances"
    );
}

/// [`baseline_follows_the_source`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_baseline_follows_extracted_source_not_the_verdict() {
    baseline_follows_the_source(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`baseline_follows_the_source`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn pull_request_baseline_follows_extracted_source_not_the_verdict_after_retirement() {
    baseline_follows_the_source(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// A completion under a lost lease, one whose transaction rolls back, and
/// one arriving after cancellation record no extracted source, single and
/// batched alike.
///
/// # Panics
/// Panics when a stale or rolled-back completion leaves the fact behind.
async fn lost_completions_extract_nothing(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 1).await;
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let stale = running_generation(&queue, &mut conn, "a", &targets)
        .await
        .remove(0);
    expire_deadlines(&mut conn, stale.lease.execution_id).await;
    let current = claim(&queue, &mut conn).await;
    conn.commit().await.expect("the reclaimed review commits");

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert_eq!(
        queue
            .complete(
                &mut conn,
                &completion(&stale, VerificationVerdict::Passed, true)
            )
            .await
            .expect("stale completion answers"),
        Settlement::StaleLease
    );
    assert!(
        !source_extracted(&mut conn, current.lease.execution_id).await,
        "a lost lease marks nothing"
    );
    assert_eq!(
        queue
            .complete(
                &mut conn,
                &completion(&current, VerificationVerdict::Passed, true)
            )
            .await
            .expect("completion applies"),
        Settlement::Applied
    );
    conn.rollback().await.expect("completion rolls back");

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert!(!source_extracted(&mut conn, current.lease.execution_id).await);

    assert_eq!(
        queue
            .complete_many(
                &mut conn,
                &[completion(&stale, VerificationVerdict::Passed, true)],
            )
            .await
            .expect("stale batched completion answers"),
        [Settlement::StaleLease]
    );
    assert!(
        !source_extracted(&mut conn, current.lease.execution_id).await,
        "a lost lease marks nothing, batched"
    );
    assert_eq!(
        queue
            .complete_many(
                &mut conn,
                &[completion(&current, VerificationVerdict::Passed, true)],
            )
            .await
            .expect("batched completion applies"),
        [Settlement::Applied]
    );
    conn.rollback()
        .await
        .expect("batched completion rolls back");
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert!(!source_extracted(&mut conn, current.lease.execution_id).await);

    assert!(
        queue
            .cancel(&mut conn, current.lease.execution_id)
            .await
            .expect("cancel applies")
    );
    let late = completion(&current, VerificationVerdict::Passed, true);
    assert_eq!(
        queue
            .complete(&mut conn, &late)
            .await
            .expect("late completion answers"),
        Settlement::StaleLease
    );
    assert_eq!(
        queue
            .complete_many(&mut conn, std::slice::from_ref(&late))
            .await
            .expect("late batched completion answers"),
        [Settlement::StaleLease]
    );
    conn.commit().await.expect("cancellation commits");
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert!(
        !source_extracted(&mut conn, current.lease.execution_id).await,
        "cancelled work never becomes eligible"
    );
}

/// [`lost_completions_extract_nothing`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn stale_or_rolled_back_completion_records_no_extracted_source() {
    lost_completions_extract_nothing(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`lost_completions_extract_nothing`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn stale_or_rolled_back_completion_records_no_extracted_source_after_retirement() {
    lost_completions_extract_nothing(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// Only a completed `pull_request` execution can record extracted source:
/// a submission's completion claiming it is refused.
///
/// # Panics
/// Panics when the database accepts the fact on another origin.
#[tokio::test]
async fn only_pull_request_executions_record_extracted_source() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    submitted(
        &queue,
        &mut conn,
        &submission(authority(&actor), request(&verifier, &owner), None),
    )
    .await;
    let claimed = claim(&queue, &mut conn).await;

    let refused = queue
        .complete(
            &mut conn,
            &completion(&claimed, VerificationVerdict::Passed, true),
        )
        .await
        .expect_err("a submission cannot record extracted source");

    assert_eq!(
        refused
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("23514")
    );
}
