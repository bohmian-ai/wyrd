//! Why a block, a comparison or a whole execution produced no judgment.
//!
//! [`BlockError`] is one executor call's failure, [`ExecError`] a comparison
//! or capture that could not produce a value, and [`EngineError`] an
//! execution-wide failure. None is a public wire error or serialized. The
//! graph records a comparison or JSONPath failure as an inconclusive
//! requirement and a capture failure as [`EngineError::Capture`]. A JSONPath
//! that matches nothing is not an error: extraction normalizes zero matches
//! to `null` for the operator to judge.

use std::collections::BTreeSet;

use thiserror::Error;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::state::ApprovalOccurrence;

/// A comparison or capture that could not produce a value.
#[derive(Debug, Error)]
pub enum ExecError {
    /// Operator received an input whose JSON kind it cannot evaluate.
    #[error("operator {op} is not defined on inputs of kind ({left_kind}, {right_kind})")]
    OperatorMismatch {
        /// Name of the operator that rejected the inputs.
        op: String,
        /// JSON kind of the observed (left) operand, such as `string`.
        left_kind: &'static str,
        /// JSON kind of the expected (right) operand, such as `number`.
        right_kind: &'static str,
    },
    /// Operator parameters are valid wire shapes but nonsense at runtime.
    #[error("operator {op}: invalid configuration: {message}")]
    OperatorInvalidConfig {
        /// Name of the operator whose parameters were rejected.
        op: String,
        /// Human-readable description of the invalid parameter.
        message: String,
    },
    /// User-supplied regex pattern failed to compile at evaluation time.
    #[error("operator {op}: regex pattern {pattern:?} is invalid: {source}")]
    OperatorRegexInvalid {
        /// Name of the regex operator that compiled the pattern.
        op: String,
        /// The authored pattern exactly as supplied.
        pattern: String,
        /// The regex compiler's error, kept as the error source.
        #[source]
        source: regex::Error,
    },
    /// The JSONPath library rejected an authored expression at extraction
    /// time. Zero matches never raise this; they normalize to `null`.
    #[error("JsonPath {path} failed: {reason}")]
    JsonPathFailure {
        /// The authored JSONPath expression.
        path: String,
        /// The JSONPath library's error message.
        reason: String,
    },
    /// Operator dispatch rejected the observed/expected pair for type-shape
    /// reasons that the typed catalog cannot encode at parse time.
    #[error("task {task_id:?}: operator {operator:?} cannot compare {reason}")]
    OperatorTypeMismatch {
        /// Id of the requirement whose comparison failed.
        task_id: TaskId,
        /// Debug rendering of the comparison operator.
        operator: String,
        /// The underlying operator error, rendered as text.
        reason: String,
    },
    /// Context capture hashing could not serialize a JSON value to bytes.
    #[error("failed to canonicalize context value for hashing: {reason}")]
    ContextHashFailed {
        /// The `serde_json` serialization error, rendered as text.
        reason: String,
    },
}

/// Why a block produced no output. Never a judgment about the subject.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BlockError {
    /// Transient failure, such as a provider outage, a later attempt may
    /// clear.
    #[error("retryable block failure: {reason}")]
    Retryable {
        /// Bounded, secret-free cause.
        reason: String,
    },
    /// Failure another attempt cannot clear, such as malformed model output
    /// or a provider rejection.
    #[error("terminal block failure: {reason}")]
    Terminal {
        /// Bounded, secret-free cause.
        reason: String,
    },
    /// The process refused the block a shared resource, such as a Python
    /// worker, a workspace, or a gateway call it cannot serve yet, at
    /// admission.
    ///
    /// That is pressure on the host, not a failure of the block, so it spends
    /// no authored retry and is never judged: the engine stops the whole
    /// execution with [`EngineError::Busy`]
    /// so its host can run it again later.
    #[error("block refused process capacity: {reason}")]
    Busy {
        /// Bounded, secret-free cause.
        reason: String,
    },
    /// An exact definition the block requires, such as its Agent or Prompt
    /// Card, is unavailable.
    ///
    /// The block cannot run as declared, so it is never judged and spends
    /// no authored retry: the engine stops the whole execution with
    /// [`EngineError::DefinitionUnavailable`].
    #[error("a required definition is unavailable: {reason}")]
    Unavailable {
        /// Bounded, secret-free cause naming the definition.
        reason: String,
    },
}

impl BlockError {
    /// True when the engine may spend retry budget on this error.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable { .. })
    }
}

/// An execution-wide failure: no verdict was produced.
#[derive(Debug, Error)]
pub enum EngineError {
    /// The Verifier's step graph cannot be planned.
    #[error("the Verifier cannot be planned: {0}")]
    Plan(WyrdError),
    /// The execution deadline expired; unfinished work was cancelled.
    #[error("the verification deadline expired")]
    DeadlineExceeded,
    /// A requirement's actual value could not be captured.
    #[error("a requirement actual value cannot be captured: {0}")]
    Capture(#[from] ExecError),
    /// A block panicked; the rest of its stage was dropped.
    #[error("a verification block task stopped unexpectedly: {0}")]
    Join(String),
    /// A block was refused process capacity at admission
    /// ([`BlockError::Busy`]); unfinished work was cancelled and no verdict
    /// exists, so the host may run the whole execution again later.
    #[error("a verification block was refused process capacity: {0}")]
    Busy(String),
    /// An exact definition a block requires is unavailable
    /// ([`BlockError::Unavailable`]); unfinished work was cancelled, no
    /// verdict exists, and the execution cannot run as declared.
    #[error("a required verification definition is unavailable: {0}")]
    DefinitionUnavailable(String),
    /// A block's invocation record or settlement could not commit, so its
    /// work is not durable; unfinished work was cancelled and the host may
    /// run the execution again.
    #[error("a verification checkpoint cannot commit: {0}")]
    Checkpoint(String),
    /// The supplied evidence does not conform to the Verifier's declared
    /// input slots: an undeclared slot, a declaration of another kind, a
    /// JSON value violating its slot schema, a file in a format its media
    /// slot does not accept, or evidence the host refuses to admit. No
    /// block ran.
    #[error("the verification input is invalid: {0}")]
    InputInvalid(String),
    /// The supplied evidence exceeds a media slot's `max_bytes` or the
    /// host's combined input-file bound. No block ran.
    #[error("the verification input is too large: {0}")]
    InputTooLarge(String),
    /// The host cannot read the evidence metadata admission needs now, or,
    /// on a graph that defers unlanded traces, a declared trace has not landed
    /// yet. No verdict exists, so the whole
    /// execution may run again later.
    #[error("the verification evidence cannot be admitted now: {0}")]
    EvidenceUnavailable(String),
    /// Every block that can run has settled and the rest read deferred
    /// input slots whose evidence has not arrived, or follow an approval
    /// occurrence nobody decided yet. No verdict exists; the settled blocks
    /// are already recorded through [`Checkpoints`](crate::Checkpoints), so the host parks the
    /// execution and runs it again once evidence for a named slot is
    /// supplied or a named approval is decided.
    #[error("the verification waits for deferred inputs {inputs:?} and approvals {approvals:?}")]
    Waiting {
        /// The deferred inputs still missing.
        inputs: BTreeSet<SlotName>,
        /// The approval occurrences reached and still undecided.
        approvals: Vec<ApprovalOccurrence>,
    },
}
