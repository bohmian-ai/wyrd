//! Retained pull request reviews and the Verifiers each one admitted.
//!
//! `bifrost.github.pull_request_reviews` holds one immutable row per admitted
//! Verifier execution, so a review is the group of rows sharing a generation.
//! [`build_reviews_sql`] and [`build_members_sql`] own the statements and their
//! cursors; [`VerifySearch`] runs them as the authenticated caller, and Bifrost
//! returns only rows whose recorded Repository the caller may read. Counts are taken over those rows,
//! so they never disclose an unreadable one.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr as _;

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use wyrd_server_analytics::query::executions::{
    ExecutionSelection, VERIFY_PR_REVIEWS, execution_outputs,
};
use wyrd_server_analytics::query::{
    RowMap, Statement, bind_i64, bind_in_list, bind_str, bind_ts, opt_json_value, opt_str,
    projection_error, req_str, req_ts, req_u64, validate_range,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId, RepositoryId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::RequirementOutcome;
use wyrd_spec::verification::review::{
    PullRequestReview, PullRequestReviewMember, PullRequestReviewMembersRequest,
    PullRequestReviewMembersResponse, REVIEW_PAGE_MAX, ReviewAdmission, ReviewExecution,
    ReviewScope, ReviewedPullRequest, SearchPullRequestReviewsRequest,
    SearchPullRequestReviewsResponse,
};

use super::search::{VerifySearch, row_count};
use super::sql::{decode_cursor, encode_cursor, fingerprint, foreign_cursor};

/// The facts every row of a generation repeats.
const FACTS: &str = "host, repository_id, pr_number, full_name, title, head_sha, \
     admission_cause, generation, observed_at, repository_policy_ref['name'] AS policy_name, \
     repository_policy_ref['version'] AS policy_version, \
     repository_policy_ref['uid'] AS policy_uid";

/// The position a review page continues after.
type ReviewKey = (DateTime<Utc>, String);

/// The position a member page continues after: Verifier name, version and UID,
/// then the execution.
type MemberKey = (String, String, String, String);

/// An opaque continuation after `after`. It grants nothing; the read is
/// authorized anew.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewCursor<K> {
    /// Fingerprint of the tenant and selection it continues.
    ctx: String,
    /// Sort key of the last shown row.
    after: K,
}

/// One page of reviews in `request`'s scope, newest first, the generation
/// breaking ties.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an empty range, a page size
/// outside `1..=REVIEW_PAGE_MAX`, or a malformed or foreign cursor.
pub fn build_reviews_sql(
    tenant: &str,
    request: &SearchPullRequestReviewsRequest,
) -> Result<Statement, WyrdError> {
    let limit = page_limit(request.limit)?;
    let mut params = Vec::new();
    let selection = match &request.scope {
        ReviewScope::Window { from, to } => {
            validate_range(*from, *to)?;
            let from = bind_ts(&mut params, *from);
            let to = bind_ts(&mut params, *to);
            format!("observed_at >= {from}::timestamptz AND observed_at < {to}::timestamptz")
        }
        ReviewScope::PullRequest { pull_request } => {
            pull_request_clause(&mut params, pull_request)?
        }
    };
    let continuation =
        match position::<ReviewKey>(tenant, &request.scope, request.cursor.as_deref())? {
            None => String::new(),
            Some((at, generation)) => {
                let at = bind_ts(&mut params, at);
                let generation = bind_str(&mut params, generation);
                format!(
                    " AND (observed_at < {at}::timestamptz \
                    OR (observed_at = {at}::timestamptz AND generation < {generation}))"
                )
            }
        };
    Ok(Statement::new(
        format!(
            "WITH members AS (\
               SELECT {FACTS}, admission_disposition \
               FROM {VERIFY_PR_REVIEWS} WHERE {selection}{continuation}\
             ) \
             SELECT host, repository_id, pr_number, full_name, title, head_sha, \
               admission_cause, generation, observed_at, policy_name, policy_version, \
               policy_uid, \
               count(*) FILTER (WHERE admission_disposition = 'reserved') AS admitted, \
               count(*) FILTER (WHERE admission_disposition = 'refused') AS refused \
             FROM members \
             GROUP BY host, repository_id, pr_number, full_name, title, head_sha, \
               admission_cause, generation, observed_at, policy_name, policy_version, \
               policy_uid \
             ORDER BY observed_at DESC, generation DESC LIMIT {}",
            limit + 1
        ),
        params,
    ))
}

/// One page of exactly one review's members, each row repeating the
/// review's facts and the counts of its whole membership. The page is the
/// first, the one after the cursor, or the one holding a named execution.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a page size outside
/// `1..=REVIEW_PAGE_MAX`, a malformed or foreign cursor, or a cursor beside a
/// named execution.
pub fn build_members_sql(
    tenant: &str,
    request: &PullRequestReviewMembersRequest,
) -> Result<Statement, WyrdError> {
    /// The order members page in.
    const ORDER: &str = "verifier_name, verifier_version, verifier_card_uid, execution_id";

    let limit = page_limit(request.limit)?;
    if request.cursor.is_some() && request.execution_id.is_some() {
        return Err(WyrdError::Validation {
            message: "`cursor` and `execution_id` each choose a page; send one".to_owned(),
            details: serde_json::json!({ "field": "execution_id" }),
        });
    }
    let mut params = Vec::new();
    let pull_request = pull_request_clause(&mut params, &request.pull_request)?;
    let generation = bind_str(&mut params, request.generation.as_str());
    let continuation =
        match position::<MemberKey>(tenant, &member_context(request), request.cursor.as_deref())? {
            None => String::new(),
            Some((name, version, uid, execution_id)) => {
                let name = bind_str(&mut params, name);
                let version = bind_str(&mut params, version);
                let uid = bind_str(&mut params, uid);
                let execution_id = bind_str(&mut params, execution_id);
                format!(
                    " WHERE verifier_name > {name} OR (verifier_name = {name} AND (\
                    verifier_version > {version} OR (verifier_version = {version} AND (\
                    verifier_card_uid > {uid} OR (verifier_card_uid = {uid} \
                    AND execution_id > {execution_id})))))"
                )
            }
        };
    // Pages hold `limit` members each, so a member's place names its page.
    let (located, source, continuation) = match request.execution_id {
        None => (String::new(), "counted", continuation),
        Some(execution_id) => {
            let execution_id = bind_str(&mut params, execution_id.to_string());
            (
                format!(
                    ", placed AS (\
                       SELECT *, CAST(row_number() OVER (ORDER BY {ORDER}) AS BIGINT) - 1 AS place \
                       FROM counted\
                     ), located AS (\
                       SELECT *, coalesce(max(CASE WHEN execution_id = {execution_id} \
                         THEN place END) OVER (), 0) AS wanted \
                       FROM placed\
                     )"
                ),
                "located",
                format!(" WHERE place >= wanted - wanted % {limit}"),
            )
        }
    };
    Ok(Statement::new(
        format!(
            "WITH members AS (\
               SELECT {FACTS}, execution_id, verifier_card_uid, \
                 verifier_ref['name'] AS verifier_name, \
                 verifier_ref['version'] AS verifier_version, \
                 admission_disposition, refusal_code, refusal_message \
               FROM {VERIFY_PR_REVIEWS} \
               WHERE {pull_request} AND generation = {generation}\
             ), counted AS (\
               SELECT *, \
                 sum(CASE WHEN admission_disposition = 'reserved' THEN 1 ELSE 0 END) \
                   OVER () AS admitted, \
                 sum(CASE WHEN admission_disposition = 'refused' THEN 1 ELSE 0 END) \
                   OVER () AS refused \
               FROM members\
             ){located} \
             SELECT * FROM {source}{continuation} ORDER BY {ORDER} LIMIT {}",
            limit + 1
        ),
        params,
    ))
}

/// The selected lifecycle state and result of exactly `executions`, from the
/// store's published `lifecycles` when it has them.
fn build_executions_sql(executions: &[String], lifecycles: bool) -> Statement {
    let mut params = Vec::new();
    let ids = bind_in_list(&mut params, executions);
    let cte = ExecutionSelection::exact_executions(&ids)
        .over_lifecycles(lifecycles)
        .cte_sql();
    Statement::new(
        format!(
            "{cte} SELECT execution_id, verifier_card_uid, status, verdict, result_id \
             FROM executions"
        ),
        params,
    )
}

/// The requirements exactly `results` recorded, from the store's published
/// `lifecycles` when it has them.
fn build_judgments_sql(results: &[String], lifecycles: bool) -> Statement {
    let outputs = execution_outputs(lifecycles);
    let mut params = Vec::new();
    let ids = bind_in_list(&mut params, results);
    Statement::new(
        format!(
            "SELECT execution_id, result_id, to_json(output -> 'requirements') AS requirements \
             FROM {outputs} o WHERE result_id IN ({ids})"
        ),
        params,
    )
}

impl VerifySearch<'_> {
    /// List the readable reviews in `request`'s scope (exactly `1` Bifrost
    /// statement).
    ///
    /// # Errors
    /// Returns validation, authorization, projection, or Bifrost query errors.
    pub async fn reviews(
        &self,
        request: &SearchPullRequestReviewsRequest,
    ) -> Result<SearchPullRequestReviewsResponse, WyrdError> {
        let tenant = self.caller.data_tenant_id.to_string();
        let statement = build_reviews_sql(&tenant, request)?;
        let limit = page_limit(request.limit)?;
        let mut rows = self
            .query(statement, row_count(limit + 1), Some(limit + 1))
            .await?;
        let has_more = rows.len() > row_count(limit);
        rows.truncate(row_count(limit));
        let items = rows.iter().map(review).collect::<Result<Vec<_>, _>>()?;
        let next_cursor = items.last().filter(|_| has_more).map(|last| {
            encode_cursor(&ReviewCursor {
                ctx: context(&tenant, &request.scope),
                after: (last.observed_at, last.generation.clone()),
            })
        });
        Ok(SearchPullRequestReviewsResponse { items, next_cursor })
    }

    /// Read one page of a review's members, then their executions, then the
    /// judgments those executions selected (at most `3` sequential Bifrost
    /// statements). A read whose batch is empty is skipped, and a failed later
    /// read leaves the recorded membership and carries its own problem.
    ///
    /// # Errors
    /// Returns validation, authorization, projection, or Bifrost query errors
    /// for the membership, and [`WyrdError::NotFound`] when the review holds no
    /// readable member on this page, whether absent or unreadable.
    pub async fn review_members(
        &self,
        request: &PullRequestReviewMembersRequest,
    ) -> Result<PullRequestReviewMembersResponse, WyrdError> {
        let tenant = self.caller.data_tenant_id.to_string();
        let statement = build_members_sql(&tenant, request)?;
        let limit = page_limit(request.limit)?;
        let mut rows = self
            .query(statement, row_count(limit + 1), Some(limit + 1))
            .await?;
        let has_more = rows.len() > row_count(limit);
        rows.truncate(row_count(limit));
        let review = rows
            .first()
            .map(review)
            .transpose()?
            .ok_or_else(|| WyrdError::NotFound {
                message: "no such review of this pull request is retained for the caller"
                    .to_owned(),
                details: serde_json::json!({ "generation": request.generation }),
            })?;
        let mut items = rows.iter().map(member).collect::<Result<Vec<_>, _>>()?;
        let next_cursor = rows
            .last()
            .filter(|_| has_more)
            .map(|last| {
                Ok::<_, WyrdError>(encode_cursor(&ReviewCursor {
                    ctx: context(&tenant, &member_context(request)),
                    after: (
                        req_str(last, "verifier_name")?,
                        req_str(last, "verifier_version")?,
                        req_str(last, "verifier_card_uid")?,
                        req_str(last, "execution_id")?,
                    ),
                }))
            })
            .transpose()?;

        let executions_problem = self
            .attach_executions(&mut items)
            .await
            .err()
            .map(|error| error.problem());
        let judgments_problem = self
            .attach_judgments(&mut items)
            .await
            .err()
            .map(|error| error.problem());
        Ok(PullRequestReviewMembersResponse {
            review,
            items,
            next_cursor,
            executions_problem,
            judgments_problem,
        })
    }

    /// Attach each member's recorded execution in one batched statement. A
    /// recorded execution counts only for the member's own Verifier.
    ///
    /// # Errors
    /// Returns Bifrost query or projection errors, attaching nothing.
    async fn attach_executions(
        &self,
        members: &mut [PullRequestReviewMember],
    ) -> Result<(), WyrdError> {
        let ids: Vec<String> = members
            .iter()
            .map(|member| member.execution_id.to_string())
            .collect();
        let mut recorded = self
            .query(
                build_executions_sql(&ids, self.lifecycles()),
                ids.len(),
                None,
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    (
                        req_str(row, "execution_id")?,
                        opt_str(row, "verifier_card_uid")?,
                    ),
                    ReviewExecution {
                        status: req_str(row, "status")?,
                        verdict: opt_str(row, "verdict")?,
                        result_id: opt_str(row, "result_id")?,
                        failed_requirements: None,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, WyrdError>>()?;
        for (member, id) in members.iter_mut().zip(ids) {
            let verifier = member.verifier.uid.as_ref().map(ToString::to_string);
            member.execution = recorded.remove(&(id, verifier));
        }
        Ok(())
    }

    /// Attach the failed requirements of every selected result in one batched
    /// statement; no statement runs when no member has one.
    ///
    /// # Errors
    /// Returns Bifrost query or projection errors, attaching nothing.
    async fn attach_judgments(
        &self,
        members: &mut [PullRequestReviewMember],
    ) -> Result<(), WyrdError> {
        let results: Vec<String> = members
            .iter()
            .filter_map(|member| member.execution.as_ref()?.result_id.clone())
            .collect();
        if results.is_empty() {
            return Ok(());
        }
        let mut failed = self
            .query(
                build_judgments_sql(&results, self.lifecycles()),
                results.len(),
                None,
            )
            .await?
            .iter()
            .map(|row| {
                let key = (req_str(row, "execution_id")?, req_str(row, "result_id")?);
                Ok((key, failed_requirements(row)?))
            })
            .collect::<Result<BTreeMap<_, _>, WyrdError>>()?;
        for member in members {
            if let Some(execution) = &mut member.execution
                && let Some(result) = &execution.result_id
            {
                execution.failed_requirements = failed
                    .remove(&(member.execution_id.to_string(), result.clone()))
                    .flatten();
            }
        }
        Ok(())
    }
}

/// The rows a page shows.
///
/// # Errors
/// Returns [`WyrdError::Validation`] outside `1..=REVIEW_PAGE_MAX`.
fn page_limit(limit: Option<u32>) -> Result<u32, WyrdError> {
    let limit = limit.unwrap_or(REVIEW_PAGE_MAX);
    if (1..=REVIEW_PAGE_MAX).contains(&limit) {
        return Ok(limit);
    }
    Err(WyrdError::Validation {
        message: format!("`limit` must be between 1 and {REVIEW_PAGE_MAX}"),
        details: serde_json::json!({ "field": "limit" }),
    })
}

/// Bind `pull_request` and return the clause selecting exactly its rows.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a number no row can hold.
fn pull_request_clause(
    params: &mut Vec<wyrd_spec::vala::api::QueryParam>,
    pull_request: &ReviewedPullRequest,
) -> Result<String, WyrdError> {
    let number = i64::try_from(pull_request.number).map_err(|_| WyrdError::Validation {
        message: "`number` is not a pull request number".to_owned(),
        details: serde_json::json!({ "field": "pull_request.number" }),
    })?;
    let host = bind_str(params, pull_request.host.as_str());
    let repository = bind_str(params, pull_request.repository_id.as_str());
    let number = bind_i64(params, number);
    Ok(format!(
        "host = {host} AND repository_id = {repository} AND pr_number = {number}"
    ))
}

/// What a member cursor continues: one exact review.
fn member_context(request: &PullRequestReviewMembersRequest) -> (&ReviewedPullRequest, &str) {
    (&request.pull_request, &request.generation)
}

/// Fingerprint of `selection` read by `tenant`.
fn context(tenant: &str, selection: &impl Serialize) -> String {
    fingerprint(&serde_json::json!({ "tenant": tenant, "selection": selection }))
}

/// The position `raw` continues after, when it was issued to `tenant` for
/// `selection`.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a malformed or foreign cursor.
fn position<K: DeserializeOwned>(
    tenant: &str,
    selection: &impl Serialize,
    raw: Option<&str>,
) -> Result<Option<K>, WyrdError> {
    let Some(raw) = raw else { return Ok(None) };
    let cursor: ReviewCursor<K> = decode_cursor(raw, "cursor")?;
    if cursor.ctx != context(tenant, selection) {
        return Err(foreign_cursor("cursor"));
    }
    Ok(Some(cursor.after))
}

/// Decode the exact Card reference `kind/{prefix}_name@{prefix}_version` whose
/// UID is in `uid`.
///
/// # Errors
/// Returns a projection error for a missing or malformed part.
fn card_ref(row: &RowMap, kind: &str, prefix: &str, uid: &str) -> Result<CardRef, WyrdError> {
    let name = req_str(row, &format!("{prefix}_name"))?;
    let version = req_str(row, &format!("{prefix}_version"))?;
    let mut card = CardRef::from_str(&format!("{kind}/{name}@{version}"))
        .map_err(|_| projection_error(prefix, "a Card reference", None))?;
    card.uid = Some(
        CardUid::new(req_str(row, uid)?)
            .map_err(|_| projection_error(uid, "a Card UID", row.get(uid)))?,
    );
    Ok(card)
}

/// Decode a review's repeated facts and counts.
///
/// # Errors
/// Returns a projection error for a missing or malformed column.
fn review(row: &RowMap) -> Result<PullRequestReview, WyrdError> {
    Ok(PullRequestReview {
        generation: req_str(row, "generation")?,
        pull_request: ReviewedPullRequest {
            host: req_str(row, "host")?,
            repository_id: RepositoryId::new(req_str(row, "repository_id")?).map_err(|_| {
                projection_error(
                    "repository_id",
                    "a provider repository ID",
                    row.get("repository_id"),
                )
            })?,
            number: req_u64(row, "pr_number")?,
        },
        full_name: req_str(row, "full_name")?,
        title: req_str(row, "title")?,
        head_sha: req_str(row, "head_sha")?,
        admission_cause: req_str(row, "admission_cause")?,
        observed_at: req_ts(row, "observed_at")?,
        policy: card_ref(row, "Repository", "policy", "policy_uid")?,
        admitted: req_u64(row, "admitted")?,
        refused: req_u64(row, "refused")?,
    })
}

/// Decode one member as admission recorded it, with no execution attached.
///
/// # Errors
/// Returns a projection error for a missing or malformed column.
fn member(row: &RowMap) -> Result<PullRequestReviewMember, WyrdError> {
    let admission = match req_str(row, "admission_disposition")?.as_str() {
        "reserved" => ReviewAdmission::Reserved,
        "refused" => ReviewAdmission::Refused,
        _ => {
            return Err(projection_error(
                "admission_disposition",
                "a recorded admission",
                row.get("admission_disposition"),
            ));
        }
    };
    Ok(PullRequestReviewMember {
        execution_id: ExecutionId::from_str(&req_str(row, "execution_id")?).map_err(|_| {
            projection_error("execution_id", "an execution ID", row.get("execution_id"))
        })?,
        verifier: card_ref(row, "Verifier", "verifier", "verifier_card_uid")?,
        admission,
        refusal_code: opt_str(row, "refusal_code")?,
        refusal_message: opt_str(row, "refusal_message")?,
        execution: None,
    })
}

/// The part of a stored requirement a review member shows.
#[derive(Debug, Deserialize)]
struct RecordedJudgment {
    /// Requirement ID.
    id: TaskId,
    /// Its recorded outcome.
    outcome: RequirementOutcome,
}

/// The distinct requirements a row recorded as failed, `None` when no
/// requirement list is retained.
///
/// # Errors
/// Returns a projection error when the stored requirements are malformed.
fn failed_requirements(row: &RowMap) -> Result<Option<Vec<String>>, WyrdError> {
    let recorded: Option<Vec<RecordedJudgment>> = opt_json_value(row, "requirements")?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| {
            projection_error(
                "requirements",
                "recorded requirements",
                row.get("requirements"),
            )
        })?;
    Ok(recorded.map(|recorded| {
        recorded
            .into_iter()
            .filter(|judgment| judgment.outcome == RequirementOutcome::Failed)
            .map(|judgment| judgment.id.as_str().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }))
}
