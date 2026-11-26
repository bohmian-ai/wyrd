//! The background price catalog owner.
//!
//! [`GatewayPriceCatalogs`] fetches the genai-prices catalog on a fixed
//! interval, validates it, stores each content revision on the operator pool,
//! and activates it for analytics on this replica. A failed refresh keeps the
//! last-good revision and records why; a replica that cannot reach the
//! catalog adopts the latest revision another replica stored. Requests never
//! fetch prices: admission reads the active revision from memory, and a
//! tenant's pinned enforcement revision is loaded with its snapshot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use wyrd_gateway::{PRICE_CATALOG_SOURCE, PriceCatalog};
use wyrd_runtime::Flights;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{GatewayCatalogState, GatewayPriceCatalogStatus};
use wyrd_sql::WyrdPostgres;
use wyrd_sql::queries::platform::gateway_prices::{
    GatewayPriceCatalogRow, gateway_price_catalog, latest_gateway_price_catalog,
    put_gateway_price_catalog,
};

use super::service::unavailable;
use crate::config::GatewayPriceCatalogConfig;

/// Postgres channel a stored revision or freshness change notifies on.
pub(crate) const CATALOG_CHANNEL: &str = "wyrd_gateway_catalog";

/// Largest catalog document accepted, matching the storage bound.
const DOCUMENT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Longest one catalog fetch may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Replica-local catalog state.
#[derive(Default)]
struct Catalogs {
    /// Revision in force for analytics.
    active: Option<Arc<PriceCatalog>>,
    /// When the active revision was last fetched by any replica.
    fetched_at: Option<DateTime<Utc>>,
    /// When this replica last attempted a refresh.
    last_attempt_at: Option<DateTime<Utc>>,
    /// Closed reason the last attempt failed.
    last_error: Option<&'static str>,
    /// Revisions parsed for pinned enforcement, alive while a snapshot holds
    /// them.
    pinned: HashMap<String, Weak<PriceCatalog>>,
}

/// One server's price catalog revisions; see the module docs.
pub struct GatewayPriceCatalogs {
    /// Source URL and refresh interval.
    config: GatewayPriceCatalogConfig,
    /// Client the background refresh fetches with.
    client: reqwest::Client,
    /// Active revision, refresh status, and pinned revisions.
    state: Mutex<Catalogs>,
    /// The pinned revision read in flight for each revision, shared by every
    /// tenant that misses it.
    reads: Flights<String, Result<Option<Arc<PriceCatalog>>, WyrdError>>,
    /// Wakes [`Self::run`] to adopt the latest stored revision; changes
    /// that arrive while an adoption runs coalesce into one more.
    changes: tokio::sync::Notify,
}

impl GatewayPriceCatalogs {
    /// An owner that refreshes from `config`, with no revision loaded.
    #[must_use]
    pub fn new(config: GatewayPriceCatalogConfig) -> Self {
        Self {
            config,
            client: reqwest::Client::default(),
            state: Mutex::default(),
            reads: Flights::default(),
            changes: tokio::sync::Notify::new(),
        }
    }

    /// Locks the replica state; a poisoned lock still holds consistent data
    /// because every update is a plain assignment.
    fn state(&self) -> std::sync::MutexGuard<'_, Catalogs> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The revision in force for analytics, if one is loaded.
    #[must_use]
    pub fn active(&self) -> Option<Arc<PriceCatalog>> {
        self.state().active.clone()
    }

    /// Source, revision, age, and last refresh attempt of the catalog.
    #[must_use]
    pub fn status(&self) -> GatewayPriceCatalogStatus {
        let state = self.state();
        let interval = self.config.refresh_interval_seconds.get();
        let stale_after = chrono::TimeDelta::seconds(
            i64::try_from(interval.saturating_mul(2)).unwrap_or(i64::MAX),
        );
        GatewayPriceCatalogStatus {
            source: PRICE_CATALOG_SOURCE.to_owned(),
            state: match (&state.active, state.fetched_at) {
                (Some(_), Some(at)) if Utc::now() - at <= stale_after => {
                    GatewayCatalogState::Current
                }
                (Some(_), _) => GatewayCatalogState::Stale,
                (None, _) => GatewayCatalogState::Unavailable,
            },
            revision: state
                .active
                .as_ref()
                .map(|catalog| catalog.revision().to_owned()),
            fetched_at: state.fetched_at,
            last_attempt_at: state.last_attempt_at,
            last_error: state.last_error.map(str::to_owned),
            refresh_interval_seconds: interval,
        }
    }

    /// The revision a monetary policy pinned, from memory when a snapshot or
    /// analytics already holds it, otherwise read from storage and parsed by
    /// one read that every tenant missing the same revision meanwhile shares.
    /// `None` when no replica stored that revision.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the operator pool is not configured
    /// or storage fails, and `Internal` when a stored revision no longer
    /// parses; either is shared only with the calls waiting on that read.
    pub(crate) async fn pinned(
        &self,
        postgres: &WyrdPostgres,
        revision: &str,
    ) -> Result<Option<Arc<PriceCatalog>>, WyrdError> {
        if let Some(held) = self.held(revision) {
            return Ok(Some(held));
        }
        self.reads
            .share(revision.to_owned(), async {
                if let Some(held) = self.held(revision) {
                    return Ok(Some(held));
                }
                let pool = postgres.operator_pool().ok_or_else(|| {
                    unavailable("no operator pool stores price catalog revisions")
                })?;
                let Some(row) = gateway_price_catalog(&pool, revision)
                    .await
                    .map_err(unavailable)?
                else {
                    return Ok(None);
                };
                let catalog = Arc::new(
                    PriceCatalog::parse(&row.document, &row.revision, row.fetched_at)
                        .map_err(super::service::internal)?,
                );
                let mut state = self.state();
                state.pinned.retain(|_, held| held.strong_count() > 0);
                state
                    .pinned
                    .insert(revision.to_owned(), Arc::downgrade(&catalog));
                Ok(Some(catalog))
            })
            .await
    }

    /// `revision` when this replica holds it, active or pinned.
    fn held(&self, revision: &str) -> Option<Arc<PriceCatalog>> {
        let state = self.state();
        state
            .active
            .as_ref()
            .filter(|active| active.revision() == revision)
            .map(Arc::clone)
            .or_else(|| state.pinned.get(revision).and_then(Weak::upgrade))
    }

    /// Queues adoption of the latest stored revision after a committed
    /// catalog change on [`CATALOG_CHANNEL`], or a listener (re)connect that
    /// may have missed one. The payload is a hint, never trusted as the
    /// revision to adopt.
    pub(crate) fn changed(&self) {
        self.changes.notify_one();
    }

    /// Refreshes on the configured interval until `shutdown`, first adopting
    /// the latest revision any replica stored, and adopts again whenever
    /// [`Self::changed`] queues it.
    pub(crate) async fn run(&self, postgres: &WyrdPostgres, shutdown: CancellationToken) {
        self.adopt_latest(postgres).await;
        let mut ticks = tokio::time::interval(Duration::from_secs(
            self.config.refresh_interval_seconds.get(),
        ));
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = ticks.tick() => self.refresh(postgres).await,
                () = self.changes.notified() => self.adopt_latest(postgres).await,
            }
        }
    }

    /// Fetches, validates, stores, and activates one catalog revision. A
    /// failure keeps the last-good revision, records its closed reason, and
    /// adopts a newer revision another replica stored.
    pub(crate) async fn refresh(&self, postgres: &WyrdPostgres) {
        self.state().last_attempt_at = Some(Utc::now());
        match self.fetch(postgres).await {
            Ok((catalog, fetched_at)) => {
                let mut state = self.state();
                state.active = Some(catalog);
                state.fetched_at = Some(fetched_at);
                state.last_error = None;
            }
            Err(reason) => {
                tracing::warn!(reason, "gateway price catalog refresh failed");
                self.state().last_error = Some(reason);
                self.adopt_latest(postgres).await;
            }
        }
    }

    /// One fetch, validated and stored, with its stored fetch time.
    ///
    /// # Errors
    /// Returns the closed reason the revision is not usable: `fetch`,
    /// `status`, `too_large`, `invalid`, or `storage`.
    async fn fetch(
        &self,
        postgres: &WyrdPostgres,
    ) -> Result<(Arc<PriceCatalog>, DateTime<Utc>), &'static str> {
        let mut response = self
            .client
            .get(self.config.url.clone())
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
            .map_err(|_| "fetch")?;
        if !response.status().is_success() {
            return Err("status");
        }
        let mut document = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "fetch")? {
            if document.len() + chunk.len() > DOCUMENT_MAX_BYTES {
                return Err("too_large");
            }
            document.extend_from_slice(&chunk);
        }
        let revision = hex::encode(Sha256::digest(&document));
        let parsed =
            PriceCatalog::parse(&document, &revision, Utc::now()).map_err(|_| "invalid")?;
        let fetched_at = match postgres.operator_pool() {
            Some(pool) => {
                put_gateway_price_catalog(&pool, &revision, PRICE_CATALOG_SOURCE, &document)
                    .await
                    .map_err(|_| "storage")?
            }
            None => Utc::now(),
        };
        let keep = self.active().filter(|active| active.revision() == revision);
        Ok((keep.unwrap_or_else(|| Arc::new(parsed)), fetched_at))
    }

    /// Activates the latest stored revision when it is newer than the one in
    /// force; storage that cannot be read leaves the state unchanged.
    async fn adopt_latest(&self, postgres: &WyrdPostgres) {
        let Some(pool) = postgres.operator_pool() else {
            return;
        };
        let Ok(Some(GatewayPriceCatalogRow {
            revision,
            document,
            fetched_at,
            ..
        })) = latest_gateway_price_catalog(&pool).await
        else {
            return;
        };
        if self
            .state()
            .fetched_at
            .is_some_and(|current| current >= fetched_at)
        {
            return;
        }
        match PriceCatalog::parse(&document, &revision, fetched_at) {
            Ok(catalog) => {
                let mut state = self.state();
                state.active = Some(Arc::new(catalog));
                state.fetched_at = Some(fetched_at);
            }
            Err(error) => {
                tracing::warn!(error = %error, "stored gateway price catalog no longer parses");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const DOCUMENT: &str = r#"[{"id":"openai","name":"OpenAI","api_pattern":"x","models":[
        {"id":"gpt-4o","match":{"equals":"gpt-4o"},"prices":{"input_mtok":5,"output_mtok":15}}]}]"#;

    /// Postgres that is never contacted: without an operator pool, refresh
    /// skips storage and adoption.
    fn offline_postgres() -> WyrdPostgres {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        WyrdPostgres::from_pools(pool, None)
    }

    fn catalogs(server: &MockServer) -> GatewayPriceCatalogs {
        GatewayPriceCatalogs::new(GatewayPriceCatalogConfig {
            url: format!("{}/prices.json", server.uri())
                .parse()
                .expect("url"),
            refresh_interval_seconds: std::num::NonZeroU64::new(60).expect("non-zero"),
        })
    }

    /// A validated fetch activates its content revision; a failed or invalid
    /// refresh keeps the last-good revision and records the closed reason;
    /// a revision older than two intervals reads stale.
    #[tokio::test]
    async fn refresh_failure_keeps_the_last_good_revision() {
        let server = MockServer::start().await;
        let postgres = offline_postgres();
        let catalogs = catalogs(&server);
        assert_eq!(catalogs.status().state, GatewayCatalogState::Unavailable);

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(DOCUMENT))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        catalogs.refresh(&postgres).await;
        let status = catalogs.status();
        let revision = hex::encode(Sha256::digest(DOCUMENT.as_bytes()));
        assert_eq!(status.state, GatewayCatalogState::Current);
        assert_eq!(status.revision.as_deref(), Some(revision.as_str()));
        assert_eq!(status.last_error, None);

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        catalogs.refresh(&postgres).await;
        let status = catalogs.status();
        assert_eq!(status.revision.as_deref(), Some(revision.as_str()));
        assert_eq!(status.last_error.as_deref(), Some("status"));

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        catalogs.refresh(&postgres).await;
        assert_eq!(
            catalogs.active().map(|active| active.revision().to_owned()),
            Some(revision)
        );
        assert_eq!(catalogs.status().last_error.as_deref(), Some("invalid"));

        catalogs.state().fetched_at = Some(Utc::now() - chrono::TimeDelta::seconds(121));
        assert_eq!(catalogs.status().state, GatewayCatalogState::Stale);
    }
}

#[cfg(test)]
mod pg_tests {
    use std::sync::Arc;

    use tracing::Instrument as _;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_testing::StatementCapture;

    use super::*;

    /// Statements run inside a `gateway_cache` span.
    fn capture() -> &'static StatementCapture {
        StatementCapture::installed(&["gateway_cache"])
    }

    /// An owner whose source is never reachable, so only stored revisions
    /// reach it.
    fn offline() -> Arc<GatewayPriceCatalogs> {
        Arc::new(GatewayPriceCatalogs::new(GatewayPriceCatalogConfig {
            url: "http://127.0.0.1:1/prices.json".parse().expect("url"),
            refresh_interval_seconds: std::num::NonZeroU64::new(3_600).expect("non-zero"),
        }))
    }

    /// Stores a catalog document whose one model is named `model`, returning
    /// its revision.
    async fn store(fixture: &PgFixture, model: &str) -> String {
        let document = format!(
            r#"[{{"id":"openai","name":"OpenAI","api_pattern":"x","models":[
            {{"id":"{model}","match":{{"equals":"{model}"}},"prices":{{"input_mtok":5}}}}]}}]"#
        );
        let revision = hex::encode(Sha256::digest(document.as_bytes()));
        put_gateway_price_catalog(
            fixture.operator_pool(),
            &revision,
            PRICE_CATALOG_SOURCE,
            document.as_bytes(),
        )
        .await
        .expect("revision stores");
        revision
    }

    /// Tenants that miss the same pinned revision at once share one read,
    /// and a later pin of the held revision reads nothing.
    ///
    /// # Panics
    /// Panics when the fixture fails, the misses read more than once or
    /// return different revisions, or a held pin reads.
    #[tokio::test]
    async fn gateway_cache_catalog_revision_single_flight() {
        let capture = capture();
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let revision = store(&fixture, "gpt-pinned").await;
        let catalogs = offline();
        capture.take();

        let misses = (0..4).map(|_| catalogs.pinned(&postgres, &revision));
        let pinned = futures_util::future::join_all(misses)
            .instrument(tracing::info_span!("gateway_cache_pin"))
            .await;
        let pinned: Vec<_> = pinned
            .into_iter()
            .map(|pin| pin.expect("reads").expect("stored"))
            .collect();
        assert!(
            pinned.iter().all(|pin| Arc::ptr_eq(pin, &pinned[0])),
            "one shared revision"
        );
        let reads = capture.take_touching(&["gateway_price_catalogs"]);
        assert_eq!(reads.len(), 1, "four misses read once: {reads:?}");

        let hit = catalogs
            .pinned(&postgres, &revision)
            .instrument(tracing::info_span!("gateway_cache_pin"))
            .await
            .expect("reads")
            .expect("stored");
        assert!(Arc::ptr_eq(&hit, &pinned[0]));
        assert_eq!(capture.take(), Vec::new(), "a held pin issues no SQL");
    }

    /// A revision another replica stores, and a refreshed fetch time of an
    /// older one, become the active revision once the write commits,
    /// without waiting for this replica's refresh interval or fetching the
    /// source.
    ///
    /// # Panics
    /// Panics when the fixture fails or a committed change is not adopted.
    #[tokio::test]
    async fn gateway_cache_catalog_notifications() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let postgres = fixture.wyrd_postgres().clone();
        let first = store(&fixture, "gpt-first").await;
        let catalogs = offline();
        let shutdown = CancellationToken::new();
        let listener = postgres.listener(CATALOG_CHANNEL);
        let live = Arc::new(tokio::sync::Notify::new());
        let watch = listener.watch(
            shutdown.clone(),
            |up| {
                if up {
                    catalogs.changed();
                    live.notify_one();
                }
            },
            |_| catalogs.changed(),
        );
        let active = || catalogs.active().map(|active| active.revision().to_owned());
        let adopted = |revision: String| async move {
            while active().as_deref() != Some(revision.as_str()) {
                tokio::task::yield_now().await;
            }
        };
        let run = async {
            live.notified().await;
            adopted(first.clone()).await;
            let second = store(&fixture, "gpt-second").await;
            adopted(second).await;
            store(&fixture, "gpt-first").await;
            adopted(first.clone()).await;
        };
        tokio::select! {
            () = watch => panic!("the listener stopped"),
            () = catalogs.run(&postgres, shutdown.clone()) => panic!("the refresh stopped"),
            result = tokio::time::timeout(std::time::Duration::from_secs(30), run) => {
                result.expect("every committed change is adopted");
            }
        }
        shutdown.cancel();
    }
}
