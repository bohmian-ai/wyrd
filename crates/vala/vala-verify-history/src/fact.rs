//! The facts one execution's incremental history records, and their fold.
//!
//! A live writer changes its [`ExecutionState`] and captures the [`Fact`]
//! that change made, where it made it, so an attempt released and used again
//! keeps both occurrences. Folding the captured facts in order over the
//! admitted input rebuilds exactly that state.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::ids::{EvidenceId, SlotName};
use wyrd_spec::verification::execution::{
    InputDeclaration, InputWait, InvocationSettlement, Producer,
};
use wyrd_spec::verification::state::{
    AcceptedPublication, ControlRecord, ExecutionIdentity, ExecutionState, InvocationRecord,
    RecordedApproval, TerminalFailure, TerminalSelection,
};

/// The pinned input of one execution: the only content of revision zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    /// The exact Verifier, subject and scope the execution was admitted for.
    pub identity: ExecutionIdentity,
    /// The inputs it was admitted with.
    pub inputs: BTreeMap<SlotName, InputDeclaration>,
}

impl Admission {
    /// The state of an execution that has recorded nothing since.
    pub(crate) fn state(&self) -> ExecutionState {
        ExecutionState {
            identity: Some(self.identity.clone()),
            ..ExecutionState::fresh()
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
                state.controls.push(control.into_owned());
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
    payload: Vec<u8>,
    /// The payload's bytes.
    memory: ByteCharge,
    /// Why a fact could not be encoded; the facts are then incomplete.
    failed: Option<serde_json::Error>,
}

impl Facts {
    /// No facts, charging later ones to `ledger`.
    #[must_use]
    pub fn new(ledger: &ByteLedger) -> Self {
        Self {
            count: 0,
            payload: Vec::new(),
            memory: ledger.empty_charge(),
            failed: None,
        }
    }

    /// Append `fact`.
    ///
    /// The change it describes has already happened, so its bytes are charged
    /// even past the ledger's limit. One that does not encode keeps every
    /// fact captured here from becoming a candidate.
    pub fn capture(&mut self, fact: &Fact<'_>) {
        self.append(fact);
    }

    /// Append the encoding of `item`.
    pub(crate) fn append(&mut self, item: &impl Serialize) {
        let start = self.payload.len();
        self.payload.extend_from_slice(&[0; 8]);
        if let Err(error) = serde_json::to_writer(&mut self.payload, item) {
            self.payload.truncate(start);
            self.failed.get_or_insert(error);
            return;
        }
        let length = (self.payload.len() - start - 8) as u64;
        self.payload[start..start + 8].copy_from_slice(&length.to_be_bytes());
        self.count = self.count.saturating_add(1);
        self.memory.grow_infallible(length + 8);
    }

    /// The count, encoded payload and charge.
    ///
    /// # Errors
    /// Returns the failure of the first fact that did not encode.
    pub(crate) fn into_parts(self) -> Result<(u32, Vec<u8>, ByteCharge), serde_json::Error> {
        match self.failed {
            Some(error) => Err(error),
            None => Ok((self.count, self.payload, self.memory)),
        }
    }
}

/// The encoded items of `payload`, which must hold exactly `count`.
///
/// # Errors
/// Returns the reason when a length or the count does not match.
fn items(payload: &[u8], count: u32) -> Result<Vec<&[u8]>, &'static str> {
    let mut items = Vec::new();
    let mut rest = payload;
    while let Some((length, after)) = rest.split_first_chunk::<8>() {
        let length = usize::try_from(u64::from_be_bytes(*length))
            .map_err(|_| "a fact exceeds this platform")?;
        let (item, after) = after
            .split_at_checked(length)
            .ok_or("a fact is cut short")?;
        items.push(item);
        rest = after;
    }
    if !rest.is_empty() || u32::try_from(items.len()) != Ok(count) {
        return Err("the fact count does not match");
    }
    Ok(items)
}

/// The pinned input revision zero's `payload` holds.
///
/// # Errors
/// Returns why it is not exactly one [`Admission`].
pub(crate) fn admission(payload: &[u8], count: u32) -> Result<Admission, String> {
    match items(payload, count)?[..] {
        [input] => serde_json::from_slice(input).map_err(|error| error.to_string()),
        _ => Err("revision zero is not one input".to_owned()),
    }
}

/// Fold the `count` facts of `payload` into `state`, in order.
///
/// # Errors
/// Returns why a fact does not decode or cannot follow those before it.
pub(crate) fn fold(state: &mut ExecutionState, payload: &[u8], count: u32) -> Result<(), String> {
    for item in items(payload, count)? {
        serde_json::from_slice::<Fact<'_>>(item)
            .map_err(|error| error.to_string())?
            .apply(state)?;
    }
    Ok(())
}
