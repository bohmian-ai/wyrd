//! The physical Bifrost state of queued Verifier executions.
//!
//! [`RunState`] owns a claim's live state and when it is written; this
//! module is what the server supplies it. Every revision is one
//! `bifrost.verification.execution_events` row written under a batch id
//! derived from its execution and revision, so the first batch Scribe fences
//! keeps the revision and another writer's different rows for it are refused
//! as a batch conflict. Recovery reads only Bifrost: the newest revision a
//! query sees. A revision accepted but not visible yet, such as one a Scribe
//! unavailable to the read still holds, is missed, so recovery resumes from
//! the older one; the resumed writer's next revision then reuses the held
//! revision's batch id with different rows, is refused, and breaks the
//! writer, so stale progress never overwrites accepted progress and the run
//! retries. A delayed old worker can race a replacement for one revision;
//! whichever batch is fenced first keeps it, and the other writer breaks.

use std::sync::Arc;

use chrono::Utc;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use vala_verify::{
    ClaimRecording, PublicationAcceptance, PublicationBudget, PublicationCall, RunState,
    StateError, StateRow,
};
use vala_verify_agent::AgentSession;
use wyrd_server_outbox::{Checkpoint, ScribeOutbox, revision_batch_id};
use wyrd_spec::DataTenantId;
#[cfg(any(test, feature = "test-support"))]
use wyrd_spec::ids::CardUid;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::TaskId;
#[cfg(any(test, feature = "test-support"))]
use wyrd_spec::verification::state::ExecutionIdentity;
use wyrd_spec::verification::state::{AcceptedPublication, ExecutionState};

use super::inputs::InputResolver;
use super::results::{ResultPayloadBuilder, ResultRun};
use crate::control::service::ScribeRecording;
use crate::domain_state::VerificationState;

/// One claim's live state, written through the process Scribe outbox.
pub type HostedRunState = RunState<ScribeRecording>;

/// What hosted blocks read from and record into the execution they serve.
///
/// A [`RunState`] is typed by how its claim records progress, which no block
/// depends on; blocks therefore hold the state behind this handle.
pub trait HostedRun: Send + Sync {
    /// See [`RunState::execution_id`].
    fn execution_id(&self) -> ExecutionId;

    /// See [`RunState::agent_session`].
    fn agent_session(self: Arc<Self>) -> (Arc<dyn AgentSession>, String);

    /// See [`RunState::publications`].
    fn publications(&self, step: &TaskId) -> Vec<AcceptedPublication>;

    /// See [`RunState::publication_receipt`].
    fn publication_receipt(&self, call: PublicationCall<'_>) -> Option<PublicationAcceptance>;

    /// See [`RunState::accept_publication`].
    ///
    /// # Panics
    /// As [`RunState::accept_publication`].
    fn accept_publication(
        &self,
        call: PublicationCall<'_>,
        budget: PublicationBudget,
    ) -> PublicationAcceptance;
}

impl<W: ClaimRecording> HostedRun for RunState<W> {
    /// The live state's own identifier.
    fn execution_id(&self) -> ExecutionId {
        self.execution_id()
    }

    /// The live state's own sessions.
    fn agent_session(self: Arc<Self>) -> (Arc<dyn AgentSession>, String) {
        Self::agent_session(&self)
    }

    /// The live state's own publications.
    fn publications(&self, step: &TaskId) -> Vec<AcceptedPublication> {
        self.publications(step)
    }

    /// The live state's own receipt.
    fn publication_receipt(&self, call: PublicationCall<'_>) -> Option<PublicationAcceptance> {
        self.publication_receipt(call)
    }

    /// The live state's own acceptance.
    ///
    /// # Panics
    /// As [`RunState::accept_publication`].
    fn accept_publication(
        &self,
        call: PublicationCall<'_>,
        budget: PublicationBudget,
    ) -> PublicationAcceptance {
        self.accept_publication(call, budget)
    }
}

/// The table every revision is a row of, and the logical table of every
/// revision's batch fence.
pub(crate) const STATE_TABLE: &str = "bifrost.verification.execution_events";

/// The batch identity of `revision` of `execution`'s state, which the
/// outbox writes under its [`revision_fence`].
///
/// Derived from both, so every writer of one revision offers the same batch
/// id: an honest retry dedups and a different revision's rows conflict.
#[must_use]
pub fn revision_batch(execution: ExecutionId, revision: i64) -> uuid::Uuid {
    let digest = Sha256::new()
        .chain_update(execution.as_uuid().as_bytes())
        .chain_update(revision.to_be_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// The Scribe batch id `tenant`'s `revision` of `execution` is written
/// under, which Scribe's retry dedupe keys the revision's receipt by.
#[must_use]
pub fn revision_fence(tenant: DataTenantId, execution: ExecutionId, revision: i64) -> uuid::Uuid {
    revision_batch_id(tenant, revision_batch(execution, revision))
}

/// A stand-in identity naming `verifier` and `subject` by UID, for writers
/// whose exact names do not matter.
///
/// # Panics
/// Panics only if its static name or version failed to parse, which they
/// never do.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn stand_in_identity(verifier: &CardUid, subject: &CardUid) -> ExecutionIdentity {
    let exact = |kind, name: &str, uid: &CardUid| wyrd_spec::reference::CardRef {
        kind,
        name: wyrd_spec::ids::CardName::new(name).expect("a static Card name is valid"),
        version: wyrd_semver::VersionBlock::parse("1.0.0").expect("a static version is valid"),
        uid: Some(uid.clone()),
    };
    ExecutionIdentity {
        verifier: exact(
            wyrd_spec::envelope::CardKind::Verifier,
            "verifier",
            verifier,
        ),
        subject: exact(wyrd_spec::envelope::CardKind::Model, "subject", subject),
        deployment_environment: None,
        group_id: None,
        owner_card_uid: None,
    }
}

/// Freeze `state` as `revision` of the execution `row` identifies, prepared as
/// its staged `bifrost.verification.execution_events` row. Run off any lock:
/// this encodes the state.
///
/// # Errors
/// Returns the encoding error's message when the state does not encode as JSON,
/// or its checkpoint row does not build.
pub fn build_checkpoint(
    revision: i64,
    state: &ExecutionState,
    row: &StateRow,
) -> Result<Checkpoint, String> {
    let value = vala_verify_history::encode(state).map_err(|error| error.to_string())?;
    let prepared = ResultPayloadBuilder::new(
        ResultRun {
            execution_id: row.execution_id,
            run_id: row.run_id.as_ref(),
            verifier_version: "",
            card_uid: &row.card_uid,
            subject: None,
            owner_card_uid: row.owner_card_uid.as_ref(),
            group_id: None,
            deployment_environment: row.deployment_environment.as_deref(),
            binding_id: None,
            trigger: None,
            window: None,
        },
        &row.verifier_uid,
        Utc::now(),
        Utc::now(),
    )
    .checkpoint(revision, state.terminal.is_some(), &value)
    .map(|row| row.row)
    .map_err(|error| error.to_string())?;
    Ok(Checkpoint::from_prepared(row.execution_id, prepared))
}

/// Recover `tenant`'s execution state for a new writer whose attempt ends at
/// `deadline`, through `records`, whose read authority must cover
/// `bifrost.verification.execution_events`, staging its revisions on
/// `outbox`. `lost` is its lease-loss token.
///
/// # Errors
/// Returns [`StateError::Unavailable`] when the state cannot be read, and
/// [`StateError::Incompatible`] for a revision in another format.
pub async fn recover(
    app: &VerificationState,
    outbox: Arc<ScribeOutbox>,
    tenant: DataTenantId,
    row: StateRow,
    deadline: tokio::time::Instant,
    lost: CancellationToken,
    records: &InputResolver<'_>,
) -> Result<HostedRunState, StateError> {
    let accepted = accepted(row.execution_id, records).await?;
    let recording = ScribeRecording::new(outbox, app.resources.workloads().clone());
    Ok(RunState::new(
        recording, tenant, row, accepted, deadline, lost,
    ))
}

/// The newest readable revision and state of `execution`, without
/// writing it, so inspecting a running execution never shuts out its
/// writer; fresh at revision 0 when no revision is readable.
///
/// # Errors
/// Returns [`StateError::Unavailable`] when the state cannot be read, and
/// [`StateError::Incompatible`] when it is in another format.
pub async fn accepted(
    execution: ExecutionId,
    records: &InputResolver<'_>,
) -> Result<(i64, ExecutionState), StateError> {
    let newest = records
        .latest_state(execution)
        .await
        .map_err(|error| StateError::Unavailable(error.to_string()))?;
    Ok(vala_verify_history::restore(newest)?)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;
    use vala_verify::{RunState, StateError, StateRow};
    use vala_verify_eval::{Checkpoints as _, Retained};
    use wyrd_runtime::resources::{ByteLedger, ProcessResources, Workload, WorkloadManager};
    use wyrd_server_outbox::recording::TableGate;
    use wyrd_server_outbox::{ScribeOutbox, ScribeRoute, ScribeSink, ScribeTable};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::ids::{CardUid, ExecutionId};
    use wyrd_spec::verification::execution::{
        ExecutedOutcome, InvocationSettlement, Producer, StepResult, StepStatus,
    };
    use wyrd_spec::verification::state::ExecutionState;
    use wyrd_spec::verification::{TaskId, VerificationVerdict};

    use super::HostedRunState;
    use crate::control::service::ScribeRecording;

    /// An outbox charging `memory`, if any, to a Scribe that holds every
    /// revision until released.
    pub(super) fn gated(memory: Option<&ByteLedger>) -> (Arc<ScribeOutbox>, Arc<TableGate>) {
        let scribe = Arc::new(TableGate::new(ScribeTable::ExecutionEvents));
        let outbox = ScribeSink::bounded_outbox(
            Some(ScribeRoute::Local(Arc::clone(&scribe) as _, None)),
            bifrost_oracle::limits::BIFROST_INGEST_REQUEST_LIMIT_BYTES,
            ScribeSink::DEFAULT_LIMITS,
            None,
            memory,
        );
        (outbox, scribe)
    }

    /// Process workloads with one CPU lane.
    pub(super) fn one_lane() -> WorkloadManager {
        ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30)
            .workloads()
            .clone()
    }

    /// The identities of a fresh execution.
    ///
    /// # Panics
    /// Panics when a fresh UUID is not a Card UID.
    pub(super) fn identities() -> StateRow {
        let uid = || CardUid::from_uuid(uuid::Uuid::now_v7()).expect("uid");
        let (verifier, subject) = (uid(), uid());
        StateRow {
            execution_id: ExecutionId::new_v7(),
            identity: super::stand_in_identity(&verifier, &subject),
            verifier_uid: verifier,
            card_uid: subject,
            owner_card_uid: None,
            run_id: None,
            deployment_environment: None,
            attribution: Attribution::new(
                PrincipalId::new(uuid::Uuid::now_v7()),
                PrincipalId::new(uuid::Uuid::now_v7()),
            ),
        }
    }

    /// A writer of `row`'s fresh state accepted at `revision`, staging on `outbox`
    /// and preparing on `workloads`' lanes, whose lease is lost with `lost`.
    pub(super) fn writing(
        workloads: &WorkloadManager,
        outbox: Arc<ScribeOutbox>,
        row: StateRow,
        revision: i64,
        lost: CancellationToken,
    ) -> HostedRunState {
        RunState::new(
            ScribeRecording::new(outbox, workloads.clone()),
            DataTenantId::new_v7(),
            row,
            (revision, ExecutionState::fresh()),
            tokio::time::Instant::now() + Duration::from_secs(30),
            lost,
        )
    }

    /// Waits until a revision's preparation queues for `workloads`' lane.
    ///
    /// # Panics
    /// Panics when none queues within five seconds.
    async fn queued(workloads: &WorkloadManager) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while workloads.lanes().waiting() < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "checkpoint preparation never queued for the held lane"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A step's task ID.
    ///
    /// # Panics
    /// Panics when `name` is not a task ID.
    fn task(name: &str) -> TaskId {
        TaskId::new(name).expect("task id")
    }

    /// Waits until the held Scribe receives a revision.
    ///
    /// # Panics
    /// Panics when none arrives within ten seconds.
    async fn arrived(scribe: &TableGate) {
        tokio::time::timeout(Duration::from_secs(10), scribe.arrived.notified())
            .await
            .expect("a revision reaches Scribe");
    }

    /// Waits for `state`'s outcome of [`RunState::persisted`].
    ///
    /// # Errors
    /// Returns the outcome's own [`StateError`].
    ///
    /// # Panics
    /// Panics when it does not settle within ten seconds.
    async fn settled(state: &HostedRunState) -> Result<(), StateError> {
        tokio::time::timeout(Duration::from_secs(10), state.persisted())
            .await
            .expect("persistence settles")
    }

    /// How many revisions Scribe accepted.
    fn revisions(scribe: &TableGate) -> usize {
        scribe
            .inner
            .received()
            .iter()
            .filter(|frame| frame.table == ScribeTable::ExecutionEvents.fqn())
            .count()
    }

    /// Waits until `memory` holds `bytes`.
    ///
    /// # Panics
    /// Panics when it does not within ten seconds.
    async fn charged(memory: &ByteLedger, bytes: u64) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = memory.changed();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if memory.used() == bytes {
                    return;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("memory holds {} bytes, not {bytes}", memory.used()));
    }

    /// Proves checkpoint preparation is CPU work on the shared lanes: while
    /// every lane is held a dirty execution's revision waits to be prepared,
    /// and nothing reaches Scribe; once the lane frees, exactly one revision
    /// is prepared and accepted.
    ///
    /// # Panics
    /// Panics when preparation does not queue for the held lane, a revision
    /// reaches Scribe while it is held, or the revision is not accepted once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checkpoint_preparation_waits_for_a_shared_lane() {
        let workloads = one_lane();
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let held = workloads.lanes().acquire(gateway.context()).await;
        let (outbox, scribe) = gated(None);
        let state = writing(
            &workloads,
            outbox,
            identities(),
            0,
            CancellationToken::new(),
        );
        state
            .begin(&Producer::plain(&task("factual-check"), 1))
            .expect("recorded");

        queued(&workloads).await;
        assert_eq!(
            revisions(&scribe),
            0,
            "nothing is prepared while every lane is held"
        );

        drop(held);
        arrived(&scribe).await;
        scribe.release.add_permits(1);
        settled(&state).await.expect("the revision is accepted");
        assert_eq!(revisions(&scribe), 1, "one revision is prepared");
    }

    /// Proves a frozen revision keeps its copied buffers charged for as long
    /// as its preparation holds them, even after its lease is lost and its
    /// claim is gone, and that such a revision never reaches Scribe.
    ///
    /// # Panics
    /// Panics when the charge ends before preparation does, outlives it, or
    /// an abandoned revision is written.
    #[tokio::test]
    async fn an_abandoned_revision_stays_charged_until_its_lane_drains() {
        let workloads = one_lane();
        let gateway = workloads.begin(Workload::Gateway, None, None);
        let held = workloads.lanes().acquire(gateway.context()).await;
        let (outbox, scribe) = gated(None);
        let lost = CancellationToken::new();
        let state = writing(&workloads, outbox, identities(), 0, lost.clone());
        let ledger = ByteLedger::new(4096);
        let producer = Producer::plain(&task("extract"), 1);
        state.begin(&producer).expect("begun");
        state
            .settle(
                &producer,
                Retained {
                    memory: Some(ledger.try_charge(128).expect("the output is charged")),
                    value: InvocationSettlement::Action {
                        result: Box::new(StepResult {
                            id: task("extract"),
                            status: StepStatus::Succeeded,
                            output: None,
                            attempts: 1,
                            duration_ms: 0,
                            reason: None,
                            provenance: None,
                            tool_calls: Vec::new(),
                        }),
                        sources: BTreeSet::new(),
                    },
                },
            )
            .expect("settled");
        queued(&workloads).await;
        assert_eq!(ledger.used(), 256, "the frozen revision charges its copy");
        lost.cancel();
        assert!(matches!(settled(&state).await, Err(StateError::Stale)));
        drop(state);
        // The claim's own charge goes with its flush; the copy the lane still
        // holds stays.
        charged(&ledger, 128).await;
        assert_eq!(workloads.lanes().waiting(), 1, "preparation still waits");

        drop(held);
        charged(&ledger, 0).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), scribe.arrived.notified())
                .await
                .is_err(),
            "an abandoned revision is not staged"
        );
    }

    /// Proves only a staged revision is charged, by the row it was
    /// prepared as, until Scribe accepts it: the live state, its reads, and
    /// its terminal decisions are small graphs left to aggregate pressure,
    /// so no traversal sizes them.
    ///
    /// # Panics
    /// Panics when the live state, a read, or a decision is charged, or a
    /// staged revision is charged other than its prepared row.
    #[tokio::test]
    async fn only_a_staged_revision_is_charged_its_prepared_row() {
        let memory = ByteLedger::new(1 << 30);
        let (outbox, scribe) = gated(Some(&memory));
        let identities = identities();
        let state = writing(
            &one_lane(),
            outbox,
            identities.clone(),
            1,
            CancellationToken::new(),
        );
        assert_eq!(memory.used(), 0, "the live state is not charged");

        state
            .begin(&Producer::plain(&task("factual"), 1))
            .expect("recorded");
        arrived(&scribe).await;
        let row = u64::try_from(
            super::build_checkpoint(2, &state.snapshot(), &identities)
                .expect("the revision prepares")
                .row()
                .owned_bytes(),
        )
        .expect("a row size fits");
        assert!(row > 0, "a prepared row owns its values");
        assert_eq!(
            memory.used(),
            row,
            "a staged revision weighs its prepared row"
        );
        let read = state.publications(&task("factual"));
        assert!(read.is_empty());
        assert_eq!(memory.used(), row, "a read is not charged");
        drop(read);

        scribe
            .release
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
        settled(&state).await.expect("accepted");
        charged(&memory, 0).await;
        let outcome = ExecutedOutcome {
            verdict: VerificationVerdict::Passed,
            requirements: Vec::new(),
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let selected = state
            .select(outcome.into(), chrono::Utc::now())
            .expect("selected");
        settled(&state).await.expect("the selection is accepted");
        charged(&memory, 0).await;
        assert_eq!(
            state.decision(),
            Some(selected),
            "a later read is the same decision"
        );
        assert_eq!(memory.used(), 0, "a decision is not charged");
    }
}
