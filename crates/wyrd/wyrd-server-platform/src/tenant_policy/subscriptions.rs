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
//! renews on its anniversary whether or not the authority answers. Only the
//! authority's own word that collecting a renewal failed starts the unpaid
//! clock, and only its fresh word that the invoice is still unpaid restricts or
//! closes a workspace; [`cycles::follow`] holds those rules.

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
use wyrd_auth::mail::EmailAddress;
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
    AuthorityCredit, AuthorityInvoice, AuthorityOperation, AuthorityOutcome, AuthorityPortal,
    AuthorityPortalRequest, AuthorityReceipt, AuthorityRequest, BillingPortalResponse,
    BillingReceipt, ChangeSubscriptionRequest, ChangeSubscriptionResponse, CycleCorrection,
    CycleDelinquency, CycleUsage, DelinquencyStage, IssuedLine, NOTICE_SIGNATURE_HEADER,
    PendingSubscription, SubscriptionCatalog, SubscriptionChange, SubscriptionCheckout,
    SubscriptionNotice, SubscriptionPlan, SubscriptionStatus,
};
use wyrd_sql::queries::auth::contacts::billing_contacts;
use wyrd_sql::queries::subscriptions::{
    self, Decision, OperationState, Payment, Quote, Reservation, Settlement, SubscriptionCycleRow,
    SubscriptionOperationRow,
};
use wyrd_sql::queries::tenant_policies::advance;
use wyrd_sql::queries::workspace_deletions as deletions;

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
    /// it, which is `None` for a record the authority does not have. Callers hold
    /// no open transaction.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the authority cannot be reached,
    /// refuses the call, or its answer does not decode.
    async fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        submit: Option<&(impl Serialize + Sync)>,
    ) -> Result<Option<T>, WyrdError> {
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
        if submit.is_none() && response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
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
        let receipt: AuthorityReceipt = self
            .call(path, Some(document))
            .await?
            .ok_or_else(|| authority_unavailable("no receipt"))?;
        if (receipt.document_id, receipt.tenant_id, &receipt.amount) != expected {
            tracing::error!(document = %expected.0, "the billing authority acknowledged another document");
            return Err(authority_unavailable("mismatched receipt"));
        }
        Ok(BillingReceipt {
            provider_reference: receipt.provider_reference,
            tax: receipt.tax,
            total: receipt.total,
            paid_at: receipt.paid_at,
            failed_at: receipt.failed_at,
        })
    }

    /// Calls the authority about one operation and returns its canonical
    /// record, checked against the terms Wyrd pinned. Those lock an upgrade's
    /// price only until its quote expires, so a payment from then on breaks them.
    ///
    /// `submit` hands over those terms, returning the browser to its page;
    /// without it the record is read, and is `None` when the authority never
    /// received the operation. Callers hold no open transaction.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the authority cannot be reached,
    /// refuses the call, or answers with a record that breaks this
    /// operation's terms, which is never applied.
    async fn canonical(
        &self,
        row: &SubscriptionOperationRow,
        submit: Option<Url>,
    ) -> Result<Option<AuthorityOperation>, WyrdError> {
        let path = format!("/v1/subscription-operations/{}", row.operation_id);
        let terms = row.quoted();
        let request = match submit {
            Some(return_url) => Some(AuthorityRequest {
                tenant_id: DataTenantId::new(row.data_tenant_id).map_err(unavailable)?,
                catalog_revision: row.catalog_revision.clone(),
                plan: row.plan.0.clone(),
                amount_due: terms.amount_due.clone(),
                expires_at: terms.expires_at,
                return_url: return_url.into(),
            }),
            None => None,
        };
        let Some(record) = self
            .call::<AuthorityOperation>(&path, request.as_ref())
            .await?
        else {
            return Ok(None);
        };
        let late = terms.change == SubscriptionChange::Upgrade
            && matches!(record.outcome, AuthorityOutcome::Confirmed { confirmed_at }
                if terms.expires_at.is_some_and(|deadline| confirmed_at >= deadline));
        if late
            || record.operation_id.as_uuid() != row.operation_id
            || record.tenant_id.as_uuid() != row.data_tenant_id
            || record.catalog_revision != row.catalog_revision
            || record.plan != row.plan.0
            || record.amount_due != terms.amount_due
        {
            tracing::error!(
                operation_id = %row.operation_id,
                "the billing authority answered with terms this operation did not reserve"
            );
            return Err(authority_unavailable("mismatched record"));
        }
        Ok(Some(record))
    }

    /// `page`, a checkout or portal the authority answered with, when it is on
    /// the configured origin.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` for any other address, so an authority
    /// answer can never send an administrator elsewhere.
    fn hosted_page(&self, page: &str) -> Result<String, WyrdError> {
        Url::parse(page)
            .ok()
            .filter(|url| url.origin() == self.settings.checkout_origin.origin())
            .map(String::from)
            .ok_or_else(|| authority_unavailable("the hosted page is on another origin"))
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
        // A checkout from before a deletion still buys its period when it is
        // paid, but never the next one, even once the deletion was undone.
        if settled
            && let Some(billing) = &state.subscriptions
            && let Some(by) = deletions::renewal_stopped_by(&mut conn, tenant, operation)
                .await
                .map_err(unavailable)?
        {
            subscriptions::stop_renewal(&mut conn, tenant, by, billing.free_plan())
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
    /// Wyrd to look; an operation already settled asks nothing. One the
    /// authority never received, because the call after the reservation was lost,
    /// is handed over now, so its terms can still be paid or expire.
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
        let mut record = self.canonical(&row, None).await?;
        if record.is_none() {
            let (_, page) = subscription_page(state, tenant).await?;
            record = self.canonical(&row, Some(page)).await?;
        }
        let record = record.ok_or_else(|| authority_unavailable("no record"))?;
        Self::settle(state, tenant, &record).await
    }

    /// Reads one invoice's canonical receipt, applies it and mails what it made
    /// due, whatever told Wyrd to look; an invoice already settled asks nothing.
    /// A message the relay does not take is left to the background pass.
    ///
    /// # Errors
    /// Returns `NotFound` when `tenant` has no such invoice and
    /// `ServiceUnavailable` when the store or the authority is unavailable.
    async fn reconcile_invoice(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
        invoice: Uuid,
    ) -> Result<(), WyrdError> {
        let mut conn = state
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(unavailable)?;
        let cycle = subscriptions::invoiced(&mut conn, tenant, invoice)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| WyrdError::NotFound {
                message: "no such invoice".to_owned(),
                details: json!({ "resource": "invoice" }),
            })?;
        conn.commit().await.map_err(unavailable)?;
        let open = cycles::open(&cycle).any(|id| id == invoice);
        let (answered, cycle) = self.collect(state, tenant, cycle).await?;
        if open && !answered {
            return Err(authority_unavailable("the invoice was not answered for"));
        }
        self.send_notices(state, tenant, &cycle).await
    }

    /// Asks the authority afresh about everything `tenant` could have paid while
    /// it waits for an operator's review: a checkout still pending and the
    /// unpaid renewal. What it answers is applied as from any notice, so a
    /// workspace whose new subscription was paid in time reopens here.
    ///
    /// # Errors
    /// Returns `Conflict` when the workspace does not, or no longer, wait for
    /// review, and `ServiceUnavailable` when the store or the authority is
    /// unavailable, which proves nothing about payment.
    pub(super) async fn recheck_review(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
    ) -> Result<(), WyrdError> {
        let read = async || {
            let mut conn = state
                .postgres
                .tenant_conn(tenant)
                .await
                .map_err(unavailable)?;
            let row = subscriptions::status(&mut conn, tenant)
                .await
                .map_err(unavailable)?;
            let held = subscriptions::delinquent(&mut conn, tenant)
                .await
                .map_err(unavailable)?;
            conn.commit().await.map_err(unavailable)?;
            let held = held
                .filter(|cycle| {
                    cycles::active(cycle)
                        .is_some_and(|unpaid| unpaid.stage == DelinquencyStage::Review)
                })
                .ok_or_else(|| WyrdError::Conflict {
                    message: "this workspace is not waiting for review of an unpaid subscription"
                        .to_owned(),
                    details: json!({ "field": "tenant_id", "reason": "not_in_review" }),
                })?;
            Ok::<_, WyrdError>((held, row.and_then(|row| row.pending)))
        };
        let (mut held, pending) = read().await?;
        if let Some(pending) = pending {
            self.reconcile(state, tenant, pending.operation_id).await?;
            (held, _) = read().await?;
        }
        let (answered, held) = self.collect(state, tenant, held).await?;
        if !answered && cycles::unpaid(&held) {
            return Err(authority_unavailable("the invoice was not answered for"));
        }
        Ok(())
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
            let (_, settled) = self
                .settle_cycle(state, tenant, &cycle, None, |fresh, _| {
                    if let Some(measured) = &measured
                        && fresh.segments == cycle.segments
                    {
                        fresh.usage = Some(sqlx::types::Json(measured.clone()));
                    }
                })
                .await?;
            let (_, settled) = self.collect(state, tenant, settled).await?;
            self.send_notices(state, tenant, &settled).await?;
        }
        Ok(())
    }

    /// Asks the authority about every open document of `cycle`, applies what it
    /// answers and returns the stored cycle with whether it answered for the
    /// invoice. Without an open document nothing is asked.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails; an authority that does
    /// not answer is no error.
    async fn collect(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
        cycle: SubscriptionCycleRow,
    ) -> Result<(bool, SubscriptionCycleRow), WyrdError> {
        if cycles::open(&cycle).next().is_none() {
            return Ok((false, cycle));
        }
        // The database clock before asking: what the answer is certain about.
        let (asked, cycle) = self
            .settle_cycle(state, tenant, &cycle, None, |_, _| {})
            .await?;
        let receipts = self.deliver_open(tenant, &cycle).await;
        let invoice = cycle.invoice.as_ref().map(|invoice| invoice.invoice_id);
        let answered = receipts.iter().any(|(id, _)| Some(*id) == invoice);
        let (_, cycle) = self
            .settle_cycle(
                state,
                tenant,
                &cycle,
                answered.then_some(asked),
                |fresh, _| {
                    for (id, receipt) in &receipts {
                        // A payment is final: an answer from before it, applied
                        // late, never takes it back.
                        if let Some(invoice) = &mut fresh.invoice
                            && invoice.invoice_id == *id
                            && invoice.receipt.as_ref().is_none_or(|r| r.paid_at.is_none())
                        {
                            invoice.receipt = Some(receipt.clone());
                        }
                        let credits = fresh.credits.iter_mut().map(|c| &mut c.credit);
                        for credit in credits.filter(|credit| credit.credit_id == *id) {
                            credit.receipt = Some(receipt.clone());
                        }
                    }
                },
            )
            .await?;
        Ok((answered, cycle))
    }

    /// Mails the due notices of `cycle`'s unpaid renewal to the workspace's
    /// billing administrators, one message each. The claim commits first and
    /// what the relay accepted is recorded after, so no transaction waits on
    /// mail, no other pass sends the same notice, and a failed message is tried
    /// again alone. Nothing about the clock waits for mail, and mail waits for no
    /// further answer: the failure the authority confirmed stands until it says
    /// the invoice was paid, so an outage hides no deadline. Does nothing without
    /// an unpaid renewal.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails.
    async fn send_notices(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
        cycle: &SubscriptionCycleRow,
    ) -> Result<(), WyrdError> {
        if cycles::active(cycle).is_none() {
            return Ok(());
        }
        let mut claimed = Vec::new();
        let (_, cycle) = self
            .settle_cycle(state, tenant, cycle, None, |fresh, now| {
                claimed = cycles::claim_notices(fresh, now);
            })
            .await?;
        let Some(unpaid) = cycles::active(&cycle).map(CycleDelinquency::view) else {
            return Ok(());
        };
        if claimed.is_empty() {
            return Ok(());
        }
        let mut conn = state
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(unavailable)?;
        let contacts = billing_contacts(&mut conn).await.map_err(unavailable)?;
        conn.commit().await.map_err(unavailable)?;
        let (Some(mail), false) = (&state.auth.application_mail, contacts.is_empty()) else {
            tracing::warn!(%tenant, "no billing administrator can be mailed about an unpaid renewal");
            return Ok(());
        };
        let (workspace, link) = subscription_page(state, tenant).await?;
        for mut delivery in claimed {
            for (user, address) in &contacts {
                if delivery.accepted_by.contains(user) {
                    continue;
                }
                let sent = async {
                    let to = EmailAddress::parse(address, "address")?;
                    mail.send_delinquency(&to, &workspace, link.as_str(), delivery.notice, &unpaid)
                        .await
                };
                match sent.await {
                    Ok(()) => delivery.accepted_by.push(*user),
                    Err(error) => {
                        tracing::warn!(%tenant, %user, %error, "an unpaid renewal notice was not sent");
                    }
                }
            }
            let every = contacts
                .iter()
                .all(|(user, _)| delivery.accepted_by.contains(user));
            self.settle_cycle(state, tenant, &cycle, None, |fresh, now| {
                delivery.sent_at = every.then_some(now);
                let known = fresh
                    .delinquency
                    .iter_mut()
                    .flat_map(|unpaid| &mut unpaid.notices)
                    .find(|known| known.notice == delivery.notice);
                if let Some(known) = known {
                    *known = delivery;
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Applies `change` to the stored state of `cycle` under the workspace's
    /// lock, moves its unpaid renewal and bills it as far as the time allows,
    /// and returns the database clock with what was stored. `asked` is when the
    /// authority was asked for the invoice receipt `change` stores.
    ///
    /// Restriction, closure and recovery each mint a policy revision in the same
    /// transaction, which is how every replica learns of them. Closure ends the
    /// latest cycle; recovery opens the cycles the workspace missed. Usage,
    /// limits and data are never touched.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the store fails or the cycle is gone,
    /// and `Internal` for a stored cycle without terms.
    async fn settle_cycle(
        &self,
        state: &PlatformState,
        tenant: DataTenantId,
        cycle: &SubscriptionCycleRow,
        asked: Option<DateTime<Utc>>,
        change: impl FnOnce(&mut SubscriptionCycleRow, DateTime<Utc>) + Send,
    ) -> Result<(DateTime<Utc>, SubscriptionCycleRow), WyrdError> {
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
        change(&mut fresh, now);
        let held = subscriptions::delinquent(&mut conn, tenant)
            .await
            .map_err(unavailable)?
            .filter(|held| held.starts_at != fresh.starts_at);
        let stage = |cycle: &SubscriptionCycleRow| cycles::active(cycle).map(|unpaid| unpaid.stage);
        let closed = |stage: Option<DelinquencyStage>| stage >= Some(DelinquencyStage::Closed);
        let before = stage(&fresh);
        let moved = cycles::follow(&mut fresh, asked, held.is_some(), now);
        let after = stage(&fresh);
        let previous = index.checked_sub(1).and_then(|index| found.get(index));
        let next = cycles::settle(
            &mut fresh,
            previous,
            found.get(index),
            closed(held.as_ref().and_then(stage)),
            now,
        )?;
        let next = cycles::next_look(&fresh, next, now);
        subscriptions::save(&mut conn, &fresh, next)
            .await
            .map_err(unavailable)?;
        if moved {
            tracing::info!(%tenant, ?before, ?after, "an unpaid renewal moved");
            if closed(after) && !closed(before) {
                subscriptions::close(&mut conn, tenant)
                    .await
                    .map_err(unavailable)?;
            }
            advance(&mut conn, tenant).await.map_err(unavailable)?;
            // Only recovery lets this open anything.
            subscriptions::renew(&mut conn, tenant)
                .await
                .map_err(unavailable)?;
        }
        conn.commit().await.map_err(unavailable)?;
        Ok((now, fresh))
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
                    lines: invoice.lines.iter().map(IssuedLine::view).collect(),
                    subtotal: invoice.subtotal.clone(),
                };
                let path = format!("/v1/invoices/{id}");
                self.deliver(&path, &document, (id, tenant, &invoice.subtotal))
                    .await
            } else if let Some(CycleCorrection { credit, .. }) =
                cycle.credits.iter().find(|c| c.credit.credit_id == id)
            {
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
        .routes(routes!(open_billing_portal))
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
    let invoiced = cycles::invoiced(&row);
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(Json(SubscriptionStatus {
        policy_revision: stored(TenantPolicyRevisionId::new(row.policy_revision))?,
        catalog_revision: catalog.revision.clone(),
        quoted_at: row.read_at,
        offers: cycles::offers(catalog, &row)?,
        term: cycles::term(&row)?,
        invoice: invoiced.and_then(|cycle| cycle.invoice.as_ref().map(|invoice| invoice.view())),
        credits: invoiced
            .iter()
            .flat_map(|cycle| cycle.credits.iter().map(|c| c.credit.clone()))
            .collect(),
        // Once the next invoice carries it, its line shows it instead.
        undercharge: previous
            .filter(|_| row.cycle().is_some_and(|cycle| cycle.invoice.is_none()))
            .and_then(cycles::undercharge),
        delinquency: cycles::delinquency(&row),
        limits: cycles::limits(&row, None),
        members: u32::try_from(row.members).unwrap_or(u32::MAX),
        standalone_bytes: row.standalone_bytes.map(count),
        pending: row
            .pending
            .map(|row| pending(row.0, caller.principal.id.as_uuid()))
            .transpose()?,
    }))
}

/// Move the caller workspace to another plan at the quoted price.
///
/// A dearer plan is reserved, handed to the billing authority and answered with
/// its checkout page; the workspace keeps its current terms until the authority
/// confirms payment. A cheaper plan, or the free one, is scheduled for the end
/// of the cycle without asking the authority. The same request, sent again by
/// the same administrator, continues the same change, so a timeout never charges
/// twice. Nobody else can continue it; an unfinished one expires.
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
          scheduled, another administrator started this one, or this request already settled; \
          read the subscription again \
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
    let (_, return_url) = subscription_page(&state, tenant).await?;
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
        Reservation::Foreign => {
            return Err(conflict(
                "started_by_another",
                "another administrator started this change, and only they can continue its payment",
            )
            .into());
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
    let record = billing
        .canonical(&row, Some(return_url))
        .await?
        .ok_or_else(|| authority_unavailable("no record"))?;
    if record.outcome != AuthorityOutcome::Pending {
        Subscriptions::settle(&state, tenant, &record).await?;
        return Err(settled().into());
    }
    Ok((
        StatusCode::CREATED,
        Json(ChangeSubscriptionResponse {
            checkout: Some(SubscriptionCheckout {
                operation_id: record.operation_id,
                url: billing.hosted_page(&record.checkout_url)?,
            }),
        }),
    ))
}

/// Open the billing authority's customer portal for the caller workspace.
///
/// The portal takes payment of an outstanding invoice and keeps payment methods,
/// billing details and receipts; plans are only changed through
/// `tenant/subscription`. Opening it changes nothing here: access resumes once
/// the authority confirms the payment, not when the browser returns.
///
/// # Errors
/// Returns a stable Wyrd error without `policy:write`, or when the store or the
/// authority is unavailable, which leaves the subscription as it was.
#[utoipa::path(
    post,
    path = "/tenant/subscription/portal",
    responses(
        (status = 201, description = "The short-lived portal page", body = BillingPortalResponse),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 402, description = "Self-service recovery ended and an operator reviews the \
          workspace (WYRD_AUTH_402_SUBSCRIPTION_UNPAID)", body = WyrdProblem),
        (status = 403, description = "The principal lacks policy:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The policy store or the billing authority is unavailable \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Tenant policy"
)]
#[tracing::instrument(skip_all, fields(operation = "tenant.subscription.portal"))]
async fn open_billing_portal(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<(StatusCode, Json<BillingPortalResponse>), WyrdErrorResponse> {
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::policy_write(),
        "tenant.subscription.portal",
        "tenant_policy",
    )?;
    let billing = configured(&state)?;
    let tenant_id = caller.data_tenant_id;
    let (_, mut return_url) = subscription_page(&state, tenant_id).await?;
    // The page then says a payment is being verified; it is no proof of one.
    return_url
        .query_pairs_mut()
        .append_pair("billing", "returned");
    let request = AuthorityPortalRequest {
        tenant_id,
        return_url: return_url.into(),
    };
    let path = format!("/v1/portal-sessions/{}", Uuid::now_v7());
    let portal: AuthorityPortal = billing
        .call(&path, Some(&request))
        .await?
        .ok_or_else(|| authority_unavailable("no portal"))?;
    if portal.tenant_id != tenant_id {
        tracing::error!(tenant = %tenant_id, "the billing authority opened another workspace's portal");
        return Err(authority_unavailable("mismatched portal").into());
    }
    Ok((
        StatusCode::CREATED,
        Json(BillingPortalResponse {
            url: billing.hosted_page(&portal.url)?,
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

/// Accept the billing authority's signed notice that an operation or an invoice
/// changed and settle it from the authority's own record.
///
/// Repeated, late and reordered notices are safe: the notice names an
/// operation or an invoice and nothing else.
///
/// # Errors
/// Returns a stable Wyrd error for a missing or wrong signature, a malformed
/// body, an unknown operation or invoice, or when the store or the authority is
/// unavailable, after which the authority sends the notice again.
#[utoipa::path(
    post,
    path = "/billing/notices",
    request_body = SubscriptionNotice,
    params(("x-wyrd-billing-signature" = String, Header, description = "Lowercase hex HMAC-SHA256 \
        of the raw body under the deployment's notice secret")),
    responses(
        (status = 204, description = "The authority's current record of the operation or invoice is applied"),
        (status = 400, description = "The body is not a notice (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The signature does not verify \
          (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 404, description = "The workspace has no such operation or invoice \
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
    match notice {
        SubscriptionNotice::Operation(notice) => {
            billing
                .reconcile(&state, notice.tenant_id, notice.operation_id.as_uuid())
                .await?;
        }
        SubscriptionNotice::Invoice(notice) => {
            billing
                .reconcile_invoice(&state, notice.tenant_id, notice.invoice_id)
                .await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `tenant`'s display name and the console page its subscription is managed on.
///
/// # Errors
/// Returns `ServiceUnavailable` when the store fails or the tenant is gone.
async fn subscription_page(
    state: &PlatformState,
    tenant: DataTenantId,
) -> Result<(String, Url), WyrdError> {
    let (slug, name) = state
        .postgres
        .wyrd()
        .tenant_directory_entry(tenant)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| unavailable("tenant is not in the directory"))?;
    let page = state
        .auth
        .public_origin
        .join(&format!("/t/{slug}/settings/usage"))
        .map_err(unavailable)?;
    Ok((name, page))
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
fn pending(row: SubscriptionOperationRow, reader: Uuid) -> Result<PendingSubscription, WyrdError> {
    Ok(PendingSubscription {
        quote: row.quoted(),
        operation_id: stored(SubscriptionOperationId::new(row.operation_id))?,
        request_id: row.request_id,
        plan: row.plan.0,
        catalog_revision: row.catalog_revision,
        expected_revision: stored(TenantPolicyRevisionId::new(row.expected_revision))?,
        created_at: row.created_at,
        can_continue: row.created_by_principal_id == reader,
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
