//! Server-local authentication and authorization state and background workers.

use std::ops::Deref;
use std::sync::Arc;

use wyrd_auth::authority::{AuthorityCache, StreamAuthority};
use wyrd_auth::connections::HumanConnections;
use wyrd_auth::issuance::{TenantTokenIssuer, TokenExchangeSettings};
use wyrd_auth::mail::ApplicationMail;
use wyrd_auth::pg_resolvers::{PgIssuerResolver, PgWorkloadBindingResolver};
use wyrd_auth::platform_login::PlatformLogin;
use wyrd_auth::social::SocialSignIn;
use wyrd_auth_issue::IssuingKey;
use wyrd_auth_verify::{ExternalVerifier, TokenVerifier};
use wyrd_kms::WyrdKms;
use wyrd_runtime::{PermissionCheck, RbacCheck};
use wyrd_server_foundation::{EngineWorker, ServerPostgres};
use wyrd_server_outbox::ScribeOutbox;
use wyrd_spec::error::WyrdError;

use crate::api_keys::{CARD_CHANNEL, GatewayApiKeys};
use crate::caller::Caller;
use crate::cookies::{DEFAULT_PUBLIC_URL, browser_sessions};
use crate::grants::TokenGrants;
use crate::source::TrustedIngress;

/// Minimum authentication handles needed by HTTP extractors, authentication
/// middleware, and protocol adapters.
///
/// Composition builds one bundle after the [`ServerAuth`] owner is complete,
/// and every state projection shares it: a clone is one `Arc` reference-count
/// increment and never copies [`ServerAuth`], which is read through [`Deref`].
/// Deliberately excludes `TenantPolicies`, `OperatorSecrets`, and domain
/// states.
#[derive(Clone)]
pub struct AuthHandles(Arc<AuthHandlesInner>);

/// The owners one [`AuthHandles`] bundle shares.
#[cfg_attr(any(test, feature = "test-support"), derive(Clone))]
struct AuthHandlesInner {
    /// Pooled PostgreSQL access for authority confirmation, route lookup, and
    /// grant transactions.
    postgres: Arc<ServerPostgres>,
    /// Server authentication and authorization owner.
    auth: ServerAuth,
    /// Shared Scribe outbox for staging authorization and grant audit events.
    outbox: Arc<ScribeOutbox>,
}

impl Deref for AuthHandles {
    type Target = ServerAuth;

    /// Borrow the shared authentication and authorization owner.
    fn deref(&self) -> &ServerAuth {
        &self.0.auth
    }
}

impl AuthHandles {
    /// Share the fully assembled `auth` with the process `postgres` and
    /// `outbox` it authorizes and records through.
    #[must_use]
    pub fn new(postgres: Arc<ServerPostgres>, auth: ServerAuth, outbox: Arc<ScribeOutbox>) -> Self {
        Self(Arc::new(AuthHandlesInner {
            postgres,
            auth,
            outbox,
        }))
    }

    /// Borrow the pooled PostgreSQL access authority reads and grants use.
    #[must_use]
    pub fn postgres(&self) -> &Arc<ServerPostgres> {
        &self.0.postgres
    }

    /// Borrow the Scribe outbox authorization and grant audit events stage on.
    #[must_use]
    pub fn outbox(&self) -> &Arc<ScribeOutbox> {
        &self.0.outbox
    }

    /// Change the authentication owner of a fixture before it is shared.
    ///
    /// A bundle something else already shares is copied first, so only this
    /// handle observes the change.
    #[cfg(any(test, feature = "test-support"))]
    pub fn auth_mut_for_test(&mut self) -> &mut ServerAuth {
        &mut Arc::make_mut(&mut self.0).auth
    }

    /// This fixture bundle's authentication owner bound to `postgres` and
    /// `outbox`, for a fixture that replaced either handle.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn rebound_for_test(
        &self,
        postgres: &Arc<ServerPostgres>,
        outbox: &Arc<ScribeOutbox>,
    ) -> Self {
        Self::new(
            Arc::clone(postgres),
            self.0.auth.clone(),
            Arc::clone(outbox),
        )
    }

    /// Build a [`TokenGrants`] runner bound to these handles for `request_id`.
    #[must_use]
    pub fn token_grants<'a>(&'a self, request_id: &'a str) -> TokenGrants<'a> {
        TokenGrants::new(self.postgres(), self, self.outbox(), request_id)
    }

    /// Admit `caller`'s live [`StreamAuthority`] before a protected read is
    /// dispatched, so any subject, delegation-actor, or credential change
    /// during the read is detected before its output is released.
    ///
    /// Work executed by SYSTEM (`caller.executed_by.is_some()`) keeps its
    /// frozen accepted authority and returns `None`.
    ///
    /// # Errors
    /// Returns [`WyrdError::AuthorizationUnavailable`] or
    /// [`WyrdError::PermissionUnauthenticated`] when the caller's authority is
    /// unusable or no longer matches current authority.
    pub async fn admit_stream(
        &self,
        caller: &Caller,
    ) -> Result<Option<StreamAuthority>, WyrdError> {
        if caller.executed_by.is_some() {
            return Ok(None);
        }
        StreamAuthority::admit(
            Arc::clone(&self.authority),
            self.postgres().wyrd().clone(),
            caller.principal.clone(),
            caller.delegation_chain.clone(),
        )
        .await
        .map(Some)
    }

    /// Build the tenant browser-session owner over these handles.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_500_INTERNAL` when no signing key or human-connection
    /// owner is configured.
    pub fn browser_sessions(
        &self,
    ) -> Result<wyrd_auth::browser_sessions::BrowserSessions, wyrd_spec::error::WyrdError> {
        browser_sessions(self, self.outbox())
    }
}

/// Authentication and authorization: token issuance and verification,
/// issuer/binding resolution, human and platform logins, and the permission
/// check every authorized operation evaluates.
#[derive(Clone)]
pub struct ServerAuth {
    /// Ed25519 key used to sign access and API-key tokens. Required for any token-issuance route.
    pub issuing_key: Option<Arc<IssuingKey>>,
    /// Verifies bearer tokens on every authenticated request. Required in production
    /// (enforced by `validate_production_settings`).
    pub token_verifier: Option<Arc<TokenVerifier>>,
    /// Verifies workload assertions at RFC 7523 `jwt-bearer` issuance; never
    /// used per request. Human ID tokens verify through the relying party
    /// owned by [`Self::human_connections`] and [`Self::platform_login`].
    pub external_verifier: Option<Arc<ExternalVerifier<PgIssuerResolver>>>,
    /// Resolves a tenant's trusted workload issuers from Postgres for `jwt-bearer`.
    pub trusted_issuer_resolver: Option<Arc<PgIssuerResolver>>,
    /// Resolves workload-to-principal bindings from Postgres for the JWT-bearer exchange path.
    pub workload_binding_resolver: Option<Arc<PgWorkloadBindingResolver>>,
    /// The deployment stored-secret facade every recoverable secret owner
    /// seals and opens through; `None` without `[kms]`, where only
    /// secret-free connections can be stored.
    pub kms: Option<Arc<WyrdKms>>,
    /// The tenant human-connection owner, built once at boot over the runtime
    /// store, facade, and screened HTTP. Human login, the callback, and
    /// connection administration all resolve human trust through it; the
    /// callback URL comes from [`Self::public_origin`].
    pub human_connections: Option<HumanConnections>,
    /// The platform federated-login owner, built once at boot when the
    /// platform plane and a signing key exist. The begin and callback routes
    /// share it, and with it one relying-party provider cache.
    pub platform_login: Option<PlatformLogin>,
    /// The shared social sign-in owner, built once at boot when the platform
    /// plane exists. Operator provider management, the social callbacks and
    /// the login-method listing share it and its provider cache.
    pub social_sign_in: Option<SocialSignIn>,
    /// The deployment's application mail, built once at boot when the
    /// platform plane exists. Operator relay management and invitation
    /// delivery share it; without it nothing is emailed.
    pub application_mail: Option<ApplicationMail>,
    /// TTL and delegation settings for token exchange responses.
    pub token_exchange_settings: TokenExchangeSettings,
    /// RBAC permission evaluator; an embedding deployment may supply its own
    /// at startup.
    pub permission_check: Arc<dyn PermissionCheck>,
    /// Process-local current authority, one snapshot per tenant. Every
    /// request's verified identity resolves its grants here from memory.
    pub authority: Arc<AuthorityCache>,
    /// The deployment's trusted ingress, through which every per-source
    /// admission window derives a request's source.
    pub trusted_ingress: TrustedIngress,
    /// The deployment's validated public origin (`WYRD_PUBLIC_URL`): every
    /// sign-in callback, issuer URL, browser redirect and exact `Origin`
    /// check uses it, whatever host a request names.
    pub public_origin: Arc<url::Url>,
}

impl Default for ServerAuth {
    /// No issuance, verification, resolvers, or logins, with RBAC permission
    /// checks and the local development public origin; unit-test shells
    /// start from this.
    ///
    /// # Panics
    /// Never: the default public URL is a static valid origin.
    fn default() -> Self {
        Self {
            issuing_key: None,
            token_verifier: None,
            external_verifier: None,
            trusted_issuer_resolver: None,
            workload_binding_resolver: None,
            kms: None,
            human_connections: None,
            platform_login: None,
            social_sign_in: None,
            application_mail: None,
            token_exchange_settings: TokenExchangeSettings::default(),
            permission_check: Arc::new(RbacCheck),
            authority: Arc::default(),
            trusted_ingress: TrustedIngress::default(),
            public_origin: Arc::new(
                url::Url::parse(DEFAULT_PUBLIC_URL)
                    .expect("invariant: the default public URL is a valid origin"),
            ),
        }
    }
}

impl ServerAuth {
    /// Build the one tenant issuance owner over the configured signing key.
    ///
    /// Every tenant grant route mints through this, so all five paths share
    /// the same activity checks, grant resolution, lifetimes, and audit, which
    /// the issuer stages on `audit`, the process audit outbox. Returns `None`
    /// when no signing key is configured.
    #[must_use]
    pub fn tenant_issuer(&self, audit: &Arc<ScribeOutbox>) -> Option<TenantTokenIssuer> {
        self.issuing_key.clone().map(|key| {
            TenantTokenIssuer::new(
                key,
                self.token_exchange_settings.clone(),
                Arc::clone(audit) as _,
            )
            .with_operator(
                self.human_connections
                    .as_ref()
                    .and_then(HumanConnections::operator_pool),
            )
        })
    }

    /// The current-authority propagation worker over `postgres`, which runs
    /// until `shutdown`.
    ///
    /// It applies every `wyrd_authorization` notification, so a committed
    /// access change stops a stale snapshot from serving as soon as it is
    /// heard, and confirms each cached tenant's revision every
    /// [`CONFIRM_INTERVAL`](wyrd_auth::authority::CONFIRM_INTERVAL), which
    /// bounds propagation when a notification is missed and is the only
    /// renewal of a snapshot's freshness. Requests never renew it.
    ///
    /// A Card listener drops cached workload root graphs of the tenant a
    /// Card change names, and every graph on a reset or a payload naming no
    /// tenant; graphs serve only while it listens.
    ///
    /// The same notification evicts the tokens gateway ingress exchanged for
    /// the named tenant's API keys from `api_keys`; a malformed notification
    /// or a listener reset evicts them all, so a committed credential or
    /// scope change never waits for an exchanged token's reuse window.
    pub fn refresh_worker(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        shutdown: tokio_util::sync::CancellationToken,
        api_keys: Arc<GatewayApiKeys>,
    ) -> EngineWorker {
        let postgres = postgres.clone();
        let authority = Arc::clone(&self.authority);
        (
            "authorization_cache",
            Box::pin(async move {
                let listener = postgres
                    .listener(wyrd_sql::queries::auth::AUTHORIZATION_CHANNEL)
                    .with_channel(CARD_CHANNEL);
                let listen = listener.watch_channels(
                    shutdown.clone(),
                    |live| {
                        api_keys.evict_all();
                        authority.cards_listening(live);
                    },
                    |channel, payload| {
                        if channel == CARD_CHANNEL {
                            authority.cards_changed(payload);
                            return;
                        }
                        match authority.notify(payload) {
                            Some(tenant) => api_keys.evict_tenant(tenant, false),
                            None => api_keys.evict_all(),
                        }
                    },
                );
                let confirm = async {
                    let mut ticks = tokio::time::interval(wyrd_auth::authority::CONFIRM_INTERVAL);
                    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        ticks.tick().await;
                        authority.confirm(&postgres).await;
                    }
                };
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    () = listen => {}
                    () = confirm => {}
                }
            }),
        )
    }

    /// The workspace-directory reconciliation worker over `postgres`, which
    /// runs until `shutdown`; `None` without the platform plane.
    ///
    /// Every `wyrd_contact` notification reprojects that User's entry, and
    /// every (re)subscription resynchronizes every live tenant, so a change
    /// made while the listener was down is reconciled once it is back.
    /// Discovery revalidates each entry before disclosing it, so a lagging
    /// projection may omit a workspace but never reveals a stale one.
    pub fn directory_worker(
        &self,
        postgres: &wyrd_sql::WyrdPostgres,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Option<EngineWorker> {
        let social = self.social_sign_in.clone()?;
        let postgres = postgres.clone();
        Some((
            "workspace_directory",
            Box::pin(async move {
                let (send, mut work) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
                let listener = postgres.listener(wyrd_sql::queries::auth::CONTACT_CHANNEL);
                let listen = listener.watch(
                    shutdown.clone(),
                    |listening| {
                        if listening {
                            let _ = send.send(None);
                        }
                    },
                    |payload| {
                        let _ = send.send(Some(payload.to_owned()));
                    },
                );
                let apply = async {
                    while let Some(item) = work.recv().await {
                        let applied = match item {
                            Some(payload) => social.reconcile_contact(&postgres, &payload).await,
                            None => social.reconcile_directory(&postgres).await,
                        };
                        if let Err(error) = applied {
                            tracing::warn!(%error, "workspace directory reconciliation failed");
                        }
                    }
                };
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    () = listen => {}
                    () = apply => {}
                }
            }),
        ))
    }

    /// The auth maintenance worker, which runs until `shutdown`.
    ///
    /// Every [`MAINTENANCE_INTERVAL`] it drains expired signup state and
    /// ended platform browser sessions one bounded batch at a time, so no
    /// public request ever purges. `None` without the platform plane, where
    /// there is no such state.
    pub fn maintenance_worker(
        &self,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Option<EngineWorker> {
        let social = self.social_sign_in.clone()?;
        let platform = self.platform_login.clone();
        Some((
            "auth_maintenance",
            Box::pin(async move {
                let drain = async {
                    let mut ticks = tokio::time::interval(MAINTENANCE_INTERVAL);
                    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        ticks.tick().await;
                        loop {
                            match social.purge_expired_signups().await {
                                Ok(0) => break,
                                Ok(_) => {}
                                Err(error) => {
                                    tracing::warn!(%error, "expired signup state purge failed");
                                    break;
                                }
                            }
                        }
                        if let Some(platform) = &platform {
                            loop {
                                match platform.sessions().purge_ended_browser_sessions().await {
                                    Ok(0) => break,
                                    Ok(_) => {}
                                    Err(error) => {
                                        tracing::warn!(%error, "ended platform session purge failed");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                };
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    () = drain => {}
                }
            }),
        ))
    }
}

/// How often auth maintenance purges expired state.
const MAINTENANCE_INTERVAL: std::time::Duration = std::time::Duration::from_mins(1);
