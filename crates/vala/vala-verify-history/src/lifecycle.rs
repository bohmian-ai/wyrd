//! The published lifecycle of one execution, as its settlement won it.
//!
//! The queue decides which disposition wins and the selected history holds
//! what a winner produced. [`Lifecycle::committed`] joins the two into one
//! publishable version, so nothing a losing attempt recorded is ever
//! published. Versions can arrive repeated, out of order and with gaps;
//! [`latest`] is the one rule that reads them back.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::IgnoredAny;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::{ExecutionId, VerificationResultId};
use wyrd_spec::verification::execution::RequirementOutcome;
use wyrd_spec::verification::{
    TaskId, VerificationError, VerificationExecutionStatus, VerificationVerdict,
};

use crate::{Footprint, Pointer};

/// What a verified selected revision says about its execution, without the
/// revisions before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    /// The digest of the admitted input its chain names.
    pub input: Sha256Hex,
    /// The outcome it selects; `None` when it does not end in one.
    pub selected: Option<Won>,
    /// Whether it ends in a wait for deferred inputs or approvals, with
    /// nothing recorded since.
    pub parked: bool,
}

impl End {
    /// The end of an execution that has recorded nothing since `input` was
    /// admitted.
    #[must_use]
    pub const fn admitted(input: Sha256Hex) -> Self {
        Self {
            input,
            selected: None,
            parked: false,
        }
    }
}

/// The identity, verdict and timing of a selected outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Won {
    /// The result.
    pub result_id: VerificationResultId,
    /// Its verdict.
    pub verdict: VerificationVerdict,
    /// When the selected run started.
    pub started_at: DateTime<Utc>,
    /// When it ended.
    pub ended_at: DateTime<Utc>,
}

/// A revision's last fact, decoded no further than whether it is a wait and an
/// outcome's summary, so reading it allocates nothing for the detail beside
/// it.
#[derive(Deserialize)]
pub(crate) struct LastFact {
    /// The selection, when the fact is one.
    selected: Option<SelectionSummary>,
    /// What the execution waits for, when the fact is a wait.
    waiting: Option<IgnoredAny>,
}

/// The parts of a terminal selection a lifecycle records.
#[derive(Deserialize)]
struct SelectionSummary {
    /// The result identity.
    result_id: VerificationResultId,
    /// Execution start.
    started_at: DateTime<Utc>,
    /// Execution end.
    ended_at: DateTime<Utc>,
    /// The outcome's verdict.
    outcome: OutcomeSummary,
}

/// The one part of an outcome a lifecycle records.
#[derive(Deserialize)]
struct OutcomeSummary {
    /// The verdict.
    verdict: VerificationVerdict,
}

impl LastFact {
    /// Whether the fact parks the execution.
    pub(crate) const fn parks(&self) -> bool {
        self.waiting.is_some()
    }

    /// The outcome the fact selects, if it selects one.
    pub(crate) fn won(self) -> Option<Won> {
        self.selected.map(|selected| Won {
            result_id: selected.result_id,
            verdict: selected.outcome.verdict,
            started_at: selected.started_at,
            ended_at: selected.ended_at,
        })
    }
}

/// What a verified winning outcome decided of each requirement, without the
/// detail beside it.
#[derive(Debug)]
pub struct Judged {
    /// The result.
    pub result_id: VerificationResultId,
    /// The outcome of each requirement; a requirement judged several times
    /// has its first.
    pub outcomes: BTreeMap<TaskId, RequirementOutcome>,
    /// What [`Self::outcomes`] occupies, charged while it is held.
    pub memory: ByteCharge,
}

/// A revision's last fact, decoded no further than its requirement outcomes.
#[derive(Deserialize)]
pub(crate) struct JudgedFact {
    /// The selection, when the fact is one.
    selected: Option<JudgedSelection>,
}

/// The parts of a terminal selection a dependent execution reads.
#[derive(Deserialize)]
struct JudgedSelection {
    /// The result identity.
    result_id: VerificationResultId,
    /// The outcome.
    outcome: JudgedOutcome,
}

/// The requirements of one outcome.
#[derive(Deserialize)]
struct JudgedOutcome {
    /// Each judgment, in order.
    requirements: Vec<Judgment>,
}

/// One requirement's judgment.
#[derive(Deserialize)]
struct Judgment {
    /// The requirement.
    id: TaskId,
    /// What was decided.
    outcome: RequirementOutcome,
}

impl JudgedFact {
    /// The judgments of the outcome the fact selects, if it selects one,
    /// keeping of `memory`, which covers the decoded fact, only what they
    /// occupy.
    pub(crate) fn judged(self, mut memory: ByteCharge) -> Option<Judged> {
        let selected = self.selected?;
        let mut outcomes = BTreeMap::new();
        let mut kept: u64 = 0;
        for judgment in selected.outcome.requirements {
            let length = judgment.id.as_str().len();
            outcomes.entry(judgment.id).or_insert_with(|| {
                kept += length.next_multiple_of(16) as u64;
                judgment.outcome
            });
        }
        kept += Footprint::directory::<(TaskId, RequirementOutcome)>(outcomes.len());
        memory.shrink(memory.bytes().saturating_sub(kept));
        Some(Judged {
            result_id: selected.result_id,
            outcomes,
            memory,
        })
    }
}

/// How an execution ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    /// With the result it settled on.
    Won(Won),
    /// Without one, whatever its history had selected by then.
    Stopped(VerificationError),
}

/// What only a terminal version records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    /// The exact history revision the execution ended at; `None` when its
    /// input was never activated.
    pub selected: Option<Pointer>,
    /// How it ended.
    pub disposition: Disposition,
}

/// The settlement columns of one committed queue row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The execution.
    pub execution: ExecutionId,
    /// The committed lifecycle version.
    pub version: i64,
    /// The status it recorded.
    pub status: VerificationExecutionStatus,
    /// The selected history revision.
    pub selected: Option<Pointer>,
    /// The sanitized error, which work waiting for a retry has too.
    pub error: Option<VerificationError>,
    /// The result a completed execution settled with.
    pub result_id: Option<VerificationResultId>,
}

/// One publishable version of an execution's lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lifecycle {
    /// The execution.
    pub execution: ExecutionId,
    /// Its committed version.
    pub version: i64,
    /// The status that version records; `waiting` for queued work whose
    /// history ends in a wait.
    pub status: VerificationExecutionStatus,
    /// The digest of its admitted input, once that was activated.
    pub input: Option<Sha256Hex>,
    /// How it ended; `None` while it has not.
    pub terminal: Option<Terminal>,
}

/// Why committed or published lifecycle records contradict each other. Each
/// is an integrity failure: none of the records is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    /// A completed execution's history does not select the result its row
    /// settled with.
    #[error("the selected history does not hold the settled result")]
    ResultMismatch,
    /// A terminal row without a result has no error.
    #[error("an execution ended without a result or an error")]
    Undisposed,
    /// One version was published with two contents.
    #[error("lifecycle version {version} has conflicting records")]
    Conflict {
        /// The version.
        version: i64,
    },
    /// A version follows the one that ended the execution.
    #[error("lifecycle version {version} follows a terminal one")]
    AfterTerminal {
        /// The later version.
        version: i64,
    },
}

impl Lifecycle {
    /// The version `committed` records, joined with the verified `end` of the
    /// history it selects, if it selects one.
    ///
    /// Only a completed execution takes an outcome from `end`: one selected
    /// before a cancellation won stays private. A queue row cannot tell parked
    /// work from work due again, so one still queued reads as `waiting` while
    /// its history ends in a wait.
    ///
    /// # Errors
    /// Returns [`LifecycleError::ResultMismatch`] when a completed row's
    /// result is not the one its history selects, and
    /// [`LifecycleError::Undisposed`] when any other terminal row has no
    /// error.
    pub fn committed(committed: Committed, end: Option<&End>) -> Result<Self, LifecycleError> {
        use VerificationExecutionStatus as Status;
        let disposition = match committed.status {
            Status::Pending | Status::Running | Status::Retrying | Status::Waiting => None,
            Status::Completed => Some(Disposition::Won(
                end.and_then(|end| end.selected)
                    .filter(|won| Some(won.result_id) == committed.result_id)
                    .ok_or(LifecycleError::ResultMismatch)?,
            )),
            Status::Cancelled | Status::TimedOut | Status::Errored => Some(Disposition::Stopped(
                committed.error.ok_or(LifecycleError::Undisposed)?,
            )),
        };
        let status = match committed.status {
            Status::Pending | Status::Retrying if end.is_some_and(|end| end.parked) => {
                Status::Waiting
            }
            status => status,
        };
        Ok(Self {
            execution: committed.execution,
            version: committed.version,
            status,
            input: end.map(|end| end.input),
            terminal: disposition.map(|disposition| Terminal {
                selected: committed.selected,
                disposition,
            }),
        })
    }
}

/// The current one of an execution's `published` records, whose version
/// `lifecycle` names; `None` when there is none. They may come in any order
/// and are sorted in place by version, the current one last, so nothing is
/// allocated or copied. An identical repeat counts once, and a missing
/// intermediate version was coalesced.
///
/// # Errors
/// Returns [`LifecycleError::Conflict`] when a version has two contents and
/// [`LifecycleError::AfterTerminal`] when one follows a terminal version, so
/// two terminal identities are never resolved by choosing one.
pub fn latest<T>(
    published: &mut [T],
    lifecycle: impl Fn(&T) -> &Lifecycle,
) -> Result<Option<&T>, LifecycleError> {
    published.sort_unstable_by_key(|record| lifecycle(record).version);
    for pair in published.windows(2) {
        let (record, next) = (lifecycle(&pair[0]), lifecycle(&pair[1]));
        if record.version == next.version && record != next {
            return Err(LifecycleError::Conflict {
                version: record.version,
            });
        }
    }
    let Some(newest) = published.last() else {
        return Ok(None);
    };
    let version = lifecycle(newest).version;
    let ended = |record: &Lifecycle| record.version < version && record.terminal.is_some();
    if published.iter().any(|record| ended(lifecycle(record))) {
        return Err(LifecycleError::AfterTerminal { version });
    }
    Ok(Some(newest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The committed row of `execution` at `version` in `status`.
    fn row(execution: ExecutionId, version: i64, status: VerificationExecutionStatus) -> Committed {
        Committed {
            execution,
            version,
            status,
            selected: Some(Pointer {
                revision: 4,
                digest: Sha256Hex::from([4; 32]),
            }),
            error: None,
            result_id: None,
        }
    }

    /// An end selecting `result_id`.
    fn end(result_id: VerificationResultId) -> End {
        End {
            input: Sha256Hex::from([1; 32]),
            selected: Some(Won {
                result_id,
                verdict: VerificationVerdict::Failed,
                started_at: DateTime::UNIX_EPOCH,
                ended_at: DateTime::UNIX_EPOCH,
            }),
            parked: false,
        }
    }

    /// Only the settled result is published: a completed row takes exactly
    /// the outcome it settled with, a stopped one keeps its own error and
    /// hides the outcome its history had selected, and work still running
    /// shows neither.
    ///
    /// # Panics
    /// Panics when a losing outcome is published or a mismatch accepted.
    #[test]
    fn only_the_settled_disposition_is_published() {
        let execution = ExecutionId::new_v7();
        let result = VerificationResultId::new_v7();
        let end = end(result);
        let error = VerificationError {
            code: "cancelled".to_owned(),
            message: "stopped".to_owned(),
        };

        let mut completed = row(execution, 3, VerificationExecutionStatus::Completed);
        completed.result_id = Some(result);
        let won = Lifecycle::committed(completed.clone(), Some(&end)).expect("the result agrees");
        assert_eq!(
            won.terminal.map(|terminal| terminal.disposition),
            end.selected.map(Disposition::Won)
        );
        completed.result_id = Some(VerificationResultId::new_v7());
        for end in [Some(&end), None] {
            assert_eq!(
                Lifecycle::committed(completed.clone(), end),
                Err(LifecycleError::ResultMismatch)
            );
        }

        let mut cancelled = row(execution, 3, VerificationExecutionStatus::Cancelled);
        assert_eq!(
            Lifecycle::committed(cancelled.clone(), Some(&end)),
            Err(LifecycleError::Undisposed)
        );
        cancelled.error = Some(error.clone());
        let stopped = Lifecycle::committed(cancelled.clone(), Some(&end)).expect("it has an error");
        assert_eq!(
            stopped.terminal,
            Some(Terminal {
                selected: cancelled.selected,
                disposition: Disposition::Stopped(error.clone()),
            })
        );

        let mut retrying = row(execution, 3, VerificationExecutionStatus::Retrying);
        retrying.error = Some(error);
        let retrying = Lifecycle::committed(retrying, Some(&end)).expect("it has not ended");
        assert_eq!((retrying.terminal, retrying.input), (None, Some(end.input)));
    }

    /// Queued work whose history ends in a wait is published as waiting,
    /// whether it was retried before or not; a claim that runs it and a
    /// cancellation keep their own status.
    ///
    /// # Panics
    /// Panics when another status is published.
    #[test]
    fn only_queued_work_that_parked_is_waiting() {
        use VerificationExecutionStatus as Status;
        let parked = End {
            parked: true,
            ..End::admitted(Sha256Hex::from([1; 32]))
        };
        for (status, published) in [
            (Status::Pending, Status::Waiting),
            (Status::Retrying, Status::Waiting),
            (Status::Running, Status::Running),
            (Status::Cancelled, Status::Cancelled),
        ] {
            let mut committed = row(ExecutionId::new_v7(), 3, status);
            committed.error = Some(VerificationError {
                code: "earlier".to_owned(),
                message: "earlier".to_owned(),
            });
            let lifecycle = Lifecycle::committed(committed, Some(&parked)).expect("valid");
            assert_eq!(lifecycle.status, published, "{status:?}");
        }
    }

    /// Whatever the order, repeats and gaps, the greatest version is current;
    /// a version with two contents, and any version after a terminal one, are
    /// refused rather than chosen between.
    ///
    /// # Panics
    /// Panics when another version is chosen or a contradiction is accepted.
    #[test]
    fn the_greatest_version_is_current_and_contradictions_are_refused() {
        let execution = ExecutionId::new_v7();
        let record = |version, status, result| {
            let mut committed = row(execution, version, status);
            committed.result_id = Some(result);
            Lifecycle::committed(committed, Some(&end(result))).expect("a valid version")
        };
        let result = VerificationResultId::new_v7();
        let admitted = record(1, VerificationExecutionStatus::Pending, result);
        let running = record(2, VerificationExecutionStatus::Running, result);
        let terminal = record(5, VerificationExecutionStatus::Completed, result);
        let other = VerificationResultId::new_v7();

        let latest = |mut published: Vec<Lifecycle>| {
            let current = latest(&mut published, |version| version)?;
            Ok(current.cloned())
        };
        assert_eq!(latest(vec![]), Ok(None));
        assert_eq!(
            latest(vec![
                terminal.clone(),
                admitted.clone(),
                terminal.clone(),
                running
            ]),
            Ok(Some(terminal.clone()))
        );
        assert_eq!(
            latest(vec![
                terminal.clone(),
                record(5, VerificationExecutionStatus::Completed, other)
            ]),
            Err(LifecycleError::Conflict { version: 5 })
        );
        for later in [
            record(6, VerificationExecutionStatus::Completed, other),
            record(6, VerificationExecutionStatus::Running, result),
        ] {
            assert_eq!(
                latest(vec![later, terminal.clone(), admitted.clone()]),
                Err(LifecycleError::AfterTerminal { version: 6 })
            );
        }
    }
}
