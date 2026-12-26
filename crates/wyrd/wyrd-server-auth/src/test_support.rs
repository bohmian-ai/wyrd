//! DB-free authentication test fixtures shared by server auth and HTTP unit tests.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::types::Json;
use wyrd_auth::authority::TenantAuthority;
use wyrd_auth_issue::IssuingKey;
use wyrd_auth_verify::{
    Kid, TokenPrincipalRef, TokenVerifier, WyrdAuthVerifySettings, public_key_from_pem,
};
use wyrd_runtime::PrincipalId;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_outbox::ScribeSink;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalKindTag;
use wyrd_sql::queries::auth::{AuthorityServiceAccount, AuthorityState};

use crate::{AuthHandles, ServerAuth};

const PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEID78cHNjuFihX8aWPytQRoR2iUKHVXgdh92bcTcjQTYV\n-----END PRIVATE KEY-----\n";
const PUBLIC_KEY_PEM: &[u8] = b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n";

/// Build DB-free [`AuthHandles`] configured with a static Ed25519 signing and
/// verifying key pair.
///
/// # Panics
/// Panics when static PEM parsing fails.
#[must_use]
pub fn test_auth_handles() -> AuthHandles {
    let app_pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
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
    let postgres = Arc::new(ServerPostgres::from_parts(wyrd, vala));
    let auth = ServerAuth {
        issuing_key: Some(issuing_key),
        token_verifier: Some(verifier),
        ..ServerAuth::default()
    };
    let outbox = ScribeSink::bounded_outbox(
        None,
        4 * 1024 * 1024,
        wyrd_runtime::outbox::OutboxLimits {
            items: 256,
            bytes: 16 * 1024 * 1024,
        },
        None,
        None,
    );
    AuthHandles::new(postgres, auth, outbox)
}

/// Seed `handles`'s authority cache so `users` and `service_accounts` are live
/// in `tenant` without hitting Postgres.
///
/// # Panics
/// Panics if the empty test authority fails to compile.
pub fn admit_accounts(
    handles: &AuthHandles,
    tenant: DataTenantId,
    users: &[PrincipalId],
    service_accounts: &[PrincipalId],
) {
    let loaded = TenantAuthority::compile(AuthorityState {
        admitted: true,
        revision: 0,
        bindings: Json(Vec::new()),
        memberships: Json(Vec::new()),
        users: Json(users.iter().map(PrincipalId::as_uuid).collect()),
        service_accounts: Json(
            service_accounts
                .iter()
                .map(|id| AuthorityServiceAccount {
                    id: id.as_uuid(),
                    principal_kind: "service".to_owned(),
                    restriction_kind: None,
                    restriction_name: None,
                })
                .collect(),
        ),
        api_keys: Json(Vec::new()),
    })
    .expect("an empty authority compiles");
    let generation = handles.authority.generation();
    handles.authority.install(tenant, generation, loaded);
}

/// Mint a direct Wyrd-audience access token for a fresh live User principal in
/// `tenant`, expiring after `ttl`.
///
/// # Panics
/// Panics when `handles` has no issuing key or signing fails.
#[must_use]
pub fn mint_test_user_jwt(
    handles: &AuthHandles,
    tenant: DataTenantId,
    ttl: chrono::Duration,
) -> String {
    let principal = TokenPrincipalRef {
        id: PrincipalId::new(uuid::Uuid::now_v7()),
        kind: PrincipalKindTag::User,
        tenant_id: tenant,
    };
    admit_accounts(handles, tenant, &[principal.id], &[]);
    handles
        .issuing_key
        .as_ref()
        .expect("test handles have issuing key")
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
