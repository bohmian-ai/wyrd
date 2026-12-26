//! Retained notification delivery and test history.
//!
//! The delivery worker records one `bifrost.verification.deliveries` row per
//! settled attempt, and each test send is one
//! `bifrost.system.destination_tests` row. [`DeliveryHistory`] reads them, one
//! Bifrost statement per request. Neither table answers a tenant principal's
//! SQL, so each statement runs under the tenant SYSTEM read authority, limited
//! to what the caller may read before any row is ranked, paged, or returned:
//! Oracle drops deliveries whose execution the caller may not read, and the
//! statement selects only destinations the caller may read.
//!
//! What references a destination is configuration, so
//! [`DeliveryHistory::references`] reads PostgreSQL instead.

use std::str::FromStr;
use std::sync::Arc;

use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::{DeliveriesTable, DestinationTestsTable, DomainTable as _};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::AcceptedAuthority;
use wyrd_runtime::permission::{Action, Permission, Resource};
use wyrd_runtime::principal::PrincipalId;
use wyrd_server_analytics::query::collect::run_keyed_authorized;
use wyrd_server_analytics::query::{
    RowMap, Statement, bind_in_list, bind_str, bind_ts, opt_i64, opt_str, opt_ts, projection_error,
    req_bool, req_str, req_ts, req_u64, validate_range,
};
use wyrd_server_auth::{Caller, SystemReadAuthority, audit};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_server_foundation::registry_db_error;
use wyrd_server_registry::cards::authorize_card_objects;
use wyrd_spec::destination::{
    DELIVERY_PAGE_MAX, DeliveryReason, DeliveryTarget, DestinationDelivery,
    DestinationDeliveryDetail, DestinationTestRecord, DestinationTestResult, LATEST_DELIVERIES_MAX,
    LatestDeliveriesRequest, LatestDeliveriesResponse, SearchDeliveriesRequest,
    SearchDeliveriesResponse, SearchDestinationReferencesRequest,
    SearchDestinationReferencesResponse, SearchDestinationTestsRequest,
    SearchDestinationTestsResponse,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, DestinationId, OperatorDispatchId};
use wyrd_spec::vala::api::{AuditOutcome, QueryParam};
use wyrd_spec::vala::error::BifrostError;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::destinations::list_destination_references;

use super::sql::{decode_cursor, encode_cursor, fingerprint, foreign_cursor};
use crate::domain_state::VerificationState;

/// Every column a delivery decodes from.
const DELIVERY: &str = "dispatch_id, execution_id, binding_id, verifier_card_uid, verifier_ref, \
     subject_ref, destination_id, destination_name, destination_revision, message_source, \
     channel, attempt, outcome, reason, next_attempt_at, occurred_at";

/// Newest outcome of one dispatch first. An attempt that scheduled a retry can
/// be followed by a failure under the same attempt number.
const NEWEST_ATTEMPT: &str = "attempt DESC, CASE WHEN outcome = 'retrying' THEN 1 ELSE 0 END";

/// Most outcomes one execution's detail reads.
const DETAIL_ROWS: usize = 1_000;

/// How far before a dispatch was created another replica's clock may date its
/// outcomes.
const CLOCK_SLACK: TimeDelta = TimeDelta::days(1);

/// The destinations a caller may read; `None` is every one, and the only
/// authority that reaches rows naming none.
type Readable = Option<Vec<DestinationId>>;

/// An opaque continuation. It grants nothing; the read is authorized anew.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryCursor {
    /// Fingerprint of the tenant and selection it continues.
    ctx: String,
    /// Time of the last shown row.
    at: DateTime<Utc>,
    /// Identity of the last shown row.
    id: String,
}

/// A references continuation, bound to its destination by the same rule.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceCursor {
    /// Fingerprint of the tenant and selection it continues.
    ctx: String,
    /// The last shown Card version.
    card: CardUid,
    /// Digest of its last shown reaction.
    digest: String,
}

/// Owner of notification history reads for one caller.
pub struct DeliveryHistory<'a> {
    /// Process state holding the Bifrost, Postgres, and auth owners.
    state: &'a VerificationState,
    /// The authenticated caller every read serves.
    caller: &'a Caller,
}

impl<'a> DeliveryHistory<'a> {
    /// Build the owner over this process's state for `caller`.
    #[must_use]
    pub const fn new(state: &'a VerificationState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// Read the newest outcome of each named destination (one Bifrost
    /// statement, however many are named).
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for an empty range or a count of
    /// destinations outside `1..=LATEST_DELIVERIES_MAX`, and authorization,
    /// projection, or Bifrost query errors.
    pub async fn latest(
        &self,
        request: &LatestDeliveriesRequest,
    ) -> Result<LatestDeliveriesResponse, WyrdError> {
        if !(1..=LATEST_DELIVERIES_MAX).contains(&request.destination_ids.len()) {
            return Err(WyrdError::Validation {
                message: format!(
                    "`destination_ids` must name between 1 and {LATEST_DELIVERIES_MAX} destinations"
                ),
                details: serde_json::json!({ "field": "destination_ids" }),
            });
        }
        let readable = self.deliveries("destination.deliveries.latest")?;
        let statement = latest_sql(&readable, request)?;
        let rows = self
            .query(DELIVERIES, statement, LATEST_DELIVERIES_MAX)
            .await?;
        Ok(LatestDeliveriesResponse {
            deliveries: rows.iter().map(delivery).collect::<Result<_, _>>()?,
        })
    }

    /// Page dispatches at their latest outcome (one Bifrost statement).
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for an empty range, a page size
    /// outside `1..=DELIVERY_PAGE_MAX`, or a malformed or foreign cursor, and
    /// authorization, projection, or Bifrost query errors.
    pub async fn search(
        &self,
        request: &SearchDeliveriesRequest,
    ) -> Result<SearchDeliveriesResponse, WyrdError> {
        let readable = self.deliveries("destination.deliveries.search")?;
        let context = self.context(&SearchDeliveriesRequest {
            limit: None,
            cursor: None,
            ..request.clone()
        });
        let limit = page_limit(request.limit)?;
        let after = position(&context, request.cursor.as_deref())?;
        let statement = search_sql(&readable, request, after, limit)?;
        let mut rows = self.query(DELIVERIES, statement, limit + 1).await?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let items: Vec<DestinationDelivery> =
            rows.iter().map(delivery).collect::<Result<_, _>>()?;
        let next_cursor = items.last().filter(|_| more).map(|last| {
            encode_cursor(&HistoryCursor {
                ctx: context,
                at: last.occurred_at,
                id: last.dispatch_id.to_string(),
            })
        });
        Ok(SearchDeliveriesResponse { items, next_cursor })
    }

    /// Read one dispatch and the readable reactions of its execution (one
    /// Bifrost statement).
    ///
    /// # Errors
    /// Returns [`WyrdError::NotFound`] when no readable outcome of the
    /// dispatch is retained, whether absent or unreadable, and authorization,
    /// projection, or Bifrost query errors.
    pub async fn detail(
        &self,
        dispatch_id: OperatorDispatchId,
    ) -> Result<DestinationDeliveryDetail, WyrdError> {
        let readable = self.deliveries("destination.deliveries.get")?;
        let rows = self
            .query(DELIVERIES, detail_sql(&readable, dispatch_id), DETAIL_ROWS)
            .await?;
        let mut attempts = Vec::new();
        let mut siblings: Vec<DestinationDelivery> = Vec::new();
        // Rows are grouped by dispatch, each group's newest outcome first.
        for row in &rows {
            let outcome = delivery(row)?;
            if outcome.dispatch_id == dispatch_id {
                attempts.push(outcome);
            } else if siblings
                .last()
                .is_none_or(|last| last.dispatch_id != outcome.dispatch_id)
            {
                siblings.push(outcome);
            }
        }
        if attempts.is_empty() {
            return Err(WyrdError::NotFound {
                message: "no such delivery is retained for the caller".to_owned(),
                details: serde_json::json!({ "dispatch_id": dispatch_id }),
            });
        }
        Ok(DestinationDeliveryDetail { attempts, siblings })
    }

    /// Page recorded test sends (one Bifrost statement).
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for an empty range, a page size
    /// outside `1..=DELIVERY_PAGE_MAX`, or a malformed or foreign cursor, and
    /// authorization, projection, or Bifrost query errors.
    pub async fn tests(
        &self,
        request: &SearchDestinationTestsRequest,
    ) -> Result<SearchDestinationTestsResponse, WyrdError> {
        let readable = self.destinations("destination.tests.search")?;
        let context = self.context(&SearchDestinationTestsRequest {
            limit: None,
            cursor: None,
            ..request.clone()
        });
        let limit = page_limit(request.limit)?;
        let after = position(&context, request.cursor.as_deref())?;
        let statement = tests_sql(&readable, request, after, limit)?;
        let mut rows = self.query(TESTS, statement, limit + 1).await?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let items: Vec<DestinationTestRecord> = rows.iter().map(test).collect::<Result<_, _>>()?;
        let next_cursor = items.last().filter(|_| more).map(|last| {
            encode_cursor(&HistoryCursor {
                ctx: context,
                at: last.result.tested_at,
                id: last.result.test_id.to_string(),
            })
        });
        Ok(SearchDestinationTestsResponse { items, next_cursor })
    }

    /// Page the Card versions whose bindings send to one destination, the
    /// newest first (one PostgreSQL statement).
    ///
    /// Needs `destinations:read` on it and `cards:read`, whose scope limits
    /// the Cards listed. A destination the workspace does not have has none.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without either operation,
    /// [`WyrdError::Validation`] for a malformed or foreign cursor, or a
    /// registry error.
    pub async fn references(
        &self,
        request: &SearchDestinationReferencesRequest,
    ) -> Result<SearchDestinationReferencesResponse, WyrdError> {
        let operation = "destination.references.search";
        let id = request.destination_id;
        let resource = format!("destination:{id}");
        let required = Permission::destination(id, Action::Read);
        self.admit(false, &required, operation, &resource)?;
        let visible =
            authorize_card_objects(self.state.registry(), self.caller, operation, &resource)?;
        let context = self.context(&id);
        let after = request
            .cursor
            .as_deref()
            .map(|raw| decode_cursor::<ReferenceCursor>(raw, "cursor"))
            .transpose()?;
        if after.as_ref().is_some_and(|after| after.ctx != context) {
            return Err(foreign_cursor("cursor"));
        }
        let limit = DELIVERY_PAGE_MAX as usize;
        let mut conn = self
            .state
            .registry_tenant_conn(self.caller.data_tenant_id)
            .await?;
        let mut rows = list_destination_references(
            &mut conn,
            id,
            visible.as_deref(),
            after
                .as_ref()
                .map(|after| (&after.card, after.digest.as_str())),
            i64::from(DELIVERY_PAGE_MAX) + 1,
        )
        .await
        .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_cursor = rows.last().filter(|_| more).and_then(|last| {
            Some(encode_cursor(&ReferenceCursor {
                ctx: context,
                card: last.reference.card_ref.uid.clone()?,
                digest: last.reaction_digest.clone(),
            }))
        });
        Ok(SearchDestinationReferencesResponse {
            items: rows.into_iter().map(|row| row.reference).collect(),
            next_cursor,
        })
    }

    /// Authorize and audit a delivery read: `destinations:read` and
    /// `executions:read`, each at any scope. Returns the readable
    /// destinations; Oracle applies the execution scope to every row.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without either operation.
    fn deliveries(&self, operation: &str) -> Result<Readable, WyrdError> {
        let readable = self.destinations(operation)?;
        let executions = Permission::executions_read_any();
        let scoped = self
            .caller
            .principal
            .effective_permissions
            .card_objects(&Resource::Executions, &Action::Read)
            .is_some_and(|objects| !objects.is_empty());
        self.admit(scoped, &executions, operation, "executions")?;
        Ok(readable)
    }

    /// Authorize and audit `destinations:read` at any scope and return the
    /// readable destinations.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without the operation.
    fn destinations(&self, operation: &str) -> Result<Readable, WyrdError> {
        let readable = self
            .caller
            .principal
            .effective_permissions
            .destination_objects(&Action::Read);
        self.admit(
            readable.as_ref().is_some_and(|granted| !granted.is_empty()),
            &Permission::destinations_read(),
            operation,
            "destinations",
        )?;
        Ok(readable)
    }

    /// Audit one decision: allowed for a caller `scoped` to some objects,
    /// otherwise whatever `required` for the whole workspace decides.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] when it is denied.
    fn admit(
        &self,
        scoped: bool,
        required: &Permission,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        let outbox = self.state.bifrost.scribe_outbox();
        if !scoped {
            return audit::authorize(
                &self.state.auth,
                outbox,
                self.caller,
                required,
                operation,
                resource,
            );
        }
        outbox.stage(
            self.caller.data_tenant_id,
            audit::audit_event(
                self.caller,
                operation,
                resource,
                &required.to_string(),
                AuditOutcome::Allowed,
            ),
        );
        Ok(())
    }

    /// Fingerprint of `selection` read by the caller's tenant.
    fn context(&self, selection: &impl Serialize) -> String {
        fingerprint(&serde_json::json!({
            "tenant": self.caller.data_tenant_id,
            "selection": selection,
        }))
    }

    /// Run `statement` over the System-only table `(namespace, name)`,
    /// attributed to the caller and limited to executions the caller may read.
    /// A table the tenant has not registered yet has no rows.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryVisibilityUnavailable`] when the read
    /// authority cannot be built, a registry error, and Bifrost query and
    /// result-ceiling errors.
    async fn query(
        &self,
        (namespace, name): (BifrostNamespace, &str),
        statement: Statement,
        max_rows: usize,
    ) -> Result<Vec<RowMap>, WyrdError> {
        let tenant = self.caller.data_tenant_id;
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let system = system_principal_id(&mut conn)
            .await
            .map_err(registry_db_error)?
            .map(PrincipalId::new);
        conn.commit().await.map_err(registry_db_error)?;
        let read = SystemReadAuthority::resolve(
            &self.state.bifrost,
            &self.state.postgres,
            tenant,
            system,
            &[TableRef::new(namespace, name)],
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, "the notification history reader is unavailable");
            WyrdError::from(BifrostError::QueryVisibilityUnavailable)
        })?
        .limited_to_executions_of(&self.caller.principal.effective_permissions)
        .serving(&AcceptedAuthority::new(
            &self.caller.principal,
            &self.caller.delegation_chain,
        )?);
        let runner = AuthorizedQueryRunner::new(
            Arc::clone(&self.state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        match run_keyed_authorized(&runner, statement, max_rows).await {
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(Vec::new()),
            rows => rows,
        }
    }
}

/// The retained delivery outcomes.
const DELIVERIES: (BifrostNamespace, &str) =
    (BifrostNamespace::Verification, DeliveriesTable::NAME);

/// The retained test sends.
const TESTS: (BifrostNamespace, &str) = (BifrostNamespace::Audit, DestinationTestsTable::NAME);

/// The clause keeping only `readable` destinations' rows.
fn scope(params: &mut Vec<QueryParam>, readable: &Readable) -> String {
    readable.as_ref().map_or_else(String::new, |granted| {
        format!(" AND destination_id IN ({})", id_list(params, granted))
    })
}

/// `destinations` as bound list elements.
fn id_list(params: &mut Vec<QueryParam>, destinations: &[DestinationId]) -> String {
    let ids: Vec<String> = destinations.iter().map(ToString::to_string).collect();
    bind_in_list(params, &ids)
}

/// The clause selecting `column` within `[from, to)`.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an empty range.
fn range(
    params: &mut Vec<QueryParam>,
    column: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<String, WyrdError> {
    validate_range(from, to)?;
    let from = bind_ts(params, from);
    let to = bind_ts(params, to);
    Ok(format!(
        "{column} >= {from}::timestamptz AND {column} < {to}::timestamptz"
    ))
}

/// The clause continuing strictly after `after` in descending `(at, id)` order.
fn continuation(
    params: &mut Vec<QueryParam>,
    after: Option<HistoryCursor>,
    (at, id): (&str, &str),
) -> String {
    after.map_or_else(String::new, |after| {
        let last_at = bind_ts(params, after.at);
        let last_id = bind_str(params, after.id);
        format!(
            " AND ({at} < {last_at}::timestamptz \
             OR ({at} = {last_at}::timestamptz AND {id} < {last_id}))"
        )
    })
}

/// The newest outcome of each requested destination.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an empty range.
fn latest_sql(
    readable: &Readable,
    request: &LatestDeliveriesRequest,
) -> Result<Statement, WyrdError> {
    let mut params = Vec::new();
    let range = range(&mut params, "occurred_at", request.from, request.to)?;
    let requested = id_list(&mut params, &request.destination_ids);
    let scope = scope(&mut params, readable);
    Ok(Statement::new(
        format!(
            "WITH ranked AS (\
               SELECT {DELIVERY}, row_number() OVER (\
                 PARTITION BY destination_id ORDER BY occurred_at DESC, {NEWEST_ATTEMPT}) AS place \
               FROM bifrost.verification.deliveries \
               WHERE {range} AND destination_id IN ({requested}){scope}\
             ) SELECT {DELIVERY} FROM ranked WHERE place = 1"
        ),
        params,
    ))
}

/// One page of dispatches at their latest outcome, and one row past it.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an empty range.
fn search_sql(
    readable: &Readable,
    request: &SearchDeliveriesRequest,
    after: Option<HistoryCursor>,
    limit: usize,
) -> Result<Statement, WyrdError> {
    let mut params = Vec::new();
    let range = range(&mut params, "occurred_at", request.from, request.to)?;
    let scope = scope(&mut params, readable);
    let destination = request.destination_id.map_or_else(String::new, |id| {
        format!(
            " AND destination_id = {}",
            bind_str(&mut params, id.to_string())
        )
    });
    let outcome = request.outcome.map_or_else(String::new, |outcome| {
        format!(
            " AND outcome = {}",
            bind_str(&mut params, <&str>::from(outcome))
        )
    });
    let continuation = continuation(&mut params, after, ("occurred_at", "dispatch_id"));
    Ok(Statement::new(
        format!(
            "WITH ranked AS (\
               SELECT {DELIVERY}, row_number() OVER (\
                 PARTITION BY dispatch_id ORDER BY {NEWEST_ATTEMPT}) AS place \
               FROM bifrost.verification.deliveries WHERE {range}{scope}{destination}\
             ) SELECT {DELIVERY} FROM ranked WHERE place = 1{outcome}{continuation} \
             ORDER BY occurred_at DESC, dispatch_id DESC LIMIT {}",
            limit + 1
        ),
        params,
    ))
}

/// Every readable outcome of the execution `dispatch_id` reacts to, grouped by
/// dispatch with the newest first. Nothing is dated before the dispatch was
/// created, which its UUIDv7 names.
fn detail_sql(readable: &Readable, dispatch_id: OperatorDispatchId) -> Statement {
    let mut params = Vec::new();
    let created = dispatch_id
        .as_uuid()
        .get_timestamp()
        .and_then(|at| i64::try_from(at.to_unix().0).ok())
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .unwrap_or_default();
    let since = bind_ts(&mut params, created - CLOCK_SLACK);
    let scope = scope(&mut params, readable);
    let dispatch = bind_str(&mut params, dispatch_id.to_string());
    Statement::new(
        format!(
            "WITH readable AS (\
               SELECT {DELIVERY} FROM bifrost.verification.deliveries \
               WHERE occurred_at >= {since}::timestamptz{scope}\
             ) SELECT {DELIVERY} FROM readable \
             WHERE execution_id IN (\
               SELECT execution_id FROM readable WHERE dispatch_id = {dispatch}) \
             ORDER BY dispatch_id, {NEWEST_ATTEMPT}"
        ),
        params,
    )
}

/// One page of test sends, and one row past it.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for an empty range.
fn tests_sql(
    readable: &Readable,
    request: &SearchDestinationTestsRequest,
    after: Option<HistoryCursor>,
    limit: usize,
) -> Result<Statement, WyrdError> {
    let mut params = Vec::new();
    let range = range(&mut params, "tested_at", request.from, request.to)?;
    let scope = scope(&mut params, readable);
    let destination = request.destination_id.map_or_else(String::new, |id| {
        format!(
            " AND destination_id = {}",
            bind_str(&mut params, id.to_string())
        )
    });
    let continuation = continuation(&mut params, after, ("tested_at", "test_id"));
    Ok(Statement::new(
        format!(
            "SELECT test_id, destination_id, draft, provider, connection, routing, outcome, \
               reason, tested_at \
             FROM bifrost.system.destination_tests \
             WHERE {range}{scope}{destination}{continuation} \
             ORDER BY tested_at DESC, test_id DESC LIMIT {}",
            limit + 1
        ),
        params,
    ))
}

/// The rows a page shows.
///
/// # Errors
/// Returns [`WyrdError::Validation`] outside `1..=DELIVERY_PAGE_MAX`.
fn page_limit(limit: Option<u32>) -> Result<usize, WyrdError> {
    let limit = limit.unwrap_or(DELIVERY_PAGE_MAX);
    if (1..=DELIVERY_PAGE_MAX).contains(&limit) {
        return Ok(limit as usize);
    }
    Err(WyrdError::Validation {
        message: format!("`limit` must be between 1 and {DELIVERY_PAGE_MAX}"),
        details: serde_json::json!({ "field": "limit" }),
    })
}

/// The position `raw` continues after, when it was issued for `context`.
///
/// # Errors
/// Returns [`WyrdError::Validation`] for a malformed or foreign cursor.
fn position(context: &str, raw: Option<&str>) -> Result<Option<HistoryCursor>, WyrdError> {
    let Some(raw) = raw else { return Ok(None) };
    let cursor: HistoryCursor = decode_cursor(raw, "cursor")?;
    if cursor.ctx != context {
        return Err(foreign_cursor("cursor"));
    }
    Ok(Some(cursor))
}

/// Decode the text column `column` as `T`.
///
/// # Errors
/// Returns a projection error for a missing or malformed value.
fn parsed<T: FromStr>(row: &RowMap, column: &str, expected: &str) -> Result<T, WyrdError> {
    req_str(row, column)?
        .parse()
        .map_err(|_| projection_error(column, expected, row.get(column)))
}

/// Decode one delivery outcome.
///
/// # Errors
/// Returns a projection error for a missing or malformed column.
fn delivery(row: &RowMap) -> Result<DestinationDelivery, WyrdError> {
    let target = opt_str(row, "destination_id")?
        .map(|_| {
            Ok::<_, WyrdError>(DeliveryTarget {
                destination_id: parsed(row, "destination_id", "a destination ID")?,
                name: parsed(row, "destination_name", "a destination name")?,
                revision: opt_i64(row, "destination_revision")?
                    .ok_or_else(|| projection_error("destination_revision", "a revision", None))?,
                channel: serde_json::from_str(&req_str(row, "channel")?)
                    .map_err(|_| projection_error("channel", "a frozen channel", None))?,
                message_source: parsed(row, "message_source", "a message source")?,
            })
        })
        .transpose()?;
    Ok(DestinationDelivery {
        dispatch_id: parsed(row, "dispatch_id", "a dispatch ID")?,
        execution_id: parsed(row, "execution_id", "an execution ID")?,
        binding_id: parsed(row, "binding_id", "a binding ID")?,
        verifier_card_uid: parsed(row, "verifier_card_uid", "a Card UID")?,
        verifier_ref: req_str(row, "verifier_ref")?,
        subject_ref: req_str(row, "subject_ref")?,
        target,
        attempt: u32::try_from(req_u64(row, "attempt")?)
            .map_err(|_| projection_error("attempt", "an attempt number", row.get("attempt")))?,
        outcome: parsed(row, "outcome", "a delivery outcome")?,
        reason: opt_str(row, "reason")?.map(DeliveryReason::from),
        next_attempt_at: opt_ts(row, "next_attempt_at")?,
        occurred_at: req_ts(row, "occurred_at")?,
    })
}

/// Decode one recorded test send.
///
/// # Errors
/// Returns a projection error for a missing or malformed column.
fn test(row: &RowMap) -> Result<DestinationTestRecord, WyrdError> {
    Ok(DestinationTestRecord {
        destination_id: opt_str(row, "destination_id")?
            .map(|_| parsed(row, "destination_id", "a destination ID"))
            .transpose()?,
        draft: req_bool(row, "draft")?,
        connection: req_str(row, "connection")?,
        routing: req_str(row, "routing")?,
        result: DestinationTestResult {
            test_id: parsed(row, "test_id", "a test ID")?,
            provider: parsed(row, "provider", "a provider")?,
            outcome: parsed(row, "outcome", "a test outcome")?,
            reason: opt_str(row, "reason")?.map(DeliveryReason::from),
            tested_at: req_ts(row, "tested_at")?,
        },
    })
}
