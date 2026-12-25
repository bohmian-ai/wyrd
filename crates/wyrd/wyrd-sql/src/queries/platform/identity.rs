//! Query slots for the platform-scope identity plane.
//!
//! Three tables, one story: the single deployment-owned OIDC connection, the
//! short-lived login state a browser round-trip needs, and the durable
//! `(issuer, subject)` pin that maps a federated human onto a platform
//! principal.
//!
//! All of it runs on the [`OperatorPool`], because `platform.*` admits only
//! operator sessions. Row-level security shows a tenant session no row here at
//! all, which is what keeps "no tenant-plane path confers platform authority"
//! a property of the database rather than of server code.
// raw-query grep allowlist: platform administrative tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::time::Duration;

use serde_json::Value;
use sqlx::types::Uuid;

use crate::{OperatorPool, SqlError, TenantConn};

/// The deployment's one platform-scope OIDC connection.
///
/// Column-for-column the tenant `wyrd.auth_trusted_issuers` shape minus the
/// tenant, the group mapping, and the default roles: a platform principal's
/// authority comes from its grant, never from an issuer-supplied group, so
/// there is deliberately nowhere for a provider to assert a role.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlatformOidcConnectionRow {
    /// Issuer URL, as configured.
    pub issuer_url: String,
    /// Resolved JWKS endpoint.
    pub jwks_uri: String,
    /// Wyrd's OAuth 2.0 client identifier at the provider, and the audience
    /// every accepted ID token must name.
    pub client_id: String,
    /// Client authentication discriminant.
    pub client_auth: String,
    /// Lossless claim mapping payload.
    pub claim_mapping: Value,
    /// JWKS cache TTL in seconds.
    pub jwks_ttl_secs: i64,
    /// Sealed client secret: a 12-byte AES-GCM nonce prepended to ciphertext.
    pub client_secret_enc: Option<Vec<u8>>,
    /// Advances on every install or replacement; platform browser sessions
    /// and browser logins anchor to it.
    pub revision: i64,
}

/// A platform principal's federated identity, pinned or awaiting first login.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlatformIdentityRow {
    /// Platform principal this identity resolves to.
    pub principal_id: Uuid,
    /// Issuer the identity was registered against.
    pub issuer: String,
    /// Claim value matched on first login only.
    pub match_claim: String,
    /// Pinned subject; `None` until the first successful login.
    pub subject: Option<String>,
}

/// Read the platform OIDC connection, when one is configured.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn platform_oidc_connection(
    pool: &OperatorPool,
) -> Result<Option<PlatformOidcConnectionRow>, SqlError> {
    sqlx::query_as::<_, PlatformOidcConnectionRow>(
        "SELECT issuer_url, jwks_uri, client_id, client_auth,
                claim_mapping, jwks_ttl_secs, client_secret_enc, revision
         FROM platform.oidc_connection",
    )
    .fetch_optional(pool.pool())
    .await
    .map_err(SqlError::from)
}

/// Install or replace the platform OIDC connection.
///
/// An upsert on the singleton key rather than a delete-and-insert, so two
/// operators configuring the connection at once converge on one row instead of
/// racing to leave the plane unconfigured. A replacement advances the
/// revision, which ends every platform browser session and browser login
/// begun through the earlier connection.
///
/// # Errors
/// Returns [`SqlError::Query`] when the write fails, including when
/// `client_auth` is not a known discriminant.
#[allow(
    clippy::too_many_arguments,
    reason = "this mirrors one table's column list on a single-row upsert; grouping the columns into a struct here would add a type whose only purpose is to be destructured immediately on the other side of the call."
)]
pub async fn upsert_platform_oidc_connection(
    conn: &mut TenantConn<'_>,
    issuer_url: &str,
    jwks_uri: &str,
    client_id: &str,
    client_auth: &str,
    claim_mapping: &Value,
    jwks_ttl_secs: i64,
    client_secret_enc: Option<&[u8]>,
) -> Result<(), SqlError> {
    sqlx::query(
        "INSERT INTO platform.oidc_connection
             (singleton, issuer_url, jwks_uri, client_id,
              client_auth, claim_mapping, jwks_ttl_secs, client_secret_enc)
         VALUES (TRUE, $1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (singleton) DO UPDATE SET
             issuer_url        = EXCLUDED.issuer_url,
             jwks_uri          = EXCLUDED.jwks_uri,
             client_id         = EXCLUDED.client_id,
             client_auth       = EXCLUDED.client_auth,
             claim_mapping     = EXCLUDED.claim_mapping,
             jwks_ttl_secs     = EXCLUDED.jwks_ttl_secs,
             client_secret_enc = EXCLUDED.client_secret_enc,
             revision          = platform.oidc_connection.revision + 1,
             updated_at        = now()",
    )
    .bind(issuer_url)
    .bind(jwks_uri)
    .bind(client_id)
    .bind(client_auth)
    .bind(claim_mapping)
    .bind(jwks_ttl_secs)
    .bind(client_secret_enc)
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
    .map_err(SqlError::from)
}

/// Remove the platform OIDC connection.
///
/// Returns whether a connection was present. Removing one also deletes every
/// unfinished platform login and re-authentication, then revokes every
/// platform browser session it anchored: a reinstall starts again at
/// revision 1, so the revision alone cannot keep them ended. Revocation is a
/// second statement on purpose. A callback finishing its login holds that
/// login's row until it commits its session, so the deletion waits for it,
/// and the revocation's later snapshot then sees the session it created. Removal
/// never touches password sessions, platform principals or their grants:
/// federated login is an additional way in, and taking it away must leave the
/// global credential working.
///
/// # Errors
/// Returns [`SqlError::Query`] when the statement fails.
pub async fn delete_platform_oidc_connection(conn: &mut TenantConn<'_>) -> Result<bool, SqlError> {
    let removed: bool = sqlx::query_scalar(
        "WITH removed AS (
             DELETE FROM platform.oidc_connection RETURNING revision
         ), logins AS (
             DELETE FROM platform.login_state WHERE EXISTS (SELECT 1 FROM removed)
         )
         SELECT EXISTS (SELECT 1 FROM removed)",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    if removed {
        sqlx::query(
            "UPDATE platform.browser_sessions SET revoked_at = statement_timestamp()
              WHERE connection_revision IS NOT NULL AND revoked_at IS NULL",
        )
        .execute(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    }
    Ok(removed)
}

/// Compare-and-swap of the platform connection's sealed secret.
const SWAP_PLATFORM_SEALED_SECRET_SQL: &str = "UPDATE platform.oidc_connection
    SET client_secret_enc = $2
  WHERE client_secret_enc = $1";

/// Replace the platform connection's sealed secret with `renewed` on an open
/// platform transaction if it still holds `previous`, so an administrative
/// renewal commits with its audited decision. Returns `false` when the
/// connection changed since it was read.
///
/// # Errors
/// Returns [`SqlError::Query`] when the update fails.
pub async fn swap_platform_sealed_secret_tx(
    conn: &mut TenantConn<'_>,
    previous: &[u8],
    renewed: &[u8],
) -> Result<bool, SqlError> {
    sqlx::query(SWAP_PLATFORM_SEALED_SECRET_SQL)
        .bind(previous)
        .bind(renewed)
        .execute(&mut **conn.transaction())
        .await
        .map(|done| done.rows_affected() == 1)
        .map_err(SqlError::from)
}

/// What a platform browser login state is bound to, beyond the API-token
/// login's state key.
#[derive(Debug, Clone, Copy)]
pub struct PlatformLoginBinding<'a> {
    /// SHA-256 of the browser binding cookie the callback must present.
    pub browser_binding_hash: &'a [u8],
    /// The platform browser session a same-operator re-authentication
    /// refreshes; `None` for a sign-in.
    pub session_id: Option<Uuid>,
    /// The connection revision the login began against.
    pub connection_revision: i64,
}

/// One single-use platform login state to persist.
#[derive(Debug, Clone, Copy)]
pub struct NewPlatformLoginState<'a> {
    /// The opaque state key the provider returns.
    pub state: &'a str,
    /// The PKCE verifier.
    pub code_verifier: &'a str,
    /// The nonce the ID token must carry.
    pub nonce: &'a str,
    /// The issuer the login begins against.
    pub issuer: &'a str,
    /// The redirect URI the code is bound to.
    pub redirect_uri: &'a str,
    /// How long the login may take; `PostgreSQL` derives the expiry.
    pub ttl: Duration,
    /// `None` for an API-token login; otherwise the browser binding of a
    /// sign-in or, when it names a session, a same-operator
    /// re-authentication.
    pub binding: Option<PlatformLoginBinding<'a>>,
}

/// Persist one single-use login state row whose expiry `PostgreSQL` derives from
/// its `ttl`.
///
/// The caller binds a lifetime, never an absolute instant, so the row's expiry
/// and the consume predicate that evaluates it share one clock.
///
/// # Errors
/// Returns [`SqlError::Query`] when the insert fails, including on a repeated
/// state key.
pub async fn insert_platform_login_state(
    pool: &OperatorPool,
    login: NewPlatformLoginState<'_>,
) -> Result<(), SqlError> {
    let binding = login.binding;
    let purpose = match binding {
        None => "token",
        Some(PlatformLoginBinding {
            session_id: None, ..
        }) => "login",
        Some(_) => "reauth",
    };
    sqlx::query(
        "INSERT INTO platform.login_state
             (state, code_verifier, nonce, issuer, redirect_uri, expires_at,
              purpose, browser_binding_hash, session_id, connection_revision)
         VALUES ($1, $2, $3, $4, $5,
                 statement_timestamp() + ($6 * interval '1 second'),
                 $7, $8, $9, $10)",
    )
    .bind(login.state)
    .bind(login.code_verifier)
    .bind(login.nonce)
    .bind(login.issuer)
    .bind(login.redirect_uri)
    .bind(login.ttl.as_secs_f64())
    .bind(purpose)
    .bind(binding.map(|binding| binding.browser_binding_hash))
    .bind(binding.and_then(|binding| binding.session_id))
    .bind(binding.map(|binding| binding.connection_revision))
    .execute(pool.pool())
    .await
    .map(|_| ())
    .map_err(SqlError::from)
}

/// One login-state row as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlatformLoginStateRow {
    /// PKCE verifier generated at login initiation.
    pub code_verifier: String,
    /// Nonce the returned ID token must carry.
    pub nonce: String,
    /// Issuer the login was initiated against.
    pub issuer: String,
    /// Redirect URI the authorization code was bound to.
    pub redirect_uri: String,
    /// Whether `PostgreSQL` judged the row still live when it was taken.
    pub live: bool,
    /// The browser session a re-authentication refreshes.
    pub session_id: Option<Uuid>,
    /// The connection revision a browser login began against.
    pub connection_revision: Option<i64>,
}

/// Take a login state row exactly once.
///
/// Taking and reading are one statement, so a replayed callback finds nothing
/// rather than racing a second consumer. An expired row is still taken, then
/// reported absent — the same outcome a forged state key gets, so a caller
/// learns nothing from the difference.
///
/// Without `browser_binding_hash` only an API-token login's row is taken,
/// and taking deletes it. With it, only a browser login's row bound to
/// exactly that digest is taken, and taking only claims it: its PKCE
/// verifier is cleared, so it cannot be taken again, and the row stays until
/// [`finish_platform_login_state_tx`] deletes it with the session it grants.
/// Removing the connection meanwhile deletes it, which ends that login even
/// while its provider is still answering. A row of the other kind, or another
/// browser's, is left untouched and reported absent.
///
/// # Errors
/// Returns [`SqlError::Query`] when the statement fails.
pub async fn take_platform_login_state(
    pool: &OperatorPool,
    state: &str,
    browser_binding_hash: Option<&[u8]>,
) -> Result<Option<PlatformLoginStateRow>, SqlError> {
    let query = match browser_binding_hash {
        None => sqlx::query_as::<_, PlatformLoginStateRow>(
            "DELETE FROM platform.login_state
             WHERE state = $1 AND purpose = 'token'
             RETURNING code_verifier, nonce, issuer, redirect_uri,
                       expires_at > statement_timestamp() AS live,
                       session_id, connection_revision",
        )
        .bind(state),
        Some(hash) => sqlx::query_as::<_, PlatformLoginStateRow>(
            "UPDATE platform.login_state l SET code_verifier = ''
               FROM (SELECT state, code_verifier FROM platform.login_state
                      WHERE state = $1 AND browser_binding_hash = $2
                        AND code_verifier <> ''
                        FOR UPDATE) taken
              WHERE l.state = taken.state
             RETURNING taken.code_verifier, l.nonce, l.issuer, l.redirect_uri,
                       l.expires_at > statement_timestamp() AS live,
                       l.session_id, l.connection_revision",
        )
        .bind(state)
        .bind(hash),
    };
    let row = query
        .fetch_optional(pool.pool())
        .await
        .map_err(SqlError::from)?;

    Ok(row.filter(|row| row.live))
}

/// Delete the browser login state `state` that
/// [`take_platform_login_state`] claimed, on the transaction that grants
/// its session. Returns `false` when it is gone, because removing the
/// connection or [`cancel_platform_reauth`] deleted it.
///
/// The deletion holds the row until the grant commits, so a concurrent
/// connection removal either deleted it first or waits and then revokes the
/// session this transaction created.
///
/// # Errors
/// Returns [`SqlError::Query`] when the delete fails.
pub async fn finish_platform_login_state_tx(
    conn: &mut TenantConn<'_>,
    state: &str,
) -> Result<bool, SqlError> {
    sqlx::query(
        "DELETE FROM platform.login_state
          WHERE state = $1 AND purpose <> 'token' AND code_verifier = ''",
    )
    .bind(state)
    .execute(&mut **conn.transaction())
    .await
    .map(|done| done.rows_affected() == 1)
    .map_err(SqlError::from)
}

/// Delete every re-authentication login state browser session `session_id` has
/// begun, claimed or not, so no provider return can finish it.
///
/// # Errors
/// Returns [`SqlError::Query`] when the delete fails.
pub async fn cancel_platform_reauth(pool: &OperatorPool, session_id: Uuid) -> Result<(), SqlError> {
    sqlx::query("DELETE FROM platform.login_state WHERE session_id = $1")
        .bind(session_id)
        .execute(pool.pool())
        .await
        .map(|_| ())
        .map_err(SqlError::from)
}

/// Delete every login-state row that has expired.
///
/// Consumption already discards an expired row, so this only stops abandoned
/// logins accumulating; it is never what makes an expired state unusable.
///
/// # Errors
/// Returns [`SqlError::Query`] when the delete fails.
pub async fn purge_expired_platform_login_state(pool: &OperatorPool) -> Result<u64, SqlError> {
    sqlx::query("DELETE FROM platform.login_state WHERE expires_at <= statement_timestamp()")
        .execute(pool.pool())
        .await
        .map(|done| done.rows_affected())
        .map_err(SqlError::from)
}

/// Pre-register a platform principal's expected federated identity.
///
/// Writes the claim to match on first login with no subject pinned yet. Only a
/// caller already holding platform authority reaches this, which is what stops
/// a login from creating platform authority.
///
/// # Errors
/// Returns [`SqlError::UniqueViolation`] when the principal already has an
/// identity or the claim is already registered against this issuer, and
/// [`SqlError::Query`] when the insert otherwise fails.
pub async fn insert_platform_identity_tx(
    conn: &mut TenantConn<'_>,
    principal_id: Uuid,
    issuer: &str,
    match_claim: &str,
) -> Result<(), SqlError> {
    sqlx::query(
        "INSERT INTO platform.principal_identities (principal_id, issuer, match_claim)
         VALUES ($1, $2, $3)",
    )
    .bind(principal_id)
    .bind(issuer)
    .bind(match_claim)
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
    .map_err(SqlError::from)
}

/// Resolve a platform principal from an already-pinned federated subject.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn platform_identity_by_subject(
    pool: &OperatorPool,
    issuer: &str,
    subject: &str,
) -> Result<Option<PlatformIdentityRow>, SqlError> {
    sqlx::query_as::<_, PlatformIdentityRow>(IDENTITY_BY_SUBJECT_SQL)
        .bind(issuer)
        .bind(subject)
        .fetch_optional(pool.pool())
        .await
        .map_err(SqlError::from)
}

/// The one identity-by-subject read, shared by the pool and transaction entry
/// points so a resolution that participates in a grant transaction cannot drift
/// from one that does not.
const IDENTITY_BY_SUBJECT_SQL: &str = "SELECT principal_id, issuer, match_claim, subject
         FROM platform.principal_identities
         WHERE issuer = $1 AND subject = $2";

/// Resolve a platform principal from a pinned subject inside an open operator
/// transaction.
///
/// The federated grant resolves, pins, issues, audits, and commits as one
/// boundary, so the read has to be on that transaction: a pool read could
/// observe an identity the grant's own transaction later cannot.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn platform_identity_by_subject_tx(
    conn: &mut TenantConn<'_>,
    issuer: &str,
    subject: &str,
) -> Result<Option<PlatformIdentityRow>, SqlError> {
    sqlx::query_as::<_, PlatformIdentityRow>(IDENTITY_BY_SUBJECT_SQL)
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)
}

/// Pin a subject onto an unpinned pre-registration, matching on the claim.
///
/// Runs on the caller's transaction, not the pool, because pinning is permanent
/// and one-way: autocommitting it before the grant that audits it would leave
/// durable, unattributed identity state behind whenever the grant then failed.
/// The caller commits the pin, the session, and its audit row together or none
/// of them.
///
/// The `subject IS NULL` predicate is the whole safety property: it makes
/// pinning a one-time transition that a second login cannot repeat and cannot
/// redirect at a different subject. Returns the principal when this call is the
/// one that pinned it, and `None` when no unpinned registration matched.
///
/// # Errors
/// Returns [`SqlError::UniqueViolation`] when the subject is already pinned to
/// a different principal, and [`SqlError::Query`] when the update fails.
pub async fn pin_platform_identity(
    conn: &mut TenantConn<'_>,
    issuer: &str,
    match_claim: &str,
    subject: &str,
) -> Result<Option<Uuid>, SqlError> {
    sqlx::query_scalar::<_, Uuid>(
        "UPDATE platform.principal_identities
         SET subject = $3, pinned_at = now()
         WHERE issuer = $1 AND match_claim = $2 AND subject IS NULL
         RETURNING principal_id",
    )
    .bind(issuer)
    .bind(match_claim)
    .bind(subject)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}
