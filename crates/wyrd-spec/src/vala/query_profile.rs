//! Executed Query Profile: the typed document describing one query execution.
//!
//! A [`QueryExecutionProfile`] is snapshotted by Oracle from the physical plan
//! that actually ran, at the query's terminal, when the request opted in with
//! [`BifrostQueryRequest::profile`](super::api::BifrostQueryRequest::profile).
//! It is returned on that query's terminal frame and retained, compact and
//! redacted, as query history readable by request identity. It never carries
//! result rows, bind values, literals, storage locators, or the plan itself,
//! and it is never reconstructed from `EXPLAIN` text or by running the SQL
//! again.

use serde::{Deserialize, Serialize};

use super::api::{QueryClass, QueryTerminalOutcome};
use crate::request_id::RequestId;

/// Version of the [`QueryExecutionProfile`] document this crate writes.
pub const QUERY_EXECUTION_PROFILE_VERSION: u32 = 1;
/// Most operator nodes one profile carries; deeper plans are truncated.
pub const MAX_QUERY_PROFILE_NODES: usize = 256;
/// Most metrics one node carries.
pub const MAX_QUERY_PROFILE_NODE_METRICS: usize = 24;
/// Most redacted expressions one node carries.
pub const MAX_QUERY_PROFILE_NODE_EXPRESSIONS: usize = 8;
/// Longest redacted expression or label, in UTF-8 bytes.
pub const MAX_QUERY_PROFILE_TEXT_BYTES: usize = 512;
/// Most distributed stages one profile carries.
pub const MAX_QUERY_PROFILE_STAGES: usize = 128;
/// Most source permissions one profile records.
pub const MAX_QUERY_PROFILE_SOURCE_PERMISSIONS: usize = 64;

/// One executed query's operator graph, phase timings, and coverage.
///
/// Node identities are assigned per execution in depth-first plan order, so
/// two operators of the same type are always two nodes. Edges point from the
/// producing child to its consuming parent and carry the child's measured
/// output rows. Elapsed wall time and accumulated operator compute are
/// separate: operator compute is summed across partitions and tasks, so the
/// sum can exceed wall time when work overlaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryExecutionProfile {
    /// Document version, [`QUERY_EXECUTION_PROFILE_VERSION`].
    pub version: u32,
    /// Request identity of the profiled execution, its history key.
    pub request_id: RequestId,
    /// Path the query ran on.
    pub query_class: QueryClass,
    /// The query's terminal outcome.
    pub outcome: QueryTerminalOutcome,
    /// Elapsed wall time from the query's first Oracle step to its terminal,
    /// in nanoseconds.
    pub wall_time_ns: u64,
    /// Oracle's own measured steps before execution, in order.
    pub phases: Vec<QueryProfilePhase>,
    /// Distributed stages, empty for an Interactive query.
    pub stages: Vec<QueryProfileStage>,
    /// Executed operators in depth-first order from the root.
    pub nodes: Vec<QueryProfileNode>,
    /// Row flow from each child to its parent.
    pub edges: Vec<QueryProfileEdge>,
    /// How much of the execution's evidence this document holds.
    pub coverage: QueryProfileCoverage,
    /// Every permission the execution's reads relied on: each resolved
    /// table's scoped query grant, the execution-read scopes that selected
    /// managed verification rows, and payload read when payload columns were
    /// reached.
    ///
    /// Reopening the retained profile requires the reader to hold each of
    /// these currently, whoever created it.
    pub source_permissions: Vec<crate::auth::Permission>,
}

/// One measured Oracle step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfilePhase {
    /// Closed step name.
    pub phase: QueryProfilePhaseName,
    /// Total time spent in the step, in nanoseconds.
    pub elapsed_ns: u64,
}

/// Closed names of Oracle's measured steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueryProfilePhaseName {
    /// Reading the tenant-scoped catalog cut.
    CutRead,
    /// Reading every acquired table's metadata and manifests.
    CutMaterialize,
    /// Listing live Scribe streams.
    ScribeListing,
    /// Registering table providers.
    ProviderSetup,
    /// Planning the physical root.
    PhysicalPlanning,
    /// Estimating scanned bytes and partitions.
    ScanSizing,
    /// Acquiring admission, queueing included.
    Admission,
    /// Staging the read decision and binding sources.
    AuditBind,
}

/// One distributed stage of an Analytical query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfileStage {
    /// Stage number the distributed planner assigned.
    pub id: u32,
    /// Tasks the stage ran as, when the coordinator knows it.
    pub tasks: Option<u32>,
}

/// One executed operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfileNode {
    /// Per-execution node identity.
    pub id: u32,
    /// The consuming parent, absent for the root.
    pub parent: Option<u32>,
    /// Distributed stage the node ran in; absent on the leader.
    pub stage: Option<u32>,
    /// Physical operator type, such as `FilterExec`.
    pub operator: String,
    /// Logical table name a scan reads, never a storage locator.
    pub label: Option<String>,
    /// Operator expressions with every literal replaced by `?`.
    pub expressions: Vec<String>,
    /// Measured and estimated metrics.
    pub metrics: Vec<QueryProfileMetric>,
}

/// One node metric with its unit and basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfileMetric {
    /// Metric name, such as `output_rows` or `elapsed_compute`.
    pub name: String,
    /// The value in `unit`.
    pub value: u64,
    /// Unit of `value`.
    pub unit: QueryProfileUnit,
    /// Whether the value was measured during execution or estimated before it.
    pub basis: QueryProfileBasis,
}

/// Closed metric units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueryProfileUnit {
    /// Rows.
    Rows,
    /// Record batches.
    Batches,
    /// Bytes.
    Bytes,
    /// Nanoseconds of accumulated operator time.
    Nanoseconds,
    /// A dimensionless count, such as files or row groups.
    Count,
}

/// Whether a metric was measured or estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueryProfileBasis {
    /// Measured by the executing operator.
    Actual,
    /// The planner's pre-execution estimate.
    Estimated,
}

/// Measured row flow from a child to its parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfileEdge {
    /// The producing child node.
    pub from: u32,
    /// The consuming parent node.
    pub to: u32,
    /// Rows the child reported producing; absent when unmeasured.
    pub rows: Option<u64>,
}

/// How complete one profile's evidence is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfileCoverage {
    /// Overall completeness of the operator metrics.
    pub metrics: QueryProfileCompleteness,
    /// Every known reason evidence is missing, in a stable order.
    pub gaps: Vec<QueryProfileGap>,
    /// Operators omitted because the plan exceeded
    /// [`MAX_QUERY_PROFILE_NODES`].
    pub truncated_nodes: u32,
}

/// Overall completeness of one profile's operator metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueryProfileCompleteness {
    /// Every executed operator reported its final metrics.
    Complete,
    /// Some operators' metrics are missing or not final.
    Partial,
    /// No operator metrics were available.
    Unavailable,
}

/// Closed reasons a profile's evidence is incomplete.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueryProfileGap {
    /// The query failed, was cancelled, or timed out before completing, so
    /// operator metrics stop where execution stopped.
    NotCompleted,
    /// Distributed stage metrics did not return to the coordinator.
    DistributedMetricsUnavailable,
    /// The plan had more operators than one profile carries.
    NodeLimit,
}

/// Request to reopen one retained query profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GetQueryProfileRequest {
    /// Request identity of the profiled execution.
    pub request_id: RequestId,
}

/// One retained query profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct QueryProfileHistoryEntry {
    /// When the profiled query reached its terminal.
    pub recorded_at: chrono::DateTime<chrono::Utc>,
    /// The retained document.
    pub profile: QueryExecutionProfile,
}

impl QueryExecutionProfile {
    /// Validates this document's closed bounds.
    ///
    /// # Errors
    /// Returns [`QueryProfileContractError`] when the version is unknown, a
    /// collection exceeds its bound, a node or edge references an unknown
    /// node, or a text field exceeds [`MAX_QUERY_PROFILE_TEXT_BYTES`].
    pub fn validate(&self) -> Result<(), QueryProfileContractError> {
        if self.version != QUERY_EXECUTION_PROFILE_VERSION {
            return Err(QueryProfileContractError::Version(self.version));
        }
        if self.nodes.len() > MAX_QUERY_PROFILE_NODES {
            return Err(QueryProfileContractError::TooMany("nodes"));
        }
        if self.stages.len() > MAX_QUERY_PROFILE_STAGES {
            return Err(QueryProfileContractError::TooMany("stages"));
        }
        if self.edges.len() > MAX_QUERY_PROFILE_NODES {
            return Err(QueryProfileContractError::TooMany("edges"));
        }
        if self.source_permissions.len() > MAX_QUERY_PROFILE_SOURCE_PERMISSIONS {
            return Err(QueryProfileContractError::TooMany("source_permissions"));
        }
        let known = |id: u32| self.nodes.iter().any(|node| node.id == id);
        for (index, node) in self.nodes.iter().enumerate() {
            if usize::try_from(node.id).ok() != Some(index) {
                return Err(QueryProfileContractError::Reference("nodes.id"));
            }
            if node.parent.is_some_and(|parent| !known(parent)) {
                return Err(QueryProfileContractError::Reference("nodes.parent"));
            }
            if node.metrics.len() > MAX_QUERY_PROFILE_NODE_METRICS {
                return Err(QueryProfileContractError::TooMany("nodes.metrics"));
            }
            if node.expressions.len() > MAX_QUERY_PROFILE_NODE_EXPRESSIONS {
                return Err(QueryProfileContractError::TooMany("nodes.expressions"));
            }
            if node
                .expressions
                .iter()
                .chain(node.label.iter())
                .chain(std::iter::once(&node.operator))
                .any(|text| text.len() > MAX_QUERY_PROFILE_TEXT_BYTES)
            {
                return Err(QueryProfileContractError::TooLong);
            }
        }
        if self
            .edges
            .iter()
            .any(|edge| !known(edge.from) || !known(edge.to))
        {
            return Err(QueryProfileContractError::Reference("edges"));
        }
        Ok(())
    }
}

/// Closed violations of the [`QueryExecutionProfile`] bounds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryProfileContractError {
    /// The document version is not one this crate reads.
    #[error("query profile version {0} is not supported")]
    Version(u32),
    /// A collection exceeds its bound.
    #[error("query profile {0} exceeds its bound")]
    TooMany(&'static str),
    /// A node or edge references a node the document does not hold.
    #[error("query profile {0} references an unknown node")]
    Reference(&'static str),
    /// A text field exceeds its bound.
    #[error("query profile text exceeds {MAX_QUERY_PROFILE_TEXT_BYTES} bytes")]
    TooLong,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A two-node profile with an edge and one measured metric.
    fn profile() -> QueryExecutionProfile {
        let node = |id, parent, operator: &str| QueryProfileNode {
            id,
            parent,
            stage: None,
            operator: operator.to_owned(),
            label: None,
            expressions: Vec::new(),
            metrics: vec![QueryProfileMetric {
                name: "output_rows".to_owned(),
                value: 3,
                unit: QueryProfileUnit::Rows,
                basis: QueryProfileBasis::Actual,
            }],
        };
        QueryExecutionProfile {
            version: QUERY_EXECUTION_PROFILE_VERSION,
            request_id: RequestId::now_v7(),
            query_class: QueryClass::Interactive,
            outcome: QueryTerminalOutcome::Success,
            wall_time_ns: 10,
            phases: Vec::new(),
            stages: Vec::new(),
            nodes: vec![node(0, None, "FilterExec"), node(1, Some(0), "FilterExec")],
            edges: vec![QueryProfileEdge {
                from: 1,
                to: 0,
                rows: Some(3),
            }],
            coverage: QueryProfileCoverage {
                metrics: QueryProfileCompleteness::Complete,
                gaps: Vec::new(),
                truncated_nodes: 0,
            },
            source_permissions: vec![crate::auth::Permission::bifrost_query_read()],
        }
    }

    /// A well-formed profile validates and survives a JSON round trip.
    #[test]
    fn profile_validates_and_round_trips() {
        let profile = profile();
        profile.validate().expect("valid profile");
        let json = serde_json::to_string(&profile).expect("serializes");
        let back: QueryExecutionProfile = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back, profile);
    }

    /// Unknown versions, dangling references, and oversized text are refused.
    #[test]
    fn profile_bounds_are_enforced() {
        let mut unknown = profile();
        unknown.version = 2;
        assert_eq!(
            unknown.validate(),
            Err(QueryProfileContractError::Version(2))
        );
        let mut dangling = profile();
        dangling.edges[0].from = 9;
        assert_eq!(
            dangling.validate(),
            Err(QueryProfileContractError::Reference("edges"))
        );
        let mut long = profile();
        long.nodes[0]
            .expressions
            .push("x".repeat(MAX_QUERY_PROFILE_TEXT_BYTES + 1));
        assert_eq!(long.validate(), Err(QueryProfileContractError::TooLong));
    }
}
