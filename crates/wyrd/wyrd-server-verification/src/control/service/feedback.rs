//! Structured finding feedback: one current assessment per author of one
//! finding of a completed execution's selected code review report.
//!
//! The finding is resolved on every read and save against the report the
//! server selects from the retained result, never from caller JSON. Reads
//! need the execution's trusted parent to be readable; saves also need
//! `executions:write` on it, and only ever touch the caller's own row.
//! Feedback never changes the report, the verdict or GitHub delivery.

use wyrd_runtime::Permission;
use wyrd_runtime::permission::Action;
use wyrd_spec::auth::{CardPermissionScope, PrincipalId, PrincipalKindTag};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ExecutionId, VerificationResultId};
use wyrd_spec::verification::execution::OutcomeDetails;
use wyrd_spec::verification::feedback::{
    FeedbackAuthor, FindingAssessment, FindingFeedback, FindingFeedbackPage, FindingFeedbackQuery,
    FindingTarget, MAX_FEEDBACK_NOTE_CHARS, SaveFindingFeedbackRequest,
};
use wyrd_spec::verification::report::ReportSelection;
use wyrd_sql::queries::verification_feedback::{
    FeedbackRow, FeedbackTarget, FeedbackValue, author_feedback, insert_feedback, other_feedback,
    update_feedback,
};

use super::inspection::execution_not_found;
use super::{READ_FEEDBACK, SAVE_FEEDBACK, VerificationControl};
use crate::inputs::InputResolver;
use wyrd_server_auth::Caller;
use wyrd_server_auth::audit;
use wyrd_server_foundation::registry_db_error;

/// Other authors' assessments per page when a read names no limit.
const DEFAULT_PAGE: u32 = 50;

/// The most other authors' assessments one page returns.
const MAX_PAGE: u32 = 100;

/// The longest report-local finding ID a target may name.
const MAX_FINDING_ID_CHARS: usize = 512;

/// One finding resolved against the selected report of a readable execution.
struct Resolved {
    /// The execution's selected result.
    result_id: VerificationResultId,
    /// The execution's trusted parent.
    parent: CardPermissionScope,
}

impl VerificationControl<'_> {
    /// The caller's own assessment of `query`'s finding of execution
    /// `execution_id` and one page of other authors' assessments.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputInvalid`] for a bad target,
    /// limit or cursor; the errors of an execution details read; and
    /// [`WyrdError::VerificationFindingNotFound`] unless the selected result
    /// holds one valid report naming the finding, so unavailable feedback is
    /// never an empty page.
    #[tracing::instrument(name = "verification.feedback.read", skip_all, fields(%execution_id))]
    pub(crate) async fn finding_feedback(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        query: &FindingFeedbackQuery,
    ) -> Result<FindingFeedbackPage, WyrdError> {
        let target = query.target();
        valid_target(&target)?;
        let limit = query.limit.unwrap_or(DEFAULT_PAGE);
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(invalid(
                &format!("limit must be between 1 and {MAX_PAGE}"),
                "limit",
            ));
        }
        let after = match &query.cursor {
            None => 0,
            Some(cursor) => cursor
                .parse::<i64>()
                .ok()
                .filter(|after| *after > 0)
                .ok_or_else(|| invalid("cursor is not a feedback page cursor", "cursor"))?,
        };
        let resolved = self
            .finding(caller, execution_id, &target, READ_FEEDBACK)
            .await?;
        let key = key(execution_id, &resolved, &target);
        let reader = caller.principal.id.as_uuid();
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let mine = author_feedback(&mut conn, key, reader)
            .await
            .map_err(registry_db_error)?;
        let mut others = other_feedback(&mut conn, key, reader, after, i64::from(limit) + 1)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let more = others.len() > limit as usize;
        others.truncate(limit as usize);
        let next_cursor = more
            .then(|| others.last().map(|row| row.id.to_string()))
            .flatten();
        Ok(FindingFeedbackPage {
            mine: mine.map(|row| feedback(row, &target, resolved.result_id)),
            others: others
                .into_iter()
                .map(|row| feedback(row, &target, resolved.result_id))
                .collect(),
            next_cursor,
        })
    }

    /// Save the caller's own assessment of `request`'s finding of execution
    /// `execution_id` and return it as stored.
    ///
    /// A save identical to the caller's current assessment and note writes
    /// nothing and returns it, whatever revision it names, and so does one
    /// whose write lost to an overlapping save of that same value. A first
    /// save must name no revision; a changing save must name the current one.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputInvalid`] for a bad target or a
    /// note past [`MAX_FEEDBACK_NOTE_CHARS`]; the errors of an execution
    /// details read; [`WyrdError::VerificationFindingNotFound`] unless the
    /// selected result holds one valid report naming the finding;
    /// [`WyrdError::PermissionDeniedRbac`] without `executions:write` on the
    /// execution's parent; [`WyrdError::VerificationFeedbackConflict`] when
    /// the caller's assessment moved past the named revision; and a registry
    /// error when the write fails, leaving the stored assessment unchanged.
    #[tracing::instrument(
        name = "verification.feedback.save",
        skip_all,
        fields(%execution_id, assessment = request.assessment.as_str())
    )]
    pub(crate) async fn save_finding_feedback(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        request: &SaveFindingFeedbackRequest,
    ) -> Result<FindingFeedback, WyrdError> {
        let target = &request.target;
        valid_target(target)?;
        if request
            .note
            .as_ref()
            .is_some_and(|note| note.chars().count() > MAX_FEEDBACK_NOTE_CHARS)
        {
            return Err(invalid(
                &format!("note exceeds {MAX_FEEDBACK_NOTE_CHARS} characters"),
                "note",
            ));
        }
        let resolved = self
            .finding(caller, execution_id, target, SAVE_FEEDBACK)
            .await?;
        audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            caller,
            &Permission::executions_write(resolved.parent.clone()),
            SAVE_FEEDBACK,
            &format!("verification.execution:{execution_id}"),
        )?;
        let key = key(execution_id, &resolved, target);
        let author = caller.principal.id.as_uuid();
        let note = request.note.as_deref().filter(|note| !note.is_empty());
        let delegation = serde_json::to_value(
            caller
                .delegation_chain
                .iter()
                .map(wyrd_runtime::DelegationStep::audit_projection)
                .collect::<Vec<_>>(),
        )
        .map_err(|error| WyrdError::internal(format!("delegation does not encode: {error}")))?;
        let value = FeedbackValue {
            assessment: request.assessment.as_str(),
            note,
            author_kind: caller.principal.kind.tag().as_str(),
            delegation: &delegation,
        };
        let mut conn = self
            .state
            .registry_tenant_conn(caller.data_tenant_id)
            .await?;
        let same =
            |row: &FeedbackRow| row.assessment == value.assessment && row.note.as_deref() == note;
        let current = author_feedback(&mut conn, key, author)
            .await
            .map_err(registry_db_error)?;
        let saved = match &current {
            Some(row) if same(row) => Some(row.clone()),
            Some(row) if request.expected_revision != u64::try_from(row.revision).ok() => None,
            Some(row) => update_feedback(&mut conn, key, author, row.revision, value)
                .await
                .map_err(registry_db_error)?,
            None if request.expected_revision.is_some() => None,
            None => insert_feedback(&mut conn, key, author, value)
                .await
                .map_err(registry_db_error)?,
        };
        // A conditional write that lost to an overlapping save of the same
        // value settles on that save: what is stored now is this receipt.
        let (saved, current) = if saved.is_some() {
            (saved, current)
        } else {
            let now = author_feedback(&mut conn, key, author)
                .await
                .map_err(registry_db_error)?;
            (now.clone().filter(|row| same(row)), now)
        };
        let Some(saved) = saved else {
            drop(conn);
            return Err(WyrdError::VerificationFeedbackConflict {
                message: "your feedback on this finding changed since the revision this save names"
                    .to_owned(),
                details: serde_json::json!({
                    "execution_id": execution_id,
                    "expected_revision": request.expected_revision,
                    "current_revision": current.map(|row| row.revision),
                }),
            });
        };
        conn.commit().await.map_err(registry_db_error)?;
        Ok(feedback(saved, target, resolved.result_id))
    }

    /// Read execution `execution_id` as a details read does, authorized and
    /// audited as `operation`, and resolve `target` against the one valid
    /// report its selected result holds. Membership is decided by report
    /// selection alone: no anchor is placed and no source is read.
    ///
    /// # Errors
    /// The errors of [`Self::retained`], and
    /// [`WyrdError::VerificationFindingNotFound`] when the result holds no
    /// such report or finding.
    async fn finding(
        &self,
        caller: &Caller,
        execution_id: ExecutionId,
        target: &FindingTarget,
        operation: &str,
    ) -> Result<Resolved, WyrdError> {
        let retained = self
            .retained(caller, execution_id, operation, Action::Read)
            .await?;
        let (Some(result_id), Some(identity), Some(parent)) = (
            retained.result_id(),
            retained.identity().cloned(),
            retained.parent.clone(),
        ) else {
            return Err(not_found(execution_id, target));
        };
        let (_, outcome) = InputResolver::new(&retained.query, None)
            .result::<OutcomeDetails>(result_id)
            .await?
            .ok_or_else(|| execution_not_found(execution_id))?;
        let found = match self
            .select_review(caller, &identity.verifier, &outcome)
            .await
        {
            Some(ReportSelection::One { source, report }) => {
                source.step == target.step
                    && source.item == target.item
                    && report
                        .findings
                        .iter()
                        .any(|finding| finding.id == target.finding)
            }
            _ => false,
        };
        if !found {
            return Err(not_found(execution_id, target));
        }
        Ok(Resolved { result_id, parent })
    }
}

/// The stored key of `target` of `execution_id`.
fn key<'a>(
    execution_id: ExecutionId,
    resolved: &Resolved,
    target: &'a FindingTarget,
) -> FeedbackTarget<'a> {
    FeedbackTarget {
        execution_id: execution_id.as_uuid(),
        result_id: resolved.result_id.as_uuid(),
        report_step: target.step.as_str(),
        report_item: target.item.and_then(|item| i32::try_from(item).ok()),
        finding_id: &target.finding,
    }
}

/// Refuse an empty or oversized finding ID, or a fanout item past storage.
///
/// # Errors
/// Returns [`WyrdError::VerificationInputInvalid`].
fn valid_target(target: &FindingTarget) -> Result<(), WyrdError> {
    if target.finding.is_empty() || target.finding.chars().count() > MAX_FINDING_ID_CHARS {
        return Err(invalid(
            &format!("finding must be 1 to {MAX_FINDING_ID_CHARS} characters"),
            "finding",
        ));
    }
    if target.item.is_some_and(|item| i32::try_from(item).is_err()) {
        return Err(invalid("item is out of range", "item"));
    }
    Ok(())
}

/// The invalid-input error naming `field`.
fn invalid(message: &str, field: &str) -> WyrdError {
    WyrdError::VerificationInputInvalid {
        message: message.to_owned(),
        details: serde_json::json!({ "field": field }),
    }
}

/// The finding-not-found error of `target`.
fn not_found(execution_id: ExecutionId, target: &FindingTarget) -> WyrdError {
    WyrdError::VerificationFindingNotFound {
        message: "the execution's selected result holds no valid report with this finding"
            .to_owned(),
        details: serde_json::json!({
            "execution_id": execution_id,
            "step": target.step,
            "item": target.item,
            "finding": target.finding,
        }),
    }
}

/// The wire form of stored `row` of `target`.
fn feedback(
    row: FeedbackRow,
    target: &FindingTarget,
    result_id: VerificationResultId,
) -> FindingFeedback {
    let principal_kind = serde_json::from_value(serde_json::Value::String(row.author_kind))
        .unwrap_or(PrincipalKindTag::User);
    FindingFeedback {
        target: target.clone(),
        result_id,
        author: FeedbackAuthor {
            principal_id: PrincipalId::new(row.author_id),
            principal_kind,
            delegation: serde_json::from_value(row.delegation.0).unwrap_or_default(),
        },
        assessment: FindingAssessment::parse(&row.assessment).unwrap_or(FindingAssessment::Correct),
        note: row.note,
        revision: u64::try_from(row.revision).unwrap_or(1),
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}
