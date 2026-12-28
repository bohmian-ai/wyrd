//! The claim of an execution whose queue row selects its history.
//!
//! [`SelectedClaim`] is a [`HostedClaim`] that differs only in where progress
//! and input come from: Vala's [`SelectedProgress`] resumes exactly the
//! revision the claim statement returned, and the engine runs over the
//! admission that revision's history pins, a group's sources read again from
//! the selection it holds.

use std::collections::BTreeMap;
use std::sync::Arc;

use vala_verify::{ClaimHost, EngineOutcome, ReadFailure, RunState, SelectedProgress, StateError};
use vala_verify_eval::{Decisions, DriftChecks, HostWork, Retained};
use vala_verify_history::{GroupSelector, HistoryKey, Pointer, Source};
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::verification::state::{RecordedApproval, TerminalSelection};
use wyrd_sql::queries::verifier_executions::{ClaimedProgress, Completion, ExecutionInput};

use super::{HostedClaim, completion};
use crate::cache::Target;
use crate::control::service::ScribeRecording;
use crate::groups::values::{Slots, SourceReader};
use crate::history::{FrameOwner, HISTORY_TABLE, ProgressLease, ScribeFrames, selected};
use crate::published::EXECUTIONS_TABLE;
use crate::submissions::SubmissionQueue;

/// Have `completed` hold `memory`, which pays for evidence it returns.
///
/// # Panics
/// Panics when the two are charged to different ledgers.
fn keep<T>(completed: &mut Retained<T>, memory: ByteCharge) {
    match &mut completed.memory {
        Some(held) => held.merge(memory),
        held => *held = Some(memory),
    }
}

/// One claim resuming the history its queue row selects.
pub(super) struct SelectedClaim<'a> {
    /// The claim's reads, engine and result encoding.
    claim: HostedClaim<'a>,
    /// The execution, under the admission instant its frames are stored at.
    key: HistoryKey,
    /// The revision the claim statement returned.
    selected: Pointer,
}

impl<'a> SelectedClaim<'a> {
    /// `claim` resuming from `progress`, which its claim statement returned.
    pub(super) fn new(claim: HostedClaim<'a>, progress: ClaimedProgress) -> Self {
        let (key, selected) = selected(claim.tenant, claim.run.lease.execution_id, progress);
        Self {
            claim,
            key,
            selected,
        }
    }

    /// The slots of the group selection `selector` this execution was admitted
    /// with, read as `system`.
    ///
    /// # Errors
    /// Returns [`ReadFailure::Busy`] when they do not fit in memory now, and
    /// [`ReadFailure::SourcesUnreadable`] when a source cannot be read whole.
    /// Neither spends an attempt; the execution's deadline bounds both.
    async fn sources(
        &self,
        system: PrincipalId,
        selector: &GroupSelector,
    ) -> Result<Slots, ReadFailure> {
        let HostedClaim {
            runner,
            tenant,
            served,
            run,
            ..
        } = self.claim;
        let unreadable = |error: &dyn std::fmt::Display| {
            tracing::warn!(execution_id = %run.lease.execution_id, %error, "a group's selected sources cannot be read now");
            ReadFailure::SourcesUnreadable
        };
        let query = runner
            .reading(tenant, system, served, [HISTORY_TABLE, EXECUTIONS_TABLE])
            .await
            .map_err(|error| unreadable(&error))?;
        SourceReader::new(&query, tenant, runner.state.resources.memory())
            .resolve(selector)
            .await
            .map_err(|error| match error {
                StateError::Busy => ReadFailure::Busy,
                error => unreadable(&error),
            })
    }
}

impl ClaimHost for SelectedClaim<'_> {
    type Target = Arc<Target>;
    type Recording = SelectedProgress<ScribeRecording, ProgressLease>;
    type Queue = SubmissionQueue;

    /// The process Scribe outbox, selected under this claim's lease.
    fn recording(&self) -> Self::Recording {
        let runner = self.claim.runner;
        SelectedProgress::new(
            self.claim.recording(),
            FrameOwner {
                parent: self.claim.run.card_uid.clone(),
                attribution: self.claim.run.attribution,
                activity: None,
            },
            ProgressLease::new(
                runner.commits.clone(),
                self.claim.tenant,
                self.claim.run.lease,
            ),
            self.key,
            self.selected,
        )
    }

    /// Open the one read of the history, granted its table alone; pressure
    /// admits it when it starts or the attempt defers.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when its authority cannot be
    /// built.
    async fn stored_state(&self, system: PrincipalId) -> Result<ScribeFrames, StateError> {
        let HostedClaim {
            runner,
            tenant,
            served,
            ..
        } = self.claim;
        let query = runner
            .reading(tenant, system, served, [HISTORY_TABLE])
            .await
            .map_err(|error| StateError::Unavailable(error.to_string()))?;
        let memory = runner.state.resources.memory();
        Ok(
            ScribeFrames::new(query, self.key, self.selected.revision, memory)
                .admitted(&runner.state, tenant),
        )
    }

    /// Run the engine over the admission the restored history pins, reading
    /// no input record: a scheduled execution scores its pinned population,
    /// a group judges the sources its pinned selection names, never selecting
    /// again, and a pull request supplies its deferred evidence as
    /// [`HostedClaim`] does.
    ///
    /// A group whose sources cannot be read whole now defers before anything
    /// is judged. An origin its history does not pin is unreadable input
    /// rather than run without it.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    async fn execute(
        &self,
        verifier: &Arc<Target>,
        system: PrincipalId,
        state: &Arc<RunState<Self::Recording>>,
        work: &HostWork,
        defer_unlanded_traces: bool,
    ) -> EngineOutcome {
        let HostedClaim {
            runner,
            tenant,
            run,
            telemetry,
            ..
        } = self.claim;
        let engine = async {
            let spec = &verifier.spec;
            // Declared before the lists it pays for, so they are gone first.
            let mut memory = None;
            let mut deferred = BTreeMap::new();
            let (drift, run_id) = match (&run.input, &state.admission().source) {
                (ExecutionInput::Submitted { run_id }, Some(Source::Submission(_))) => {
                    (DriftChecks::default(), run_id.clone())
                }
                (ExecutionInput::PullRequest { .. }, Some(Source::PullRequest(_))) => {
                    (DriftChecks::default(), None)
                }
                (ExecutionInput::Scheduled { .. }, Some(Source::Schedule(selected))) => {
                    let checks = runner
                        .drift
                        .checks(tenant, run, system, spec, selected, telemetry);
                    match checks.await {
                        Ok(checks) => (checks, None),
                        Err(outcome) => return outcome,
                    }
                }
                (ExecutionInput::Grouped, Some(Source::Group(selector))) => {
                    match self.sources(system, selector).await {
                        Ok(slots) => (deferred, memory) = (slots.lists, Some(slots.memory)),
                        Err(unread) => return unread.into(),
                    }
                    (DriftChecks::default(), None)
                }
                _ => return ReadFailure::InputUnreadable.into(),
            };
            if let Err(outcome) = runner
                .deferred(tenant, run, spec, system, state, &mut deferred)
                .await
            {
                return outcome;
            }
            let mut outcome = runner
                .dispatch(
                    tenant,
                    run,
                    verifier,
                    system,
                    state,
                    telemetry,
                    work,
                    defer_unlanded_traces,
                    (drift, &state.admission().routes, run_id),
                    |engine| {
                        state.restore_admitted(engine, |admission| {
                            deferred.extend(admission.inputs.clone());
                            deferred
                        })
                    },
                )
                .await;
            if let (EngineOutcome::Completed(completed), Some(memory)) = (&mut outcome, memory) {
                keep(completed, memory);
            }
            outcome
        };
        self.claim.compute(work, engine).await
    }

    /// As [`HostedClaim`] reads them.
    ///
    /// # Errors
    /// Returns [`ReadFailure::ApprovalsUnreadable`] when a decision cannot be
    /// read now or is not visible yet.
    async fn decisions(
        &self,
        system: PrincipalId,
        recorded: &[RecordedApproval],
    ) -> Result<Decisions, ReadFailure> {
        self.claim.decisions(system, recorded).await
    }

    /// The completion that settles with `selected`, whose detail its history
    /// already holds.
    fn result(
        &self,
        selected: &TerminalSelection,
        _attribution: Attribution,
    ) -> Option<(Completion, ())> {
        Some((completion(self.claim.run, selected), ()))
    }
}
