//! Direct Scribe emitter for `bifrost.system.usage_hourly`.
//!
//! When Scribe publishes a claim, [`ScribeUsageEmitter`] sends its combined
//! [`UsageSummary`] as one fenced [`ScribeWrite::UsageDelivery`] batch under
//! the claim's deterministic delivery id and awaits Scribe's group-commit
//! acknowledgement before Scribe retires `StagedHotSourceRecordV1`. No
//! PostgreSQL usage queue or projector loop exists.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use arrow::array::TimestampMicrosecondArray;
use arrow::array::{ArrayRef, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::Schema;
use bifrost_oracle::tables::{DomainTable as _, UsageHourlyTable};
use bifrost_oracle::usage::{UsageEmitter, UsageSummary};
use tokio::sync::oneshot;
use tokio::time::Instant;
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use crate::scribe_outbox::{ScribeOutbox, ScribeWrite};

/// Longest one direct usage emission waits for an outbox slot and Scribe's
/// group-commit acknowledgement before returning a retryable error to Scribe.
const SEND_BUDGET: Duration = Duration::from_secs(30);

/// Emits published Scribe [`UsageSummary`] batches directly to
/// `bifrost.system.usage_hourly` through the process [`ScribeOutbox`].
///
/// Holds a [`Weak`] reference to the outbox so the `Scribe -> ScribeUsageEmitter
/// -> ScribeOutbox -> ScribeSink -> Scribe` chain cannot form a reference cycle
/// that keeps [`BifrostStorage`] alive across shutdown.
pub struct ScribeUsageEmitter {
    /// Process Scribe outbox used to submit fenced `UsageDelivery` batches.
    outbox: Weak<ScribeOutbox>,
}

impl ScribeUsageEmitter {
    /// Creates an emitter backed by `outbox`.
    #[must_use]
    pub fn new(outbox: Arc<ScribeOutbox>) -> Self {
        Self {
            outbox: Arc::downgrade(&outbox),
        }
    }
}

#[async_trait::async_trait]
impl UsageEmitter for ScribeUsageEmitter {
    async fn emit(
        &self,
        tenant: DataTenantId,
        delivery_id: Uuid,
        summary: &UsageSummary,
    ) -> Result<(), String> {
        let Some(outbox) = self.outbox.upgrade() else {
            return Err("usage outbox closed".to_owned());
        };
        let batch = rows(delivery_id, summary).map_err(|error| error.to_string())?;
        let deadline = Instant::now() + SEND_BUDGET;
        let slot = outbox
            .reserve_until(1, deadline.into_std())
            .await
            .map_err(|full| {
                format!(
                    "usage outbox full ({}/{} {})",
                    full.admitted, full.limit, full.unit
                )
            })?;
        let (sender, acked) = oneshot::channel();
        slot.stage(
            tenant,
            ScribeWrite::UsageDelivery {
                delivery: delivery_id,
                rows: batch,
                acked: Mutex::new(Some(sender)),
            },
        );
        match tokio::time::timeout_at(deadline, acked).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("usage delivery acknowledgement channel dropped".to_owned()),
            Err(_) => Err("usage delivery timed out awaiting Scribe acknowledgement".to_owned()),
        }
    }
}

/// Encodes `summary` under `delivery_id` as `bifrost.system.usage_hourly`'s
/// authored columns.
///
/// # Errors
/// Returns the Arrow error when a count exceeds `i64` or fails schema build.
fn rows(
    delivery_id: Uuid,
    summary: &UsageSummary,
) -> Result<RecordBatch, arrow::error::ArrowError> {
    let overflow = || arrow::error::ArrowError::ComputeError("usage sum exceeds i64".to_owned());
    let count = |pick: fn(&bifrost_oracle::usage::UsageEntry) -> u64| {
        summary
            .entries
            .iter()
            .map(|entry| i64::try_from(pick(entry)).map_err(|_| overflow()))
            .collect::<Result<Int64Array, _>>()
    };
    let delivery_text = delivery_id.to_string();
    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            summary.entries.iter().map(|_| delivery_text.as_str()),
        )),
        Arc::new(Int32Array::from_iter_values(
            summary
                .entries
                .iter()
                .map(|_| i32::from(summary.meter_version)),
        )),
        Arc::new(
            TimestampMicrosecondArray::from_iter_values(
                summary.entries.iter().map(|entry| entry.hour_start_micros),
            )
            .with_timezone(wyrd_spec::vala::api::UTC_TIME_ZONE),
        ),
        Arc::new(StringArray::from_iter_values(
            summary.entries.iter().map(|entry| entry.source.as_str()),
        )),
        Arc::new(count(|entry| entry.bytes)?),
        Arc::new(count(|entry| entry.rows)?),
        Arc::new(count(|entry| entry.objects)?),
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
    use bifrost_oracle::usage::{UsageEntry, UsageSummary};
    use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};

    use super::*;

    /// A summary encodes to one `usage_hourly` row per key under its
    /// deterministic delivery id, and an `i64` overflow is refused.
    ///
    /// # Panics
    /// Panics when encoded rows differ from the summary.
    #[test]
    fn a_summary_encodes_one_row_per_key() {
        let entry = |source, bytes| UsageEntry {
            hour_start_micros: 1_764_000_000_000_000,
            source,
            bytes,
            rows: 2,
            objects: 0,
        };
        let mut summary = UsageSummary {
            meter_version: USAGE_METER_VERSION,
            entries: vec![entry(UsageSource::Traces, 40), entry(UsageSource::Logs, 9)],
        };
        let delivery_id = Uuid::now_v7();
        let batch = rows(delivery_id, &summary).expect("summary encodes");
        assert_eq!(batch.num_rows(), 2);
        assert!(
            batch
                .column(0)
                .as_string::<i32>()
                .iter()
                .all(|id| id == Some(delivery_id.to_string().as_str()))
        );
        assert_eq!(
            batch.column(4).as_primitive::<Int64Type>().values(),
            &[40, 9]
        );

        summary.entries[0].bytes = u64::MAX;
        assert!(rows(delivery_id, &summary).is_err());
    }
}
