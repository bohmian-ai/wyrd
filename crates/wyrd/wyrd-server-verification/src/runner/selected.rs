//! The claim of an execution whose queue row selects its history.
//!
//! [`SelectedClaim`] is a [`HostedClaim`] that differs only in where progress
//! and input come from: Vala's [`SelectedProgress`] resumes exactly the
//! revision the claim statement returned, and the engine runs over the
//! admission that revision's history pins.

use std::sync::Arc;

use vala_verify::{ClaimHost, EngineOutcome, ReadFailure, RunState, SelectedProgress, StateError};
use vala_verify_eval::{Decisions, DriftChecks, HostWork};
use vala_verify_history::{HistoryKey, Pointer};
use wyrd_server_outbox::ResultPayload;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::verification::state::{RecordedApproval, TerminalSelection};
use wyrd_sql::queries::verifier_executions::{ClaimedProgress, Completion, ExecutionInput};

use super::HostedClaim;
use crate::cache::Target;
use crate::control::service::ScribeRecording;
use crate::history::{FrameOwner, HISTORY_TABLE, ProgressLease, ScribeFrames, selected};
use crate::submissions::SubmissionQueue;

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
        Ok(ScribeFrames::new(query, self.key, self.selected.revision)
            .admitted(&runner.state, tenant))
    }

    /// Run the engine over the admission the restored history pins, which
    /// needs no other input read.
    ///
    /// Only a submission is admitted with its whole input today; any other
    /// origin defers as unreadable input rather than running without it.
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
            let ExecutionInput::Submitted { run_id } = &run.input else {
                return ReadFailure::InputUnreadable.into();
            };
            runner
                .dispatch(
                    tenant,
                    run,
                    verifier,
                    system,
                    state,
                    telemetry,
                    work,
                    defer_unlanded_traces,
                    (
                        DriftChecks::default(),
                        &state.admission().routes,
                        run_id.clone(),
                    ),
                    |engine| state.restore_admitted(engine, |admission| admission.inputs.clone()),
                )
                .await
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

    /// As [`HostedClaim`] builds it.
    fn result(
        &self,
        selected: &TerminalSelection,
        attribution: Attribution,
    ) -> Option<(Completion, (ResultPayload, Attribution))> {
        self.claim.result(selected, attribution)
    }
}
