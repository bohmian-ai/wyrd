//! Persistence-facing record types staged onto the process Scribe outbox.
//!
//! Owns the staged row/payload representations (`ResultRow`, `ResultPayload`,
//! `Checkpoint`, `QueuedHandoff`), `checkpoint_schema()`, and the deterministic
//! `intake_batch_key` helper so producers stage into [`crate::ScribeOutbox`]
//! without creating reverse edges from outbox to verification or storage.

use std::fmt;
use std::sync::{Arc, LazyLock, Mutex};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use bifrost_oracle::tables::staged::StagedRow;
use bifrost_oracle::tables::{DomainTable, ExecutionEventsTable};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::{ExecutionId, VerificationResultId};
use wyrd_spec::vala::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_spec::verification::VerificationVerdict;

/// The correlation columns every verification result row carries after its
/// table's declared fields, in this order.
const CORRELATION: [&str; 3] = [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID];

/// Shared Arrow schema every execution state revision's row fills.
static CHECKPOINT_SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = ExecutionEventsTable::arrow_fields();
    fields.extend(CORRELATION.map(|name| Field::new(name, DataType::Utf8, true)));
    Arc::new(Schema::new(fields))
});

/// The schema every execution state revision's row fills.
#[must_use]
pub fn checkpoint_schema() -> &'static SchemaRef {
    &CHECKPOINT_SCHEMA
}

/// The Scribe batch identity every submission of object intake `id` carries.
///
/// The inventory records each confirmed effect once per intake. Every retry of
/// one intake carries the same identity and confirmed-effect instant, so its
/// row is identical and travels under one batch fence, which absorbs the
/// resubmission instead of appending a duplicate fact.
#[must_use]
pub fn intake_batch_key(id: &str) -> Uuid {
    let digest: [u8; 32] = Sha256::new()
        .chain_update(b"wyrd.storage.object-intake.v1\0")
        .chain_update(id.as_bytes())
        .finalize()
        .into();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// One staged result row and the table it is written to.
#[derive(Debug, Clone)]
pub struct ResultRow {
    /// Fully qualified destination table, such as `bifrost.verification.results`.
    pub table: &'static str,
    /// The row's values, including the correlation columns.
    pub row: StagedRow,
}

impl ResultRow {
    /// Memory this row holds while it is staged, as [`StagedRow::owned_bytes`].
    #[must_use]
    pub fn owned_bytes(&self) -> usize {
        self.row.owned_bytes()
    }
}

/// Every row of one result, in required write order.
///
/// The output record precedes the summary. Built once and staged on the Scribe
/// outbox, which resends identical rows on every retry.
#[derive(Debug, Clone)]
pub struct ResultPayload {
    /// The result identity every row carries.
    result_id: VerificationResultId,
    /// The overall verdict the summary records.
    verdict: VerificationVerdict,
    /// The output record, then the summary.
    rows: Vec<ResultRow>,
}

impl ResultPayload {
    /// Assemble one result payload from its identity, verdict, and ordered rows.
    #[must_use]
    pub const fn new(
        result_id: VerificationResultId,
        verdict: VerificationVerdict,
        rows: Vec<ResultRow>,
    ) -> Self {
        Self {
            result_id,
            verdict,
            rows,
        }
    }

    /// The result identity the execution completes with.
    #[must_use]
    pub fn result_id(&self) -> VerificationResultId {
        self.result_id
    }

    /// The overall verdict of this result.
    #[must_use]
    pub fn verdict(&self) -> VerificationVerdict {
        self.verdict
    }

    /// Every row in write order: the output, then the summary.
    #[must_use]
    pub fn rows(&self) -> &[ResultRow] {
        &self.rows
    }
}

/// One frozen execution state revision staged on the Scribe outbox, its row
/// prepared once before staging so every retry submits the same row and the
/// outbox charges exactly that row.
#[derive(Debug)]
pub struct Checkpoint {
    /// The execution whose revision this is.
    execution_id: ExecutionId,
    /// The prepared `bifrost.verification.execution_events` row.
    prepared: StagedRow,
}

impl Checkpoint {
    /// Wrap a prepared `bifrost.verification.execution_events` row for `execution_id`.
    #[must_use]
    pub const fn from_prepared(execution_id: ExecutionId, prepared: StagedRow) -> Self {
        Self {
            execution_id,
            prepared,
        }
    }

    /// The execution whose revision this is.
    #[must_use]
    pub const fn execution_id(&self) -> ExecutionId {
        self.execution_id
    }

    /// Memory the outbox charges while the revision waits: its prepared row, so
    /// admission, every retry, and release charge the same.
    #[must_use]
    pub fn weight(&self) -> usize {
        self.prepared.owned_bytes()
    }

    /// The revision's prepared `bifrost.verification.execution_events` row.
    #[must_use]
    pub const fn row(&self) -> &StagedRow {
        &self.prepared
    }
}

/// One-shot callback executed once Scribe acknowledges a queued execution's input row.
type AckCallback = Box<dyn FnOnce(DataTenantId) + Send>;

/// Producer-owned post-acknowledgement handoff carried by a queued execution's
/// `ScribeWrite::ExecutionInputs`.
///
/// The closure captures the producer's reserved `SubmissionOutbox` slot and
/// queued admission value. Dropping an unacknowledged `QueuedHandoff` (on
/// terminal loss or shutdown) releases the reservation and drops any awaiting
/// caller reply or claim without coupling `wyrd-server-outbox` to the
/// verification queue owner.
pub struct QueuedHandoff {
    /// Producer-selected lane key for arrival-order admission.
    lane: u64,
    /// Fired once when Scribe acknowledges the input record without loss.
    on_ack: Mutex<Option<AckCallback>>,
}

impl QueuedHandoff {
    /// Build a handoff pinned to `lane` that runs `on_ack` once its input row
    /// is acknowledged by Scribe.
    #[must_use]
    pub fn new(lane: u64, on_ack: impl FnOnce(DataTenantId) + Send + 'static) -> Self {
        Self {
            lane,
            on_ack: Mutex::new(Some(Box::new(on_ack))),
        }
    }

    /// Producer-selected lane key.
    #[must_use]
    pub const fn lane(&self) -> u64 {
        self.lane
    }

    /// Trigger the post-acknowledgement handoff at most once.
    pub fn acknowledge(&self, tenant: DataTenantId) {
        if let Some(callback) = self
            .on_ack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            callback(tenant);
        }
    }
}

impl fmt::Debug for QueuedHandoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueuedHandoff")
            .field("lane", &self.lane)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wyrd_spec::DataTenantId;

    use super::{QueuedHandoff, checkpoint_schema, intake_batch_key};

    #[test]
    fn intake_batch_key_is_deterministic_and_distinct() {
        let a = intake_batch_key("intake-1");
        let b = intake_batch_key("intake-1");
        let c = intake_batch_key("intake-2");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(checkpoint_schema().field_with_name("execution_id").is_ok());
    }

    #[test]
    fn queued_handoff_fires_once_and_drops_cleanly_when_unacknowledged() {
        /// Counts its own drop.
        struct DropGuard(Arc<AtomicUsize>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let fired = Arc::new(AtomicUsize::new(0));
        let fired_clone = Arc::clone(&fired);
        let handoff = QueuedHandoff::new(7, move |_tenant| {
            fired_clone.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(handoff.lane(), 7);
        let tenant = DataTenantId::new_v7();
        handoff.acknowledge(tenant);
        handoff.acknowledge(tenant);
        assert_eq!(fired.load(Ordering::SeqCst), 1);

        let dropped = Arc::new(AtomicUsize::new(0));
        let guard = DropGuard(Arc::clone(&dropped));
        let unacked = QueuedHandoff::new(1, move |_| {
            let _keep = &guard;
        });
        drop(unacked);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
