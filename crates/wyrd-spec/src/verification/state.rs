//! The recoverable state of one Verifier execution.
//!
//! [`ExecutionState`] is the complete logical state an execution resumes
//! from: every invocation attempt and its settlement, every accepted
//! publication with the exact File descriptors that hold its bytes, the
//! exact execution identity, and the selected terminal outcome or the
//! failure the execution ended with. It is held in memory only: what is
//! stored is the input and the changes recorded since, which a replacement
//! worker folds back into this state. Runtime handles and credentials are
//! never part of it, file bytes stay in verification File storage, and
//! hosted Agent session continuations retain only from the latest
//! compaction checkpoint onward.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::TaskId;
use super::execution::{
    ExecutedOutcome, InputWait, InvocationSettlement, Producer, Publication, Speculation,
};
use super::{VerificationError, VerificationExecutionStatus};
use crate::auth::Sha256Hex;
use crate::ids::{ApprovalId, CardUid, EvidenceId, GroupId, SlotName, VerificationResultId};
use crate::reference::CardRef;
use crate::storage::StoredObjectRef;

/// The complete recoverable state of one execution at one accepted revision.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExecutionState {
    /// The exact execution identity every revision records, so retained
    /// reads never consult the registry; `None` only before the first
    /// revision.
    pub identity: Option<ExecutionIdentity>,
    /// The last entry sequence assigned; each new invocation attempt or
    /// publication takes the next one, so listings keep commit order.
    pub sequence: i64,
    /// Every invocation attempt still recorded, in sequence order. An
    /// attempt refused capacity before it ran is removed again.
    pub invocations: Vec<InvocationRecord>,
    /// Every accepted publication, in sequence order.
    pub publications: Vec<AcceptedPublication>,
    /// Every scheduling decision recovery must reproduce rather than make
    /// again: frozen fanout items and settled speculative dispositions.
    pub controls: Vec<ControlRecord>,
    /// The selected terminal outcome, once the execution produced one.
    pub terminal: Option<TerminalSelection>,
    /// How the execution ended without an outcome, once it did; never
    /// recorded beside a [`Self::terminal`] outcome.
    pub failure: Option<TerminalFailure>,
    /// The deferred inputs the execution was parked waiting for when no
    /// runnable step remained; empty while it runs or once it decided.
    pub waiting: BTreeSet<SlotName>,
    /// The published deferred evidence each deferred input was supplied
    /// from, once accepted; a resumption reads exactly this evidence.
    pub evidence: BTreeMap<SlotName, EvidenceId>,
    /// Every approval occurrence the execution reached, with the identity
    /// a decision names, in the order first reached. An occurrence stays
    /// once recorded; its decision is accepted beside the state, never in it.
    pub approvals: Vec<RecordedApproval>,
    /// The tasks the engine last reported holding for deferred inputs not
    /// yet consumed, in task order; empty once decided.
    pub input_waits: Vec<InputWait>,
    /// Persisted hosted Agent session turns keyed by session identifier,
    /// retaining from the latest compaction checkpoint onward so recovery
    /// resumes across replicas without unbounded state growth.
    pub agent_sessions: BTreeMap<String, Vec<Value>>,
}

/// One logical approval occurrence: an approval step, with its fanout item
/// and repeat iteration when the step fans out or repeats.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalOccurrence {
    /// The approval step.
    pub step: TaskId,
    /// Zero-based fanout item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
    /// Zero-based repeat iteration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<u32>,
    /// What the approver is asked.
    pub message: String,
}

/// An approval occurrence an execution reached and the server-issued
/// identity a decision names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedApproval {
    /// Derived from the execution and the occurrence.
    pub approval_id: ApprovalId,
    /// The occurrence.
    pub occurrence: ApprovalOccurrence,
}

/// The exact identities an execution was accepted for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionIdentity {
    /// The exact Verifier executed.
    pub verifier: CardRef,
    /// The exact subject judged.
    pub subject: CardRef,
    /// The deployment environment tag the execution was invoked with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_environment: Option<String>,
    /// Caller group the execution belongs to, or the group it judges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<GroupId>,
    /// Binding owner of a background execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_card_uid: Option<CardUid>,
}

/// How an execution ended without an outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalFailure {
    /// `cancelled`, `timed_out`, or `errored`.
    pub status: VerificationExecutionStatus,
    /// The sanitized terminal error.
    pub error: VerificationError,
    /// When the execution ended.
    pub ended_at: DateTime<Utc>,
}

/// One recorded invocation attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationRecord {
    /// The attempt's place in commit order.
    pub sequence: i64,
    /// The invoked step or requirement and its one-based attempt.
    pub producer: Producer,
    /// The committed settlement; `None` while the attempt is unsettled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement: Option<InvocationSettlement>,
    /// Tool requests the attempt's invocation had spent, recorded as each
    /// request spends, so a reclaimed invocation resumes from the latest
    /// persisted count.
    #[serde(default)]
    pub tool_calls_spent: u32,
    /// Whether the refused attempt retained nothing: it spends no retry, is
    /// not reported as an invocation, and is kept only for
    /// [`Self::tool_calls_spent`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub released: bool,
}

/// One recorded scheduling decision of an execution.
///
/// A decision is recorded before anything it releases runs, and never
/// changes once recorded: recovery reads it back instead of deciding again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlRecord {
    /// The complete ordered array an `items` fanout step expands, frozen
    /// before its first item is dispatched.
    Items {
        /// The fanout step.
        step: TaskId,
        /// Every item, in original order.
        items: Vec<Value>,
    },
    /// A speculative step's settled disposition.
    Disposition {
        /// The speculative step.
        step: TaskId,
        /// Admitted, discarded, or blocked.
        speculation: Speculation,
        /// Why the condition decided as it did.
        reason: String,
    },
}

impl ExecutionState {
    /// The recorded disposition of `step`'s contribution: what its
    /// speculative guard decided, or `none` when nothing was recorded.
    #[must_use]
    pub fn speculation(&self, step: &TaskId) -> Speculation {
        self.controls
            .iter()
            .find_map(|control| match control {
                ControlRecord::Disposition {
                    step: decided,
                    speculation,
                    ..
                } if decided == step => Some(*speculation),
                _ => None,
            })
            .unwrap_or(Speculation::None)
    }
}

impl ControlRecord {
    /// The step this decision is about.
    #[must_use]
    pub const fn step(&self) -> &TaskId {
        match self {
            Self::Items { step, .. } | Self::Disposition { step, .. } => step,
        }
    }

    /// Whether `other` is the same kind of decision about the same step, so
    /// at most one of them may be recorded.
    #[must_use]
    pub fn decides_same(&self, other: &Self) -> bool {
        self.step() == other.step() && std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// One accepted publication and its private custody.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedPublication {
    /// The publication's place in commit order.
    pub sequence: i64,
    /// The publication as public reads return it.
    pub publication: Publication,
    /// The accepting call's identity, stable across its replays.
    pub call_id: String,
    /// Digest of the accepting call's canonical arguments.
    pub arguments: Sha256Hex,
    /// The completed File descriptor of each manifest file, in manifest
    /// order; empty for JSON. Private server metadata, never a public read.
    pub objects: Vec<StoredObjectRef>,
    /// The bytes the publication retains, charged to the execution's budget.
    pub retained_bytes: u64,
}

/// The terminal outcome an execution selected, which every later entry
/// delivers again instead of executing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSelection {
    /// The result identity every delivery of the outcome carries.
    pub result_id: VerificationResultId,
    /// When the selected run started.
    pub started_at: DateTime<Utc>,
    /// When it ended.
    pub ended_at: DateTime<Utc>,
    /// The outcome.
    pub outcome: ExecutedOutcome,
}

impl ExecutionState {
    /// Supply deferred input `slot` from published `evidence`, which ends
    /// every wait for it and drops a task left waiting for nothing, and
    /// report whether anything changed.
    pub fn supply(&mut self, slot: &SlotName, evidence: EvidenceId) -> bool {
        let mut waited = self.waiting.remove(slot);
        for wait in &mut self.input_waits {
            waited |= wait.slots.remove(slot);
        }
        self.input_waits.retain(|wait| !wait.slots.is_empty());
        self.evidence.insert(slot.clone(), evidence) != Some(evidence) || waited
    }

    /// Record one serialized hosted Agent session turn for `session_id`.
    ///
    /// When `turn` carries a non-null `"compaction"` checkpoint, superseded
    /// earlier turns for `session_id` are pruned before appending so retained
    /// state stays bounded from the latest checkpoint onward.
    pub fn record_agent_session_turn(&mut self, session_id: &str, turn: Value) {
        let turns = self
            .agent_sessions
            .entry(session_id.to_owned())
            .or_default();
        if is_checkpoint(&turn) {
            turns.clear();
        }
        turns.push(turn);
    }

    /// The latest compaction checkpoint turn recorded for `session_id`,
    /// whatever turns were recorded after it.
    #[must_use]
    pub fn agent_session_checkpoint(&self, session_id: &str) -> Option<&Value> {
        self.agent_sessions
            .get(session_id)?
            .iter()
            .rev()
            .find(|turn| is_checkpoint(turn))
    }
}

/// Whether a serialized Agent session `turn` carries a compaction checkpoint.
fn is_checkpoint(turn: &Value) -> bool {
    turn.get("compaction").is_some_and(|value| !value.is_null())
}

#[cfg(test)]
mod tests {
    use super::{ControlRecord, ExecutionState, Speculation, TaskId};

    /// A step's recorded disposition is what inspection reports; a step
    /// with none recorded reports `none`.
    ///
    /// # Panics
    /// Panics when a recorded disposition is not reported, or an
    /// undecided step reports one.
    #[test]
    fn recorded_dispositions_are_reported() {
        let critic = TaskId::new("critic").expect("valid step id");
        let reader = TaskId::new("reader").expect("valid step id");
        let state = ExecutionState {
            controls: vec![ControlRecord::Disposition {
                step: critic.clone(),
                speculation: Speculation::Discarded,
                reason: "the reader failed".to_owned(),
            }],
            ..ExecutionState::default()
        };
        assert_eq!(state.speculation(&critic), Speculation::Discarded);
        assert_eq!(state.speculation(&reader), Speculation::None);
    }

    /// Recording a compaction checkpoint turn prunes superseded earlier turns
    /// for that session while keeping subsequent turns and leaving unrelated
    /// sessions untouched.
    ///
    /// # Panics
    /// Panics when superseded turns are not pruned or another session changes.
    #[test]
    fn agent_session_turns_prune_prior_turns_on_compaction_checkpoint() {
        let mut state = ExecutionState::default();
        let session = "exec:step:inspect:-:-";
        let other = "exec:step:other:-:-";
        state.record_agent_session_turn(
            session,
            serde_json::json!({ "role": "user", "content": "initial" }),
        );
        state.record_agent_session_turn(
            session,
            serde_json::json!({ "role": "assistant", "content": "tool exchange" }),
        );
        state.record_agent_session_turn(
            other,
            serde_json::json!({ "role": "user", "content": "untouched" }),
        );
        state.record_agent_session_turn(
            session,
            serde_json::json!({
                "role": "assistant",
                "content": "checkpoint",
                "compaction": { "method": "summary" }
            }),
        );
        state.record_agent_session_turn(
            session,
            serde_json::json!({ "role": "assistant", "content": "post-checkpoint" }),
        );

        assert_eq!(state.agent_sessions[session].len(), 2);
        assert_eq!(state.agent_sessions[session][0]["content"], "checkpoint");
        assert_eq!(
            state.agent_sessions[session][1]["content"],
            "post-checkpoint"
        );
        assert_eq!(state.agent_sessions[other].len(), 1);
    }
}
