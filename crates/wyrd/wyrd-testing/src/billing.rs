//! A loopback billing authority for hosted subscription journeys.
//!
//! [`BillingSimulator`] speaks the generic adapter contract of
//! [`wyrd_spec::subscription`], not any vendor's: it accepts an operation once,
//! serves its canonical record, shows a checkout page a browser can confirm or
//! refuse and a portal page it can pay an unpaid invoice on, and sends signed
//! notices. Each simulator owns its accounts, charges,
//! clock and request log, so tests never share billing state. Tests script the
//! provider's side: what a checkout does, when it happened, outages, held
//! answers, records that disagree with what Wyrd reserved, and which notices
//! arrive. `dev:full` runs the same simulator on a fixed port.
//!
//! The plans and prices are fixtures, never product defaults.

use std::collections::BTreeMap;
use std::num::NonZeroU128;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Router;
use axum::extract::{Form, Json, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use chrono::{DateTime, TimeDelta, Utc};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;
use tempfile::TempDir;
use url::Url;
use uuid::Uuid;
use wyrd_gateway::GatewayCost;
use wyrd_server::config::BillingConfig;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::gateway::CurrencyCode;
use wyrd_spec::ids::SubscriptionOperationId;
use wyrd_spec::subscription::{
    AuthorityCredit, AuthorityInvoice, AuthorityOperation, AuthorityOutcome, AuthorityPortal,
    AuthorityPortalRequest, AuthorityReceipt, AuthorityRequest, InvoiceNotice,
    NOTICE_SIGNATURE_HEADER, OperationNotice, SubscriptionCatalog, SubscriptionNotice,
};

use crate::github::HeldAnswer;
use crate::server::WyrdTestServerError;

/// How long a checkout link works after the submission that opened it.
pub const CHECKOUT_LIFETIME: TimeDelta = TimeDelta::minutes(30);

/// What a percentage is divided by.
const PERCENT: NonZeroU128 = NonZeroU128::new(100).expect("100 is not zero");

/// One GiB in bytes.
const GIB: u64 = 1 << 30;

/// The fixture plans at catalog revision `fixture-1`: Free, Individual, Team
/// and Growth.
///
/// # Panics
/// Panics when the fixture is not a valid catalog.
#[must_use]
pub fn fixture_catalog() -> SubscriptionCatalog {
    let plan = |name: &str,
                label: &str,
                fee: &str,
                included: u64,
                rate: &str,
                storage: u64,
                members: Option<u32>,
                retention: u32| {
        let mut plan = json!({
            "name": name,
            "label": label,
            "pricing": {
                "currency": "USD",
                "base_fee": fee,
                "bifrost_ingress": {
                    "included_bytes": included * GIB,
                    "overage": { "amount": rate, "per_bytes": GIB }
                }
            },
            "resources": {
                "object_storage": { "bytes": storage * GIB, "on_exhaustion": "reject" },
                "member_limit": members,
                "default_retention": { "amount": retention, "unit": "days" }
            }
        });
        if fee == "0" {
            plan["resources"]["bifrost_ingress"] = json!({
                "period": "calendar_month_utc", "bytes": included * GIB, "on_exhaustion": "reject"
            });
        }
        plan
    };
    let catalog: SubscriptionCatalog = serde_json::from_value(json!({
        "revision": "fixture-1",
        "free": plan("free", "Free", "0", 5, "0", 1, Some(1), 7),
        "plans": [
            plan("individual", "Individual", "15", 25, "1", 10, Some(1), 30),
            plan("team", "Team", "49", 100, "1", 50, None, 30),
            plan("growth", "Growth", "249", 500, "0.75", 250, None, 90),
        ]
    }))
    .expect("the fixture catalog decodes");
    catalog.validate().expect("the fixture catalog is valid");
    catalog
}

/// One request the simulator received on its server-to-server API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingRequest {
    /// HTTP method.
    pub method: &'static str,
    /// Operation it named.
    pub operation: SubscriptionOperationId,
    /// Status it was answered with.
    pub status: u16,
}

/// One simulated charge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingCharge {
    /// Workspace charged.
    pub tenant: DataTenantId,
    /// Operation charged for.
    pub operation: SubscriptionOperationId,
    /// Amount, in the plan's currency.
    pub amount: String,
}

/// One invoice or credit the simulator accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BillingDocument {
    /// An invoice, collected as sent less any credits.
    Invoice(AuthorityInvoice),
    /// A credit of an accepted invoice.
    Credit(AuthorityCredit),
}

/// Where one workspace's invoiced money is, with tax where it was calculated.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BillingLedger {
    /// Collected by paid invoices.
    pub collected: String,
    /// Returned from paid invoices by credits.
    pub refunded: String,
    /// Still owed on unpaid invoices, less their credits.
    pub outstanding: String,
}

/// An accepted document and the receipt every repeat of it gets.
#[derive(Debug, Clone)]
struct Accepted {
    /// The document.
    document: BillingDocument,
    /// Its current receipt.
    receipt: AuthorityReceipt,
}

/// One operation and where its checkout returns.
#[derive(Debug, Clone)]
struct Account {
    /// The canonical record.
    record: AuthorityOperation,
    /// Where the checkout page sends the browser.
    return_url: String,
    /// The one checkout that can still settle the operation.
    checkout: Uuid,
    /// When that checkout stops working.
    checkout_expires_at: DateTime<Utc>,
    /// When the accepted terms can no longer be paid, by any checkout.
    expires_at: Option<DateTime<Utc>>,
}

/// Everything the provider knows, as the test scripts it.
#[derive(Debug, Default)]
struct SimulatorState {
    /// Operations by identity.
    accounts: BTreeMap<SubscriptionOperationId, Account>,
    /// Every charge, in order.
    charges: Vec<BillingCharge>,
    /// Invoices and credits in the order they were accepted, by identity.
    documents: Vec<Accepted>,
    /// Tax in percent of every amount; unknown when unset.
    tax: Option<Decimal>,
    /// Whether invoices wait for [`BillingSimulator::collect`] instead of being
    /// paid when accepted.
    collects_later: bool,
    /// Whether collecting an invoice fails instead of only waiting.
    fails: bool,
    /// Open portal pages, by session: the workspace and where each returns.
    portals: BTreeMap<Uuid, AuthorityPortalRequest>,
    /// Every server-to-server request, in order.
    requests: Vec<BillingRequest>,
    /// The provider's clock; the host's when unset.
    now: Option<DateTime<Utc>>,
    /// Whether the server-to-server API answers `503`.
    outage: bool,
    /// Held next answer of the server-to-server API.
    hold: Option<HeldAnswer>,
    /// Wyrd's base URL, where checkouts send notices.
    server: Option<String>,
}

impl SimulatorState {
    /// The provider's current time.
    fn clock(&self) -> DateTime<Utc> {
        self.now.unwrap_or_else(Utc::now)
    }

    /// The tax on `amount` and the total with it; both unknown while the
    /// calculation is unavailable.
    fn taxed(
        &self,
        amount: &Decimal,
        currency: &CurrencyCode,
    ) -> (Option<Decimal>, Option<Decimal>) {
        let Some(percent) = &self.tax else {
            return (None, None);
        };
        let amount = GatewayCost::from_decimal(amount);
        let tax = amount
            .mul_div(&GatewayCost::from_decimal(percent), PERCENT)
            .to_invoice_decimal(currency);
        let total = (amount + GatewayCost::from_decimal(&tax)).to_decimal();
        (Some(tax), Some(total))
    }

    /// Settle `operation` as paid now and charge it, unless already settled.
    ///
    /// # Panics
    /// Panics when the operation does not exist.
    fn confirm(&mut self, operation: SubscriptionOperationId) {
        let confirmed_at = self.clock();
        let record = &self
            .accounts
            .get(&operation)
            .expect("the operation was submitted")
            .record;
        let taxed = self.taxed(&record.amount_due, &record.plan.pricing.currency);
        let account = self
            .accounts
            .get_mut(&operation)
            .expect("the operation was submitted");
        if account.record.outcome != AuthorityOutcome::Pending {
            return;
        }
        account.record.outcome = AuthorityOutcome::Confirmed { confirmed_at };
        (account.record.tax, account.record.total) = taxed;
        account.record.version += 1;
        let charge = BillingCharge {
            tenant: account.record.tenant_id,
            operation,
            amount: account.record.amount_due.as_str().to_owned(),
        };
        self.charges.push(charge);
    }

    /// Settle `operation` as refused, unless already settled.
    ///
    /// # Panics
    /// Panics when the operation does not exist.
    fn decline(&mut self, operation: SubscriptionOperationId) {
        let account = self
            .accounts
            .get_mut(&operation)
            .expect("the operation was submitted");
        if account.record.outcome == AuthorityOutcome::Pending {
            account.record.outcome = AuthorityOutcome::Declined;
            account.record.version += 1;
        }
    }

    /// Settle `operation` as refused once its terms expired unpaid; an unknown
    /// one stays unknown.
    fn expire(&mut self, operation: SubscriptionOperationId) {
        let now = self.clock();
        let expires_at = self.accounts.get(&operation).and_then(|a| a.expires_at);
        if expires_at.is_some_and(|at| at <= now) {
            self.decline(operation);
        }
    }

    /// The account of `operation` while `checkout` can still settle it.
    ///
    /// # Errors
    /// Returns `404` for an unknown operation, and `410` with the way back to
    /// Wyrd once the checkout expired or a newer one replaced it.
    fn open_checkout(
        &self,
        operation: SubscriptionOperationId,
        checkout: Uuid,
    ) -> Result<Account, CheckoutRefusal> {
        let account = self.accounts.get(&operation).ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Html("No such simulated checkout.".to_owned()),
            )
        })?;
        if account.checkout != checkout || self.clock() >= account.checkout_expires_at {
            return Err((
                StatusCode::GONE,
                Html(format!(
                    "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
                     <title>Simulated checkout expired</title><h1>Simulated checkout expired</h1>\
                     <p>Nothing was charged here. <a href=\"{}\">Return to Wyrd</a> and choose \
                     Continue to payment for a new link.</p></html>",
                    account.return_url
                )),
            ));
        }
        Ok(account.clone())
    }
}

/// The shared simulator owner.
#[derive(Debug)]
struct Inner {
    /// The loopback origin.
    origin: Url,
    /// This simulator's bearer token.
    token: String,
    /// This simulator's notice key.
    notice_secret: String,
    /// Directory holding the catalog file, removed with the simulator.
    catalog: TempDir,
    /// The provider's state.
    state: Mutex<SimulatorState>,
    /// The serve task, aborted when the last handle drops.
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Inner {
    /// Stop serving.
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A loopback billing authority; cheap to clone.
#[derive(Debug, Clone)]
pub struct BillingSimulator {
    /// Shared owner.
    inner: Arc<Inner>,
}

impl BillingSimulator {
    /// Serve a simulator on a free loopback port of the shared Wyrd runtime.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Bind`] when no port can be bound or the
    /// catalog file cannot be written.
    pub fn start() -> Result<Self, WyrdTestServerError> {
        Self::start_on(0)
    }

    /// Serve a simulator on loopback `port` (`0` picks a free one), with its
    /// own random credentials.
    ///
    /// # Errors
    /// Returns [`WyrdTestServerError::Bind`] when `port` cannot be bound or
    /// the catalog file cannot be written.
    pub fn start_on(port: u16) -> Result<Self, WyrdTestServerError> {
        let failed = |error: std::io::Error| WyrdTestServerError::Bind(error.to_string());
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(failed)?;
        listener.set_nonblocking(true).map_err(failed)?;
        let address = listener.local_addr().map_err(failed)?;
        let origin = Url::parse(&format!("http://{address}"))
            .map_err(|error| WyrdTestServerError::Bind(error.to_string()))?;
        let catalog = tempfile::tempdir().map_err(failed)?;
        let plans = serde_json::to_vec(&fixture_catalog())
            .map_err(|error| WyrdTestServerError::Bind(error.to_string()))?;
        std::fs::write(catalog.path().join("catalog.json"), plans).map_err(failed)?;
        let inner = Arc::new_cyclic(|weak: &std::sync::Weak<Inner>| {
            let router = router(weak.clone());
            let task = wyrd_runtime::runtime().spawn(async move {
                match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => {
                        if let Err(error) = axum::serve(listener, router).await {
                            tracing::error!(%error, "the billing simulator stopped serving");
                        }
                    }
                    Err(error) => tracing::error!(%error, "the billing simulator could not listen"),
                }
            });
            Inner {
                origin,
                token: format!("simulated-token-{}", Uuid::new_v4().simple()),
                notice_secret: format!("simulated-notice-{}", Uuid::new_v4().simple()),
                catalog,
                state: Mutex::default(),
                task,
            }
        });
        Ok(Self { inner })
    }

    /// The provider's state, recovering from a panicked holder.
    fn state(&self) -> MutexGuard<'_, SimulatorState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The simulator's origin, for both its API and its checkout pages.
    #[must_use]
    pub fn origin(&self) -> &Url {
        &self.inner.origin
    }

    /// A complete server configuration for this simulator.
    #[must_use]
    pub fn server_config(&self) -> BillingConfig {
        let origin = self.inner.origin.as_str().trim_end_matches('/').to_owned();
        BillingConfig {
            authority_origin: Some(origin.clone()),
            checkout_origin: Some(origin),
            catalog_file: Some(self.inner.catalog.path().join("catalog.json")),
            token: Some(SecretString::from(self.inner.token.clone())),
            notice_secret: Some(SecretString::from(self.inner.notice_secret.clone())),
        }
    }

    /// Send the notices of later checkouts to the Wyrd server at `base`;
    /// without one no notice is sent and Wyrd finds out by asking.
    pub fn send_notices_to(&self, base: Option<&str>) {
        self.state().server = base.map(|base| base.trim_end_matches('/').to_owned());
    }

    /// Fix the provider's clock at `now`, or follow the host's again with `None`.
    pub fn set_now(&self, now: impl Into<Option<DateTime<Utc>>>) {
        self.state().now = now.into();
    }

    /// Start or end a provider outage: its API answers `503` meanwhile.
    pub fn set_outage(&self, outage: bool) {
        self.state().outage = outage;
    }

    /// Calculate `percent` tax on every later payment, invoice and credit: zero
    /// for an exempt workspace, and `None` leaves tax and total unknown, as when
    /// the calculation is unavailable.
    ///
    /// # Panics
    /// Panics when `percent` is not a decimal.
    pub fn set_tax(&self, percent: Option<&str>) {
        self.state().tax = percent.map(|percent| percent.parse().expect("a decimal"));
    }

    /// Leave later invoices unpaid until [`Self::collect`], as while a renewal
    /// payment is retried.
    pub fn collect_later(&self) {
        self.state().collects_later = true;
    }

    /// Refuse the payment of every unpaid invoice now and of later ones when
    /// they arrive, until [`Self::collect`]. A retry that fails again changes
    /// nothing.
    pub fn fail_collection(&self) {
        let mut state = self.state();
        (state.collects_later, state.fails) = (true, true);
        let now = state.clock();
        for accepted in &mut state.documents {
            if matches!(accepted.document, BillingDocument::Invoice(_))
                && accepted.receipt.paid_at.is_none()
            {
                accepted.receipt.failed_at.get_or_insert(now);
            }
        }
    }

    /// Collect every unpaid invoice now, less its credits, and later ones when
    /// they arrive if collecting them failed until now.
    pub fn collect(&self) {
        let mut state = self.state();
        if std::mem::take(&mut state.fails) {
            state.collects_later = false;
        }
        let now = state.clock();
        for accepted in &mut state.documents {
            if matches!(accepted.document, BillingDocument::Invoice(_)) {
                accepted.receipt.paid_at.get_or_insert(now);
                accepted.receipt.failed_at = None;
            }
        }
    }

    /// The invoices of `tenant` in the order they arrived, with whether each is
    /// paid.
    fn invoices(&self, tenant: DataTenantId) -> Vec<(Uuid, bool)> {
        let state = self.state();
        let own = state.documents.iter().filter(|accepted| {
            matches!(accepted.document, BillingDocument::Invoice(_))
                && accepted.receipt.tenant_id == tenant
        });
        own.map(|accepted| {
            (
                accepted.receipt.document_id,
                accepted.receipt.paid_at.is_some(),
            )
        })
        .collect()
    }

    /// Send the signed notices of `tenant`'s invoices to the Wyrd server at
    /// `base`, and return its answers.
    ///
    /// # Errors
    /// Returns the transport failure when the server cannot be reached.
    pub async fn notify_invoices(
        &self,
        base: &str,
        tenant: DataTenantId,
    ) -> Result<Vec<StatusCode>, reqwest::Error> {
        let mut answers = Vec::new();
        for (invoice_id, _) in self.invoices(tenant) {
            let (body, signature) = self.sign(&SubscriptionNotice::Invoice(InvoiceNotice {
                tenant_id: tenant,
                invoice_id,
            }));
            answers.push(send_notice(base, body, &signature).await?);
        }
        Ok(answers)
    }

    /// Where the money of every accepted invoice and credit is.
    #[must_use]
    pub fn ledger(&self) -> BillingLedger {
        let state = self.state();
        let amount = |receipt: &AuthorityReceipt| {
            GatewayCost::from_decimal(receipt.total.as_ref().unwrap_or(&receipt.amount))
        };
        let zero = GatewayCost::zero;
        let (mut collected, mut refunded, mut outstanding) = (zero(), zero(), zero());
        for invoice in &state.documents {
            if !matches!(invoice.document, BillingDocument::Invoice(_)) {
                continue;
            }
            let mut owed = amount(&invoice.receipt);
            for credit in &state.documents {
                match &credit.document {
                    BillingDocument::Credit(document)
                        if document.invoice_id == invoice.receipt.document_id =>
                    {
                        if credit.receipt.paid_at.is_some() {
                            refunded = refunded + amount(&credit.receipt);
                        } else {
                            owed = owed.saturating_sub(&amount(&credit.receipt));
                        }
                    }
                    _ => {}
                }
            }
            if invoice.receipt.paid_at.is_some() {
                collected = collected + owed;
            } else {
                outstanding = outstanding + owed;
            }
        }
        let shown = |cost: GatewayCost| cost.to_decimal().as_str().to_owned();
        BillingLedger {
            collected: shown(collected),
            refunded: shown(refunded),
            outstanding: shown(outstanding),
        }
    }

    /// Every invoice and credit accepted so far, in order.
    #[must_use]
    pub fn documents(&self) -> Vec<BillingDocument> {
        let state = self.state();
        state
            .documents
            .iter()
            .map(|accepted| accepted.document.clone())
            .collect()
    }

    /// Hold the next server-to-server answer, computed when its request arrives.
    #[must_use]
    pub fn hold_next_answer(&self) -> HeldAnswer {
        let held = HeldAnswer::default();
        self.state().hold = Some(held.clone());
        held
    }

    /// The canonical record of `operation`.
    #[must_use]
    pub fn record(&self, operation: SubscriptionOperationId) -> Option<AuthorityOperation> {
        self.state()
            .accounts
            .get(&operation)
            .map(|account| account.record.clone())
    }

    /// Change `operation`'s record behind Wyrd's back, as a compromised or
    /// misbehaving provider would.
    ///
    /// # Panics
    /// Panics when the operation does not exist.
    pub fn tamper(
        &self,
        operation: SubscriptionOperationId,
        change: impl FnOnce(&mut AuthorityOperation),
    ) {
        let mut state = self.state();
        let account = state
            .accounts
            .get_mut(&operation)
            .expect("the operation was submitted");
        change(&mut account.record);
    }

    /// Every server-to-server request so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<BillingRequest> {
        self.state().requests.clone()
    }

    /// Every simulated charge so far, in order.
    #[must_use]
    pub fn charges(&self) -> Vec<BillingCharge> {
        self.state().charges.clone()
    }

    /// Settle `operation` as paid now and charge its price once. An operation
    /// already settled keeps its outcome.
    ///
    /// # Panics
    /// Panics when the operation does not exist.
    pub fn confirm(&self, operation: SubscriptionOperationId) {
        self.state().confirm(operation);
    }

    /// Settle `operation` as refused. An operation already settled keeps its
    /// outcome.
    ///
    /// # Panics
    /// Panics when the operation does not exist.
    pub fn decline(&self, operation: SubscriptionOperationId) {
        self.state().decline(operation);
    }

    /// A signed notice for `operation` of `tenant`: its raw body and the
    /// signature header's value.
    ///
    /// # Panics
    /// Panics when the notice cannot be encoded.
    #[must_use]
    pub fn notice(
        &self,
        tenant: DataTenantId,
        operation: SubscriptionOperationId,
    ) -> (String, String) {
        self.sign(&SubscriptionNotice::Operation(OperationNotice {
            tenant_id: tenant,
            operation_id: operation,
        }))
    }

    /// `notice`'s raw body and the signature header's value.
    ///
    /// # Panics
    /// Panics when the notice cannot be encoded.
    fn sign(&self, notice: &SubscriptionNotice) -> (String, String) {
        let body = serde_json::to_string(notice).expect("a notice encodes");
        let tag = wyrd_crypt::hmac_sha256(self.inner.notice_secret.as_bytes(), body.as_bytes());
        (body, hex::encode(tag))
    }

    /// Send `operation`'s signed notice to the Wyrd server at `base` and
    /// return its answer.
    ///
    /// # Errors
    /// Returns the transport failure when the server cannot be reached.
    ///
    /// # Panics
    /// Panics when the operation does not exist.
    pub async fn notify(
        &self,
        base: &str,
        operation: SubscriptionOperationId,
    ) -> Result<StatusCode, reqwest::Error> {
        let tenant = self
            .record(operation)
            .expect("the operation was submitted")
            .tenant_id;
        let (body, signature) = self.notice(tenant, operation);
        send_notice(base, body, &signature).await
    }
}

/// Post a notice `body` signed `signature` to the Wyrd server at `base`.
///
/// # Errors
/// Returns the transport failure when the server cannot be reached.
pub async fn send_notice(
    base: &str,
    body: String,
    signature: &str,
) -> Result<StatusCode, reqwest::Error> {
    let answer = reqwest::Client::new()
        .post(format!("{}/v1/billing/notices", base.trim_end_matches('/')))
        .header(NOTICE_SIGNATURE_HEADER, signature)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await?;
    Ok(answer.status())
}

/// The simulator as its own routes hold it.
type Shared = State<std::sync::Weak<Inner>>;

/// The simulator behind `weak` while a handle is alive.
///
/// # Errors
/// Returns `503` once every handle dropped.
fn alive(weak: &std::sync::Weak<Inner>) -> Result<BillingSimulator, StatusCode> {
    weak.upgrade()
        .map(|inner| BillingSimulator { inner })
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// The simulator's routes.
fn router(inner: std::sync::Weak<Inner>) -> Router {
    Router::new()
        .route(
            "/v1/subscription-operations/{operation}",
            put(submit).get(read),
        )
        .route("/v1/invoices/{document}", put(invoice))
        .route("/v1/credits/{document}", put(credit))
        .route("/checkout/{operation}/{checkout}", get(checkout))
        .route("/checkout/{operation}/{checkout}/settle", post(settle))
        .route("/v1/portal-sessions/{session}", put(open_portal))
        .route("/portal/{session}", get(portal))
        .route("/portal/{session}/pay", post(pay_portal))
        .route("/outage", post(outage))
        .with_state(inner)
}

impl BillingSimulator {
    /// Refuse a server-to-server call without this simulator's token or during
    /// an outage.
    ///
    /// # Errors
    /// Returns the status to answer with.
    fn admit(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        if presented != Some(self.inner.token.as_str()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if self.state().outage {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(())
    }

    /// Log one server-to-server request and return its answer, held first when
    /// the test asked for that.
    async fn answer(
        &self,
        method: &'static str,
        operation: SubscriptionOperationId,
        answer: Result<AuthorityOperation, StatusCode>,
    ) -> Response {
        let status = answer.as_ref().map_or_else(StatusCode::as_u16, |_| 200);
        let held = {
            let mut state = self.state();
            state.requests.push(BillingRequest {
                method,
                operation,
                status,
            });
            state.hold.take()
        };
        if let Some(held) = held {
            held.hold().await;
        }
        match answer {
            Ok(record) => Json(record).into_response(),
            Err(status) => status.into_response(),
        }
    }
}

/// Accept an operation, or return the one already accepted with that identity;
/// other terms under the same identity are refused. A pending operation gets a
/// new checkout each time, which replaces its last one; one whose terms expired
/// is refused for good.
///
/// # Errors
/// Returns `503` once every handle dropped.
async fn submit(
    State(inner): Shared,
    Path(operation): Path<SubscriptionOperationId>,
    headers: HeaderMap,
    Json(request): Json<AuthorityRequest>,
) -> Result<Response, StatusCode> {
    let simulator = alive(&inner)?;
    let answer = simulator.admit(&headers).and_then(|()| {
        let checkout = Uuid::new_v4();
        let checkout_url = simulator
            .inner
            .origin
            .join(&format!("/checkout/{operation}/{checkout}"))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut state = simulator.state();
        let checkout_expires_at = (state.clock() + CHECKOUT_LIFETIME)
            .min(request.expires_at.unwrap_or(DateTime::<Utc>::MAX_UTC));
        let account = state.accounts.entry(operation).or_insert_with(|| Account {
            record: AuthorityOperation {
                operation_id: operation,
                tenant_id: request.tenant_id,
                catalog_revision: request.catalog_revision.clone(),
                plan: request.plan.clone(),
                amount_due: request.amount_due.clone(),
                tax: None,
                total: None,
                provider_reference: format!("sim_{}", operation.as_uuid().simple()),
                checkout_url: checkout_url.to_string(),
                version: 1,
                outcome: AuthorityOutcome::Pending,
            },
            return_url: request.return_url.clone(),
            checkout,
            checkout_expires_at,
            expires_at: request.expires_at,
        });
        if account.record.tenant_id != request.tenant_id
            || account.record.plan != request.plan
            || account.record.amount_due != request.amount_due
        {
            return Err(StatusCode::CONFLICT);
        }
        if account.record.outcome == AuthorityOutcome::Pending {
            account.record.checkout_url = checkout_url.into();
            account.checkout = checkout;
            account.checkout_expires_at = checkout_expires_at;
        }
        state.expire(operation);
        let account = state.accounts.get(&operation);
        account
            .map(|account| account.record.clone())
            .ok_or(StatusCode::NOT_FOUND)
    });
    Ok(simulator.answer("PUT", operation, answer).await)
}

impl BillingSimulator {
    /// Accept `document` as `id`, or return the current receipt of the one
    /// already accepted with that identity; another document under it is
    /// refused. A credit of a paid invoice is refunded, and one of an unpaid
    /// invoice reduces what it still owes.
    ///
    /// # Errors
    /// Returns the status to refuse with.
    fn accept(
        &self,
        headers: &HeaderMap,
        id: Uuid,
        document: BillingDocument,
    ) -> Result<Json<AuthorityReceipt>, StatusCode> {
        self.admit(headers)?;
        let mut state = self.state();
        let known = |state: &SimulatorState, id: Uuid| {
            state
                .documents
                .iter()
                .find(|accepted| accepted.receipt.document_id == id)
                .cloned()
        };
        if let Some(accepted) = known(&state, id) {
            return if accepted.document == document {
                Ok(Json(accepted.receipt))
            } else {
                Err(StatusCode::CONFLICT)
            };
        }
        let now = state.clock();
        let (tenant_id, amount, currency, paid_at) = match &document {
            BillingDocument::Invoice(invoice) => (
                invoice.tenant_id,
                &invoice.subtotal,
                &invoice.currency,
                (!state.collects_later).then_some(now),
            ),
            BillingDocument::Credit(credit) => {
                let invoice = known(&state, credit.invoice_id).ok_or(StatusCode::NOT_FOUND)?;
                let refunded = invoice.receipt.paid_at.map(|_| now);
                (credit.tenant_id, &credit.amount, &credit.currency, refunded)
            }
        };
        let (tax, total) = state.taxed(amount, currency);
        let failed_at =
            (state.fails && matches!(document, BillingDocument::Invoice(_))).then_some(now);
        let receipt = AuthorityReceipt {
            document_id: id,
            tenant_id,
            amount: amount.clone(),
            provider_reference: format!("sim_{}", id.simple()),
            tax,
            total,
            paid_at,
            failed_at,
        };
        state.documents.push(Accepted {
            document,
            receipt: receipt.clone(),
        });
        Ok(Json(receipt))
    }
}

/// Collect an invoice once.
///
/// # Errors
/// Returns the status [`BillingSimulator::accept`] refuses with, and `503` once
/// every handle dropped.
async fn invoice(
    State(inner): Shared,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(invoice): Json<AuthorityInvoice>,
) -> Result<Json<AuthorityReceipt>, StatusCode> {
    alive(&inner)?.accept(&headers, id, BillingDocument::Invoice(invoice))
}

/// Apply a credit once.
///
/// # Errors
/// Returns the status [`BillingSimulator::accept`] refuses with, and `503` once
/// every handle dropped.
async fn credit(
    State(inner): Shared,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(credit): Json<AuthorityCredit>,
) -> Result<Json<AuthorityReceipt>, StatusCode> {
    alive(&inner)?.accept(&headers, id, BillingDocument::Credit(credit))
}

/// The canonical record, refused once its terms expired unpaid.
///
/// # Errors
/// Returns `503` once every handle dropped.
async fn read(
    State(inner): Shared,
    Path(operation): Path<SubscriptionOperationId>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let simulator = alive(&inner)?;
    let answer = simulator.admit(&headers).and_then(|()| {
        simulator.state().expire(operation);
        simulator.record(operation).ok_or(StatusCode::NOT_FOUND)
    });
    Ok(simulator.answer("GET", operation, answer).await)
}

/// Why a checkout page cannot be used, as the browser shows it.
type CheckoutRefusal = (StatusCode, Html<String>);

/// The checkout page: what will be charged and the scripted ways it can end.
///
/// # Errors
/// Returns `404` for an unknown operation, `410` for a checkout that expired
/// or was replaced, and `503` once every handle dropped.
async fn checkout(
    State(inner): Shared,
    Path((operation, checkout)): Path<(SubscriptionOperationId, Uuid)>,
) -> Result<Html<String>, CheckoutRefusal> {
    let simulator = alive(&inner).map_err(|status| (status, Html(String::new())))?;
    let (record, outage) = {
        let state = simulator.state();
        let account = state.open_checkout(operation, checkout)?;
        (account.record, state.outage)
    };
    let button = |outcome: &str, label: &str| {
        format!("<button name=\"outcome\" value=\"{outcome}\">{label}</button>")
    };
    // Plan labels come from the fixture catalog, so nothing here needs escaping.
    Ok(Html(format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <title>Simulated checkout</title><h1>Simulated checkout</h1>\
         <p>Local billing simulation. No payment is taken.</p>\
         <p>{label}: {due} {currency} now, then {fee} {currency} per month</p>\
         <form method=\"post\" action=\"/checkout/{operation}/{checkout}/settle\">{confirm}{duplicate}{silent}{decline}{cancel}</form>\
         <form method=\"post\" action=\"/outage\"><button name=\"outage\" value=\"{toggle}\">{toggle_label}</button></form></html>",
        label = record.plan.label,
        due = record.amount_due.as_str(),
        fee = record.plan.pricing.base_fee.as_str(),
        currency = record.plan.pricing.currency.as_str(),
        confirm = button("confirm", "Confirm payment"),
        duplicate = button("duplicate", "Confirm and notify twice"),
        silent = button("delay", "Confirm with a late notice"),
        decline = button("decline", "Refuse payment"),
        cancel = button("cancel", "Cancel"),
        toggle = !outage,
        toggle_label = if outage { "End outage" } else { "Start outage" },
    )))
}

/// The scripted end of one checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckoutOutcome {
    /// Pay and send one notice.
    Confirm,
    /// Pay and send the notice twice.
    Duplicate,
    /// Pay and send no notice, so Wyrd has to ask.
    Delay,
    /// The payment is refused.
    Decline,
    /// The administrator gives up.
    Cancel,
}

/// The checkout form.
#[derive(Debug, Deserialize)]
struct SettleForm {
    /// The chosen end.
    outcome: CheckoutOutcome,
}

/// Settle a checkout as its form asks, send its notices and return the browser
/// to Wyrd. The return address says nothing about the outcome.
///
/// # Errors
/// Returns `404` for an unknown operation, `410` for a checkout that expired
/// or was replaced, which settles nothing, and `503` once every handle dropped.
async fn settle(
    State(inner): Shared,
    Path((operation, checkout)): Path<(SubscriptionOperationId, Uuid)>,
    Form(form): Form<SettleForm>,
) -> Result<Redirect, CheckoutRefusal> {
    let simulator = alive(&inner).map_err(|status| (status, Html(String::new())))?;
    let notices = match form.outcome {
        CheckoutOutcome::Confirm | CheckoutOutcome::Decline | CheckoutOutcome::Cancel => 1,
        CheckoutOutcome::Duplicate => 2,
        CheckoutOutcome::Delay => 0,
    };
    let (return_url, server) = {
        // One lock, so a checkout replaced meanwhile can never settle.
        let mut state = simulator.state();
        let account = state.open_checkout(operation, checkout)?;
        match form.outcome {
            CheckoutOutcome::Confirm | CheckoutOutcome::Duplicate | CheckoutOutcome::Delay => {
                state.confirm(operation);
            }
            CheckoutOutcome::Decline | CheckoutOutcome::Cancel => state.decline(operation),
        }
        (account.return_url, state.server.clone())
    };
    if let Some(server) = server {
        for _ in 0..notices {
            // A lost notice is the provider's ordinary failure; Wyrd asks later.
            if let Err(error) = simulator.notify(&server, operation).await {
                tracing::warn!(%error, "a simulated notice was not delivered");
            }
        }
    }
    Ok(Redirect::to(&return_url))
}

/// Open a portal page for one workspace.
///
/// # Errors
/// Returns the status [`BillingSimulator::admit`] refuses with, and `503` once
/// every handle dropped.
async fn open_portal(
    State(inner): Shared,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<AuthorityPortalRequest>,
) -> Result<Json<AuthorityPortal>, StatusCode> {
    let simulator = alive(&inner)?;
    simulator.admit(&headers)?;
    let url = simulator
        .inner
        .origin
        .join(&format!("/portal/{session}"))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let tenant_id = request.tenant_id;
    simulator.state().portals.insert(session, request);
    Ok(Json(AuthorityPortal {
        tenant_id,
        url: url.into(),
    }))
}

/// The portal page: how many invoices are unpaid, and the ways to pay or leave.
///
/// # Errors
/// Returns `404` for an unknown session and `503` once every handle dropped.
async fn portal(
    State(inner): Shared,
    Path(session): Path<Uuid>,
) -> Result<Html<String>, StatusCode> {
    let simulator = alive(&inner)?;
    let opened = simulator.state().portals.get(&session).cloned();
    let opened = opened.ok_or(StatusCode::NOT_FOUND)?;
    let unpaid = simulator.invoices(opened.tenant_id);
    let unpaid = unpaid.iter().filter(|(_, paid)| !paid).count();
    Ok(Html(format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <title>Simulated billing portal</title><h1>Simulated billing portal</h1>\
         <p>Local billing simulation. No payment is taken.</p>\
         <p>Unpaid invoices: {unpaid}</p>\
         <form method=\"post\" action=\"/portal/{session}/pay\">\
         <button>Pay outstanding invoices</button></form>\
         <p><a href=\"{}\">Return to Wyrd</a></p></html>",
        opened.return_url
    )))
}

/// Pay what the session's workspace owes, send the notices and return the
/// browser to Wyrd.
///
/// # Errors
/// Returns `404` for an unknown session and `503` once every handle dropped.
async fn pay_portal(
    State(inner): Shared,
    Path(session): Path<Uuid>,
) -> Result<Redirect, StatusCode> {
    let simulator = alive(&inner)?;
    let opened = simulator.state().portals.get(&session).cloned();
    let opened = opened.ok_or(StatusCode::NOT_FOUND)?;
    simulator.collect();
    let server = simulator.state().server.clone();
    if let Some(server) = server
        && let Err(error) = simulator.notify_invoices(&server, opened.tenant_id).await
    {
        // A lost notice is the provider's ordinary failure; Wyrd asks later.
        tracing::warn!(%error, "a simulated notice was not delivered");
    }
    Ok(Redirect::to(&opened.return_url))
}

/// The outage form.
#[derive(Debug, Deserialize)]
struct OutageForm {
    /// Whether the provider is out.
    outage: bool,
}

/// Start or end an outage from the checkout page.
///
/// # Errors
/// Returns `503` once every handle dropped.
async fn outage(
    State(inner): Shared,
    Form(form): Form<OutageForm>,
) -> Result<&'static str, StatusCode> {
    alive(&inner)?.set_outage(form.outage);
    Ok(if form.outage {
        "The simulated provider is out. Go back to end the outage."
    } else {
        "The simulated provider is available again."
    })
}
