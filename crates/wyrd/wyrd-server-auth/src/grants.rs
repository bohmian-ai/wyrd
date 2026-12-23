//! Transport-independent tenant token grant execution (API-key exchange,
//! OTLP API-key authentication, RFC 8693 delegation, and refresh rotation).

use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use wyrd_auth::card_scope::{
    MINT_KIND_API_KEY_EXCHANGE, MINT_KIND_REFRESH, stage_scope_mint_failure_audit,
};
use wyrd_auth::exchange_api_key::{
    DelegateToken, ExchangeApiKey, api_key_invalid, map_exchange_error_to_wyrd,
};
use wyrd_auth::issuance::{ExchangedToken, TenantTokenIssuer};
use wyrd_auth::issue_api_key::WyrdApiKey;
use wyrd_auth::refresh::{RefreshError, RefreshTokens, tenant_from_refresh_jwt};
use wyrd_auth_verify::{AccessTokenClaims, VerifiedToken};
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_outbox::ScribeOutbox;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{OAuthClientId, SecretBearer, TokenAudience};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, TenantSlug};
use wyrd_sql::TenantConn;

use crate::errors::{auth_not_configured, store_unavailable};
use crate::state::ServerAuth;

/// Tenant-grant execution over one server's auth, database, and audit handles.
pub struct TokenGrants<'a> {
    /// Pooled PostgreSQL access for opening tenant grant transactions.
    pub postgres: &'a ServerPostgres,
    /// Authentication handles (issuing key, token verifier, authority cache).
    pub auth: &'a ServerAuth,
    /// Shared Scribe outbox for staging mint and failure audit events.
    pub outbox: &'a Arc<ScribeOutbox>,
    /// Correlating request id attached to staged audit events.
    pub request_id: &'a str,
}

impl<'a> TokenGrants<'a> {
    /// Bind one token-grant runner to existing handles and `request_id`.
    #[must_use]
    pub const fn new(
        postgres: &'a ServerPostgres,
        auth: &'a ServerAuth,
        outbox: &'a Arc<ScribeOutbox>,
        request_id: &'a str,
    ) -> Self {
        Self {
            postgres,
            auth,
            outbox,
            request_id,
        }
    }

    /// Exchange a Wyrd API key for an access token of its own principal,
    /// under the workload root `workload_uid` selects, if any.
    ///
    /// A key that does not parse names no tenant, so it is refused with the
    /// same error every invalid key earns.
    ///
    /// # Errors
    /// Returns [`WyrdError::ApiKeyInvalid`] for every unusable key, its
    /// refusal staged on the audit outbox when it names a tenant, and a store
    /// or issuance error.
    pub async fn api_key(
        &self,
        api_key: &SecretBearer,
        workload_uid: Option<CardUid>,
    ) -> Result<ExchangedToken, WyrdError> {
        let presented = SecretString::from(api_key.expose().to_owned());
        let (parsed, mut conn, exchange) = self.api_key_exchange(api_key.expose()).await?;
        let exchanged = match exchange
            .execute(&mut conn, presented, workload_uid, self.request_id)
            .await
        {
            Ok(exchanged) => exchanged,
            Err(error) => {
                let wyrd = map_exchange_error_to_wyrd(&mut conn, &parsed.prefix, error).await;
                stage_scope_mint_failure_audit(
                    &**self.outbox,
                    parsed.tenant_id,
                    self.request_id,
                    MINT_KIND_API_KEY_EXCHANGE,
                    &wyrd,
                );
                return Err(wyrd);
            }
        };
        conn.commit().await.map_err(store_unavailable)?;
        Ok(exchanged)
    }

    /// Authenticate one OTLP request by the API key its exporter sent, without
    /// minting a token.
    ///
    /// The same key verification as [`Self::api_key`], committed with the
    /// key's use record, yielding the verified principal the exchanged token
    /// would carry under the root `workload_uid` selects, if any.
    ///
    /// # Errors
    /// Returns [`WyrdError::ApiKeyInvalid`] for every unusable key, and a
    /// store or issuance error.
    pub async fn api_key_principal(
        &self,
        api_key: &SecretString,
        workload_uid: Option<CardUid>,
    ) -> Result<VerifiedToken, WyrdError> {
        let (parsed, mut conn, exchange) = self.api_key_exchange(api_key.expose_secret()).await?;
        let verified = match exchange
            .authenticate(&mut conn, api_key, workload_uid)
            .await
        {
            Ok(verified) => verified,
            Err(error) => {
                return Err(map_exchange_error_to_wyrd(&mut conn, &parsed.prefix, error).await);
            }
        };
        conn.commit().await.map_err(store_unavailable)?;
        Ok(verified)
    }

    /// Parse a presented API key and open its tenant's transaction, with the
    /// API-key exchange bound to this server's issuer.
    async fn api_key_exchange(
        &self,
        api_key: &str,
    ) -> Result<(WyrdApiKey, TenantConn<'a>, ExchangeApiKey), WyrdError> {
        let parsed = WyrdApiKey::parse(api_key).map_err(|_| api_key_invalid())?;
        let issuer = self.issuer()?;
        let conn = self
            .postgres
            .tenant_conn(parsed.tenant_id)
            .await
            .map_err(store_unavailable)?;
        Ok((parsed, conn, ExchangeApiKey { issuer }))
    }

    /// Run an RFC 8693 delegation: the holder of `actor_token` acts for the
    /// holder of `subject_token`, bound to `audience`.
    ///
    /// # Errors
    /// Returns [`WyrdError::BadTokenFormat`] for a subject token that is not
    /// a compact JWT, and the refusals of [`DelegateToken::execute`].
    pub async fn delegate(
        &self,
        subject_token: &SecretBearer,
        actor_token: &SecretBearer,
        audience: TokenAudience,
    ) -> Result<ExchangedToken, WyrdError> {
        let issuer = self.issuer()?;
        let verifier = self
            .auth
            .token_verifier
            .clone()
            .ok_or_else(auth_not_configured)?;
        let tenant_id = tenant_from_unverified_subject_token(subject_token.expose())?;
        let conn = self
            .postgres
            .tenant_conn(tenant_id)
            .await
            .map_err(store_unavailable)?;
        let exchanged = DelegateToken { issuer, verifier }
            .execute(
                conn,
                SecretString::from(subject_token.expose().to_owned()),
                SecretString::from(actor_token.expose().to_owned()),
                audience,
                self.request_id,
            )
            .await?;
        Ok(exchanged)
    }

    /// Renew a human session with its refresh token for `client` (RFC 6749 §6).
    ///
    /// # Errors
    /// Returns the refusals of [`RefreshTokens::execute`], each staged on
    /// the audit outbox, the route refusals of the tenant authority, and a
    /// store error.
    pub async fn refresh(
        &self,
        refresh_token: &SecretBearer,
        client: OAuthClientId,
    ) -> Result<(ExchangedToken, TenantSlug), WyrdError> {
        let tenant_id = tenant_from_refresh_jwt(refresh_token.expose())?;
        let mut conn = self
            .postgres
            .tenant_conn(tenant_id)
            .await
            .map_err(store_unavailable)?;
        let exchanged = match (RefreshTokens {
            issuer: self.issuer()?,
        })
        .execute(
            &mut conn,
            SecretString::from(refresh_token.expose().to_owned()),
            client,
            self.request_id,
        )
        .await
        {
            Ok(exchanged) => exchanged,
            Err(error) => {
                if matches!(error, RefreshError::Reused) {
                    conn.commit().await.map_err(store_unavailable)?;
                }
                let wyrd = WyrdError::from(error);
                stage_scope_mint_failure_audit(
                    &**self.outbox,
                    tenant_id,
                    self.request_id,
                    MINT_KIND_REFRESH,
                    &wyrd,
                );
                return Err(wyrd);
            }
        };
        let route = self
            .auth
            .authority
            .route(self.postgres.wyrd(), exchanged.tenant)
            .await?;
        conn.commit().await.map_err(store_unavailable)?;
        Ok((exchanged, route))
    }

    /// The tenant issuance owner.
    fn issuer(&self) -> Result<TenantTokenIssuer, WyrdError> {
        self.auth
            .tenant_issuer(self.outbox)
            .ok_or_else(auth_not_configured)
    }
}

/// The tenant a subject access token's unverified claims name.
fn tenant_from_unverified_subject_token(token: &str) -> Result<DataTenantId, WyrdError> {
    AccessTokenClaims::unverified(token)
        .map(|claims| claims.principal.tenant_id)
        .map_err(|_| WyrdError::BadTokenFormat {
            message: "subject_token is not a compact JWT".to_owned(),
            details: serde_json::json!({}),
        })
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use wyrd_auth_verify::{AccessTokenClaims, TokenPrincipalRef};
    use wyrd_runtime::PrincipalId;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{CardAccess, PrincipalKindTag};

    use super::tenant_from_unverified_subject_token;

    #[test]
    fn extracts_tenant_from_unverified_access_token() {
        let tenant_id: DataTenantId = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b01"
            .parse()
            .expect("static tenant id is valid");
        let principal_id: PrincipalId = "01890f28-7c4a-7cc3-98e7-4f4a3c2d1b00"
            .parse()
            .expect("static principal id is valid");
        let claims = AccessTokenClaims {
            version: wyrd_auth_verify::ACCESS_TOKEN_VERSION,
            sub: principal_id.to_string(),
            principal: TokenPrincipalRef {
                id: principal_id,
                kind: PrincipalKindTag::User,
                tenant_id,
            },
            permission_ceiling: None,
            workload_uid: None,
            card_access: CardAccess::AnyRegistered,
            act: None,
            aud: "wyrd".to_owned(),
            exp: 9_999_999_999,
            iat: 0,
            iss: "test".to_owned(),
            jti: "01K00000000000000000000000".to_owned(),
            cid: None,
        };
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_string(&claims)
                .expect("claims serialize")
                .as_bytes(),
        );
        let fake_jwt = format!("header.{payload}.sig");

        let result = tenant_from_unverified_subject_token(&fake_jwt).expect("extracts tenant");
        assert_eq!(result, tenant_id);
    }

    #[test]
    fn rejects_non_json_payload() {
        let garbage = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"not json at all");
        let fake_jwt = format!("header.{garbage}.sig");

        let result = tenant_from_unverified_subject_token(&fake_jwt);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_malformed_claims_beside_a_valid_tenant() {
        let claims = serde_json::json!({
            "principal": { "tenant_id": DataTenantId::new_v7() },
            "permissions": 42,
        });
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
        let result = tenant_from_unverified_subject_token(&format!("header.{payload}.sig"));
        assert!(matches!(
            result,
            Err(wyrd_spec::error::WyrdError::BadTokenFormat { .. })
        ));
    }

    #[test]
    fn rejects_bad_base64_payload() {
        let result = tenant_from_unverified_subject_token("not.a.jwt");
        assert!(result.is_err());
    }

    #[test]
    fn rejects_wrong_segment_count() {
        let result = tenant_from_unverified_subject_token("onlyone");
        assert!(result.is_err());
    }
}
