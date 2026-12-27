//! The Bifrost statements behind every Verify read, and their page cursors.
//!
//! List, summary and facet statements select executions by input `recorded_at`
//! through the shared [`ExecutionSelection`], bound as `$1` from and `$2` to;
//! every caller value is bound too. Pages read one row past the shown page and
//! continue strictly after the last shown row through an opaque cursor bound to
//! the tenant and the selection it was issued for. Single-execution statements
//! take exact identities and never a time range.

use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use wyrd_server_analytics::query::executions::{
    ExecutionSelection, VERIFY_EXECUTIONS, VERIFY_PR_REVIEWS, execution_inputs, execution_outputs,
    execution_results,
};
use wyrd_server_analytics::query::floor::{
    ColumnKind, CompiledPredicate, PredicateSchema, compile_predicate_with_columns,
    resolve_bucket_interval,
};
use wyrd_server_analytics::query::{
    Statement, bind_f64, bind_i64, bind_in_list, bind_str, bind_ts, ts_param, validate_range,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ExecutionId, SlotName};
use wyrd_spec::vala::api::QueryParam;
use wyrd_spec::verification::search::{
    VERIFY_FACET_MAX, VERIFY_PAGE_DEFAULT, VERIFY_PAGE_MAX, VerifyExecutionRow, VerifyFacetField,
    VerifyFilter, VerifyGroupBy, VerifySearchRequest, VerifySortDirection, VerifySortField,
};

/// Wire spelling of the null verdict in filters and facet values.
pub(super) const NULL_VERDICT: &str = "__null__";

/// Verifiers returned by the ranked summary section.
pub(super) const TOP_VERIFIERS: u32 = 20;

/// Predecessors returned by one drift history.
pub(super) const DRIFT_HISTORY_LIMIT: u32 = 30;

/// Members returned by one group page at most.
pub(super) const GROUP_MEMBERS_MAX: u32 = 50;

/// The one failure definition of Verify summaries: a `failed` verdict. A run
/// that ended without a verdict is a lifecycle outcome, not a failed judgment.
const FAILED: &str = "verdict = 'failed'";

/// Longest cursor accepted.
const CURSOR_MAX_BYTES: usize = 8 * 1024;

/// Most subject Card UIDs one filter may name.
const SUBJECT_UIDS_MAX: usize = 20;

/// One Verify list page: the statement production submits, and the cursorless
/// statement handed to the Query workbench.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyPageSql {
    /// The submitted SQL, cursor and lookahead included.
    pub sql: String,
    /// Positional binds of `sql`.
    pub params: Vec<QueryParam>,
    /// Outer row limit submitted with `sql`: the page size plus one lookahead.
    pub row_limit: u32,
    /// The same selection and order without cursor or lookahead.
    pub executed_sql: String,
    /// Positional binds of `executed_sql`.
    pub executed_params: Vec<QueryParam>,
}

/// The resolved order, size and continuation of one Verify list page.
#[derive(Debug, Clone, Copy)]
pub struct VerifyPage<'a> {
    /// Sort column.
    sort: VerifySortField,
    /// Sort direction.
    direction: VerifySortDirection,
    /// Grouping column arranged ahead of the sort.
    group_by: Option<VerifyGroupBy>,
    /// Rows shown, within `1..=VERIFY_PAGE_MAX`.
    limit: u32,
    /// The caller's opaque continuation.
    cursor: Option<&'a str>,
}

impl<'a> VerifyPage<'a> {
    /// Resolve `request`'s defaults and validate its page size (`1..=VERIFY_PAGE_MAX`).
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when `request.limit` is supplied as `0`
    /// or exceeds [`VERIFY_PAGE_MAX`].
    pub fn new(request: &'a VerifySearchRequest) -> Result<Self, WyrdError> {
        let limit = match request.limit {
            None => VERIFY_PAGE_DEFAULT,
            Some(limit) if (1..=VERIFY_PAGE_MAX).contains(&limit) => limit,
            Some(limit) => {
                return Err(WyrdError::Validation {
                    message: format!("limit must be between 1 and {VERIFY_PAGE_MAX}"),
                    details: serde_json::json!({ "field": "limit", "value": limit }),
                });
            }
        };
        Ok(Self {
            sort: request.sort.unwrap_or(VerifySortField::RecordedAt),
            direction: request.direction.unwrap_or(VerifySortDirection::Desc),
            group_by: request.group_by,
            limit,
            cursor: request.cursor.as_deref(),
        })
    }

    /// Rows shown on this page.
    pub(super) const fn limit(&self) -> u32 {
        self.limit
    }
}

/// The last shown value of a facet page, which the next page continues after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyFacetPosition {
    /// Its execution count.
    pub count: u64,
    /// Its value; `None` is the null verdict, which sorts last within a count.
    pub value: Option<String>,
}

/// An opaque list continuation. It grants nothing; the read is authorized anew.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageCursor {
    /// Tenant it was issued to.
    t: String,
    /// Fingerprint of the selection and order it continues.
    ctx: String,
    /// Group value of the last shown row, when grouped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grp: Option<String>,
    /// Sort value of the last shown row; absent when it was null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    k1: Option<String>,
    /// Execution ID of the last shown row.
    k2: String,
}

/// An opaque facet continuation. It grants nothing; the read is authorized anew.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FacetCursor {
    /// Tenant it was issued to.
    t: String,
    /// Fingerprint of the facet population and order it continues.
    ctx: String,
    /// Facet field it pages.
    field: String,
    /// Count of the last shown value.
    last_count: u64,
    /// The last shown value; absent when it was null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_value: Option<String>,
}

/// The statements of one validated Verify population: a half-open range,
/// normalized structured filters, and one compiled predicate.
#[derive(Debug, Clone)]
pub struct VerifySql {
    /// Inclusive start of the input `recorded_at` range.
    from: DateTime<Utc>,
    /// Exclusive end of the input `recorded_at` range.
    to: DateTime<Utc>,
    /// Structured filters, sorted and deduplicated; its `where_sql` is always
    /// `None` because [`Self::predicate`] owns the expression.
    filters: VerifyFilter,
    /// The caller's `WHERE` expression, compiled once.
    predicate: CompiledPredicate,
    /// Whether statements read the store's published lifecycles.
    lifecycles: bool,
}

impl VerifySql {
    /// Validate a population, compiling its predicate once.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when `from >= to` or `filters` names
    /// too many subject Cards, and `WYRD_VALA_400_QUERY_INVALID_SQL` when
    /// `filters.where_sql` is not an accepted predicate.
    pub fn new(
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        filters: &VerifyFilter,
    ) -> Result<Self, WyrdError> {
        validate_range(from, to)?;
        if filters.subject_card_uids.len() > SUBJECT_UIDS_MAX {
            return Err(WyrdError::Validation {
                message: format!("`subject_card_uids` accepts at most {SUBJECT_UIDS_MAX} values"),
                details: serde_json::json!({ "field": "filters.subject_card_uids" }),
            });
        }
        let predicate = compile_predicate_with_columns(
            filters.where_sql.as_deref().unwrap_or_default(),
            &predicate_schema(),
        )?;
        let mut filters = filters.clone();
        filters.where_sql = None;
        filters.execution_id = filters
            .execution_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        for values in [
            &mut filters.statuses,
            &mut filters.verdicts,
            &mut filters.verifier_card_uids,
            &mut filters.repositories,
            &mut filters.service_names,
            &mut filters.subject_names,
            &mut filters.run_ids,
            &mut filters.group_ids,
            &mut filters.pull_requests,
            &mut filters.subject_card_uids,
        ] {
            values.sort_unstable();
            values.dedup();
        }
        Ok(Self {
            from,
            to,
            filters,
            predicate,
            lifecycles: false,
        })
    }

    /// Read executions from the store's published lifecycles when it has them;
    /// see [`ExecutionSelection::over_lifecycles`].
    #[must_use]
    pub const fn over_lifecycles(mut self, lifecycles: bool) -> Self {
        self.lifecycles = lifecycles;
        self
    }

    /// The shared `executions` relation over `$1..$2`, with review columns
    /// when `reviews`.
    fn executions(&self, reviews: bool) -> String {
        ExecutionSelection::recorded_range("$1", "$2")
            .with_reviews(reviews)
            .over_lifecycles(self.lifecycles)
            .cte_sql()
    }

    /// One page of executions in `page`'s order, after its cursor.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a cursor that is malformed or was
    /// issued for another tenant, population or order.
    pub fn page(&self, tenant: &str, page: &VerifyPage<'_>) -> Result<VerifyPageSql, WyrdError> {
        let mut params = self.range_params();
        let mut clauses = self.clauses(&self.filters, &mut params);
        // A Repository's executions are read with the reviews that ran them.
        let reviews = self.needs_reviews(&self.filters, page.group_by, None)
            || !self.filters.repositories.is_empty();
        let review_columns = if reviews {
            "pull_request, pr_number, review_set, head, policy, review_host, review_repository_id"
        } else {
            "NULL AS pull_request, NULL AS pr_number, NULL AS review_set, NULL AS head, \
             NULL AS policy, NULL AS review_host, NULL AS review_repository_id"
        };
        let columns = format!(
            "SELECT execution_id, result_id, status, verdict, origin, \
               verifier_card_uid, subject_card_uid, subject_name, subject_kind, \
               service_name, run_id, group_id, binding_id, repository, \
               recorded_at, started_at, ended_at, duration_ms, {review_columns} \
             FROM executions"
        );
        let sort = sort_column(page.sort);
        let direction = match page.direction {
            VerifySortDirection::Asc => "ASC",
            VerifySortDirection::Desc => "DESC",
        };
        let order = format!("{sort} {direction} NULLS LAST, execution_id {direction}");
        let order = match page.group_by.map(group_expression) {
            Some(group) => format!("{group} ASC, {order}"),
            None => order,
        };

        let limit = page.limit;
        let selection = format!("{} {columns}", self.executions(reviews));
        let executed_sql = format!(
            "{selection}{} ORDER BY {order} LIMIT {limit}",
            where_sql(&clauses)
        );
        let executed_params = params.clone();
        if let Some(raw) = page.cursor {
            let cursor: PageCursor = decode_cursor(raw, "cursor")?;
            if cursor.t != tenant || cursor.ctx != self.page_context(tenant, page) {
                return Err(foreign_cursor("cursor"));
            }
            clauses.push(continuation(page, cursor, &mut params)?);
        }
        let row_limit = limit + 1;
        Ok(VerifyPageSql {
            sql: format!(
                "{selection}{} ORDER BY {order} LIMIT {row_limit}",
                where_sql(&clauses)
            ),
            params,
            row_limit,
            executed_sql,
            executed_params,
        })
    }

    /// The cursor continuing `page` after `row`, its last shown row.
    pub(super) fn after_row(
        &self,
        tenant: &str,
        page: &VerifyPage<'_>,
        row: &VerifyExecutionRow,
    ) -> String {
        let instant = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        let grp = page.group_by.map(|group| {
            match group {
                VerifyGroupBy::RunId => &row.run_id,
                VerifyGroupBy::SubjectName => &row.subject_name,
                VerifyGroupBy::ServiceName => &row.service_name,
                VerifyGroupBy::GroupId => &row.group_id,
                VerifyGroupBy::PullRequest => &row.pull_request,
            }
            .clone()
            .unwrap_or_default()
        });
        let k1 = match page.sort {
            VerifySortField::RecordedAt => Some(instant(row.recorded_at)),
            VerifySortField::EndedAt => row.ended_at.map(instant),
            VerifySortField::StartedAt => row.started_at.map(instant),
            VerifySortField::DurationMs => row.duration_ms.map(|ms| ms.to_string()),
            VerifySortField::Status => Some(row.status.clone()),
            VerifySortField::Verdict => row.verdict.clone(),
            VerifySortField::SubjectName => row.subject_name.clone(),
            VerifySortField::ServiceName => row.service_name.clone(),
        };
        encode_cursor(&PageCursor {
            t: tenant.to_owned(),
            ctx: self.page_context(tenant, page),
            grp,
            k1,
            k2: row.execution_id.clone(),
        })
    }

    /// Execution counts per time bucket, verdict and lifecycle status. Buckets
    /// start at the range start, matching `BucketInterval::starts`.
    #[must_use]
    pub fn timeline(&self) -> Statement {
        let mut params = self.range_params();
        // Bound first so the interval is always `$3`.
        bind_str(
            &mut params,
            resolve_bucket_interval(self.from, self.to).sql_interval,
        );
        let clauses = self.clauses(&self.filters, &mut params);
        let cte = self.executions(self.needs_reviews(&self.filters, None, None));
        Statement::new(
            format!(
                "{cte} SELECT date_bin($3::interval, recorded_at, $1::timestamptz) AS at, \
                   verdict, status, count(*) AS cnt \
                 FROM executions{} GROUP BY 1, 2, 3",
                where_sql(&clauses)
            ),
            params,
        )
    }

    /// Execution counts per nullable verdict over the whole range, for a
    /// summary that does not also read the timeline.
    #[must_use]
    pub fn verdicts(&self) -> Statement {
        let mut params = self.range_params();
        let clauses = self.clauses(&self.filters, &mut params);
        let cte = self.executions(self.needs_reviews(&self.filters, None, None));
        Statement::new(
            format!(
                "{cte} SELECT verdict, count(*) AS cnt FROM executions{} GROUP BY 1",
                where_sql(&clauses)
            ),
            params,
        )
    }

    /// The Verifiers with the most failed judgments.
    #[must_use]
    pub fn top_verifiers(&self) -> Statement {
        let mut params = self.range_params();
        let clauses = self.clauses(&self.filters, &mut params);
        let cte = self.executions(self.needs_reviews(&self.filters, None, None));
        Statement::new(
            format!(
                "{cte} SELECT verifier_card_uid, count(*) AS total, \
                   count(*) FILTER (WHERE {FAILED}) AS failed \
                 FROM executions{} GROUP BY verifier_card_uid \
                 ORDER BY failed DESC, total DESC, verifier_card_uid ASC \
                 LIMIT {TOP_VERIFIERS}",
                where_sql(&clauses)
            ),
            params,
        )
    }

    /// One page of `field`'s values, most executions first, after `after`,
    /// with one lookahead row. The population omits only `field`'s own
    /// structured selection and keeps the whole predicate.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when `limit` is outside
    /// `1..=VERIFY_FACET_MAX` or `after` holds an impossible count.
    pub fn facet(
        &self,
        field: VerifyFacetField,
        search: Option<&str>,
        limit: u32,
        after: Option<&VerifyFacetPosition>,
    ) -> Result<Statement, WyrdError> {
        if !(1..=VERIFY_FACET_MAX).contains(&limit) {
            return Err(WyrdError::Validation {
                message: format!("`limit` must be between 1 and {VERIFY_FACET_MAX}"),
                details: serde_json::json!({ "field": "limit" }),
            });
        }
        let filters = self.filters_without(field);
        let mut params = self.range_params();
        let mut clauses = self.clauses(&filters, &mut params);
        let column = field.as_str();
        if field != VerifyFacetField::Verdict {
            clauses.push(format!("{column} IS NOT NULL AND {column} <> ''"));
        }
        if let Some(search) = search.map(str::trim).filter(|text| !text.is_empty()) {
            let pattern = bind_str(&mut params, format!("%{}%", escape_like(search)));
            clauses.push(format!("{column} ILIKE {pattern}"));
        }
        let continuation = match after {
            None => String::new(),
            Some(after) => {
                let count = i64::try_from(after.count).map_err(|_| foreign_cursor("cursors"))?;
                let count = bind_i64(&mut params, count);
                match &after.value {
                    // Null sorts last within its count, so only lower counts follow.
                    None => format!(" WHERE frequency < {count}"),
                    Some(value) => {
                        let value = bind_str(&mut params, value.as_str());
                        format!(
                            " WHERE frequency < {count} \
                               OR (frequency = {count} AND (value > {value} OR value IS NULL))"
                        )
                    }
                }
            }
        };
        let cte = self.executions(self.needs_reviews(&filters, None, Some(field)));
        Ok(Statement::new(
            format!(
                "{cte}, values_by_count AS (\
                   SELECT {column} AS value, count(*) AS frequency \
                   FROM executions{} GROUP BY 1\
                 ) \
                 SELECT value, frequency FROM values_by_count{continuation} \
                 ORDER BY frequency DESC, value ASC NULLS LAST LIMIT {}",
                where_sql(&clauses),
                limit + 1
            ),
            params,
        ))
    }

    /// The cursor after `position` in `field`'s values.
    pub(super) fn after_facet(
        &self,
        tenant: &str,
        field: VerifyFacetField,
        search: Option<&str>,
        limit: u32,
        position: VerifyFacetPosition,
    ) -> String {
        encode_cursor(&FacetCursor {
            t: tenant.to_owned(),
            ctx: self.facet_context(tenant, field, search, limit),
            field: field.as_str().to_owned(),
            last_count: position.count,
            last_value: position.value,
        })
    }

    /// The position `raw` continues after, when it was issued for this
    /// tenant, field, population, search and page size.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for a malformed or foreign cursor.
    pub(super) fn facet_position(
        &self,
        tenant: &str,
        field: VerifyFacetField,
        search: Option<&str>,
        limit: u32,
        raw: &str,
    ) -> Result<VerifyFacetPosition, WyrdError> {
        let cursor: FacetCursor = decode_cursor(raw, "cursors")?;
        let own = cursor.t == tenant
            && cursor.field == field.as_str()
            && cursor.ctx == self.facet_context(tenant, field, search, limit)
            && (cursor.last_value.is_some() || field == VerifyFacetField::Verdict);
        if !own {
            return Err(foreign_cursor("cursors"));
        }
        Ok(VerifyFacetPosition {
            count: cursor.last_count,
            value: cursor.last_value,
        })
    }

    /// One named input declaration of a direct or submitted execution. Group,
    /// schedule and pull-request records hold internal selectors instead, so
    /// they match no row. An undeclared slot is SQL null; a recorded JSON null
    /// is the text `null`. It reads the store's published `lifecycles` when it
    /// has them.
    #[must_use]
    pub fn input_slot(execution_id: ExecutionId, slot: &SlotName, lifecycles: bool) -> Statement {
        let inputs = execution_inputs(lifecycles);
        Statement::new(
            format!(
                "SELECT subject_kind, subject_name, subject_version, subject_card_uid, \
                   to_json(variant_get(inputs, $2)) AS slot_value \
                 FROM {inputs} i \
                 WHERE execution_id = $1 AND origin IN ('direct', 'submitted')"
            ),
            vec![
                QueryParam::String(execution_id.to_string()),
                QueryParam::String(slot.as_str().to_owned()),
            ],
        )
    }

    /// The members a group execution recorded for `slot` at ordinals
    /// `offset..offset + limit`, each with the exact result it pinned.
    ///
    /// The recorded parent and `total` appear on every row; a page with no
    /// members is one row with a null `ordinal`. `total` is null when the slot
    /// is missing or is not a list. Members never use current result selection,
    /// but a store with published `lifecycles` holds each execution's selected
    /// result alone.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when `limit` is outside
    /// `1..=GROUP_MEMBERS_MAX` or the range overflows.
    pub fn group_members(
        execution_id: ExecutionId,
        slot: &SlotName,
        offset: u32,
        limit: u32,
        lifecycles: bool,
    ) -> Result<Statement, WyrdError> {
        if !(1..=GROUP_MEMBERS_MAX).contains(&limit) {
            return Err(WyrdError::Validation {
                message: format!("`limit` must be between 1 and {GROUP_MEMBERS_MAX}"),
                details: serde_json::json!({ "field": "limit" }),
            });
        }
        let end = offset
            .checked_add(limit)
            .ok_or_else(|| WyrdError::Validation {
                message: "`offset` + `limit` overflows supported bounds".to_owned(),
                details: serde_json::json!({ "field": "offset" }),
            })?;
        let inputs = execution_inputs(lifecycles);
        let results = execution_results(lifecycles);
        // The casts type `range`, whose return type is unresolved over bare
        // placeholders at planning time.
        Ok(Statement::new(
            format!(
                "WITH parent AS (\
                   SELECT subject_kind, subject_name, subject_version, subject_card_uid, \
                     variant_get(inputs, 'slots', $2, 'executions') AS members \
                   FROM {inputs} i \
                   WHERE execution_id = $1 AND origin = 'group'\
                 ) \
                 SELECT page.subject_kind, page.subject_name, page.subject_version, \
                   page.subject_card_uid, page.total, page.ordinal, \
                   page.execution_id, page.result_id, \
                   CASE WHEN r.result_id IS NOT NULL THEN 'completed' END AS status, \
                   r.verdict \
                 FROM (\
                   SELECT p.subject_kind, p.subject_name, p.subject_version, \
                     p.subject_card_uid, variant_array_length(p.members) AS total, \
                     n.ordinal, \
                     CASE WHEN n.ordinal IS NOT NULL \
                       THEN variant_get_text(p.members, n.ordinal, 'execution_id') \
                     END AS execution_id, \
                     CASE WHEN n.ordinal IS NOT NULL \
                       THEN variant_get_text(p.members, n.ordinal, 'result_id') \
                     END AS result_id \
                   FROM parent p \
                   LEFT JOIN (\
                     SELECT unnest(range(CAST($3 AS BIGINT), CAST($4 AS BIGINT))) AS ordinal\
                   ) n ON n.ordinal < variant_array_length(p.members)\
                 ) page \
                 LEFT JOIN {results} r \
                   ON r.execution_id = page.execution_id \
                  AND r.result_id = page.result_id \
                 ORDER BY page.ordinal"
            ),
            vec![
                QueryParam::String(execution_id.to_string()),
                QueryParam::String(slot.as_str().to_owned()),
                QueryParam::Int(i64::from(offset)),
                QueryParam::Int(i64::from(end)),
            ],
        ))
    }

    /// The selected result of one execution, its binding and window, and the
    /// requirements it recorded; `requirements` is null when no output is
    /// retained. It reads the store's published `lifecycles` when it has them.
    #[must_use]
    pub fn drift_current(execution_id: ExecutionId, lifecycles: bool) -> Statement {
        let cte = ExecutionSelection::exact_executions("$1")
            .over_lifecycles(lifecycles)
            .cte_sql();
        let outputs = execution_outputs(lifecycles);
        let mut output = output_of("e", lifecycles);
        if lifecycles {
            // The join cannot narrow the outputs of a scoped reader, whose
            // key is masked; naming the execution does for every reader.
            output.push_str(" AND o.execution_id = $1");
        }
        Statement::new(
            format!(
                "{cte} SELECT e.result_id, e.binding_id, e.ended_at, e.window_start, \
                   e.window_end, e.subject_kind, e.subject_name, e.subject_version, \
                   e.subject_card_uid, to_json(o.output -> 'requirements') AS requirements \
                 FROM executions e \
                 LEFT JOIN {outputs} o ON {output}"
            ),
            vec![QueryParam::String(execution_id.to_string())],
        )
    }

    /// The latest selected results of `binding_id` strictly before
    /// `(ended_at, execution_id)`, oldest first. The history is chosen before
    /// outputs are joined, so an unretained output leaves its place in it with
    /// null `requirements`. It reads the store's published `lifecycles` when it
    /// has them.
    #[must_use]
    pub fn drift_predecessors(
        binding_id: &str,
        ended_at: DateTime<Utc>,
        execution_id: ExecutionId,
        lifecycles: bool,
    ) -> Statement {
        let cte = ExecutionSelection::binding_history("$1")
            .over_lifecycles(lifecycles)
            .cte_sql();
        let outputs = execution_outputs(lifecycles);
        let output = output_of("p", lifecycles);
        Statement::new(
            format!(
                "{cte} SELECT p.execution_id, p.ended_at, p.window_start, p.window_end, \
                   to_json(o.output -> 'requirements') AS requirements \
                 FROM (\
                   SELECT execution_id, result_id, ended_at, window_start, window_end \
                   FROM executions \
                   WHERE result_id IS NOT NULL \
                     AND (ended_at < $2::timestamptz \
                       OR (ended_at = $2::timestamptz AND execution_id < $3)) \
                   ORDER BY ended_at DESC, execution_id DESC \
                   LIMIT {DRIFT_HISTORY_LIMIT}\
                 ) p \
                 LEFT JOIN {outputs} o ON {output} \
                 ORDER BY p.ended_at, p.execution_id"
            ),
            vec![
                QueryParam::String(binding_id.to_owned()),
                ts_param(ended_at),
                QueryParam::String(execution_id.to_string()),
            ],
        )
    }

    /// The pull-request review that admitted one execution, which the store's
    /// published `lifecycles` name when it has them.
    #[must_use]
    pub fn review_association(execution_id: ExecutionId, lifecycles: bool) -> Statement {
        let admitted = if lifecycles {
            VERIFY_EXECUTIONS.to_owned()
        } else {
            execution_inputs(false)
        };
        Statement::new(
            format!(
                "SELECT i.subject_kind, i.subject_name, i.subject_version, i.subject_card_uid, \
                   p.repository_policy_ref['name'] AS repository, p.host, p.repository_id, \
                   p.generation, p.pr_number, p.head_sha \
                 FROM {admitted} i \
                 JOIN {VERIFY_PR_REVIEWS} p \
                   ON p.execution_id = i.execution_id \
                  AND p.verifier_card_uid = i.verifier_card_uid \
                 WHERE i.execution_id = $1 AND i.origin = 'pull_request'"
            ),
            vec![QueryParam::String(execution_id.to_string())],
        )
    }

    /// `$1` and `$2`, the binds every ranged statement starts with.
    fn range_params(&self) -> Vec<QueryParam> {
        vec![ts_param(self.from), ts_param(self.to)]
    }

    /// Bind `filters` and append the compiled predicate, as conjuncts over the
    /// `executions` relation.
    fn clauses(&self, filters: &VerifyFilter, params: &mut Vec<QueryParam>) -> Vec<String> {
        let mut clauses = Vec::new();
        for (column, values) in [
            ("status", &filters.statuses),
            ("verifier_card_uid", &filters.verifier_card_uids),
            ("repository", &filters.repositories),
            ("service_name", &filters.service_names),
            ("subject_name", &filters.subject_names),
            ("run_id", &filters.run_ids),
            ("group_id", &filters.group_ids),
            ("pull_request", &filters.pull_requests),
            ("subject_card_uid", &filters.subject_card_uids),
        ] {
            if !values.is_empty() {
                clauses.push(format!("{column} IN ({})", bind_in_list(params, values)));
            }
        }
        let (null, verdicts): (Vec<String>, Vec<String>) = filters
            .verdicts
            .iter()
            .cloned()
            .partition(|verdict| verdict == NULL_VERDICT);
        if !verdicts.is_empty() {
            let list = bind_in_list(params, &verdicts);
            clauses.push(if null.is_empty() {
                format!("verdict IN ({list})")
            } else {
                format!("(verdict IS NULL OR verdict IN ({list}))")
            });
        } else if !null.is_empty() {
            clauses.push("verdict IS NULL".to_owned());
        }
        if let Some(execution_id) = &filters.execution_id {
            let id = bind_str(params, execution_id.as_str());
            clauses.push(format!("execution_id = {id}"));
        }
        if !self.predicate.sql.is_empty() {
            clauses.push(format!("({})", self.predicate.sql));
        }
        clauses
    }

    /// Whether a statement reads a pull-request review column, and so needs
    /// the review join.
    fn needs_reviews(
        &self,
        filters: &VerifyFilter,
        group_by: Option<VerifyGroupBy>,
        facet: Option<VerifyFacetField>,
    ) -> bool {
        group_by == Some(VerifyGroupBy::PullRequest)
            || facet == Some(VerifyFacetField::PullRequest)
            || !filters.pull_requests.is_empty()
            || self
                .predicate
                .columns
                .iter()
                .any(|column| is_review_column(column))
    }

    /// The structured filters without `field`'s own selection.
    fn filters_without(&self, field: VerifyFacetField) -> VerifyFilter {
        let mut filters = self.filters.clone();
        match field {
            VerifyFacetField::Status => &mut filters.statuses,
            VerifyFacetField::Verdict => &mut filters.verdicts,
            VerifyFacetField::VerifierCardUid => &mut filters.verifier_card_uids,
            VerifyFacetField::Repository => &mut filters.repositories,
            VerifyFacetField::ServiceName => &mut filters.service_names,
            VerifyFacetField::SubjectName => &mut filters.subject_names,
            VerifyFacetField::RunId => &mut filters.run_ids,
            VerifyFacetField::GroupId => &mut filters.group_ids,
            VerifyFacetField::PullRequest => &mut filters.pull_requests,
        }
        .clear();
        filters
    }

    /// Fingerprint of the population and order a list cursor continues.
    fn page_context(&self, tenant: &str, page: &VerifyPage<'_>) -> String {
        fingerprint(&serde_json::json!({
            "tenant": tenant,
            "from": ts_param(self.from),
            "to": ts_param(self.to),
            "sort": page.sort,
            "direction": page.direction,
            "group_by": page.group_by,
            "filters": self.filters,
            "where": self.predicate.sql,
        }))
    }

    /// Fingerprint of the self-excluded population, search and page size a
    /// facet cursor continues.
    fn facet_context(
        &self,
        tenant: &str,
        field: VerifyFacetField,
        search: Option<&str>,
        limit: u32,
    ) -> String {
        fingerprint(&serde_json::json!({
            "tenant": tenant,
            "field": field,
            "from": ts_param(self.from),
            "to": ts_param(self.to),
            "filters": self.filters_without(field),
            "where": self.predicate.sql,
            "search": search.unwrap_or_default().trim(),
            "limit": limit,
            "order": "frequency desc, value asc nulls last",
        }))
    }
}

/// Build the exact list statement [`super::search::VerifySearch::search`]
/// submits for `request` as `tenant`.
///
/// # Errors
/// Returns validation errors for the range, filters or cursor, and
/// `WYRD_VALA_400_QUERY_INVALID_SQL` for an invalid predicate.
pub fn build_verify_page_sql(
    tenant: &str,
    request: &VerifySearchRequest,
) -> Result<VerifyPageSql, WyrdError> {
    let page = VerifyPage::new(request)?;
    VerifySql::new(request.from, request.to, &request.filters)?.page(tenant, &page)
}

/// Build the SQL and binds of the summary timeline.
///
/// # Errors
/// Returns every error of [`VerifySql::new`].
pub fn build_summary_timeline_sql(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    filters: &VerifyFilter,
) -> Result<(String, Vec<QueryParam>), WyrdError> {
    let Statement { sql, params } = VerifySql::new(from, to, filters)?.timeline();
    Ok((sql, params))
}

/// Build the SQL and binds of the ranked Verifier summary.
///
/// # Errors
/// Returns every error of [`VerifySql::new`].
pub fn build_summary_verifiers_sql(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    filters: &VerifyFilter,
) -> Result<(String, Vec<QueryParam>), WyrdError> {
    let Statement { sql, params } = VerifySql::new(from, to, filters)?.top_verifiers();
    Ok((sql, params))
}

/// Build the SQL and binds of one facet page continuing after `after`.
///
/// # Errors
/// Returns every error of [`VerifySql::new`] and [`VerifySql::facet`].
pub fn build_facet_sql(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    filters: &VerifyFilter,
    field: VerifyFacetField,
    search: Option<&str>,
    limit: u32,
    after: Option<&VerifyFacetPosition>,
) -> Result<(String, Vec<QueryParam>), WyrdError> {
    let Statement { sql, params } =
        VerifySql::new(from, to, filters)?.facet(field, search, limit, after)?;
    Ok((sql, params))
}

/// The condition joining output `o` to the selected result of `execution`.
///
/// A store with published `lifecycles` shows at most the winner's output of an
/// execution, so its identity is enough there, and joining on that alone lets
/// the join narrow the read of outputs to the executions it holds.
fn output_of(execution: &str, lifecycles: bool) -> String {
    let same = format!("o.execution_id = {execution}.execution_id");
    if lifecycles {
        same
    } else {
        format!("{same} AND o.result_id = {execution}.result_id")
    }
}

/// ` WHERE` over the conjunction of `clauses`, or nothing when empty.
fn where_sql(clauses: &[String]) -> String {
    if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    }
}

/// The predicate selecting rows strictly after `cursor` in `page`'s order,
/// where nulls sort last in either direction.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when the cursor's sort value does not
/// parse as its column's type, or its group presence contradicts the page.
fn continuation(
    page: &VerifyPage<'_>,
    cursor: PageCursor,
    params: &mut Vec<QueryParam>,
) -> Result<String, WyrdError> {
    let sort = sort_column(page.sort);
    let after = match page.direction {
        VerifySortDirection::Asc => ">",
        VerifySortDirection::Desc => "<",
    };
    let id = bind_str(params, cursor.k2);
    let tail = match cursor.k1 {
        None => format!("({sort} IS NULL AND execution_id {after} {id})"),
        Some(value) => {
            let key = match page.sort {
                VerifySortField::RecordedAt
                | VerifySortField::EndedAt
                | VerifySortField::StartedAt => {
                    let at = DateTime::parse_from_rfc3339(&value)
                        .map_err(|_| foreign_cursor("cursor"))?
                        .with_timezone(&Utc);
                    format!("{}::timestamptz", bind_ts(params, at))
                }
                VerifySortField::DurationMs => {
                    let ms = value
                        .parse::<f64>()
                        .ok()
                        .filter(|ms| ms.is_finite())
                        .ok_or_else(|| foreign_cursor("cursor"))?;
                    bind_f64(params, ms)
                }
                VerifySortField::Status
                | VerifySortField::Verdict
                | VerifySortField::SubjectName
                | VerifySortField::ServiceName => bind_str(params, value),
            };
            format!(
                "({sort} IS NULL OR {sort} {after} {key} \
                   OR ({sort} = {key} AND execution_id {after} {id}))"
            )
        }
    };
    match (page.group_by.map(group_expression), cursor.grp) {
        (None, None) => Ok(tail),
        (Some(group), Some(value)) => {
            let value = bind_str(params, value);
            Ok(format!(
                "({group} > {value} OR ({group} = {value} AND {tail}))"
            ))
        }
        (None, Some(_)) | (Some(_), None) => Err(foreign_cursor("cursor")),
    }
}

/// The `executions` column `sort` orders by.
const fn sort_column(sort: VerifySortField) -> &'static str {
    match sort {
        VerifySortField::RecordedAt => "recorded_at",
        VerifySortField::EndedAt => "ended_at",
        VerifySortField::StartedAt => "started_at",
        VerifySortField::DurationMs => "duration_ms",
        VerifySortField::Status => "status",
        VerifySortField::Verdict => "verdict",
        VerifySortField::SubjectName => "subject_name",
        VerifySortField::ServiceName => "service_name",
    }
}

/// The non-null expression `group` arranges rows by; ungrouped rows share the
/// empty group.
const fn group_expression(group: VerifyGroupBy) -> &'static str {
    match group {
        VerifyGroupBy::RunId => "coalesce(run_id, '')",
        VerifyGroupBy::SubjectName => "coalesce(subject_name, '')",
        VerifyGroupBy::ServiceName => "coalesce(service_name, '')",
        VerifyGroupBy::GroupId => "coalesce(group_id, '')",
        VerifyGroupBy::PullRequest => "coalesce(pull_request, '')",
    }
}

/// Whether `column` exists only on the pull-request review join.
fn is_review_column(column: &str) -> bool {
    matches!(
        column,
        "pull_request" | "review_set" | "head" | "policy" | "pr_number"
    )
}

/// The columns a caller's `WHERE` expression may name, and their types.
fn predicate_schema() -> PredicateSchema {
    PredicateSchema::new([
        ("execution_id", ColumnKind::Text),
        ("recorded_at", ColumnKind::Timestamp),
        ("verifier_card_uid", ColumnKind::Text),
        ("binding_id", ColumnKind::Text),
        ("group_id", ColumnKind::Text),
        ("origin", ColumnKind::Text),
        ("run_id", ColumnKind::Text),
        ("subject_kind", ColumnKind::Text),
        ("subject_name", ColumnKind::Text),
        ("subject_version", ColumnKind::Text),
        ("subject_card_uid", ColumnKind::Text),
        ("workload_card_uid", ColumnKind::Text),
        ("repository", ColumnKind::Text),
        ("service_name", ColumnKind::Text),
        ("service_version", ColumnKind::Text),
        ("deployment_environment", ColumnKind::Text),
        ("result_id", ColumnKind::Text),
        ("verdict", ColumnKind::Text),
        ("started_at", ColumnKind::Timestamp),
        ("ended_at", ColumnKind::Timestamp),
        ("duration_ms", ColumnKind::Number),
        ("status", ColumnKind::Text),
        ("pull_request", ColumnKind::Text),
        ("review_set", ColumnKind::Text),
        ("head", ColumnKind::Text),
        ("policy", ColumnKind::Text),
        ("pr_number", ColumnKind::Number),
    ])
}

/// `text` with `LIKE` wildcards escaped, so a search matches it literally.
fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// A short stable digest of a cursor's `context`.
pub(super) fn fingerprint(context: &serde_json::Value) -> String {
    hex::encode(&Sha256::digest(context.to_string().as_bytes())[..12])
}

/// The refusal of a cursor in request field `field` that does not continue
/// this read.
pub(super) fn foreign_cursor(field: &str) -> WyrdError {
    WyrdError::Validation {
        message: "cursor is not a continuation of this read".to_owned(),
        details: serde_json::json!({ "field": field }),
    }
}

/// Encode `cursor` as opaque URL-safe text.
pub(super) fn encode_cursor<T: Serialize>(cursor: &T) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(cursor).unwrap_or_default())
}

/// Decode an opaque cursor from request field `field`; the caller checks what
/// it was issued for.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when `raw` is empty, oversized or
/// malformed.
pub(super) fn decode_cursor<T: DeserializeOwned>(raw: &str, field: &str) -> Result<T, WyrdError> {
    (!raw.is_empty() && raw.len() <= CURSOR_MAX_BYTES)
        .then(|| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(raw)
                .ok()
        })
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| foreign_cursor(field))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    /// The population of `filters` over one fixed hour.
    ///
    /// # Panics
    /// Panics when `filters` is refused.
    fn sql(filters: &VerifyFilter) -> VerifySql {
        let at = |hour| {
            Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
                .single()
                .expect("valid instant")
        };
        VerifySql::new(at(1), at(2), filters).expect("valid population")
    }

    /// Filters holding only the predicate `expression`.
    fn predicate(expression: &str) -> VerifyFilter {
        VerifyFilter {
            where_sql: Some(expression.to_owned()),
            ..VerifyFilter::default()
        }
    }

    /// Proves only a referenced review column adds the review join, never a
    /// literal that spells one.
    ///
    /// # Panics
    /// Panics when a literal adds the join or a column omits it.
    #[test]
    fn review_join_follows_referenced_columns() {
        for (expression, joined) in [
            ("status = 'head'", false),
            ("subject_name = 'policy pull_request'", false),
            ("head = 'abc'", true),
            ("pr_number > 3", true),
        ] {
            let statement = sql(&predicate(expression)).timeline();
            assert_eq!(
                statement.sql.contains(VERIFY_PR_REVIEWS),
                joined,
                "{expression}"
            );
        }
        let facet = sql(&VerifyFilter::default())
            .facet(VerifyFacetField::PullRequest, None, 10, None)
            .expect("facet");
        assert!(facet.sql.contains(VERIFY_PR_REVIEWS));
    }

    /// Proves a facet cursor survives a change to its own field's selection,
    /// and is refused for any other population, field, search, page size or
    /// tenant.
    ///
    /// # Panics
    /// Panics when an own cursor is refused or a foreign one accepted.
    #[test]
    fn facet_cursors_continue_only_their_own_population() {
        let field = VerifyFacetField::Verdict;
        let own = sql(&VerifyFilter::default());
        let position = VerifyFacetPosition {
            count: 4,
            value: None,
        };
        let cursor = own.after_facet("a", field, None, 10, position.clone());

        let reselected = sql(&VerifyFilter {
            verdicts: vec!["failed".to_owned()],
            ..VerifyFilter::default()
        });
        assert_eq!(
            reselected
                .facet_position("a", field, None, 10, &cursor)
                .expect("own population"),
            position
        );

        let filtered = sql(&predicate("status = 'completed'"));
        for (case, refused) in [
            filtered.facet_position("a", field, None, 10, &cursor),
            own.facet_position("b", field, None, 10, &cursor),
            own.facet_position("a", VerifyFacetField::Status, None, 10, &cursor),
            own.facet_position("a", field, Some("x"), 10, &cursor),
            own.facet_position("a", field, None, 11, &cursor),
            own.facet_position("a", field, None, 10, "not-a-cursor"),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(refused.is_err(), "case {case}");
        }
    }

    /// Proves the null verdict, which sorts last within its count, still
    /// follows a value of equal count and is never repeated after itself.
    ///
    /// # Panics
    /// Panics when a continuation would skip or repeat the null verdict.
    #[test]
    fn facet_continuation_orders_the_null_verdict_last() {
        let own = sql(&VerifyFilter::default());
        let after = |value: Option<&str>| {
            let position = VerifyFacetPosition {
                count: 4,
                value: value.map(str::to_owned),
            };
            own.facet(VerifyFacetField::Verdict, None, 10, Some(&position))
                .expect("facet")
                .sql
        };
        assert!(after(Some("passed")).contains("value > $4 OR value IS NULL"));
        assert!(after(None).contains("WHERE frequency < $3 ORDER BY"));
    }

    /// Proves the submitted page carries the lookahead and cursor while the
    /// workbench statement carries neither, and that a cursor is refused under
    /// another order.
    ///
    /// # Panics
    /// Panics when the page and workbench statements diverge otherwise.
    #[test]
    fn list_page_submits_lookahead_and_binds_its_cursor() {
        let own = sql(&VerifyFilter::default());
        let mut request = VerifySearchRequest {
            from: own.from,
            to: own.to,
            filters: VerifyFilter::default(),
            sort: Some(VerifySortField::EndedAt),
            direction: None,
            group_by: None,
            limit: None,
            cursor: None,
            include_labels: false,
        };
        let first = build_verify_page_sql("a", &request).expect("first page");
        assert_eq!(first.row_limit, VERIFY_PAGE_DEFAULT + 1);
        assert!(first.sql.ends_with("LIMIT 51"));

        request.cursor = Some(encode_cursor(&PageCursor {
            t: "a".to_owned(),
            ctx: own.page_context("a", &VerifyPage::new(&request).expect("valid page")),
            grp: None,
            k1: None,
            k2: "last".to_owned(),
        }));
        let next = build_verify_page_sql("a", &request).expect("next page");
        assert!(next.sql.contains("ended_at IS NULL AND execution_id < $3"));
        assert_eq!(next.executed_sql, first.executed_sql);
        assert_eq!(next.executed_params, first.executed_params);

        assert!(build_verify_page_sql("b", &request).is_err());
        request.direction = Some(VerifySortDirection::Asc);
        assert!(build_verify_page_sql("a", &request).is_err());

        for bad_limit in [0, VERIFY_PAGE_MAX + 1] {
            let mut bad = request.clone();
            bad.cursor = None;
            bad.limit = Some(bad_limit);
            assert!(
                VerifyPage::new(&bad).is_err(),
                "limit {bad_limit} must be rejected"
            );
        }
    }
}
