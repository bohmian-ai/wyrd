//! Bounded usage reads over the caller tenant's recorded Gateway calls.
//!
//! Every read authorizes `gateway:read`, then runs parameterized SQL over
//! `bifrost.gateway.calls` as the caller, so Oracle's own table grant and
//! tenant isolation still apply. A section is one flat aggregate over call
//! rows of one bounded `started_at` range, which prunes the table's hourly
//! partitions. Nothing here touches invocation, admission, or settlement.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, AsArray as _, RecordBatch};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Float64Type, Int64Type, TimeUnit, TimestampMicrosecondType};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::{
    Action, BifrostPermissionScope, BifrostSchemaScope, Permission, PermissionScope, Resource,
};
use wyrd_server_auth::{Caller, audit};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{AccountingPeriod, Decimal};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::gateway::{
    CurrencyCode, GATEWAY_USAGE_MODEL_PAGE, GatewayContractError, GatewayKnownCost,
    GatewayLatencyBucket, GatewayModelTokens, GatewayModelUsage, GatewayOutcomeBucket,
    GatewayUsageCounts, GatewayUsageModelsRequest, GatewayUsageModelsResponse, GatewayUsageSection,
    GatewayUsageSummaryRequest, GatewayUsageSummaryResponse,
};
use wyrd_spec::ids::{ModelId, ProviderDeploymentName};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
use wyrd_spec::vala::error::BifrostError;

use super::{GatewayAdministration, internal, invalid};

/// Most rows one aggregate may return; past it the read fails rather than
/// drop a currency.
const MAX_ROWS: usize = 5_000;

/// Most decoded bytes one read may return.
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// Largest cursor accepted before it is decoded.
const MAX_CURSOR_BYTES: usize = 2_048;

/// An admitted call that ended without success.
const FAILED: &str = "outcome <> 'succeeded' AND NOT refused";

/// A call that consumed provider work but has no usable price. It is only
/// ever an aggregate filter: Bifrost cannot push a `usage IS NOT NULL`
/// list-column predicate into its table scan.
const UNPRICED: &str =
    "cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL)";

/// Seconds from a call's start to its terminal outcome.
const DURATION: &str = "date_part('epoch', terminal_at) - date_part('epoch', started_at)";

/// The model a call requested.
const MODEL: &str = "requested_model['model']";

/// Exact cost sum as text, so no value passes through a float.
const COST_SUM: &str = "CAST(sum(CAST(cost AS DECIMAL(38, 12))) AS VARCHAR)";

/// Bucket width of the window `[from, to)`.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for field `to` unless the window is
/// exactly 24 hours, 7 days, or 30 days.
fn bucket_width(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<TimeDelta, WyrdError> {
    [
        (TimeDelta::hours(24), TimeDelta::hours(1)),
        (TimeDelta::days(7), TimeDelta::hours(6)),
        (TimeDelta::days(30), TimeDelta::days(1)),
    ]
    .into_iter()
    .find_map(|(span, bucket)| (to - from == span).then_some(bucket))
    .ok_or_else(|| {
        invalid(GatewayContractError::new(
            "to",
            "must be exactly 24 hours, 7 days or 30 days after from",
        ))
    })
}

/// Requires `[from, to)` to begin a UTC calendar month and end within it.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for field `from` or `to`.
fn month_to_date(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<(), WyrdError> {
    let end = AccountingPeriod::CalendarMonthUtc
        .bounds(from)
        .filter(|(start, _)| *start == from)
        .map(|(_, end)| end)
        .ok_or_else(|| {
            invalid(GatewayContractError::new(
                "from",
                "must be the start of a UTC calendar month",
            ))
        })?;
    if to <= from || to > end {
        return Err(invalid(GatewayContractError::new(
            "to",
            "must be after from and within its UTC calendar month",
        )));
    }
    Ok(())
}

/// Every bucket start of `[from, to)`.
fn bucket_starts(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    width: TimeDelta,
) -> impl Iterator<Item = DateTime<Utc>> {
    std::iter::successors(Some(from), move |at| Some(*at + width)).take_while(move |at| *at < to)
}

/// One statement ready to run: its text and its bound values.
struct Statement {
    /// `SELECT` text.
    sql: String,
    /// Bound values in placeholder order.
    params: Vec<QueryParam>,
}

/// The calls one statement reads: its bound values and row predicate.
struct Calls {
    /// Bound values in placeholder order; `$1` and `$2` are the window.
    params: Vec<QueryParam>,
    /// Row predicate over the bound values.
    filter: String,
}

impl Calls {
    /// The calls started in `[from, to)`, of `deployment` when given.
    fn started(
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        deployment: Option<&ProviderDeploymentName>,
    ) -> Self {
        let instant =
            |at: DateTime<Utc>| QueryParam::String(at.to_rfc3339_opts(SecondsFormat::Nanos, true));
        let mut calls = Self {
            params: vec![instant(from), instant(to)],
            filter: "started_at >= $1::timestamptz AND started_at < $2::timestamptz".to_owned(),
        };
        if let Some(deployment) = deployment {
            let name = calls.bind(deployment.as_str());
            calls.filter = format!("{} AND requested_deployment = {name}", calls.filter);
        }
        calls
    }

    /// Binds `value` and returns its placeholder.
    fn bind(&mut self, value: &str) -> String {
        self.params.push(QueryParam::String(value.to_owned()));
        format!("${}", self.params.len())
    }

    /// Restricts the calls to exactly `rows`' deployment models.
    fn of_models(mut self, rows: &[GatewayModelUsage]) -> Self {
        let pairs = rows
            .iter()
            .map(|row| {
                let deployment = self.bind(row.deployment.as_str());
                let model = self.bind(row.model.as_str());
                format!("(requested_deployment = {deployment} AND {MODEL} = {model})")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        self.filter = format!("{} AND ({pairs})", self.filter);
        self
    }

    /// The statement answering `section`, in buckets of `width` where the
    /// section has buckets.
    fn section(mut self, section: GatewayUsageSection, width: TimeDelta) -> Statement {
        let counts = count_columns();
        let sql = match section {
            GatewayUsageSection::Counts | GatewayUsageSection::Unpriced => format!(
                "SELECT {counts} FROM bifrost.gateway.calls WHERE {}",
                self.filter
            ),
            GatewayUsageSection::Costs => format!(
                "SELECT currency, {COST_SUM} AS amount FROM bifrost.gateway.calls \
                 WHERE {} AND cost IS NOT NULL AND currency IS NOT NULL \
                 GROUP BY currency ORDER BY currency",
                self.filter
            ),
            GatewayUsageSection::Totals => format!(
                "SELECT currency, {counts}, {COST_SUM} AS amount FROM bifrost.gateway.calls \
                 WHERE {} GROUP BY currency ORDER BY currency",
                self.filter
            ),
            GatewayUsageSection::Outcomes | GatewayUsageSection::Latency => {
                let interval = self.bind(&format!("{} seconds", width.num_seconds()));
                let measures = if section == GatewayUsageSection::Outcomes {
                    format!(
                        "count(*) FILTER (WHERE outcome = 'succeeded' AND NOT refused) AS succeeded, \
                         count(*) FILTER (WHERE {FAILED}) AS failed, \
                         count(*) FILTER (WHERE refused) AS refused"
                    )
                } else {
                    format!(
                        "approx_percentile_cont({DURATION}, 0.50) AS p50_seconds, \
                         approx_percentile_cont({DURATION}, 0.95) AS p95_seconds"
                    )
                };
                format!(
                    "SELECT date_bin({interval}::interval, started_at, $1::timestamptz) AS at, \
                     {measures} FROM bifrost.gateway.calls WHERE {} GROUP BY 1 ORDER BY 1",
                    self.filter
                )
            }
        };
        Statement {
            sql,
            params: self.params,
        }
    }

    /// The statement reading one page of deployment models, and one past it,
    /// in the direction `cursor` continues.
    ///
    /// The position drops whole deployment models before grouping, so no
    /// returned group loses calls.
    fn model_page(mut self, cursor: Option<&ModelCursor>) -> Statement {
        let backward = cursor.is_some_and(|cursor| cursor.before);
        if let Some(cursor) = cursor {
            let deployment = self.bind(cursor.deployment.as_str());
            let model = self.bind(cursor.model.as_str());
            let past = if backward { '<' } else { '>' };
            self.filter = format!(
                "{} AND (requested_deployment {past} {deployment} \
                 OR (requested_deployment = {deployment} AND {MODEL} {past} {model}))",
                self.filter
            );
        }
        let order = if backward { "DESC" } else { "ASC" };
        Statement {
            sql: format!(
                "SELECT requested_deployment AS deployment, {MODEL} AS model, {}, \
                 approx_percentile_cont({DURATION}, 0.95) AS p95_seconds \
                 FROM bifrost.gateway.calls WHERE {} \
                 GROUP BY 1, 2 ORDER BY deployment {order}, model {order} LIMIT {}",
                count_columns(),
                self.filter,
                GATEWAY_USAGE_MODEL_PAGE + 1
            ),
            params: self.params,
        }
    }

    /// The statement totalling tokens per deployment model. Only this one
    /// expands the usage list, so no call is counted or costed per amount.
    fn model_tokens(self) -> Statement {
        let sum = |dimension: &str| {
            format!(
                "CAST(sum(CAST(amount['quantity'] AS DECIMAL(38, 0))) \
                 FILTER (WHERE amount['dimension'] = '{dimension}') AS VARCHAR) AS {dimension}"
            )
        };
        Statement {
            sql: format!(
                "WITH amounts AS (SELECT requested_deployment AS deployment, {MODEL} AS model, \
                 unnest(usage) AS amount FROM bifrost.gateway.calls WHERE {}) \
                 SELECT deployment, model, {}, {}, {} FROM amounts WHERE amount['unit'] = 'tokens' \
                 GROUP BY deployment, model",
                self.filter,
                sum("input_tokens"),
                sum("output_tokens"),
                sum("cache_read_input_tokens"),
            ),
            params: self.params,
        }
    }

    /// The statement summing known cost per deployment model and currency,
    /// in currency order.
    fn model_costs(self) -> Statement {
        Statement {
            sql: format!(
                "SELECT requested_deployment AS deployment, {MODEL} AS model, currency, \
                 {COST_SUM} AS amount FROM bifrost.gateway.calls \
                 WHERE {} AND cost IS NOT NULL AND currency IS NOT NULL \
                 GROUP BY 1, 2, 3 ORDER BY currency",
                self.filter
            ),
            params: self.params,
        }
    }
}

/// The statement answering `request` and the width of its buckets.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an unsupported window.
fn summary_statement(
    request: &GatewayUsageSummaryRequest,
) -> Result<(Statement, TimeDelta), WyrdError> {
    let (from, to) = (request.from, request.to);
    let width = if request.section == GatewayUsageSection::Unpriced {
        month_to_date(from, to)?;
        to - from
    } else {
        bucket_width(from, to)?
    };
    let calls = Calls::started(from, to, request.deployment.as_ref());
    Ok((calls.section(request.section, width), width))
}

/// The problem shown beside a page whose enrichment failed with `error`.
///
/// # Errors
/// Returns `error` itself when it says the caller may no longer read, so a
/// lost authority refuses the page instead of leaving it partly answered.
fn enrichment_problem(error: WyrdError) -> Result<WyrdProblem, WyrdError> {
    let unauthorized = matches!(error.status(), 401 | 403)
        || matches!(error, WyrdError::AuthorizationUnavailable { .. });
    if unauthorized {
        Err(error)
    } else {
        Ok(error.problem())
    }
}

/// The position one model page continues from, bound to the read it came
/// from so it cannot continue another workspace, window, or selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelCursor {
    /// Workspace the page belongs to.
    tenant: DataTenantId,
    /// Window start.
    from: DateTime<Utc>,
    /// Window end.
    to: DateTime<Utc>,
    /// Selected deployment.
    filter: Option<ProviderDeploymentName>,
    /// Whether the page holds the models before the position, not after it.
    before: bool,
    /// Deployment of the position's model.
    deployment: ProviderDeploymentName,
    /// The position's model.
    model: ModelId,
}

impl ModelCursor {
    /// The cursor continuing `request` before or after `row`, as opaque text.
    ///
    /// # Errors
    /// Returns `Internal` when the cursor does not serialize.
    fn encode(
        tenant: DataTenantId,
        request: &GatewayUsageModelsRequest,
        before: bool,
        row: &GatewayModelUsage,
    ) -> Result<String, WyrdError> {
        serde_json::to_vec(&Self {
            tenant,
            from: request.from,
            to: request.to,
            filter: request.deployment.clone(),
            before,
            deployment: row.deployment.clone(),
            model: row.model.clone(),
        })
        .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
        .map_err(internal)
    }

    /// Decodes `raw` and requires that it continues `request`.
    ///
    /// # Errors
    /// Returns `GatewayInvalidConfiguration` for field `cursor` when it is
    /// malformed or was issued for another read.
    fn decode(
        raw: &str,
        tenant: DataTenantId,
        request: &GatewayUsageModelsRequest,
    ) -> Result<Self, WyrdError> {
        Some(raw)
            .filter(|raw| raw.len() <= MAX_CURSOR_BYTES)
            .and_then(|raw| URL_SAFE_NO_PAD.decode(raw).ok())
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|cursor| {
                cursor.tenant == tenant
                    && cursor.from == request.from
                    && cursor.to == request.to
                    && cursor.filter == request.deployment
            })
            .ok_or_else(|| {
                invalid(GatewayContractError::new(
                    "cursor",
                    "must be a cursor of this workspace, window and deployment",
                ))
            })
    }
}

/// One result batch read by column name.
struct Columns<'a>(&'a RecordBatch);

impl Columns<'_> {
    /// Column `name` cast to `kind`.
    ///
    /// # Errors
    /// Returns `Internal` when the column is missing or cannot be cast.
    fn cast(&self, name: &str, kind: &DataType) -> Result<ArrayRef, WyrdError> {
        let column = self
            .0
            .column_by_name(name)
            .ok_or_else(|| internal(format!("usage column {name} is missing")))?;
        cast(column, kind).map_err(internal)
    }

    /// Text values of column `name`.
    ///
    /// # Errors
    /// Returns every error of [`Self::cast`].
    fn text(&self, name: &str) -> Result<Vec<Option<String>>, WyrdError> {
        let column = self.cast(name, &DataType::Utf8)?;
        Ok(column
            .as_string::<i32>()
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect())
    }

    /// Row counts of column `name`.
    ///
    /// # Errors
    /// Returns every error of [`Self::cast`], and `Internal` for an absent or
    /// negative count.
    fn counts(&self, name: &str) -> Result<Vec<u64>, WyrdError> {
        let column = self.cast(name, &DataType::Int64)?;
        column
            .as_primitive::<Int64Type>()
            .iter()
            .map(|value| {
                value
                    .and_then(|value| u64::try_from(value).ok())
                    .ok_or_else(|| internal(format!("usage count {name} is absent")))
            })
            .collect()
    }

    /// Floating values of column `name`.
    ///
    /// # Errors
    /// Returns every error of [`Self::cast`].
    fn floats(&self, name: &str) -> Result<Vec<Option<f64>>, WyrdError> {
        let column = self.cast(name, &DataType::Float64)?;
        Ok(column.as_primitive::<Float64Type>().iter().collect())
    }

    /// UTC bucket starts of column `at`.
    ///
    /// # Errors
    /// Returns every error of [`Self::cast`], and `Internal` for an absent
    /// instant.
    fn instants(&self) -> Result<Vec<DateTime<Utc>>, WyrdError> {
        let kind = DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into()));
        let column = self.cast("at", &kind)?;
        column
            .as_primitive::<TimestampMicrosecondType>()
            .iter()
            .map(|value| {
                value
                    .and_then(DateTime::from_timestamp_micros)
                    .ok_or_else(|| internal("usage bucket start is absent"))
            })
            .collect()
    }

    /// Decimal values of column `name`.
    ///
    /// # Errors
    /// Returns every error of [`Self::text`], and `Internal` for a value that
    /// is not a non-negative decimal.
    fn decimals(&self, name: &str) -> Result<Vec<Option<Decimal>>, WyrdError> {
        self.text(name)?
            .into_iter()
            .map(|value| {
                value
                    .map(|value| Decimal::new(&value).map_err(internal))
                    .transpose()
            })
            .collect()
    }

    /// The four call counts of every row.
    ///
    /// # Errors
    /// Returns every error of [`Self::counts`].
    fn usage_counts(&self) -> Result<Vec<GatewayUsageCounts>, WyrdError> {
        let requests = self.counts("requests")?;
        let failed = self.counts("failed")?;
        let refused = self.counts("refused")?;
        let unpriced = self.counts("unpriced")?;
        Ok((0..self.0.num_rows())
            .map(|row| GatewayUsageCounts {
                requests: requests[row],
                failed: failed[row],
                refused: refused[row],
                unpriced: unpriced[row],
            })
            .collect())
    }

    /// The known cost of every row; a group without a priced call has none.
    ///
    /// # Errors
    /// Returns every error of [`Self::decimals`], and `Internal` for a stored
    /// currency outside the contract.
    fn known_costs(&self) -> Result<Vec<Option<GatewayKnownCost>>, WyrdError> {
        self.text("currency")?
            .into_iter()
            .zip(self.decimals("amount")?)
            .map(|(currency, amount)| {
                currency
                    .zip(amount)
                    .map(|(currency, amount)| {
                        Ok(GatewayKnownCost {
                            currency: CurrencyCode::new(&currency).map_err(internal)?,
                            amount,
                        })
                    })
                    .transpose()
            })
            .collect()
    }

    /// The deployment model every row describes.
    ///
    /// # Errors
    /// Returns every error of [`Self::text`], and `Internal` for an absent or
    /// invalid name.
    fn models(&self) -> Result<Vec<(ProviderDeploymentName, ModelId)>, WyrdError> {
        self.text("deployment")?
            .into_iter()
            .zip(self.text("model")?)
            .map(|(deployment, model)| {
                Ok((
                    ProviderDeploymentName::new(deployment.unwrap_or_default())
                        .map_err(internal)?,
                    ModelId::new(model.unwrap_or_default()).map_err(internal)?,
                ))
            })
            .collect()
    }
}

/// The select list of the four call counts.
fn count_columns() -> String {
    format!(
        "count(*) AS requests, count(*) FILTER (WHERE {FAILED}) AS failed, \
         count(*) FILTER (WHERE refused) AS refused, \
         count(*) FILTER (WHERE {UNPRICED}) AS unpriced"
    )
}

impl GatewayAdministration<'_> {
    /// One section of the caller tenant's recorded usage, in one statement.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read` or the call table's
    /// read grant, `GatewayInvalidConfiguration` for an unsupported window,
    /// a result-ceiling error on overflow, and the query's own errors.
    pub async fn usage_summary(
        &self,
        caller: &Caller,
        request: &GatewayUsageSummaryRequest,
    ) -> Result<GatewayUsageSummaryResponse, WyrdError> {
        self.authorize_usage(caller, "gateway.usage.summary")?;
        let (from, to) = (request.from, request.to);
        let (statement, width) = summary_statement(request)?;
        let interval_ms = width.num_milliseconds();
        Ok(match request.section {
            GatewayUsageSection::Counts => GatewayUsageSummaryResponse::Counts {
                counts: self.usage_counts(caller, statement).await?,
            },
            GatewayUsageSection::Costs => GatewayUsageSummaryResponse::Costs {
                costs: self.usage_costs(caller, statement).await?,
            },
            GatewayUsageSection::Totals => {
                let (counts, costs) = self.usage_totals(caller, statement).await?;
                GatewayUsageSummaryResponse::Totals { counts, costs }
            }
            GatewayUsageSection::Outcomes => GatewayUsageSummaryResponse::Outcomes {
                interval_ms,
                buckets: self
                    .usage_outcomes(caller, statement, from, to, width)
                    .await?,
            },
            GatewayUsageSection::Latency => GatewayUsageSummaryResponse::Latency {
                interval_ms,
                buckets: self
                    .usage_latency(caller, statement, from, to, width)
                    .await?,
            },
            GatewayUsageSection::Unpriced => GatewayUsageSummaryResponse::Unpriced {
                calls: self.usage_counts(caller, statement).await?.unpriced,
            },
        })
    }

    /// One page of requested deployment models with their counts and latency,
    /// then the shown models' tokens and costs in two parallel statements.
    ///
    /// An empty page reads neither, and one failed enrichment leaves the page
    /// with that field absent beside its problem. A caller whose authority
    /// changes before the whole response is ready receives none of it.
    ///
    /// # Errors
    /// Returns a permission error without `gateway:read` or the call table's
    /// read grant, `GatewayInvalidConfiguration` for an unsupported window or
    /// a foreign cursor, a result-ceiling error on overflow, the page
    /// query's own errors, and an authorization error from any statement or
    /// from the final check of the caller's authority.
    pub async fn usage_models(
        &self,
        caller: &Caller,
        request: &GatewayUsageModelsRequest,
    ) -> Result<GatewayUsageModelsResponse, WyrdError> {
        self.authorize_usage(caller, "gateway.usage.models")?;
        bucket_width(request.from, request.to)?;
        let tenant = caller.data_tenant_id;
        let cursor = request
            .cursor
            .as_deref()
            .map(|raw| ModelCursor::decode(raw, tenant, request))
            .transpose()?;
        let authority = self.state.auth.admit_stream(caller).await?;
        let (mut models, more) = self
            .usage_model_page(caller, request, cursor.as_ref())
            .await?;
        let backward = cursor.as_ref().is_some_and(|cursor| cursor.before);
        let next = models
            .last()
            .filter(|_| backward || more)
            .map(|row| ModelCursor::encode(tenant, request, false, row))
            .transpose()?;
        let previous = models
            .first()
            .filter(|_| cursor.is_some() && (!backward || more))
            .map(|row| ModelCursor::encode(tenant, request, true, row))
            .transpose()?;
        let (mut tokens_problem, mut costs_problem) = (None, None);
        if !models.is_empty() {
            let shown = || Calls::started(request.from, request.to, None).of_models(&models);
            let (tokens, costs) = tokio::join!(
                self.usage_model_tokens(caller, shown().model_tokens()),
                self.usage_model_costs(caller, shown().model_costs()),
            );
            let keyed = |row: &GatewayModelUsage| (row.deployment.clone(), row.model.clone());
            match tokens {
                Ok(mut tokens) => {
                    for row in &mut models {
                        row.tokens = Some(tokens.remove(&keyed(row)).unwrap_or_default());
                    }
                }
                Err(error) => tokens_problem = Some(enrichment_problem(error)?),
            }
            match costs {
                Ok(mut costs) => {
                    for row in &mut models {
                        row.costs = Some(costs.remove(&keyed(row)).unwrap_or_default());
                    }
                }
                Err(error) => costs_problem = Some(enrichment_problem(error)?),
            }
        }
        if let Some(mut authority) = authority {
            authority.revalidate().await?;
        }
        Ok(GatewayUsageModelsResponse {
            models,
            next,
            previous,
            tokens_problem,
            costs_problem,
        })
    }

    /// Requires `gateway:read` and some Bifrost read access, staging each
    /// decision for audit.
    ///
    /// Oracle runs only callers already admitted to query, and then decides
    /// whether their access covers the call table.
    ///
    /// # Errors
    /// Returns the mapped permission denial.
    fn authorize_usage(&self, caller: &Caller, operation: &str) -> Result<(), WyrdError> {
        let require = |permission: &Permission| {
            audit::authorize(
                &self.state.auth,
                self.state.bifrost.scribe_outbox(),
                caller,
                permission,
                operation,
                "gateway_calls",
            )
        };
        require(&Permission::gateway_read())?;
        if caller.principal.effective_permissions.reads_bifrost() {
            return Ok(());
        }
        require(&Permission::bifrost_query_read())
    }

    /// The call counts `statement` reads; no calls is zero calls.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_counts(
        &self,
        caller: &Caller,
        statement: Statement,
    ) -> Result<GatewayUsageCounts, WyrdError> {
        let batches = self.usage_rows(caller, statement, 1).await?;
        let mut counts = GatewayUsageCounts::default();
        for batch in &batches {
            counts = Columns(batch).usage_counts()?.pop().unwrap_or(counts);
        }
        Ok(counts)
    }

    /// The executed plan of the statement answering `request`, analyzed as
    /// `caller` over the same query path: `plan_type` and `plan` text rows
    /// whose `Plan with Metrics` row reports the files each scan opened.
    ///
    /// # Errors
    /// Returns `GatewayInvalidConfiguration` for an unsupported window and
    /// every error of [`Self::usage_rows`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn explain_usage_summary(
        &self,
        caller: &Caller,
        request: &GatewayUsageSummaryRequest,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        self.explain(caller, summary_statement(request)?.0).await
    }

    /// The executed plans of the page, token and cost statements of
    /// `request`, enriching the models of `shown`.
    ///
    /// # Errors
    /// Returns `GatewayInvalidConfiguration` for a foreign cursor and every
    /// error of [`Self::usage_rows`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn explain_usage_models(
        &self,
        caller: &Caller,
        request: &GatewayUsageModelsRequest,
        shown: &[GatewayModelUsage],
    ) -> Result<[Vec<RecordBatch>; 3], WyrdError> {
        let cursor = request
            .cursor
            .as_deref()
            .map(|raw| ModelCursor::decode(raw, caller.data_tenant_id, request))
            .transpose()?;
        let calls = Calls::started(request.from, request.to, request.deployment.as_ref());
        let enriched = || Calls::started(request.from, request.to, None).of_models(shown);
        Ok([
            self.explain(caller, calls.model_page(cursor.as_ref()))
                .await?,
            self.explain(caller, enriched().model_tokens()).await?,
            self.explain(caller, enriched().model_costs()).await?,
        ])
    }

    /// Runs `statement` under `EXPLAIN ANALYZE`.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    #[cfg(any(test, feature = "test-support"))]
    async fn explain(
        &self,
        caller: &Caller,
        statement: Statement,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let analyzed = Statement {
            sql: format!("EXPLAIN ANALYZE {}", statement.sql),
            ..statement
        };
        self.usage_rows(caller, analyzed, MAX_ROWS).await
    }

    /// The known cost per currency `statement` reads, in currency order.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_costs(
        &self,
        caller: &Caller,
        statement: Statement,
    ) -> Result<Vec<GatewayKnownCost>, WyrdError> {
        let batches = self.usage_rows(caller, statement, MAX_ROWS).await?;
        let mut costs = Vec::new();
        for batch in &batches {
            costs.extend(Columns(batch).known_costs()?.into_iter().flatten());
        }
        Ok(costs)
    }

    /// The counts and known costs of one `statement` grouped by currency,
    /// whose counts add up across the groups.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_totals(
        &self,
        caller: &Caller,
        statement: Statement,
    ) -> Result<(GatewayUsageCounts, Vec<GatewayKnownCost>), WyrdError> {
        let batches = self.usage_rows(caller, statement, MAX_ROWS).await?;
        let (mut counts, mut costs) = (GatewayUsageCounts::default(), Vec::new());
        for batch in &batches {
            let columns = Columns(batch);
            for group in columns.usage_counts()? {
                counts.requests += group.requests;
                counts.failed += group.failed;
                counts.refused += group.refused;
                counts.unpriced += group.unpriced;
            }
            costs.extend(columns.known_costs()?.into_iter().flatten());
        }
        Ok((counts, costs))
    }

    /// The outcomes `statement` reads in every bucket of the window, zero
    /// where no call started.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_outcomes(
        &self,
        caller: &Caller,
        statement: Statement,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        width: TimeDelta,
    ) -> Result<Vec<GatewayOutcomeBucket>, WyrdError> {
        let batches = self.usage_rows(caller, statement, MAX_ROWS).await?;
        let mut rows = HashMap::new();
        for batch in &batches {
            let columns = Columns(batch);
            let (succeeded, failed, refused) = (
                columns.counts("succeeded")?,
                columns.counts("failed")?,
                columns.counts("refused")?,
            );
            for (row, at) in columns.instants()?.into_iter().enumerate() {
                rows.insert(at, (succeeded[row], failed[row], refused[row]));
            }
        }
        Ok(bucket_starts(from, to, width)
            .map(|bucket_start| {
                let (succeeded, failed, refused) = rows.remove(&bucket_start).unwrap_or_default();
                GatewayOutcomeBucket {
                    bucket_start,
                    succeeded,
                    failed,
                    refused,
                }
            })
            .collect())
    }

    /// The approximate durations `statement` reads in every bucket of the
    /// window, absent where no call started.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_latency(
        &self,
        caller: &Caller,
        statement: Statement,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        width: TimeDelta,
    ) -> Result<Vec<GatewayLatencyBucket>, WyrdError> {
        let batches = self.usage_rows(caller, statement, MAX_ROWS).await?;
        let mut rows = HashMap::new();
        for batch in &batches {
            let columns = Columns(batch);
            let (p50, p95) = (
                columns.floats("p50_seconds")?,
                columns.floats("p95_seconds")?,
            );
            for (row, at) in columns.instants()?.into_iter().enumerate() {
                rows.insert(at, (p50[row], p95[row]));
            }
        }
        Ok(bucket_starts(from, to, width)
            .map(|bucket_start| {
                let (p50_seconds, p95_seconds) = rows.remove(&bucket_start).unwrap_or_default();
                GatewayLatencyBucket {
                    bucket_start,
                    p50_seconds,
                    p95_seconds,
                }
            })
            .collect())
    }

    /// One page of requested models without tokens or costs, in deployment
    /// then model order, and whether another lies past it in the direction
    /// read.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_model_page(
        &self,
        caller: &Caller,
        request: &GatewayUsageModelsRequest,
        cursor: Option<&ModelCursor>,
    ) -> Result<(Vec<GatewayModelUsage>, bool), WyrdError> {
        let calls = Calls::started(request.from, request.to, request.deployment.as_ref());
        let size = GATEWAY_USAGE_MODEL_PAGE as usize;
        let batches = self
            .usage_rows(caller, calls.model_page(cursor), size + 1)
            .await?;
        let mut models = Vec::new();
        for batch in &batches {
            let columns = Columns(batch);
            let (counts, p95) = (columns.usage_counts()?, columns.floats("p95_seconds")?);
            for (row, (deployment, model)) in columns.models()?.into_iter().enumerate() {
                models.push(GatewayModelUsage {
                    deployment,
                    model,
                    counts: counts[row],
                    p95_seconds: p95[row],
                    tokens: None,
                    costs: None,
                });
            }
        }
        let more = models.len() > size;
        models.truncate(size);
        if cursor.is_some_and(|cursor| cursor.before) {
            models.reverse();
        }
        Ok((models, more))
    }

    /// Token totals per deployment model, from a [`Calls::model_tokens`]
    /// statement.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_model_tokens(
        &self,
        caller: &Caller,
        statement: Statement,
    ) -> Result<HashMap<(ProviderDeploymentName, ModelId), GatewayModelTokens>, WyrdError> {
        let batches = self.usage_rows(caller, statement, MAX_ROWS).await?;
        let mut tokens = HashMap::new();
        for batch in &batches {
            let columns = Columns(batch);
            let amounts = columns
                .decimals("input_tokens")?
                .into_iter()
                .zip(columns.decimals("output_tokens")?)
                .zip(columns.decimals("cache_read_input_tokens")?)
                .map(|((input_tokens, output_tokens), cache_read_input_tokens)| {
                    GatewayModelTokens {
                        input_tokens,
                        output_tokens,
                        cache_read_input_tokens,
                    }
                });
            tokens.extend(columns.models()?.into_iter().zip(amounts));
        }
        Ok(tokens)
    }

    /// Known cost per deployment model and currency, from a
    /// [`Calls::model_costs`] statement.
    ///
    /// # Errors
    /// Returns every error of [`Self::usage_rows`].
    async fn usage_model_costs(
        &self,
        caller: &Caller,
        statement: Statement,
    ) -> Result<HashMap<(ProviderDeploymentName, ModelId), Vec<GatewayKnownCost>>, WyrdError> {
        let batches = self.usage_rows(caller, statement, MAX_ROWS).await?;
        let mut costs: HashMap<_, Vec<_>> = HashMap::new();
        for batch in &batches {
            let columns = Columns(batch);
            for (model, cost) in columns.models()?.into_iter().zip(columns.known_costs()?) {
                costs.entry(model).or_default().extend(cost);
            }
        }
        Ok(costs)
    }

    /// Runs one statement as `caller` and returns its at most `rows` rows,
    /// releasing them only while the caller's authority still stands.
    ///
    /// A tenant whose call table was never created has no recorded calls.
    /// Oracle authorizes only tables that exist, so that answer first requires
    /// the caller's read grant on the Gateway schema.
    ///
    /// # Errors
    /// Returns authorization and query errors, and `QueryResultTooLarge` past
    /// `rows` rows or the byte ceiling.
    async fn usage_rows(
        &self,
        caller: &Caller,
        Statement { sql, params }: Statement,
        rows: usize,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        // Oracle tracks a running query by request identity, and one request
        // may run two at once.
        let reader = Caller {
            request_id: RequestId::now_v7(),
            ..caller.clone()
        };
        let authority = self.state.auth.admit_stream(&reader).await?;
        let runner = AuthorizedQueryRunner::new(
            Arc::clone(&self.state.bifrost),
            reader.query_context(None)?,
            CancellationToken::new(),
        );
        let (mut batches, mut held, mut bytes) = (Vec::new(), 0, 0);
        let outcome = runner
            .run_with(
                BifrostQueryRequest {
                    sql,
                    params,
                    deadline_ms: None,
                    profile: false,
                    row_limit: u32::try_from(rows + 1).ok(),
                },
                |batch| {
                    held += batch.num_rows();
                    for column in batch.columns() {
                        bytes += column.to_data().get_slice_memory_size().map_err(internal)?;
                    }
                    if held > rows || bytes > MAX_BYTES {
                        return Err(BifrostError::QueryResultTooLarge.into());
                    }
                    batches.push(batch);
                    Ok(())
                },
            )
            .await;
        match outcome {
            Ok(_) => {}
            Err(error) if error.code() == TABLE_NOT_FOUND => audit::authorize(
                &self.state.auth,
                self.state.bifrost.scribe_outbox(),
                &reader,
                &Permission {
                    resource: Resource::BifrostQuery,
                    action: Action::Read,
                    scope: PermissionScope::Bifrost(BifrostPermissionScope::Schema(
                        BifrostSchemaScope {
                            catalog: "bifrost".to_owned(),
                            schema: "gateway".to_owned(),
                        },
                    )),
                },
                "vala.query.sync",
                "vala.query",
            )?,
            Err(error) => return Err(error),
        }
        if let Some(mut authority) = authority {
            authority.revalidate().await?;
        }
        Ok(batches)
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta, Utc};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::gateway::{GatewayModelUsage, GatewayUsageCounts, GatewayUsageModelsRequest};
    use wyrd_spec::ids::{ModelId, ProviderDeploymentName};

    use super::{ModelCursor, bucket_starts, bucket_width, month_to_date};

    /// The instant `text` names.
    ///
    /// # Panics
    /// Panics when `text` is not RFC 3339.
    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("instant")
    }

    /// The field an invalid-configuration refusal names.
    ///
    /// # Panics
    /// Panics when `result` succeeded or failed another way.
    fn refused_field<T: std::fmt::Debug>(result: Result<T, WyrdError>) -> String {
        match result.expect_err("refused") {
            WyrdError::GatewayInvalidConfiguration { details, .. } => {
                details["field"].as_str().expect("field").to_owned()
            }
            other => panic!("{other:?}"),
        }
    }

    /// Only the three supported windows resolve, each to its bucket width
    /// anchored at the window's start.
    ///
    /// # Panics
    /// Panics when a window resolves differently.
    #[test]
    fn windows_fix_their_bucket_width() {
        let from = at("2026-07-03T05:17:00Z");
        for (span, width, buckets) in [
            (TimeDelta::hours(24), TimeDelta::hours(1), 24),
            (TimeDelta::days(7), TimeDelta::hours(6), 28),
            (TimeDelta::days(30), TimeDelta::days(1), 30),
        ] {
            assert_eq!(bucket_width(from, from + span).expect("window"), width);
            let starts: Vec<_> = bucket_starts(from, from + span, width).collect();
            assert_eq!((starts.len(), starts[0]), (buckets, from));
        }
        for span in [
            TimeDelta::zero(),
            TimeDelta::hours(-24),
            TimeDelta::hours(25),
        ] {
            assert_eq!(refused_field(bucket_width(from, from + span)), "to");
        }
    }

    /// The month-to-date section starts at a UTC month and stays inside it.
    ///
    /// # Panics
    /// Panics when another range is accepted.
    #[test]
    fn month_to_date_stays_in_one_utc_month() {
        let july = at("2026-07-01T00:00:00Z");
        for to in ["2026-07-01T00:00:01Z", "2026-08-01T00:00:00Z"] {
            month_to_date(july, at(to)).expect("month to date");
        }
        for to in ["2026-07-01T00:00:00Z", "2026-08-01T00:00:01Z"] {
            assert_eq!(refused_field(month_to_date(july, at(to))), "to");
        }
        let late = at("2026-07-01T00:00:01Z");
        assert_eq!(
            refused_field(month_to_date(late, at("2026-07-02T00:00:00Z"))),
            "from"
        );
    }

    /// A cursor continues only the workspace, window, and deployment it was
    /// issued for.
    ///
    /// # Panics
    /// Panics when a foreign or malformed cursor is accepted.
    #[test]
    fn cursors_bind_to_their_read() {
        let from = at("2026-07-01T00:00:00Z");
        let request = GatewayUsageModelsRequest {
            from,
            to: from + TimeDelta::days(7),
            deployment: None,
            cursor: None,
        };
        let row = GatewayModelUsage {
            deployment: ProviderDeploymentName::new("board").expect("deployment"),
            model: ModelId::new("vendor/m49").expect("model"),
            counts: GatewayUsageCounts::default(),
            p95_seconds: None,
            tokens: None,
            costs: None,
        };
        let tenant = DataTenantId::new_v7();
        let raw = ModelCursor::encode(tenant, &request, true, &row).expect("encodes");
        let cursor = ModelCursor::decode(&raw, tenant, &request).expect("own cursor");
        assert!(cursor.before);
        assert_eq!(
            (cursor.deployment, cursor.model),
            (row.deployment.clone(), row.model)
        );

        let later = GatewayUsageModelsRequest {
            from: from + TimeDelta::days(1),
            to: request.to + TimeDelta::days(1),
            ..request.clone()
        };
        let selected = GatewayUsageModelsRequest {
            deployment: Some(row.deployment),
            ..request.clone()
        };
        for refused in [
            ModelCursor::decode(&raw, DataTenantId::new_v7(), &request),
            ModelCursor::decode(&raw, tenant, &later),
            ModelCursor::decode(&raw, tenant, &selected),
            ModelCursor::decode("not a cursor", tenant, &request),
            ModelCursor::decode(&"A".repeat(4_096), tenant, &request),
        ] {
            assert_eq!(refused_field(refused), "cursor");
        }
    }
}
