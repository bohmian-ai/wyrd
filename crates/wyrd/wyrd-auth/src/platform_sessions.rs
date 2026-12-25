//! Platform-scope session tokens.
//!
//! The platform plane follows the same two-layer shape as the tenant plane: a
//! credential is a bootstrap credential exchanged once for a short-lived token,
//! and every request thereafter presents the token. Request handling therefore
//! never reads credential material, a lookup prefix, or a credential record.
//!
//! What differs is what the token can say. A platform token carries no tenant,
//! no roles, and no delegation chain, so it cannot be mistaken for — or
//! replayed as — a tenant token, and authority is resolved from the principal's
//! grant at verification time rather than frozen at mint time.

use std::sync::Arc;

use chrono::{Duration, Utc};
use secrecy::SecretString;
use uuid::Uuid;
use wyrd_auth_issue::IssuingKey;
use wyrd_auth_verify::{PLATFORM_TOKEN_SCOPE, PlatformAccessTokenClaims};
use wyrd_runtime::audit::AuditStage;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId, PrincipalKindTag};
use wyrd_spec::auth::{PlatformBrowserMethod, PlatformBrowserSessionView, Sha256Hex};
use wyrd_spec::vala::api::{AuditDetail, AuditOutcome};
use wyrd_sql::queries::platform::console::{
    PlatformBrowserSessionRow, PlatformSessionAnchor, PlatformSessionWindows,
    insert_platform_browser_session, platform_password_by_id, platform_password_by_name,
    purge_ended_platform_browser_sessions, refresh_platform_browser_session,
    resolve_platform_browser_session, revoke_platform_browser_session,
};
use wyrd_sql::queries::platform::credentials::platform_credential_by_id;
use wyrd_sql::queries::platform::identity::{
    cancel_platform_reauth, finish_platform_login_state_tx, pin_platform_identity,
    platform_identity_by_subject_tx,
};
use wyrd_sql::queries::platform::principals::{
    PlatformPrincipalRow, platform_principal_by_id, platform_principal_by_id_tx,
};
use wyrd_sql::{OperatorPool, SqlError, TenantConn};

use crate::audit::{TOKEN_EXCHANGE_OPERATION, auth_event, principal_kind_tag};
use crate::platform_credentials::{PlatformCredentialError, authenticate_for_session};
use std::fmt::{Debug, Formatter, Result as FmtResult};

/// Default platform session lifetime.
///
/// Short for the same reason tenant access tokens are: a bearer token is
/// replayable until it expires, and the platform plane is the most privileged
/// surface in the deployment.
pub const DEFAULT_PLATFORM_TOKEN_TTL_MINUTES: i64 = 15;

/// The deadlines every platform browser session lives under: 15 minutes
/// idle, eight hours absolute, and the shared five-minute recent-proof
/// window destructive operations require.
pub const PLATFORM_BROWSER_WINDOWS: PlatformSessionWindows = PlatformSessionWindows {
    idle: std::time::Duration::from_mins(15),
    absolute: std::time::Duration::from_hours(8),
    recent: std::time::Duration::from_mins(5),
};

/// Most ended platform browser sessions one maintenance statement deletes.
const BROWSER_PURGE_BATCH: i64 = 1000;

/// A platform browser session resolved for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformBrowserSession {
    /// The session's durable id, never its cookie secret.
    pub id: Uuid,
    /// The principal the session acts as.
    pub principal_id: PrincipalId,
    /// The kind the directory stores for that principal.
    pub principal_kind: PrincipalKindTag,
    /// The session's safe metadata.
    pub view: PlatformBrowserSessionView,
}

impl PlatformBrowserSession {
    /// The resolved session from its row.
    fn from_row(row: PlatformBrowserSessionRow) -> Self {
        let principal_id = PrincipalId::new(row.principal_id);
        Self {
            id: row.id,
            principal_id,
            principal_kind: principal_kind_tag(&row.principal_kind),
            view: PlatformBrowserSessionView {
                principal_id,
                name: row.name,
                method: if row.password {
                    PlatformBrowserMethod::Password
                } else {
                    PlatformBrowserMethod::Oidc
                },
                expires_at: row.expires_at,
                idle_expires_at: row.idle_expires_at,
                recent: row.recent,
            },
        }
    }

    /// Refuse unless this session was signed in by `method`, the only one whose
    /// proof may refresh it.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when it was signed in another
    /// way.
    pub(crate) fn require_method(
        &self,
        method: PlatformBrowserMethod,
    ) -> Result<(), PlatformSessionError> {
        if self.view.method == method {
            Ok(())
        } else {
            Err(PlatformSessionError::Invalid)
        }
    }
}

/// A platform browser session just created, with its cookie secret
/// returned exactly once.
pub struct CreatedPlatformBrowserSession {
    /// The opaque cookie value; only its SHA-256 is stored.
    pub cookie: SecretString,
    /// The new session.
    pub session: PlatformBrowserSession,
}

impl Debug for CreatedPlatformBrowserSession {
    /// Formats the session and omits the cookie, its only copy.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("CreatedPlatformBrowserSession")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// The active platform principal a verified federated identity resolves
/// to on `conn`: its pinned subject, or on a first login the pre-registration
/// `match_claim` matches, which is pinned here.
///
/// The store's `subject IS NULL` predicate makes pinning a one-time
/// transition, so a concurrent second login pins nothing and is refused
/// rather than racing. The principal is re-read so a suspended one gets
/// nothing even with a valid provider token.
///
/// # Errors
/// Returns [`PlatformSessionError::Invalid`] when nothing matches or the
/// principal is not active, and [`PlatformSessionError::Store`] when the
/// store fails.
async fn federated_principal(
    conn: &mut TenantConn<'_>,
    issuer: &str,
    subject: &str,
    match_claim: Option<&str>,
) -> Result<PlatformPrincipalRow, PlatformSessionError> {
    let pinned = platform_identity_by_subject_tx(conn, issuer, subject).await?;
    let principal_id = if let Some(identity) = pinned {
        identity.principal_id
    } else {
        let Some(claim) = match_claim else {
            return Err(PlatformSessionError::Invalid);
        };
        pin_platform_identity(conn, issuer, claim, subject)
            .await?
            .ok_or(PlatformSessionError::Invalid)?
    };
    platform_principal_by_id_tx(conn, principal_id)
        .await?
        .filter(PlatformPrincipalRow::is_active)
        .ok_or(PlatformSessionError::Invalid)
}

/// The stored digest of a platform browser cookie value.
fn cookie_digest(cookie: &str) -> Sha256Hex {
    Sha256Hex::digest(cookie.as_bytes())
}

/// A platform session that was just minted.
#[derive(Debug)]
pub struct PlatformSession {
    /// The bearer token, presented on subsequent requests.
    pub token: SecretString,
    /// Principal the session acts as.
    pub principal_id: PrincipalId,
    /// Credential that minted it; revoking that credential ends this session.
    pub credential_id: Uuid,
}

/// A verified platform session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedPlatformSession {
    /// Principal the request acts as.
    pub principal_id: PrincipalId,
    /// The kind the directory stores for that principal, read here rather than
    /// carried in the token so a re-registered or corrected kind takes effect
    /// on the next request.
    pub principal_kind: PrincipalKindTag,
    /// Credential that minted the presented token, recorded in audit so an
    /// operation is traceable to the credential as well as the identity.
    ///
    /// `None` for a session established by federated login, where the identity
    /// is the whole story and no credential was presented.
    pub credential_id: Option<Uuid>,
}

/// Platform session failure.
#[derive(Debug, thiserror::Error)]
pub enum PlatformSessionError {
    /// The presented credential or token is unusable, for any reason.
    ///
    /// One variant on purpose: an unknown credential, a wrong secret, a
    /// malformed or expired token, a revoked credential, and a suspended
    /// principal must be indistinguishable, or the error becomes an oracle.
    #[error("invalid platform session")]
    Invalid,
    /// Signing or verification material failed.
    #[error("platform session key operation failed: {0}")]
    Key(String),
    /// The platform store could not be reached.
    #[error("platform session store failed: {0}")]
    Store(#[from] SqlError),
}

impl From<PlatformCredentialError> for PlatformSessionError {
    /// Narrow a credential failure to what a session caller may learn.
    ///
    /// Only two outcomes exist: the credential was not usable, whatever
    /// rejected it, or the store failed.
    fn from(error: PlatformCredentialError) -> Self {
        match error {
            PlatformCredentialError::InvalidCredential => Self::Invalid,
            PlatformCredentialError::Store(error) => Self::Store(error),
        }
    }
}

/// Mints and verifies platform-scope session tokens.
///
/// Owns the operator boundary, the signing key, and the session lifetime,
/// because a session is only meaningful as the composition of all three.
pub struct PlatformSessions {
    /// Cross-tenant boundary the credential and grant stores live behind.
    pool: OperatorPool,
    /// Key this deployment signs platform sessions with.
    issuing_key: Arc<IssuingKey>,
    /// Lifetime minted sessions carry.
    ttl: Duration,
    /// Process audit stage each platform grant is staged on.
    audit: Arc<dyn AuditStage>,
}

impl Debug for PlatformSessions {
    /// Prints the handle without its key or pool, neither of which may reach a
    /// log or trace.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("PlatformSessions")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl PlatformSessions {
    /// Bind session minting and verification to one boundary and key, staging
    /// every grant on the process audit stage.
    #[must_use]
    pub fn new(
        pool: OperatorPool,
        issuing_key: Arc<IssuingKey>,
        audit: Arc<dyn AuditStage>,
    ) -> Self {
        Self {
            pool,
            issuing_key,
            ttl: Duration::minutes(DEFAULT_PLATFORM_TOKEN_TTL_MINUTES),
            audit,
        }
    }

    /// Override the minted session lifetime.
    #[must_use]
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Exchange a platform credential for a short-lived session token.
    ///
    /// This is the one place credential material is read. Everything after it
    /// presents the returned token instead.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] for every credential
    /// rejection, [`PlatformSessionError::Key`] when signing fails, and
    /// [`PlatformSessionError::Store`] when the store cannot be reached.
    #[tracing::instrument(level = "debug", skip(self, presented), err)]
    pub async fn exchange(
        &self,
        presented: &SecretString,
        request_id: &str,
    ) -> Result<PlatformSession, PlatformSessionError> {
        let mut conn = self.pool.begin_platform_audited().await?;
        let authenticated = authenticate_for_session(&mut conn, presented).await?;
        let token = self
            .issuing_key
            .issue_platform_access_token(
                authenticated.principal_id,
                Some(authenticated.credential_id),
                self.ttl,
            )
            .map_err(|error| PlatformSessionError::Key(error.to_string()))?;
        conn.commit().await?;
        self.record_grant(
            authenticated.principal_id,
            authenticated.principal_kind,
            Some(authenticated.credential_id),
            request_id,
        );

        Ok(PlatformSession {
            token: SecretString::from(token),
            principal_id: authenticated.principal_id,
            credential_id: authenticated.credential_id,
        })
    }

    /// Mint a platform session for an identity federated login just verified.
    ///
    /// Owns the whole grant boundary: resolving the pinned subject, pinning a
    /// pre-registration on its first login, re-reading the principal, and
    /// minting the token all run on one operator transaction, and the canonical
    /// record is staged once it commits. Pinning is permanent and one-way, so
    /// committing it ahead of the grant would leave durable identity state that
    /// nobody granted whenever signing then failed. The
    /// caller passes only what it verified — the issuer it checked the token
    /// against, the subject the token asserted, and the verified claim to match
    /// a first login on — and gets a token or nothing.
    ///
    /// No credential is involved: the provider token established who this is.
    /// The principal is re-read here so a suspended administrator cannot obtain
    /// a session even with a valid provider token, which keeps "authority is
    /// read from the store, not the token" true on this path too.
    ///
    /// `match_claim` is `None` when the provider asserted no claim this
    /// deployment will pin on, which can only refuse a first login.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when no registration matches
    /// the subject or claim, when another login pinned it first, or when the
    /// resolved principal is not active, [`PlatformSessionError::Key`] when
    /// signing fails, and [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip(self), err)]
    pub async fn issue_federated(
        &self,
        issuer: &str,
        subject: &str,
        match_claim: Option<&str>,
        request_id: &str,
    ) -> Result<SecretString, PlatformSessionError> {
        let mut conn = self.pool.begin_platform_audited().await?;
        let principal = federated_principal(&mut conn, issuer, subject, match_claim).await?;
        let principal_id = principal.id;

        let token = self
            .issuing_key
            .issue_platform_access_token(PrincipalId::new(principal_id), None, self.ttl)
            .map_err(|error| PlatformSessionError::Key(error.to_string()))?;
        // A federated grant names the principal the provider resolved to, the
        // kind the directory stores for it, and no credential, because none was
        // presented.
        conn.commit().await?;
        self.record_grant(
            PrincipalId::new(principal_id),
            principal_kind_tag(&principal.principal_kind),
            None,
            request_id,
        );
        Ok(SecretString::from(token))
    }

    /// Sign platform `user` `username` in to a new browser session with its
    /// platform-user password.
    ///
    /// An unknown or inactive name, a principal without a password and a
    /// wrong password each cost one bounded derivation and give the same
    /// refusal. The session is created only when, in the same statement,
    /// the principal is still active and its password is still the revision
    /// that was verified. The cookie secret is new on every sign-in.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] for every refusal,
    /// [`PlatformSessionError::Key`] when derivation cannot run, and
    /// [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip_all, err)]
    pub async fn password_login(
        &self,
        username: &str,
        password: &SecretString,
        request_id: &str,
    ) -> Result<CreatedPlatformBrowserSession, PlatformSessionError> {
        let password = crate::passwords::presented_password(password)
            .map_err(|_| PlatformSessionError::Invalid)?;
        let stored = platform_password_by_name(&self.pool, username.trim()).await?;
        let matched = crate::passwords::password_matches(
            password,
            stored.as_ref().map(|row| row.password_hash.clone()),
        )
        .await
        .map_err(|error| PlatformSessionError::Key(error.to_string()))?;
        let Some(stored) = stored.filter(|_| matched) else {
            return Err(PlatformSessionError::Invalid);
        };
        let conn = self.pool.begin_platform_audited().await?;
        self.create_browser(
            conn,
            stored.id,
            PlatformSessionAnchor::Password(stored.password_revision),
            request_id,
        )
        .await
    }

    /// Sign the platform principal a federated login just verified in to a
    /// new browser session anchored to connection revision
    /// `connection_revision`, finishing the claimed login state
    /// `login_state`.
    ///
    /// Finishing the login, resolving or first-pinning the identity and
    /// creating the session commit together, as [`Self::issue_federated`]
    /// does for a token. Finishing comes first, so a connection removed while
    /// the provider was answering has already deleted the login, or waits for
    /// this commit and then revokes the session.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the login is gone, no
    /// active registration matches, or the connection was replaced since the
    /// login began, and [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip(self, login_state), err)]
    pub async fn browser_federated(
        &self,
        login_state: &str,
        issuer: &str,
        subject: &str,
        match_claim: Option<&str>,
        connection_revision: i64,
        request_id: &str,
    ) -> Result<CreatedPlatformBrowserSession, PlatformSessionError> {
        let mut conn = self.pool.begin_platform_audited().await?;
        if !finish_platform_login_state_tx(&mut conn, login_state).await? {
            return Err(PlatformSessionError::Invalid);
        }
        let principal = federated_principal(&mut conn, issuer, subject, match_claim).await?;
        self.create_browser(
            conn,
            principal.id,
            PlatformSessionAnchor::Connection(connection_revision),
            request_id,
        )
        .await
    }

    /// Create a browser session for `principal_id` under `anchor` on `conn`,
    /// commit it, and stage its grant record.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the principal is no
    /// longer active or the anchor is no longer current, and
    /// [`PlatformSessionError::Store`] when the store fails.
    async fn create_browser(
        &self,
        mut conn: TenantConn<'_>,
        principal_id: Uuid,
        anchor: PlatformSessionAnchor,
        request_id: &str,
    ) -> Result<CreatedPlatformBrowserSession, PlatformSessionError> {
        let cookie = crate::browser_sessions::random_secret();
        let row = insert_platform_browser_session(
            &mut conn,
            Uuid::now_v7(),
            cookie_digest(&cookie).as_bytes(),
            principal_id,
            anchor,
            PLATFORM_BROWSER_WINDOWS,
        )
        .await?
        .ok_or(PlatformSessionError::Invalid)?;
        conn.commit().await?;
        let session = PlatformBrowserSession::from_row(row);
        self.record_grant(
            session.principal_id,
            session.principal_kind,
            None,
            request_id,
        );
        Ok(CreatedPlatformBrowserSession {
            cookie: SecretString::from(cookie),
            session,
        })
    }

    /// Resolve the browser session `cookie` names, recording this request's
    /// activity.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when it is unknown, revoked,
    /// idle or past its absolute deadline, its principal is not active, or its
    /// password or connection revision is no longer current; and
    /// [`PlatformSessionError::Store`] when the store fails, which is never
    /// read as an invalid session.
    #[tracing::instrument(level = "debug", skip_all, err)]
    pub async fn resolve_browser(
        &self,
        cookie: &str,
    ) -> Result<PlatformBrowserSession, PlatformSessionError> {
        resolve_platform_browser_session(
            &self.pool,
            cookie_digest(cookie).as_bytes(),
            PLATFORM_BROWSER_WINDOWS,
        )
        .await?
        .map(PlatformBrowserSession::from_row)
        .ok_or(PlatformSessionError::Invalid)
    }

    /// Revoke the one browser session `cookie` names; an unknown or already
    /// revoked value revokes nothing.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip_all, err)]
    pub async fn logout_browser(&self, cookie: &str) -> Result<(), PlatformSessionError> {
        revoke_platform_browser_session(&self.pool, cookie_digest(cookie).as_bytes()).await?;
        Ok(())
    }

    /// Record fresh proof on `session` after its own principal's
    /// platform-user password verifies again. Only a session signed in by
    /// password takes this proof.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the session was signed
    /// in through the platform IdP, the principal has no password, the
    /// password does not match, or the session is no longer live;
    /// [`PlatformSessionError::Key`] when derivation cannot run; and
    /// [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip_all, err)]
    pub async fn reauthenticate_password(
        &self,
        session: &PlatformBrowserSession,
        password: &SecretString,
    ) -> Result<(), PlatformSessionError> {
        session.require_method(PlatformBrowserMethod::Password)?;
        let password = crate::passwords::presented_password(password)
            .map_err(|_| PlatformSessionError::Invalid)?;
        let stored = platform_password_by_id(&self.pool, session.principal_id.as_uuid()).await?;
        let matched =
            crate::passwords::password_matches(password, stored.map(|row| row.password_hash))
                .await
                .map_err(|error| PlatformSessionError::Key(error.to_string()))?;
        if !matched {
            return Err(PlatformSessionError::Invalid);
        }
        Self::refresh_browser(self.pool.begin_platform_audited().await?, session).await
    }

    /// Record fresh proof on `session` after the platform IdP freshly
    /// authenticated `subject` at `issuer`, which must be the identity
    /// already pinned to the session's own principal, finishing the claimed
    /// login state `login_state`. Re-authentication never pins: an unpinned
    /// or another operator's identity refreshes nothing. Only a session signed
    /// in through the platform IdP takes this proof. Finishing the login and
    /// the refresh commit together, so a connection removed or a
    /// re-authentication cancelled meanwhile deleted the login first and
    /// refreshes nothing, or waits for this commit.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the session was signed
    /// in by password, the login is gone, the identity is not the session
    /// principal's or the session is no longer live, and
    /// [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip(self, login_state, session), err)]
    pub async fn reauthenticate_federated(
        &self,
        login_state: &str,
        session: &PlatformBrowserSession,
        issuer: &str,
        subject: &str,
    ) -> Result<(), PlatformSessionError> {
        session.require_method(PlatformBrowserMethod::Oidc)?;
        let mut conn = self.pool.begin_platform_audited().await?;
        if !finish_platform_login_state_tx(&mut conn, login_state).await? {
            return Err(PlatformSessionError::Invalid);
        }
        match platform_identity_by_subject_tx(&mut conn, issuer, subject).await? {
            Some(identity) if identity.principal_id == session.principal_id.as_uuid() => {
                Self::refresh_browser(conn, session).await
            }
            _ => Err(PlatformSessionError::Invalid),
        }
    }

    /// Cancel every re-authentication `session` has begun and not finished.
    ///
    /// A provider return that arrives later, or is still being verified, finds
    /// its login gone and refreshes nothing. Cancelling when nothing is pending
    /// changes nothing.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Store`] when the store fails.
    #[tracing::instrument(level = "debug", skip_all, err)]
    pub async fn cancel_reauthentication(
        &self,
        session: &PlatformBrowserSession,
    ) -> Result<(), PlatformSessionError> {
        Ok(cancel_platform_reauth(&self.pool, session.id).await?)
    }

    /// Remove one bounded batch of ended platform browser sessions,
    /// returning how many went; `0` once none remain.
    ///
    /// Background auth maintenance repeats this; no request purges.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Store`] when the store fails.
    pub async fn purge_ended_browser_sessions(&self) -> Result<u64, PlatformSessionError> {
        Ok(purge_ended_platform_browser_sessions(&self.pool, BROWSER_PURGE_BATCH).await?)
    }

    /// Record fresh proof on `session`, which must still be live, on `conn`
    /// and commit it with whatever else `conn` holds.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the session is no
    /// longer live and [`PlatformSessionError::Store`] when the store fails.
    async fn refresh_browser(
        mut conn: TenantConn<'_>,
        session: &PlatformBrowserSession,
    ) -> Result<(), PlatformSessionError> {
        if !refresh_platform_browser_session(&mut conn, session.id, session.principal_id.as_uuid())
            .await?
        {
            return Err(PlatformSessionError::Invalid);
        }
        conn.commit().await?;
        Ok(())
    }

    /// Stage the one canonical grant record for a platform session.
    ///
    /// Both platform grants — credential exchange and federated issuance —
    /// converge here, so the record cannot be present on one path and missing
    /// on the other. It is staged under the `wyrd-system` sentinel tenant on
    /// the process audit stage once the grant committed; it never waits for,
    /// or refuses the grant on, its own commit.
    ///
    /// `principal_kind` is the kind the directory stores for this principal,
    /// read on the grant's own transaction rather than assumed: a federated
    /// human is registered as a `user`, and recording every platform grant as
    /// the deployment root would make retained history attribute an operator's
    /// sign-in to the machine identity.
    ///
    /// `credential_id` names the credential spent, and is absent for a
    /// federated session where the identity is the whole story.
    fn record_grant(
        &self,
        principal_id: PrincipalId,
        principal_kind: PrincipalKindTag,
        credential_id: Option<Uuid>,
        request_id: &str,
    ) {
        let expires_at = Utc::now() + self.ttl;
        let mut event = auth_event(
            request_id,
            TOKEN_EXCHANGE_OPERATION,
            Attribution::direct(principal_id),
            principal_kind,
            None,
            AuditOutcome::Allowed,
            AuditDetail::TokenExchange {
                subject_principal_id: principal_id,
                actor_principal_id: principal_id,
                delegation_chain: Vec::new(),
                expires_at,
            },
        );
        event.credential_id = credential_id;
        self.audit.stage(DataTenantId::SYSTEM_OWNER, event);
    }

    /// Confirm that verified platform claims still name a live session.
    ///
    /// Signature, issuer, and scope are settled by the token verifier; this is
    /// the half that cannot be settled from the token alone. Re-reading the
    /// credential that minted it is what makes revoking a credential end its
    /// sessions on their next request.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the claims are malformed,
    /// the credential is unknown, revoked or expired, the principal is not
    /// active, or the token names a credential belonging to another principal.
    /// Returns [`PlatformSessionError::Store`] when the credential state cannot
    /// be read — an unavailable store is not an invalid session.
    #[tracing::instrument(level = "debug", skip(self, claims), err)]
    pub async fn confirm(
        &self,
        claims: &PlatformAccessTokenClaims,
    ) -> Result<VerifiedPlatformSession, PlatformSessionError> {
        if claims.scope != PLATFORM_TOKEN_SCOPE {
            return Err(PlatformSessionError::Invalid);
        }
        let Ok(principal_id) = claims.sub.parse::<Uuid>() else {
            return Err(PlatformSessionError::Invalid);
        };

        // Either anchor answers the same question — is the authority this token
        // was minted under still live — and both re-read it from the store
        // rather than trusting the token.
        match claims.cid.as_deref() {
            Some(cid) => self.confirm_credential_session(principal_id, cid).await,
            None => self.confirm_federated_session(principal_id).await,
        }
    }

    /// Confirm a session minted from a credential.
    ///
    /// Re-reading the credential is what makes revoking it end its sessions at
    /// once. The row carries the principal's status, so a suspended principal
    /// is rejected by the same read.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the credential id is
    /// malformed, unknown, revoked, expired, belongs to another principal, or
    /// its principal is not active, and [`PlatformSessionError::Store`] when
    /// the credential cannot be read.
    async fn confirm_credential_session(
        &self,
        principal_id: Uuid,
        cid: &str,
    ) -> Result<VerifiedPlatformSession, PlatformSessionError> {
        let Ok(credential_id) = cid.parse::<Uuid>() else {
            return Err(PlatformSessionError::Invalid);
        };
        let Some(row) = platform_credential_by_id(&self.pool, credential_id).await? else {
            return Err(PlatformSessionError::Invalid);
        };
        if row.principal_id != principal_id || !row.usable {
            return Err(PlatformSessionError::Invalid);
        }

        Ok(VerifiedPlatformSession {
            principal_id: PrincipalId::new(principal_id),
            principal_kind: principal_kind_tag(&row.principal_kind),
            credential_id: Some(credential_id),
        })
    }

    /// Confirm a session established by federated login.
    ///
    /// There is no credential to re-read, so the principal itself is the
    /// anchor: suspending it ends every session it holds on the next request,
    /// which is the human equivalent of revoking a credential.
    ///
    /// # Errors
    /// Returns [`PlatformSessionError::Invalid`] when the principal is unknown
    /// or not active, and [`PlatformSessionError::Store`] when it cannot be
    /// read.
    async fn confirm_federated_session(
        &self,
        principal_id: Uuid,
    ) -> Result<VerifiedPlatformSession, PlatformSessionError> {
        let Some(principal) = platform_principal_by_id(&self.pool, principal_id).await? else {
            return Err(PlatformSessionError::Invalid);
        };
        if !principal.is_active() {
            return Err(PlatformSessionError::Invalid);
        }

        Ok(VerifiedPlatformSession {
            principal_id: PrincipalId::new(principal_id),
            principal_kind: principal_kind_tag(&principal.principal_kind),
            credential_id: None,
        })
    }
}

#[cfg(test)]
mod pg_tests {
    //! Durable proof that every platform grant is recorded on the audit stage.
    //!
    //! A platform session is the most privileged bearer the deployment issues.
    //! Both ways of obtaining one — spending a credential and federated login —
    //! stage exactly one canonical grant row, and an audit store that refuses
    //! the commit never refuses the grant.

    use std::sync::Arc;

    use secrecy::{ExposeSecret, SecretString};
    use uuid::Uuid;
    use wyrd_auth_issue::IssuingKey;
    use wyrd_auth_verify::Kid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{PrincipalId, PrincipalKindTag};
    use wyrd_sql::queries::platform::identity::insert_platform_identity_tx;
    use wyrd_sql::queries::platform::principals::insert_platform_principal;

    use super::PlatformSessions;
    use crate::audit::TOKEN_EXCHANGE_OPERATION;
    use crate::audit::test_audit::RecordedAudit;
    use crate::platform_credentials::issue_platform_credential;

    /// The issuer these tests register federated identities against.
    const TEST_ISSUER: &str = "https://issuer.test";

    /// A throwaway Ed25519 key these tests mint and verify platform sessions
    /// with, so no test depends on deployment key material.
    const PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";

    /// The signing key platform sessions are minted with in these tests.
    fn issuing_key() -> Arc<IssuingKey> {
        Arc::new(
            IssuingKey::from_ed_pem(
                SecretString::from(PRIVATE_KEY_PEM),
                Kid::new("k1").expect("kid is valid"),
                "wyrd",
            )
            .expect("test private key loads"),
        )
    }

    /// Seed a platform principal and return its id.
    async fn seed_principal(fixture: &PgFixture, name: &str) -> Uuid {
        let id = Uuid::now_v7();
        insert_platform_principal(
            fixture.operator_pool(),
            id,
            PrincipalKindTag::GlobalAdmin,
            name,
        )
        .await
        .expect("platform principal inserts");
        id
    }

    /// Issue one credential for `principal` and commit it, as the route does.
    async fn issue_credential(fixture: &PgFixture, principal: Uuid) -> SecretString {
        let pool = fixture.operator_pool().clone();
        let mut conn = pool
            .begin_platform_audited()
            .await
            .expect("transaction opens");
        let issued = issue_platform_credential(&mut conn, principal, None)
            .await
            .expect("credential issues");
        conn.commit().await.expect("credential commits");
        issued.credential.secret
    }

    /// Seed an inactive-free platform principal of `kind` plus an unpinned
    /// federated pre-registration, as the administrative registration route
    /// does, and return its id.
    ///
    /// A federated administrator is registered as a `user`: the deployment root
    /// kind belongs to the machine identity that bootstrapped the platform, not
    /// to a human who signs in through a provider.
    async fn seed_registered_human(fixture: &PgFixture, name: &str, claim: &str) -> Uuid {
        let id = Uuid::now_v7();
        insert_platform_principal(fixture.operator_pool(), id, PrincipalKindTag::User, name)
            .await
            .expect("platform principal inserts");
        let mut conn = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("transaction opens");
        insert_platform_identity_tx(&mut conn, id, TEST_ISSUER, claim)
            .await
            .expect("pre-registration inserts");
        conn.commit().await.expect("pre-registration commits");
        id
    }

    /// Read the subject pinned onto `principal`'s pre-registration, if any.
    async fn pinned_subject(fixture: &PgFixture, principal: Uuid) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT subject FROM platform.principal_identities WHERE principal_id = $1",
        )
        .bind(principal)
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("pre-registration reads")
    }

    /// The system owner's grant records staged on `audit` for `principal`,
    /// with the kind and credential each one names.
    fn staged_grant_attribution(
        audit: &RecordedAudit,
        principal: Uuid,
    ) -> Vec<(String, Option<Uuid>)> {
        audit
            .operation(TOKEN_EXCHANGE_OPERATION)
            .into_iter()
            .filter(|(tenant, event)| {
                *tenant == DataTenantId::SYSTEM_OWNER
                    && event.sub_principal_id == PrincipalId::new(principal)
            })
            .map(|(_, event)| {
                (
                    event.sub_principal_kind.as_str().to_owned(),
                    event.credential_id,
                )
            })
            .collect()
    }

    /// Spending a credential stages one grant record naming that credential
    /// and the kind the directory stores for its owner.
    ///
    /// # Panics
    /// Panics when the exchange fails or the record is missing, duplicated, or
    /// misattributed.
    #[tokio::test]
    async fn a_credential_exchange_commits_one_attributed_grant() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let principal = seed_principal(&fixture, "exchange-audited").await;
        let secret = issue_credential(&fixture, principal).await;

        let audit = RecordedAudit::new();
        let session = PlatformSessions::new(
            fixture.operator_pool().clone(),
            issuing_key(),
            Arc::clone(&audit) as _,
        )
        .exchange(&secret, "req-platform-exchange")
        .await
        .expect("the credential exchanges");

        let grants = staged_grant_attribution(&audit, principal);
        assert_eq!(grants.len(), 1, "exactly one grant record is staged");
        assert_eq!(
            grants[0],
            ("global_admin".to_owned(), Some(session.credential_id)),
            "the grant names the stored kind and the credential that was spent"
        );
    }

    /// A first federated login pins the subject once and records one grant.
    ///
    /// The grant has to record the kind the directory stores: a federated
    /// human is a `user`, and attributing their sign-in to the deployment root
    /// would make retained history name the wrong identity.
    ///
    /// # Panics
    /// Panics when the login is refused, when it does not produce exactly one
    /// pin and one grant, or when that grant is misattributed.
    #[tokio::test]
    async fn a_first_federated_login_pins_and_records_one_grant() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let principal =
            seed_registered_human(&fixture, "federated-human", "admin@example.test").await;
        let audit = RecordedAudit::new();
        let sessions = PlatformSessions::new(
            fixture.operator_pool().clone(),
            issuing_key(),
            Arc::clone(&audit) as _,
        );

        let token = sessions
            .issue_federated(
                TEST_ISSUER,
                "subject-1",
                Some("admin@example.test"),
                "req-platform-federated",
            )
            .await
            .expect("the first login is granted a session");
        assert!(!token.expose_secret().is_empty());

        assert_eq!(
            pinned_subject(&fixture, principal).await.as_deref(),
            Some("subject-1"),
            "the login pins the subject exactly once"
        );
        let grants = staged_grant_attribution(&audit, principal);
        assert_eq!(grants.len(), 1, "exactly one grant record is staged");
        assert_eq!(
            grants[0],
            ("user".to_owned(), None),
            "the grant names the stored kind and no credential, because none was presented"
        );
    }
}
