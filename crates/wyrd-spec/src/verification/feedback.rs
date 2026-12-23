//! Structured feedback on one finding of a retained code review report.
//!
//! A principal records one current assessment of one exact finding: the
//! finding's report-local ID within the report a completed execution's
//! selected result holds. Feedback is kept apart from the report and the
//! verdict; recording it never changes either, nor GitHub delivery. Only
//! the author revises their own assessment, under the revision they last
//! read; a save identical to the current one is a no-op that returns it.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::TaskId;
use crate::auth::{PrincipalId, PrincipalKindTag};
use crate::ids::VerificationResultId;
use crate::vala::audit_detail::AuditDelegationStep;

/// The most Unicode scalar values a feedback note may hold.
pub const MAX_FEEDBACK_NOTE_CHARS: usize = 2000;

/// One finding of the report a completed execution's selected result holds:
/// the report's producer step and fanout item, and the report-local finding
/// ID. The same ID in another report or execution is another finding.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct FindingTarget {
    /// The step whose output holds the report.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    #[cfg_attr(feature = "server", param(value_type = String))]
    pub step: TaskId,
    /// The zero-based fanout item holding the report; absent for a step
    /// that does not fan out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
    /// The report-local finding ID.
    #[schemars(length(min = 1, max = 512))]
    pub finding: String,
}

/// A principal's assessment of one finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FindingAssessment {
    /// The finding holds.
    Correct,
    /// The finding does not hold.
    Incorrect,
    /// The finding may hold but calls for no change.
    NotActionable,
}

impl FindingAssessment {
    /// The assessment's wire and storage name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Correct => "correct",
            Self::Incorrect => "incorrect",
            Self::NotActionable => "not_actionable",
        }
    }

    /// The assessment named `name`, or `None` for any other name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "correct" => Some(Self::Correct),
            "incorrect" => Some(Self::Incorrect),
            "not_actionable" => Some(Self::NotActionable),
            _ => None,
        }
    }
}

/// `PUT /v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback` body: the
/// caller's own assessment of one finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SaveFindingFeedbackRequest {
    /// The finding assessed.
    pub target: FindingTarget,
    /// The assessment.
    pub assessment: FindingAssessment,
    /// An optional plain-text note of at most [`MAX_FEEDBACK_NOTE_CHARS`]
    /// Unicode scalar values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 2000))]
    pub note: Option<String>,
    /// The revision of the caller's assessment this save replaces, as last
    /// read; absent for a first assessment. A save that changes the
    /// assessment or note is refused unless it is current; one identical to
    /// the current assessment returns it whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub expected_revision: Option<u64>,
}

/// Who recorded one assessment, retained without a live account join.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct FeedbackAuthor {
    /// The authenticated principal the assessment belongs to.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub principal_id: PrincipalId,
    /// Its kind: a person (`user`, `tenant_admin`) or a `service`.
    pub principal_kind: PrincipalKindTag,
    /// Who acted for it when it last saved, initiator first; empty when it
    /// acted itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegation: Vec<AuditDelegationStep>,
}

/// One principal's current assessment of one finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct FindingFeedback {
    /// The finding assessed.
    pub target: FindingTarget,
    /// The selected result whose report holds the finding.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub result_id: VerificationResultId,
    /// Its author.
    pub author: FeedbackAuthor,
    /// The assessment.
    pub assessment: FindingAssessment,
    /// The note, when one was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Starts at 1 and advances with every change.
    pub revision: u64,
    /// When it was first saved, by the database clock.
    pub created_at: DateTime<Utc>,
    /// When it last changed, by the database clock.
    pub updated_at: DateTime<Utc>,
}

/// `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/feedback` query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct FindingFeedbackQuery {
    /// The step whose output holds the report.
    #[cfg_attr(feature = "server", param(value_type = String))]
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub step: TaskId,
    /// The fanout item holding the report, when the step fans out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
    /// The report-local finding ID.
    pub finding: String,
    /// Other authors' assessments per page, 1–100; 50 when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
    /// Opaque continuation from the previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 2048))]
    pub cursor: Option<String>,
}

impl FindingFeedbackQuery {
    /// The finding the query reads.
    #[must_use]
    pub fn target(&self) -> FindingTarget {
        FindingTarget {
            step: self.step.clone(),
            item: self.item,
            finding: self.finding.clone(),
        }
    }
}

/// The current feedback on one finding: the caller's own assessment and a
/// page of other authors' assessments, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct FindingFeedbackPage {
    /// The caller's own assessment; absent when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mine: Option<FindingFeedback>,
    /// Other authors' assessments on this page.
    pub others: Vec<FindingFeedback>,
    /// Continuation to the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Unit proofs of the feedback wire contract.
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Assessment names round-trip through serde and storage, a save body
    /// refuses unknown members, and omitted optional members stay absent.
    ///
    /// # Panics
    /// Panics when a name or body decodes differently than expected.
    #[test]
    fn feedback_names_and_bodies_are_closed() {
        for assessment in [
            FindingAssessment::Correct,
            FindingAssessment::Incorrect,
            FindingAssessment::NotActionable,
        ] {
            let wire = serde_json::to_value(assessment).expect("encodes");
            assert_eq!(wire, json!(assessment.as_str()));
            assert_eq!(
                FindingAssessment::parse(assessment.as_str()),
                Some(assessment)
            );
        }
        assert_eq!(FindingAssessment::parse("maybe"), None);
        let body =
            json!({"target": {"step": "review", "finding": "F-1"}, "assessment": "incorrect"});
        let request: SaveFindingFeedbackRequest =
            serde_json::from_value(body.clone()).expect("decodes");
        assert_eq!(request.target.item, None);
        assert_eq!(request.expected_revision, None);
        assert_eq!(serde_json::to_value(&request).expect("encodes"), body);
        let mut extra = body;
        extra["severity"] = json!("low");
        assert!(serde_json::from_value::<SaveFindingFeedbackRequest>(extra).is_err());
    }
}
