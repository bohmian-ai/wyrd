//! The background usage projector.
//!
//! Every [`INTERVAL`] it asks [`UsageCustody`] which tenants have pending
//! contributions or a lapsed delivery, oldest first, and for each claims at
//! most [`DELIVERIES_PER_TENANT`] bounded deliveries. Each delivery's id,
//! rows, and membership are committed before it is sent; it is staged on a
//! reserved Scribe outbox slot as one frame under that id, and only Scribe's
//! acknowledgement resolves it. A delivery that is refused, dropped, or not
//! acknowledged in time stays persisted and is resent, identical, once its
//! lease lapses, so a lost acknowledgement or a takeover never counts twice
//! and never loses a summary. A tenant whose send fails yields its turn, so
//! its retries never hold another tenant's progress. Nothing here runs on, or
//! waits for, the append path.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::TimestampMicrosecondArray;
use arrow::array::{ArrayRef, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::Schema;
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use vala_bifrost_redux::tables::{DomainTable as _, UsageHourlyTable};
use vala_sql::OperatorPool;
use vala_sql::queries::usage::{DeliveryBounds, UsageCustody, UsageDelivery};

use crate::scribe_outbox::ScribeWrite;
use crate::state::AppState;

/// Target delay between a summary's publication and its delivery.
const INTERVAL: Duration = Duration::from_secs(60);

/// Most tenants one tick serves.
const TENANTS_PER_TICK: i64 = 256;

/// Most deliveries one tenant drains per tick when its backlog is large.
const DELIVERIES_PER_TENANT: usize = 8;

/// Longest one delivery waits for an outbox slot and then its
/// acknowledgement; well inside [`BOUNDS`]'s lease, so a sender gives up
/// before another projector may take its delivery over.
const SEND_BUDGET: Duration = Duration::from_secs(30);

/// The delivery bounds: 4,096 aggregate rows, 1 MiB of encoded body, and a
/// two-minute lease.
const BOUNDS: DeliveryBounds = DeliveryBounds {
    max_rows: 4_096,
    max_bytes: 1 << 20,
    lease: Duration::from_secs(120),
};

/// The background projector of one server process.
pub struct UsageProjector {
    /// Server state providing the Scribe outbox.
    state: AppState,
    /// The durable custody it drains.
    custody: UsageCustody,
}

impl UsageProjector {
    /// The projector of `state`, claiming through `operator`.
    #[must_use]
    pub const fn new(state: AppState, operator: OperatorPool) -> Self {
        Self {
            state,
            custody: UsageCustody::new(operator),
        }
    }

    /// Run [`Self::tick`] every [`INTERVAL`] until `shutdown`.
    pub(crate) async fn run(self, shutdown: CancellationToken) {
        let mut ticks = tokio::time::interval(INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = ticks.tick() => {}
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = self.tick() => {}
            }
        }
    }

    /// One pass: claim, send, and resolve the due tenants' deliveries,
    /// returning how many were acknowledged and resolved.
    ///
    /// Every failure is logged and leaves its delivery persisted for a
    /// later pass; a failing tenant yields its turn to the next.
    pub async fn tick(&self) -> usize {
        let tenants = match self.custody.due_tenants(TENANTS_PER_TICK).await {
            Ok(tenants) => tenants,
            Err(error) => {
                tracing::warn!(%error, "usage projection could not list due tenants");
                return 0;
            }
        };
        let mut resolved = 0;
        for tenant in tenants {
            for _ in 0..DELIVERIES_PER_TENANT {
                let delivery = match self.custody.claim(tenant, BOUNDS).await {
                    Ok(Some(delivery)) => delivery,
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%tenant, %error, "a usage delivery could not be claimed");
                        break;
                    }
                };
                let delivery_id = delivery.delivery_id;
                if !self.deliver(delivery).await {
                    break;
                }
                if let Err(error) = self.custody.complete(tenant, delivery_id).await {
                    // The acknowledged rows are recorded; a later takeover
                    // resends them under the same id and Scribe absorbs it.
                    tracing::warn!(%tenant, %delivery_id, %error, "a usage delivery could not be resolved");
                    break;
                }
                resolved += 1;
            }
        }
        resolved
    }

    /// Send persisted `delivery` as one frame keyed by its id and report
    /// whether Scribe acknowledged it within [`SEND_BUDGET`].
    ///
    /// Sending the same persisted delivery again, after a lost
    /// acknowledgement or by another projector, records its rows once.
    pub async fn deliver(&self, delivery: UsageDelivery) -> bool {
        let (tenant, delivery_id) = (delivery.tenant, delivery.delivery_id);
        let rows = match rows(&delivery) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::error!(%tenant, %delivery_id, %error, "a usage delivery does not project");
                return false;
            }
        };
        let deadline = Instant::now() + SEND_BUDGET;
        let outbox = self.state.bifrost.scribe_outbox();
        let slot = match outbox.reserve_until(1, deadline.into_std()).await {
            Ok(slot) => slot,
            Err(full) => {
                tracing::warn!(%tenant, %delivery_id, admitted = full.admitted, limit = full.limit,
                    "a usage delivery got no outbox slot");
                return false;
            }
        };
        let (sender, acked) = oneshot::channel();
        slot.stage(
            tenant,
            ScribeWrite::UsageDelivery {
                delivery: delivery_id,
                rows,
                acked: Mutex::new(Some(sender)),
            },
        );
        match tokio::time::timeout_at(deadline, acked).await {
            Ok(Ok(())) => true,
            outcome => {
                tracing::warn!(%tenant, %delivery_id, timed_out = outcome.is_err(),
                    "a usage delivery was not acknowledged");
                false
            }
        }
    }
}

/// `delivery`'s rows as `bifrost.system.usage_hourly`'s authored columns.
///
/// # Errors
/// Returns the Arrow error when the rows do not fit the table's schema, such
/// as a sum beyond `i64`.
fn rows(delivery: &UsageDelivery) -> Result<RecordBatch, arrow::error::ArrowError> {
    let overflow = || arrow::error::ArrowError::ComputeError("usage sum exceeds i64".to_owned());
    let count = |pick: fn(&vala_sql::queries::usage::UsageDeliveryRow) -> u64| {
        delivery
            .rows
            .iter()
            .map(|row| i64::try_from(pick(row)).map_err(|_| overflow()))
            .collect::<Result<Int64Array, _>>()
    };
    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            delivery
                .rows
                .iter()
                .map(|_| delivery.delivery_id.to_string()),
        )),
        Arc::new(Int32Array::from_iter_values(
            delivery.rows.iter().map(|row| i32::from(row.meter_version)),
        )),
        Arc::new(
            TimestampMicrosecondArray::from_iter_values(
                delivery.rows.iter().map(|row| row.hour_start_micros),
            )
            .with_timezone(wyrd_spec::vala::api::UTC_TIME_ZONE),
        ),
        Arc::new(StringArray::from_iter_values(
            delivery.rows.iter().map(|row| row.source.as_str()),
        )),
        Arc::new(count(|row| row.bytes)?),
        Arc::new(count(|row| row.rows)?),
        Arc::new(count(|row| row.objects)?),
    ];
    RecordBatch::try_new(
        Arc::new(Schema::new(UsageHourlyTable::arrow_fields())),
        columns,
    )
}

#[cfg(test)]
mod tests {
    use arrow::array::AsArray as _;
    use arrow::datatypes::Int64Type;
    use vala_sql::queries::usage::UsageDeliveryRow;
    use wyrd_spec::DataTenantId;

    use super::*;

    /// A delivery projects to one table row per aggregate key under its own
    /// id, and a sum beyond the column's range is refused, never wrapped.
    ///
    /// # Panics
    /// Panics when the projected rows differ from the delivery.
    #[test]
    fn a_delivery_projects_one_row_per_key() {
        let row = |source: &str, bytes| UsageDeliveryRow {
            hour_start_micros: 1_764_000_000_000_000,
            source: source.to_owned(),
            meter_version: 1,
            bytes,
            rows: 2,
            objects: 0,
        };
        let mut delivery = UsageDelivery {
            tenant: DataTenantId::new_v7(),
            delivery_id: uuid::Uuid::now_v7(),
            rows: vec![row("traces", 40), row("logs", 9)],
        };
        let batch = rows(&delivery).expect("delivery projects");
        assert_eq!(batch.num_rows(), 2);
        assert!(
            batch
                .column(0)
                .as_string::<i32>()
                .iter()
                .all(|id| id == Some(delivery.delivery_id.to_string().as_str()))
        );
        assert_eq!(
            batch
                .column(4)
                .as_primitive::<Int64Type>()
                .values()
                .to_vec(),
            vec![40, 9]
        );
        delivery.rows.push(row("metrics", u64::MAX));
        assert!(rows(&delivery).is_err());
    }
}
