//! Current per-author assessments of code review findings.
//!
//! `wyrd.verification_finding_feedback` holds one row per author and exact
//! finding. Each function runs on the caller's [`TenantConn`] under forced
//! RLS and never commits. A change is conditional on the revision the author
//! last read, so a stale save updates nothing and the newer row survives.
// raw-query grep allowlist: the feedback table post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::TenantConn;

/// The exact finding one assessment targets.
#[derive(Debug, Clone, Copy)]
pub struct FeedbackTarget<'a> {
    /// The execution.
    pub execution_id: Uuid,
    /// Its selected result.
    pub result_id: Uuid,
    /// The step whose output holds the report.
    pub report_step: &'a str,
    /// The fanout item holding the report, when the step fans out.
    pub report_item: Option<i32>,
    /// The report-local finding ID.
    pub finding_id: &'a str,
}

/// The value an author saves.
#[derive(Debug, Clone, Copy)]
pub struct FeedbackValue<'a> {
    /// `correct`, `incorrect` or `not_actionable`.
    pub assessment: &'a str,
    /// The optional note.
    pub note: Option<&'a str>,
    /// The kind tag of the author.
    pub author_kind: &'a str,
    /// The delegation chain the save was made under, as a JSON array.
    pub delegation: &'a Value,
}

/// One stored assessment.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct FeedbackRow {
    /// Insertion order, the page cursor.
    pub id: i64,
    /// The author principal.
    pub author_id: Uuid,
    /// The author's kind tag.
    pub author_kind: String,
    /// The delegation chain of the last save.
    pub delegation: sqlx::types::Json<Value>,
    /// The assessment name.
    pub assessment: String,
    /// The note.
    pub note: Option<String>,
    /// Starts at 1, advances with every change.
    pub revision: i64,
    /// First save, by the database clock.
    pub created_at: DateTime<Utc>,
    /// Last change, by the database clock.
    pub updated_at: DateTime<Utc>,
}

/// The columns every read returns, as a literal for `concat!`.
macro_rules! columns {
    () => {
        "id, author_id, author_kind, delegation, assessment, note, revision, created_at, updated_at"
    };
}

/// `author`'s assessment of `target`; `None` when it has none. A save
/// does not lock it: its insert and revision-conditioned update settle races.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn author_feedback(
    conn: &mut TenantConn<'_>,
    target: FeedbackTarget<'_>,
    author: Uuid,
) -> Result<Option<FeedbackRow>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM wyrd.verification_finding_feedback
          WHERE execution_id = $1 AND result_id = $2 AND report_step = $3
            AND report_item IS NOT DISTINCT FROM $4 AND finding_id = $5 AND author_id = $6"
    ))
    .bind(target.execution_id)
    .bind(target.result_id)
    .bind(target.report_step)
    .bind(target.report_item)
    .bind(target.finding_id)
    .bind(author)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Record `author`'s first assessment of `target`; `None` when one already
/// exists, as when two first saves race.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn insert_feedback(
    conn: &mut TenantConn<'_>,
    target: FeedbackTarget<'_>,
    author: Uuid,
    value: FeedbackValue<'_>,
) -> Result<Option<FeedbackRow>, sqlx::Error> {
    sqlx::query_as(concat!(
        "INSERT INTO wyrd.verification_finding_feedback (
             data_tenant_id, execution_id, result_id, report_step, report_item, finding_id,
             author_id, author_kind, delegation, assessment, note)
         VALUES (wyrd.current_tenant(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT DO NOTHING
         RETURNING ",
        columns!(),
        ""
    ))
    .bind(target.execution_id)
    .bind(target.result_id)
    .bind(target.report_step)
    .bind(target.report_item)
    .bind(target.finding_id)
    .bind(author)
    .bind(value.author_kind)
    .bind(sqlx::types::Json(value.delegation))
    .bind(value.assessment)
    .bind(value.note)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Replace `author`'s assessment of `target` with `value` only while its
/// revision is still `expected`, advancing the revision; `None` when it
/// moved first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn update_feedback(
    conn: &mut TenantConn<'_>,
    target: FeedbackTarget<'_>,
    author: Uuid,
    expected: i64,
    value: FeedbackValue<'_>,
) -> Result<Option<FeedbackRow>, sqlx::Error> {
    sqlx::query_as(concat!(
        "UPDATE wyrd.verification_finding_feedback
            SET assessment = $8, note = $9, author_kind = $10, delegation = $11,
                revision = revision + 1, updated_at = statement_timestamp()
          WHERE execution_id = $1 AND result_id = $2 AND report_step = $3
            AND report_item IS NOT DISTINCT FROM $4 AND finding_id = $5 AND author_id = $6
            AND revision = $7
         RETURNING ",
        columns!(),
        ""
    ))
    .bind(target.execution_id)
    .bind(target.result_id)
    .bind(target.report_step)
    .bind(target.report_item)
    .bind(target.finding_id)
    .bind(author)
    .bind(expected)
    .bind(value.assessment)
    .bind(value.note)
    .bind(value.author_kind)
    .bind(sqlx::types::Json(value.delegation))
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Up to `limit` assessments of `target` by authors other than `reader`,
/// in insertion order after row `after`.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn other_feedback(
    conn: &mut TenantConn<'_>,
    target: FeedbackTarget<'_>,
    reader: Uuid,
    after: i64,
    limit: i64,
) -> Result<Vec<FeedbackRow>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM wyrd.verification_finding_feedback
          WHERE execution_id = $1 AND result_id = $2 AND report_step = $3
            AND report_item IS NOT DISTINCT FROM $4 AND finding_id = $5 AND author_id <> $6
            AND id > $7
          ORDER BY id
          LIMIT $8"
    ))
    .bind(target.execution_id)
    .bind(target.result_id)
    .bind(target.report_step)
    .bind(target.report_item)
    .bind(target.finding_id)
    .bind(reader)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut **conn.transaction())
    .await
}
