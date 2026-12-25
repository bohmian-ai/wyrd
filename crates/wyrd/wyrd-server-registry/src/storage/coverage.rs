//! This server's standing proof that its storage record is complete.
//!
//! [`StorageProducer`] registers one server incarnation in PostgreSQL before
//! it changes any managed object, then reports in the background how far its
//! record of confirmed effects is durable. The hourly reducer charges storage
//! time only for hours every registered producer covers, so a server that
//! stops without closing leaves a gap rather than a wrong amount. Nothing
//! here runs on a caller's path.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_server_foundation::ServerPostgres;
use wyrd_spec::DataTenantId;
use wyrd_sql::error::SqlError;
use wyrd_sql::queries::storage::admin::coverage;
use wyrd_storage::StorageHandle;

/// Cadence of the background coverage report.
const INTERVAL: Duration = Duration::from_secs(15);

/// Largest difference from PostgreSQL's clock under which this server's
/// effect times are comparable with other servers'.
pub(crate) const CLOCK_BOUND: Duration = Duration::from_secs(2);

/// How far coverage trails this server's clock: more than two servers, each
/// within [`CLOCK_BOUND`], can differ by.
const MARGIN: TimeDelta = TimeDelta::seconds(5);

/// The registration a [`StorageProducer`] reports under.
#[derive(Debug, Clone, Copy)]
struct Incarnation {
    /// The registered producer.
    id: Uuid,
    /// The last watermark PostgreSQL recorded for it.
    covered_through: DateTime<Utc>,
}

/// One server's registration as a writer of managed objects.
pub struct StorageProducer {
    /// The storage whose recorder this producer reports for.
    storage: Arc<StorageHandle>,
    /// Holds the operator pool the registration is written through.
    postgres: Arc<ServerPostgres>,
    /// The current registration; `None` before [`Self::register`] and after
    /// [`Self::close`]. Held only to copy or replace it, never while
    /// PostgreSQL is awaited.
    current: Mutex<Option<Incarnation>>,
}

impl StorageProducer {
    /// An unregistered producer for `storage`.
    #[must_use]
    pub fn new(storage: Arc<StorageHandle>, postgres: Arc<ServerPostgres>) -> Self {
        Self {
            storage,
            postgres,
            current: Mutex::new(None),
        }
    }

    /// The current registration, whatever a panicking holder left: each write
    /// replaces it whole.
    fn current(&self) -> MutexGuard<'_, Option<Incarnation>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores `next` in place of the registration `seen`, and returns whether
    /// that was still the current one.
    fn supersede(&self, seen: Uuid, next: Incarnation) -> bool {
        let mut current = self.current();
        let held = current.as_ref().is_some_and(|held| held.id == seen);
        if held {
            *current = Some(next);
        }
        held
    }

    /// Registers this server before it changes any managed object. A server
    /// without an operator pool has nowhere to register and stays unproven.
    ///
    /// # Errors
    /// Returns [`SqlError`] when PostgreSQL rejects the registration.
    pub async fn register(&self) -> Result<(), SqlError> {
        let Some(operator) = self.postgres.operator_pool() else {
            return Ok(());
        };
        let id = Uuid::now_v7();
        let covered_through = Utc::now();
        coverage::register_storage_producer(&operator, id).await?;
        *self.current() = Some(Incarnation {
            id,
            covered_through,
        });
        Ok(())
    }

    /// Reports how far this server's record is durable, with the tenants it
    /// cannot prove, and returns whether nothing is outstanding.
    ///
    /// A producer another server declared lost registers again as a new
    /// incarnation and ends every tenant's coverage where the lost one last
    /// proved it, since its writes since then were charged to no one. Reports
    /// that overlap keep one registration and remove any other.
    ///
    /// # Errors
    /// Returns [`SqlError`] when PostgreSQL rejects the report; the gaps are
    /// kept for the next one.
    pub async fn report(&self) -> Result<bool, SqlError> {
        let current = *self.current();
        let (Some(incarnation), Some(operator)) = (current, self.postgres.operator_pool()) else {
            return Ok(false);
        };
        let recorder = self.storage.recorder();
        let proven = recorder.coverage();
        let gaps: Vec<_> = proven
            .gaps
            .iter()
            .map(|(tenant, at): &(DataTenantId, _)| (tenant.as_uuid(), *at))
            .collect();
        let covered = coverage::advance_storage_producer(
            &operator,
            incarnation.id,
            proven.through - MARGIN,
            Utc::now(),
            CLOCK_BOUND,
            &gaps,
        )
        .await?;
        if let Some(covered_through) = covered {
            self.supersede(
                incarnation.id,
                Incarnation {
                    covered_through,
                    ..incarnation
                },
            );
        } else {
            tracing::warn!("this storage producer was declared lost; registering again");
            let next = Incarnation {
                id: Uuid::now_v7(),
                covered_through: Utc::now(),
            };
            coverage::replace_storage_producer(&operator, next.id, incarnation.covered_through)
                .await?;
            if !self.supersede(incarnation.id, next) {
                coverage::close_storage_producer(&operator, next.id).await?;
                return Ok(false);
            }
        }
        recorder.gaps_reported(&proven.gaps);
        Ok(proven.idle)
    }

    /// Runs [`Self::report`] every [`INTERVAL`] until `shutdown`.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken) {
        let mut ticks = tokio::time::interval(INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let reports = async {
            loop {
                ticks.tick().await;
                if let Err(error) = self.report().await {
                    tracing::warn!(%error, "storage coverage could not be reported");
                }
            }
        };
        shutdown.run_until_cancelled(reports).await;
    }

    /// Ends this registration once this server stopped changing objects and
    /// wrote its outbox, so its absence is no gap.
    ///
    /// An effect still unproven keeps the registration, which then expires
    /// as a lost producer's does.
    ///
    /// # Errors
    /// Returns [`SqlError`] when PostgreSQL rejects the final report or the
    /// removal.
    pub async fn close(&self) -> Result<(), SqlError> {
        if !self.report().await? {
            return Ok(());
        }
        let closing = self.current().take();
        if let (Some(incarnation), Some(operator)) = (closing, self.postgres.operator_pool()) {
            coverage::close_storage_producer(&operator, incarnation.id).await?;
        }
        Ok(())
    }
}
