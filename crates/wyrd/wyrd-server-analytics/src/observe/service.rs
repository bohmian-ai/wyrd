//! Authorized Bifrost execution and typed projections for Observe, Trace
//! detail, and Home Services.
//!
//! Every read checks its whole request before its first statement, and every
//! projection is checked: a malformed row fails the read instead of
//! disappearing from it.

use std::collections::{BTreeMap, BTreeSet};

use arrow::array::AsArray as _;
use arrow::datatypes::Int64Type;
use arrow::error::ArrowError;
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, Utc};
use datafusion::parquet::variant::{Variant, VariantArray};
use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;
use wyrd_queue::variant::mask_placeholders;
use wyrd_server_auth::Caller;
use wyrd_spec::error::WyrdError;
use wyrd_spec::observe::{
    HOME_SERVICES_MAX, HomeServiceSummary, HomeServiceTrend, HomeServicesRequest,
    HomeServicesResponse, OBSERVE_PAGE_DEFAULT, OBSERVE_PAGE_MAX, ObserveAttributeKey,
    ObserveAttributeKeysRequest, ObserveAttributeKeysResponse, ObserveFacetSection,
    ObserveFacetValue, ObserveFacetValuesRequest, ObserveFacetValuesResponse, ObserveFilter,
    ObserveLogDetailRequest, ObserveLogDetailResponse, ObserveLogRow, ObserveLogTimelineBucket,
    ObserveLogsSearchRequest, ObserveLogsSearchResponse, ObserveLogsTimelineRequest,
    ObserveLogsTimelineResponse, ObserveMetricAggregation, ObserveMetricGroupKeysRequest,
    ObserveMetricGroupKeysResponse, ObserveMetricIdentity, ObserveMetricNameEntry,
    ObserveMetricNamesRequest, ObserveMetricNamesResponse, ObserveMetricPointRow,
    ObserveMetricPointsRequest, ObserveMetricPointsResponse, ObserveMetricSeries,
    ObserveMetricSeriesPoint, ObserveMetricSeriesRequest, ObserveMetricSeriesResponse,
    ObserveOverviewCountBucket, ObserveOverviewErrorRateBucket, ObserveOverviewLatencyBucket,
    ObserveOverviewSectionKind, ObserveOverviewSectionRequest, ObserveOverviewSectionResponse,
    ObserveOverviewSelectorsRequest, ObserveOverviewSelectorsResponse, ObserveSignalKind,
    ObserveSortDirection, ObserveSpanRow, ObserveSpansSearchRequest, ObserveSpansSearchResponse,
    ObserveTraceRow, ObserveTraceSortField, ObserveTraceSummaryBucket, ObserveTracesSearchRequest,
    ObserveTracesSearchResponse, ObserveTracesSummaryRequest, ObserveTracesSummaryResponse,
    TRACE_DETAIL_PAGE_MAX, TraceSpanDetailResponse, TraceSpanSummary, TraceSpansPageRequest,
    TraceSpansPageResponse,
};
use wyrd_spec::vala::api::QueryParam;

use super::sql::{
    FAILURE_ROWS, GROUP_ROWS, GroupKey, GroupTuple, MetricTarget, ObserveCursor, ObserveSql,
    OverviewSelector, SELECTOR_ROWS, TraceSql, facet_sql_expr, invalid, temporality_label,
    validate_hex_id,
};
use crate::query::collect::BoundedQuery;
use crate::query::floor::{
    BucketInterval, MAX_SYNC_RESULT_ROWS, resolve_bucket_interval, result_too_large,
};
use crate::query::{
    RowMap, Statement, opt_bool, opt_f64, opt_f64_list, opt_i64, opt_json_value, opt_str,
    opt_str_list, opt_ts, opt_u64, opt_u64_list, projection_error, req_bool, req_i64, req_str,
    req_ts, req_u64,
};
use crate::state::AnalyticsState;

/// Row ceiling of one bucketed aggregate; exceeding it fails the read.
const AGGREGATE_ROWS: u32 = 50_000;

/// Distinct facet fields one request may count.
const FACET_FIELDS_MAX: usize = 9;

/// Largest facet page.
const FACET_PAGE_MAX: u32 = 100;

/// Distinct attribute keys one discovery may hold before it fails.
const DISCOVERED_KEYS_MAX: usize = 4_096;

/// Largest number of groups plotted in full.
const GROUPS_FULL: usize = 20;

/// Groups plotted when more than [`GROUPS_FULL`] exist.
const GROUPS_TRUNCATED: usize = 10;

/// Plotted value per group and bucket start; `None` is a bucket without one.
type MetricBuckets = BTreeMap<GroupTuple, BTreeMap<DateTime<Utc>, Option<f64>>>;

/// The sort position of a page's last row: its primary key, its identity, and
/// its span identity when the first is its trace's.
type Position = (i64, String, Option<String>);

/// Structured owner for all typed Observe, Trace detail, and Home Services
/// reads on behalf of one authenticated caller.
pub struct ObserveService<'a> {
    /// Server state whose query service runs every statement.
    state: &'a AnalyticsState,
    /// Caller whose tenant and grants every statement runs under.
    caller: &'a Caller,
}

impl<'a> ObserveService<'a> {
    /// Construct an Observe service bound to `state` and `caller`.
    #[must_use]
    pub const fn new(state: &'a AnalyticsState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// The caller under a fresh request identity, which each statement needs.
    fn query_caller(&self) -> Caller {
        let mut caller = self.caller.clone();
        caller.request_id = wyrd_spec::request_id::RequestId::now_v7();
        caller
    }

    /// Run `statement` as the caller and return its at most `rows` rows.
    ///
    /// # Errors
    /// Returns authorization and Bifrost query errors, and a result-ceiling
    /// error when more rows exist.
    async fn rows(&self, statement: Statement, rows: u32) -> Result<Vec<RowMap>, WyrdError> {
        BoundedQuery::new(self.state.clone())
            .run_keyed(
                self.query_caller(),
                statement.sql,
                statement.params,
                usize::try_from(rows).unwrap_or(usize::MAX),
                None,
                &CancellationToken::new(),
            )
            .await
    }

    /// Run an aggregate `statement` that yields exactly one row.
    ///
    /// # Errors
    /// Returns every error of [`Self::rows`], and [`WyrdError::Internal`] when
    /// the row is missing.
    async fn row(&self, statement: Statement) -> Result<RowMap, WyrdError> {
        self.rows(statement, 1)
            .await?
            .pop()
            .ok_or_else(|| WyrdError::Internal {
                message: "an aggregate returned no row".to_owned(),
                details: serde_json::json!({}),
            })
    }

    /// Run a `statement` reading one row past `limit` and drop that row,
    /// returning whether it existed.
    ///
    /// # Errors
    /// Returns every error of [`Self::rows`].
    async fn page(
        &self,
        statement: Statement,
        limit: u32,
    ) -> Result<(Vec<RowMap>, bool), WyrdError> {
        let mut rows = self.rows(statement, limit + 1).await?;
        let shown = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = rows.len() > shown;
        rows.truncate(shown);
        Ok((rows, more))
    }

    /// Decode the caller's `cursor` for the read identified by `ctx`.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when it was issued for another read.
    fn position(
        &self,
        cursor: Option<&String>,
        ctx: &str,
    ) -> Result<Option<ObserveCursor>, WyrdError> {
        cursor
            .map(|raw| ObserveCursor::decode(raw, &self.caller.data_tenant_id.to_string(), ctx))
            .transpose()
    }

    /// The cursor continuing the read identified by `ctx` after `last`, when
    /// `more` rows exist.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when `last` has no position or the
    /// cursor does not serialize.
    fn next(
        &self,
        ctx: String,
        more: bool,
        last: Option<Result<Position, WyrdError>>,
    ) -> Result<Option<String>, WyrdError> {
        last.filter(|_| more)
            .map(|last| {
                let (k1, k2, k3) = last?;
                ObserveCursor {
                    t: self.caller.data_tenant_id.to_string(),
                    ctx,
                    k1,
                    k2,
                    k3,
                }
                .encode()
            })
            .transpose()
    }

    /// Compute one independent Overview section in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, authorization, Bifrost query, or projection errors.
    pub async fn overview_section(
        &self,
        request: ObserveOverviewSectionRequest,
    ) -> Result<ObserveOverviewSectionResponse, WyrdError> {
        let signal = match request.section {
            ObserveOverviewSectionKind::LogTotals => ObserveSignalKind::Logs,
            _ => ObserveSignalKind::Spans,
        };
        let sql = ObserveSql::new(signal, request.from, request.to, &request.filters)?;
        let bucket = resolve_bucket_interval(request.from, request.to);
        let interval = bucket.sql_interval.to_owned();
        let interval_ms = bucket.width_ms;
        Ok(match request.section {
            ObserveOverviewSectionKind::Requests => ObserveOverviewSectionResponse::Requests {
                interval,
                interval_ms,
                buckets: self
                    .operation_counts(&sql, bucket, request.from, request.to)
                    .await?,
            },
            ObserveOverviewSectionKind::ErrorRate => ObserveOverviewSectionResponse::ErrorRate {
                interval,
                interval_ms,
                buckets: self
                    .operation_counts(&sql, bucket, request.from, request.to)
                    .await?
                    .into_iter()
                    .map(|bucket| ObserveOverviewErrorRateBucket {
                        bucket_start: bucket.bucket_start,
                        count: bucket.count,
                        errors: bucket.errors,
                        error_rate: percent(bucket.errors, bucket.count),
                    })
                    .collect(),
            },
            ObserveOverviewSectionKind::Latency => {
                let starts = bucket.starts(request.from, request.to)?;
                let rows = self
                    .rows(sql.operation_latency(bucket.sql_interval), AGGREGATE_ROWS)
                    .await?;
                let mut measured = by_bucket(&rows, percentiles)?;
                ObserveOverviewSectionResponse::Latency {
                    interval,
                    interval_ms,
                    buckets: starts
                        .into_iter()
                        .map(|bucket_start| {
                            let [p50_ms, p95_ms, p99_ms] =
                                measured.remove(&bucket_start).unwrap_or_default();
                            ObserveOverviewLatencyBucket {
                                bucket_start,
                                p50_ms,
                                p95_ms,
                                p99_ms,
                            }
                        })
                        .collect(),
                }
            }
            ObserveOverviewSectionKind::TraceTotals => {
                let row = self.row(sql.span_totals()).await?;
                ObserveOverviewSectionResponse::TraceTotals {
                    traces: req_u64(&row, "traces")?,
                    spans: req_u64(&row, "spans")?,
                    errors: req_u64(&row, "errors")?,
                }
            }
            ObserveOverviewSectionKind::LogTotals => {
                let row = self.row(sql.log_totals()).await?;
                ObserveOverviewSectionResponse::LogTotals {
                    logs: req_u64(&row, "logs")?,
                    errors: req_u64(&row, "errors")?,
                }
            }
            ObserveOverviewSectionKind::ServiceCount => {
                let row = self.row(sql.service_count()).await?;
                ObserveOverviewSectionResponse::ServiceCount {
                    services: req_u64(&row, "services")?,
                }
            }
            ObserveOverviewSectionKind::Services => ObserveOverviewSectionResponse::Services {
                services: self.ranked_services(sql.ranked_services()).await?,
            },
            ObserveOverviewSectionKind::Failures => {
                let rows = self.rows(sql.failures(), FAILURE_ROWS).await?;
                ObserveOverviewSectionResponse::Failures {
                    failures: rows.iter().map(span_row).collect::<Result<_, _>>()?,
                }
            }
        })
    }

    /// Named operations and errors of every bucket, empty ones included.
    /// Requests and error rate share this one statement.
    ///
    /// # Errors
    /// Returns validation, authorization, Bifrost query, or projection errors.
    async fn operation_counts(
        &self,
        sql: &ObserveSql,
        bucket: BucketInterval,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<ObserveOverviewCountBucket>, WyrdError> {
        let starts = bucket.starts(from, to)?;
        let rows = self
            .rows(sql.operation_counts(bucket.sql_interval), AGGREGATE_ROWS)
            .await?;
        let mut counted = by_bucket(&rows, |row| {
            Ok((req_u64(row, "operations")?, req_u64(row, "errors")?))
        })?;
        Ok(starts
            .into_iter()
            .map(|bucket_start| {
                let (count, errors) = counted.remove(&bucket_start).unwrap_or_default();
                ObserveOverviewCountBucket {
                    bucket_start,
                    count,
                    errors,
                }
            })
            .collect())
    }

    /// Run the Services ranking Home and the Overview share.
    ///
    /// # Errors
    /// Returns authorization, Bifrost query, or projection errors.
    async fn ranked_services(
        &self,
        statement: Statement,
    ) -> Result<Vec<HomeServiceSummary>, WyrdError> {
        self.rows(
            statement,
            u32::try_from(HOME_SERVICES_MAX).unwrap_or(u32::MAX),
        )
        .await?
        .iter()
        .map(|row| {
            let operations = req_u64(row, "operations")?;
            let errors = req_u64(row, "errors")?;
            Ok(HomeServiceSummary {
                service_name: req_str(row, "service_name")?,
                operations,
                errors,
                error_percent: percent(errors, operations).ok_or_else(|| {
                    projection_error("operations", "positive u64", row.get("operations"))
                })?,
                p95_ms: opt_f64(row, "p95_ms")?,
                service_card_uid: None,
            })
        })
        .collect()
    }

    /// Fetch both Overview selector lists as two concurrent Bifrost statements.
    ///
    /// # Errors
    /// Returns validation, authorization, Bifrost query, or projection errors.
    pub async fn overview_selectors(
        &self,
        request: ObserveOverviewSelectorsRequest,
    ) -> Result<ObserveOverviewSelectorsResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Spans,
            request.from,
            request.to,
            &ObserveFilter::default(),
        )?;
        let (services, environments) = tokio::try_join!(
            self.rows(sql.selector(OverviewSelector::Service), SELECTOR_ROWS),
            self.rows(sql.selector(OverviewSelector::Environment), SELECTOR_ROWS),
        )?;
        let selected = |rows: &[RowMap]| {
            rows.iter()
                .map(|row| req_str(row, "selected"))
                .collect::<Result<_, _>>()
        };
        Ok(ObserveOverviewSelectorsResponse {
            services: selected(&services)?,
            environments: selected(&environments)?,
        })
    }

    /// Page matching logs by `(time, row identity)` in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn search_logs(
        &self,
        request: ObserveLogsSearchRequest,
    ) -> Result<ObserveLogsSearchResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Logs,
            request.from,
            request.to,
            &request.filters,
        )?;
        let limit = page_limit(request.limit);
        let direction = request.direction.unwrap_or(ObserveSortDirection::Desc);
        let ctx = sql.context("logs", direction)?;
        let after = self.position(request.cursor.as_ref(), &ctx)?;
        let (rows, more) = self
            .page(sql.logs(direction, after.as_ref(), limit + 1)?, limit)
            .await?;
        let items = rows.iter().map(log_row).collect::<Result<Vec<_>, _>>()?;
        let last = items
            .last()
            .map(|log| Ok((nanos(log.timestamp)?, log.row_id.clone(), None)));
        let next_cursor = self.next(ctx, more, last)?;
        let shown = sql.logs(direction, None, limit)?;
        Ok(ObserveLogsSearchResponse {
            items,
            next_cursor,
            executed_sql: Some(shown.sql),
            executed_params: shown.params,
        })
    }

    /// Count matching logs per bucket and severity in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn logs_timeline(
        &self,
        request: ObserveLogsTimelineRequest,
    ) -> Result<ObserveLogsTimelineResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Logs,
            request.from,
            request.to,
            &request.filters,
        )?;
        let bucket = resolve_bucket_interval(request.from, request.to);
        let starts = bucket.starts(request.from, request.to)?;
        let rows = self
            .rows(sql.logs_timeline(bucket.sql_interval), AGGREGATE_ROWS)
            .await?;
        let mut counted = BTreeMap::<_, BTreeMap<String, u64>>::new();
        for row in &rows {
            counted
                .entry(req_ts(row, "at")?)
                .or_default()
                .insert(req_str(row, "severity")?, req_u64(row, "records")?);
        }
        let buckets = starts
            .into_iter()
            .map(|bucket_start| {
                let by_severity = counted.remove(&bucket_start).unwrap_or_default();
                ObserveLogTimelineBucket {
                    bucket_start,
                    total: by_severity.values().sum(),
                    by_severity,
                }
            })
            .collect::<Vec<_>>();
        Ok(ObserveLogsTimelineResponse {
            interval: bucket.sql_interval.to_owned(),
            interval_ms: bucket.width_ms,
            total: buckets.iter().map(|bucket| bucket.total).sum(),
            buckets,
        })
    }

    /// Fetch the one log recorded at an exact time as an exact row, in one
    /// Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, not-found, authorization, Bifrost query, or
    /// projection errors.
    pub async fn log_detail(
        &self,
        request: ObserveLogDetailRequest,
    ) -> Result<ObserveLogDetailResponse, WyrdError> {
        let row_id = validate_hex_id("row_id", &request.row_id, 16)?;
        let row = self
            .rows(ObserveSql::log(request.timestamp, &row_id), 1)
            .await?
            .pop()
            .ok_or_else(|| WyrdError::NotFound {
                message: "log record not found".to_owned(),
                details: serde_json::json!({}),
            })?;
        Ok(ObserveLogDetailResponse {
            row: log_row(&row)?,
            attributes: opt_json_value(&row, "attributes_json")?,
            resource_attributes: opt_json_value(&row, "resource_attributes_json")?,
            scope_name: opt_str(&row, "scope_name")?,
            run_id: opt_str(&row, "run_id")?,
            subject_card_uid: opt_str(&row, "subject_card_uid")?,
        })
    }

    /// Page whole traces with a matching span by start or duration, spans
    /// outside the range included, in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn search_traces(
        &self,
        request: ObserveTracesSearchRequest,
    ) -> Result<ObserveTracesSearchResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Traces,
            request.from,
            request.to,
            &request.filters,
        )?;
        let limit = page_limit(request.limit);
        let sort = request.sort.unwrap_or(ObserveTraceSortField::StartTime);
        let direction = request.direction.unwrap_or(ObserveSortDirection::Desc);
        let ctx = sql.context("traces", (sort, direction))?;
        let after = self.position(request.cursor.as_ref(), &ctx)?;
        let (rows, more) = self
            .page(
                sql.traces(sort, direction, after.as_ref(), limit + 1)?,
                limit,
            )
            .await?;
        let items = rows.iter().map(trace_row).collect::<Result<Vec<_>, _>>()?;
        let last = items.last().map(|trace| {
            let key = match sort {
                ObserveTraceSortField::StartTime => nanos(trace.start_time)?,
                ObserveTraceSortField::Duration => trace.duration_nano,
            };
            Ok((key, trace.trace_id.clone(), None))
        });
        let next_cursor = self.next(ctx, more, last)?;
        let shown = sql.traces(sort, direction, None, limit)?;
        Ok(ObserveTracesSearchResponse {
            items,
            next_cursor,
            executed_sql: Some(shown.sql),
            executed_params: shown.params,
        })
    }

    /// Page matching spans by start or duration in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn search_spans(
        &self,
        request: ObserveSpansSearchRequest,
    ) -> Result<ObserveSpansSearchResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Spans,
            request.from,
            request.to,
            &request.filters,
        )?;
        let limit = page_limit(request.limit);
        let sort = request.sort.unwrap_or(ObserveTraceSortField::StartTime);
        let direction = request.direction.unwrap_or(ObserveSortDirection::Desc);
        let ctx = sql.context("spans", (sort, direction))?;
        let after = self.position(request.cursor.as_ref(), &ctx)?;
        let (rows, more) = self
            .page(
                sql.spans(sort, direction, after.as_ref(), limit + 1)?,
                limit,
            )
            .await?;
        let items = rows.iter().map(span_row).collect::<Result<Vec<_>, _>>()?;
        let last = items.last().map(|span| {
            let key = match sort {
                ObserveTraceSortField::StartTime => nanos(span.start_time)?,
                ObserveTraceSortField::Duration => span.duration_nano,
            };
            Ok((key, span.trace_id.clone(), Some(span.span_id.clone())))
        });
        let next_cursor = self.next(ctx, more, last)?;
        let shown = sql.spans(sort, direction, None, limit)?;
        Ok(ObserveSpansSearchResponse {
            items,
            next_cursor,
            executed_sql: Some(shown.sql),
            executed_params: shown.params,
        })
    }

    /// Summarize matching spans and their whole traces' durations as three
    /// concurrent Bifrost statements: span buckets, totals and durations.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn traces_summary(
        &self,
        request: ObserveTracesSummaryRequest,
    ) -> Result<ObserveTracesSummaryResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Traces,
            request.from,
            request.to,
            &request.filters,
        )?;
        let bucket = resolve_bucket_interval(request.from, request.to);
        let starts = bucket.starts(request.from, request.to)?;
        let (spans, totals, durations) = tokio::try_join!(
            self.rows(sql.span_buckets(bucket.sql_interval), AGGREGATE_ROWS),
            self.row(sql.span_totals()),
            self.rows(sql.trace_durations(bucket.sql_interval), AGGREGATE_ROWS),
        )?;
        let mut counted = by_bucket(&spans, |row| {
            Ok((req_u64(row, "spans")?, req_u64(row, "errors")?))
        })?;
        let mut overall = [None; 3];
        let mut measured = BTreeMap::new();
        for row in &durations {
            let values = percentiles(row)?;
            match opt_ts(row, "at")? {
                Some(at) => {
                    measured.insert(at, values);
                }
                None => overall = values,
            }
        }
        let matching_spans = req_u64(&totals, "spans")?;
        let minutes = (request.to - request.from).as_seconds_f64() / 60.0;
        let [p50_ms, p95_ms, p99_ms] = overall;
        Ok(ObserveTracesSummaryResponse {
            interval: bucket.sql_interval.to_owned(),
            interval_ms: bucket.width_ms,
            matching_spans,
            matching_traces: req_u64(&totals, "traces")?,
            error_spans: req_u64(&totals, "errors")?,
            spans_per_minute: matching_spans as f64 / minutes,
            p50_ms,
            p95_ms,
            p99_ms,
            buckets: starts
                .into_iter()
                .map(|bucket_start| {
                    let (span_count, error_count) =
                        counted.remove(&bucket_start).unwrap_or_default();
                    let [p50_ms, p95_ms, p99_ms] =
                        measured.remove(&bucket_start).unwrap_or_default();
                    ObserveTraceSummaryBucket {
                        bucket_start,
                        span_count,
                        error_count,
                        p50_ms,
                        p95_ms,
                        p99_ms,
                    }
                })
                .collect(),
        })
    }

    /// Page the most frequent values of each requested field, one concurrent
    /// Bifrost statement per distinct field. Once the request is valid, a
    /// field that fails reports its own problem and leaves the others intact.
    ///
    /// # Errors
    /// Returns validation or predicate errors for any part of the request
    /// before any statement runs.
    pub async fn facet_values(
        &self,
        request: ObserveFacetValuesRequest,
    ) -> Result<ObserveFacetValuesResponse, WyrdError> {
        let sql = ObserveSql::new(request.signal, request.from, request.to, &request.filters)?;
        let limit = request.limit.unwrap_or(10);
        if !(1..=FACET_PAGE_MAX).contains(&limit) {
            return Err(invalid(
                "limit",
                format!("`limit` must be between 1 and {FACET_PAGE_MAX}"),
            ));
        }
        let mut fields = Vec::new();
        for field in &request.fields {
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        if fields.len() > FACET_FIELDS_MAX {
            return Err(invalid(
                "fields",
                format!("at most {FACET_FIELDS_MAX} distinct fields may be requested"),
            ));
        }
        if let Some(field) = request.cursors.keys().find(|field| !fields.contains(field)) {
            return Err(invalid(
                "cursors",
                format!("a cursor was given for `{field}`, which is not requested"),
            ));
        }
        let search = needle(request.search.as_ref());
        let planned = fields
            .into_iter()
            .map(|field| {
                let ctx = sql.facet_context(field, search, limit)?;
                let after = self.position(request.cursors.get(field), &ctx)?;
                let statement = sql.facet(field, search, after.as_ref(), limit + 1)?;
                Ok((field.clone(), ctx, statement))
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let facets = join_all(
            planned
                .into_iter()
                .map(|(field, ctx, statement)| async move {
                    match self.facet_page(ctx, statement, limit).await {
                        Ok((values, next_cursor)) => ObserveFacetSection {
                            field,
                            values,
                            next_cursor,
                            problem: None,
                        },
                        Err(error) => ObserveFacetSection {
                            field,
                            values: Vec::new(),
                            next_cursor: None,
                            problem: Some(error.problem()),
                        },
                    }
                }),
        )
        .await;
        Ok(ObserveFacetValuesResponse { facets })
    }

    /// Run one facet page and return its values and continuation.
    ///
    /// # Errors
    /// Returns authorization, Bifrost query, or projection errors.
    async fn facet_page(
        &self,
        ctx: String,
        statement: Statement,
        limit: u32,
    ) -> Result<(Vec<ObserveFacetValue>, Option<String>), WyrdError> {
        let (rows, more) = self.page(statement, limit).await?;
        let last = rows.last().map(|row| {
            Ok((
                req_i64(row, "frequency")?,
                req_str(row, "facet_value")?,
                None,
            ))
        });
        let values = rows
            .iter()
            .map(|row| {
                Ok(ObserveFacetValue {
                    value: req_str(row, "facet_value")?,
                    count: req_u64(row, "frequency")?,
                })
            })
            .collect::<Result<_, WyrdError>>()?;
        Ok((values, self.next(ctx, more, last)?))
    }

    /// Discover every attribute key in the range, with all the value types
    /// recorded under it, in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, authorization, or Bifrost query errors, and a
    /// result-ceiling error rather than a partial list when the range holds
    /// too many rows or keys.
    pub async fn attribute_keys(
        &self,
        request: ObserveAttributeKeysRequest,
    ) -> Result<ObserveAttributeKeysResponse, WyrdError> {
        let sql = ObserveSql::new(
            request.signal,
            request.from,
            request.to,
            &ObserveFilter::default(),
        )?;
        let observed = self
            .discover(&sql, &MetricTarget::Any, needle(request.search.as_ref()))
            .await?;
        Ok(ObserveAttributeKeysResponse {
            keys: observed
                .into_iter()
                .flat_map(|(column, keys)| {
                    keys.into_iter()
                        .map(move |(key, types)| ObserveAttributeKey {
                            key,
                            column: column.to_owned(),
                            value_types: types.into_iter().map(str::to_owned).collect(),
                        })
                })
                .take(discovery_limit(request.limit))
                .collect(),
        })
    }

    /// Fold every attribute object `sql` selects within `target` into its
    /// distinct keys containing `search`, without collecting the rows.
    ///
    /// # Errors
    /// Returns authorization or Bifrost query errors, a validation error when
    /// a name-only `target` is ambiguous, and a result-ceiling error when the
    /// population exceeds the discovery bounds.
    async fn discover(
        &self,
        sql: &ObserveSql,
        target: &MetricTarget,
        search: Option<&str>,
    ) -> Result<ObservedKeys, WyrdError> {
        let statement = sql.attributes(target);
        let mut discovery = AttributeDiscovery {
            columns: sql.attribute_columns(),
            search: search.map(str::to_lowercase),
            rows: 0,
            keys: BTreeMap::new(),
        };
        BoundedQuery::new(self.state.clone())
            .fold_batches(
                self.query_caller(),
                statement.sql,
                statement.params,
                None,
                &CancellationToken::new(),
                |batch| discovery.fold(batch),
            )
            .await?;
        Ok(discovery.keys)
    }

    /// Discover the metric identities in the range, each with its points, in
    /// one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn metric_names(
        &self,
        request: ObserveMetricNamesRequest,
    ) -> Result<ObserveMetricNamesResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Metrics,
            request.from,
            request.to,
            &request.filters,
        )?;
        let limit = request.limit.unwrap_or(100).clamp(1, 500);
        let rows = self
            .rows(
                sql.metric_names(needle(request.search.as_ref()), limit),
                limit,
            )
            .await?;
        Ok(ObserveMetricNamesResponse {
            items: rows
                .iter()
                .map(|row| {
                    Ok(ObserveMetricNameEntry {
                        metric_name: req_str(row, "metric_name")?,
                        metric_type: req_str(row, "metric_type")?,
                        unit: nonempty(row, "unit")?,
                        temporality: temporality(row, "aggregation_temporality")?,
                        is_monotonic: opt_bool(row, "is_monotonic")?,
                        point_count: req_u64(row, "point_count")?,
                    })
                })
                .collect::<Result<_, WyrdError>>()?,
        })
    }

    /// Page recorded metric points, latest first, in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors, and a validation error requiring `identity` when a
    /// name alone matches several.
    pub async fn metric_points(
        &self,
        request: ObserveMetricPointsRequest,
    ) -> Result<ObserveMetricPointsResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Metrics,
            request.from,
            request.to,
            &request.filters,
        )?;
        let target =
            MetricTarget::resolve(request.metric_name.as_deref(), request.identity.as_ref())?;
        let limit = page_limit(request.limit);
        let ctx = sql.context("metric_points", &target)?;
        let after = self.position(request.cursor.as_ref(), &ctx)?;
        let (rows, more) = self
            .page(
                sql.metric_points(&target, after.as_ref(), limit + 1)?,
                limit,
            )
            .await?;
        if let (MetricTarget::Named(_), Some(row)) = (&target, rows.first())
            && req_u64(row, "identity_count")? > 1
        {
            return Err(ambiguous());
        }
        let items = rows
            .iter()
            .map(metric_point_row)
            .collect::<Result<Vec<_>, _>>()?;
        let last = items
            .last()
            .map(|point| Ok((nanos(point.timestamp)?, point.row_id.clone(), None)));
        let next_cursor = self.next(ctx, more, last)?;
        let shown = sql.metric_points(&target, None, limit)?;
        Ok(ObserveMetricPointsResponse {
            items,
            next_cursor,
            executed_sql: Some(shown.sql),
            executed_params: shown.params,
        })
    }

    /// Plot one metric identity per bucket and group.
    ///
    /// An ungrouped plot costs one Bifrost statement, and a grouped one two:
    /// the group selection, which also resolves a name to its identity, then
    /// the plot. An ungrouped histogram requested by name alone also costs
    /// two, as only the first read reveals that it is one.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors; a validation error requiring `identity` when a name
    /// alone matches several, or when the metric does not support the
    /// aggregation; and an error when its histograms cannot be combined.
    pub async fn metric_series(
        &self,
        request: ObserveMetricSeriesRequest,
    ) -> Result<ObserveMetricSeriesResponse, WyrdError> {
        let target = MetricTarget::resolve(Some(&request.metric_name), request.identity.as_ref())?;
        let read = MetricRead {
            sql: ObserveSql::new(
                ObserveSignalKind::Metrics,
                request.from,
                request.to,
                &request.filters,
            )?,
            keys: GroupKey::parse_all(&request.group_by)?,
            aggregation: request.aggregation.unwrap_or(ObserveMetricAggregation::Avg),
            interval: resolve_bucket_interval(request.from, request.to),
        };
        let starts = read.interval.starts(request.from, request.to)?;
        if let MetricTarget::Exact(identity) = &target {
            check_aggregation(identity, read.aggregation)?;
        }
        let plot = if read.keys.is_empty() {
            self.plot_ungrouped(&read, target, &request.metric_name)
                .await?
        } else {
            self.plot_grouped(&read, target, &request.metric_name)
                .await?
        };
        let series = plot
            .groups
            .iter()
            .map(|group| {
                let points = plot.values.get(group);
                Ok(ObserveMetricSeries {
                    label: group_label(&read.keys, group)?,
                    group_values: read
                        .keys
                        .iter()
                        .zip(group)
                        .map(|(key, value)| Ok((key.name.clone(), key.value(value.as_deref())?)))
                        .collect::<Result<_, WyrdError>>()?,
                    points: starts
                        .iter()
                        .map(|start| ObserveMetricSeriesPoint {
                            bucket_start: *start,
                            value: points.and_then(|points| points.get(start).copied().flatten()),
                        })
                        .collect(),
                })
            })
            .collect::<Result<_, WyrdError>>()?;
        let identity = plot.identity.unwrap_or(ObserveMetricIdentity {
            metric_name: request.metric_name,
            metric_type: String::new(),
            unit: None,
            temporality: None,
            is_monotonic: None,
        });
        Ok(ObserveMetricSeriesResponse {
            metric_name: identity.metric_name,
            metric_type: identity.metric_type,
            unit: identity.unit,
            temporality: identity.temporality,
            is_monotonic: identity.is_monotonic,
            effective_aggregation: read.aggregation,
            interval: read.interval.sql_interval.to_owned(),
            interval_ms: read.interval.width_ms,
            truncated: plot.truncated,
            series,
            executed_sql: Some(plot.executed.sql),
            executed_params: plot.executed.params,
        })
    }

    /// Plot `target` as one series.
    ///
    /// # Errors
    /// Returns every error of [`Self::metric_series`].
    async fn plot_ungrouped(
        &self,
        read: &MetricRead,
        target: MetricTarget,
        name: &str,
    ) -> Result<MetricPlot, WyrdError> {
        let whole = vec![GroupTuple::new()];
        let identity = if let MetricTarget::Exact(identity) = target {
            identity
        } else {
            let statement = read.sql.metric_scalars(
                &target,
                &read.keys,
                &whole,
                read.aggregation,
                read.interval.sql_interval,
            );
            let rows = self.rows(statement.clone(), AGGREGATE_ROWS).await?;
            let Some(row) = rows.first() else {
                return Ok(MetricPlot::empty(None, statement));
            };
            let identity = population_identity(row, name)?;
            check_aggregation(&identity, read.aggregation)?;
            if identity.metric_type != "histogram" {
                return Ok(MetricPlot {
                    identity: Some(identity),
                    groups: whole,
                    values: scalar_buckets(&rows)?,
                    truncated: false,
                    executed: statement,
                });
            }
            identity
        };
        let (values, executed) = self.plot(read, &identity, &whole).await?;
        if values.is_empty() {
            return Ok(MetricPlot::empty(Some(identity), executed));
        }
        Ok(MetricPlot {
            identity: Some(identity),
            groups: whole,
            values,
            truncated: false,
            executed,
        })
    }

    /// Plot the most populated groups of `target`: every one of up to
    /// [`GROUPS_FULL`], else the first [`GROUPS_TRUNCATED`].
    ///
    /// # Errors
    /// Returns every error of [`Self::metric_series`].
    async fn plot_grouped(
        &self,
        read: &MetricRead,
        target: MetricTarget,
        name: &str,
    ) -> Result<MetricPlot, WyrdError> {
        let statement = read.sql.metric_groups(&target, &read.keys);
        let rows = self.rows(statement.clone(), GROUP_ROWS).await?;
        let requested = match target {
            MetricTarget::Exact(identity) => Some(identity),
            _ => None,
        };
        let Some(row) = rows.first() else {
            return Ok(MetricPlot::empty(requested, statement));
        };
        let identity = match requested {
            Some(identity) => identity,
            None => population_identity(row, name)?,
        };
        check_aggregation(&identity, read.aggregation)?;
        let mut groups = rows
            .iter()
            .map(group_tuple)
            .collect::<Result<Vec<_>, _>>()?;
        let truncated = groups.len() > GROUPS_FULL;
        if truncated {
            groups.truncate(GROUPS_TRUNCATED);
        }
        let (values, executed) = self.plot(read, &identity, &groups).await?;
        Ok(MetricPlot {
            identity: Some(identity),
            groups,
            values,
            truncated,
            executed,
        })
    }

    /// Plot one known `identity` in `groups` with one Bifrost statement:
    /// recorded histograms for a histogram, SQL aggregates for a number.
    ///
    /// # Errors
    /// Returns authorization, Bifrost query, or projection errors, and an
    /// error when histograms cannot be combined.
    async fn plot(
        &self,
        read: &MetricRead,
        identity: &ObserveMetricIdentity,
        groups: &[GroupTuple],
    ) -> Result<(MetricBuckets, Statement), WyrdError> {
        let target = MetricTarget::Exact(identity.clone());
        let interval = read.interval.sql_interval;
        if identity.metric_type == "histogram" {
            let statement = read
                .sql
                .metric_histograms(&target, &read.keys, groups, interval);
            let rows = self
                .rows(
                    statement.clone(),
                    u32::try_from(MAX_SYNC_RESULT_ROWS).unwrap_or(u32::MAX),
                )
                .await?;
            return Ok((
                compute_metric_buckets(&rows, read.aggregation, identity)?,
                statement,
            ));
        }
        let statement =
            read.sql
                .metric_scalars(&target, &read.keys, groups, read.aggregation, interval);
        let rows = self.rows(statement.clone(), AGGREGATE_ROWS).await?;
        Ok((scalar_buckets(&rows)?, statement))
    }

    /// Discover the keys one metric's points can be grouped by, in one
    /// Bifrost statement: the eligible columns, then every attribute key.
    ///
    /// # Errors
    /// Returns every error of [`Self::attribute_keys`], predicate errors, and
    /// a validation error requiring `identity` when a name alone matches
    /// several.
    pub async fn metric_group_keys(
        &self,
        request: ObserveMetricGroupKeysRequest,
    ) -> Result<ObserveMetricGroupKeysResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Metrics,
            request.from,
            request.to,
            &request.filters,
        )?;
        let target = MetricTarget::resolve(Some(&request.metric_name), request.identity.as_ref())?;
        let search = needle(request.search.as_ref());
        let observed = self.discover(&sql, &target, search).await?;
        let columns = ["service_name", "deployment_environment"]
            .into_iter()
            .filter(|column| search.is_none_or(|needle| column.contains(&needle.to_lowercase())))
            .map(str::to_owned);
        let attributes = observed
            .into_iter()
            .flat_map(|(column, keys)| keys.into_keys().map(move |key| format!("{column}.{key}")))
            .filter(|key| facet_sql_expr(ObserveSignalKind::Metrics, key).is_ok());
        Ok(ObserveMetricGroupKeysResponse {
            keys: columns
                .chain(attributes)
                .take(discovery_limit(request.limit))
                .collect(),
        })
    }

    /// Page one trace's spans in start order in one Bifrost statement, with
    /// the whole trace's bounds on every page. The highlight only marks spans
    /// `matched`; it never hides the others.
    ///
    /// # Errors
    /// Returns validation, predicate, authorization, Bifrost query, or
    /// projection errors.
    pub async fn trace_spans_page(
        &self,
        trace_id: &str,
        request: TraceSpansPageRequest,
    ) -> Result<TraceSpansPageResponse, WyrdError> {
        let sql = TraceSql::new(
            trace_id,
            request.highlight_from,
            request.highlight_to,
            &request.highlight_filters,
        )?;
        let limit = request
            .limit
            .unwrap_or(TRACE_DETAIL_PAGE_MAX)
            .clamp(1, TRACE_DETAIL_PAGE_MAX);
        let ctx = sql.context()?;
        let after = self.position(request.cursor.as_ref(), &ctx)?;
        let (rows, more) = self
            .page(sql.page(after.as_ref(), limit + 1)?, limit)
            .await?;
        let bounds = rows
            .first()
            .map(|row| Ok::<_, WyrdError>((req_ts(row, "trace_start")?, req_ts(row, "trace_end")?)))
            .transpose()?;
        let items = rows
            .iter()
            .map(trace_span_summary)
            .collect::<Result<Vec<_>, _>>()?;
        let last = items
            .last()
            .map(|span| Ok((nanos(span.start_time)?, span.span_id.clone(), None)));
        let next_cursor = self.next(ctx, more, last)?;
        let nano_text = |at: Option<DateTime<Utc>>| {
            at.map(|at| nanos(at).map(|nano| nano.to_string()))
                .transpose()
        };
        let (start, end) = bounds.unzip();
        Ok(TraceSpansPageResponse {
            trace_id: sql.trace_id,
            trace_start_time: start,
            trace_end_time: end,
            trace_start_time_unix_nano: nano_text(start)?,
            trace_end_time_unix_nano: nano_text(end)?,
            items,
            next_cursor,
        })
    }

    /// Fetch one span by its trace and span identity in one Bifrost statement.
    ///
    /// # Errors
    /// Returns validation, not-found, authorization, Bifrost query, or
    /// projection errors.
    pub async fn trace_span_detail(
        &self,
        trace_id: &str,
        span_id: &str,
    ) -> Result<TraceSpanDetailResponse, WyrdError> {
        let trace_id = validate_hex_id("trace_id", trace_id, 16)?;
        let span_id = validate_hex_id("span_id", span_id, 8)?;
        let row = self
            .rows(TraceSql::span(&trace_id, &span_id), 1)
            .await?
            .pop()
            .ok_or_else(|| WyrdError::NotFound {
                message: "span not found in trace".to_owned(),
                details: serde_json::json!({}),
            })?;
        Ok(TraceSpanDetailResponse {
            summary: trace_span_summary(&row)?,
            attributes: opt_json_value(&row, "attributes_json")?,
            resource_attributes: opt_json_value(&row, "resource_attributes_json")?,
            events: opt_json_value(&row, "events")?,
            links: opt_json_value(&row, "links")?,
            scope_name: opt_str(&row, "scope_name")?,
            run_id: opt_str(&row, "run_id")?,
            subject_card_uid: opt_str(&row, "subject_card_uid")?,
        })
    }

    /// Rank the observed Services, then count each one's operations per
    /// bucket: one Bifrost statement without Services, else two. A failed
    /// trend read or projection keeps the ranking and reports its problem.
    ///
    /// # Errors
    /// Returns validation errors, and authorization, Bifrost query, or
    /// projection errors of the ranking.
    pub async fn home_services(
        &self,
        request: HomeServicesRequest,
    ) -> Result<HomeServicesResponse, WyrdError> {
        let sql = ObserveSql::new(
            ObserveSignalKind::Spans,
            request.from,
            request.to,
            &ObserveFilter::default(),
        )?;
        let bucket = resolve_bucket_interval(request.from, request.to);
        let starts = bucket.starts(request.from, request.to)?;
        let ranking = sql.ranked_services();
        let services = self.ranked_services(ranking.clone()).await?;
        let mut response = HomeServicesResponse {
            interval: bucket.sql_interval.to_owned(),
            interval_ms: bucket.width_ms,
            services,
            bucket_starts: Vec::new(),
            trends: Vec::new(),
            trends_problem: None,
            executed_sql: Some(ranking.sql),
            executed_params: ranking.params,
        };
        if response.services.is_empty() {
            return Ok(response);
        }
        let names = response
            .services
            .iter()
            .map(|service| service.service_name.clone())
            .collect::<Vec<_>>();
        let statement = sql.service_trends(&names, bucket.sql_interval);
        match self.service_trends(statement, names, &starts).await {
            Ok(trends) => response.trends = trends,
            Err(error) => response.trends_problem = Some(error.problem()),
        }
        response.bucket_starts = starts;
        Ok(response)
    }

    /// Count the operations of each of `names` in every one of `starts`.
    ///
    /// # Errors
    /// Returns authorization, Bifrost query, or projection errors.
    async fn service_trends(
        &self,
        statement: Statement,
        names: Vec<String>,
        starts: &[DateTime<Utc>],
    ) -> Result<Vec<HomeServiceTrend>, WyrdError> {
        let mut counted = BTreeMap::new();
        for row in &self.rows(statement, AGGREGATE_ROWS).await? {
            counted.insert(
                (req_str(row, "service_name")?, req_ts(row, "at")?),
                req_u64(row, "operations")?,
            );
        }
        Ok(names
            .into_iter()
            .map(|service_name| HomeServiceTrend {
                counts: starts
                    .iter()
                    .map(|start| {
                        counted
                            .remove(&(service_name.clone(), *start))
                            .unwrap_or_default()
                    })
                    .collect(),
                service_name,
            })
            .collect())
    }
}

/// The checked parts of one metric plot every statement of it shares.
struct MetricRead {
    /// Range and filters.
    sql: ObserveSql,
    /// Grouping keys in request order; empty plots one series.
    keys: Vec<GroupKey>,
    /// Aggregation computed per bucket.
    aggregation: ObserveMetricAggregation,
    /// Bucket width.
    interval: BucketInterval,
}

/// One executed metric plot.
struct MetricPlot {
    /// Identity plotted; `None` when a name matched no point.
    identity: Option<ObserveMetricIdentity>,
    /// Plotted groups in display order.
    groups: Vec<GroupTuple>,
    /// Plotted values.
    values: MetricBuckets,
    /// Whether further groups exist.
    truncated: bool,
    /// Statement that produced the values, or that found no point.
    executed: Statement,
}

impl MetricPlot {
    /// A plot whose population has no point.
    const fn empty(identity: Option<ObserveMetricIdentity>, executed: Statement) -> Self {
        Self {
            identity,
            groups: Vec::new(),
            values: MetricBuckets::new(),
            truncated: false,
            executed,
        }
    }
}

/// Distinct attribute keys by column and name, with their value types.
type ObservedKeys = BTreeMap<&'static str, BTreeMap<String, BTreeSet<&'static str>>>;

/// Bounded fold of streamed attribute objects into their distinct keys.
///
/// It holds only keys, never values, and fails when either bound is crossed,
/// so a returned set always covers the whole population.
struct AttributeDiscovery {
    /// Variant columns to read.
    columns: &'static [&'static str],
    /// Lowercase text a key must contain.
    search: Option<String>,
    /// Rows folded so far.
    rows: usize,
    /// Keys seen so far.
    keys: ObservedKeys,
}

impl AttributeDiscovery {
    /// Fold one batch of attribute columns.
    ///
    /// # Errors
    /// Returns a result-ceiling error past either bound, a validation error
    /// when the batch reports several metric identities, and
    /// [`WyrdError::Internal`] when a column is not decodable Variant objects.
    fn fold(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        self.rows = self.rows.saturating_add(batch.num_rows());
        if self.rows > MAX_SYNC_RESULT_ROWS {
            return Err(result_too_large());
        }
        if batch.num_rows() > 0
            && let Some(count) = batch.column_by_name("identity_count")
        {
            let count = count
                .as_primitive_opt::<Int64Type>()
                .ok_or_else(|| projection_error("identity_count", "i64", None))?;
            if count.value(0) > 1 {
                return Err(ambiguous());
            }
        }
        for column in self.columns {
            let undecodable = |_: ArrowError| projection_error(column, "a Variant object", None);
            let storage = batch
                .column_by_name(column)
                .ok_or_else(|| projection_error(column, "a Variant object", None))?;
            let storage = mask_placeholders(storage.clone()).map_err(undecodable)?;
            let variants = VariantArray::try_new(&storage).map_err(undecodable)?;
            for row in (0..variants.len()).filter(|row| variants.is_valid(*row)) {
                let object = match variants.try_value(row).map_err(undecodable)? {
                    Variant::Null => continue,
                    Variant::Object(object) => object,
                    _ => return Err(projection_error(column, "a Variant object", None)),
                };
                for entry in object.iter_try() {
                    let (key, value) = entry.map_err(undecodable)?;
                    self.observe(column, key, &value)?;
                }
            }
        }
        Ok(())
    }

    /// Record `key` of `column` holding `value` when it matches the search.
    ///
    /// # Errors
    /// Returns a result-ceiling error when the key is one too many.
    fn observe(
        &mut self,
        column: &'static str,
        key: &str,
        value: &Variant<'_, '_>,
    ) -> Result<(), WyrdError> {
        if let Some(search) = &self.search
            && !key.to_lowercase().contains(search)
        {
            return Ok(());
        }
        let keys = self.keys.entry(column).or_default();
        if let Some(types) = keys.get_mut(key) {
            types.extend(value_type(value));
            return Ok(());
        }
        keys.insert(key.to_owned(), value_type(value).into_iter().collect());
        if self.keys.values().map(BTreeMap::len).sum::<usize>() > DISCOVERED_KEYS_MAX {
            return Err(result_too_large());
        }
        Ok(())
    }
}

/// The OTel type name of a recorded attribute value; null has none.
const fn value_type(value: &Variant<'_, '_>) -> Option<&'static str> {
    match value {
        Variant::Null => None,
        Variant::BooleanTrue | Variant::BooleanFalse => Some("bool"),
        Variant::Int8(_)
        | Variant::Int16(_)
        | Variant::Int32(_)
        | Variant::Int64(_)
        | Variant::Decimal4(_)
        | Variant::Decimal8(_)
        | Variant::Decimal16(_) => Some("int"),
        Variant::Float(_) | Variant::Double(_) => Some("double"),
        Variant::Binary(_) => Some("bytes"),
        Variant::List(_) => Some("array"),
        Variant::Object(_) => Some("object"),
        _ => Some("string"),
    }
}

/// The bounded page size of a list read.
fn page_limit(limit: Option<u32>) -> u32 {
    limit
        .unwrap_or(OBSERVE_PAGE_DEFAULT)
        .clamp(1, OBSERVE_PAGE_MAX)
}

/// The bounded number of keys a discovery read returns.
fn discovery_limit(limit: Option<u32>) -> usize {
    usize::try_from(limit.unwrap_or(50).clamp(1, 200)).unwrap_or(usize::MAX)
}

/// The trimmed search text, or `None` when blank.
fn needle(search: Option<&String>) -> Option<&str> {
    search
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
}

/// `part` as a percentage of `whole`, or `None` when `whole` is zero.
fn percent(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| 100.0 * part as f64 / whole as f64)
}

/// `at` as Unix nanoseconds.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when it does not fit 64 bits.
fn nanos(at: DateTime<Utc>) -> Result<i64, WyrdError> {
    at.timestamp_nanos_opt()
        .ok_or_else(|| projection_error("time_unix_nano", "64-bit nanoseconds", None))
}

/// `nano` nanoseconds as milliseconds.
fn millis(nano: i64) -> f64 {
    nano as f64 / 1_000_000.0
}

/// Read each of `rows` into its `at` bucket.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing bucket or a `read` failure.
fn by_bucket<T>(
    rows: &[RowMap],
    read: impl Fn(&RowMap) -> Result<T, WyrdError>,
) -> Result<BTreeMap<DateTime<Utc>, T>, WyrdError> {
    rows.iter()
        .map(|row| Ok((req_ts(row, "at")?, read(row)?)))
        .collect()
}

/// The p50, p95 and p99 milliseconds of `row`.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a malformed value.
fn percentiles(row: &RowMap) -> Result<[Option<f64>; 3], WyrdError> {
    Ok([
        opt_f64(row, "p50_ms")?,
        opt_f64(row, "p95_ms")?,
        opt_f64(row, "p99_ms")?,
    ])
}

/// An optional text column whose empty text means absent.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a value that is not text.
fn nonempty(row: &RowMap, column: &str) -> Result<Option<String>, WyrdError> {
    Ok(opt_str(row, column)?.filter(|text| !text.is_empty()))
}

/// A required 32-bit integer column.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or out-of-range value.
fn req_i32(row: &RowMap, column: &str) -> Result<i32, WyrdError> {
    i32::try_from(req_i64(row, column)?)
        .map_err(|_| projection_error(column, "i32", row.get(column)))
}

/// The wire temporality of a recorded code; null is none.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a code OTel does not define.
fn temporality(row: &RowMap, column: &str) -> Result<Option<String>, WyrdError> {
    opt_i64(row, column)?
        .map(|code| {
            temporality_label(code)
                .map(str::to_owned)
                .ok_or_else(|| projection_error(column, "an OTel temporality", row.get(column)))
        })
        .transpose()
}

/// Project one log summary.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or malformed column.
fn log_row(row: &RowMap) -> Result<ObserveLogRow, WyrdError> {
    let timestamp = req_ts(row, "time_unix_nano")?;
    Ok(ObserveLogRow {
        row_id: req_str(row, "row_hex")?,
        timestamp,
        time_unix_nano: nanos(timestamp)?.to_string(),
        severity_text: nonempty(row, "severity_text")?,
        severity_number: Some(req_i32(row, "severity_number")?),
        service_name: opt_str(row, "service_name")?,
        body: opt_str(row, "body_text")?,
        trace_id: opt_str(row, "trace_hex")?,
        span_id: opt_str(row, "span_hex")?,
    })
}

/// Project one whole-trace summary, its Services in name order.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or malformed column, or a
/// duration outside 64-bit nanoseconds.
fn trace_row(row: &RowMap) -> Result<ObserveTraceRow, WyrdError> {
    let start_time = req_ts(row, "started_at")?;
    let start = nanos(start_time)?;
    let duration_nano = nanos(req_ts(row, "ended_at")?)?
        .checked_sub(start)
        .ok_or_else(|| projection_error("ended_at", "a 64-bit duration", row.get("ended_at")))?;
    let mut services = opt_str_list(row, "services")?.unwrap_or_default();
    services.sort_unstable();
    Ok(ObserveTraceRow {
        trace_id: req_str(row, "trace_hex")?,
        start_time,
        start_time_unix_nano: start.to_string(),
        duration_ms: millis(duration_nano),
        duration_nano,
        root_name: req_str(row, "root_name")?,
        root_service: opt_str(row, "root_service")?,
        span_count: req_u64(row, "spans")?,
        matching_span_count: req_u64(row, "matching_spans")?,
        error_count: req_u64(row, "errors")?,
        services,
    })
}

/// Project one span summary.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or malformed column.
fn span_row(row: &RowMap) -> Result<ObserveSpanRow, WyrdError> {
    let start_time = req_ts(row, "start_time_unix_nano")?;
    let duration_nano = req_i64(row, "duration_nano")?;
    Ok(ObserveSpanRow {
        trace_id: req_str(row, "trace_hex")?,
        span_id: req_str(row, "span_hex")?,
        parent_span_id: opt_str(row, "parent_hex")?,
        name: req_str(row, "name")?,
        service_name: opt_str(row, "service_name")?,
        kind: req_i32(row, "kind")?,
        status_code: req_i32(row, "status_code")?,
        status_message: opt_str(row, "status_message")?,
        start_time,
        start_time_unix_nano: nanos(start_time)?.to_string(),
        duration_ms: millis(duration_nano),
        duration_nano,
        gen_ai_operation_name: opt_str(row, "gen_ai_operation_name")?,
    })
}

/// Project one waterfall span.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or malformed column.
fn trace_span_summary(row: &RowMap) -> Result<TraceSpanSummary, WyrdError> {
    let span = span_row(row)?;
    Ok(TraceSpanSummary {
        trace_id: span.trace_id,
        span_id: span.span_id,
        parent_span_id: span.parent_span_id,
        name: span.name,
        service_name: span.service_name,
        kind: span.kind,
        status_code: span.status_code,
        status_message: span.status_message,
        start_time: span.start_time,
        start_time_unix_nano: span.start_time_unix_nano,
        end_time_unix_nano: nanos(req_ts(row, "end_time_unix_nano")?)?.to_string(),
        duration_nano: span.duration_nano,
        duration_ms: span.duration_ms,
        matched: req_bool(row, "matched")?,
        gen_ai_operation_name: span.gen_ai_operation_name,
        gen_ai_request_model: opt_str(row, "gen_ai_request_model")?,
        http_method: opt_str(row, "http_request_method")?,
        db_system: opt_str(row, "db_system")?,
    })
}

/// Project one recorded metric point, its integer value exact.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or malformed column.
fn metric_point_row(row: &RowMap) -> Result<ObserveMetricPointRow, WyrdError> {
    let timestamp = req_ts(row, "time_unix_nano")?;
    let int_value = opt_i64(row, "int_value")?;
    let double_value = opt_f64(row, "double_value")?;
    let histogram_sum = opt_f64(row, "histogram_sum")?;
    Ok(ObserveMetricPointRow {
        row_id: req_str(row, "row_hex")?,
        series_id: req_str(row, "series_hex")?,
        timestamp,
        time_unix_nano: nanos(timestamp)?.to_string(),
        metric_name: req_str(row, "metric_name")?,
        metric_type: req_str(row, "metric_type")?,
        temporality: temporality(row, "aggregation_temporality")?,
        is_monotonic: opt_bool(row, "is_monotonic")?,
        service_name: opt_str(row, "service_name")?,
        unit: nonempty(row, "unit")?,
        int_value,
        double_value,
        value: double_value
            .or_else(|| int_value.map(|value| value as f64))
            .or(histogram_sum),
        histogram_count: opt_u64(row, "histogram_count")?,
        histogram_sum,
    })
}

/// The refusal of a metric name that several identities share.
fn ambiguous() -> WyrdError {
    invalid(
        "identity",
        "this name matches several metrics that differ in type, unit, temporality or \
         monotonicity; select one with `identity`",
    )
}

/// The single identity of the population `row` reports the bounds of.
///
/// # Errors
/// Returns [`WyrdError::Validation`] when the bounds differ, so several
/// identities share `name`, and [`WyrdError::Internal`] for malformed bounds.
fn population_identity(row: &RowMap, name: &str) -> Result<ObserveMetricIdentity, WyrdError> {
    let same = |low: &str, high: &str| row.get(low) == row.get(high);
    if !(same("type_low", "type_high")
        && same("unit_low", "unit_high")
        && same("temporality_low", "temporality_high")
        && same("monotonic_low", "monotonic_high"))
    {
        return Err(ambiguous());
    }
    Ok(ObserveMetricIdentity {
        metric_name: name.to_owned(),
        metric_type: req_str(row, "type_low")?,
        unit: nonempty(row, "unit_low")?,
        temporality: match req_i64(row, "temporality_low")? {
            -1 => None,
            _ => temporality(row, "temporality_low")?,
        },
        is_monotonic: match req_i64(row, "monotonic_low")? {
            -1 => None,
            flag => Some(flag == 1),
        },
    })
}

/// Require that `aggregation` has a meaning over `identity`'s points.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a type that is not plotted, a sum or
/// histogram whose temporality leaves its points uninterpretable, and the
/// minimum or maximum of a histogram, which does not record them.
fn check_aggregation(
    identity: &ObserveMetricIdentity,
    aggregation: ObserveMetricAggregation,
) -> Result<(), WyrdError> {
    let accumulates = match identity.metric_type.as_str() {
        "gauge" => false,
        "sum" | "histogram" => true,
        other => {
            return Err(invalid(
                "metric_name",
                format!("a metric of type `{other}` cannot be plotted"),
            ));
        }
    };
    if accumulates
        && !matches!(
            identity.temporality.as_deref(),
            Some("delta" | "cumulative")
        )
    {
        return Err(invalid(
            "metric_name",
            "a metric without delta or cumulative temporality cannot be plotted",
        ));
    }
    if identity.metric_type == "histogram"
        && matches!(
            aggregation,
            ObserveMetricAggregation::Min | ObserveMetricAggregation::Max
        )
    {
        return Err(invalid(
            "aggregation",
            "a histogram supports `avg`, `sum`, `p50`, `p95` and `p99`",
        ));
    }
    Ok(())
}

/// The recorded group of `row`, from its `group_0`, `group_1`, … columns.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a value that is not text.
fn group_tuple(row: &RowMap) -> Result<GroupTuple, WyrdError> {
    (0..)
        .map(|index| format!("group_{index}"))
        .take_while(|column| row.contains_key(column))
        .map(|column| opt_str(row, &column))
        .collect()
}

/// Display label of `group`: its values, or `all` when ungrouped. Clients
/// that need to tell null from text read `group_values` instead.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when a recorded value is malformed.
fn group_label(keys: &[GroupKey], group: &GroupTuple) -> Result<String, WyrdError> {
    if keys.is_empty() {
        return Ok("all".to_owned());
    }
    let values = keys
        .iter()
        .zip(group)
        .map(|(key, value)| {
            Ok(match key.value(value.as_deref())? {
                QueryParam::Null => "(none)".to_owned(),
                QueryParam::Bool(value) => value.to_string(),
                QueryParam::Int(value) => value.to_string(),
                QueryParam::Float(value) => value.to_string(),
                QueryParam::String(value) => value,
            })
        })
        .collect::<Result<Vec<_>, WyrdError>>()?;
    Ok(values.join(", "))
}

/// Read SQL-aggregated `plotted` values per group and bucket.
///
/// # Errors
/// Returns [`WyrdError::Internal`] for a missing or malformed column.
fn scalar_buckets(rows: &[RowMap]) -> Result<MetricBuckets, WyrdError> {
    let mut buckets = MetricBuckets::new();
    for row in rows {
        buckets
            .entry(group_tuple(row)?)
            .or_default()
            .insert(req_ts(row, "at")?, opt_f64(row, "plotted")?);
    }
    Ok(buckets)
}

/// One explicit-bound histogram, recorded or accumulated. Its bounds strictly
/// increase and its bucket counts, one more than its bounds, total `count`.
#[derive(Debug, Clone, PartialEq)]
struct Histogram {
    /// Bucket upper bounds.
    bounds: Vec<f64>,
    /// Observations per bucket, the last above every bound.
    counts: Vec<u64>,
    /// Observations in total.
    count: u64,
    /// Sum of the observations; `None` when none was recorded.
    sum: Option<f64>,
}

impl Histogram {
    /// Read one recorded histogram.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when a column is missing or malformed
    /// or the invariants of [`Histogram`] do not hold.
    fn read(row: &RowMap) -> Result<Self, WyrdError> {
        let bounds = opt_f64_list(row, "explicit_bounds")?.ok_or_else(|| {
            projection_error(
                "explicit_bounds",
                "histogram bounds",
                row.get("explicit_bounds"),
            )
        })?;
        let malformed =
            |expected: &str| projection_error("bucket_counts", expected, row.get("bucket_counts"));
        let counts = opt_u64_list(row, "bucket_counts")?
            .ok_or_else(|| malformed("histogram bucket counts"))?;
        let count = req_u64(row, "histogram_count")?;
        if !bounds.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(projection_error(
                "explicit_bounds",
                "strictly increasing bounds",
                row.get("explicit_bounds"),
            ));
        }
        if counts.len() != bounds.len() + 1 {
            return Err(malformed("one more bucket count than bounds"));
        }
        let total = counts
            .iter()
            .try_fold(0_u64, |total, count| total.checked_add(*count));
        if total != Some(count) {
            return Err(malformed("bucket counts totalling `histogram_count`"));
        }
        Ok(Self {
            bounds,
            counts,
            count,
            sum: opt_f64(row, "histogram_sum")?,
        })
    }

    /// Combine this histogram's counts with `other`'s through `combine`, which
    /// yields `None` when a result is not representable. Neither is changed.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when their bounds differ, as counts
    /// over different buckets have no common distribution, and
    /// [`WyrdError::Internal`] when a combined count is not representable.
    fn combine(
        &self,
        other: &Self,
        combine: fn(u64, u64) -> Option<u64>,
        sum: fn(f64, f64) -> f64,
    ) -> Result<Self, WyrdError> {
        if self.bounds != other.bounds {
            return Err(invalid(
                "metric_name",
                "this metric's histograms use different bucket bounds and cannot be combined; \
                 narrow the range, filters or grouping to one set of bounds",
            ));
        }
        let overflow = || projection_error("bucket_counts", "combinable counts", None);
        Ok(Self {
            bounds: self.bounds.clone(),
            counts: self
                .counts
                .iter()
                .zip(&other.counts)
                .map(|(left, right)| combine(*left, *right))
                .collect::<Option<_>>()
                .ok_or_else(overflow)?,
            count: combine(self.count, other.count).ok_or_else(overflow)?,
            sum: self
                .sum
                .zip(other.sum)
                .map(|(left, right)| sum(left, right)),
        })
    }

    /// What this cumulative histogram gained since `previous` of the same
    /// series: all of it when any count fell, as the series restarted.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] when their bounds differ.
    fn since(&self, previous: &Self) -> Result<Self, WyrdError> {
        let restarted = self.bounds == previous.bounds
            && self
                .counts
                .iter()
                .zip(&previous.counts)
                .any(|(now, before)| now < before);
        if restarted {
            return Ok(self.clone());
        }
        self.combine(previous, u64::checked_sub, |now, before| now - before)
    }

    /// The value of `aggregation`: the recorded sum, the mean weighted by
    /// observations, or a quantile interpolated within its bucket. `None`
    /// when it is undefined for these observations.
    fn value(&self, aggregation: ObserveMetricAggregation) -> Option<f64> {
        match aggregation {
            ObserveMetricAggregation::Sum => self.sum,
            ObserveMetricAggregation::Avg => self
                .sum
                .filter(|_| self.count > 0)
                .map(|sum| sum / self.count as f64),
            ObserveMetricAggregation::P50 => self.quantile(0.50),
            ObserveMetricAggregation::P95 => self.quantile(0.95),
            ObserveMetricAggregation::P99 => self.quantile(0.99),
            ObserveMetricAggregation::Min | ObserveMetricAggregation::Max => None,
        }
    }

    /// The `q` quantile, linear within its bucket. The first bucket starts at
    /// zero, or at its bound when that is negative; observations above every
    /// bound report the last one.
    fn quantile(&self, q: f64) -> Option<f64> {
        let last = *self.bounds.last()?;
        if self.count == 0 {
            return None;
        }
        let rank = q * self.count as f64;
        let mut below = 0_u64;
        for (index, (upper, count)) in self.bounds.iter().zip(&self.counts).enumerate() {
            let through = below + count;
            if *count > 0 && through as f64 >= rank {
                let lower = index
                    .checked_sub(1)
                    .map_or_else(|| upper.min(0.0), |index| self.bounds[index]);
                let fraction = (rank - below as f64) / *count as f64;
                return Some(lower + (upper - lower) * fraction);
            }
            below = through;
        }
        Some(last)
    }
}

/// Merge recorded histograms, each series in recorded order, into one value
/// per group and bucket.
///
/// A cumulative series contributes what it gained since its previous point;
/// its first point is a baseline contributing nothing. A group whose points
/// are all baselines still appears, without values.
///
/// # Errors
/// Returns every error of [`check_aggregation`], [`Histogram::read`] and
/// [`Histogram::combine`], and [`WyrdError::Internal`] when a sum or average
/// is asked of a histogram that recorded no sum.
fn compute_metric_buckets(
    rows: &[RowMap],
    aggregation: ObserveMetricAggregation,
    identity: &ObserveMetricIdentity,
) -> Result<MetricBuckets, WyrdError> {
    check_aggregation(identity, aggregation)?;
    let cumulative = identity.temporality.as_deref() == Some("cumulative");
    let sums = matches!(
        aggregation,
        ObserveMetricAggregation::Sum | ObserveMetricAggregation::Avg
    );
    let mut previous = BTreeMap::<String, Histogram>::new();
    let mut merged = BTreeMap::<GroupTuple, BTreeMap<DateTime<Utc>, Histogram>>::new();
    for row in rows {
        let recorded = Histogram::read(row)?;
        if sums && recorded.sum.is_none() {
            return Err(projection_error(
                "histogram_sum",
                "a recorded sum",
                row.get("histogram_sum"),
            ));
        }
        let at = req_ts(row, "at")?;
        let buckets = merged.entry(group_tuple(row)?).or_default();
        let gained = if cumulative {
            let series = req_str(row, "series_hex")?;
            let gained = previous
                .get(&series)
                .map(|before| recorded.since(before))
                .transpose()?;
            previous.insert(series, recorded);
            gained
        } else {
            Some(recorded)
        };
        if let Some(gained) = gained {
            let total = match buckets.get(&at) {
                Some(total) => {
                    total.combine(&gained, u64::checked_add, |left, right| left + right)?
                }
                None => gained,
            };
            buckets.insert(at, total);
        }
    }
    Ok(merged
        .into_iter()
        .map(|(group, buckets)| {
            let values = buckets
                .into_iter()
                .map(|(at, total)| (at, total.value(aggregation)))
                .collect();
            (group, values)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// One recorded histogram of series `aa` over the bounds 10 and 20.
    fn histogram(minute: u32, counts: [u64; 3], sum: Option<f64>) -> RowMap {
        RowMap::from([
            (
                "at".to_owned(),
                json!(format!("2026-12-01T00:{minute:02}:00Z")),
            ),
            ("series_hex".to_owned(), json!("aa")),
            ("explicit_bounds".to_owned(), json!([10.0, 20.0])),
            ("bucket_counts".to_owned(), json!(counts)),
            (
                "histogram_count".to_owned(),
                json!(counts.iter().sum::<u64>()),
            ),
            ("histogram_sum".to_owned(), json!(sum)),
        ])
    }

    /// Plot `rows` as one ungrouped histogram of `temporality`.
    fn plot(
        rows: &[RowMap],
        temporality: &str,
        aggregation: ObserveMetricAggregation,
    ) -> Result<Vec<Option<f64>>, WyrdError> {
        let identity = ObserveMetricIdentity {
            metric_name: "latency".to_owned(),
            metric_type: "histogram".to_owned(),
            unit: None,
            temporality: Some(temporality.to_owned()),
            is_monotonic: None,
        };
        Ok(compute_metric_buckets(rows, aggregation, &identity)?
            .into_values()
            .flat_map(BTreeMap::into_values)
            .collect())
    }

    /// Proves a cumulative histogram plots what each point gained: nothing for
    /// its baseline, the difference while it grows, and everything after a
    /// restart; and that the average weights observations.
    ///
    /// # Panics
    /// Panics when a baseline counts, a restart subtracts, or a mean of means
    /// is returned.
    #[test]
    fn cumulative_histograms_plot_gains_and_restarts() {
        let rows = [
            histogram(0, [10, 0, 0], Some(50.0)),
            histogram(1, [10, 2, 0], Some(80.0)),
            histogram(2, [1, 0, 0], Some(4.0)),
        ];
        let sums = plot(&rows, "cumulative", ObserveMetricAggregation::Sum).expect("plots");
        assert_eq!(sums, [Some(30.0), Some(4.0)]);

        let same_bucket = [
            histogram(1, [3, 0, 0], Some(3.0)),
            histogram(1, [0, 1, 0], Some(13.0)),
        ];
        let average = plot(&same_bucket, "delta", ObserveMetricAggregation::Avg).expect("plots");
        assert_eq!(average, [Some(4.0)]);
        let median = plot(
            &[histogram(1, [0, 4, 0], None)],
            "delta",
            ObserveMetricAggregation::P50,
        )
        .expect("plots");
        assert_eq!(median, [Some(15.0)]);
    }

    /// Proves histograms that cannot be combined exactly fail the plot.
    ///
    /// # Panics
    /// Panics when a malformed or incompatible histogram is plotted.
    #[test]
    fn incompatible_histograms_fail_the_plot() {
        let valid = || histogram(1, [1, 1, 0], Some(20.0));
        let with = |column: &str, value| {
            let mut row = valid();
            row.insert(column.to_owned(), value);
            row
        };
        for bad in [
            with("explicit_bounds", json!([10.0, 25.0])),
            with("explicit_bounds", json!([20.0, 10.0])),
            with("bucket_counts", json!([1, 1])),
            with("histogram_count", json!(3)),
            with("histogram_sum", json!(null)),
        ] {
            assert!(
                plot(
                    &[valid(), bad.clone()],
                    "delta",
                    ObserveMetricAggregation::Sum
                )
                .is_err(),
                "{bad:?}"
            );
        }
        assert!(plot(&[valid()], "delta", ObserveMetricAggregation::Max).is_err());
        assert!(plot(&[valid()], "unspecified", ObserveMetricAggregation::Sum).is_err());
    }

    /// Proves one malformed row fails a projection instead of vanishing.
    ///
    /// # Panics
    /// Panics when a row without its identity projects.
    #[test]
    fn a_malformed_row_fails_its_projection() {
        let row = RowMap::from([(
            "start_time_unix_nano".to_owned(),
            json!("2026-12-01T00:00:00Z"),
        )]);
        assert!(span_row(&row).is_err());
    }
}
