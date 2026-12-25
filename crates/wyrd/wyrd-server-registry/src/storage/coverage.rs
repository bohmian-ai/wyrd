//! This server's standing proof that its storage record is complete.
//!
//! [`StorageProducer`] registers one server incarnation in PostgreSQL before
//! it changes any managed object, then reports in the background how far its
//! record of confirmed effects is durable. The hourly reducer charges storage
//! time only for hours every registered producer covers, so a server that
//! stops without closing leaves a gap rather than a wrong amount. Nothing
//! here runs on a caller's path.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::Mutex;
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
#[derive(Debug)]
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
    /// [`Self::close`].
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
        *self.current.lock().await = Some(Incarnation {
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
    /// proved it, since its writes since then were charged to no one.
    ///
    /// # Errors
    /// Returns [`SqlError`] when PostgreSQL rejects the report; the gaps are
    /// kept for the next one.
    pub async fn report(&self) -> Result<bool, SqlError> {
        self.storage.check_unknown_effects().await;
        let mut current = self.current.lock().await;
        let (Some(incarnation), Some(operator)) = (current.as_mut(), self.postgres.operator_pool())
        else {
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
        if let Some(covered) = covered {
            incarnation.covered_through = covered;
        } else {
            tracing::warn!("this storage producer was declared lost; registering again");
            let id = Uuid::now_v7();
            coverage::replace_storage_producer(&operator, id, incarnation.covered_through).await?;
            *incarnation = Incarnation {
                id,
                covered_through: Utc::now(),
            };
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
        if let (Some(incarnation), Some(operator)) = (
            self.current.lock().await.take(),
            self.postgres.operator_pool(),
        ) {
            coverage::close_storage_producer(&operator, incarnation.id).await?;
        }
        Ok(())
    }
}
