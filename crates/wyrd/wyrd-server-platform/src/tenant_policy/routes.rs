//! HTTP projection of tenant resource policy administration.
//!
//! Tenant administrators read the effective policy at `GET /v1/tenants/{tenantKey}/tenant/policy`
//! (`policy:read`) and replace their own resource rules at
//! `PUT /v1/tenants/{tenantKey}/tenant/policy/resources` (`policy:write`). Retention is written
//! through the Bifrost expiration routes and Gateway governance through the
//! Gateway routes; both advance the same revision. Platform operators read
//! and replace the separately protected operator rules and the tenant's
//! usage pricing under `/platform/tenants/{tenant_id}`; tenants never write
//! either.

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use bifrost_oracle::catalog::TableRef;
use chrono::Utc;
use serde_json::json;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;
use vala_sql::queries::table_expiration;
use wyrd_auth::platform_authz::{PlatformAuthorization, PlatformAuthzError, tenant_resource};
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::gateway::GatewayGovernancePolicy;
use wyrd_spec::ids::TenantPolicyRevisionId;
use wyrd_spec::subscription::{SubscriptionDelinquency, SubscriptionTerm};
use wyrd_spec::tenant_policy::{
    OperatorResourcesView, PutTenantResourcesRequest, ResourceUsage, TableRetentionRule,
    TenantPolicyDocument, TenantPolicyError, TenantPolicyRevision, TenantPolicyV1,
    TenantResourcesRevision, UsagePricingDocument, UsagePricingRevision, UsagePricingSchedule,
};
use wyrd_spec::vala::expiration::ExpirationHorizon;
use wyrd_sql::queries::subscriptions;
use wyrd_sql::queries::tenant_policies::{
    OperatorPolicyRow, ResourceWrite, TenantPolicyRow, operator_policy, put_usage_pricing,
    tenant_policy, usage_pricing_schedule, write_resources,
};
use wyrd_sql::{OperatorPool, TenantConn};

use crate::state::PlatformState;
use wyrd_server_auth::PlatformCaller;
use wyrd_server_auth::audit;
use wyrd_server_auth::tenant_policy::{TenantBudgets, unavailable};
use wyrd_server_gateway::load_governance;
use wyrd_server_http::{WyrdErrorResponse, path_rejection};

/// Tenant policy routes for the `/v1` group.
pub fn tenant_policy_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(read_policy))
        .routes(routes!(put_resources))
        .with_state(state)
}

/// Operator policy and pricing routes for the platform plane.
pub fn platform_tenant_policy_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(read_operator_resources, put_operator_resources))
        .routes(routes!(read_pricing, put_pricing))
        .with_state(state)
}

/// Read the caller tenant's effective policy: its resource rules with its
/// retention, and its Gateway governance, at one revision.
///
/// # Errors
/// Returns a stable Wyrd error without `policy:read` or when a store is
/// unavailable.
#[utoipa::path(
    get,
    path = "/tenant/policy",
    responses(
        (status = 200, description = "The effective tenant policy revision", body = TenantPolicyRevision),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "A policy store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.policy.read"))]
async fn read_policy(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<TenantPolicyRevision>, WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_read(),
        "tenant.policy.read",
        "tenant_policy",
    )?;
    let tenant = caller.data_tenant_id;
    let mut conn = state
        .postgres
        .tenant_conn(tenant)
        .await
        .map_err(unavailable)?;
    let (row, gateway, default_retention, rules) = tenant_sections(&mut conn, tenant).await?;
    conn.commit().await.map_err(unavailable)?;
    let revision = revision_id(row.revision)?;
    let mut resources = row.resources.0;
    resources.default_retention = default_retention;
    resources.retention = rules
        .into_iter()
        .map(|(table, horizon)| TableRetentionRule { table, horizon })
        .collect();
    Ok(Json(TenantPolicyRevision {
        tenant_id: tenant,
        revision,
        effective_from: row.effective_from,
        document: TenantPolicyDocument::V1(TenantPolicyV1 { resources, gateway }),
    }))
}

/// Replace the caller tenant's own resource rules (budgets and member
/// limit) when `expected_revision` is still effective; the operator's rules
/// are kept.
///
/// # Errors
/// Returns a stable Wyrd error for an invalid body or any retention value,
/// without `policy:write`, for a stale revision, or when the store is
/// unavailable.
#[utoipa::path(
    put,
    path = "/tenant/policy/resources",
    request_body = PutTenantResourcesRequest,
    responses(
        (status = 200, description = "The tenant's rules at the new revision", body = TenantResourcesRevision),
        (status = 400, description = "The body does not decode, a rule is invalid, or it carries \
          retention, which the Bifrost expiration routes own (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "expected_revision is no longer effective; read the policy \
          again (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The policy store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.policy.resources.put"))]
async fn put_resources(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<PutTenantResourcesRequest>, JsonRejection>,
) -> Result<Json<TenantResourcesRevision>, WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_write(),
        "tenant.policy.resources.put",
        "tenant_policy",
    )?;
    let request = decoded(body)?;
    request.validate().map_err(invalid)?;
    let tenant = caller.data_tenant_id;
    let mut conn = state
        .postgres
        .tenant_conn(tenant)
        .await
        .map_err(unavailable)?;
    let row = write_resources(
        &mut conn,
        tenant,
        request.expected_revision.as_uuid(),
        ResourceWrite::Tenant(&request.resources),
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(stale)?;
    conn.commit().await.map_err(unavailable)?;
    Ok(Json(source(row, false)?))
}

/// Read one tenant's operator resource rules, retention ceilings included,
/// at its effective revision, beside every source's budgets, which of them
/// limits each resource, and the latest measured use.
///
/// The answer carries limits and byte totals, never the tenant's content.
///
/// # Errors
/// Returns a stable Wyrd error without `tenants:read`, for no such tenant,
/// or when the platform store is unavailable.
#[utoipa::path(
    get,
    path = "/platform/tenants/{tenant_id}/policy",
    params(("tenant_id" = DataTenantId, Path, description = "Tenant whose operator rules to read")),
    responses(
        (status = 200, description = "The operator's rules, every source's budgets and measured use at \
          the effective revision", body = OperatorResourcesView),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant reading not granted (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such tenant (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller))]
async fn read_operator_resources(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
) -> Result<Json<OperatorResourcesView>, WyrdErrorResponse> {
    let Path(tenant) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let authz = platform(&state)?;
    // The decision ends before the reads begin, so no request holds one
    // connection while it waits for another.
    decide(&authz, &caller, &Permission::tenant_read(), tenant)
        .await?
        .commit()
        .await
        .map_err(unavailable)?;
    let (row, (default_retention, rules), (subscription, delinquency)) =
        operator_sections(&state, tenant).await?;
    let OperatorPolicyRow {
        entry,
        effective_from,
        display_name,
    } = row;
    let policy = TenantBudgets::measured(entry)?;
    let budgets = policy.statuses(Utc::now());
    let mut resources = policy.operator;
    resources.default_retention = default_retention;
    resources.retention = rules
        .into_iter()
        .map(|(table, horizon)| TableRetentionRule { table, horizon })
        .collect();
    let usage = policy
        .snapshot
        .map_or_else(ResourceUsage::default, |measured| ResourceUsage {
            ingress_day: measured.ingress_day,
            ingress_month: measured.ingress_month,
            ingress_cycle: measured.ingress_cycle,
            storage: measured.storage,
        });
    Ok(Json(OperatorResourcesView {
        tenant_id: tenant,
        display_name,
        revision: policy.revision,
        effective_from,
        resources,
        budgets,
        usage,
        subscription,
        delinquency,
    }))
}

/// Replace one tenant's operator resource rules when `expected_revision` is
/// still effective; the tenant's own rules are kept and cannot relax these.
///
/// `default_retention` and `retention` are retention ceilings: each tenant
/// table keeps at most the shorter of the tenant's horizon and the
/// operator's, a tenant retain included, and never less than the table's
/// minimum. A ceiling rule names a table by its fully qualified name, which
/// need not be registered yet; a `null` rule horizon lifts the operator
/// default for that table. Ceilings are stored with the Bifrost table
/// expiration owner in the same transaction that advances the revision.
///
/// # Errors
/// Returns a stable Wyrd error for an invalid body, without recent proof or
/// `tenants:write`, for no such tenant or a stale revision, or when the
/// platform store is unavailable.
#[utoipa::path(
    put,
    path = "/platform/tenants/{tenant_id}/policy",
    params(("tenant_id" = DataTenantId, Path, description = "Tenant whose operator rules to replace")),
    request_body = PutTenantResourcesRequest,
    responses(
        (status = 200, description = "The operator's rules at the new revision", body = TenantResourcesRevision),
        (status = 400, description = "A path identifier is not a valid UUID, the body does not \
          decode, a rule is invalid, or a retention rule names no Bifrost table \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session or recent proof required \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant administration not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "expected_revision is no longer effective, or no such tenant \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller, body))]
async fn put_operator_resources(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
    body: Result<Json<PutTenantResourcesRequest>, JsonRejection>,
) -> Result<Json<TenantResourcesRevision>, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path(tenant) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let PutTenantResourcesRequest {
        expected_revision,
        mut resources,
    } = decoded(body)?;
    resources.validate().map_err(invalid)?;
    for (index, rule) in resources.retention.iter().enumerate() {
        if TableRef::parse_fqn(&rule.table).is_none() {
            return Err(invalid(TenantPolicyError::new(
                format!("resources.retention[{index}].table"),
                "is not a fully qualified Bifrost table name",
            ))
            .into());
        }
    }
    let default_retention = resources.default_retention.take();
    let retention = std::mem::take(&mut resources.retention);
    let authz = platform(&state)?;
    let mut decision = decide(&authz, &caller, &Permission::tenant_create(), tenant).await?;
    let Some(row) = write_resources(
        &mut decision,
        tenant,
        expected_revision.as_uuid(),
        ResourceWrite::Operator(&resources),
    )
    .await
    .map_err(unavailable)?
    else {
        decision.commit().await.map_err(unavailable)?;
        return Err(stale().into());
    };
    let rules = retention
        .iter()
        .map(|rule| (rule.table.clone(), rule.horizon))
        .collect::<Vec<_>>();
    table_expiration::replace_operator_retention(&mut decision, tenant, default_retention, &rules)
        .await
        .map_err(unavailable)?;
    decision.commit().await.map_err(unavailable)?;
    let mut revision = source(row, true)?;
    revision.resources.default_retention = default_retention;
    revision.resources.retention = retention;
    Ok(Json(revision))
}

/// Read one tenant's usage pricing in effect now and the revision scheduled
/// for the next UTC month.
///
/// # Errors
/// Returns a stable Wyrd error without `tenants:read` or when the platform
/// store is unavailable.
#[utoipa::path(
    get,
    path = "/platform/tenants/{tenant_id}/pricing",
    params(("tenant_id" = DataTenantId, Path, description = "Tenant whose pricing to read")),
    responses(
        (status = 200, description = "Pricing in effect now and the next scheduled revision", body = UsagePricingSchedule),
        (status = 400, description = "A path identifier is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant reading not granted (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller))]
async fn read_pricing(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
) -> Result<Json<UsagePricingSchedule>, WyrdErrorResponse> {
    let Path(tenant) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let authz = platform(&state)?;
    let mut decision = decide(&authz, &caller, &Permission::tenant_read(), tenant).await?;
    let rows = usage_pricing_schedule(&mut decision, tenant)
        .await
        .map_err(unavailable)?;
    decision.commit().await.map_err(unavailable)?;
    let now = Utc::now();
    let mut schedule = UsagePricingSchedule::default();
    for row in rows {
        let revision = pricing(row)?;
        if revision.effective_from <= now {
            schedule.current = Some(revision);
        } else {
            schedule.next = Some(revision);
        }
    }
    Ok(Json(schedule))
}

/// Schedule one tenant's usage pricing from the next UTC calendar month,
/// replacing a revision already scheduled for that month; earlier months
/// keep their revisions.
///
/// # Errors
/// Returns a stable Wyrd error for a body that does not decode, without
/// recent proof or `tenants:write`, for no such tenant, or when the platform
/// store is unavailable.
#[utoipa::path(
    put,
    path = "/platform/tenants/{tenant_id}/pricing",
    params(("tenant_id" = DataTenantId, Path, description = "Tenant whose pricing to schedule")),
    request_body = UsagePricingDocument,
    responses(
        (status = 200, description = "The scheduled revision", body = UsagePricingRevision),
        (status = 400, description = "A path identifier is not a valid UUID or the body does not \
          decode (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session or recent proof required \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Tenant administration not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such tenant (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The platform store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(skip(state, caller, body))]
async fn put_pricing(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    tenant_id: Result<Path<DataTenantId>, PathRejection>,
    body: Result<Json<UsagePricingDocument>, JsonRejection>,
) -> Result<Json<UsagePricingRevision>, WyrdErrorResponse> {
    caller.require_recent_proof()?;
    let Path(tenant) = tenant_id.map_err(|rejection| path_rejection(&rejection))?;
    let document = decoded(body)?;
    let authz = platform(&state)?;
    let mut decision = decide(&authz, &caller, &Permission::tenant_create(), tenant).await?;
    if tenant_policy(&mut decision, tenant)
        .await
        .map_err(unavailable)?
        .is_none()
    {
        decision.commit().await.map_err(unavailable)?;
        return Err(no_tenant().into());
    }
    let row = put_usage_pricing(&mut decision, tenant, &document)
        .await
        .map_err(unavailable)?;
    decision.commit().await.map_err(unavailable)?;
    Ok(Json(pricing(row)?))
}

/// The platform authorizer, or the unconfigured-plane error.
///
/// # Errors
/// Returns `ServiceUnavailable` when the deployment has no operator pool.
pub(super) fn platform(state: &PlatformState) -> Result<PlatformAuthorization, WyrdError> {
    Ok(PlatformAuthorization::new(
        operator_pool(state)?,
        Arc::clone(state.bifrost.scribe_outbox()) as _,
    ))
}

/// The deployment's operator pool.
///
/// # Errors
/// Returns `ServiceUnavailable` when no platform control plane is configured.
pub(super) fn operator_pool(state: &PlatformState) -> Result<OperatorPool, WyrdError> {
    state
        .postgres
        .operator_pool()
        .ok_or_else(|| unavailable("platform control plane is not configured"))
}

/// Authorizes `required` on `tenant` and returns the operator transaction
/// the decision is recorded in; the caller writes in it and commits.
///
/// # Errors
/// Returns `PermissionDeniedRbac` for a recorded denial and
/// `ServiceUnavailable` when the transaction fails.
pub(super) async fn decide<'a>(
    authz: &'a PlatformAuthorization,
    caller: &PlatformCaller,
    required: &Permission,
    tenant: DataTenantId,
) -> Result<TenantConn<'a>, WyrdError> {
    authz
        .authorize(
            &caller.context,
            required,
            caller.request_id.as_str(),
            &tenant_resource(tenant),
        )
        .await
        .map_err(|error| match error {
            PlatformAuthzError::Denied { resource, action } => WyrdError::PermissionDeniedRbac {
                message: format!("not authorized for {resource}:{action}"),
                details: json!({ "permission": format!("{resource}:{action}") }),
            },
            PlatformAuthzError::Transaction(error) => unavailable(error),
        })
}

/// Decodes a JSON body or reports where it failed.
///
/// # Errors
/// Returns `Validation` naming the body.
pub(super) fn decoded<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, WyrdError> {
    body.map(|Json(body)| body)
        .map_err(|rejection| WyrdError::Validation {
            message: "the body does not decode as the documented request".to_owned(),
            details: json!({ "field": "body", "reason": rejection.body_text() }),
        })
}

/// A policy validation failure, naming the offending field.
fn invalid(error: TenantPolicyError) -> WyrdError {
    WyrdError::Validation {
        message: error.to_string(),
        details: json!({ "field": error.field, "reason": error.reason }),
    }
}

/// The refusal of a write whose expected revision is no longer effective.
fn stale() -> WyrdError {
    WyrdError::Conflict {
        message: "the tenant policy changed since expected_revision; read it again".to_owned(),
        details: json!({ "field": "expected_revision" }),
    }
}

/// The refusal for a tenant that does not exist.
fn no_tenant() -> WyrdError {
    WyrdError::NotFound {
        message: "no such tenant".to_owned(),
        details: json!({ "resource": "tenant" }),
    }
}

/// Attempts to read one revision's sections before the read gives up as
/// unavailable; each retry follows a policy write committed mid-read.
const SECTION_READ_ATTEMPTS: usize = 3;

/// The tenant's policy row, Gateway governance and retention, all as of one
/// committed revision.
///
/// Every section writer advances the revision in the transaction that
/// changes its section, and each statement here sees every commit before
/// it, so a revision re-read last that still matches the first proves no
/// section changed in between. A write that lands mid-read is retried on
/// the same transaction, which then sees it.
///
/// # Errors
/// Returns `ServiceUnavailable` when the store fails, the tenant has no
/// policy row, or writes keep landing for [`SECTION_READ_ATTEMPTS`] reads.
async fn tenant_sections(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<
    (
        TenantPolicyRow,
        GatewayGovernancePolicy,
        Option<ExpirationHorizon>,
        Vec<(String, Option<ExpirationHorizon>)>,
    ),
    WyrdError,
> {
    for _ in 0..SECTION_READ_ATTEMPTS {
        let row = tenant_policy(conn, tenant)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| unavailable("tenant has no policy row"))?;
        let gateway = load_governance(conn).await?;
        let default = table_expiration::tenant_default(conn)
            .await
            .map_err(unavailable)?;
        let rules = table_expiration::tenant_rules(conn)
            .await
            .map_err(unavailable)?;
        if still_effective(conn, tenant, row.revision).await? {
            return Ok((row, gateway, default, rules));
        }
    }
    Err(unavailable("tenant policy kept changing during the read"))
}

/// The tenant's rules and measurements, the operator's retention ceilings and,
/// where plans are sold, the subscription's current cycle and unpaid renewal, as
/// of one committed revision.
///
/// The statements run together, each on its own operator transaction,
/// and each names the revision its snapshot saw. Every section writer
/// advances the revision in the transaction that changes its section, so
/// equal revisions prove one policy; unequal ones mean a write landed
/// between them, and both are read again.
///
/// # Errors
/// Returns `NotFound` for no such tenant and `ServiceUnavailable` when the
/// store fails or writes keep landing for [`SECTION_READ_ATTEMPTS`] reads.
async fn operator_sections(
    state: &PlatformState,
    tenant: DataTenantId,
) -> Result<
    (
        OperatorPolicyRow,
        table_expiration::OperatorRetention,
        (Option<SubscriptionTerm>, Option<SubscriptionDelinquency>),
    ),
    WyrdError,
> {
    let operator = operator_pool(state)?;
    for _ in 0..SECTION_READ_ATTEMPTS {
        let (row, (revision, retention), subscription) = tokio::try_join!(
            async {
                let mut conn = operator
                    .begin_platform_audited()
                    .await
                    .map_err(unavailable)?;
                operator_policy(&mut conn, tenant)
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(no_tenant)
            },
            async {
                let mut conn = operator
                    .begin_platform_audited()
                    .await
                    .map_err(unavailable)?;
                table_expiration::operator_retention(&mut conn, tenant)
                    .await
                    .map_err(unavailable)
            },
            // Read only where plans are sold.
            async {
                if state.subscriptions.is_none() {
                    return Ok(None);
                }
                let mut conn = operator
                    .begin_platform_audited()
                    .await
                    .map_err(unavailable)?;
                let row = subscriptions::status(&mut conn, tenant)
                    .await
                    .map_err(unavailable)?;
                Ok(row)
            },
        )?;
        if revision == Some(row.entry.revision) {
            if let Some(subscription) = &subscription
                && subscription.policy_revision != row.entry.revision
            {
                continue;
            }
            let term = subscription
                .as_ref()
                .map(super::cycles::term)
                .transpose()?
                .flatten();
            let unpaid = subscription.as_ref().and_then(super::cycles::delinquency);
            return Ok((row, retention, (term, unpaid)));
        }
    }
    Err(unavailable("tenant policy kept changing during the read"))
}

/// Whether `revision` is still the tenant's effective revision.
///
/// # Errors
/// Returns `ServiceUnavailable` when the store fails or the row is gone.
async fn still_effective(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    revision: Uuid,
) -> Result<bool, WyrdError> {
    let row = tenant_policy(conn, tenant)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| unavailable("tenant has no policy row"))?;
    Ok(row.revision == revision)
}

/// A stored revision id.
///
/// # Errors
/// Returns `Internal` when the stored id is not a UUIDv7.
fn revision_id(revision: Uuid) -> Result<TenantPolicyRevisionId, WyrdError> {
    TenantPolicyRevisionId::new(revision).map_err(|error| WyrdError::Internal {
        message: format!("stored tenant policy revision is invalid: {error}"),
        details: json!({}),
    })
}

/// The operator's rules of `row` when `operator`, else the tenant's, at the
/// row's revision.
///
/// # Errors
/// Returns `Internal` for an invalid stored id.
fn source(row: TenantPolicyRow, operator: bool) -> Result<TenantResourcesRevision, WyrdError> {
    let resources = if operator {
        row.operator_resources.0
    } else {
        row.resources.0
    };
    Ok(TenantResourcesRevision {
        tenant_id: DataTenantId::new(row.data_tenant_id).map_err(|error| WyrdError::Internal {
            message: format!("stored tenant id is invalid: {error}"),
            details: json!({}),
        })?,
        revision: revision_id(row.revision)?,
        effective_from: row.effective_from,
        resources,
    })
}

use wyrd_server_auth::tenant_policy::pricing;
