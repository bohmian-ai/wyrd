//! Database logins of the test environment, for cases that connect without
//! `PgFixture`.
//!
//! A missing or malformed login fails the calling case. Messages name the
//! variable and never its value, which carries a password.

use secrecy::ExposeSecret;
use wyrd_sql::dsn::ResolvedDsns;
use wyrd_sql::{OperatorPool, PoolConfig};

/// Serving DSNs of the test environment.
///
/// # Panics
/// Panics when the tenant login is unset or either DSN is malformed.
fn test_dsns() -> ResolvedDsns {
    ResolvedDsns::from_env().expect("pg_tests require configured Wyrd database DSNs")
}

/// Platform-login operator DSN that runs migrations and owns every object, as
/// `wyrd-server migrate` does; the tenant login when it serves alone.
///
/// # Panics
/// Panics as [`test_dsns`] does.
pub(crate) fn database_url() -> String {
    test_dsns().platform().expose_secret().to_owned()
}

/// Tenant-login DSN that serving tenant pools connect with.
///
/// # Panics
/// Panics as [`test_dsns`] does.
pub(crate) fn app_database_url() -> String {
    test_dsns().app.expose_secret().to_owned()
}

/// Platform-login DSN as supplied, for cases that need it apart from the
/// tenant login.
///
/// # Panics
/// Panics as [`test_dsns`] does, or when no separate platform login is set.
pub(crate) fn platform_database_url() -> String {
    test_dsns()
        .platform_admin
        .expect("WYRD_PLATFORM_DATABASE_URL names a separate platform login")
        .expose_secret()
        .to_owned()
}

/// Superuser DSN that a serving process must refuse to run as.
///
/// # Panics
/// Panics when `WYRD_TEST_DATABASE_ADMIN_URL` is unset or not UTF-8.
pub(crate) fn admin_database_url() -> String {
    // `VarError` can carry the raw value, so only its absence is reported.
    let Ok(url) = std::env::var("WYRD_TEST_DATABASE_ADMIN_URL") else {
        panic!("WYRD_TEST_DATABASE_ADMIN_URL must name the superuser login");
    };
    url
}

/// Opens an owner-login [`OperatorPool`] on `url`, as the one-off
/// `wyrd-server migrate` does, so tests migrate and inspect through the same
/// handle and lease path.
///
/// # Errors
/// Returns the pool construction or connection failure.
pub(crate) async fn owner_pool(url: &str) -> Result<OperatorPool, sqlx::Error> {
    wyrd_sql::pool::build_pool(url, PoolConfig::migrator_defaults())
        .await
        .map(OperatorPool::from)
}
