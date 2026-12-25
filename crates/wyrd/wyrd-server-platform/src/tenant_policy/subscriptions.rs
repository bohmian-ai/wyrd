//! Hosted subscriptions: quoting a plan, handing it to the deployment's billing
//! authority once, applying the terms the authority confirms, and renewing,
//! measuring and invoicing every cycle after that in the background.
//!
//! The routes exist only on a deployment with a configured authority. A start
//! commits its reservation before the authority is called, so no transaction
//! waits on the network and a crash leaves an operation the same request, a
//! notice or the background pass can finish. Nothing a browser or a notice
//! says is trusted: every settlement comes from the authority's own record,
//! read back over the authenticated connection and compared with the terms
//! Wyrd pinned.
//!
//! No other route, admission decision or worker calls the authority. A cycle
//! renews on its anniversary whether or not the authority answers.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use chrono::{DateTime, TimeDelta, Utc};
use http::{HeaderMap, StatusCode};
use reqwest::Method;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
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
use wyrd_server_http::{TenantKey, WyrdErrorResponse};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::BrowserSessionView;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::{SubscriptionOperationId, TenantPolicyRevisionId};
use wyrd_spec::subscription::{
    AuthorityCredit, AuthorityInvoice, AuthorityOperation, AuthorityOutcome, AuthorityReceipt,
    AuthorityRequest, BillingReceipt, ChangeSubscriptionRequest, ChangeSubscriptionResponse,
    CycleUsage, NOTICE_SIGNATURE_HEADER, PendingSubscription, SubscriptionCatalog,
    SubscriptionChange, SubscriptionCheckout, SubscriptionNotice, SubscriptionPlan,
    SubscriptionStatus,
};
use wyrd_sql::queries::subscriptions::{
    self, Decision, OperationState, Payment, Quote, Reservation, Settlement, SubscriptionCycleRow,
    SubscriptionOperationRow,
};
use wyrd_sql::queries::workspace_deletions::{self as deletions, DeletionState};

use super::cycles;
use super::routes::{decoded, operator_pool};
use crate::state::PlatformState;

/// How often a replica asks the authority about operations still pending, for
/// notices that were lost or arrived while the server was down.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);

/// Workspaces one reconcile statement lists.
const RECONCILE_PAGE: i64 = 64;

/// How long one pass holds a due cycle before another may take it over.
const CYCLE_LEASE: Duration = Duration::from_mins(5);

/// Longest a monthly cycle runs, which finds the cycle before another.
const LONGEST_CYCLE: TimeDelta = TimeDelta::days(31);

/// Measures the bytes a workspace accepted between consecutive instants, as the
/// usage owner counts them.
pub type SubscriptionMeter = Arc<
    dyn Fn(
            DataTenantId,
            Vec<DateTime<Utc>>,
        ) -> Pin<Box<dyn Future<Output = Result<CycleUsage, WyrdError>> + Send>>
        + Send
        + Sync,
>;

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

    /// The plan a workspace moves to when it stops paying.
    #[must_use]
    pub const fn free_plan(&self) -> &SubscriptionPlan {
        &self.settings.catalog.free
    }

    /// Calls the authority at `path`: a `PUT` of `submit`, or a `GET` without
    /// it. Callers hold no open transaction.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the authority cannot be reached,
    /// refuses the call, or its answer does not decode.
    async fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        submit: Option<&(impl Serialize + Sync)>,
    ) -> Result<T, WyrdError> {
        let url = self
            .settings
            .authority
            .join(path)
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
        serde_json::from_slice(&body).map_err(authority_unavailable)
    }

    /// Hands one invoice or credit to the authority and returns its receipt.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` like [`Self::call`], and when the receipt is
    /// for another document, workspace or amount.
    async fn deliver(
        &self,
        path: &str,
        document: &(impl Serialize + Sync),
        expected: (Uuid, DataTenantId, &wyrd_spec::accounting::Decimal),
    ) -> Result<BillingReceipt, WyrdError> {
        let receipt: AuthorityReceipt = self.call(path, Some(document)).await?;
        if (receipt.document_id, receipt.tenant_id, &receipt.amount) != expected {
            tracing::error!(document = %expected.0, "the billing authority acknowledged another document");
            return Err(authority_unavailable("mismatched receipt"));
        }
        Ok(BillingReceipt {
            provider_reference: receipt.provider_reference,
            tax: receipt.tax,
            total: receipt.total,
            paid_at: receipt.paid_at,
        })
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
        let path = format!("/v1/subscription-operations/{}", row.operation_id);
        let record: AuthorityOperation = self.call(&path, submit).await?;
        if record.operation_id.as_uuid() != row.operation_id
            || record.tenant_id.as_uuid() != row.data_tenant_id
            || record.catalog_revision != row.catalog_revision
            || record.plan != row.plan.0
            || record.amount_due != row.quoted().amount_due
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
                let payment = Payment {
                    confirmed_at,
                    tax: record.tax.clone(),
                    total: record.total.clone(),
                };
                subscriptions::confirm(&mut conn, tenant, operation, settlement, &payment).await
            }
            AuthorityOutcome::Declined => {
                subscriptions::decline(&mut conn, tenant, operation, settlement).await
            }
        }
        .map_err(unavailable)?;
        // A payment that lands after a deletion was requested still buys its
        // period, but never the next one.
        if settled
            && let Some(billing) = &state.subscriptions
            && let Some((deletion, _)) = deletions::deletion(&operator, tenant)
                .await
                .map_err(unavailable)?
            && deletion.state != DeletionState::Restored
        {
            subscriptions::stop_renewal(
                &mut conn,
                tenant,
                deletion.requested_by,
                billing.free_plan(),
            )
            .await
            .map_err(unavailable)?;
        }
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

impl Subscriptions {
    /// Renews, measures and bills every workspace with a due cycle, one at a
    /// time. The claim keeps other replicas off the same cycles.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the due list cannot be read. One
    /// workspace's failure is logged and leaves its cycles due again after
    /// [`CYCLE_LEASE`].
    async fn reconcile_cycles(
        &self,
        state: &PlatformState,
        meter: &SubscriptionMeter,
    ) -> Result<(), WyrdError> {
        let operator = operator_pool(state)?;
        let mut after = Uuid::nil();
        loop {
            let page = subscriptions::due(&operator, after, RECONCILE_PAGE)
                .await
                .map_err(unavailable)?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = *last;
            for tenant in page {
                let tenant = DataTenantId::new(tenant).map_err(unavailable)?;
                if let Err(error) = self.reconcile_workspace(state, meter, tenant).await {
                    tracing::warn!(%tenant, %error, "subscription cycle was not reconciled");
                }
            }
        }
    }

    /// Renews `tenant`'s subscription up to now, then measures and bills each
    /// due cycle, oldest first. No transaction is open while usage is measured
    /// or the authority is called.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails and `Internal` for a
    /// stored cycle without terms.
    async fn reconcile_workspace(
        &self,
        state: &PlatformState,
        meter: &SubscriptionMeter,
        tenant: DataTenantId,
    ) -> Result<(), WyrdError> {
        let operator = operator_pool(state)?;
        let mut conn = operator
            .begin_platform_audited()
            .await
            .map_err(unavailable)?;
        let claimed = subscriptions::claim(&mut conn, tenant, CYCLE_LEASE)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        for cycle in claimed {
            let mut bounds: Vec<_> = cycle
                .segments
                .iter()
                .map(|segment| segment.effective_at)
                .collect();
            bounds.push(cycle.ends_at);
            // What cannot be measured is withheld, never guessed; the rest of
            // the cycle is still settled.
            let measured = match meter(tenant, bounds).await {
                Ok(measured) => Some(measured),
                Err(error) => {
                    tracing::warn!(%tenant, %error, "subscription usage was not measured");
                    None
                }
            };
            let settled = self
                .settle_cycle(state, tenant, &cycle, |fresh| {
                    if let Some(measured) = &measured
                        && fresh.segments == cycle.segments
                    {
                        fresh.usage = Some(sqlx::types::Json(measured.clone()));
                    }
                })
                .await?;
            if cycles::open(&settled).next().is_none() {
                continue;
            }
            let receipts = self.deliver_open(tenant, &settled).await;
            self.settle_cycle(state, tenant, &settled, |fresh| {
                for (id, receipt) in &receipts {
                    if let Some(invoice) = &mut fresh.invoice
                        && invoice.invoice_id == *id
                    {
                        invoice.receipt = Some(receipt.clone());
                    }
                    for credit in fresh.credits.iter_mut().filter(|c| c.credit_id == *id) {
                        credit.receipt = Some(receipt.clone());
                    }
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Applies `change` to the stored state of `cycle` under the workspace's
    /// lock, bills it as far as the time allows, and returns what was stored.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails or the cycle is gone,
    /// and `Internal` for a stored cycle without terms.
    async fn settle_cycle(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
        cycle: &SubscriptionCycleRow,
        change: impl FnOnce(&mut SubscriptionCycleRow) + Send,
    ) -> Result<SubscriptionCycleRow, WyrdError> {
        let operator = operator_pool(state)?;
        let mut conn = operator
            .begin_platform_audited()
            .await
            .map_err(unavailable)?;
        let (now, mut found) =
            subscriptions::lock_cycles(&mut conn, tenant, cycle.starts_at - LONGEST_CYCLE)
                .await
                .map_err(unavailable)?;
        let index = found
            .iter()
            .position(|found| found.starts_at == cycle.starts_at)
            .ok_or_else(|| unavailable("the subscription cycle was replaced"))?;
        let mut fresh = found.remove(index);
        change(&mut fresh);
        let previous = index.checked_sub(1).and_then(|index| found.get(index));
        let next = cycles::settle(&mut fresh, previous, found.get(index), now)?;
        subscriptions::save(&mut conn, &fresh, next)
            .await
            .map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        Ok(fresh)
    }

    /// Hands every open document of `cycle` to the authority, the invoice before
    /// its credits, and returns the current receipts; one it already accepted
    /// only answers whether it was paid since. A failure is logged and leaves
    /// the rest for the next pass, under the same identities.
    async fn deliver_open(
        &self,
        tenant: DataTenantId,
        cycle: &SubscriptionCycleRow,
    ) -> Vec<(Uuid, BillingReceipt)> {
        let mut receipts = Vec::new();
        let Some(invoice) = &cycle.invoice else {
            return receipts;
        };
        for id in cycles::open(cycle) {
            let delivered = if id == invoice.invoice_id {
                let document = AuthorityInvoice {
                    tenant_id: tenant,
                    currency: invoice.currency.clone(),
                    lines: invoice.lines.clone(),
                    subtotal: invoice.subtotal.clone(),
                };
                let path = format!("/v1/invoices/{id}");
                self.deliver(&path, &document, (id, tenant, &invoice.subtotal))
                    .await
            } else if let Some(credit) = cycle.credits.iter().find(|c| c.credit_id == id) {
                let document = AuthorityCredit {
                    tenant_id: tenant,
                    invoice_id: invoice.invoice_id,
                    currency: invoice.currency.clone(),
                    amount: credit.amount.clone(),
                };
                let path = format!("/v1/credits/{id}");
                self.deliver(&path, &document, (id, tenant, &credit.amount))
                    .await
            } else {
                continue;
            };
            match delivered {
                Ok(receipt) => receipts.push((id, receipt)),
                Err(error) => {
                    tracing::warn!(%tenant, document = %id, %error, "billing document waits for the authority");
                    break;
                }
            }
        }
        receipts
    }
}

/// Reconciles every pending payment, then renews, measures and bills every due
/// cycle, once. Does nothing without a billing authority.
///
/// # Errors
/// Returns `ServiceUnavailable` when the store cannot list the work.
pub async fn reconcile_subscriptions(
    state: &PlatformState,
    meter: &SubscriptionMeter,
) -> Result<(), WyrdError> {
    let Some(billing) = state.subscriptions.clone() else {
        return Ok(());
    };
    // Payments first: a confirmed upgrade belongs in the cycle it was paid in
    // before that cycle is billed.
    let payments = billing.reconcile_pending(state).await;
    billing.reconcile_cycles(state, meter).await?;
    payments
}

/// Runs [`reconcile_subscriptions`] at startup and then every
/// [`RECONCILE_INTERVAL`] until `shutdown`, so confirmations survive a lost
/// notice and renewals survive a restart. `meter` measures ingress. Returns at
/// once without a billing authority.
pub async fn subscription_reconcile_worker(
    state: PlatformState,
    meter: SubscriptionMeter,
    shutdown: CancellationToken,
) {
    if state.subscriptions.is_none() {
        return;
    }
    let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            pass = reconcile_subscriptions(&state, &meter) => {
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
        .routes(routes!(read_subscription, change_subscription))
        .routes(routes!(undo_scheduled_change))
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

/// Read the caller workspace's subscription and the plans it can move to, each
/// with its price now, limits and consequences.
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
        (status = 200, description = "The current cycle with its use and charges, any pending or scheduled change, the latest invoice, and the plans on offer", body = SubscriptionStatus),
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
    let previous = row.cycles.get(1);
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(Json(SubscriptionStatus {
        policy_revision: stored(TenantPolicyRevisionId::new(row.policy_revision))?,
        catalog_revision: catalog.revision.clone(),
        quoted_at: row.read_at,
        offers: cycles::offers(catalog, &row)?,
        term: cycles::term(&row)?,
        invoice: previous.and_then(|cycle| cycle.invoice.as_ref().map(|invoice| invoice.0.clone())),
        credits: previous.map_or_else(Vec::new, |cycle| cycle.credits.0.clone()),
        // Once the next invoice carries it, its line shows it instead.
        undercharge: previous
            .filter(|_| row.cycle().is_some_and(|cycle| cycle.invoice.is_none()))
            .and_then(|cycle| cycle.undercharge.as_ref().map(|short| short.0.clone())),
        limits: cycles::limits(&row, None),
        members: u32::try_from(row.members).unwrap_or(u32::MAX),
        standalone_bytes: row.standalone_bytes.map(count),
        pending: row.pending.map(|row| pending(row.0)).transpose()?,
    }))
}

/// Move the caller workspace to another plan at the quoted price.
///
/// A dearer plan is reserved, handed to the billing authority and answered with
/// its checkout page; the workspace keeps its current terms until the authority
/// confirms payment. A cheaper plan, or the free one, is scheduled for the end
/// of the cycle without asking the authority. The same request, sent again by
/// any administrator, continues the same change, so a timeout never charges
/// twice.
///
/// # Errors
/// Returns a stable Wyrd error for an invalid body, without `policy:write`,
/// when the quote is out of date, a shorter retention is not acknowledged,
/// another change is pending or scheduled, or this request already settled, or
/// when the store or the authority is unavailable.
#[utoipa::path(
    post,
    path = "/tenant/subscription",
    request_body = ChangeSubscriptionRequest,
    responses(
        (status = 201, description = "The checkout page to confirm the change on, or none for a \
          change scheduled for the end of the cycle", body = ChangeSubscriptionResponse),
        (status = 400, description = "The body does not decode, the request id names a different \
          quote, or a shorter retention is not acknowledged (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "The quote is out of date, another change is pending or \
          scheduled, or this request already settled; read the subscription again \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The policy store or the billing authority is unavailable; \
          send the same request again (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.subscription.change"))]
async fn change_subscription(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<ChangeSubscriptionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ChangeSubscriptionResponse>), WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_write(),
        "tenant.subscription.change",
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
    let quote = Quote {
        request_id: request.request_id,
        principal: caller.principal.id.as_uuid(),
        expected_revision: request.expected_revision.as_uuid(),
        catalog_revision: &request.catalog_revision,
        plan_name: &request.plan,
        quoted_at: request.quoted_at,
    };
    let offered = catalog
        .plan(&request.plan)
        .filter(|_| request.catalog_revision == catalog.revision);
    let mut refused = None;
    let reservation = subscriptions::reserve(&mut conn, tenant, quote, |row| {
        let Some(plan) = offered else {
            return Decision::Stale;
        };
        let terms = match cycles::accepted_quote(row, plan, request.quoted_at) {
            Ok(Some(terms)) => terms,
            Ok(None) => return Decision::Stale,
            Err(error) => {
                refused = Some(error);
                return Decision::Stale;
            }
        };
        if !request.acknowledge_shorter_retention && cycles::shorter_retention(row, plan).is_some()
        {
            refused = Some(WyrdError::Validation {
                message: "this plan keeps data for a shorter time, so older data may be \
                          permanently removed; acknowledge that to continue"
                    .to_owned(),
                details: json!({ "field": "acknowledge_shorter_retention" }),
            });
            return Decision::Stale;
        }
        match terms.change {
            SubscriptionChange::Start | SubscriptionChange::Upgrade => Decision::Pay(plan, terms),
            SubscriptionChange::Downgrade | SubscriptionChange::Cancel => Decision::Schedule(plan),
        }
    })
    .await
    .map_err(unavailable)?;
    if let Some(refused) = refused {
        return Err(refused.into());
    }
    // The reservation outlives this request from here, and no transaction is
    // open while the authority is called.
    conn.commit().await.map_err(unavailable)?;
    let unpaid = (
        StatusCode::CREATED,
        Json(ChangeSubscriptionResponse { checkout: None }),
    );
    let row = match reservation {
        Reservation::Pending(row) => *row,
        Reservation::Settled => return Err(settled().into()),
        Reservation::Schedule(plan) => {
            let operator = operator_pool(&state)?;
            let mut conn = operator
                .begin_platform_audited()
                .await
                .map_err(unavailable)?;
            let scheduled = subscriptions::schedule(&mut conn, tenant, quote, plan)
                .await
                .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            if !scheduled {
                return Err(stale().into());
            }
            return Ok(unpaid);
        }
        Reservation::Scheduled => return Ok(unpaid),
        Reservation::Busy => {
            return Err(conflict("pending", "another plan change is pending or scheduled").into());
        }
        Reservation::Stale => return Err(stale().into()),
        Reservation::Reused => {
            return Err(WyrdError::Validation {
                message: "request_id already names a different quote".to_owned(),
                details: json!({ "field": "request_id" }),
            }
            .into());
        }
    };
    let terms = row.quoted();
    let record = billing
        .canonical(
            &row,
            Some(&AuthorityRequest {
                tenant_id: tenant,
                catalog_revision: row.catalog_revision.clone(),
                plan: row.plan.0.clone(),
                amount_due: terms.amount_due,
                expires_at: terms.expires_at,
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
        Json(ChangeSubscriptionResponse {
            checkout: Some(SubscriptionCheckout {
                operation_id: record.operation_id,
                url: billing.checkout_url(&record)?,
            }),
        }),
    ))
}

/// Drop one scheduled change for the end of the caller workspace's cycle. The cycle keeps its plan, dates, use and allowance; nothing is
/// charged. A change another administrator scheduled since is never dropped.
///
/// # Errors
/// Returns a stable Wyrd error without `policy:write`, when that change already
/// applied, was dropped or was replaced, or when the store is unavailable.
#[utoipa::path(
    delete,
    path = "/tenant/subscription/scheduled/{schedule_id}",
    params(("schedule_id" = Uuid, Path, description = "The scheduled change's schedule_id, as the \
        subscription read shows it")),
    responses(
        (status = 204, description = "That change is no longer scheduled"),
        (status = 400, description = "The schedule id is not a UUID (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "That change is not the scheduled one any more; read the subscription again \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The policy store is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.subscription.undo"))]
async fn undo_scheduled_change(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, Uuid)>, PathRejection>,
) -> Result<StatusCode, WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_write(),
        "tenant.subscription.undo",
        "tenant_policy",
    )?;
    let Path((_, schedule_id)) = path.map_err(|_| WyrdError::Validation {
        message: "schedule_id is not a UUID".to_owned(),
        details: json!({ "field": "schedule_id" }),
    })?;
    let operator = operator_pool(&state)?;
    let mut conn = operator
        .begin_platform_audited()
        .await
        .map_err(unavailable)?;
    let undone = subscriptions::undo(&mut conn, caller.data_tenant_id, schedule_id)
        .await
        .map_err(unavailable)?;
    conn.commit().await.map_err(unavailable)?;
    if undone {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(conflict("schedule_id", "this change is not scheduled any more").into())
    }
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

/// A pending operation with the quote that continues it.
///
/// # Errors
/// Returns `Internal` when a stored id is invalid.
fn pending(row: SubscriptionOperationRow) -> Result<PendingSubscription, WyrdError> {
    Ok(PendingSubscription {
        quote: row.quoted(),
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

/// The refusal of a quote that no longer holds.
fn stale() -> WyrdError {
    conflict(
        "expected_revision",
        "the policy, the plan catalog or the billing cycle changed since this quote",
    )
}

/// The refusal of a change whose operation already settled.
fn settled() -> WyrdError {
    conflict("request_id", "this request already settled")
}

/// A change the workspace's current subscription refuses, naming why.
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
