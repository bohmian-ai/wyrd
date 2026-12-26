//! The generic Operator worker: claim, resolve, deliver, settle.
//!
//! [`OperatorWorker`] takes an execution permit before it claims a due
//! `wyrd.operator_dispatches` row, resolves the frozen action (the channel the
//! dispatch copied from its destination, or the HTTP request its digest names
//! on the owner Card), re-authorizes the execution's subject, re-checks the
//! destination and connection, decrypts the latest credential for this attempt
//! only, and hands the action to [`OperatorDelivery`]. Each dispatch settles on its own fenced
//! lease — delivered, retried with the server backoff, failed, or released on
//! shutdown — so one reaction's failure never blocks a sibling or touches the
//! Verifier result. Each attempt's authorization decision is audited; claims
//! and settlements are engine mechanics and write no audit. Each settled
//! attempt, and each dispatch failed without one, is recorded once in
//! `bifrost.verification.deliveries` without waiting for the write.
//!
//! HTTP credentials are attached only to the request built from a client
//! already screened and pinned to that effective URL.

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::Utc;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Error as ReqwestError};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::Url;
use wyrd_auth_oidc::{ScreenError, ScreenedHttp};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, Permission, SecretBearer};
use wyrd_spec::card::operator::{
    HttpAction, HttpAuth, HttpMethod, MAX_ATTEMPT_SECONDS, NotifyChannel, OperatorAction,
    OperatorFailureContext, Reaction, operator_url_origin,
};
use wyrd_spec::card::verifier::VerificationBinding;
use wyrd_spec::destination::{DeliveryFailureReason, DeliveryOutcome};
use wyrd_spec::envelope::{Spec, SpecHash};
use wyrd_spec::ids::DestinationTestId;
use wyrd_spec::operator_connection::{
    ConnectionSecret, HttpsOrigin, OperatorConnectionConfig, OperatorConnectionStatus,
};
use wyrd_spec::verification::VerificationError;
use wyrd_sql::queries::cards::get_card_by_uid;
use wyrd_sql::queries::destinations::get_destination;
use wyrd_sql::queries::operator_connections::find_connection;
use wyrd_sql::queries::operator_dispatches::{
    ClaimedDispatch, ExhaustedDispatch, OperatorDispatchQueue,
};
use wyrd_sql::queries::verifier_executions::{ExecutionOrigin, RetryOutcome};
use wyrd_sql::{OperatorPool, SqlError, TenantConn, WyrdPostgres};

#[cfg(any(test, feature = "test-support"))]
use super::CapabilityCrash;
use super::RuntimeLimits;
use super::claims::{ClaimLoop, LeasedWork, settled};
use super::health::RuntimeCapability;
use super::permits::OperatorPermits;
use crate::authority::{AuthorityRefusal, BackgroundAuthority};
use wyrd_kms::KmsError;
use wyrd_server_auth::operators::OperatorSecrets;
use wyrd_server_auth::{AuthHandles, Caller, audit};
use wyrd_server_outbox::ScribeOutbox;

mod outcomes;
mod pager_duty;
mod slack;
mod test_send;

use outcomes::DeliveryRecord;
pub use test_send::{DestinationTester, TestSendLimit};

/// Audited operation name of one delivery attempt.
const DELIVER: &str = "verification.reaction.deliver";

/// Largest provider response body read, in bytes.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Same-origin redirects an HTTP Operator may follow in one attempt.
const MAX_REDIRECTS: usize = 3;

/// Where the fixed-provider Operators send.
///
/// Production uses the public Slack and PagerDuty endpoints; local journeys
/// point these at mock providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEndpoints {
    /// Slack `chat.postMessage`.
    pub slack: Url,
    /// PagerDuty Events API v2 enqueue.
    pub pager_duty: Url,
}

impl Default for ProviderEndpoints {
    /// The public provider endpoints.
    ///
    /// # Panics
    /// Never: both literals are valid URLs.
    fn default() -> Self {
        Self {
            slack: Url::parse("https://slack.com/api/chat.postMessage")
                .expect("invariant: the Slack endpoint literal parses"),
            pager_duty: Url::parse("https://events.pagerduty.com/v2/enqueue")
                .expect("invariant: the PagerDuty endpoint literal parses"),
        }
    }
}

/// Why one attempt failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptFailure {
    /// The stable reason recorded and read back.
    pub reason: DeliveryFailureReason,
    /// Diagnostic text kept on the dispatch only.
    pub message: String,
}

impl AttemptFailure {
    /// The error stored on the dispatch row.
    fn stored(&self) -> VerificationError {
        VerificationError {
            code: <&str>::from(self.reason).to_owned(),
            message: self.message.clone(),
        }
    }
}

/// How one delivery attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// The provider accepted the request.
    Delivered,
    /// Try again after the server backoff, or later when the provider asked.
    Retry {
        /// Why this attempt failed.
        error: AttemptFailure,
        /// A provider-requested delay, clipped to the deadline by Postgres.
        retry_after: Option<Duration>,
    },
    /// Fail the dispatch without another attempt.
    Terminal(AttemptFailure),
    /// Shutdown abandoned the attempt; return it with its attempt refunded.
    Release,
}

impl Attempt {
    /// A retry with no provider-requested delay.
    fn retry(reason: DeliveryFailureReason, message: &str) -> Self {
        Self::Retry {
            error: failure(reason, message),
            retry_after: None,
        }
    }

    /// A terminal failure.
    fn terminal(reason: DeliveryFailureReason, message: &str) -> Self {
        Self::Terminal(failure(reason, message))
    }
}

/// Owner of claiming, resolving, delivering, and settling Operator dispatches.
pub struct OperatorWorker {
    /// Wyrd Postgres owner that opens every tenant-scoped claim, read, and
    /// settlement transaction.
    postgres: WyrdPostgres,
    /// Operator pool for the cross-tenant due list.
    operator: OperatorPool,
    /// Delivery ceilings and fenced transitions.
    queue: OperatorDispatchQueue,
    /// Shared claim loop owning Operator execution capacity (separate from
    /// the Verifier pool), admission, and drain.
    claims: ClaimLoop,
    /// Resolver of the subject's authority as it is at each attempt.
    authority: BackgroundAuthority,
    /// Permission checker each attempt is authorized with.
    auth: AuthHandles,
    /// Outbox each attempt's authorization decision is staged on.
    outbox: Arc<ScribeOutbox>,
    /// Credential owner that opens stored connection secrets.
    secrets: OperatorSecrets,
    /// Provider wire adapters.
    delivery: OperatorDelivery,
    /// Runtime bounds.
    limits: RuntimeLimits,
}

impl OperatorWorker {
    /// Build a worker over the Wyrd Postgres owner and the operator pool that
    /// authorizes attempts with `auth` under what `authority` resolves and
    /// stages each decision on `outbox`.
    #[must_use]
    pub fn new(
        postgres: WyrdPostgres,
        operator: OperatorPool,
        (authority, auth, outbox): (BackgroundAuthority, AuthHandles, Arc<ScribeOutbox>),
        secrets: OperatorSecrets,
        delivery: OperatorDelivery,
        limits: RuntimeLimits,
    ) -> Self {
        Self {
            claims: ClaimLoop::new(
                postgres.clone(),
                Some(OperatorPermits::new(
                    limits.operator_global_permits,
                    limits.operator_tenant_permits,
                )),
                Arc::new(Semaphore::new(limits.operator_global_permits.max(1))),
                None,
                &limits,
            ),
            postgres,
            operator,
            queue: OperatorDispatchQueue::new(
                limits.operator_attempts,
                limits.operator_deadline,
                limits.operator_lease,
            ),
            authority,
            auth,
            outbox,
            secrets,
            delivery,
            limits,
        }
    }

    /// Let `crash` panic this worker's loop.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_crash(mut self, crash: CapabilityCrash) -> Self {
        self.claims.arm_crash(crash);
        self
    }

    /// Claim and deliver dispatches until `stop` is cancelled, then drain.
    ///
    /// Delivery runs on the shared [`ClaimLoop`] exactly like the Verifier
    /// runner: each round claims one dispatch per due tenant with capacity;
    /// on `stop` no claim is admitted, in-flight attempts get the drain grace,
    /// and the rest are cancelled and released with their attempt refunded.
    ///
    /// # Panics
    /// Panics under `test-support` when a test armed an Operator-worker crash.
    pub async fn run(self: Arc<Self>, stop: CancellationToken) {
        self.claims.run(&self, stop).await;
    }

    /// Resolve, authorize, decrypt, and deliver one attempt.
    ///
    /// Never fails: every failure becomes the [`Attempt`] it maps to. The
    /// decrypted credential lives only inside this call.
    async fn attempt(
        &self,
        tenant: DataTenantId,
        dispatch: &ClaimedDispatch,
        timeout: Duration,
    ) -> Attempt {
        let Ok(context) =
            serde_json::from_value::<OperatorFailureContext>(dispatch.failure_context.clone())
        else {
            return Attempt::terminal(
                DeliveryFailureReason::InvalidRequest,
                "the frozen failure context is malformed",
            );
        };
        let action = match self.resolve(tenant, dispatch).await {
            Ok(action) => action,
            Err(attempt) => return attempt,
        };
        let credentials = CredentialOpener {
            postgres: &self.postgres,
            secrets: &self.secrets,
        };
        let (secret, origin) = match credentials.open(tenant, &action).await {
            Ok(Some((secret, origin))) => (Some(secret), origin),
            Ok(None) => (None, None),
            Err(attempt) => return attempt,
        };
        self.delivery
            .send(&action, secret.as_ref(), origin.as_ref(), &context, timeout)
            .await
    }

    /// The action this attempt may deliver: authorize the subject, then take
    /// the channel the dispatch froze, or the HTTP request its digest names on
    /// the immutable owner Card.
    ///
    /// A frozen channel is sent as it was frozen, whatever the destination
    /// says now; the destination itself must still exist and be active.
    ///
    /// # Errors
    /// Returns [`Self::authorize`]'s attempt; a retry for a transient registry
    /// failure; and a terminal
    /// [`DeliveryFailureReason::DestinationUnavailable`] or
    /// [`DeliveryFailureReason::OperatorUnavailable`] when nothing matches.
    async fn resolve(
        &self,
        tenant: DataTenantId,
        dispatch: &ClaimedDispatch,
    ) -> Result<OperatorAction, Attempt> {
        let registry_down = || {
            Attempt::retry(
                DeliveryFailureReason::CredentialStoreUnavailable,
                "the registry is unavailable",
            )
        };
        let mut conn = self
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(|_| registry_down())?;
        self.authorize(&mut conn, dispatch).await?;
        if let Some(frozen) = &dispatch.destination {
            return get_destination(&mut conn, frozen.destination_id)
                .await
                .map_err(|_| registry_down())?
                .filter(|stored| stored.status == OperatorConnectionStatus::Active)
                .map(|_| OperatorAction::Notify {
                    channel: frozen.channel.clone(),
                })
                .ok_or_else(|| {
                    Attempt::terminal(
                        DeliveryFailureReason::DestinationUnavailable,
                        "the notification destination is missing or disabled",
                    )
                });
        }
        let unavailable = || {
            Attempt::terminal(
                DeliveryFailureReason::OperatorUnavailable,
                "the frozen HTTP reaction no longer resolves",
            )
        };
        let card = get_card_by_uid(&mut conn, &dispatch.owner_card_uid)
            .await
            .map_err(|error| {
                if error.status() >= 500 {
                    registry_down()
                } else {
                    unavailable()
                }
            })?;
        http_reaction(&card.spec, &dispatch.reaction)
            .map(OperatorAction::Http)
            .ok_or_else(unavailable)
    }

    /// Require that the execution's subject may still send this reaction, and
    /// audit the decision.
    ///
    /// The subject's current grants are resolved on `conn` as they were at
    /// acceptance, then restricted by the authority the execution froze: a
    /// revoked grant stops the next attempt and a newer one widens nothing.
    /// A destination needs `destinations:invoke` on itself, an HTTP reaction
    /// `destinations:invoke` for the workspace.
    ///
    /// # Errors
    /// Returns a terminal [`DeliveryFailureReason::AuthorityRefused`] when the
    /// subject is inactive or lacks the permission, and a retry
    /// [`DeliveryFailureReason::AuthorityUnavailable`] when its authority
    /// cannot be read.
    async fn authorize(
        &self,
        conn: &mut TenantConn<'_>,
        dispatch: &ClaimedDispatch,
    ) -> Result<(), Attempt> {
        let refused = || {
            Attempt::terminal(
                DeliveryFailureReason::AuthorityRefused,
                "the subject may no longer send this reaction",
            )
        };
        let resolved = match dispatch.origin {
            ExecutionOrigin::Schedule | ExecutionOrigin::Group => {
                self.authority
                    .resolve(conn, dispatch.subject, &dispatch.owner_card_uid)
                    .await
            }
            ExecutionOrigin::Manual | ExecutionOrigin::PullRequest => {
                self.authority.accountable(conn, dispatch.subject).await
            }
        };
        let current = match resolved {
            Ok(Ok(current)) => current,
            Ok(Err(AuthorityRefusal::Rejected(_))) => return Err(refused()),
            Ok(Err(AuthorityRefusal::Unavailable)) | Err(_) => {
                return Err(Attempt::retry(
                    DeliveryFailureReason::AuthorityUnavailable,
                    "the subject's authority is unavailable",
                ));
            }
        };
        let mut caller =
            Caller::accepted(current.authority(), current.attribution().act_principal_id);
        caller.principal.effective_permissions = caller
            .principal
            .effective_permissions
            .restricted_by(Arc::new(dispatch.authority.ceiling().clone()));
        let (required, resource) = match &dispatch.destination {
            Some(frozen) => (
                Permission::destination(frozen.destination_id, wyrd_spec::auth::Action::Invoke),
                format!("destination:{}", frozen.destination_id),
            ),
            None => (
                Permission::destinations_invoke(),
                format!("operator.dispatch:{}", dispatch.lease.dispatch_id),
            ),
        };
        audit::authorize(
            &self.auth,
            &self.outbox,
            &caller,
            &required,
            DELIVER,
            &resource,
        )
        .map_err(|_| refused())
    }

    /// Apply one attempt's fenced settlement, record its outcome once the
    /// settlement commits, and return its telemetry label.
    ///
    /// A retry waits the server backoff for this attempt number, or longer
    /// when the provider asked; Postgres clips the next attempt to the
    /// dispatch deadline and fails the row once the budget or deadline is
    /// spent.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the tenant transaction or settlement fails.
    async fn settle(
        &self,
        tenant: DataTenantId,
        dispatch: &ClaimedDispatch,
        attempt: Attempt,
    ) -> Result<&'static str, SqlError> {
        let lease = dispatch.lease;
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let reason = match &attempt {
            Attempt::Terminal(error) | Attempt::Retry { error, .. } => Some(error.reason),
            Attempt::Delivered | Attempt::Release => None,
        };
        let mut next_attempt_at = None;
        let outcome = match attempt {
            Attempt::Delivered => settled(self.queue.deliver(&mut conn, lease).await?, "delivered"),
            Attempt::Terminal(error) => settled(
                self.queue.fail(&mut conn, lease, &error.stored()).await?,
                "failed",
            ),
            Attempt::Release => settled(self.queue.release(&mut conn, lease).await?, "released"),
            Attempt::Retry { error, retry_after } => {
                let backoff = self.limits.operator_backoff(dispatch.attempt);
                let delay = retry_after.map_or(backoff, |after| after.max(backoff));
                match self
                    .queue
                    .retry(&mut conn, lease, &error.stored(), delay)
                    .await?
                {
                    RetryOutcome::Scheduled(at) => {
                        next_attempt_at = Some(at);
                        "retrying"
                    }
                    RetryOutcome::Exhausted => "failed",
                    RetryOutcome::StaleLease => "stale_lease",
                }
            }
        };
        conn.commit().await?;
        // A released or lost claim settles nothing, so it names no outcome.
        if let Ok(outcome) = DeliveryOutcome::from_str(outcome) {
            self.record(
                tenant,
                DeliveryRecord {
                    attribution: Attribution::new(dispatch.subject, dispatch.actor),
                    destination: dispatch.destination.as_ref(),
                    failure_context: &dispatch.failure_context,
                    attempt: dispatch.attempt,
                    outcome,
                    reason,
                    next_attempt_at,
                    occurred_at: Utc::now(),
                },
            );
        }
        Ok(outcome)
    }

    /// Stage one outcome on the process outbox; a row that cannot be built is
    /// logged and lost, and never affects the delivery.
    fn record(&self, tenant: DataTenantId, record: DeliveryRecord<'_>) {
        match record.into_write() {
            Ok(write) => {
                self.outbox.stage(tenant, write);
            }
            Err(error) => {
                tracing::error!(%error, "a delivery outcome was not recorded");
            }
        }
    }
}

/// Opener of the stored connection credential one send attaches.
///
/// The worker and the notification test share it, so both resolve credentials
/// here and nowhere else.
struct CredentialOpener<'a> {
    /// Wyrd Postgres owner of the stored connections.
    postgres: &'a WyrdPostgres,
    /// Credential owner that opens their sealed secrets.
    secrets: &'a OperatorSecrets,
}

impl CredentialOpener<'_> {
    /// Re-check the connection authority and decrypt the latest credential.
    ///
    /// Returns the credential with the connection's stored `http` origin
    /// (`None` for other providers), read fresh for this attempt so a
    /// path-only URL follows the connection. Returns `None` for an action
    /// that names no connection. The same
    /// predicate registration used runs before decryption, so a disabled,
    /// renamed-provider, or re-pointed connection fails closed here.
    ///
    /// # Errors
    /// Returns a terminal [`DeliveryFailureReason::ConnectionUnavailable`] or
    /// [`DeliveryFailureReason::CredentialInvalid`], or a retry
    /// [`DeliveryFailureReason::CredentialStoreUnavailable`] when Postgres or
    /// the key provider is unavailable.
    async fn open(
        &self,
        tenant: DataTenantId,
        action: &OperatorAction,
    ) -> Result<Option<(ConnectionSecret, Option<HttpsOrigin>)>, Attempt> {
        let Some((provider, name)) = action.connection() else {
            return Ok(None);
        };
        let store_down = || {
            Attempt::retry(
                DeliveryFailureReason::CredentialStoreUnavailable,
                "the credential store is unavailable",
            )
        };
        let mut conn = self
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(|_| store_down())?;
        let stored = find_connection(&mut conn, provider, name)
            .await
            .map_err(|_| store_down())?;
        drop(conn);
        let Some(stored) = stored.filter(|stored| {
            stored.view.status == OperatorConnectionStatus::Active
                && action.matches_authority(&stored.view.config)
        }) else {
            return Err(Attempt::terminal(
                DeliveryFailureReason::ConnectionUnavailable,
                &format!("no active {provider} connection named {name} with matching authority"),
            ));
        };
        let plaintext = self
            .secrets
            .open(tenant, &stored)
            .await
            .map_err(|error| match error {
                KmsError::Unavailable { .. }
                | KmsError::Config { .. }
                | KmsError::KeyNotAllowed => {
                    tracing::warn!(%error, "operator credential cannot be opened yet");
                    store_down()
                }
                KmsError::UnknownFormat
                | KmsError::Authentication
                | KmsError::InvalidDek
                | KmsError::Encrypt => Attempt::terminal(
                    DeliveryFailureReason::CredentialInvalid,
                    "the stored credential failed authentication",
                ),
            })?;
        let origin = match stored.view.config {
            OperatorConnectionConfig::Http { origin, .. } => Some(origin),
            OperatorConnectionConfig::Slack { .. } | OperatorConnectionConfig::PagerDuty {} => None,
        };
        let secret = serde_json::from_slice(&plaintext).map_err(|_| {
            Attempt::terminal(
                DeliveryFailureReason::CredentialInvalid,
                "the stored credential is malformed",
            )
        })?;
        Ok(Some((secret, origin)))
    }
}

impl LeasedWork for OperatorWorker {
    type Claim = ClaimedDispatch;
    type Change = Vec<ExhaustedDispatch>;

    const CAPABILITY: RuntimeCapability = RuntimeCapability::OperatorWorker;
    const ACTIVE_GAUGE: Option<&'static str> =
        Some(wyrd_server_foundation::metrics::OPERATOR_ACTIVE_DISPATCHES);

    /// Every tenant with due dispatches, most overdue first.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the cross-tenant read fails.
    async fn due_tenants(&self) -> Result<Vec<DataTenantId>, SqlError> {
        Ok(self.queue.due_tenants(&self.operator).await?)
    }

    /// Fail the tenant's exhausted dispatches, then claim its next due one
    /// under a fresh lease.
    ///
    /// Claims at most one dispatch whatever `limit` allows; the loop then
    /// keeps the tenant for its next pass.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the claim fails.
    // ponytail: one dispatch per statement, since per-tenant delivery permits
    // bound Operator throughput; batch the dispatch claim if that changes.
    async fn claim(
        &self,
        conn: &mut TenantConn<'_>,
        _limit: u32,
    ) -> Result<(Vec<ClaimedDispatch>, Vec<ExhaustedDispatch>), SqlError> {
        let exhausted = self.queue.exhaust(conn).await?;
        let claimed = self.queue.claim(conn).await?;
        Ok((claimed.into_iter().collect(), exhausted))
    }

    /// Record the dispatches a committed claim failed. Until the commit, the
    /// holder of an expired lease may still settle one of them otherwise.
    fn committed(&self, tenant: DataTenantId, exhausted: Vec<ExhaustedDispatch>) {
        for dispatch in exhausted {
            self.record(
                tenant,
                DeliveryRecord {
                    attribution: dispatch.attribution,
                    destination: dispatch.destination.as_ref(),
                    failure_context: &dispatch.failure_context,
                    attempt: dispatch.attempts,
                    outcome: DeliveryOutcome::Failed,
                    reason: Some(dispatch.reason),
                    next_attempt_at: None,
                    occurred_at: Utc::now(),
                },
            );
        }
    }

    /// Attempt one claimed dispatch and apply its single settlement.
    ///
    /// The claim loop holds its permit until settlement. `abandon` cancels the attempt and
    /// releases the lease; a retryable failure observed after `stop` is also
    /// released, since the process, not the dispatch, failed. The attempt
    /// runs in one `operator.dispatch` span naming the scrubbed dispatch and
    /// failed execution identities, which relates it to that execution's attempt trace.
    /// Delivery is bounded by its own permits, so it never reports a
    /// shared-resource refusal and always resolves to `false`.
    #[tracing::instrument(
        name = "operator.dispatch",
        skip_all,
        fields(dispatch_id = %dispatch.lease.dispatch_id, execution_id = %dispatch.execution_id, attempt = dispatch.attempt)
    )]
    async fn process(
        self: Arc<Self>,
        tenant: DataTenantId,
        dispatch: ClaimedDispatch,
        stop: CancellationToken,
        abandon: CancellationToken,
        _spawned_at: Instant,
    ) -> bool {
        let started = Instant::now();
        let timeout = self.limits.operator_attempt_timeout.min(dispatch.remaining);
        let attempt = tokio::select! {
            () = abandon.cancelled() => Attempt::Release,
            attempt = tokio::time::timeout(timeout, self.attempt(tenant, &dispatch, timeout)) => {
                attempt.unwrap_or_else(|_| Attempt::retry(DeliveryFailureReason::AttemptTimedOut, "the delivery attempt exceeded its timeout"))
            }
        };
        let attempt = match attempt {
            Attempt::Retry { .. } if stop.is_cancelled() => Attempt::Release,
            attempt => attempt,
        };
        let outcome = match self.settle(tenant, &dispatch, attempt).await {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::error!(dispatch_id = %dispatch.lease.dispatch_id, %error, "operator settlement failed; the lease will expire");
                "settlement_failed"
            }
        };
        tracing::info!(dispatch_id = %dispatch.lease.dispatch_id, attempt = dispatch.attempt, outcome, "operator dispatch attempt settled");
        metrics::counter!(
            wyrd_server_foundation::metrics::OPERATOR_DISPATCH_ATTEMPTS_TOTAL,
            "outcome" => outcome
        )
        .increment(1);
        metrics::histogram!(
            wyrd_server_foundation::metrics::OPERATOR_DISPATCH_DURATION_SECONDS,
            "outcome" => outcome
        )
        .record(started.elapsed().as_secs_f64());
        false
    }

    /// Release a dispatch claimed after shutdown began, attempt refunded.
    async fn release_late(&self, tenant: DataTenantId, dispatch: &ClaimedDispatch) {
        if let Err(error) = self.settle(tenant, dispatch, Attempt::Release).await {
            tracing::error!(dispatch_id = %dispatch.lease.dispatch_id, %error, "releasing a late operator claim failed; the lease will expire");
        }
    }
}

/// The provider wire of every supported Operator action.
///
/// Owns the deployment's SSRF address policy and the provider endpoints.
/// Every request — fixed provider or authored URL — gets a client screened
/// and pinned to the destination's resolved addresses, built with this
/// attempt's timeout, and never follows a redirect on its own.
#[derive(Debug, Clone)]
pub struct OperatorDelivery {
    /// Address policy every destination is screened under.
    http: ScreenedHttp,
    /// Slack and PagerDuty endpoints.
    endpoints: ProviderEndpoints,
}

impl OperatorDelivery {
    /// Deliver through `endpoints` under `http`'s address policy.
    #[must_use]
    pub const fn new(http: ScreenedHttp, endpoints: ProviderEndpoints) -> Self {
        Self { http, endpoints }
    }

    /// Render and send one Operator action with its optional credential.
    ///
    /// `origin` is the named `http` connection's stored origin for this
    /// attempt; a path-only HTTP URL is sent there.
    ///
    /// Never fails: every failure is classified into an [`Attempt`].
    pub async fn send(
        &self,
        action: &OperatorAction,
        secret: Option<&ConnectionSecret>,
        origin: Option<&HttpsOrigin>,
        context: &OperatorFailureContext,
        timeout: Duration,
    ) -> Attempt {
        match (action, secret) {
            (
                OperatorAction::Notify {
                    channel:
                        NotifyChannel::Slack {
                            channel_id, text, ..
                        },
                },
                Some(ConnectionSecret::Token { value }),
            ) => match slack::message(channel_id, text, context) {
                Ok(body) => self.slack(value, &body, timeout).await,
                Err(attempt) => attempt,
            },
            (
                OperatorAction::Notify {
                    channel:
                        NotifyChannel::PagerDuty {
                            route,
                            severity,
                            summary,
                            dedup_key,
                            ..
                        },
                },
                Some(ConnectionSecret::Token { value }),
            ) => {
                match pager_duty::event(
                    value,
                    route,
                    *severity,
                    summary,
                    dedup_key.as_deref(),
                    context,
                ) {
                    Ok(body) => self.pager_duty(&body, timeout).await,
                    Err(attempt) => attempt,
                }
            }
            (
                OperatorAction::Http(HttpAction {
                    method,
                    url,
                    headers,
                    body,
                    auth,
                    timeout_seconds,
                    expect_status,
                    ..
                }),
                secret,
            ) if auth.is_some() == secret.is_some() => {
                let timeout = timeout_seconds.map_or(timeout, |seconds| {
                    timeout.min(Duration::from_secs(u64::from(
                        seconds.min(MAX_ATTEMPT_SECONDS),
                    )))
                });
                let request = match HttpRequest::render(
                    *method,
                    url,
                    origin,
                    headers,
                    body.as_ref(),
                    context,
                ) {
                    Ok(request) => request,
                    Err(reason) => {
                        return Attempt::terminal(DeliveryFailureReason::InvalidRequest, &reason);
                    }
                };
                let credential = auth
                    .as_ref()
                    .zip(secret)
                    .map(|(auth, secret)| Credential { auth, secret });
                self.http(request, credential, *expect_status, timeout)
                    .await
            }
            _ => Attempt::terminal(
                DeliveryFailureReason::CredentialInvalid,
                "the stored credential does not fit the Operator's provider",
            ),
        }
    }

    /// Send the fixed synthetic test message to `channel`, once.
    ///
    /// Only the target's routing and severity are used: its templates are not
    /// rendered, so the message carries no verification data.
    ///
    /// Never fails: every failure is classified into an [`Attempt`], and the
    /// caller must not resend one it is offered to retry.
    async fn send_test(
        &self,
        channel: &NotifyChannel,
        secret: &ConnectionSecret,
        test_id: DestinationTestId,
        timeout: Duration,
    ) -> Attempt {
        let ConnectionSecret::Token { value } = secret else {
            return Attempt::terminal(
                DeliveryFailureReason::CredentialInvalid,
                "the stored credential does not fit the Operator's provider",
            );
        };
        match channel {
            NotifyChannel::Slack { channel_id, .. } => {
                self.slack(value, &slack::test_message(channel_id), timeout)
                    .await
            }
            NotifyChannel::PagerDuty {
                route, severity, ..
            } => {
                let body = pager_duty::test_event(value, route, *severity, test_id);
                self.pager_duty(&body, timeout).await
            }
        }
    }

    /// `chat.postMessage` with the bot token, attached after the endpoint is
    /// screened; a 2xx reply is classified by [`slack::outcome`].
    async fn slack(&self, token: &SecretBearer, body: &Value, timeout: Duration) -> Attempt {
        let response = match self
            .post_json(&self.endpoints.slack, Some(token), body, timeout)
            .await
        {
            Ok(response) => response,
            Err(attempt) => return attempt,
        };
        if let Some(attempt) = status_failure(&response) {
            return attempt;
        }
        let Ok(bytes) = bounded_body(response).await else {
            return Attempt::retry(
                DeliveryFailureReason::DestinationUnreachable,
                "the Slack response was cut short",
            );
        };
        slack::outcome(&bytes)
    }

    /// Events API v2 enqueue; the routing key rides in the body.
    async fn pager_duty(&self, body: &Value, timeout: Duration) -> Attempt {
        match self
            .post_json(&self.endpoints.pager_duty, None, body, timeout)
            .await
        {
            Ok(response) => status_failure(&response).unwrap_or(Attempt::Delivered),
            Err(attempt) => attempt,
        }
    }

    /// Send an authored HTTP request, following at most [`MAX_REDIRECTS`]
    /// same-origin redirects.
    ///
    /// Each effective URL, initial or redirected, is resolved, screened, and
    /// pinned first; only then is the already-authorized `credential`
    /// rendered onto the request built from that screened client. A blocked,
    /// unresolved, or cross-origin destination therefore never sees a
    /// credential header built.
    async fn http(
        &self,
        mut request: HttpRequest,
        credential: Option<Credential<'_>>,
        expect_status: Option<u16>,
        timeout: Duration,
    ) -> Attempt {
        for _ in 0..=MAX_REDIRECTS {
            let client = match self.client(&request.url, timeout).await {
                Ok(client) => client,
                Err(attempt) => return attempt,
            };
            let mut builder = client
                .request(request.method.clone(), request.url.clone())
                .headers(request.headers.clone());
            if let Some(credential) = &credential {
                builder = match credential.attach(builder) {
                    Ok(builder) => builder,
                    Err(attempt) => return attempt,
                };
            }
            if let Some(body) = &request.body {
                builder = builder.json(body);
            }
            let response = match builder.send().await {
                Ok(response) => response,
                Err(error) => return transport_failure(&error),
            };
            let status = response.status();
            if status.is_redirection() {
                let next = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|location| location.to_str().ok())
                    .and_then(|location| request.url.join(location).ok());
                let Some(next) = next.filter(|next| next.origin() == request.url.origin()) else {
                    return Attempt::terminal(
                        DeliveryFailureReason::DestinationRejected,
                        "the destination redirected to another origin",
                    );
                };
                request.url = next;
                continue;
            }
            return match expect_status {
                Some(expected) if status.as_u16() == expected => Attempt::Delivered,
                Some(expected) if status.is_success() => Attempt::terminal(
                    DeliveryFailureReason::ProviderRejected,
                    &format!("the destination answered {status}, expected {expected}"),
                ),
                _ => status_failure(&response).unwrap_or(Attempt::Delivered),
            };
        }
        Attempt::terminal(
            DeliveryFailureReason::DestinationRejected,
            "the destination redirected too often",
        )
    }

    /// POST `body` as JSON to `url` through a screened client, attaching
    /// `bearer` as a sensitive `Authorization` header only after screening.
    ///
    /// # Errors
    /// Returns the classified attempt when screening, the bearer header, or
    /// the send fails.
    async fn post_json(
        &self,
        url: &Url,
        bearer_token: Option<&SecretBearer>,
        body: &Value,
        timeout: Duration,
    ) -> Result<Response, Attempt> {
        let mut builder = self.client(url, timeout).await?.post(url.clone());
        if let Some(token) = bearer_token {
            builder = builder.header(reqwest::header::AUTHORIZATION, bearer(token.expose())?);
            credential_attached();
        }
        builder
            .json(body)
            .send()
            .await
            .map_err(|error| transport_failure(&error))
    }

    /// A client screened and pinned to `url`'s addresses with `timeout`.
    ///
    /// # Errors
    /// Returns a terminal [`DeliveryFailureReason::DestinationRejected`] for a
    /// blocked address and a retry
    /// [`DeliveryFailureReason::DestinationUnreachable`] when the name does not
    /// resolve.
    async fn client(&self, url: &Url, timeout: Duration) -> Result<Client, Attempt> {
        self.http
            .with_timeout(timeout)
            .client_for(url)
            .await
            .map_err(|error| match error {
                ScreenError::Blocked => Attempt::terminal(
                    DeliveryFailureReason::DestinationRejected,
                    "the destination resolves to a blocked address",
                ),
                ScreenError::Unresolved | ScreenError::Client => Attempt::retry(
                    DeliveryFailureReason::DestinationUnreachable,
                    "the destination could not be resolved",
                ),
            })
    }
}

/// One rendered HTTP Operator request without its credential.
///
/// Holds only nonsecret state; the credential is added per screened send by
/// [`Credential::attach`].
struct HttpRequest {
    /// Method.
    method: Method,
    /// Effective URL; its origin equals the template's literal origin.
    url: Url,
    /// Rendered authored headers and `Idempotency-Key`.
    headers: HeaderMap,
    /// Rendered JSON body.
    body: Option<Value>,
}

impl HttpRequest {
    /// Render the authored request against `context`.
    ///
    /// A path-only (`/`-prefixed) `url` is joined to the connection
    /// `origin`; any other `url` keeps its literal origin. The effective URL
    /// must keep that origin, so a rendered value can never re-point a
    /// credential. No credential is touched here.
    ///
    /// # Errors
    /// Returns a reason for an invalid template, URL, or header, or a
    /// path-only URL without a connection origin.
    fn render(
        method: HttpMethod,
        url: &str,
        origin: Option<&HttpsOrigin>,
        headers: &BTreeMap<String, String>,
        body: Option<&Value>,
        context: &OperatorFailureContext,
    ) -> Result<Self, String> {
        let (origin, url) = if url.starts_with('/') {
            let origin = origin.ok_or("a path-only URL requires an http connection origin")?;
            (origin.clone(), format!("{}{url}", origin.as_str()))
        } else {
            (operator_url_origin(url)?, url.to_owned())
        };
        let url = Url::parse(&context.render(&url)?).map_err(|error| error.to_string())?;
        if HttpsOrigin::of_url(&url).ok().as_ref() != Some(&origin) {
            return Err("the rendered URL changed its origin".to_owned());
        }
        let mut rendered = HeaderMap::new();
        for (name, value) in headers {
            rendered.insert(
                HeaderName::try_from(name.as_str()).map_err(|error| error.to_string())?,
                HeaderValue::try_from(context.render(value)?).map_err(|error| error.to_string())?,
            );
        }
        rendered.insert(
            HeaderName::from_static("idempotency-key"),
            HeaderValue::try_from(context.dispatch_id.to_string())
                .map_err(|error| error.to_string())?,
        );
        Ok(Self {
            method: match method {
                HttpMethod::Get => Method::GET,
                HttpMethod::Post => Method::POST,
                HttpMethod::Put => Method::PUT,
                HttpMethod::Patch => Method::PATCH,
                HttpMethod::Delete => Method::DELETE,
            },
            url,
            headers: rendered,
            body: body.map(|body| render_json(body, context)).transpose()?,
        })
    }
}

/// An already-authorized HTTP credential not yet rendered into a header.
struct Credential<'a> {
    /// Authored auth scheme.
    auth: &'a HttpAuth,
    /// Decrypted secret of this attempt.
    secret: &'a ConnectionSecret,
}

impl Credential<'_> {
    /// Render the credential as a sensitive header onto `builder`, which
    /// must come from a client screened and pinned to its URL.
    ///
    /// # Errors
    /// Returns a terminal [`DeliveryFailureReason::CredentialInvalid`] when the
    /// secret does not fit the scheme or is not a valid header value.
    fn attach(&self, builder: RequestBuilder) -> Result<RequestBuilder, Attempt> {
        let invalid =
            |message: &str| Attempt::terminal(DeliveryFailureReason::CredentialInvalid, message);
        let (name, value) = match (self.auth, self.secret) {
            (HttpAuth::Bearer { .. }, ConnectionSecret::Token { value }) => {
                (reqwest::header::AUTHORIZATION, bearer(value.expose())?)
            }
            (HttpAuth::Basic { .. }, ConnectionSecret::Basic { username, password }) => {
                let pair = base64::engine::general_purpose::STANDARD.encode(format!(
                    "{}:{}",
                    username.expose(),
                    password.expose()
                ));
                (
                    reqwest::header::AUTHORIZATION,
                    sensitive(&format!("Basic {pair}"))
                        .map_err(|()| invalid("the basic credential is not a header value"))?,
                )
            }
            (HttpAuth::Header { name, .. }, ConnectionSecret::Token { value }) => (
                HeaderName::try_from(name.as_str())
                    .map_err(|_| invalid("the credential header name is invalid"))?,
                sensitive(value.expose())
                    .map_err(|()| invalid("the header credential is invalid"))?,
            ),
            _ => {
                return Err(invalid(
                    "the stored credential does not fit the auth scheme",
                ));
            }
        };
        credential_attached();
        Ok(builder.header(name, value))
    }
}

/// Count one credential attachment in unit tests; nothing in production.
#[cfg(test)]
fn credential_attached() {
    tests::ATTACHED.with(|attached| attached.set(attached.get() + 1));
}

/// Count one credential attachment in unit tests; nothing in production.
#[cfg(not(test))]
const fn credential_attached() {}

/// The HTTP reaction of `owner`'s bindings whose canonical digest is `digest`.
fn http_reaction(owner: &Spec, digest: &str) -> Option<HttpAction> {
    let (own, components): (&[VerificationBinding], &[_]) = match owner {
        Spec::Agent(agent) => (&agent.verified_by, &[]),
        Spec::Service(service) => (&service.verified_by, &service.components),
        _ => return None,
    };
    own.iter()
        .chain(
            components
                .iter()
                .flat_map(|component| &component.verified_by),
        )
        .flat_map(VerificationBinding::reactions)
        .find_map(|(_, reaction)| match reaction {
            Reaction::Http(action)
                if SpecHash::of(reaction).is_ok_and(|hash| hash.to_string() == digest) =>
            {
                Some(action.clone())
            }
            _ => None,
        })
}

/// Render every string template inside a JSON body.
///
/// # Errors
/// Returns the first template error.
fn render_json(value: &Value, context: &OperatorFailureContext) -> Result<Value, String> {
    Ok(match value {
        Value::String(text) => Value::String(context.render(text)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| render_json(item, context))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| Ok((key.clone(), render_json(item, context)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

/// A sensitive `Bearer` authorization value.
///
/// # Errors
/// Returns a terminal [`DeliveryFailureReason::CredentialInvalid`] when the
/// token is not a header value.
fn bearer(token: &str) -> Result<HeaderValue, Attempt> {
    sensitive(&format!("Bearer {token}")).map_err(|()| {
        Attempt::terminal(
            DeliveryFailureReason::CredentialInvalid,
            "the stored token is not a header value",
        )
    })
}

/// A header value marked sensitive so HTTP tracing never prints it.
///
/// # Errors
/// Returns `()` when `value` is not a valid header value.
fn sensitive(value: &str) -> Result<HeaderValue, ()> {
    let mut value = HeaderValue::try_from(value).map_err(drop)?;
    value.set_sensitive(true);
    Ok(value)
}

/// Classify a non-success status, or `None` for 2xx.
///
/// 408, 429, and 5xx retry, honoring an integer `Retry-After`; every other
/// status is a terminal provider refusal.
fn status_failure(response: &Response) -> Option<Attempt> {
    let status = response.status();
    if status.is_success() {
        return None;
    }
    let message = format!("the destination answered {status}");
    Some(
        if status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
        {
            Attempt::Retry {
                error: failure(DeliveryFailureReason::ProviderTransient, &message),
                retry_after: response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(Duration::from_secs),
            }
        } else {
            Attempt::terminal(DeliveryFailureReason::ProviderRejected, &message)
        },
    )
}

/// Classify a send that produced no response; the request may have been
/// delivered, so every such failure retries (at-least-once).
fn transport_failure(error: &ReqwestError) -> Attempt {
    if error.is_builder() {
        Attempt::terminal(
            DeliveryFailureReason::InvalidRequest,
            "the request could not be built",
        )
    } else if error.is_timeout() {
        Attempt::retry(
            DeliveryFailureReason::AttemptTimedOut,
            "the destination did not answer in time",
        )
    } else {
        Attempt::retry(
            DeliveryFailureReason::DestinationUnreachable,
            "the destination could not be reached",
        )
    }
}

/// Read at most [`MAX_RESPONSE_BYTES`] of a response body.
///
/// # Errors
/// Returns the transport error when the body stream fails.
async fn bounded_body(mut response: Response) -> Result<Vec<u8>, ReqwestError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let take = (MAX_RESPONSE_BYTES - body.len()).min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if body.len() >= MAX_RESPONSE_BYTES {
            break;
        }
    }
    Ok(body)
}

/// An attempt failure with a stable `reason` and diagnostic `message`.
fn failure(reason: DeliveryFailureReason, message: &str) -> AttemptFailure {
    AttemptFailure {
        reason,
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    //! HTTP credentials are rendered only onto requests built from a client
    //! already screened and pinned to that effective URL.

    use std::cell::Cell;

    use chrono::Utc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_auth_oidc::AddressPolicy;
    use wyrd_spec::card::operator::DriftCounts;
    use wyrd_spec::ids::{
        BindingId, CardUid, ExecutionId, OperatorDispatchId, VerificationResultId,
    };
    use wyrd_spec::verification::VerificationVerdict;

    use super::*;

    thread_local! {
        /// Credential headers built on this test thread.
        pub(super) static ATTACHED: Cell<usize> = const { Cell::new(0) };
    }

    /// Credential headers built on this thread so far.
    fn attached() -> usize {
        ATTACHED.with(Cell::get)
    }

    /// A frozen failure context fixture.
    fn context() -> OperatorFailureContext {
        OperatorFailureContext {
            dispatch_id: OperatorDispatchId::new_v7(),
            execution_id: ExecutionId::new_v7(),
            result_id: VerificationResultId::new_v7(),
            binding_id: BindingId::new_v7(),
            verifier_card_uid: CardUid::from_uuid(uuid::Uuid::now_v7()).expect("v7 card uid"),
            verifier_ref: "verifier/drift@1.0.0".to_owned(),
            subject_uid: CardUid::from_uuid(uuid::Uuid::now_v7()).expect("v7 card uid"),
            subject_ref: "Service/owner@1.0.0".to_owned(),
            verdict: VerificationVerdict::Failed,
            completed_at: Utc::now(),
            summary: "failed".to_owned(),
            drift: Some(DriftCounts {
                drifted_features: 3,
                total_features: 10,
            }),
            group: None,
        }
    }

    /// An HTTP JSON body renders every `drift.*` count as a string value from
    /// the frozen context, and a context without drift counts refuses them.
    ///
    /// # Panics
    /// Panics when a rendered body differs.
    #[test]
    fn drift_counts_render_into_a_json_body() {
        let body = serde_json::json!({
            "counts": ["{{drift.drifted_features}}", "{{ drift.total_features }}"],
        });
        assert_eq!(
            render_json(&body, &context()).expect("drift fields render"),
            serde_json::json!({ "counts": ["3", "10"] })
        );
        let without = OperatorFailureContext {
            drift: None,
            ..context()
        };
        assert!(render_json(&body, &without).is_err());
    }

    /// A path-only URL renders onto the connection origin it is given and is
    /// refused without one; an absolute URL keeps its literal origin.
    #[test]
    fn path_only_url_renders_onto_the_connection_origin() {
        let origin = HttpsOrigin::parse("https://staging.example.com").expect("origin");
        let render = |url: &str, origin: Option<&HttpsOrigin>| {
            HttpRequest::render(
                HttpMethod::Post,
                url,
                origin,
                &BTreeMap::new(),
                None,
                &context(),
            )
        };
        let request = render("/v1/hook", Some(&origin)).expect("path-only renders");
        assert_eq!(request.url.as_str(), "https://staging.example.com/v1/hook");
        assert!(render("/v1/hook", None).is_err());
        let absolute = render("https://hooks.example.com/x", Some(&origin)).expect("absolute");
        assert_eq!(absolute.url.as_str(), "https://hooks.example.com/x");
    }

    /// An HTTP Operator posting to `url` with a header credential.
    ///
    /// # Panics
    /// Panics when the fixture spec does not parse.
    fn hook(url: &str) -> OperatorAction {
        serde_json::from_value(serde_json::json!({
            "kind": "http", "method": "post", "url": url,
            "auth": { "scheme": "header", "name": "x-api-key", "connection": "hooks" },
        }))
        .expect("hook spec parses")
    }

    /// The header credential fixture.
    fn secret() -> ConnectionSecret {
        ConnectionSecret::Token {
            value: SecretBearer::new("hook-key".to_owned()),
        }
    }

    /// Deliver `url` under `policy` and return the attempt with the number
    /// of credential headers built for it.
    async fn deliver(policy: AddressPolicy, url: &str) -> (Attempt, usize) {
        let delivery =
            OperatorDelivery::new(ScreenedHttp::new(policy), ProviderEndpoints::default());
        let before = attached();
        let attempt = delivery
            .send(
                &hook(url),
                Some(&secret()),
                None,
                &context(),
                Duration::from_secs(5),
            )
            .await;
        (attempt, attached() - before)
    }

    /// A blocked or unresolved initial URL fails before any credential header
    /// is built or any request sent.
    ///
    /// # Panics
    /// Panics when a credential is attached or a request reaches the mock.
    #[tokio::test]
    async fn blocked_and_unresolved_destinations_never_get_a_credential() {
        let mock = MockServer::start().await;
        let (blocked, built) = deliver(
            AddressPolicy::BlockInternal,
            &format!("{}/hook", mock.uri()),
        )
        .await;
        assert!(
            matches!(&blocked, Attempt::Terminal(error) if error.reason == DeliveryFailureReason::DestinationRejected),
            "{blocked:?}"
        );
        assert_eq!(built, 0, "a blocked destination gets no credential");
        let (unresolved, built) = deliver(
            AddressPolicy::AllowInternal,
            "https://wyrd-unresolvable.invalid/hook",
        )
        .await;
        assert!(
            matches!(&unresolved, Attempt::Retry { error, .. } if error.reason == DeliveryFailureReason::DestinationUnreachable),
            "{unresolved:?}"
        );
        assert_eq!(built, 0, "an unresolved destination gets no credential");
        assert!(mock.received_requests().await.expect("recorded").is_empty());
    }

    /// An allowed destination and each same-origin redirect are screened
    /// before their own credential attachment and receive the header; a
    /// cross-origin redirect is refused without attaching or sending.
    ///
    /// # Panics
    /// Panics when a credential count, header, or outcome differs.
    #[tokio::test]
    async fn each_screened_hop_attaches_its_own_credential() {
        let mock = MockServer::start().await;
        let other = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/start"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/next"))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/next"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/away"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/stolen", other.uri())),
            )
            .mount(&mock)
            .await;
        let (followed, built) = deliver(
            AddressPolicy::AllowInternal,
            &format!("{}/start", mock.uri()),
        )
        .await;
        assert_eq!(followed, Attempt::Delivered);
        assert_eq!(built, 2, "each hop attaches after its own screen");
        let keys: Vec<_> = mock
            .received_requests()
            .await
            .expect("recorded")
            .iter()
            .map(|request| request.headers.get("x-api-key").cloned())
            .collect();
        assert_eq!(keys.len(), 2);
        assert!(
            keys.iter()
                .all(|key| key.as_ref().is_some_and(|key| key == "hook-key"))
        );

        let (refused, built) = deliver(
            AddressPolicy::AllowInternal,
            &format!("{}/away", mock.uri()),
        )
        .await;
        assert!(
            matches!(&refused, Attempt::Terminal(error) if error.reason == DeliveryFailureReason::DestinationRejected),
            "{refused:?}"
        );
        assert_eq!(built, 1, "the refused redirect target gets no credential");
        assert!(
            other
                .received_requests()
                .await
                .expect("recorded")
                .is_empty()
        );
    }
}
