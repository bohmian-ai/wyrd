//! Hosted subscriptions: quoting a paid plan, handing it to the deployment's
//! billing authority once, and applying the terms the authority confirms.
//!
//! The routes exist only on a deployment with a configured authority. A start
//! commits its reservation before the authority is called, so no transaction
//! waits on the network and a crash leaves an operation the same request, a
//! notice or the background pass can finish. Nothing a browser or a notice
//! says is trusted: every settlement comes from the authority's own record,
//! read back over the authenticated connection and compared with the terms
//! Wyrd pinned.
//!
//! No other route, admission decision or worker calls the authority.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use http::{HeaderMap, StatusCode};
use reqwest::Method;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use url::Url;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;
use wyrd_auth_oidc::{ScreenedHttp, read_bounded_body};
use wyrd_runtime::Permission;
use wyrd_server_auth::audit;
use wyrd_server_auth::tenant_policy::unavailable;
use wyrd_server_http::WyrdErrorResponse;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::BrowserSessionView;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::{SubscriptionOperationId, TenantPolicyRevisionId};
use wyrd_spec::subscription::{
    AuthorityOperation, AuthorityOutcome, AuthorityRequest, NOTICE_SIGNATURE_HEADER,
    PendingSubscription, StartSubscriptionRequest, StartSubscriptionResponse, SubscriptionCatalog,
    SubscriptionNotice, SubscriptionStatus, SubscriptionTerm,
};
use wyrd_sql::queries::subscriptions::{
    self, OperationState, Quote, Reservation, Settlement, SubscriptionOperationRow,
};

use super::routes::{decoded, operator_pool};
use crate::state::PlatformState;

/// How often a replica asks the authority about operations still pending, for
/// notices that were lost or arrived while the server was down.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);

/// Pending operations one reconcile statement lists.
const RECONCILE_PAGE: i64 = 64;

/// A deployment's validated billing authority and plan catalog.
///
/// `Debug` prints both secrets redacted.
#[derive(Debug, Clone)]
pub struct BillingSettings {
    /// Origin of the authority's server-to-server API.
    pub authority: Url,
    /// Origin every checkout page must be on.
    pub checkout_origin: Url,
    /// Bearer token Wyrd presents to the authority.
    pub token: SecretString,
    /// Shared key of the authority's notice signatures.
    pub notice_secret: SecretString,
    /// The plans this deployment sells.
    pub catalog: SubscriptionCatalog,
}

/// The deployment's billing authority; present only when configured, which is
/// what makes subscriptions available.
#[derive(Debug)]
pub struct Subscriptions {
    /// Where the authority is and what is sold.
    settings: BillingSettings,
    /// Redirect-refusing client policy for calls to the authority.
    http: ScreenedHttp,
}

impl Subscriptions {
    /// Binds validated settings to the deployment's outbound address policy.
    #[must_use]
    pub const fn new(settings: BillingSettings, http: ScreenedHttp) -> Self {
        Self { settings, http }
    }

    /// Calls the authority about one operation and returns its canonical
    /// record, checked against the terms Wyrd pinned.
    ///
    /// `submit` carries the terms to charge; without it the record is read.
    /// Callers hold no open transaction.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the authority cannot be reached,
    /// refuses the call, or answers with a record that is not this
    /// operation's, which is never applied.
    async fn canonical(
        &self,
        row: &SubscriptionOperationRow,
        submit: Option<&AuthorityRequest>,
    ) -> Result<AuthorityOperation, WyrdError> {
        let url = self
            .settings
            .authority
            .join(&format!("/v1/subscription-operations/{}", row.operation_id))
            .map_err(authority_unavailable)?;
        let client = self
            .http
            .client_for(&url)
            .await
            .map_err(authority_unavailable)?;
        let request = match submit {
            Some(terms) => client.request(Method::PUT, url).json(terms),
            None => client.request(Method::GET, url),
        };
        let response = request
            .bearer_auth(self.settings.token.expose_secret())
            .send()
            .await
            .map_err(authority_unavailable)?;
        if !response.status().is_success() {
            return Err(authority_unavailable(response.status()));
        }
        let body = read_bounded_body(response)
            .await
            .map_err(authority_unavailable)?;
        let record: AuthorityOperation =
            serde_json::from_slice(&body).map_err(authority_unavailable)?;
        if record.operation_id.as_uuid() != row.operation_id
            || record.tenant_id.as_uuid() != row.data_tenant_id
            || record.catalog_revision != row.catalog_revision
            || record.plan != row.plan.0
        {
            tracing::error!(
                operation_id = %row.operation_id,
                "the billing authority answered with terms this operation did not reserve"
            );
            return Err(authority_unavailable("mismatched record"));
        }
        Ok(record)
    }

    /// The record's checkout page, when it is on the configured origin.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` for any other address, so an authority
    /// answer can never send an administrator elsewhere.
    fn checkout_url(&self, record: &AuthorityOperation) -> Result<String, WyrdError> {
        Url::parse(&record.checkout_url)
            .ok()
            .filter(|url| url.origin() == self.settings.checkout_origin.origin())
            .map(String::from)
            .ok_or_else(|| authority_unavailable("the checkout page is on another origin"))
    }

    /// Applies a canonical record to the operation it settles, in one operator
    /// transaction; a pending record and a settled operation change nothing.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails, leaving the
    /// operation pending.
    async fn settle(
        state: &PlatformState,
        tenant: DataTenantId,
        record: &AuthorityOperation,
    ) -> Result<(), WyrdError> {
        let operation = record.operation_id.as_uuid();
        let settlement = Settlement {
            provider_reference: &record.provider_reference,
            version: record.version,
        };
        let operator = operator_pool(state)?;
        let mut conn = operator
            .begin_platform_audited()
            .await
            .map_err(unavailable)?;
        let settled = match record.outcome {
            AuthorityOutcome::Pending => return Ok(()),
            AuthorityOutcome::Confirmed { confirmed_at } => {
                subscriptions::confirm(&mut conn, tenant, operation, settlement, confirmed_at).await
            }
            AuthorityOutcome::Declined => {
                subscriptions::decline(&mut conn, tenant, operation, settlement).await
            }
        }
        .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        if settled {
            tracing::info!(%operation, outcome = ?record.outcome, "subscription operation settled");
        }
        Ok(())
    }

    /// Reads one operation's canonical record and settles it, whatever told
    /// Wyrd to look; an operation already settled asks nothing.
    ///
    /// # Errors
    /// Returns `NotFound` when `tenant` has no such operation and
    /// `ServiceUnavailable` when the store or the authority is unavailable.
    async fn reconcile(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
        operation: Uuid,
    ) -> Result<(), WyrdError> {
        let mut conn = state
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(unavailable)?;
        let row = subscriptions::operation(&mut conn, tenant, operation)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| WyrdError::NotFound {
                message: "no such subscription operation".to_owned(),
                details: json!({ "resource": "subscription_operation" }),
            })?;
        conn.commit().await.map_err(unavailable)?;
        if row.state != OperationState::Pending {
            return Ok(());
        }
        let record = self.canonical(&row, None).await?;
        Self::settle(state, tenant, &record).await
    }

    /// Reconciles every pending operation once, one at a time.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the pending list cannot be read. One
    /// operation's failure is logged and leaves it for the next pass.
    // ponytail: sequential and run by every replica; settling is idempotent, so
    // add a claim only if authority traffic at many replicas matters.
    async fn reconcile_pending(&self, state: &PlatformState) -> Result<(), WyrdError> {
        let operator = operator_pool(state)?;
        let mut after = Uuid::nil();
        loop {
            let page = subscriptions::pending(&operator, after, RECONCILE_PAGE)
                .await
                .map_err(unavailable)?;
            let Some((last, _)) = page.last() else {
                return Ok(());
            };
            after = *last;
            for (tenant, operation) in page {
                let tenant = DataTenantId::new(tenant).map_err(unavailable)?;
                if let Err(error) = self.reconcile(state, tenant, operation).await {
                    tracing::warn!(%operation, %error, "subscription operation is still pending");
                }
            }
        }
    }
}

/// Reconciles pending subscription operations at startup and then every
/// [`RECONCILE_INTERVAL`] until `shutdown`, so a confirmation survives a lost
/// notice and a restart. Returns at once without a billing authority.
pub async fn subscription_reconcile_worker(state: PlatformState, shutdown: CancellationToken) {
    let Some(billing) = state.subscriptions.clone() else {
        return;
    };
    let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            pass = billing.reconcile_pending(&state) => {
                if let Err(error) = pass {
                    tracing::warn!(%error, "subscription reconcile pass failed");
                }
            }
        }
    }
}

impl PlatformState {
    /// `view` stating whether its principal can manage a hosted subscription
    /// here, which is how the console learns to ask for one.
    #[must_use]
    pub(crate) fn offering_billing(&self, mut view: BrowserSessionView) -> BrowserSessionView {
        // The names `policy:write` is held under; an administrator's grant is
        // reported as `wildcard:wildcard`.
        view.hosted_billing = self.subscriptions.is_some()
            && view.permissions.iter().any(|name| {
                matches!(
                    name.split_once(':'),
                    Some(("policy" | "wildcard", "write" | "wildcard"))
                )
            });
        view
    }
}

/// Tenant subscription routes for the `/v1` tenant mount; empty without a
/// billing authority.
pub fn subscription_router(state: PlatformState) -> OpenApiRouter<()> {
    if state.subscriptions.is_none() {
        return OpenApiRouter::new();
    }
    OpenApiRouter::new()
        .routes(routes!(read_subscription, start_subscription))
        .with_state(state)
}

/// The authority's signed notice route, outside the tenant mount because the
/// signature authenticates it; empty without a billing authority.
pub fn subscription_notice_router(state: PlatformState) -> OpenApiRouter<()> {
    if state.subscriptions.is_none() {
        return OpenApiRouter::new();
    }
    OpenApiRouter::new()
        .routes(routes!(notice))
        .with_state(state)
}

/// Read the caller workspace's subscription and the plans it can start.
///
/// Answers from locally confirmed terms in one statement; the billing
/// authority is never asked.
///
/// # Errors
/// Returns a stable Wyrd error without `policy:write` or when the store is
/// unavailable.
#[utoipa::path(
    get,
    path = "/tenant/subscription",
    responses(
        (status = 200, description = "The confirmed term, the pending change and the plans on offer", body = SubscriptionStatus),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The policy store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.subscription.read"))]
async fn read_subscription(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<SubscriptionStatus>, WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_write(),
        "tenant.subscription.read",
        "tenant_policy",
    )?;
    let billing = configured(&state)?;
    let tenant = caller.data_tenant_id;
    let mut conn = state
        .postgres
        .tenant_conn(tenant)
        .await
        .map_err(unavailable)?;
    let row = subscriptions::status(&mut conn, tenant)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| unavailable("tenant has no policy row"))?;
    conn.commit().await.map_err(unavailable)?;
    let catalog = &billing.settings.catalog;
    Ok(Json(SubscriptionStatus {
        policy_revision: stored(TenantPolicyRevisionId::new(row.policy_revision))?,
        catalog_revision: catalog.revision.clone(),
        plans: if row.pending.is_none() && row.term.is_none() {
            catalog.plans.clone()
        } else {
            Vec::new()
        },
        term: row.term.map(term).transpose()?,
        pending: row.pending.map(pending).transpose()?,
    }))
}

/// Start the caller workspace's first paid term: reserve the quoted terms,
/// then hand them to the billing authority and return its checkout page.
///
/// The workspace keeps its current terms until the authority confirms payment.
/// The same request, sent again by any administrator, continues the same
/// operation, so a timeout never charges twice.
///
/// # Errors
/// Returns a stable Wyrd error for an invalid body, without `policy:write`,
/// when the quote is out of date, another change is pending, the workspace is
/// already subscribed or this request already settled, or when the store or
/// the authority is unavailable.
#[utoipa::path(
    post,
    path = "/tenant/subscription",
    request_body = StartSubscriptionRequest,
    responses(
        (status = 201, description = "The reserved operation and its checkout page", body = StartSubscriptionResponse),
        (status = 400, description = "The body does not decode, or the request id names a \
          different quote (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "The quote is out of date, another change is pending, the \
          workspace is already subscribed, or the operation already settled; read the \
          subscription again (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The policy store or the billing authority is unavailable; \
          send the same request again (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.subscription.start"))]
async fn start_subscription(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<StartSubscriptionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<StartSubscriptionResponse>), WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_write(),
        "tenant.subscription.start",
        "tenant_policy",
    )?;
    let request = decoded(body)?;
    let billing = configured(&state)?;
    let tenant = caller.data_tenant_id;
    let (slug, _) = state
        .postgres
        .wyrd()
        .tenant_directory_entry(tenant)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| unavailable("tenant is not in the directory"))?;
    let return_url = state
        .auth
        .public_origin
        .join(&format!("/t/{slug}/settings/usage"))
        .map_err(unavailable)?;
    let catalog = &billing.settings.catalog;
    let mut conn = state
        .postgres
        .tenant_conn(tenant)
        .await
        .map_err(unavailable)?;
    let reservation = subscriptions::reserve(
        &mut conn,
        tenant,
        Quote {
            request_id: request.request_id,
            principal: caller.principal.id.as_uuid(),
            expected_revision: request.expected_revision.as_uuid(),
            catalog_revision: &request.catalog_revision,
            plan_name: &request.plan,
            plan: catalog
                .plan(&request.plan)
                .filter(|_| request.catalog_revision == catalog.revision),
        },
    )
    .await
    .map_err(unavailable)?;
    // The reservation outlives this request from here, and no transaction is
    // open while the authority is called.
    conn.commit().await.map_err(unavailable)?;
    let row = match reservation {
        Reservation::Pending(row) => *row,
        Reservation::Settled => return Err(settled().into()),
        Reservation::Busy => {
            return Err(conflict("pending", "another plan change is waiting for payment").into());
        }
        Reservation::Subscribed => {
            return Err(conflict("term", "the workspace already has a paid plan").into());
        }
        Reservation::Stale => {
            return Err(conflict(
                "expected_revision",
                "the policy or the plan catalog changed since this quote",
            )
            .into());
        }
        Reservation::Reused => {
            return Err(WyrdError::Validation {
                message: "request_id already names a different quote".to_owned(),
                details: json!({ "field": "request_id" }),
            }
            .into());
        }
    };
    let record = billing
        .canonical(
            &row,
            Some(&AuthorityRequest {
                tenant_id: tenant,
                catalog_revision: row.catalog_revision.clone(),
                plan: row.plan.0.clone(),
                return_url: return_url.into(),
            }),
        )
        .await?;
    if record.outcome != AuthorityOutcome::Pending {
        Subscriptions::settle(&state, tenant, &record).await?;
        return Err(settled().into());
    }
    Ok((
        StatusCode::CREATED,
        Json(StartSubscriptionResponse {
            operation_id: record.operation_id,
            checkout_url: billing.checkout_url(&record)?,
        }),
    ))
}

/// Accept the billing authority's signed notice that an operation changed and
/// settle it from the authority's own record.
///
/// Repeated, late and reordered notices are safe: the notice names an
/// operation and nothing else.
///
/// # Errors
/// Returns a stable Wyrd error for a missing or wrong signature, a malformed
/// body, an unknown operation, or when the store or the authority is
/// unavailable, after which the authority sends the notice again.
#[utoipa::path(
    post,
    path = "/billing/notices",
    request_body = SubscriptionNotice,
    params(("x-wyrd-billing-signature" = String, Header, description = "Lowercase hex HMAC-SHA256 \
        of the raw body under the deployment's notice secret")),
    responses(
        (status = 204, description = "The operation is settled, or the authority still reports it pending"),
        (status = 400, description = "The body is not a notice (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The signature does not verify \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 404, description = "The workspace has no such operation \
          (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The policy store or the billing authority is unavailable; \
          send the notice again (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    security(()),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.subscription.notice"))]
async fn notice(
    State(state): State<PlatformState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, WyrdErrorResponse> {
    let billing = configured(&state)?;
    let signed = headers
        .get(NOTICE_SIGNATURE_HEADER)
        .and_then(|tag| hex::decode(tag.as_bytes()).ok())
        .is_some_and(|tag| {
            wyrd_crypt::verify_hmac_sha256(
                billing.settings.notice_secret.expose_secret().as_bytes(),
                &body,
                &tag,
            )
        });
    if !signed {
        return Err(WyrdError::Unauthenticated {
            message: "the notice signature does not verify".to_owned(),
            details: json!({ "header": NOTICE_SIGNATURE_HEADER }),
        }
        .into());
    }
    let notice: SubscriptionNotice =
        serde_json::from_slice(&body).map_err(|_| WyrdError::Validation {
            message: "the body is not a subscription notice".to_owned(),
            details: json!({ "field": "body" }),
        })?;
    billing
        .reconcile(&state, notice.tenant_id, notice.operation_id.as_uuid())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The deployment's billing authority.
///
/// # Errors
/// Returns `ServiceUnavailable` without one, which no mounted route reaches.
fn configured(state: &PlatformState) -> Result<Arc<Subscriptions>, WyrdError> {
    state
        .subscriptions
        .clone()
        .ok_or_else(|| unavailable("no billing authority is configured"))
}

/// A confirmed operation as the term it granted.
///
/// # Errors
/// Returns `Internal` when the stored row is not a confirmed term.
fn term(row: SubscriptionOperationRow) -> Result<SubscriptionTerm, WyrdError> {
    let (Some(starts_at), Some(ends_at)) = (row.starts_at, row.ends_at) else {
        return Err(WyrdError::Internal {
            message: "stored subscription term has no dates".to_owned(),
            details: json!({}),
        });
    };
    Ok(SubscriptionTerm {
        operation_id: stored(SubscriptionOperationId::new(row.operation_id))?,
        plan: row.plan.0,
        starts_at,
        ends_at,
    })
}

/// A pending operation with the quote that continues it.
///
/// # Errors
/// Returns `Internal` when a stored id is invalid.
fn pending(row: SubscriptionOperationRow) -> Result<PendingSubscription, WyrdError> {
    Ok(PendingSubscription {
        operation_id: stored(SubscriptionOperationId::new(row.operation_id))?,
        request_id: row.request_id,
        plan: row.plan.0,
        catalog_revision: row.catalog_revision,
        expected_revision: stored(TenantPolicyRevisionId::new(row.expected_revision))?,
        created_at: row.created_at,
    })
}

/// A stored identifier.
///
/// # Errors
/// Returns `Internal` when the stored value is not a valid id.
fn stored<T, E: std::fmt::Display>(id: Result<T, E>) -> Result<T, WyrdError> {
    id.map_err(|error| WyrdError::Internal {
        message: format!("stored subscription identifier is invalid: {error}"),
        details: json!({}),
    })
}

/// The refusal of a start whose operation already settled.
fn settled() -> WyrdError {
    conflict("request_id", "this request already settled")
}

/// A start the workspace's current subscription refuses, naming why.
fn conflict(field: &'static str, reason: &'static str) -> WyrdError {
    WyrdError::Conflict {
        message: format!("{reason}; read the subscription again"),
        details: json!({ "field": field }),
    }
}

/// The authority could not answer; nothing was charged or granted by this
/// call, and repeating it is safe.
fn authority_unavailable(error: impl std::fmt::Display) -> WyrdError {
    tracing::warn!(%error, "billing authority call failed");
    WyrdError::ServiceUnavailable {
        message: "the billing service is unavailable; your current plan is unchanged".to_owned(),
        details: json!({ "dependency": "billing" }),
    }
}
