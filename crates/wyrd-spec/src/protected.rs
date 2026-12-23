//! Contracts for executing an operator isolated Verifier through a public identity.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{ExecutionId, SlotName};
use crate::reference::CardRef;
use crate::verification::TaskId;
use crate::verification::VerificationVerdict;
use crate::verification::execution::RequirementOutcome;

/// A public protected Verifier identity selected from the deployment allowlist.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProtectedVerifierSelection {
    /// Exact public identity, including its UID.
    pub verifier: CardRef,
}

/// Execute a published protected Verifier against separately authorized evidence.
/// Only inline JSON is accepted; no routes, tools, or references can be rebound.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProtectedExecutionRequest {
    /// Exact public identity of the published Verifier.
    pub verifier: CardRef,
    /// Customer owned Card whose access is checked independently.
    pub subject: CardRef,
    /// Inline evidence supplied by the caller.
    pub inputs: BTreeMap<SlotName, Value>,
}

/// Acknowledgement of a completed protected execution. Reading the projection
/// requires a separate execution read grant.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProtectedExecutionReceipt {
    /// Public execution identity.
    pub execution_id: ExecutionId,
}

/// An approved public check identity and its native outcome.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProtectedRequirementResult {
    /// Public identity approved by the deployment operator.
    pub id: TaskId,
    /// Public rule identity and selection provenance, when bound to a rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<ProtectedRuleLineage>,
    /// Native outcome of this invocation.
    pub outcome: RequirementOutcome,
    /// A fixed explanation derived only from the outcome.
    pub reason: String,
    /// Native fanout coordinate, when present.
    pub item_index: Option<u32>,
    /// Native repeat coordinate, when present.
    pub iteration_index: Option<u32>,
}

/// Customer-visible provenance for an operator-reviewed protected check.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProtectedRuleLineage {
    /// Exact customer Requirement Card.
    pub rule: CardRef,
    /// Selected sets containing the rule.
    pub set_refs: Vec<CardRef>,
    /// Whether the rule was also selected directly.
    pub direct: bool,
}

/// Safe projection of a protected execution. It contains no private definitions
/// or provider output.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ProtectedExecutionResult {
    /// Public execution identity issued by this deployment.
    pub execution_id: ExecutionId,
    /// Public Verifier identity.
    pub verifier: CardRef,
    /// Authorized customer subject.
    pub subject: CardRef,
    /// Native decision, including the contributions of unprojected checks.
    pub verdict: VerificationVerdict,
    /// Only checks explicitly mapped to public identities.
    pub requirements: Vec<ProtectedRequirementResult>,
}
