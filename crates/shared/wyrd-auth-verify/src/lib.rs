//! Verify-only authentication helpers.

#![deny(missing_docs)]

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode_header};
use lru::LruCache;
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
use wyrd_auth_oidc::{
    IssuerConfigResolver, IssuerVerification, JwksCache, OidcError, OidcKid, map_claims,
};
use wyrd_runtime::{
    DelegationStep, PermissionSet, Principal, PrincipalId, PrincipalKind,
    PrincipalRef as RuntimePrincipalRef,
};
use wyrd_spec::DataTenantId;
pub use wyrd_spec::auth::TokenAudience;
use wyrd_spec::auth::{
    CardAccess, IssuerTokenPolicy, IssuerUrl, MAX_SCOPED_CARDS, PrincipalKindTag,
};
use wyrd_spec::ids::CardUid;

/// Hard cap on RFC 8693 delegation depth.
pub const MAX_DELEGATION_DEPTH: usize = 5;

/// Hard cap on a raw bearer token before verifier-side decoding.
pub const MAX_BEARER_TOKEN_BYTES: usize = 8 * 1024;

/// Validated JWT key identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Kid(String);

impl Kid {
    /// Build a validated key id.
    ///
    /// # Errors
    /// Returns an error when the key id does not match `^[A-Za-z0-9._-]{1,64}$`.
    pub fn new(value: impl Into<String>) -> Result<Self, KidError> {
        let value = value.into();
        let ok = !value.is_empty()
            && value.len() <= 64
            && value.bytes().all(|byte| {
                matches!(
                    byte,
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'
                )
            });
        if !ok {
            return Err(KidError);
        }
        Ok(Self(value))
    }

    /// Borrow as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Kid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Invalid JWT key identifier.
#[derive(Debug, thiserror::Error)]
#[error("kid must match ^[A-Za-z0-9._-]{{1,64}}$")]
pub struct KidError;

/// Authentication helper errors.
#[derive(Clone, Debug, thiserror::Error)]
pub enum AuthError {
    /// JWT verification failed.
    #[error("jwt error")]
    Jwt(#[source] jsonwebtoken::errors::Error),
    /// Token shape is invalid or the token does not belong to the expected tenant.
    #[error("invalid token")]
    InvalidToken,
    /// Token is expired.
    #[error("token expired")]
    TokenExpired,
    /// Delegation chain exceeded the supported depth.
    #[error("delegation depth exceeded")]
    DelegationDepthExceeded,
    /// Bearer token format is invalid.
    #[error("bad token format")]
    BadTokenFormat,
    /// An external issuer's trust configuration or JWKS cannot be read.
    #[error("token verification unavailable")]
    VerifyUnavailable,
}

impl From<jsonwebtoken::errors::Error> for AuthError {
    fn from(error: jsonwebtoken::errors::Error) -> Self {
        match error.kind() {
            jsonwebtoken::errors::ErrorKind::ExpiredSignature => Self::TokenExpired,
            _ => Self::Jwt(error),
        }
    }
}

/// Tenant-checked token identity and restrictions, before authorization.
///
/// A token identifies its caller; it carries no grants. `principal` holds the
/// verified identity, Card limit, root, and credential with **no** authority:
/// the server's authority owner attaches the account's current grants, bounded
/// by [`Self::permission_ceiling`], before any check. A caller that skips that
/// step is denied everything.
#[derive(Clone, Debug)]
pub struct VerifiedToken {
    /// The token's subject, with empty authority. For a delegated token this
    /// is the party being acted for.
    pub principal: Principal,
    /// The signed upper bound on this token's authority: `None` adds no
    /// restriction, an empty set permits nothing.
    pub permission_ceiling: Option<PermissionSet>,
    /// Flattened RFC 8693 actor chain, earliest actor first. The last entry is
    /// the current actor; the chain is attribution, never authority.
    pub delegation_chain: Vec<DelegationStep>,
    /// JWT expiry as a UTC timestamp.
    pub exp: DateTime<Utc>,
    /// JWT issue time as a UTC timestamp, whole seconds. The authority
    /// cache compares it with its snapshot's load time to tell a token newer
    /// than the snapshot from one for an account since removed.
    pub iat: DateTime<Utc>,
}

/// Token verification settings.
#[derive(Clone, Debug)]
pub struct WyrdAuthVerifySettings {
    /// Allowed JWT clock skew, applied to `exp` for local and external tokens.
    pub allowed_clock_skew: Duration,
}

impl Default for WyrdAuthVerifySettings {
    fn default() -> Self {
        Self {
            allowed_clock_skew: Duration::from_secs(30),
        }
    }
}

/// A workload assertion verified against one trusted issuer.
///
/// Deliberately tenant-free: it states what the issuer asserted, not where the
/// identity belongs. [`ExternalVerifier::verify_external`] adds the tenant the
/// issuer was resolved under to form a [`VerifiedExternalIdentity`].
#[derive(Debug, Clone)]
pub struct ExternalClaims {
    /// The trusted issuer that signed the token.
    pub issuer: IssuerUrl,
    /// Verified external subject (from `sub` or a configured claim path).
    pub subject: String,
    /// Optional email address; never used as the identity key.
    pub email: Option<String>,
    /// Groups or roles extracted from the token (RBAC resolution input).
    pub groups: Vec<String>,
    /// Whether the matched issuer represents human users or machine workloads.
    pub principal_kind: IssuerTokenPolicy,
    /// The audience the matched issuer expects.
    pub expected_audience: String,
    /// Full verified token claims for downstream assertion checks (e.g. nonce).
    pub raw_claims: JsonValue,
}

/// Verified workload identity from a tenant's trusted external issuer.
///
/// This is NOT a [`wyrd_runtime::Principal`]. The RFC 7523 `jwt-bearer`
/// exchange owns resolving the workload binding and constructing the
/// `Principal`; the verifier is SQL-free and cannot perform those operations
/// here.
#[derive(Debug)]
pub struct VerifiedExternalIdentity {
    /// The trusted issuer that signed the token.
    pub issuer: IssuerUrl,
    /// Tenant the issuer was looked up under (the `(tenant, iss)` key).
    pub tenant_id: DataTenantId,
    /// Verified external subject (from `sub` or a configured claim path).
    pub subject: String,
    /// Optional email address; never used as the identity key.
    pub email: Option<String>,
    /// Groups or roles extracted from the token (RBAC resolution input).
    pub groups: Vec<String>,
    /// Whether the matched issuer represents human users or machine workloads.
    /// Carried out of the trust resolution so callers need not re-resolve it.
    pub principal_kind: IssuerTokenPolicy,
    /// The audience the matched issuer expects, used as the workload binding
    /// audience constraint without a second issuer resolution.
    pub expected_audience: String,
    /// Full verified token claims for downstream assertion checks (e.g. nonce).
    pub raw_claims: JsonValue,
}

/// Most verified tenant tokens one verifier remembers; the least recently
/// used is evicted beyond it.
const VERIFIED_CAPACITY: NonZeroUsize = NonZeroUsize::new(4096).expect("capacity is non-zero");

/// Wyrd-minted access-token verifier.
///
/// Owns only local cryptographic validation state: the deployment's decoding
/// keys, its issuer, the fixed Wyrd audience, the clock-skew policy, and the
/// tenant tokens it has already verified. Verification is synchronous and
/// reads no store — a tenant token carries its own authority snapshot until
/// it expires, and a platform session's current state is revalidated by the
/// platform plane after this signature check. Clones share the remembered
/// tokens.
#[derive(Clone)]
pub struct TokenVerifier {
    /// Public keys by key id; fixed for the verifier's life, so removing a
    /// key builds a new verifier and forgets every token it verified.
    decoding_keys: Arc<HashMap<Kid, Arc<DecodingKey>>>,
    /// The issuer every accepted token names.
    issuer: Arc<String>,
    /// Clock-skew policy.
    settings: WyrdAuthVerifySettings,
    /// Tenant tokens [`Self::verify_on`] accepted, by the SHA-256 of their
    /// surface, tenant, and complete token, each until its own expiry; a
    /// read never extends an entry, and a refusal is never kept.
    verified: Arc<Mutex<LruCache<[u8; 32], VerifiedToken>>>,
}

impl TokenVerifier {
    /// Construct a token verifier.
    ///
    /// # Panics
    /// Panics when no decoding keys are supplied.
    #[must_use]
    pub fn new(
        decoding_keys: HashMap<Kid, Arc<DecodingKey>>,
        issuer: impl Into<String>,
        settings: WyrdAuthVerifySettings,
    ) -> Self {
        assert!(
            !decoding_keys.is_empty(),
            "TokenVerifier requires at least one decoding key"
        );
        Self {
            decoding_keys: Arc::new(decoding_keys),
            issuer: Arc::new(issuer.into()),
            settings,
            verified: Arc::new(Mutex::new(LruCache::new(VERIFIED_CAPACITY))),
        }
    }

    /// Resolve the deployment key that signed one compact token.
    ///
    /// Reads the `kid` from the token's unverified header and looks it up in
    /// this verifier's configured key set, recording the key id on the current
    /// span so a verification failure names the key it was attempted against.
    /// Nothing about the token is trusted beyond the key id, which is a lookup
    /// key and not an assertion: the signature check the caller performs next is
    /// what makes the header credible.
    ///
    /// Both internal verify paths — the tenant access token and the platform
    /// session — resolve their key here so one deployment cannot end up with two
    /// notions of which keys it trusts. `verify_external_against` is deliberately
    /// not a caller: it resolves against a tenant's external JWKS, which is a
    /// different trust anchor.
    ///
    /// # Errors
    /// Returns [`AuthError::InvalidToken`] when the token is not a decodable
    /// JWT, carries no `kid`, carries a malformed one, or names a key this
    /// deployment does not hold.
    fn signing_key(&self, token: &str) -> Result<Arc<DecodingKey>, AuthError> {
        let header = decode_header(token).map_err(AuthError::from)?;
        let kid = header
            .kid
            .ok_or(AuthError::InvalidToken)
            .and_then(|kid| Kid::new(kid).map_err(|_| AuthError::InvalidToken))?;
        tracing::Span::current().record("kid", tracing::field::display(&kid));
        Ok(Arc::clone(
            self.decoding_keys
                .get(&kid)
                .ok_or(AuthError::InvalidToken)?,
        ))
    }

    /// Verify a platform-scope access token.
    ///
    /// Shares this verifier's key set and issuer policy with the tenant path so
    /// one deployment has one signing trust anchor, but decodes the platform
    /// claim shape, which carries no tenant, no roles, and no delegation chain.
    /// A token whose scope marker is anything other than the platform marker is
    /// rejected, so a tenant token can never be replayed here.
    ///
    /// Results are not cached: a platform session's continued validity depends
    /// on credential state the caller re-reads, and caching the claims would
    /// only invite treating that check as optional.
    ///
    /// # Errors
    /// Returns [`AuthError::InvalidToken`] for an unknown key id, a failed
    /// signature, a wrong issuer, or a non-platform scope marker, and
    /// [`AuthError::TokenExpired`] for an expired token.
    pub fn verify_platform(&self, token: &str) -> Result<PlatformAccessTokenClaims, AuthError> {
        let key = self.signing_key(token)?;
        let claims: PlatformAccessTokenClaims =
            verify_eddsa(token, &key, Some(self.issuer.as_str()))?;
        if claims.scope != PLATFORM_TOKEN_SCOPE {
            return Err(AuthError::InvalidToken);
        }
        Ok(claims)
    }

    /// Verify a tenant access token presented to a general Wyrd surface.
    ///
    /// Equivalent to [`Self::verify_on`] with [`TokenAudience::Wyrd`]: only a
    /// `wyrd`-audience token is accepted, so a token delegated for a narrower
    /// resource such as Bifrost cannot be replayed here.
    ///
    /// # Errors
    /// Returns the errors of [`Self::verify_on`].
    pub fn verify(
        &self,
        token: &SecretString,
        expected_tenant: &DataTenantId,
    ) -> Result<VerifiedToken, AuthError> {
        self.verify_on(token, expected_tenant, TokenAudience::Wyrd)
    }

    /// Verify a tenant access token presented to the `surface` audience.
    ///
    /// Checks the bearer size, the Ed25519 signature under the named
    /// deployment key, the issuer, the audience, and expiry (with the
    /// configured skew), then requires the token's tenant to be the request's
    /// tenant and builds the runtime principal from the claims. The accepted
    /// audiences are `wyrd` — which every tenant surface honors — and
    /// `surface` itself. Nothing is read from a store and no authority is
    /// produced: the server's authority owner attaches the account's current
    /// grants afterwards. A token this verifier already accepted for the same
    /// surface is accepted again from memory until its `exp` (after checking
    /// that its verified tenant matches `expected_tenant`), without
    /// re-checking its signature; that is the same identity decision the full
    /// check would make, since no key of this verifier can be removed.
    /// Credential and account state are checked by the server, not here. The
    /// configured skew past `exp` is left to the full check.
    ///
    /// # Errors
    /// Returns [`AuthError::BadTokenFormat`] for an oversized bearer,
    /// [`AuthError::InvalidToken`] for an unknown key, a wrong issuer or
    /// audience, or a token belonging to another tenant,
    /// [`AuthError::Jwt`] for a failed signature or undecodable claims
    /// (including a malformed ceiling), [`AuthError::TokenExpired`] for an
    /// expired token, and the claim-shape errors of
    /// [`AccessTokenClaims::into_verified`].
    #[tracing::instrument(
        level = "debug",
        skip(self, token),
        fields(
            kid = tracing::field::Empty,
            principal_id = tracing::field::Empty,
            jti = tracing::field::Empty,
            tenant_id = %expected_tenant,
            surface = surface.as_str(),
        ),
        err,
    )]
    pub fn verify_on(
        &self,
        token: &SecretString,
        expected_tenant: &DataTenantId,
        surface: TokenAudience,
    ) -> Result<VerifiedToken, AuthError> {
        let token = token.expose_secret();
        if token.len() > MAX_BEARER_TOKEN_BYTES {
            return Err(AuthError::BadTokenFormat);
        }
        let digest = Self::digest(token, surface);
        if let Some(verified) = self.remembered(&digest, Utc::now()) {
            if &verified.principal.tenant_id != expected_tenant {
                return Err(AuthError::InvalidToken);
            }
            tracing::Span::current().record("principal_id", verified.principal.id.to_string());
            return Ok(verified);
        }
        let key = self.signing_key(token)?;
        let claims = verify_access_token(token, &key, self.validation(surface))?;
        tracing::Span::current().record("principal_id", claims.principal.id.to_string());
        tracing::Span::current().record("jti", claims.jti.as_str());
        if &claims.principal.tenant_id != expected_tenant {
            return Err(AuthError::InvalidToken);
        }
        let verified = claims.into_verified()?;
        self.remember(digest, &verified);
        Ok(verified)
    }

    /// Returns an already-verified token for `surface` from the warm cache
    /// without decoding or re-verifying the JWT, if present and unexpired.
    ///
    /// Only a token previously accepted by [`Self::verify_on`] for the same
    /// `surface` is remembered, and an entry whose `exp` has passed is evicted
    /// and returns `None` so the caller falls through to the full verification
    /// path (which enforces expiry, skew, and error mapping). Because every
    /// cached entry already passed signature, issuer, audience, and claim-shape
    /// checks for `surface`, its `principal.tenant_id` is the token's verified
    /// tenant; callers that require a specific expected tenant must still check
    /// it or call [`Self::verify_on`].
    #[must_use]
    pub fn verify_cached_on(
        &self,
        token: &SecretString,
        surface: TokenAudience,
    ) -> Option<VerifiedToken> {
        let token = token.expose_secret();
        if token.len() > MAX_BEARER_TOKEN_BYTES {
            return None;
        }
        let digest = Self::digest(token, surface);
        self.remembered(&digest, Utc::now())
    }

    /// The SHA-256 of `surface` and the complete `token`, the only form a
    /// verified token is remembered under.
    fn digest(token: &str, surface: TokenAudience) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(surface.as_str().as_bytes());
        digest.update([0]);
        digest.update(token.as_bytes());
        digest.finalize().into()
    }

    /// The token remembered under `digest` when it has not expired at `now`;
    /// an expired entry is removed.
    fn remembered(&self, digest: &[u8; 32], now: DateTime<Utc>) -> Option<VerifiedToken> {
        let mut verified = self.verified.lock().unwrap_or_else(PoisonError::into_inner);
        match verified.get(digest) {
            Some(token) if now < token.exp => Some(token.clone()),
            Some(_) => {
                verified.pop(digest);
                None
            }
            None => None,
        }
    }

    /// Remembers `token` under `digest` until its expiry.
    fn remember(&self, digest: [u8; 32], token: &VerifiedToken) {
        self.verified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(digest, token.clone());
    }

    /// Access-token validation accepting `wyrd` and the `surface` audience.
    fn validation(&self, surface: TokenAudience) -> Validation {
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.set_audience(&[TokenAudience::Wyrd.as_str(), surface.as_str()]);
        validation.leeway = self.settings.allowed_clock_skew.as_secs();
        validation
    }
}

/// Issuance-side verifier for tokens minted by a trusted external OIDC issuer.
///
/// Used only by the workload RFC 7523 `jwt-bearer` exchange to validate the
/// external assertion before a Wyrd token is issued. Human ID tokens are
/// verified by the OpenID Connect relying party in `wyrd-auth-oidc`, and this
/// never verifies a Wyrd access token. Generic over the issuer resolver `I`
/// (an RPITIT trait, not dyn-compatible), so trust lookups happen per call
/// against the live config store.
pub struct ExternalVerifier<I> {
    jwks: Arc<JwksCache>,
    trusted: Arc<I>,
    settings: WyrdAuthVerifySettings,
}

impl<I> Clone for ExternalVerifier<I> {
    fn clone(&self) -> Self {
        Self {
            jwks: Arc::clone(&self.jwks),
            trusted: Arc::clone(&self.trusted),
            settings: self.settings.clone(),
        }
    }
}

impl<I: IssuerConfigResolver> ExternalVerifier<I> {
    /// Construct an external verifier over a JWKS cache and an issuer-config
    /// resolver.
    #[must_use]
    pub fn new(jwks: Arc<JwksCache>, trusted: Arc<I>, settings: WyrdAuthVerifySettings) -> Self {
        Self {
            jwks,
            trusted,
            settings,
        }
    }

    /// Verify a token issued by a trusted external OIDC issuer.
    ///
    /// Returns a [`VerifiedExternalIdentity`] with the verified subject, optional
    /// profile claims, and the raw JSON claims for downstream assertion checks
    /// (e.g. nonce). Does **not** build a `Principal`; the issuance flow owns
    /// identity lookup and grant resolution.
    ///
    /// The lookup is keyed by `(tenant, iss)`, so only an issuer the tenant
    /// trusts can vouch for an identity.
    ///
    /// # Errors
    /// - `AuthError::BadTokenFormat` — the token is oversized or not a JWT.
    /// - `AuthError::InvalidToken` — untrusted issuer, bad token shape, or
    ///   wrong audience.
    /// - `AuthError::TokenExpired` — the token's `exp` has passed.
    /// - `AuthError::VerifyUnavailable` — the JWKS endpoint is unreachable.
    #[tracing::instrument(
        level = "debug",
        skip(self, token),
        fields(tenant_id = %tenant),
        err,
    )]
    pub async fn verify_external(
        &self,
        tenant: &DataTenantId,
        token: &str,
    ) -> Result<VerifiedExternalIdentity, AuthError> {
        if token.len() > MAX_BEARER_TOKEN_BYTES {
            return Err(AuthError::BadTokenFormat);
        }

        // Read the unverified `iss` from the JWT payload to look up the trusted
        // issuer. JWTs are three base64url-no-padding parts: header.claims.sig.
        let iss_str = {
            use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
            let payload_b64 = token.split('.').nth(1).ok_or(AuthError::BadTokenFormat)?;
            let payload = URL_SAFE_NO_PAD
                .decode(payload_b64)
                .map_err(|_| AuthError::BadTokenFormat)?;
            let claims_value: serde_json::Value =
                serde_json::from_slice(&payload).map_err(|_| AuthError::InvalidToken)?;
            claims_value
                .get("iss")
                .and_then(serde_json::Value::as_str)
                .ok_or(AuthError::InvalidToken)?
                .to_owned()
        };

        // Parse the issuer string into the typed form for the trust lookup.
        let iss_url = IssuerUrl::new(iss_str).map_err(|_| AuthError::InvalidToken)?;

        // Look up this tenant's trusted issuer for the unverified `iss` in the
        // live config store. A resolver outage fails closed as
        // VerifyUnavailable; no matching issuer fails closed as InvalidToken
        // (untrusted or cross-tenant).
        let trusted = self
            .trusted
            .trusted_issuer(tenant, &iss_url)
            .await
            .map_err(|_| AuthError::VerifyUnavailable)?
            .ok_or(AuthError::InvalidToken)?;

        let claims = self
            .verify_external_against(&trusted.verification(), token)
            .await?;

        Ok(VerifiedExternalIdentity {
            issuer: claims.issuer,
            tenant_id: *tenant,
            subject: claims.subject,
            email: claims.email,
            groups: claims.groups,
            principal_kind: claims.principal_kind,
            expected_audience: claims.expected_audience,
            raw_claims: claims.raw_claims,
        })
    }

    /// Verify a federated token against an issuer the caller already resolved.
    ///
    /// This is the single authoritative external-token verification: signature
    /// over the issuer's JWKS, required and pinned issuer and audience, expiry
    /// and a present `nbf` under clock skew, and claim mapping. [`Self::verify_external`] is the tenant-scoped entry
    /// point that resolves the issuer from a tenant's configuration and then
    /// delegates here.
    ///
    /// The caller owns *which* issuer is trusted; this owns *whether* the
    /// token is valid under it.
    ///
    /// # Errors
    /// - [`AuthError::BadTokenFormat`] — the token is oversized or not a JWT.
    /// - [`AuthError::InvalidToken`] — a symmetric algorithm, a missing or
    ///   unknown `kid`, a wrong issuer or audience, or unmappable claims.
    /// - [`AuthError::TokenExpired`] — the token's `exp` has passed.
    /// - [`AuthError::Jwt`] — a missing `exp`, `iss`, or `aud`, a future
    ///   `nbf`, or another signature or decoding failure.
    /// - [`AuthError::VerifyUnavailable`] — the JWKS endpoint is unreachable.
    pub async fn verify_external_against(
        &self,
        trusted: &IssuerVerification,
        token: &str,
    ) -> Result<ExternalClaims, AuthError> {
        if token.len() > MAX_BEARER_TOKEN_BYTES {
            return Err(AuthError::BadTokenFormat);
        }
        let header = decode_header(token).map_err(AuthError::from)?;

        // Reject symmetric algorithms. Only asymmetric keys appear in JWKS.
        if matches!(
            header.alg,
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
        ) {
            return Err(AuthError::InvalidToken);
        }

        // F09 — single Kid → OidcKid conversion site.
        let kid_str = header.kid.ok_or(AuthError::InvalidToken)?;
        let oidc_kid = OidcKid::new(kid_str);

        let decoding_key = self
            .jwks
            .key(trusted.issuer.as_str(), &trusted.jwks_uri, &oidc_kid)
            .await
            .map_err(|e| match e {
                OidcError::JwksUnavailable { .. } => AuthError::VerifyUnavailable,
                OidcError::UnknownKid { .. } | OidcError::ClaimMissing { .. } => {
                    AuthError::InvalidToken
                }
            })?;

        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[trusted.issuer.as_str()]);
        validation.set_audience(&[trusted.expected_audience.as_str()]);
        // Pinning a claim the token omits proves nothing, so both pinned
        // claims must be present, and a present `nbf` must have passed.
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.validate_nbf = true;
        validation.leeway = self.settings.allowed_clock_skew.as_secs();

        let raw_claims: serde_json::Value = jsonwebtoken::decode(token, &decoding_key, &validation)
            .map(|data| data.claims)
            .map_err(|e| match e.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => AuthError::TokenExpired,
                jsonwebtoken::errors::ErrorKind::InvalidAudience
                | jsonwebtoken::errors::ErrorKind::InvalidIssuer => AuthError::InvalidToken,
                _ => AuthError::Jwt(e),
            })?;

        let mapped =
            map_claims(&trusted.claim_mapping, &raw_claims).map_err(|_| AuthError::InvalidToken)?;

        Ok(ExternalClaims {
            issuer: trusted.issuer.clone(),
            subject: mapped.subject,
            email: mapped.email,
            groups: mapped.groups,
            principal_kind: trusted.principal_kind,
            expected_audience: trusted.expected_audience.clone(),
            raw_claims,
        })
    }
}

/// The tenant access-token contract version this verifier accepts.
pub const ACCESS_TOKEN_VERSION: u16 = 2;

/// Wyrd tenant access-token claims: caller identity and restrictions, never
/// grants.
///
/// Current authority comes from the server's resolved account state. A
/// restricted-key or delegated token carries a signed
/// [`Self::permission_ceiling`] bounding it; ordinary login and unrestricted
/// Service-key tokens carry none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessTokenClaims {
    /// Token contract version; only [`ACCESS_TOKEN_VERSION`] verifies.
    pub version: u16,
    /// Subject id, JWT `sub`; always `principal.id`.
    pub sub: String,
    /// Subject the token identifies.
    pub principal: TokenPrincipalRef,
    /// Maximum authority available through this token, never a grant.
    ///
    /// Absent adds no restriction; present-and-empty permits nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_ceiling: Option<PermissionSet>,
    /// The subject's exact selected Service root, when one was
    /// selected. Execution context, never account identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_uid: Option<CardUid>,
    /// Required explicit limit on which Cards the token may attribute
    /// evidence to; checked independently of operation authority.
    pub card_access: CardAccess,
    /// RFC 8693 actor chain for delegated tokens: the outermost layer is the
    /// current actor, and earlier actors nest inside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<Box<ActClaim>>,
    /// Audience, JWT `aud`: a [`TokenAudience`] value.
    pub aud: String,
    /// Expiry as Unix seconds, JWT `exp`.
    pub exp: usize,
    /// Issued-at as Unix seconds, JWT `iat`.
    pub iat: usize,
    /// Issuer, JWT `iss`.
    pub iss: String,
    /// Token identifier.
    pub jti: String,
    /// Non-secret id of the credential this token was exchanged from, when a
    /// credential was presented.
    ///
    /// Carried so audit can name which of a principal's several live
    /// credentials made a decision — the one thing needed to revoke the right
    /// key after a leak. Absent for a federated human session and for tokens
    /// the server mints internally. It is attribution, not authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
}

/// Claims carried by a platform-scope access token.
///
/// Deliberately smaller than [`AccessTokenClaims`] and structurally unable to
/// name a tenant: a platform token has no tenancy, no roles, and no delegation
/// chain. It carries only who is acting and which credential minted it, so the
/// verifier resolves current authority from the store rather than trusting a
/// permission snapshot that a later grant change would leave stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformAccessTokenClaims {
    /// Platform principal id, JWT `sub`.
    pub sub: String,
    /// Credential that minted this token, when one did.
    ///
    /// Re-read on every platform request so revoking a credential stops the
    /// sessions it issued on the next request, and so audit can name which
    /// credential was used.
    ///
    /// Absent for a session established by federated login: a human presents an
    /// identity, not a credential, so there is no credential to name or revoke.
    /// Such a session is anchored on the principal instead, which is re-read on
    /// every verification for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
    /// Control-plane marker. Always `platform`; any other value fails
    /// verification, so a tenant token cannot be replayed as a platform one.
    pub scope: String,
    /// Expiry as Unix seconds, JWT `exp`.
    pub exp: usize,
    /// Issued-at as Unix seconds, JWT `iat`.
    pub iat: usize,
    /// Issuer, JWT `iss`.
    pub iss: String,
    /// Token identifier.
    pub jti: String,
}

/// The only accepted value of [`PlatformAccessTokenClaims::scope`].
pub const PLATFORM_TOKEN_SCOPE: &str = "platform";

/// One layer of an RFC 8693 `act` delegation chain: one actor, with the
/// actor before it nested in [`Self::act`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActClaim {
    /// Actor id at this delegation layer.
    pub sub: String,
    /// Actor principal at this delegation layer.
    pub principal: TokenPrincipalRef,
    /// The actor's exact root; every actor runs under a resolved root.
    pub workload_uid: CardUid,
    /// Non-secret id of the credential the actor authenticated with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
    /// The actor that acted before this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<Box<ActClaim>>,
}

/// Wire-side account reference embedded in JWT claims.
///
/// Account identity only: execution context and Card access are separate
/// claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenPrincipalRef {
    /// Stable principal id.
    pub id: PrincipalId,
    /// Account kind.
    pub kind: PrincipalKindTag,
    /// Tenant isolation key.
    pub tenant_id: DataTenantId,
}

/// Refresh-token claims for any principal kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshTokenClaims {
    /// Subject id, equal to `principal_id`.
    pub sub: String,
    /// Principal kind.
    pub principal_kind: PrincipalKindTag,
    /// Stable principal id.
    pub principal_id: PrincipalId,
    /// Tenant isolation key.
    pub tenant_id: DataTenantId,
    /// Expiry as Unix seconds, JWT `exp`.
    pub exp: usize,
    /// Issued-at as Unix seconds, JWT `iat`.
    pub iat: usize,
    /// Issuer, JWT `iss`.
    pub iss: String,
    /// Token identifier.
    pub jti: String,
}

impl From<(&RuntimePrincipalRef, DataTenantId)> for TokenPrincipalRef {
    fn from((ref_, tenant_id): (&RuntimePrincipalRef, DataTenantId)) -> Self {
        Self {
            id: ref_.id,
            kind: ref_.kind.tag(),
            tenant_id,
        }
    }
}

impl From<&Principal> for TokenPrincipalRef {
    fn from(principal: &Principal) -> Self {
        Self {
            id: principal.id,
            kind: principal.kind.tag(),
            tenant_id: principal.tenant_id,
        }
    }
}

impl AccessTokenClaims {
    /// The tenant the unverified claims of compact access `token` name,
    /// read only to select the tenant [`TokenVerifier::verify_on`] then
    /// verifies the token against.
    ///
    /// Only `principal.tenant_id` is decoded; the verifier decodes and
    /// checks every claim once the signature verifies.
    ///
    /// # Errors
    /// Returns [`AuthError::BadTokenFormat`] when `token` is not a compact
    /// JWT with a base64url payload, and [`AuthError::InvalidToken`] when
    /// the payload names no tenant.
    pub fn unverified_tenant(token: &str) -> Result<DataTenantId, AuthError> {
        /// The one claim read before verification.
        #[derive(Deserialize)]
        struct Claims {
            /// Subject, of which only the tenant is read.
            principal: Principal,
        }

        /// The subject's tenant.
        #[derive(Deserialize)]
        struct Principal {
            /// Tenant the token claims to belong to.
            tenant_id: DataTenantId,
        }

        Self::unverified_payload::<Claims>(token).map(|claims| claims.principal.tenant_id)
    }

    /// Every unverified claim of compact access `token`, decoded without
    /// checking its signature, so a refusal can still classify a token
    /// whose claims are not access-token claims as one.
    ///
    /// # Errors
    /// Returns [`AuthError::BadTokenFormat`] when `token` is not a compact
    /// JWT with a base64url payload, and [`AuthError::InvalidToken`] when
    /// the payload is not access-token claims.
    pub fn unverified(token: &str) -> Result<Self, AuthError> {
        Self::unverified_payload(token)
    }

    /// Decodes the unverified payload segment of compact `token` as `T`.
    ///
    /// # Errors
    /// Returns [`AuthError::BadTokenFormat`] when `token` is not a compact
    /// JWT with a base64url payload, and [`AuthError::InvalidToken`] when
    /// the payload is not a `T`.
    fn unverified_payload<T: DeserializeOwned>(token: &str) -> Result<T, AuthError> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

        let payload = token.split('.').nth(1).ok_or(AuthError::BadTokenFormat)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| AuthError::BadTokenFormat)?;
        serde_json::from_slice(&bytes).map_err(|_| AuthError::InvalidToken)
    }

    /// Convert verified claims into a runtime verified-token envelope.
    ///
    /// The runtime principal carries the claims' identity, Card limit, root,
    /// and credential with empty authority; the signed ceiling rides beside
    /// it. Nothing is read from a store.
    ///
    /// Fails closed on every inconsistent shape: a contract version other than
    /// [`ACCESS_TOKEN_VERSION`], a subject other than the
    /// account id, a kind other than `tenant_admin`, `user`, or `service`, a
    /// duplicate or oversized scope, a direct scope without its root, a root
    /// beside unscoped access, an unresolved `root_required` on a non-Service
    /// account, or a delegated token that is not scoped, carries a top-level
    /// credential, or names an actor that is not a Service in the same tenant.
    ///
    /// # Errors
    /// Returns [`AuthError::InvalidToken`] for any inconsistent claim shape,
    /// [`AuthError::DelegationDepthExceeded`] past [`MAX_DELEGATION_DEPTH`]
    /// actors, and [`AuthError::InvalidToken`] for an out-of-range expiry.
    pub fn into_verified(&self) -> Result<VerifiedToken, AuthError> {
        let kind = tenant_account_kind(self.principal.kind)?;
        if self.version != ACCESS_TOKEN_VERSION || self.sub != self.principal.id.to_string() {
            return Err(AuthError::InvalidToken);
        }
        let direct = self.act.is_none();
        let consistent = match (&self.card_access, &self.workload_uid) {
            (CardAccess::Scoped { cards }, root) => {
                scope_is_canonical(cards)
                    && (!direct || root.as_ref().is_some_and(|root| cards.contains(root)))
            }
            (CardAccess::AnyRegistered, None) => direct,
            (CardAccess::RootRequired { .. }, None) => direct && kind == PrincipalKind::Service,
            (CardAccess::AnyRegistered | CardAccess::RootRequired { .. }, Some(_)) => false,
        };
        if !consistent || (!direct && self.cid.is_some()) {
            return Err(AuthError::InvalidToken);
        }
        let principal = Principal::new(
            self.principal.id,
            kind,
            self.principal.tenant_id,
            PermissionSet::new(),
        )
        .with_credential_id(parse_cid(self.cid.as_deref())?)
        .with_card_access(self.card_access.clone(), self.workload_uid.clone());
        let delegation_chain = flatten_act_chain(self.act.as_deref(), self.principal.tenant_id)?;
        let exp = i64::try_from(self.exp)
            .ok()
            .and_then(|exp| DateTime::<Utc>::from_timestamp(exp, 0))
            .ok_or(AuthError::InvalidToken)?;
        let iat = i64::try_from(self.iat)
            .ok()
            .and_then(|iat| DateTime::<Utc>::from_timestamp(iat, 0))
            .ok_or(AuthError::InvalidToken)?;

        Ok(VerifiedToken {
            principal,
            permission_ceiling: self.permission_ceiling.clone(),
            delegation_chain,
            exp,
            iat,
        })
    }
}

/// The tenant account kind a signed claim may name.
///
/// A platform kind can never become a tenant principal, and the tenant
/// SYSTEM writer is never issued a token, so neither is admissible.
///
/// # Errors
/// Returns [`AuthError::InvalidToken`] for `global_admin` and `system`.
fn tenant_account_kind(wire: PrincipalKindTag) -> Result<PrincipalKind, AuthError> {
    match wire {
        PrincipalKindTag::TenantAdmin => Ok(PrincipalKind::TenantAdmin),
        PrincipalKindTag::User => Ok(PrincipalKind::User),
        PrincipalKindTag::Service => Ok(PrincipalKind::Service),
        PrincipalKindTag::GlobalAdmin | PrincipalKindTag::System => Err(AuthError::InvalidToken),
    }
}

/// Whether a signed scope is bounded and free of duplicates.
fn scope_is_canonical(cards: &[CardUid]) -> bool {
    cards.len() <= MAX_SCOPED_CARDS
        && cards
            .iter()
            .enumerate()
            .all(|(index, card)| !cards[..index].contains(card))
}

/// Parse an optional non-secret credential id claim.
///
/// # Errors
/// Returns [`AuthError::InvalidToken`] when present but not a credential id.
fn parse_cid<T: std::str::FromStr>(cid: Option<&str>) -> Result<Option<T>, AuthError> {
    cid.map(|cid| cid.parse().map_err(|_| AuthError::InvalidToken))
        .transpose()
}

/// Verify and decode EdDSA access-token claims.
///
/// # Errors
/// Returns [`AuthError`] when the signature or registered claims fail
/// validation, or [`AuthError::InvalidToken`] when the claims do not decode.
fn verify_access_token(
    token: &str,
    public_key: &DecodingKey,
    mut validation: Validation,
) -> Result<AccessTokenClaims, AuthError> {
    validation.algorithms = vec![Algorithm::EdDSA];
    jsonwebtoken::decode::<AccessTokenClaims>(token, public_key, &validation)
        .map(|data| data.claims)
        .map_err(AuthError::from)
}

/// Flatten a nested `act` claim into actors ordered earliest first.
///
/// The outermost layer is the current actor, so the walk collects newest
/// first and reverses; the current actor is therefore the last entry. Every
/// layer keeps its root and credential provenance.
///
/// # Errors
/// Returns [`AuthError::DelegationDepthExceeded`] past
/// [`MAX_DELEGATION_DEPTH`] layers, and [`AuthError::InvalidToken`] for a
/// layer that is not a Service account of `tenant` with `sub` equal to its id.
fn flatten_act_chain(
    mut act: Option<&ActClaim>,
    tenant: DataTenantId,
) -> Result<Vec<DelegationStep>, AuthError> {
    let mut out = Vec::new();
    while let Some(layer) = act {
        if out.len() >= MAX_DELEGATION_DEPTH {
            return Err(AuthError::DelegationDepthExceeded);
        }
        if layer.principal.kind != PrincipalKindTag::Service
            || layer.principal.tenant_id != tenant
            || layer.sub != layer.principal.id.to_string()
        {
            return Err(AuthError::InvalidToken);
        }
        out.push(DelegationStep {
            principal: RuntimePrincipalRef {
                id: layer.principal.id,
                kind: PrincipalKind::Service,
                workload_uid: Some(layer.workload_uid.clone()),
                credential_id: parse_cid(layer.cid.as_deref())?,
            },
        });
        act = layer.act.as_deref();
    }
    out.reverse();
    Ok(out)
}

/// Verify an EdDSA JWT with caller-supplied validation policy.
///
/// # Errors
/// Returns an error when signature verification, header validation, or claim
/// validation fails.
pub fn verify_eddsa_with<C: DeserializeOwned>(
    token: &str,
    public_key: &DecodingKey,
    mut validation: Validation,
) -> Result<C, AuthError> {
    validation.algorithms = vec![Algorithm::EdDSA];
    jsonwebtoken::decode::<C>(token, public_key, &validation)
        .map(|data| data.claims)
        .map_err(AuthError::Jwt)
}

/// Verify an EdDSA Wyrd token with the standard access-token policy.
///
/// Expiration is enforced, audience is unused, and issuer is enforced when
/// supplied.
///
/// # Errors
/// Returns an error when signature verification, header validation, or claim
/// validation fails.
pub fn verify_eddsa<C: DeserializeOwned>(
    token: &str,
    public_key: &DecodingKey,
    issuer: Option<&str>,
) -> Result<C, AuthError> {
    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.validate_aud = false;
    if let Some(issuer) = issuer {
        validation.set_issuer(&[issuer]);
    }
    verify_eddsa_with(token, public_key, validation)
}

/// Decode the JWT header `kid` without verifying the signature.
///
/// # Errors
/// Returns an error when the token header cannot be decoded.
pub fn decode_kid(token: &str) -> Result<Option<String>, AuthError> {
    jsonwebtoken::decode_header(token)
        .map(|header| header.kid)
        .map_err(AuthError::Jwt)
}

/// Build an EdDSA public decoding key from PEM bytes.
///
/// # Errors
/// Returns an error when the PEM bytes are not a valid EdDSA public key.
pub fn public_key_from_pem(pem: &[u8]) -> Result<DecodingKey, AuthError> {
    DecodingKey::from_ed_pem(pem).map_err(AuthError::Jwt)
}

#[cfg(test)]
mod tests;
