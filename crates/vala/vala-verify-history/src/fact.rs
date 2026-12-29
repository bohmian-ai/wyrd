//! The facts one execution's incremental history records, and their fold.
//!
//! A live writer changes its [`ExecutionState`] and captures the [`Fact`]
//! that change made, where it made it, so an attempt released and used again
//! keeps both occurrences. Folding the captured facts in order over the
//! admitted input rebuilds exactly that state.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wyrd_runtime::AcceptedAuthority;
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::card::verifier::SourceText;
use wyrd_spec::ids::{EvidenceId, ExecutionId, SlotName, VerificationResultId};
use wyrd_spec::verification::execution::{
    InputDeclaration, InputWait, InvocationSettlement, Producer, PullRequestActivation,
};
use wyrd_spec::verification::state::{
    AcceptedPublication, ControlRecord, ExecutionIdentity, ExecutionState, InvocationRecord,
    RecordedApproval, TerminalFailure, TerminalSelection,
};

use wyrd_spec::verification::{DriftWindow, GroupSnapshot, GroupSourceSnapshot, TaskId};

use crate::{Extent, Footprint};

/// A scheduled drift execution's frozen population: its window and the
/// observation `record_id`s selected in it at preparation, possibly none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleSelector {
    /// The occurrence's `created_at` window.
    pub window: DriftWindow,
    /// The selected observations, in `record_id` order.
    pub record_ids: Vec<String>,
}

/// A group execution's settled selection: the half-open admission range it
/// was selected over and each source slot's ordered references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSelector {
    /// The admission range the membership was selected over.
    pub range: SelectionRange,
    /// Each source slot's ordered selection.
    pub slots: BTreeMap<SlotName, SlotSelection>,
}

impl GroupSelector {
    /// The public status projection: each slot's authored source and its
    /// executions in list order.
    #[must_use]
    pub fn snapshot(&self) -> GroupSnapshot {
        GroupSnapshot {
            sources: self
                .slots
                .iter()
                .map(|(slot, selection)| {
                    (
                        slot.clone(),
                        GroupSourceSnapshot {
                            reference: selection.reference.clone(),
                            execution_ids: selection
                                .executions
                                .iter()
                                .map(|source| source.execution_id)
                                .collect(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// A half-open `[start, end)` range of managed `wyrd_ingested_at` admission
/// times; `start` equals `end` when nothing was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionRange {
    /// The earliest selected admission time.
    pub start: DateTime<Utc>,
    /// The exclusive cutoff: the group's PostgreSQL due time.
    pub end: DateTime<Utc>,
}

/// One source slot's selection: its authored source and, in list order, each
/// source execution with its selected result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotSelection {
    /// The authored source declaration, naming the field the slot reads.
    pub reference: SourceText,
    /// Each source execution in list order.
    pub executions: Vec<SourceRef>,
}

/// One selected source execution and its selected result, `None` when none
/// was visible, so its outcome value is null.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    /// The source execution.
    pub execution_id: ExecutionId,
    /// The selected result revision.
    pub result_id: Option<VerificationResultId>,
}

/// The accepted request a caller's queued submission was made with, beside
/// the inputs and routes its [`Admission`] already holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submitted {
    /// The request's `Idempotency-Key`, when it carried one.
    pub idempotency_key: Option<String>,
    /// SHA-256 of the canonical request, when it was keyed.
    pub request_sha256: Option<Sha256Hex>,
    /// The caller's verified effective authority, without credentials.
    pub authority: AcceptedAuthority,
}

/// What activated a queued execution, frozen before it was admitted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// One caller's submission.
    Submission(Box<Submitted>),
    /// One scheduled occurrence's window and population.
    Schedule(ScheduleSelector),
    /// One due group's cumulative selection.
    Group(GroupSelector),
    /// One pull request at its exact base and head.
    PullRequest(PullRequestActivation),
}

/// The pinned input of one execution: the only content of revision zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    /// The exact Verifier, subject and scope the execution was admitted for.
    pub identity: ExecutionIdentity,
    /// The inputs it was admitted with.
    pub inputs: BTreeMap<SlotName, InputDeclaration>,
    /// The Agent route overrides accepted with it, by the task each replaces.
    /// Absent from the record when there are none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub routes: BTreeMap<TaskId, ExecutionRoute>,
    /// What activated it. Absent from the record of a direct execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

impl Admission {
    /// The state of an execution that has recorded nothing since.
    pub(crate) fn state(&self) -> ExecutionState {
        ExecutionState {
            identity: Some(self.identity.clone()),
            ..ExecutionState::default()
        }
    }
}

/// One change to an execution's state.
///
/// A writer borrows the content it already holds; a decoded fact owns it.
/// An invocation is named by its sequence, never by its producer, which a
/// released attempt shares with the attempt that replaces it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Fact<'a> {
    /// An invocation attempt started.
    Began {
        /// The attempt's place in commit order.
        sequence: i64,
        /// The step or requirement and its attempt.
        producer: Cow<'a, Producer>,
    },
    /// An unsettled attempt spent tool requests or gave its attempt back.
    Spent {
        /// The attempt.
        sequence: i64,
        /// Requests spent so far.
        tool_calls: u32,
        /// Whether the attempt is released, so a later one replays it.
        released: bool,
    },
    /// An attempt settled.
    Settled {
        /// The attempt.
        sequence: i64,
        /// Its result.
        settlement: Cow<'a, InvocationSettlement>,
    },
    /// A publication was accepted.
    Published(Cow<'a, AcceptedPublication>),
    /// A scheduling decision was frozen.
    Control(Cow<'a, ControlRecord>),
    /// An approval occurrence was reached.
    Approval(Cow<'a, RecordedApproval>),
    /// The execution waits for exactly these deferred inputs.
    Waiting(Cow<'a, BTreeSet<SlotName>>),
    /// These tasks, and no others, hold for deferred inputs.
    InputWaits(Cow<'a, [InputWait]>),
    /// A deferred input was supplied from published evidence.
    Evidence {
        /// The input.
        slot: Cow<'a, SlotName>,
        /// The evidence.
        evidence: EvidenceId,
    },
    /// An Agent session recorded a turn.
    Turn {
        /// The session.
        session: Cow<'a, str>,
        /// The serialized turn, whose member order is part of its content.
        turn: Cow<'a, Value>,
    },
    /// The terminal outcome was selected.
    Selected(Cow<'a, TerminalSelection>),
    /// The execution ended without an outcome.
    Failed(Cow<'a, TerminalFailure>),
}

impl Fact<'_> {
    /// Whether this ends the history: nothing follows it.
    const fn closes(&self) -> bool {
        matches!(self, Self::Selected(_) | Self::Failed(_))
    }

    /// Make this change to `state`.
    ///
    /// # Errors
    /// Returns why the change cannot follow `state`, which no writer
    /// records.
    fn apply(self, state: &mut ExecutionState) -> Result<(), &'static str> {
        if state.terminal.is_some() || state.failure.is_some() {
            return Err("a fact follows the terminal decision");
        }
        match self {
            Self::Began { sequence, producer } => {
                next(state, sequence)?;
                state.invocations.push(InvocationRecord {
                    sequence,
                    producer: producer.into_owned(),
                    settlement: None,
                    tool_calls_spent: 0,
                    released: false,
                });
            }
            Self::Spent {
                sequence,
                tool_calls,
                released,
            } => {
                let record = unsettled(state, sequence)?;
                if tool_calls < record.tool_calls_spent {
                    return Err("a tool spend decreases");
                }
                record.tool_calls_spent = tool_calls;
                record.released = released;
            }
            Self::Settled {
                sequence,
                settlement,
            } => unsettled(state, sequence)?.settlement = Some(settlement.into_owned()),
            Self::Published(accepted) => {
                next(state, accepted.sequence)?;
                state.publications.push(accepted.into_owned());
            }
            Self::Control(control) => {
                if state
                    .controls
                    .iter()
                    .any(|held| held.decides_same(&control))
                {
                    return Err("a scheduling decision is made twice");
                }
                let mut control = control.into_owned();
                if let ControlRecord::Items { items, .. } = &mut control {
                    items.shrink_to_fit();
                }
                state.controls.push(control);
            }
            Self::Approval(recorded) => {
                if state
                    .approvals
                    .iter()
                    .any(|held| held.occurrence == recorded.occurrence)
                {
                    return Err("an approval occurrence is reached twice");
                }
                state.approvals.push(recorded.into_owned());
            }
            Self::Waiting(waiting) => state.waiting = waiting.into_owned(),
            Self::InputWaits(waits) => state.input_waits = waits.into_owned(),
            Self::Evidence { slot, evidence } => {
                state.supply(&slot, evidence);
            }
            Self::Turn { session, turn } => {
                state.record_agent_session_turn(&session, turn.into_owned());
            }
            Self::Selected(selection) => {
                state.input_waits.clear();
                state.terminal = Some(selection.into_owned());
            }
            Self::Failed(failure) => {
                state.input_waits.clear();
                state.failure = Some(failure.into_owned());
            }
        }
        Ok(())
    }
}

/// Assign `sequence`, which must be the next of `state`.
///
/// # Errors
/// Returns the reason when it is not.
fn next(state: &mut ExecutionState, sequence: i64) -> Result<(), &'static str> {
    if state.sequence.checked_add(1) != Some(sequence) {
        return Err("an entry is out of sequence");
    }
    state.sequence = sequence;
    Ok(())
}

/// The unsettled, unreleased attempt `sequence` of `state`.
///
/// # Errors
/// Returns the reason when there is none.
fn unsettled(
    state: &mut ExecutionState,
    sequence: i64,
) -> Result<&mut InvocationRecord, &'static str> {
    state
        .invocations
        .iter_mut()
        .find(|record| {
            record.sequence == sequence && record.settlement.is_none() && !record.released
        })
        .ok_or("an attempt that is not running changes")
}

/// Facts captured in order and not yet part of a batch, each encoded once
/// and charged to its ledger while held.
#[derive(Debug)]
pub struct Facts {
    /// How many facts [`Self::payload`] holds.
    count: u32,
    /// Each fact as its big-endian `u64` length and its JSON.
    payload: Payload,
    /// What the facts before the terminal decision take, once it is here;
    /// nothing follows it.
    open: Option<Extent>,
    /// Why a fact could not be encoded; the facts are then incomplete.
    failed: Option<serde_json::Error>,
}

/// Encoded facts whose every allocation is charged before it is made.
#[derive(Debug)]
struct Payload {
    /// The bytes.
    bytes: Vec<u8>,
    /// Their allocation.
    memory: ByteCharge,
}

impl Payload {
    /// Have room for `more` bytes. The old and the new allocation are both
    /// charged while the bytes move, past the ledger's limit if they must:
    /// what a history records was admitted before the work that made it.
    fn reserve(&mut self, more: usize) {
        let (length, held) = (self.bytes.len(), self.bytes.capacity());
        if held - length >= more {
            return;
        }
        let wanted = (length + more).max(held * 2);
        self.memory.grow_infallible(wanted as u64);
        self.bytes.reserve_exact(wanted - length);
        self.memory.shrink(held as u64);
    }
}

impl io::Write for Payload {
    /// Append `bytes`.
    ///
    /// # Errors
    /// Never fails.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.reserve(bytes.len());
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// Nothing is buffered elsewhere.
    ///
    /// # Errors
    /// Never fails.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A frozen batch: its fact count, payload, charge, and what it takes before
/// its terminal decision, if it ends in one.
pub(crate) type Batch = (u32, Vec<u8>, ByteCharge, Option<Extent>);

impl Facts {
    /// No facts, charging later ones to `ledger`.
    #[must_use]
    pub fn new(ledger: &ByteLedger) -> Self {
        Self {
            count: 0,
            payload: Payload {
                bytes: Vec::new(),
                memory: ledger.empty_charge(),
            },
            open: None,
            failed: None,
        }
    }

    /// Append `fact` if `allowed`, given what it would add and its size,
    /// agrees and no terminal decision is here already. Returns whether it
    /// was appended; nothing is allocated for one that was not.
    ///
    /// Its bytes are charged before they are allocated, even past the
    /// ledger's limit. One that does not encode keeps every fact captured
    /// here from becoming a candidate.
    pub fn capture_if(
        &mut self,
        fact: &Fact<'_>,
        allowed: impl FnOnce(Extent, Footprint) -> bool,
    ) -> bool {
        if self.open.is_some() {
            return false;
        }
        let before = self.extent();
        let size = match Footprint::of(fact) {
            Ok(size) => size,
            Err(error) => {
                self.failed.get_or_insert(error);
                return allowed(Extent::default(), Footprint::default());
            }
        };
        let length = usize::try_from(size.encoded).unwrap_or(usize::MAX);
        let payload = self.payload.bytes.len().saturating_add(8);
        let after = Extent::revision(payload.saturating_add(length), self.count + 1);
        if !allowed(after.less(before), size) {
            return false;
        }
        self.append(fact, length);
        if fact.closes() {
            self.open = Some(before);
        }
        true
    }

    /// Append the encoding of `item`, `length` bytes.
    pub(crate) fn append(&mut self, item: &impl Serialize, length: usize) {
        self.payload.reserve(length + 8);
        let prefix = (length as u64).to_be_bytes();
        self.payload.bytes.extend_from_slice(&prefix);
        if let Err(error) = serde_json::to_writer(&mut self.payload, item) {
            self.failed.get_or_insert(error);
        }
        self.count = self.count.saturating_add(1);
    }

    /// What the facts take as one revision; nothing while there are none.
    #[must_use]
    pub fn extent(&self) -> Extent {
        if self.count == 0 {
            return Extent::default();
        }
        Extent::revision(self.payload.bytes.len(), self.count)
    }

    /// Everything a candidate is made of.
    ///
    /// # Errors
    /// Returns the failure of the first fact that did not encode.
    pub(crate) fn into_parts(self) -> Result<Batch, serde_json::Error> {
        match self.failed {
            Some(error) => Err(error),
            None => Ok((
                self.count,
                self.payload.bytes,
                self.payload.memory,
                self.open,
            )),
        }
    }
}

/// Hand each encoded item of `payload`, which must hold exactly `count`, to
/// `take` in order.
///
/// # Errors
/// Returns the reason when a length or the count does not match, and the
/// first one `take` returns.
pub(crate) fn items<'a>(
    payload: &'a [u8],
    count: u32,
    mut take: impl FnMut(&'a [u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut rest = payload;
    for _ in 0..count {
        let (length, after) = rest
            .split_first_chunk::<8>()
            .ok_or("the fact count does not match")?;
        let length = usize::try_from(u64::from_be_bytes(*length))
            .map_err(|_| "a fact exceeds this platform")?;
        let (item, after) = after
            .split_at_checked(length)
            .ok_or("a fact is cut short")?;
        take(item)?;
        rest = after;
    }
    if rest.is_empty() {
        Ok(())
    } else {
        Err("the fact count does not match".to_owned())
    }
}

/// The pinned input revision zero's `payload` holds.
///
/// # Errors
/// Returns why it is not exactly one [`Admission`].
pub(crate) fn admission(payload: &[u8], count: u32) -> Result<Admission, String> {
    let mut admission = None;
    if count == 1 {
        items(payload, count, |input| {
            admission = Some(serde_json::from_slice(input).map_err(|error| error.to_string())?);
            Ok(())
        })?;
    }
    admission.ok_or_else(|| "revision zero is not one input".to_owned())
}

/// Fold the `count` facts of `payload` into `state`, in order, and return the
/// length of the last one.
///
/// # Errors
/// Returns why a fact does not decode or cannot follow those before it.
pub(crate) fn fold(
    state: &mut ExecutionState,
    payload: &[u8],
    count: u32,
) -> Result<usize, String> {
    let mut last = 0;
    items(payload, count, |item| {
        last = item.len();
        serde_json::from_slice::<Fact<'_>>(item)
            .map_err(|error| error.to_string())?
            .apply(state)?;
        Ok(())
    })?;
    Ok(last)
}
