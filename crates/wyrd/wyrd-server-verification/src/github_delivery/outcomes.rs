//! The delivery outcomes of a queue that selects progress, kept in
//! `bifrost.verification.execution_history` beside the revisions they
//! present and never part of a selected history.

use std::borrow::Cow;

use arrow::error::ArrowError;
use bifrost_oracle::oracle::verification::FrameRows;
use bifrost_oracle::tables::staged::StagedRow;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use vala_verify_history::{Frame, Header, HistoryKey, Pointer};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId, VerificationResultId};
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_spec::verification::execution::GithubDelivery;
use wyrd_spec::verification::report::ReportSource;
use wyrd_sql::queries::verifier_executions::ExecutionStatus;

use super::event;
use crate::history;

/// The format of a stored [`Outcome`].
const FORMAT: u32 = 1;

/// Separates the digest standing in for a pointer from every other digest.
const RESERVATION_DOMAIN: &[u8] = b"wyrd.verification.github_delivery.reservation.v1";

/// One recorded delivery outcome, as its row's bytes hold it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Outcome {
    /// The status, safe reason and refused finding anchors.
    pub(crate) delivery: GithubDelivery,
    /// The result presented, when the execution completed with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result_id: Option<VerificationResultId>,
    /// Which accepted step output holds the report presented; the report
    /// itself stays there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) report: Option<ReportSource>,
}

/// The identity one outcome is recorded and found under: the execution's
/// history, the pair it selects, and whether the execution was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutcomeKey {
    /// Whose outcome it is.
    key: HistoryKey,
    /// The row's kind: [`event`] of the execution's status.
    kind: &'static str,
    /// The selected pair, or revision zero under the reservation's digest.
    pointer: Pointer,
}

impl OutcomeKey {
    /// The outcome of the execution of `key` in `status` at the pair it
    /// `selected`. One that selected none, because its input was refused or
    /// never activated, is named by its reservation: its tenant, execution
    /// and admission instant.
    pub(crate) fn new(
        key: HistoryKey,
        selected: Option<Pointer>,
        status: VerificationExecutionStatus,
    ) -> Self {
        let pointer = selected.unwrap_or_else(|| {
            let digest: [u8; 32] = Sha256::new()
                .chain_update(RESERVATION_DOMAIN)
                .chain_update(key.tenant.as_uuid().as_bytes())
                .chain_update(key.execution.as_uuid().as_bytes())
                .chain_update(key.admission_at.timestamp_micros().to_be_bytes())
                .finalize()
                .into();
            Pointer {
                revision: 0,
                digest: Sha256Hex::from(digest),
            }
        });
        Self {
            key,
            kind: event(status),
            pointer,
        }
    }

    /// The outcome the queue row `queued` of `execution` of `tenant` needs;
    /// `None` on a queue that selects no progress.
    pub(crate) fn queued(
        tenant: DataTenantId,
        execution: ExecutionId,
        queued: &ExecutionStatus,
    ) -> Option<Self> {
        let key = HistoryKey {
            tenant,
            execution,
            admission_at: queued.admission_at?,
        };
        let selected = queued
            .progress
            .map(|progress| history::pointer(progress.selected));
        Some(Self::new(key, selected, queued.state.status))
    }

    /// The one frame holding `bytes` under this identity.
    const fn frame(self, bytes: Cow<'_, [u8]>) -> Frame<'_> {
        Frame {
            header: Header {
                key: self.key,
                format: FORMAT,
                pointer: self.pointer,
                parent: None,
                facts: 0,
            },
            ordinal: 0,
            frames: 1,
            bytes,
        }
    }

    /// The batch identity the outcome is fenced by, apart from the other
    /// kind's and from every history frame's at the same pair.
    pub(crate) fn batch(self) -> Uuid {
        let digest = Sha256::new()
            .chain_update(self.kind.as_bytes())
            .chain_update(history::batch(&self.frame(Cow::Borrowed(&[]))).as_bytes())
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }

    /// `outcome` as this identity's stored row, readable through `subject`.
    ///
    /// # Errors
    /// Returns [`ArrowError`] when the outcome does not encode or a value
    /// does not fit its column.
    pub(crate) fn row(self, outcome: &Outcome, subject: &CardUid) -> Result<StagedRow, ArrowError> {
        let bytes = serde_json::to_vec(outcome)
            .map_err(|error| ArrowError::ExternalError(Box::new(error)))?;
        history::row(self.kind, &self.frame(Cow::Owned(bytes)), subject)
    }

    /// The outcome `row` of `rows` records under this identity; `None` when
    /// it is any other row.
    ///
    /// # Errors
    /// Returns an internal error when the stored outcome is malformed.
    pub(crate) fn recorded(
        self,
        rows: &FrameRows,
        row: usize,
    ) -> Result<Option<Outcome>, WyrdError> {
        rows.beside(self.kind, self.key, row)
            .filter(|frame| frame.header.pointer == self.pointer)
            .map(|frame| serde_json::from_slice(&frame.bytes))
            .transpose()
            .map_err(|error| WyrdError::internal(format!("GitHub delivery row: {error}")))
    }
}

/// Unit proofs of outcome identity and of its place beside a history.
#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeDelta};
    use wyrd_spec::verification::execution::{GithubDeliveryReason, GithubDeliveryStatus};

    use super::*;

    /// A history key no other test shares.
    fn key() -> HistoryKey {
        HistoryKey {
            tenant: DataTenantId::new_v7(),
            execution: ExecutionId::new_v7(),
            admission_at: DateTime::UNIX_EPOCH,
        }
    }

    /// The pair of `revision` whose digest repeats `byte`.
    fn pair(revision: i64, byte: u8) -> Pointer {
        Pointer {
            revision,
            digest: Sha256Hex::from([byte; 32]),
        }
    }

    /// One outcome per execution, admission, selected pair and kind: settled
    /// statuses share one at a pair, cancellation has its own there, and an
    /// execution without a pair has one of its reservation.
    ///
    /// # Panics
    /// Panics when a retry would be recorded twice, or two different
    /// outcomes would meet one fence.
    #[test]
    fn github_delivery_identity_is_per_kind_and_selected_pair_or_reservation() {
        use VerificationExecutionStatus::{Cancelled, Completed, Waiting};
        let key = key();
        let batch = |key, selected, status| OutcomeKey::new(key, selected, status).batch();
        let settled = batch(key, Some(pair(3, 1)), Completed);
        assert_eq!(settled, batch(key, Some(pair(3, 1)), Waiting));

        let mut readmitted = key;
        readmitted.admission_at += TimeDelta::microseconds(1);
        let mut other = key;
        other.execution = ExecutionId::new_v7();
        let distinct = std::collections::BTreeSet::from([
            settled,
            batch(key, Some(pair(3, 1)), Cancelled),
            batch(key, Some(pair(3, 2)), Completed),
            batch(key, Some(pair(4, 1)), Completed),
            batch(other, Some(pair(3, 1)), Completed),
            batch(key, None, Completed),
            batch(key, None, Cancelled),
            batch(readmitted, None, Cancelled),
            batch(other, None, Cancelled),
            // The history frame stored at the very same pair.
            history::batch(
                &OutcomeKey::new(key, Some(pair(3, 1)), Completed).frame(Cow::Borrowed(&[])),
            ),
        ]);
        assert_eq!(distinct.len(), 10);
    }

    /// An outcome stored at a selected pair reads back whole under its own
    /// identity alone, and is never a frame of that history.
    ///
    /// # Panics
    /// Panics when it changes, answers for another identity, or could be
    /// folded into the history it sits beside.
    #[test]
    fn github_delivery_outcomes_read_back_beside_their_history() {
        use VerificationExecutionStatus::{Cancelled, Completed};
        let key = key();
        let own = OutcomeKey::new(key, Some(pair(3, 1)), Completed);
        let outcome = Outcome {
            delivery: GithubDelivery {
                status: GithubDeliveryStatus::Failed,
                reason: Some(GithubDeliveryReason::GithubRefused),
                problems: Vec::new(),
            },
            result_id: Some(VerificationResultId::new_v7()),
            report: Some(ReportSource {
                step: "review".parse().expect("a step"),
                item: Some(2),
            }),
        };
        let subject = CardUid::from_uuid(Uuid::now_v7()).expect("a Card uid");
        let row = own.row(&outcome, &subject).expect("a row");
        let rows = FrameRows::new(&StagedRow::project(&[row]).expect("a batch"))
            .expect("the batch decodes");
        assert_eq!(own.recorded(&rows, 0).expect("it decodes"), Some(outcome));
        for other in [
            OutcomeKey::new(key, Some(pair(3, 1)), Cancelled),
            OutcomeKey::new(key, Some(pair(3, 2)), Completed),
            OutcomeKey::new(key, None, Completed),
        ] {
            assert_eq!(other.recorded(&rows, 0).expect("another's"), None);
        }
        assert_eq!(rows.frame(key, 0), None);
    }
}
