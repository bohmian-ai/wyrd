//! Typed Verify search, summary, facet values, and progressive execution
//! sub-reads.
//!
//! [`VerifySearch`] owns authorization, dispatch and projection. Every
//! statement comes from [`VerifySql`] and runs through [`BoundedQuery`] as the
//! authenticated caller; every row decodes through the shared checked
//! extractors, so a malformed row is an error rather than a default.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr as _;

use chrono::{DateTime, Utc};
use futures_util::TryStreamExt as _;
use futures_util::future::join_all;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_server_analytics::query::collect::BoundedQuery;
use wyrd_server_analytics::query::floor::{MAX_BUCKET_GRID_POINTS, resolve_bucket_interval};
use wyrd_server_analytics::query::{
    RowMap, Statement, opt_f64, opt_i64, opt_json_value, opt_str, opt_ts, opt_u64,
    projection_error, req_str, req_ts, req_u64,
};
use wyrd_server_auth::Caller;
use wyrd_server_registry::cards::lookup::lookup_cards_for;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId, SlotName, VerificationResultId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::CardLookupRequest;
use wyrd_spec::verification::execution::{PublicationSelector, RequirementDetail};
use wyrd_spec::verification::search::{
    ExecutionDriftHistoryResponse, ExecutionDriftPoint, ExecutionDriftQuery,
    ExecutionGroupMemberItem, ExecutionGroupMemberPage, ExecutionGroupMembersQuery,
    ExecutionInputSlotResponse, ExecutionPublicationTextResponse,
    ExecutionReviewAssociationResponse, MAX_PUBLICATION_TEXT_PREVIEW_BYTES, VERIFY_FACET_DEFAULT,
    VerifyBucketPoint, VerifyExecutionRow, VerifyFacetBucket, VerifyFacetField, VerifyFacetResult,
    VerifyRankedVerifier, VerifySearchRequest, VerifySearchResponse, VerifySeriesKind,
    VerifySummaryRequest, VerifySummaryResponse, VerifyValuesRequest, VerifyValuesResponse,
    VerifyVerdictCount,
};
use wyrd_spec::verification::{
    PublicationName, TaskId, VerificationExecutionStatus, VerificationVerdict,
};

use super::service::VerificationControl;
use super::sql::{DRIFT_HISTORY_LIMIT, GROUP_MEMBERS_MAX, NULL_VERDICT, TOP_VERIFIERS, VerifyPage};
pub use super::sql::{
    VerifyFacetPosition, VerifyPageSql, VerifySql, build_facet_sql, build_summary_timeline_sql,
    build_summary_verifiers_sql, build_verify_page_sql,
};
use crate::domain_state::VerificationState;

/// Status the shared selection gives a direct execution with no result.
const NOT_RECORDED: &str = "not recorded";

/// Most timeline rows read: every bucket times a generous bound on the
/// distinct verdict and status pairs in one bucket.
const TIMELINE_MAX_ROWS: usize = MAX_BUCKET_GRID_POINTS * 16;

/// Verify search, summary, facet, and progressive execution sub-read owner.
pub struct VerifySearch<'a> {
    /// Server state holding the analytical, registry and auth owners.
    state: &'a VerificationState,
    /// The authenticated caller every read runs as.
    pub(super) caller: &'a Caller,
}

impl<'a> VerifySearch<'a> {
    /// Construct a Verify search owner bound to `state` and `caller`.
    #[must_use]
    pub const fn new(state: &'a VerificationState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// Whether the store publishes the lifecycle of every execution, which
    /// these reads then discover executions through.
    pub(super) fn lifecycles(&self) -> bool {
        self.state.postgres.wyrd().selects_progress()
    }

    /// Execute one statement as the verified caller through the shared
    /// [`BoundedQuery`] boundary, refusing more than `max_rows` rows.
    ///
    /// # Errors
    /// Returns authorization, planning, execution and result-ceiling errors.
    pub(super) async fn query(
        &self,
        statement: Statement,
        max_rows: usize,
        row_limit: Option<u32>,
    ) -> Result<Vec<RowMap>, WyrdError> {
        let cancel = CancellationToken::new();
        let mut caller = self.caller.clone();
        caller.request_id = wyrd_spec::request_id::RequestId::now_v7();
        BoundedQuery::new(self.state.analytics().clone())
            .run_keyed(
                caller,
                statement.sql,
                statement.params,
                max_rows,
                row_limit,
                &cancel,
            )
            .await
    }

    /// Resolve display labels `(name, version)` for a deduplicated set of
    /// Verifier Card UIDs in one batched PostgreSQL lookup using caller Card
    /// visibility; unresolved or ungranted UIDs stay unlinked.
    async fn resolve_verifier_labels(
        &self,
        uids: &BTreeSet<String>,
    ) -> BTreeMap<String, (String, String)> {
        if uids.is_empty() {
            return BTreeMap::new();
        }
        let parsed: Vec<CardUid> = uids
            .iter()
            .filter_map(|s| {
                Uuid::parse_str(s)
                    .ok()
                    .and_then(|u| CardUid::from_uuid(u).ok())
            })
            .collect();
        if parsed.is_empty() {
            return BTreeMap::new();
        }
        let request = CardLookupRequest {
            refs: Vec::new(),
            uids: parsed,
            include_inbound: false,
            include_spec: false,
        };
        let Ok(resp) = lookup_cards_for(self.state.registry(), self.caller, &request).await else {
            return BTreeMap::new();
        };
        resp.items
            .into_iter()
            .map(|item| {
                (
                    item.card.card_uid.to_string(),
                    (item.card.name.to_string(), item.card.version.to_string()),
                )
            })
            .collect()
    }

    /// Typed paginated Verify execution search (`1` Bifrost statement; optional
    /// single batched Card lookup on demand).
    ///
    /// # Errors
    /// Returns validation, predicate (`WYRD_VALA_400_QUERY_INVALID_SQL`),
    /// authorization, projection, or Bifrost query errors.
    pub async fn search(
        &self,
        request: VerifySearchRequest,
    ) -> Result<VerifySearchResponse, WyrdError> {
        let tenant = self.caller.data_tenant_id.to_string();
        let verify = VerifySql::new(request.from, request.to, &request.filters)?
            .over_lifecycles(self.lifecycles());
        let page = VerifyPage::new(&request)?;
        let plan = verify.page(&tenant, &page)?;

        let mut rows = self
            .query(
                Statement::new(plan.sql, plan.params),
                row_count(plan.row_limit),
                Some(plan.row_limit),
            )
            .await?;
        let shown = row_count(page.limit());
        let has_more = rows.len() > shown;
        rows.truncate(shown);
        let mut items = rows
            .iter()
            .map(execution_row)
            .collect::<Result<Vec<_>, _>>()?;

        if request.include_labels {
            let uids: BTreeSet<String> = items
                .iter()
                .filter_map(|item| item.verifier_card_uid.clone())
                .collect();
            let labels = self.resolve_verifier_labels(&uids).await;
            for item in &mut items {
                if let Some(uid) = item.verifier_card_uid.as_deref()
                    && let Some((name, version)) = labels.get(uid)
                {
                    item.verifier_name = Some(name.clone());
                    item.verifier_version = Some(version.clone());
                }
            }
        }

        let next_cursor = items
            .last()
            .filter(|_| has_more)
            .map(|last| verify.after_row(&tenant, &page, last));
        Ok(VerifySearchResponse {
            items,
            next_cursor,
            executed_sql: Some(plan.executed_sql),
            executed_params: plan.executed_params,
        })
    }

    /// Typed Verify summary (`<= 2` Bifrost statements in 1 wave + 1 optional
    /// batched Card lookup): synchronized timeline buckets, verdict totals, and
    /// ranked Verifiers with independent section error reporting.
    ///
    /// # Errors
    /// Returns validation or predicate errors before analytical execution.
    pub async fn summary(
        &self,
        request: VerifySummaryRequest,
    ) -> Result<VerifySummaryResponse, WyrdError> {
        let verify = VerifySql::new(request.from, request.to, &request.filters)?
            .over_lifecycles(self.lifecycles());
        let bucket = resolve_bucket_interval(request.from, request.to);
        let wants =
            |kind: VerifySeriesKind| request.series.is_empty() || request.series.contains(&kind);
        let want_timeline = wants(VerifySeriesKind::Timeline);
        let want_verdicts = wants(VerifySeriesKind::Verdicts);
        let want_verifiers = wants(VerifySeriesKind::TopVerifiers);
        let starts = if want_timeline {
            bucket.starts(request.from, request.to)?
        } else {
            Vec::new()
        };

        // Every row in range falls in one bucket, so the timeline also answers
        // the whole-window verdict totals.
        let counts = async {
            if want_timeline {
                self.query(verify.timeline(), TIMELINE_MAX_ROWS, None).await
            } else if want_verdicts {
                self.query(verify.verdicts(), TIMELINE_MAX_ROWS, None).await
            } else {
                Ok(Vec::new())
            }
        };
        let ranked = async {
            if want_verifiers {
                self.top_verifiers(&verify).await
            } else {
                Ok(Vec::new())
            }
        };
        let (counts, ranked) = tokio::join!(counts, ranked);

        let mut resp = VerifySummaryResponse {
            interval: bucket.sql_interval.to_owned(),
            interval_ms: bucket.width_ms,
            buckets: Vec::new(),
            buckets_problem: None,
            verdicts: Vec::new(),
            total_executions: None,
            verdicts_problem: None,
            top_verifiers: Vec::new(),
            top_verifiers_problem: None,
        };
        if want_timeline {
            match &counts {
                Ok(rows) => match timeline_buckets(rows, &starts, bucket.width_ms) {
                    Ok(buckets) => resp.buckets = buckets,
                    Err(err) => resp.buckets_problem = Some(err.problem()),
                },
                Err(err) => resp.buckets_problem = Some(err.problem()),
            }
        }
        if want_verdicts {
            match &counts {
                Ok(rows) => match verdict_totals(rows) {
                    Ok(verdicts) => {
                        resp.total_executions = Some(verdicts.iter().map(|row| row.count).sum());
                        resp.verdicts = verdicts;
                    }
                    Err(err) => resp.verdicts_problem = Some(err.problem()),
                },
                Err(err) => resp.verdicts_problem = Some(err.problem()),
            }
        }
        match ranked {
            Ok(ranked) => resp.top_verifiers = ranked,
            Err(err) => resp.top_verifiers_problem = Some(err.problem()),
        }
        Ok(resp)
    }

    /// The Verifiers with the most failed judgments, labelled in one batched
    /// Card lookup.
    ///
    /// # Errors
    /// Returns Bifrost query or projection errors.
    async fn top_verifiers(
        &self,
        verify: &VerifySql,
    ) -> Result<Vec<VerifyRankedVerifier>, WyrdError> {
        let rows = self
            .query(
                verify.top_verifiers(),
                row_count(TOP_VERIFIERS),
                Some(TOP_VERIFIERS),
            )
            .await?;
        let mut ranked = rows
            .iter()
            .map(|row| {
                Ok(VerifyRankedVerifier {
                    verifier_card_uid: req_str(row, "verifier_card_uid")?,
                    verifier_name: None,
                    verifier_version: None,
                    total: req_u64(row, "total")?,
                    failed: req_u64(row, "failed")?,
                })
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let uids = ranked
            .iter()
            .map(|item| item.verifier_card_uid.clone())
            .collect();
        let labels = self.resolve_verifier_labels(&uids).await;
        for item in &mut ranked {
            if let Some((name, version)) = labels.get(&item.verifier_card_uid) {
                item.verifier_name = Some(name.clone());
                item.verifier_version = Some(version.clone());
            }
        }
        Ok(ranked)
    }

    /// Batched disjunctive facet value counts: one Bifrost statement per
    /// distinct field in one concurrent wave. Each field omits only its own
    /// structured selection and fails independently.
    ///
    /// # Errors
    /// Returns validation or predicate errors for the range, filters, limit,
    /// or any field's cursor before any analytical execution.
    pub async fn values(
        &self,
        request: VerifyValuesRequest,
    ) -> Result<VerifyValuesResponse, WyrdError> {
        let verify = VerifySql::new(request.from, request.to, &request.filters)?
            .over_lifecycles(self.lifecycles());
        let limit = request.limit.unwrap_or(VERIFY_FACET_DEFAULT);
        let search = request.search.as_deref();
        let tenant = self.caller.data_tenant_id.to_string();
        let mut fields: Vec<VerifyFacetField> = Vec::new();
        for field in request.fields {
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        if let Some(unrequested) = request
            .cursors
            .keys()
            .find(|name| !fields.iter().any(|field| field.as_str() == name.as_str()))
        {
            return Err(WyrdError::Validation {
                message: format!("cursor names the unrequested field `{unrequested}`"),
                details: serde_json::json!({ "field": "cursors" }),
            });
        }
        let plans = fields
            .into_iter()
            .map(|field| {
                let after = request
                    .cursors
                    .get(field.as_str())
                    .map(|raw| verify.facet_position(&tenant, field, search, limit, raw))
                    .transpose()?;
                Ok((field, verify.facet(field, search, limit, after.as_ref())?))
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;

        let reads = plans.into_iter().map(|(field, statement)| {
            let (verify, tenant) = (&verify, tenant.as_str());
            async move {
                match self.facet_page(field, statement, limit).await {
                    Ok((values, last)) => VerifyFacetResult {
                        field,
                        values,
                        next_cursor: last
                            .map(|last| verify.after_facet(tenant, field, search, limit, last)),
                        problem: None,
                    },
                    Err(err) => VerifyFacetResult {
                        field,
                        values: Vec::new(),
                        next_cursor: None,
                        problem: Some(err.problem()),
                    },
                }
            }
        });
        Ok(VerifyValuesResponse {
            facets: join_all(reads).await,
        })
    }

    /// Read one facet page: its values, and the position to continue after
    /// when another value follows. Verifier values are labelled in one batched
    /// Card lookup.
    ///
    /// # Errors
    /// Returns Bifrost query or projection errors.
    async fn facet_page(
        &self,
        field: VerifyFacetField,
        statement: Statement,
        limit: u32,
    ) -> Result<(Vec<VerifyFacetBucket>, Option<VerifyFacetPosition>), WyrdError> {
        let fetch = limit.saturating_add(1);
        let rows = self.query(statement, row_count(fetch), Some(fetch)).await?;
        let shown = row_count(limit);
        let has_more = rows.len() > shown;
        let mut last = None;
        let mut values = Vec::with_capacity(rows.len().min(shown));
        for row in rows.iter().take(shown) {
            // Only the verdict is nullable; its null takes the wire sentinel here.
            let value = if field == VerifyFacetField::Verdict {
                opt_str(row, "value")?
            } else {
                Some(req_str(row, "value")?)
            };
            let count = req_u64(row, "frequency")?;
            values.push(VerifyFacetBucket {
                value: value.clone().unwrap_or_else(|| NULL_VERDICT.to_owned()),
                label: None,
                count,
            });
            last = Some(VerifyFacetPosition { count, value });
        }
        if field == VerifyFacetField::VerifierCardUid {
            let uids = values.iter().map(|bucket| bucket.value.clone()).collect();
            let labels = self.resolve_verifier_labels(&uids).await;
            for bucket in &mut values {
                if let Some((name, version)) = labels.get(&bucket.value) {
                    bucket.label = Some(format!("{name}@{version}"));
                }
            }
        }
        Ok((values, last.filter(|_| has_more)))
    }

    /// Authorize the caller against the recorded trusted subject parent
    /// carried by one execution row without performing an extra Bifrost read.
    ///
    /// # Errors
    /// Returns the undisclosing execution-not-found error when the row names no
    /// complete parent or the caller may not read it, and a projection error
    /// when a parent column has the wrong type.
    fn authorize_recorded_parent(
        &self,
        execution_id: ExecutionId,
        row: &RowMap,
        operation: &str,
    ) -> Result<(), WyrdError> {
        let kind = opt_str(row, "subject_kind")?;
        let name = opt_str(row, "subject_name")?;
        let version = opt_str(row, "subject_version")?;
        let uid = opt_str(row, "subject_card_uid")?.and_then(|uid| CardUid::new(uid).ok());
        let (Some(kind), Some(name), Some(version), Some(uid)) = (kind, name, version, uid) else {
            return Err(execution_not_found(execution_id));
        };
        let Ok(mut reference) = CardRef::from_str(&format!("{kind}/{name}@{version}")) else {
            return Err(execution_not_found(execution_id));
        };
        reference.uid = Some(uid.clone());
        let parent = CardPermissionScope::exact(&reference, uid);
        wyrd_server_auth::audit::authorize(
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            self.caller,
            &Permission::executions_read(parent),
            operation,
            &format!("verification.execution:{execution_id}"),
        )
        .map_err(|_| execution_not_found(execution_id))
    }

    /// Read one accepted input slot by `(execution_id, slot)` without exporting
    /// the complete input map (exactly `1` Bifrost statement).
    ///
    /// # Errors
    /// Returns authorization, not-found, projection, or Bifrost query errors.
    pub async fn execution_input_slot(
        &self,
        execution_id: ExecutionId,
        slot: &SlotName,
    ) -> Result<ExecutionInputSlotResponse, WyrdError> {
        let rows = self
            .query(
                VerifySql::input_slot(execution_id, slot, self.lifecycles()),
                1,
                None,
            )
            .await?;
        let row = rows
            .first()
            .ok_or_else(|| execution_not_found(execution_id))?;
        self.authorize_recorded_parent(execution_id, row, "verification.execution.input_slot")?;
        let value = opt_json_value(row, "slot_value")?.ok_or_else(|| slot_not_found(slot))?;
        Ok(ExecutionInputSlotResponse {
            execution_id: execution_id.to_string(),
            slot: slot.as_str().to_owned(),
            value,
        })
    }

    /// Page pinned group/session members of `execution_id` in one authorized
    /// Bifrost statement of up to 50 rows, preserving the exact recorded
    /// `(ordinal, execution_id, result_id)` tuple. A member recorded without a
    /// result, or whose pinned result is unavailable, has null status and
    /// verdict.
    ///
    /// # Errors
    /// Returns validation, authorization, not-found, projection, or Bifrost
    /// query errors.
    pub async fn execution_group_members(
        &self,
        execution_id: ExecutionId,
        query: &ExecutionGroupMembersQuery,
    ) -> Result<ExecutionGroupMemberPage, WyrdError> {
        let slot = SlotName::new(&query.slot).map_err(|err| WyrdError::Validation {
            message: err.to_string(),
            details: serde_json::json!({ "field": "slot" }),
        })?;
        let limit = query.limit.unwrap_or(GROUP_MEMBERS_MAX);
        let statement =
            VerifySql::group_members(execution_id, &slot, query.offset, limit, self.lifecycles())?;
        let rows = self.query(statement, row_count(limit), None).await?;
        let parent = rows
            .first()
            .ok_or_else(|| execution_not_found(execution_id))?;
        self.authorize_recorded_parent(
            execution_id,
            parent,
            "verification.execution.group_members",
        )?;
        let total = opt_u64(parent, "total")?.ok_or_else(|| slot_not_found(&slot))?;
        Ok(ExecutionGroupMemberPage {
            slot: query.slot.clone(),
            offset: query.offset,
            total,
            items: group_member_items(&rows, query.offset, limit, total)?,
            problem: None,
        })
    }

    /// Read selected drift window and up to 30 strictly preceding selected
    /// results from the same binding (`<= 2` Bifrost statements). A predecessor
    /// whose output is no longer retained keeps its place with no scores.
    ///
    /// # Errors
    /// Returns authorization, not-found (including a requirement the retained
    /// result never judged), projection, or Bifrost query errors.
    pub async fn execution_drift(
        &self,
        execution_id: ExecutionId,
        query: &ExecutionDriftQuery,
    ) -> Result<ExecutionDriftHistoryResponse, WyrdError> {
        let rows = self
            .query(
                VerifySql::drift_current(execution_id, self.lifecycles()),
                1,
                None,
            )
            .await?;
        let own = rows
            .first()
            .ok_or_else(|| execution_not_found(execution_id))?;
        self.authorize_recorded_parent(execution_id, own, "verification.execution.drift")?;
        if query.result_id.is_some() && opt_str(own, "result_id")? != query.result_id {
            return Err(execution_not_found(execution_id));
        }
        if let Some(requirements) = recorded_requirements(own)?
            && !requirements
                .iter()
                .any(|recorded| recorded.id.as_str() == query.requirement)
        {
            return Err(WyrdError::NotFound {
                message: format!("requirement `{}` not found on execution", query.requirement),
                details: serde_json::json!({ "requirement": query.requirement }),
            });
        }

        let history = match (opt_str(own, "binding_id")?, opt_ts(own, "ended_at")?) {
            (Some(binding_id), Some(ended_at)) => self
                .query(
                    VerifySql::drift_predecessors(
                        &binding_id,
                        ended_at,
                        execution_id,
                        self.lifecycles(),
                    ),
                    row_count(DRIFT_HISTORY_LIMIT),
                    Some(DRIFT_HISTORY_LIMIT),
                )
                .await?
                .iter()
                .map(|row| drift_point(row, &query.requirement))
                .collect::<Result<Vec<_>, _>>()?,
            _ => Vec::new(),
        };
        Ok(ExecutionDriftHistoryResponse {
            requirement: query.requirement.clone(),
            window_start: opt_str(own, "window_start")?,
            window_end: opt_str(own, "window_end")?,
            history,
        })
    }

    /// Read the pinned pull-request review association for `execution_id`
    /// (exactly `1` Bifrost statement).
    ///
    /// # Errors
    /// Returns authorization, not-found, projection, or Bifrost query errors.
    pub async fn execution_review_association(
        &self,
        execution_id: ExecutionId,
    ) -> Result<ExecutionReviewAssociationResponse, WyrdError> {
        let rows = self
            .query(
                VerifySql::review_association(execution_id, self.lifecycles()),
                1,
                None,
            )
            .await?;
        let row = rows.first().ok_or_else(|| WyrdError::NotFound {
            message: "no pull request review association for this execution".to_owned(),
            details: serde_json::json!({ "execution_id": execution_id.to_string() }),
        })?;
        self.authorize_recorded_parent(execution_id, row, "verification.execution.review")?;
        Ok(ExecutionReviewAssociationResponse {
            execution_id: execution_id.to_string(),
            repository: req_str(row, "repository")?,
            host: req_str(row, "host")?,
            repository_id: req_str(row, "repository_id")?,
            generation: req_str(row, "generation")?,
            pr_number: opt_i64(row, "pr_number")?,
            head_sha: opt_str(row, "head_sha")?,
        })
    }

    /// Read a bounded UTF-8 text preview (`<= 65,536` bytes) of one single-file
    /// publication under the exact retained publication authorization boundary.
    ///
    /// # Errors
    /// Returns authorization, not-found, validation (for directories, binary,
    /// or files exceeding 65,536 bytes), or storage errors.
    pub async fn execution_publication_text(
        &self,
        execution_id: ExecutionId,
        step: &TaskId,
        name: &PublicationName,
        selector: &PublicationSelector,
    ) -> Result<ExecutionPublicationTextResponse, WyrdError> {
        let control = VerificationControl::new(self.state);
        let (stream, len) = control
            .content(self.caller, execution_id, step, name, selector)
            .await?;
        if len > u64::try_from(MAX_PUBLICATION_TEXT_PREVIEW_BYTES).unwrap_or(65_536) {
            return Err(WyrdError::Validation {
                message: format!(
                    "publication exceeds the {MAX_PUBLICATION_TEXT_PREVIEW_BYTES}-byte text preview limit"
                ),
                details: serde_json::json!({
                    "size_bytes": len,
                    "max_bytes": MAX_PUBLICATION_TEXT_PREVIEW_BYTES
                }),
            });
        }
        let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        futures_util::pin_mut!(stream);
        while let Some(chunk) = stream.try_next().await.map_err(|err| WyrdError::Internal {
            message: format!("failed to read publication bytes: {err}"),
            details: serde_json::json!({}),
        })? {
            if bytes.len().saturating_add(chunk.len()) > MAX_PUBLICATION_TEXT_PREVIEW_BYTES {
                return Err(WyrdError::Validation {
                    message: format!(
                        "publication exceeds the {MAX_PUBLICATION_TEXT_PREVIEW_BYTES}-byte text preview limit"
                    ),
                    details: serde_json::json!({ "max_bytes": MAX_PUBLICATION_TEXT_PREVIEW_BYTES }),
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(bytes).map_err(|_| WyrdError::Validation {
            message: "publication is binary and cannot be previewed as UTF-8 text".to_owned(),
            details: serde_json::json!({}),
        })?;
        Ok(ExecutionPublicationTextResponse {
            path: selector
                .path
                .clone()
                .unwrap_or_else(|| name.as_str().to_owned()),
            size_bytes: u64::try_from(text.len()).unwrap_or(len),
            text,
        })
    }
}

/// How one counted execution ended, or that it has not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutionOutcome {
    /// A selected result judged it.
    Judged(VerificationVerdict),
    /// It is still queued, running, or waiting.
    Unfinished,
    /// It ended without a visible verdict: cancelled, timed out, errored, or
    /// its result was never recorded.
    NoVerdict,
}

impl ExecutionOutcome {
    /// Classify a row by its exact nullable `verdict` and `status`.
    ///
    /// # Errors
    /// Returns a projection error for a verdict or status outside the recorded
    /// vocabulary.
    fn of(row: &RowMap) -> Result<Self, WyrdError> {
        if let Some(verdict) = opt_str(row, "verdict")? {
            return VerificationVerdict::from_str(&verdict)
                .map(Self::Judged)
                .map_err(|_| {
                    projection_error("verdict", "a recorded verdict", row.get("verdict"))
                });
        }
        let status = req_str(row, "status")?;
        if status == NOT_RECORDED {
            return Ok(Self::NoVerdict);
        }
        match VerificationExecutionStatus::from_str(&status) {
            Ok(
                VerificationExecutionStatus::Pending
                | VerificationExecutionStatus::Running
                | VerificationExecutionStatus::Retrying
                | VerificationExecutionStatus::Waiting,
            ) => Ok(Self::Unfinished),
            Ok(
                VerificationExecutionStatus::Completed
                | VerificationExecutionStatus::Cancelled
                | VerificationExecutionStatus::TimedOut
                | VerificationExecutionStatus::Errored,
            ) => Ok(Self::NoVerdict),
            Err(_) => Err(projection_error(
                "status",
                "a recorded execution status",
                row.get("status"),
            )),
        }
    }
}

/// Project timeline rows onto the bucket grid `starts`; a bucket with no rows
/// counts zero. The failure rate is failed over judged executions, absent when
/// none was judged.
///
/// # Errors
/// Returns a projection error for a malformed row or one outside the grid.
fn timeline_buckets(
    rows: &[RowMap],
    starts: &[DateTime<Utc>],
    width_ms: i64,
) -> Result<Vec<VerifyBucketPoint>, WyrdError> {
    let mut buckets: Vec<VerifyBucketPoint> = starts
        .iter()
        .map(|start| VerifyBucketPoint {
            bucket_start: *start,
            total: 0,
            passed: 0,
            failed: 0,
            inconclusive: 0,
            error: 0,
            unfinished: 0,
            failure_rate: None,
        })
        .collect();
    let width_ms = width_ms.max(1);
    for row in rows {
        let at = req_ts(row, "at")?;
        let count = req_u64(row, "cnt")?;
        // Bifrost may truncate a bucket start to microseconds, so rows match
        // the nearest grid start rather than an equal instant.
        let bucket = starts
            .first()
            .map(|from| ((at - *from).num_milliseconds() + width_ms / 2).div_euclid(width_ms))
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| buckets.get_mut(index))
            .ok_or_else(|| projection_error("at", "a bucket in range", row.get("at")))?;
        bucket.total += count;
        match ExecutionOutcome::of(row)? {
            ExecutionOutcome::Judged(VerificationVerdict::Passed) => bucket.passed += count,
            ExecutionOutcome::Judged(VerificationVerdict::Failed) => bucket.failed += count,
            ExecutionOutcome::Judged(VerificationVerdict::Inconclusive) => {
                bucket.inconclusive += count;
            }
            ExecutionOutcome::NoVerdict => bucket.error += count,
            ExecutionOutcome::Unfinished => bucket.unfinished += count,
        }
    }
    for bucket in &mut buckets {
        let judged = bucket.passed + bucket.failed + bucket.inconclusive;
        bucket.failure_rate = (judged > 0).then(|| bucket.failed as f64 / judged as f64);
    }
    Ok(buckets)
}

/// Sum rows counted by nullable `verdict`, null first, whatever finer grouping
/// they carry.
///
/// # Errors
/// Returns a projection error for a malformed verdict or count.
fn verdict_totals(rows: &[RowMap]) -> Result<Vec<VerifyVerdictCount>, WyrdError> {
    let mut totals: BTreeMap<Option<String>, u64> = BTreeMap::new();
    for row in rows {
        *totals.entry(opt_str(row, "verdict")?).or_default() += req_u64(row, "cnt")?;
    }
    Ok(totals
        .into_iter()
        .map(|(verdict, count)| VerifyVerdictCount { verdict, count })
        .collect())
}

/// Decode a group page's members, which must be exactly the recorded ordinals
/// `offset..min(offset + limit, total)`. The one parent-only row of a page
/// past the last member holds none.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when an ordinal is missing, repeated or out
/// of order, or an identity is malformed.
fn group_member_items(
    rows: &[RowMap],
    offset: u32,
    limit: u32,
    total: u64,
) -> Result<Vec<ExecutionGroupMemberItem>, WyrdError> {
    let expected = total
        .saturating_sub(u64::from(offset))
        .min(u64::from(limit));
    let mut items = Vec::with_capacity(rows.len());
    for (row, ordinal) in rows.iter().zip(offset..) {
        let Some(recorded) = opt_u64(row, "ordinal")? else {
            break;
        };
        if recorded != u64::from(ordinal) {
            return Err(projection_error(
                "ordinal",
                "the next recorded ordinal",
                row.get("ordinal"),
            ));
        }
        items.push(ExecutionGroupMemberItem {
            ordinal,
            execution_id: ExecutionId::from_str(&req_str(row, "execution_id")?).map_err(|_| {
                projection_error("execution_id", "an execution ID", row.get("execution_id"))
            })?,
            result_id: opt_str(row, "result_id")?
                .map(|id| VerificationResultId::from_str(&id))
                .transpose()
                .map_err(|_| projection_error("result_id", "a result ID", row.get("result_id")))?,
            status: opt_str(row, "status")?,
            verdict: opt_str(row, "verdict")?,
        });
    }
    if u64::try_from(items.len()).ok() != Some(expected) {
        return Err(WyrdError::Internal {
            message: "group member page does not cover its recorded ordinals".to_owned(),
            details: serde_json::json!({ "expected": expected, "returned": items.len() }),
        });
    }
    Ok(items)
}

/// The part of a stored requirement a drift history reads.
#[derive(Debug, Deserialize)]
struct RecordedRequirement {
    /// Requirement ID.
    id: TaskId,
    /// Check-specific detail; only a drift check records one.
    #[serde(default)]
    detail: Option<RequirementDetail>,
}

/// The requirements a row's output recorded, `None` when no output is
/// retained.
///
/// # Errors
/// Returns a projection error when the stored requirements are malformed.
fn recorded_requirements(row: &RowMap) -> Result<Option<Vec<RecordedRequirement>>, WyrdError> {
    opt_json_value(row, "requirements")?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| {
            projection_error(
                "requirements",
                "recorded requirements",
                row.get("requirements"),
            )
        })
}

/// One predecessor's scores for `requirement`. A measured feature without a
/// score is present and null; an unretained output has no features at all.
///
/// # Errors
/// Returns a projection error for a malformed row.
fn drift_point(row: &RowMap, requirement: &str) -> Result<ExecutionDriftPoint, WyrdError> {
    let scores = recorded_requirements(row)?
        .unwrap_or_default()
        .into_iter()
        .filter(|recorded| recorded.id.as_str() == requirement)
        .filter_map(|recorded| recorded.detail)
        .flat_map(|RequirementDetail::Drift(report)| report.features)
        .map(|(feature, report)| (feature.as_str().to_owned(), report.score))
        .collect();
    Ok(ExecutionDriftPoint {
        execution_id: req_str(row, "execution_id")?,
        ended_at: req_ts(row, "ended_at")?,
        window_start: opt_str(row, "window_start")?,
        window_end: opt_str(row, "window_end")?,
        scores,
    })
}

/// Decode one list row; labels are resolved separately.
///
/// # Errors
/// Returns a projection error when a required column is missing or any column
/// has the wrong type.
fn execution_row(row: &RowMap) -> Result<VerifyExecutionRow, WyrdError> {
    Ok(VerifyExecutionRow {
        execution_id: req_str(row, "execution_id")?,
        result_id: opt_str(row, "result_id")?,
        status: req_str(row, "status")?,
        verdict: opt_str(row, "verdict")?,
        origin: req_str(row, "origin")?,
        verifier_card_uid: opt_str(row, "verifier_card_uid")?,
        verifier_name: None,
        verifier_version: None,
        subject_card_uid: opt_str(row, "subject_card_uid")?,
        subject_name: opt_str(row, "subject_name")?,
        subject_kind: opt_str(row, "subject_kind")?,
        service_name: opt_str(row, "service_name")?,
        run_id: opt_str(row, "run_id")?,
        group_id: opt_str(row, "group_id")?,
        binding_id: opt_str(row, "binding_id")?,
        repository: opt_str(row, "repository")?,
        pull_request: opt_str(row, "pull_request")?,
        pr_number: opt_i64(row, "pr_number")?,
        review_set: opt_str(row, "review_set")?,
        head_sha: opt_str(row, "head")?,
        review_host: opt_str(row, "review_host")?,
        review_repository_id: opt_str(row, "review_repository_id")?,
        policy: opt_str(row, "policy")?,
        recorded_at: req_ts(row, "recorded_at")?,
        started_at: opt_ts(row, "started_at")?,
        ended_at: opt_ts(row, "ended_at")?,
        duration_ms: opt_f64(row, "duration_ms")?,
    })
}

/// `rows` as an in-memory row count.
pub(super) fn row_count(rows: u32) -> usize {
    usize::try_from(rows).unwrap_or(usize::MAX)
}

/// The one answer for an execution that is absent or that the caller may not
/// read, so the two cannot be told apart.
fn execution_not_found(execution_id: ExecutionId) -> WyrdError {
    WyrdError::VerificationExecutionNotFound {
        message: "no verification execution with this ID in the caller's tenant".to_owned(),
        details: serde_json::json!({ "execution_id": execution_id.to_string() }),
    }
}

/// The answer for a slot an authorized execution did not record in the
/// requested form.
fn slot_not_found(slot: &SlotName) -> WyrdError {
    WyrdError::NotFound {
        message: format!("input slot `{}` not found on execution", slot.as_str()),
        details: serde_json::json!({ "slot": slot.as_str() }),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use serde_json::{Value, json};

    use super::*;

    /// A keyed row holding `value`'s object fields.
    ///
    /// # Panics
    /// Panics when `value` is not an object.
    fn row(value: Value) -> RowMap {
        value
            .as_object()
            .expect("object row")
            .clone()
            .into_iter()
            .collect()
    }

    /// Proves the timeline separates unfinished work from work that ended
    /// without a verdict, keeps both out of the failure rate, leaves the rate
    /// absent when nothing was judged, and refuses an unknown status.
    ///
    /// # Panics
    /// Panics when an outcome is miscounted.
    #[test]
    fn timeline_separates_unfinished_from_ended_without_verdict() {
        let from = DateTime::from_timestamp_nanos(1_764_550_800_000_000_123);
        let starts = [from, from + Duration::minutes(1)];
        let counted = |verdict: Value, status: &str| {
            row(json!({
                "at": from.timestamp_nanos_opt().map(|nanos| nanos - 123),
                "verdict": verdict, "status": status, "cnt": 2
            }))
        };
        let buckets = timeline_buckets(
            &[
                counted(json!("passed"), "completed"),
                counted(json!("failed"), "completed"),
                counted(Value::Null, "running"),
                counted(Value::Null, "timed_out"),
                counted(Value::Null, NOT_RECORDED),
            ],
            &starts,
            60_000,
        )
        .expect("valid rows");
        assert_eq!(buckets[0].total, 10);
        assert_eq!(buckets[0].unfinished, 2);
        assert_eq!(buckets[0].error, 4);
        assert_eq!(buckets[0].failure_rate, Some(0.5));
        assert_eq!(buckets[1].total, 0);
        assert_eq!(buckets[1].failure_rate, None);
        assert!(
            timeline_buckets(&[counted(Value::Null, "lost")], &starts, 60_000).is_err(),
            "an unknown status must not be counted"
        );
    }

    /// Proves a group page keeps repeated members and recorded absence, reads
    /// a parent-only row as empty only past the last member, and refuses a gap.
    ///
    /// # Panics
    /// Panics when members are dropped, merged, or a gap is accepted.
    #[test]
    fn group_page_covers_exactly_its_recorded_ordinals() {
        let id = ExecutionId::new_v7().to_string();
        let member = |ordinal: u32| {
            row(json!({
                "ordinal": ordinal, "execution_id": id, "result_id": null,
                "status": null, "verdict": null
            }))
        };
        let items = group_member_items(&[member(1), member(2)], 1, 50, 3).expect("full page");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].execution_id, items[1].execution_id);
        assert_eq!(items[1].result_id, None);

        let parent_only = [row(json!({ "ordinal": null }))];
        assert!(
            group_member_items(&parent_only, 3, 50, 3)
                .expect("past the end")
                .is_empty()
        );
        assert!(group_member_items(&parent_only, 0, 50, 3).is_err());
        assert!(group_member_items(&[member(0), member(2)], 0, 50, 2).is_err());
    }
}
