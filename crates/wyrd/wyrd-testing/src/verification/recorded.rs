//! One execution's records exactly as production writes them, without running
//! anything.
//!
//! A test that needs a finished execution at a time, with an outcome or under
//! an identity no runtime would give it builds its rows here, through the
//! mapping a direct execution records itself with.

use std::collections::BTreeMap;

use bifrost_oracle::tables::staged::StagedRow;
use chrono::{DateTime, Utc};
use uuid::{NoContext, Timestamp, Uuid};
use vala_verify_history::{Admission, HistoryKey, Lifecycle, Source};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_outbox::scribe_outbox::{ScribeTable, ScribeWrite};
use wyrd_server_verification::DirectHistory;
use wyrd_server_verification::inputs::InputOrigin;
use wyrd_server_verification::results::ResultRun;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{CardUid, ExecutionId, SlotName, VerificationResultId};
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_spec::verification::execution::{ExecutedOutcome, InputDeclaration};
use wyrd_spec::verification::state::TerminalSelection;

/// An execution identity admitted at `at`, as production mints one then.
///
/// # Panics
/// Panics when `at` precedes the Unix epoch.
#[must_use]
pub fn execution_at(at: DateTime<Utc>) -> ExecutionId {
    let seconds = u64::try_from(at.timestamp()).expect("after the epoch");
    let instant = Timestamp::from_unix(NoContext, seconds, at.timestamp_subsec_nanos());
    ExecutionId::new(Uuid::new_v7(instant)).expect("a version 7 UUID")
}

/// One execution a test records for `run`.
#[derive(Debug, Clone)]
pub struct RecordedExecution<'a> {
    /// Whose execution it is.
    run: ResultRun<'a>,
    /// Its identity and admission.
    key: HistoryKey,
    /// What it was admitted with.
    admission: Admission,
}

impl<'a> RecordedExecution<'a> {
    /// A direct execution of `tenant` for `run`, admitted and identified at
    /// `admission_at` with no inputs.
    ///
    /// # Panics
    /// Panics when `admission_at` precedes the Unix epoch or the identity does
    /// not decode.
    #[must_use]
    pub fn new(tenant: DataTenantId, run: ResultRun<'a>, admission_at: DateTime<Utc>) -> Self {
        let named = |kind: &str, version: &str, uid: &CardUid| serde_json::json!({"kind": kind, "name": "recorded", "version": version, "uid": uid});
        let admission = serde_json::from_value(serde_json::json!({
            "identity": {
                "verifier": named("Verifier", run.verifier_version, run.verifier_uid),
                "subject": named("Service", "1.0.0", run.card_uid),
                "deployment_environment": run.deployment_environment,
                "group_id": run.group_id,
                "owner_card_uid": run.owner_card_uid,
            },
            "inputs": {},
        }))
        .expect("the admission decodes");
        Self {
            run,
            key: HistoryKey {
                tenant,
                execution: execution_at(admission_at),
                admission_at,
            },
            admission,
        }
    }

    /// This execution under the identity `execution`.
    #[must_use]
    pub const fn identified(mut self, execution: ExecutionId) -> Self {
        self.key.execution = execution;
        self
    }

    /// This execution admitted with `inputs`.
    #[must_use]
    pub fn with_inputs(mut self, inputs: BTreeMap<SlotName, InputDeclaration>) -> Self {
        self.admission.inputs = inputs;
        self
    }

    /// This execution activated by `source`.
    #[must_use]
    pub fn with_source(mut self, source: Source) -> Self {
        self.admission.source = Some(source);
        self
    }

    /// Its identity.
    #[must_use]
    pub const fn execution(&self) -> ExecutionId {
        self.key.execution
    }

    /// Its input and a published version saying it still runs.
    ///
    /// # Panics
    /// Panics when a record does not encode.
    #[must_use]
    pub fn running(&self) -> Vec<(ScribeTable, StagedRow)> {
        // Only the input and its digest are kept of this outcome.
        let unused = ExecutedOutcome {
            verdict: wyrd_spec::verification::VerificationVerdict::Inconclusive,
            requirements: Vec::new(),
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        };
        let at = self.key.admission_at;
        let history = self.history(VerificationResultId::new_v7(), (at, at), &unused);
        let lifecycle = Lifecycle {
            status: VerificationExecutionStatus::Running,
            terminal: None,
            ..history.lifecycle().clone()
        };
        let [mut rows, _] = history.rows(self.run.card_uid).expect("the input encodes");
        rows.push(self.published(&lifecycle, at));
        rows
    }

    /// Its input, `outcome` as the result `result_id` judged over `interval`,
    /// and the published version that ends it, which follows the one
    /// [`Self::running`] publishes.
    ///
    /// # Panics
    /// Panics when a record does not encode.
    #[must_use]
    pub fn completed(
        &self,
        result_id: VerificationResultId,
        interval: (DateTime<Utc>, DateTime<Utc>),
        outcome: &ExecutedOutcome,
    ) -> Vec<(ScribeTable, StagedRow)> {
        let history = self.history(result_id, interval, outcome);
        let lifecycle = Lifecycle {
            version: 2,
            ..history.lifecycle().clone()
        };
        let [mut rows, outcome] = history.rows(self.run.card_uid).expect("the records encode");
        rows.extend(outcome);
        rows.push(self.published(&lifecycle, interval.1));
        rows
    }

    /// The records of this execution ending with `outcome`.
    ///
    /// # Panics
    /// Panics when a record does not encode.
    fn history(
        &self,
        result_id: VerificationResultId,
        (started_at, ended_at): (DateTime<Utc>, DateTime<Utc>),
        outcome: &ExecutedOutcome,
    ) -> DirectHistory {
        let selected = TerminalSelection {
            result_id,
            started_at,
            ended_at,
            outcome: outcome.clone(),
        };
        let ledger = ByteLedger::new(u64::MAX);
        DirectHistory::new(self.key, &self.admission, &selected, &ledger)
            .expect("the records encode")
    }

    /// The published row of `lifecycle`, in effect since `effective_at`.
    ///
    /// # Panics
    /// Panics when the row does not build.
    fn published(
        &self,
        lifecycle: &Lifecycle,
        effective_at: DateTime<Utc>,
    ) -> (ScribeTable, StagedRow) {
        let origin = match &self.admission.source {
            None => InputOrigin::DIRECT,
            Some(Source::Submission(_)) => InputOrigin::SUBMITTED,
            Some(Source::Schedule(_)) => InputOrigin::SCHEDULE,
            Some(Source::Group(_)) => InputOrigin::GROUP,
            Some(Source::PullRequest(_)) => InputOrigin::PULL_REQUEST,
        };
        let row = self
            .run
            .lifecycle(lifecycle, origin, self.key.admission_at, effective_at)
            .expect("the lifecycle row builds");
        (ScribeTable::Executions, row)
    }
}

/// The write of an execution's `rows` for `attribution`.
#[must_use]
pub const fn recorded(
    rows: Vec<(ScribeTable, StagedRow)>,
    attribution: Attribution,
) -> ScribeWrite {
    ScribeWrite::Direct { rows, attribution }
}
