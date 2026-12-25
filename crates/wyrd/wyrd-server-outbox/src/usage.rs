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
/// that keeps `BifrostStorage` alive across shutdown.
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
                summary.entries.iter().map(|entry| entry.accepted_at_micros),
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use arrow::array::AsArray as _;
    use arrow::datatypes::Int64Type;
    use arrow::ipc::reader::StreamReader;
    use async_trait::async_trait;
    use bifrost_oracle::catalog::{TableRef, TableUid};
    use bifrost_oracle::contracts::{FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
    use bifrost_oracle::usage::{UsageEmitter, UsageEntry, UsageSummary};
    use uuid::Uuid;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};

    use super::{ScribeUsageEmitter, rows};
    use crate::scribe_outbox::{ScribeSink, payload_ipc};

    /// Scribe that refuses a set number of frames before acknowledging.
    struct FlakyScribe {
        fail_first: AtomicUsize,
        accepted: AtomicUsize,
    }

    #[async_trait]
    impl Scribe for FlakyScribe {
        fn is_ready(&self) -> bool {
            true
        }

        async fn ingest_frame(
            &self,
            frame: ScribeIngressFrame,
        ) -> Result<FrameAdmission, ScribeError> {
            let count = self.fail_first.load(Ordering::SeqCst);
            if count > 0 {
                self.fail_first.fetch_sub(1, Ordering::SeqCst);
                return Err(ScribeError::WalDiskFull);
            }
            let ipc = payload_ipc(&frame.payload);
            let rows: usize = StreamReader::try_new(std::io::Cursor::new(ipc), None)
                .expect("ipc opens")
                .map(|b| b.expect("batch").num_rows())
                .sum();
            self.accepted.fetch_add(rows, Ordering::SeqCst);
            Ok(FrameAdmission {
                batch_id: frame.batch_id,
                rows_accepted: u64::try_from(rows).unwrap_or(u64::MAX),
                receipt_micros: 0,
                first_commit: true,
            })
        }

        async fn resolve_write_table(
            &self,
            _tenant: DataTenantId,
            _table: &TableRef,
        ) -> Result<TableUid, ScribeError> {
            Err(ScribeError::Internal {
                detail: "test mock".to_owned(),
            })
        }
    }

    /// A summary encodes to one `usage_hourly` row per key under its
    /// deterministic delivery id, and an `i64` overflow is refused.
    ///
    /// # Panics
    /// Panics when encoded rows differ from the summary.
    #[test]
    fn a_summary_encodes_one_row_per_key() {
        let entry = |source, bytes| UsageEntry {
            accepted_at_micros: 1_764_000_000_000_000,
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

    #[tokio::test]
    async fn usage_emitter_retries_until_acknowledged_and_fails_cleanly_after_drop() {
        let scribe = Arc::new(FlakyScribe {
            fail_first: AtomicUsize::new(1),
            accepted: AtomicUsize::new(0),
        });
        let outbox = ScribeSink::local_outbox(Arc::clone(&scribe) as Arc<dyn Scribe>, None);
        let emitter = ScribeUsageEmitter::new(Arc::clone(&outbox));
        let summary = UsageSummary {
            meter_version: USAGE_METER_VERSION,
            entries: vec![UsageEntry {
                accepted_at_micros: 1_764_000_000_000_000,
                source: UsageSource::Traces,
                bytes: 40,
                rows: 2,
                objects: 0,
            }],
        };
        emitter
            .emit(DataTenantId::new_v7(), Uuid::now_v7(), &summary)
            .await
            .expect("retryable refusal retries and acknowledges");
        assert_eq!(scribe.accepted.load(Ordering::SeqCst), 1);

        outbox
            .shutdown(Instant::now() + Duration::from_secs(5))
            .await;
        drop(outbox);
        let err = emitter
            .emit(DataTenantId::new_v7(), Uuid::now_v7(), &summary)
            .await
            .expect_err("dropped outbox fails cleanly");
        assert!(err.contains("closed"), "unexpected error: {err}");
    }
}
