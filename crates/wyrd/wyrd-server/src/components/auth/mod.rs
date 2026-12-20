//! Authentication HTTP adapters and server-local auth state.

/// The [`Caller`] extractor: token-derived tenant, principal, and delegation chain.
pub mod caller_extractor;
pub mod platform_extractor;
/// The authenticated-principal extractor for routes that need the verified token.
pub mod principal_extractor;
pub mod routes;
/// Server-local authentication and authorization state.
pub mod state;
pub(crate) mod token_extract;

pub use caller_extractor::Caller;
pub use platform_extractor::PlatformCaller;
pub use principal_extractor::AuthenticatedPrincipal;
pub use routes::auth_router;
pub use state::ServerAuth;

/// Shared DB-free auth test fixtures.
#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration as StdDuration;

    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use wyrd_auth_issue::IssuingKey;
    use wyrd_auth_verify::{
        Kid, TokenPrincipalRef, TokenVerifier, WyrdAuthVerifySettings, public_key_from_pem,
    };
    use wyrd_runtime::PrincipalId;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::PrincipalKindTag;
    use wyrd_storage::{LocalSigner, StorageHandle};

    const PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";
    const PUBLIC_KEY_PEM: &[u8] = b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n";

    /// Builds a DB-free [`crate::state::AppState`] configured with a static
    /// Ed25519 signing and verifying key pair for auth extractor unit tests.
    ///
    /// # Panics
    /// Panics when temporary storage creation or static PEM parsing fails.
    pub(crate) async fn test_state() -> crate::state::AppState {
        let app_pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        let root = tempfile::tempdir().expect("temp dir");
        let signer = LocalSigner::new(root.path().to_path_buf()).expect("local signer");
        let issuing_key = Arc::new(
            IssuingKey::from_ed_pem(
                secrecy::SecretString::from(PRIVATE_KEY_PEM),
                Kid::new("k1").expect("kid is valid"),
                "wyrd",
            )
            .expect("test issuing key loads"),
        );
        let mut keys = HashMap::new();
        keys.insert(
            Kid::new("k1").expect("kid is valid"),
            Arc::new(public_key_from_pem(PUBLIC_KEY_PEM).expect("public key loads")),
        );
        let verifier = Arc::new(TokenVerifier::new(
            keys,
            "wyrd",
            WyrdAuthVerifySettings {
                allowed_clock_skew: StdDuration::ZERO,
            },
        ));
        let wyrd = wyrd_sql::WyrdPostgres::from_pools(app_pool.clone(), None);
        let vala = vala_sql::ValaPostgres::from_pool(app_pool);
        let postgres = Arc::new(crate::postgres::ServerPostgres::from_parts(wyrd, vala));
        crate::state::AppState::from_owners_for_test(crate::state::AppStateInner {
            auth: crate::components::auth::ServerAuth {
                issuing_key: Some(issuing_key),
                token_verifier: Some(verifier),
                ..crate::components::auth::ServerAuth::default()
            },
            ..crate::test_support::test_owners(
                postgres,
                Arc::new(StorageHandle::new(signer)),
                crate::test_support::test_catalog().await,
            )
        })
    }

    /// Mints a direct (non-delegated) Wyrd-audience access token for a fresh
    /// live User principal in `tenant`, expiring after `ttl`.
    ///
    /// # Panics
    /// Panics when `state` has no issuing key or signing fails.
    pub(crate) fn mint_test_user_jwt(
        state: &crate::state::AppState,
        tenant: DataTenantId,
        ttl: chrono::Duration,
    ) -> String {
        let principal = TokenPrincipalRef {
            id: PrincipalId::new(uuid::Uuid::now_v7()),
            kind: PrincipalKindTag::User,
            tenant_id: tenant,
        };
        crate::test_support::admit_accounts(state, tenant, &[principal.id], &[]);
        state
            .auth
            .issuing_key
            .as_ref()
            .expect("test state has issuing key")
            .issue_access_token(
                wyrd_auth_issue::AccessGrant {
                    principal,
                    permission_ceiling: None,
                    card_access: wyrd_spec::auth::CardAccess::AnyRegistered,
                    workload_uid: None,
                    credential_id: None,
                    act: None,
                    audience: wyrd_spec::auth::TokenAudience::Wyrd,
                },
                ttl,
            )
            .expect("test jwt mints")
    }
}
