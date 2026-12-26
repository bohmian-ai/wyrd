//! The call, value and output contracts between the graph and its executors.
//!
//! The graph resolves every reference a block binds, then hands the block to
//! an [`ActionExecutor`] (steps, which produce data) or a [`CheckExecutor`]
//! (requirement checks, which produce a [`Verdict`]). Executors receive
//! values, never references, and return outputs rather than writing shared
//! state.
//!
//! The graph owns the deadline and cancellation: it races each call against
//! [`BlockCall::deadline`] and drops the future to cancel it, so an executor
//! must release its resources on drop. Executors are constructed per
//! execution with the accepted caller authority; [`Position`] decides what a
//! call may do inside that authority, such as whether an Agent gets tools.
//! A [`BlockError`] is either retryable, spending the step's retry budget,
//! or terminal, making the block inconclusive at once.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::time::Instant;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::card::verifier::{Action, Check, PathSegment};
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::{
    CallProvenance, InputDeclaration, Producer, PublicationCollection, RequirementDetail, Verdict,
};
use wyrd_spec::verification::{PublicationName, TaskId};

use crate::calls::ToolCalls;
use crate::error::{BlockError, EngineError};

/// Where a block sits in the Verifier, which fixes what it may read and do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position<'a> {
    /// A step action; Agents may use their declared tools.
    Step,
    /// A step requirement's check, run right after that step succeeds.
    StepCheck {
        /// The owning step.
        step: &'a TaskId,
    },
    /// A Verifier requirement's check, run after every step settled.
    VerifierCheck,
}

/// One resolved binding value.
#[derive(Debug, Clone, PartialEq)]
pub enum CallValue {
    /// JSON data: inline input, step output, status, or verdict field.
    Json(BoundJson),
    /// Pinned original evidence a media slot names; executors fetch bytes.
    Evidence(InputDeclaration),
    /// `steps.<id>.publications.<name>`: what `producer`, the step's
    /// successful attempt, published under `name`. The host mounts it, or
    /// refuses the call before it runs when no such publication exists.
    Publication {
        /// The successful producer attempt.
        producer: Producer,
        /// The logical name.
        name: PublicationName,
    },
    /// `steps.<id>.publications`: the settled step's collection, whose
    /// `entries` the host fills from the execution's admitted publications.
    Publications {
        /// The producer step.
        step: TaskId,
        /// Its status and attempts, with no entries yet.
        collection: PublicationCollection,
    },
}

/// The JSON one binding reads, dereferencing to the selected value.
///
/// A selection naming one value of the run's pinned evidence or of a settled
/// step's output points at that value where it is held, so binding copies
/// nothing however large it is. A wildcard selection, which builds a new
/// array, and a constant or derived value, such as a step status, are owned.
#[derive(Debug, Clone)]
pub struct BoundJson(Bound);

/// Where a [`BoundJson`] value is held.
#[derive(Debug, Clone)]
enum Bound {
    /// A value the binding owns.
    Owned(Value),
    /// The value at `path` in the JSON evidence `slot`.
    Evidence {
        /// The run's pinned evidence.
        evidence: Arc<BTreeMap<SlotName, InputDeclaration>>,
        /// The JSON slot selected.
        slot: SlotName,
        /// Field and index selectors below the slot's value.
        path: Vec<PathSegment>,
    },
    /// The value at `path` in a settled step's output.
    Output {
        /// The step's output, shared with the ledger.
        output: Arc<Retained<Value>>,
        /// Field and index selectors below the output.
        path: Vec<PathSegment>,
    },
}

/// The one value field and index selectors name below `value`, borrowed;
/// `None` when a selector matches nothing or is a wildcard.
fn find<'v>(value: &'v Value, path: &[PathSegment]) -> Option<&'v Value> {
    path.iter().try_fold(value, |value, segment| match segment {
        PathSegment::Field(name) => value.get(name),
        PathSegment::Index(index) => value.get(index),
        PathSegment::Wildcard => None,
    })
}

impl BoundJson {
    /// The value at `path` in the JSON evidence `slot`, or `None` when the
    /// slot is not JSON or `path` selects nothing.
    pub fn evidence(
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        slot: &SlotName,
        path: &[PathSegment],
    ) -> Option<Self> {
        let Some(InputDeclaration::Json { value }) = evidence.get(slot) else {
            return None;
        };
        find(value, path)?;
        Some(Self(Bound::Evidence {
            evidence: Arc::clone(evidence),
            slot: slot.clone(),
            path: path.to_vec(),
        }))
    }

    /// The JSON evidence slot this value was selected from and the JSON
    /// pointer (RFC 6901) of the selection within it, or `None` for a value
    /// with no single original coordinate: an owned, wildcard-built, or step
    /// output value.
    #[must_use]
    pub fn origin(&self) -> Option<(&SlotName, String)> {
        let Bound::Evidence { slot, path, .. } = &self.0 else {
            return None;
        };
        let mut pointer = String::new();
        for segment in path {
            let token = match segment {
                PathSegment::Field(name) => name.replace('~', "~0").replace('/', "~1"),
                PathSegment::Index(index) => index.to_string(),
                PathSegment::Wildcard => return None,
            };
            pointer.push('/');
            pointer.push_str(&token);
        }
        Some((slot, pointer))
    }

    /// The value at `path` in a step's `output`, or `None` when `path`
    /// selects nothing.
    pub fn output(output: &Arc<Retained<Value>>, path: &[PathSegment]) -> Option<Self> {
        find(output, path)?;
        Some(Self(Bound::Output {
            output: Arc::clone(output),
            path: path.to_vec(),
        }))
    }
}

impl From<Value> for BoundJson {
    /// A binding that owns `value`.
    fn from(value: Value) -> Self {
        Self(Bound::Owned(value))
    }
}

impl Deref for BoundJson {
    type Target = Value;

    /// The selected value, found again by its selectors over data no one
    /// mutates.
    ///
    /// # Panics
    /// Panics when the selected value is gone, which cannot happen: a shared
    /// binding is built only once its selectors resolve, over immutable
    /// shared data.
    fn deref(&self) -> &Value {
        match &self.0 {
            Bound::Owned(value) => value,
            Bound::Evidence {
                evidence,
                slot,
                path,
            } => match evidence.get(slot) {
                Some(InputDeclaration::Json { value }) => find(value, path),
                _ => None,
            }
            .expect("a bound evidence value stays selectable"),
            Bound::Output { output, path } => {
                find(output, path).expect("a bound step output stays selectable")
            }
        }
    }
}

impl PartialEq for BoundJson {
    /// Bindings are equal when their selected values are.
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

/// A resolved binding plus the original input slots it derives from, so
/// citations returned through it can be checked against reachable evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct CallInput {
    /// The value.
    pub value: CallValue,
    /// Original slots behind the value; empty for constants such as
    /// `requirement.statement`.
    pub sources: BTreeSet<SlotName>,
}

/// One block invocation handed to an executor.
#[derive(Debug, Clone)]
pub struct BlockCall<'a, B> {
    /// Step or requirement ID.
    pub id: &'a TaskId,
    /// Where the block sits.
    pub position: Position<'a>,
    /// The authored action or check.
    pub block: &'a B,
    /// Resolved values by authored input name; an `extract` action binds its
    /// source as `from`.
    pub inputs: BTreeMap<String, CallInput>,
    /// Resolved workspace files by authored path; empty unless the block is
    /// an Agent with a workspace.
    pub workspace: BTreeMap<String, CallInput>,
    /// When the engine cancels this attempt.
    pub deadline: Instant,
    /// The one-based attempt this call is, counting the block's recorded
    /// attempts, so a host attributes what the attempt retains to it.
    pub attempt: u32,
    /// The zero-based fanout item this call serves, when its step fans out.
    pub item_index: Option<u32>,
    /// The zero-based repeat iteration this call serves, when its step
    /// repeats.
    pub iteration_index: Option<u32>,
    /// A handle on the logical invocation's tool-call records, request
    /// allowance, and host-work settlement, shared by every attempt of one
    /// step; the engine keeps their [`ToolCallsOwner`](crate::ToolCallsOwner), settles the work
    /// before retrying or producing a result, and reads the records into the
    /// result whatever the attempt returns.
    pub tool_calls: ToolCalls,
}

impl<B> BlockCall<'_, B> {
    /// The invocation attempt this call is: its block, item, iteration, and
    /// attempt, the identity its retained work is attributed to.
    #[must_use]
    pub fn producer(&self) -> Producer {
        Producer {
            step_id: self.id.clone(),
            item_index: self.item_index,
            iteration_index: self.iteration_index,
            attempt: self.attempt,
        }
    }
}

/// A runtime value and the process memory owned by its hosted buffers.
/// Bindings share this owner. Only the wire value enters a serialized result.
#[derive(Debug)]
pub struct Retained<T> {
    /// The materialized value.
    pub value: T,
    /// Admission for dynamically allocated output, if the producer supplied it.
    pub memory: Option<ByteCharge>,
}

impl<T> From<T> for Retained<T> {
    /// Wrap a value with no hosted allocation to transfer.
    fn from(value: T) -> Self {
        Self {
            value,
            memory: None,
        }
    }
}

impl<T> Deref for Retained<T> {
    type Target = T;

    /// Borrow the value while its buffers stay admitted.
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: PartialEq> PartialEq for Retained<T> {
    /// Accounting identity does not participate in value equality.
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: PartialEq> PartialEq<T> for Retained<T> {
    /// Compare against an ordinary wire value.
    fn eq(&self, other: &T) -> bool {
        self.value == *other
    }
}

impl Retained<Value> {
    /// Admit the independent copy needed for a live checkpoint or binding.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`] before copying if both trees cannot
    /// coexist.
    pub fn duplicate(&self) -> Result<Self, EngineError> {
        let memory = self
            .memory
            .as_ref()
            .map(|held| {
                let mut copy = held.sibling();
                copy.try_grow(held.bytes())
                    .map_err(|e| EngineError::Busy(e.to_string()))?;
                Ok::<_, EngineError>(copy)
            })
            .transpose()?;
        Ok(Self {
            value: self.value.clone(),
            memory,
        })
    }

    /// Move the last binding's buffers, copying only if another reader survives.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`] if a required copy cannot fit.
    pub fn take(output: Arc<Self>) -> Result<Self, EngineError> {
        Arc::try_unwrap(output).or_else(|shared| shared.duplicate())
    }
}

/// Data one step action produced.
#[derive(Debug, PartialEq)]
pub struct ActionOutput {
    /// The output `steps.<id>.output` reads; may embed citations.
    pub output: Retained<Value>,
    /// What executed the action.
    pub provenance: Option<CallProvenance>,
}

/// The judgment one requirement check produced.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckOutput {
    /// Outcome, reason, and citations; the engine downgrades a citation-less
    /// pass to inconclusive.
    pub verdict: Verdict,
    /// The compared actual value, when the check has one.
    pub actual: Option<Value>,
    /// Check-specific detail such as drift statistics.
    pub detail: Option<RequirementDetail>,
    /// What executed the check.
    pub provenance: Option<CallProvenance>,
    /// Original slots the check's own tools showed it beyond its bindings,
    /// named by the issued references its citations resolved; the engine
    /// counts them as evidence the check reaches.
    pub consumed: BTreeSet<SlotName>,
}

/// The most one attempt of an effect may record, which whoever runs it
/// enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectBound {
    /// JSON bytes of everything it returns: output or judgment, reason,
    /// provenance, citations with why any was rejected, and tool-call records.
    pub result_bytes: u64,
    /// Tool requests it may spend.
    pub tool_calls: u32,
    /// Session turns and publications it may record.
    pub records: u32,
    /// JSON bytes of each of them, with its identity. A File counts as its
    /// descriptor, never its content.
    pub record_bytes: u64,
    /// JSON bytes it may add to the evidence only the outcome holds: the
    /// slot and exact original of each source its tools read beyond the
    /// supplied evidence.
    pub evidence_bytes: u64,
}

impl EffectBound {
    /// An effect that only returns at most `result_bytes`.
    #[must_use]
    pub const fn returning(result_bytes: u64) -> Self {
        Self {
            result_bytes,
            tool_calls: 0,
            records: 0,
            record_bytes: 0,
            evidence_bytes: 0,
        }
    }
}

/// Runs data-producing step actions.
#[async_trait]
pub trait ActionExecutor: Send + Sync {
    /// The most `call` may record, or `None` when nothing enforces a maximum;
    /// an execution whose record is limited then never runs it.
    fn bound(&self, _call: &BlockCall<'_, Action>) -> Option<EffectBound> {
        None
    }

    /// Run one action attempt.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] for a transient failure the step's
    /// retry budget may repeat and [`BlockError::Terminal`] for one another
    /// attempt cannot clear. Returns [`BlockError::Busy`] when the process
    /// refused capacity and [`BlockError::Unavailable`] when a required
    /// definition is unavailable; either spends no retry and stops the whole
    /// execution.
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError>;
}

/// Runs verdict-producing requirement checks.
#[async_trait]
pub trait CheckExecutor: Send + Sync {
    /// As [`ActionExecutor::bound`].
    fn bound(&self, _call: &BlockCall<'_, Check>) -> Option<EffectBound> {
        None
    }

    /// Run one check.
    ///
    /// # Errors
    /// Returns [`BlockError::Retryable`] or [`BlockError::Terminal`] when no
    /// verdict was produced; the engine records the requirement as
    /// inconclusive with the error as reason. Returns [`BlockError::Busy`]
    /// when the process refused capacity and [`BlockError::Unavailable`] when
    /// a required definition is unavailable; either stops the whole execution
    /// without judging the requirement.
    async fn execute(&self, call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError>;
}

#[cfg(test)]
mod tests {
    //! Bound values and the executor seam.

    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::ToolCallsOwner;

    /// A selection from JSON evidence names its slot and the RFC 6901
    /// pointer of the selected value, escaping `~` and `/`; a wildcard
    /// selection and an owned value have no single coordinate.
    ///
    /// # Panics
    /// Panics when a pointer or its absence differs.
    #[test]
    fn a_selection_knows_where_it_sits_in_its_slot() {
        let slot = SlotName::new("notes").expect("slot");
        let evidence = Arc::new(BTreeMap::from([(
            slot.clone(),
            InputDeclaration::Json {
                value: json!({"a/b": [0, 1, {"c~d": "x"}]}),
            },
        )]));
        let path = [
            PathSegment::Field("a/b".to_owned()),
            PathSegment::Index(2),
            PathSegment::Field("c~d".to_owned()),
        ];
        let bound = BoundJson::evidence(&evidence, &slot, &path).expect("selects");
        assert_eq!(bound.origin(), Some((&slot, "/a~1b/2/c~0d".to_owned())));
        assert_eq!(
            BoundJson::evidence(&evidence, &slot, &[])
                .expect("selects")
                .origin(),
            Some((&slot, String::new()))
        );
        assert_eq!(BoundJson::from(json!(1)).origin(), None);
    }

    /// Echoes its `from` input so the test can observe what the engine
    /// handed over.
    struct Echo;

    #[async_trait]
    impl ActionExecutor for Echo {
        /// Return the `from` JSON value, or a terminal error when absent.
        ///
        /// # Errors
        /// Returns [`BlockError::Terminal`] when `from` is missing or is
        /// evidence rather than JSON.
        async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
            match call.inputs.get("from").map(|input| &input.value) {
                Some(CallValue::Json(value)) => Ok(ActionOutput {
                    output: Value::clone(value).into(),
                    provenance: None,
                }),
                _ => Err(BlockError::Terminal {
                    reason: "from is not JSON".to_owned(),
                }),
            }
        }
    }

    /// A dynamically dispatched action executor receives resolved values with
    /// their source slots and returns data, not a verdict.
    ///
    /// # Panics
    /// Panics when the call does not reach the executor intact.
    #[tokio::test]
    async fn action_executor_receives_resolved_inputs() {
        let executor: Arc<dyn ActionExecutor> = Arc::new(Echo);
        let id = TaskId::new("structure").expect("id");
        let action: Action =
            serde_json::from_value(json!({"kind": "extract", "from": "inputs.deck"}))
                .expect("action");
        let input = CallInput {
            value: CallValue::Json(json!({"slides": []}).into()),
            sources: BTreeSet::from([SlotName::new("deck").expect("slot")]),
        };
        let call = BlockCall {
            id: &id,
            position: Position::Step,
            block: &action,
            inputs: BTreeMap::from([("from".to_owned(), input)]),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(5),
            attempt: 1,
            item_index: None,
            iteration_index: None,
            tool_calls: ToolCallsOwner::default().handle(),
        };
        let output = executor.execute(call).await.expect("output");
        assert_eq!(output.output, json!({"slides": []}));
    }
}
