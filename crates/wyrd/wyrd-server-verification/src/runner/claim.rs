//! One claim's reads and engine over the history its queue row selects.
//!
//! [`HostedClaim`] resumes exactly the revision the claim statement returned,
//! through Vala's [`SelectedProgress`], and runs the engine over the admission
//! that revision's history pins, a group's sources read again from the
//! selection it holds.

use std::collections::BTreeMap;
use std::sync::Arc;

use tracing::Instrument as _;
use vala_verify::{ClaimHost, EngineOutcome, ReadFailure, SelectedProgress, StateError};
use vala_verify_eval::{Decisions, DriftChecks, HostWork, Retained};
use vala_verify_history::{GroupSelector, HistoryKey, Pointer, Source};
use wyrd_runtime::AcceptedAuthority;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::verification::state::{RecordedApproval, TerminalSelection};
use wyrd_sql::queries::verification_settlement::Completion;
use wyrd_sql::queries::verifier_executions::{ClaimedExecution, ExecutionInput};

use super::VerifierRunner;
use crate::cache::Target;
use crate::control::service::ScribeRecording;
use crate::engines;
use crate::groups::values::{Slots, SourceReader};
use crate::history::{HISTORY_TABLE, ScribeFrames, progress, selected};
use crate::published::EXECUTIONS_TABLE;
use crate::state::HostedRunState;
use crate::submissions::SubmissionQueue;
use crate::telemetry::{ExecutionTelemetry, Phase};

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

/// One claim resuming the history its queue row selects: its authorized reads
/// and engine, supplied to the claim's operation.
pub(super) struct HostedClaim<'a> {
    /// The runner whose stores, blocks and outbox the claim uses.
    runner: &'a VerifierRunner,
    /// The execution's tenant.
    tenant: DataTenantId,
    /// The claimed execution.
    run: &'a ClaimedExecution,
    /// The accepted authority the history read serves; `None` for a refused
    /// target, whose record serves no one.
    served: Option<&'a AcceptedAuthority>,
    /// The attempt's telemetry.
    telemetry: &'a ExecutionTelemetry,
    /// The execution, under the admission instant its frames are stored at.
    key: HistoryKey,
    /// The revision the claim statement returned.
    selected: Pointer,
}

impl<'a> HostedClaim<'a> {
    /// `runner`'s claim of `tenant`'s `run`, resuming from the progress its
    /// claim statement returned.
    pub(super) fn new(
        runner: &'a VerifierRunner,
        tenant: DataTenantId,
        run: &'a ClaimedExecution,
        served: Option<&'a AcceptedAuthority>,
        telemetry: &'a ExecutionTelemetry,
    ) -> Self {
        let (key, selected) = selected(tenant, run.lease.execution_id, run.progress);
        Self {
            runner,
            tenant,
            run,
            served,
            telemetry,
            key,
            selected,
        }
    }

    /// Run `engine`, the whole attempt with its input reads, in the claim's
    /// `engine` phase as one operation that pressure admits now or defers,
    /// leaving to `work` the host work it does not await. Under
    /// `test-support` a scripted outcome, when queued, replaces it.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    #[cfg_attr(
        not(any(test, feature = "test-support")),
        expect(
            unused_variables,
            reason = "only a scripted outcome leaves host work here"
        )
    )]
    async fn compute(
        &self,
        work: &HostWork,
        engine: impl Future<Output = EngineOutcome> + Send,
    ) -> EngineOutcome {
        let runner = self.runner;
        #[cfg(any(test, feature = "test-support"))]
        let engine = async {
            if let Some(script) = &runner.script
                && let Some(outcome) = script.next(work).await
            {
                return outcome;
            }
            engine.await
        };
        let engine = Box::pin(crate::hosted::blocks::as_admitted_operation(
            &runner.state,
            self.tenant,
            tokio::time::Instant::now(),
            engine,
        ));
        self.telemetry
            .phase(
                Phase::Engine,
                engine.instrument(tracing::info_span!("verification.engine")),
            )
            .await
            .unwrap_or_else(|error| EngineOutcome::classify(self.run.lease.execution_id, error))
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
        let Self {
            runner,
            tenant,
            served,
            run,
            ..
        } = *self;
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

impl ClaimHost for HostedClaim<'_> {
    type Target = Arc<Target>;
    type Recording = ScribeRecording;
    type Queue = SubmissionQueue;

    /// The execution's progress on the process Scribe outbox, preparing
    /// revisions on its shared lanes and selected under this claim's lease.
    fn progress(&self, system: PrincipalId) -> SelectedProgress<ScribeRecording> {
        let runner = self.runner;
        progress(
            ScribeRecording::new(
                Arc::clone(&runner.outbox),
                runner.state.resources.workloads().clone(),
            ),
            runner.commits.clone(),
            self.tenant,
            self.run,
            system,
        )
    }

    /// Open the one read of the history, granted its table alone; pressure
    /// admits it when it starts or the attempt defers.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when its authority cannot be
    /// built.
    async fn stored_frames(&self, system: PrincipalId) -> Result<ScribeFrames, StateError> {
        let Self {
            runner,
            tenant,
            served,
            ..
        } = *self;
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
    /// again, and a pull request supplies the deferred evidence accepted for
    /// its head commit.
    ///
    /// A group whose sources cannot be read whole now defers before anything
    /// is judged. The input its history pins decides how it runs, whoever
    /// produced it; one the claim cannot carry is unreadable.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    async fn execute(
        &self,
        verifier: &Arc<Target>,
        system: PrincipalId,
        state: &Arc<HostedRunState>,
        work: &HostWork,
        defer_unlanded_traces: bool,
    ) -> EngineOutcome {
        let Self {
            runner,
            tenant,
            run,
            telemetry,
            ..
        } = *self;
        let engine = async {
            let spec = &verifier.spec;
            // Declared before the lists it pays for, so they are gone first.
            let mut memory = None;
            let mut deferred = BTreeMap::new();
            let (drift, run_id) = match (&run.input, &state.admission().source) {
                (ExecutionInput::Recorded { run_id }, Some(Source::Submission(_))) => {
                    (DriftChecks::default(), run_id.clone())
                }
                (ExecutionInput::Recorded { .. }, Some(Source::PullRequest(_))) => {
                    (DriftChecks::default(), None)
                }
                (ExecutionInput::Window(_), Some(Source::Schedule(selected))) => {
                    let checks = runner
                        .drift
                        .checks(tenant, run, system, spec, selected, telemetry);
                    match checks.await {
                        Ok(checks) => (checks, None),
                        Err(outcome) => return outcome,
                    }
                }
                (ExecutionInput::Recorded { .. }, Some(Source::Group(selector))) => {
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
        self.compute(work, engine).await
    }

    /// The claimed execution's accepted decisions, read as its engine reads
    /// them.
    ///
    /// # Errors
    /// Returns [`ReadFailure::ApprovalsUnreadable`] when a decision cannot be
    /// read now or is not visible yet.
    async fn decisions(
        &self,
        system: PrincipalId,
        recorded: &[RecordedApproval],
    ) -> Result<Decisions, ReadFailure> {
        self.runner
            .decisions(self.tenant, self.run, system, recorded)
            .await
    }

    /// The completion that settles the claimed run with `selected`, whose
    /// detail its history already holds.
    fn completion(&self, selected: &TerminalSelection) -> Completion {
        let outcome = &selected.outcome;
        Completion {
            lease: self.run.lease,
            result_id: selected.result_id,
            verdict: outcome.verdict,
            summary: engines::summary(outcome),
            drift: engines::drift_counts(outcome),
            pr_source_extracted: engines::pr_source_extracted(outcome),
        }
    }
}
