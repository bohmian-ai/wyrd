//! Boot-priming controls of the test server, and the catalog priming fills.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bifrost_oracle::catalog::BifrostCatalog;
use bifrost_oracle::oracle::{BootPrimingLimits, BootPrimingReport};
use bifrost_oracle::storage::BifrostStorage;
use secrecy::ExposeSecret as _;
use vala_sql::ValaPostgres;
use wyrd_dev_fixtures::pg::PgFixture;

use super::{WyrdTestServer, WyrdTestServerBuilder, WyrdTestServerError};
use crate::bifrost::object_reads::{ObjectReadProbe, ReadStall};

/// What a journey asked of one server's boot priming.
#[derive(Default)]
pub(super) struct BootPrimingSetup {
    /// Limits priming runs under; `None` leaves the server unprimed.
    limits: Option<BootPrimingLimits>,
    /// Startup read held until the journey releases it.
    held: Option<Arc<HeldBootRead>>,
}

impl BootPrimingSetup {
    /// Returns the limits to start with. Without a request the window is empty,
    /// so nothing is read.
    pub(super) fn limits(&self) -> BootPrimingLimits {
        self.limits.clone().unwrap_or_else(|| BootPrimingLimits {
            window: Duration::ZERO,
            ..BootPrimingLimits::default()
        })
    }

    /// Constructs the server's catalog, arming the held read on `reads` first.
    ///
    /// # Errors
    /// Same conditions as [`test_catalog`].
    pub(super) async fn catalog(
        &self,
        fixture: &PgFixture,
        storage: Arc<BifrostStorage>,
        postgres: &ValaPostgres,
        reads: &ObjectReadProbe,
    ) -> Result<Arc<BifrostCatalog>, WyrdTestServerError> {
        let catalog = catalog_over(fixture, storage, postgres).await?;
        if let Some(held) = &self.held {
            held.catalog.get_or_init(|| Arc::clone(&catalog));
            reads.arm_stall_on(held.on.clone(), Arc::clone(&held.stall));
        }
        Ok(catalog)
    }
}

/// One object read a starting server is held at.
pub struct HeldBootRead {
    /// What the held read's location contains.
    on: Vec<String>,
    /// Where the read waits. The read holds a clone while it waits.
    stall: Arc<ReadStall>,
    /// The starting server's catalog, which is not reachable otherwise until
    /// the server is ready.
    catalog: OnceLock<Arc<BifrostCatalog>>,
}

impl HeldBootRead {
    /// Holds the first read whose location contains every one of `on`.
    #[must_use]
    pub fn on(on: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            on: on.iter().map(|&part| part.to_owned()).collect(),
            stall: Arc::default(),
            catalog: OnceLock::new(),
        })
    }

    /// Waits until the read is held and returns its server's catalog.
    ///
    /// # Panics
    /// Panics when a read is held by a server that has no catalog, which the
    /// arming order rules out.
    pub async fn reached(&self) -> Arc<BifrostCatalog> {
        self.stall.wait_until_reached().await;
        Arc::clone(self.catalog.get().expect("the catalog precedes its reads"))
    }

    /// Lets the held read continue.
    pub fn release(&self) {
        self.stall.release();
    }

    /// Reports whether some task still owns the read, waiting for it or in it.
    #[must_use]
    pub fn is_held(&self) -> bool {
        Arc::strong_count(&self.stall) > 1
    }
}

impl WyrdTestServerBuilder {
    /// Prime Oracle's metadata caches at startup under `limits`.
    ///
    /// A test server is unprimed unless it asks: whether an unoptimized boot
    /// fits the production startup target depends on the host, and a journey
    /// about cold reads must stay cold.
    #[must_use]
    pub fn with_boot_priming_for_test(mut self, limits: BootPrimingLimits) -> Self {
        self.boot_priming.limits = Some(limits);
        self
    }

    /// Hold this server's startup at `held`.
    #[must_use]
    pub fn with_held_boot_read_for_test(mut self, held: &Arc<HeldBootRead>) -> Self {
        self.boot_priming.held = Some(Arc::clone(held));
        self
    }
}

impl WyrdTestServer {
    /// Returns what boot priming did before this server became ready, or
    /// `None` when it serves no Oracle.
    #[must_use]
    pub const fn boot_priming(&self) -> Option<&BootPrimingReport> {
        self.inner.boot_priming.as_ref()
    }
}

/// Constructs the sole Redux catalog over the fixture's Vala tenant connection owner.
///
/// The returned catalog shares the fixture's migrated Postgres lifetime and the
/// caller-provided storage backend, matching the server's production ownership shape.
///
/// # Errors
///
/// Returns [`WyrdTestServerError::Start`] when the Redux catalog cannot connect
/// to its SQL catalog or construct its storage-backed Iceberg catalog.
pub(crate) async fn test_catalog(
    fixture: &PgFixture,
    storage: Arc<BifrostStorage>,
) -> Result<Arc<BifrostCatalog>, WyrdTestServerError> {
    catalog_over(fixture, storage, fixture.vala_postgres()).await
}

/// As [`test_catalog`], over the server's own `postgres`, which a journey may
/// have routed through a proxy.
///
/// # Errors
/// Same conditions as [`test_catalog`].
async fn catalog_over(
    fixture: &PgFixture,
    storage: Arc<BifrostStorage>,
    postgres: &ValaPostgres,
) -> Result<Arc<BifrostCatalog>, WyrdTestServerError> {
    let dsn = fixture.catalog_dsn();
    BifrostCatalog::new(dsn.expose_secret(), storage, postgres.clone())
        .await
        .map(Arc::new)
        .map_err(|error| WyrdTestServerError::Start(error.to_string()))
}
