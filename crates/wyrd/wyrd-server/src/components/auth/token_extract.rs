//! Shared bearer-token extraction helpers for Wyrd auth handlers.

use std::sync::Arc;

use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use wyrd_auth_verify::{AccessTokenClaims, AuthError};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::WORKLOAD_UID_HEADER;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::request_id::RequestId;

use super::AuthenticatedPrincipal;
use crate::http::error::WyrdErrorResponse;

pub(crate) const WYRD_ACCESS_TOKEN_HEADER: HeaderName =
    HeaderName::from_static("x-wyrd-access-token");

/// Header a stock OTLP exporter sends its Wyrd API key in. Only the OTLP
/// routes, HTTP and gRPC, accept it.
pub(crate) const WYRD_API_KEY_HEADER: HeaderName = HeaderName::from_static("x-wyrd-api-key");

/// Header and gRPC metadata key that selects workload context; see
/// [`WORKLOAD_UID_HEADER`].
pub(crate) const WYRD_WORKLOAD_UID_HEADER: HeaderName =
    HeaderName::from_static(WORKLOAD_UID_HEADER);

/// The optional workload-context selector of an HTTP request, parsed by
/// [`wyrd_spec::auth::workload_uid_selector`] like every other surface's.
///
/// # Errors
/// Returns [`WyrdError::WorkloadUidRefused`] for a repeated or malformed
/// selector.
pub(crate) fn workload_uid_header(headers: &HeaderMap) -> Result<Option<CardUid>, WyrdError> {
    wyrd_spec::auth::workload_uid_selector(
        headers
            .get_all(WYRD_WORKLOAD_UID_HEADER)
            .iter()
            .map(HeaderValue::as_bytes),
    )
}

pub(crate) fn extract_wyrd_access_token(
    headers: &HeaderMap,
) -> Result<SecretString, WyrdErrorResponse> {
    let raw = headers
        .get(WYRD_ACCESS_TOKEN_HEADER)
        .ok_or_else(|| {
            WyrdErrorResponse::from(WyrdError::Unauthenticated {
                message: "missing X-Wyrd-Access-Token header".to_owned(),
                details: serde_json::json!({ "header": "x-wyrd-access-token" }),
            })
        })?
        .to_str()
        .map_err(|_| {
            WyrdErrorResponse::from(WyrdError::BadTokenFormat {
                message: "X-Wyrd-Access-Token header is not valid UTF-8".to_owned(),
                details: serde_json::json!({ "header": "x-wyrd-access-token" }),
            })
        })?;
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return Err(WyrdErrorResponse::from(WyrdError::BadTokenFormat {
            message: "X-Wyrd-Access-Token header must be a Bearer credential".to_owned(),
            details: serde_json::json!({ "header": "x-wyrd-access-token" }),
        }));
    };
    if token.is_empty() {
        return Err(WyrdErrorResponse::from(WyrdError::BadTokenFormat {
            message: "X-Wyrd-Access-Token bearer token is empty".to_owned(),
            details: serde_json::json!({ "header": "x-wyrd-access-token" }),
        }));
    }
    Ok(SecretString::from(token.to_owned()))
}

/// Read the tenant a token claims, before the token is verified, so the
/// verifier can be asked about the right tenant.
///
/// A structurally broken token is the caller's mistake and says so. A
/// well-formed JWT whose claims are not tenant access-token claims is a
/// different thing: the clearest case is a platform session, which travels on
/// this same header and names no tenant. That is not malformed input — it is a
/// credential that confers no tenant access — so it is refused as
/// unauthenticated, the same way the tenant plane refuses any token it will not
/// accept. Reporting it as a format error would both misdescribe it and tell a
/// caller which kind of token it holds.
///
/// # Errors
/// Returns [`WyrdError::BadTokenFormat`] when the value is not a compact JWT
/// with a base64 payload, and [`WyrdError::Unauthenticated`] when the payload
/// carries no tenant access-token claims.
pub(crate) fn tenant_from_unverified_access_token(
    token: &str,
) -> Result<DataTenantId, WyrdErrorResponse> {
    AccessTokenClaims::unverified_tenant(token).map_err(|error| match error {
        AuthError::BadTokenFormat => bad_token_format(),
        _ => not_tenant_access_token(),
    })
}

/// The refusal of a well-formed JWT whose claims are not tenant access-token
/// claims; see [`tenant_from_unverified_access_token`].
fn not_tenant_access_token() -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::Unauthenticated {
        message: "token is not a tenant access token".to_owned(),
        details: serde_json::json!({ "plane": "tenant" }),
    })
}

pub(crate) fn bad_token_format() -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::BadTokenFormat {
        message: "X-Wyrd-Access-Token is not a compact Wyrd JWT".to_owned(),
        details: serde_json::json!({ "header": "x-wyrd-access-token" }),
    })
}

pub(crate) fn auth_not_configured() -> WyrdErrorResponse {
    WyrdErrorResponse::from(WyrdError::AuthVerifyUnavailable {
        message: "auth backend not configured".to_owned(),
        details: serde_json::json!({ "retry_after_seconds": 1 }),
    })
}

/// Run the full Wyrd bearer-token verification sequence and return an authenticated principal.
///
/// Performs five steps in order: (1) extract the bearer token from `X-Wyrd-Access-Token`,
/// (2) decode the unverified claims to derive the expected tenant, (3) require a configured
/// verifier — returning `503 WYRD_AUTH_503_VERIFY_UNAVAILABLE` with `retry_after_seconds: 1`
/// if none is set, (4) cryptographically verify the token against the tenant, and (5) build
/// the [`AuthenticatedPrincipal`](super::AuthenticatedPrincipal) from the verified claims.
///
/// `surface` is the audience of the route being served: every surface accepts
/// `wyrd`, and a Bifrost route additionally accepts a `bifrost`-audience
/// delegated token, so a token minted for Bifrost cannot be replayed against
/// any other Wyrd surface.
///
/// This is the single verify pipeline shared by the `/v1` default-deny
/// middlewares and `AuthenticatedPrincipal::from_request_parts` (the extractor fallback for
/// off-nest routes). Every call site produces identical
/// `400`/`401`/`503` error responses because they share this function.
///
/// # Errors
/// Returns `401` when the header is missing or verification fails, `400` when
/// the token is malformed, and `503` when no verifier is configured.
pub(crate) fn verify_authenticated_principal(
    verifier: Option<&wyrd_auth_verify::TokenVerifier>,
    headers: &HeaderMap,
    surface: wyrd_auth_verify::TokenAudience,
) -> Result<VerifiedBearer, WyrdErrorResponse> {
    verify_access_token(verifier, extract_wyrd_access_token(headers)?, surface)
}

/// A bearer whose signature, expiry and claims verified, before its caller's
/// current authority is resolved.
///
/// Tokens carry identity and restrictions, never grants, so the only way to
/// an [`AuthenticatedPrincipal`] is [`Self::authorize`] against the server's
/// current authority.
#[derive(Debug)]
pub(crate) struct VerifiedBearer(wyrd_auth_verify::VerifiedToken);

impl VerifiedBearer {
    /// The tenant the verified token belongs to.
    pub(crate) const fn tenant(&self) -> wyrd_spec::DataTenantId {
        self.0.principal.tenant_id
    }

    /// Resolves the caller's current grants from the process authority cache
    /// and bounds them by the token's ceiling, its credential's current
    /// ceiling and every delegation actor's current grants.
    ///
    /// A warm cache answers from memory; a miss, known newer revision or
    /// expired freshness reloads with one statement.
    ///
    /// # Errors
    /// [`WyrdError::AuthorizationUnavailable`] when no usable authority can be
    /// acquired, and [`WyrdError::PermissionUnauthenticated`] when the
    /// account, an actor or the credential is no longer active.
    pub(crate) async fn authorize(
        self,
        state: &crate::state::AppState,
    ) -> Result<AuthenticatedPrincipal, WyrdError> {
        let Self(mut verified) = self;
        verified.principal = state
            .auth
            .authority
            .authorize(state.postgres.wyrd(), &verified)
            .await?;
        Ok(AuthenticatedPrincipal::from_verified(Arc::new(verified)))
    }
}

/// Verifies an already extracted Wyrd access `token`; its caller is
/// authorized separately by [`VerifiedBearer::authorize`].
///
/// Checks the verifier's warm `(surface, sha256(token))` cache first so repeat
/// requests skip redundant base64 decoding and JSON parsing of the JWT while
/// still enforcing `exp` and surface isolation. On a cache miss, the token's
/// unverified tenant claim selects the verification tenant and the verifier
/// checks signature, expiry, and claims against it. Only a refusal decodes
/// every unverified claim, so a token whose claims are not tenant access-token
/// claims is refused as unauthenticated however verification would have failed.
///
/// # Errors
/// Returns `BadTokenFormat` for a token that is not a compact Wyrd JWT,
/// `Unauthenticated` for one whose claims are not tenant access-token
/// claims, `AuthVerifyUnavailable` when no verifier is configured, and the
/// mapped verification error.
pub(crate) fn verify_access_token(
    verifier: Option<&wyrd_auth_verify::TokenVerifier>,
    token: SecretString,
    surface: wyrd_auth_verify::TokenAudience,
) -> Result<VerifiedBearer, WyrdErrorResponse> {
    if let Some(verified) = verifier.and_then(|v| v.verify_cached_on(&token, surface)) {
        return Ok(VerifiedBearer(verified));
    }
    let expected_tenant = tenant_from_unverified_access_token(token.expose_secret())?;
    let refused =
        |error: WyrdErrorResponse| match AccessTokenClaims::unverified(token.expose_secret()) {
            Ok(_) => error,
            Err(_) => not_tenant_access_token(),
        };
    let verifier = verifier.ok_or_else(|| refused(auth_not_configured()))?;
    let verified = verifier
        .verify_on(&token, &expected_tenant, surface)
        .map_err(|error| refused(WyrdErrorResponse::from(error)))?;
    Ok(VerifiedBearer(verified))
}

/// Header an Anthropic SDK carries its credential in.
pub(crate) const ANTHROPIC_API_KEY_HEADER: HeaderName = HeaderName::from_static("x-api-key");

/// Header a Google GenAI SDK carries its credential in.
pub(crate) const GOOGLE_API_KEY_HEADER: HeaderName = HeaderName::from_static("x-goog-api-key");

/// Every header a public gateway ingress request may carry a credential in.
const GATEWAY_CREDENTIAL_HEADERS: [HeaderName; 4] = [
    WYRD_ACCESS_TOKEN_HEADER,
    AUTHORIZATION,
    ANTHROPIC_API_KEY_HEADER,
    GOOGLE_API_KEY_HEADER,
];

/// Extracts the one Wyrd credential of a public gateway ingress request.
///
/// A credential travels in `X-Wyrd-Access-Token` or `Authorization`, each as a
/// `Bearer` credential, or as the bare value of the route's `native` SDK
/// header, if any. Exactly one credential header value must be present: presenting
/// several, repeating one, or using a provider header the route does not
/// accept fails closed. Every query parameter must be named in `query_names`,
/// so a credential placed in the URL is refused rather than ignored. The value
/// is a Wyrd access token or a Wyrd API key, never a provider key; ingress
/// tells them apart after extraction.
///
/// # Errors
/// Returns `BadTokenFormat` for a query parameter outside `query_names`,
/// several credential header values, a non-UTF-8, non-`Bearer`, or empty
/// value, and `Unauthenticated` when no accepted credential header is present.
pub(crate) fn extract_gateway_access_token(
    headers: &HeaderMap,
    native: Option<&HeaderName>,
    query: Option<&str>,
    query_names: &[&str],
) -> Result<SecretString, WyrdError> {
    let bad = |message: &str, header: &str| WyrdError::BadTokenFormat {
        message: message.to_owned(),
        details: serde_json::json!({ "header": header }),
    };
    let query = query.unwrap_or_default().as_bytes();
    if let Some((name, _)) =
        url::form_urlencoded::parse(query).find(|(name, _)| !query_names.contains(&name.as_ref()))
    {
        return Err(WyrdError::BadTokenFormat {
            message: "gateway ingress accepts credentials only in headers and refuses \
                      unexpected query parameters"
                .to_owned(),
            details: serde_json::json!({ "query_parameter": name }),
        });
    }
    let carriers = GATEWAY_CREDENTIAL_HEADERS;
    let mut presented = carriers
        .iter()
        .flat_map(|name| headers.get_all(name).iter().map(move |value| (name, value)));
    let Some((name, value)) = presented.next() else {
        return Err(WyrdError::Unauthenticated {
            message: "missing Wyrd access token".to_owned(),
            details: serde_json::json!({ "header": "authorization" }),
        });
    };
    if presented.next().is_some() {
        return Err(bad(
            "exactly one credential header must carry the Wyrd access token",
            name.as_str(),
        ));
    }
    let bearer = *name == WYRD_ACCESS_TOKEN_HEADER || *name == AUTHORIZATION;
    if !bearer && native != Some(name) {
        return Err(bad(
            "this gateway route does not accept that credential header",
            name.as_str(),
        ));
    }
    let raw = value
        .to_str()
        .map_err(|_| bad("credential header is not valid UTF-8", name.as_str()))?;
    let token = if bearer {
        raw.strip_prefix("Bearer ").ok_or_else(|| {
            bad(
                "credential header must be a Bearer credential",
                name.as_str(),
            )
        })?
    } else {
        raw
    };
    if token.is_empty() {
        return Err(bad("credential header carries no token", name.as_str()));
    }
    Ok(SecretString::from(token.to_owned()))
}

/// Read the per-request [`RequestId`] the request-id layer inserted.
///
/// Every authenticated extractor needs the correlator for audit and for the
/// response header, and every one of them fails the same way when the layer is
/// absent: the request reached a handler without passing through the layer that
/// mints it, which is a server wiring fault rather than a caller error. Owning
/// that read once is what keeps the tenant and platform extractors from
/// disagreeing about how it is reported.
///
/// # Errors
/// Returns [`WyrdError::Internal`] when the extension is missing.
pub(crate) fn request_id(parts: &Parts) -> Result<RequestId, WyrdErrorResponse> {
    parts.extensions.get::<RequestId>().cloned().ok_or_else(|| {
        WyrdErrorResponse::from(WyrdError::Internal {
            message: "missing RequestId extension".to_owned(),
            details: serde_json::json!({ "extension": "RequestId" }),
        })
    })
}

/// Credential-carrier cases of [`extract_gateway_access_token`]: each accepted
/// header alone, and the missing, repeated, mixed, non-bearer, empty,
/// foreign-native, and URL-borne credentials it refuses before verification.
#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderName, HeaderValue};
    use secrecy::ExposeSecret;
    use wyrd_spec::error::WyrdError;

    use super::{ANTHROPIC_API_KEY_HEADER, extract_gateway_access_token, verify_access_token};

    /// Extracts from `headers` on an Anthropic route whose only accepted query
    /// parameter is `alt`.
    fn extract(
        headers: &[(&'static str, &'static str)],
        query: Option<&str>,
    ) -> Result<String, WyrdError> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        extract_gateway_access_token(&map, Some(&ANTHROPIC_API_KEY_HEADER), query, &["alt"])
            .map(|token| token.expose_secret().to_owned())
    }

    /// Exactly one carrier yields the token: a `Bearer` in
    /// `X-Wyrd-Access-Token` or `Authorization`, or the route's bare native
    /// header. Missing, repeated, mixed, non-bearer, foreign-native, empty, and
    /// URL-borne credentials are refused before verification.
    #[test]
    fn gateway_access_token_needs_exactly_one_accepted_header() {
        for headers in [
            [("x-wyrd-access-token", "Bearer jwt")],
            [("authorization", "Bearer jwt")],
            [("x-api-key", "jwt")],
        ] {
            assert_eq!(
                extract(&headers, Some("alt=sse")).ok().as_deref(),
                Some("jwt")
            );
        }
        assert!(matches!(
            extract(&[], None),
            Err(WyrdError::Unauthenticated { .. })
        ));
        for (headers, query) in [
            (
                &[("x-api-key", "jwt"), ("authorization", "Bearer jwt")][..],
                None,
            ),
            (&[("x-api-key", "jwt"), ("x-api-key", "jwt")][..], None),
            (&[("authorization", "jwt")][..], None),
            (&[("x-wyrd-access-token", "Bearer ")][..], None),
            (&[("x-goog-api-key", "jwt")][..], None),
            (&[("x-api-key", "jwt")][..], Some("key=jwt")),
        ] {
            assert!(
                matches!(
                    extract(headers, query),
                    Err(WyrdError::BadTokenFormat { .. })
                ),
                "{headers:?} {query:?}"
            );
        }
    }

    const PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";
    const PUBLIC_KEY_PEM: &[u8] = b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n";

    /// Access-token claims for a fresh User of a fresh tenant, as JSON.
    ///
    /// # Panics
    /// Panics when the claims fail to serialize.
    fn claims() -> serde_json::Value {
        let principal = wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7());
        serde_json::to_value(wyrd_auth_verify::AccessTokenClaims {
            version: wyrd_auth_verify::ACCESS_TOKEN_VERSION,
            sub: principal.to_string(),
            principal: wyrd_auth_verify::TokenPrincipalRef {
                id: principal,
                kind: wyrd_spec::auth::PrincipalKindTag::User,
                tenant_id: wyrd_spec::DataTenantId::new_v7(),
            },
            permission_ceiling: None,
            workload_uid: None,
            card_access: wyrd_spec::auth::CardAccess::AnyRegistered,
            act: None,
            aud: "wyrd".to_owned(),
            exp: 9_999_999_999,
            iat: 0,
            iss: "wyrd".to_owned(),
            jti: "01K00000000000000000000000".to_owned(),
            cid: None,
        })
        .expect("claims serialize")
    }

    /// `claims` signed by the test key `k1`.
    ///
    /// # Panics
    /// Panics when the test key does not parse or the token fails to sign.
    fn sign(claims: &serde_json::Value) -> secrecy::SecretString {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
        header.kid = Some("k1".to_owned());
        let key = jsonwebtoken::EncodingKey::from_ed_pem(PRIVATE_KEY_PEM.as_bytes())
            .expect("test key parses");
        jsonwebtoken::encode(&header, claims, &key)
            .expect("token signs")
            .into()
    }

    /// The error code `token` is refused with, with or without a
    /// `configured` verifier, or `None` when it verifies.
    ///
    /// # Panics
    /// Panics when the test key does not load.
    fn refusal(configured: bool, token: secrecy::SecretString) -> Option<String> {
        let keys = std::collections::HashMap::from([(
            wyrd_auth_verify::Kid::new("k1").expect("kid is valid"),
            std::sync::Arc::new(
                wyrd_auth_verify::public_key_from_pem(PUBLIC_KEY_PEM).expect("public key loads"),
            ),
        )]);
        let verifier = wyrd_auth_verify::TokenVerifier::new(
            keys,
            "wyrd",
            wyrd_auth_verify::WyrdAuthVerifySettings::default(),
        );
        verify_access_token(
            configured.then_some(&verifier),
            token,
            wyrd_auth_verify::TokenAudience::Wyrd,
        )
        .err()
        .map(|error| error.0.code().to_owned())
    }

    /// A signed token whose tenant parses but whose other claims are not
    /// access-token claims is refused as unauthenticated, as before
    /// verification read only the tenant, whether or not a verifier is
    /// configured; valid, badly signed, and malformed tokens keep their own
    /// classification.
    ///
    /// # Panics
    /// Panics when any token is classified differently.
    #[test]
    fn malformed_claims_are_refused_as_unauthenticated() {
        let mut malformed = claims();
        malformed["permissions"] = serde_json::json!(42);
        for verifier in [true, false] {
            assert_eq!(
                refusal(verifier, sign(&malformed)).as_deref(),
                Some("WYRD_AUTH_401_UNAUTHENTICATED"),
                "verifier configured: {verifier}"
            );
        }

        assert_eq!(refusal(true, sign(&claims())), None, "valid claims verify");
        let (token, other) = (sign(&claims()), sign(&claims()));
        let (token, other) = (token.expose_secret(), other.expose_secret());
        let signature = |token: &str| token.rfind('.').expect("compact JWT");
        let forged = format!(
            "{}{}",
            &token[..signature(token)],
            &other[signature(other)..]
        );
        assert_eq!(
            refusal(true, forged.into()).as_deref(),
            Some("WYRD_AUTH_401_INVALID_TOKEN"),
            "a bad signature stays an invalid token"
        );
        assert_eq!(
            refusal(true, "not-a-jwt".to_owned().into()).as_deref(),
            Some("WYRD_AUTH_400_BAD_TOKEN_FORMAT")
        );
        assert_eq!(
            refusal(false, sign(&claims())).as_deref(),
            Some("WYRD_AUTH_503_VERIFY_UNAVAILABLE"),
            "valid claims without a verifier stay unavailable"
        );
    }

    /// Warm-cache hits skip unverified JWT decoding on the verified surface
    /// while preserving surface isolation and token expiry enforcement.
    ///
    /// # Panics
    /// Panics when the test key fails to load or an invariant check fails.
    #[test]
    fn warm_token_cache_preserves_surface_isolation_and_expiry() {
        let keys = std::collections::HashMap::from([(
            wyrd_auth_verify::Kid::new("k1").expect("kid is valid"),
            std::sync::Arc::new(
                wyrd_auth_verify::public_key_from_pem(PUBLIC_KEY_PEM).expect("public key loads"),
            ),
        )]);
        let verifier = wyrd_auth_verify::TokenVerifier::new(
            keys,
            "wyrd",
            wyrd_auth_verify::WyrdAuthVerifySettings::default(),
        );

        let mut bifrost = claims();
        bifrost["aud"] = serde_json::json!("bifrost");
        let bifrost_token = sign(&bifrost);

        let first = verify_access_token(
            Some(&verifier),
            bifrost_token.clone(),
            wyrd_auth_verify::TokenAudience::Bifrost,
        )
        .expect("bifrost token verifies on bifrost surface");
        let second = verify_access_token(
            Some(&verifier),
            bifrost_token.clone(),
            wyrd_auth_verify::TokenAudience::Bifrost,
        )
        .expect("warm cache serves repeat bifrost verification");
        assert_eq!(first.0.principal.id, second.0.principal.id);

        let wrong_surface = verify_access_token(
            Some(&verifier),
            bifrost_token,
            wyrd_auth_verify::TokenAudience::Wyrd,
        )
        .expect_err("cached bifrost token must not verify on wyrd surface");
        assert_eq!(wrong_surface.0.code(), "WYRD_AUTH_401_INVALID_TOKEN");

        let mut expired = claims();
        expired["exp"] = serde_json::json!(1);
        let expired_err = verify_access_token(
            Some(&verifier),
            sign(&expired),
            wyrd_auth_verify::TokenAudience::Wyrd,
        )
        .expect_err("expired token must be rejected");
        assert_eq!(expired_err.0.code(), "WYRD_AUTH_401_TOKEN_EXPIRED");
    }
}
