//! The dedicated read of a published execution: its lifecycle versions and
//! the history its terminal version selects, in one statement.
//!
//! An execution with no queue row, direct or retired, is known only by what
//! was published of it. The read authorizes the execution's own recorded
//! parent on the first row it receives and stops there when that is refused,
//! so no frame of a hidden execution is ever decoded. Vala validates the
//! lifecycle and the selected history; nothing here judges either.

use arrow::array::RecordBatch;
use bifrost_oracle::oracle::verification::{FrameRows, LifecycleRows};
use bifrost_oracle::tables::verification::DATA;
use vala_verify::StateError;
use vala_verify_history::{
    Disposition, History, HistoryError, HistoryReader, Lifecycle, Pointer, Terminal, latest,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::ids::RunId;

use crate::drift::ObservationWindow;
use crate::history::{HISTORY_TABLE, Window, held, undecoded};
use crate::inputs::{InputOrigin, optional, parent};

/// The table of published lifecycle versions.
pub(crate) const EXECUTIONS_TABLE: &str = "executions";

/// The name the joined history's own input digest is read under, beside the
/// lifecycle's.
const HISTORY_INPUT: &str = "history_input_digest";

/// One execution as it was published.
pub(crate) struct Published {
    /// Its current published version.
    pub(crate) lifecycle: Lifecycle,
    /// What admitted it.
    pub(crate) origin: InputOrigin,
    /// The application Run it judged, when it named one.
    pub(crate) run_id: Option<RunId>,
    /// The trusted parent the read was authorized against.
    pub(crate) parent: CardPermissionScope,
    /// The history its terminal version selects; `None` before it ended, or
    /// when its input was never activated.
    pub(crate) history: Option<History>,
}

/// The reader of published executions of one tenant.
pub(crate) struct PublishedReader<'q> {
    /// Reads as the tenant's SYSTEM principal, granted both tables.
    query: &'q AuthorizedQueryRunner,
    /// The tenant.
    tenant: DataTenantId,
    /// Charged for everything a read holds.
    ledger: &'q ByteLedger,
}

impl<'q> PublishedReader<'q> {
    /// Read `tenant`'s executions with `query`, charging `ledger`.
    pub(crate) const fn new(
        query: &'q AuthorizedQueryRunner,
        tenant: DataTenantId,
        ledger: &'q ByteLedger,
    ) -> Self {
        Self {
            query,
            tenant,
            ledger,
        }
    }

    /// Read `execution`, asking `authorize` about its recorded parent before
    /// anything but that parent is decoded; `None` when nothing of it is
    /// published.
    ///
    /// # Errors
    /// Returns the refusal of `authorize`, the query's own refusal, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the published
    /// versions contradict each other or their history, a selected frame is
    /// not visible, or memory for a buffer is refused.
    pub(crate) async fn read(
        &self,
        execution: ExecutionId,
        authorize: impl FnMut(&CardPermissionScope) -> Result<(), WyrdError> + Send,
    ) -> Result<Option<Published>, WyrdError> {
        // Declared before the query, so its buffers are gone first.
        let mut window = Window::open(self.ledger)?;
        let mut rows = Rows {
            tenant: self.tenant,
            ledger: self.ledger,
            authorize,
            seen: None,
            versions: Vec::new(),
            reader: None,
        };
        let read = self.query.run_paced(
            statement(execution),
            |encoded| Ok(window.admit(encoded)?),
            |batch| std::future::ready(rows.take(&batch)),
        );
        match read.await {
            Ok(_) => rows.finish(),
            // A tenant that never recorded an execution published none.
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The one statement reading every published version of `execution`, each
/// terminal one beside the frames of the revisions it may select, newest
/// first and versions without any before them.
pub(crate) fn statement(execution: ExecutionId) -> BifrostQueryRequest {
    let execution = ObservationWindow::text(&execution.to_string());
    BifrostQueryRequest {
        sql: format!(
            "SELECT e.execution_id, e.admission_at, e.lifecycle_version, e.origin, e.status, \
             e.input_digest, e.accepted_revision, e.accepted_digest, e.disposition, \
             e.error_code, e.error_message, e.result_id, e.verdict, e.started_at, e.ended_at, \
             e.run_id, e.subject_card_uid, e.subject_kind, e.subject_name, \
             h.format, h.sequence, h.digest, h.predecessor_digest, \
             h.input_digest AS {HISTORY_INPUT}, h.facts, h.ordinal, h.frames, h.{DATA} \
             FROM bifrost.verification.{EXECUTIONS_TABLE} e \
             LEFT JOIN bifrost.verification.{HISTORY_TABLE} h \
             ON h.execution_id = e.execution_id AND h.execution_id = {execution} \
             AND h.admission_at = e.admission_at AND h.sequence <= e.accepted_revision \
             WHERE e.execution_id = {execution} \
             ORDER BY h.sequence DESC NULLS FIRST"
        ),
        params: Vec::new(),
        deadline_ms: None,
        profile: false,
        row_limit: None,
    }
}

/// What one read has taken so far.
struct Rows<'q, A> {
    /// The tenant read.
    tenant: DataTenantId,
    /// Charged for every frame before it is copied.
    ledger: &'q ByteLedger,
    /// Decides whether the recorded parent may be read.
    authorize: A,
    /// The first row's parent, once authorized, with its origin and Run.
    seen: Option<(CardPermissionScope, InputOrigin, Option<RunId>)>,
    /// Each distinct version seen.
    versions: Vec<Lifecycle>,
    /// The history the first terminal version selects.
    reader: Option<(Pointer, HistoryReader)>,
}

impl<A: FnMut(&CardPermissionScope) -> Result<(), WyrdError>> Rows<'_, A> {
    /// Take the rows of `batch`.
    ///
    /// # Errors
    /// As [`PublishedReader::read`].
    fn take(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        for row in 0..batch.num_rows() {
            self.authorized(batch, row)?;
        }
        let versions = LifecycleRows::new(batch).map_err(|error| undecoded(&error))?;
        let frames = FrameRows::new(batch, HISTORY_INPUT).map_err(|error| undecoded(&error))?;
        for row in 0..batch.num_rows() {
            let (Some(key), Some(version)) =
                (versions.key(self.tenant, row), versions.lifecycle(row))
            else {
                return Err(corrupt("a published version has no valid record"));
            };
            let selected = version.terminal.as_ref().and_then(|end| end.selected);
            if !self.versions.contains(&version) {
                self.versions.push(version);
            }
            let Some(selected) = selected else { continue };
            if self.reader.is_none() {
                let reader = HistoryReader::new(self.ledger, &[(key, selected)])
                    .map_err(StateError::from)?;
                self.reader = Some((selected, reader));
            }
            if let Some((pointer, reader)) = &mut self.reader
                && *pointer == selected
                && frames.present(row)
                && let Some(frame) = frames.frame(key, row)
            {
                reader.take(held(frame, self.ledger)?);
            }
        }
        Ok(())
    }

    /// Authorize the parent `row` of `batch` records, the first time it is
    /// seen.
    ///
    /// # Errors
    /// Returns the refusal of the parent, and an integrity failure when the
    /// row names none or another one than the rows before it.
    fn authorized(&mut self, batch: &RecordBatch, row: usize) -> Result<(), WyrdError> {
        let parent = parent(batch, row)?
            .ok_or_else(|| corrupt("a published version names no trusted parent"))?;
        match &self.seen {
            Some((seen, _, _)) if *seen == parent => Ok(()),
            Some(_) => Err(corrupt("published versions name different parents")),
            None => {
                (self.authorize)(&parent)?;
                let origin = optional(batch, "origin", row)?
                    .and_then(|origin| InputOrigin::parse(&origin))
                    .ok_or_else(|| corrupt("a published version has no known origin"))?;
                let run_id = optional(batch, "run_id", row)?.map(RunId::from_string);
                self.seen = Some((parent, origin, run_id));
                Ok(())
            }
        }
    }

    /// What was read, once the read ended cleanly.
    ///
    /// Only a winner's outcome leaves here: one its history selected before
    /// something else ended the execution stays private.
    ///
    /// # Errors
    /// As [`PublishedReader::read`].
    fn finish(self) -> Result<Option<Published>, WyrdError> {
        let Some((parent, origin, run_id)) = self.seen else {
            return Ok(None);
        };
        let Some(lifecycle) =
            latest(self.versions).map_err(|error| StateError::Corrupt(error.to_string()))?
        else {
            return Ok(None);
        };
        let history = match self.reader {
            Some((selected, reader)) => {
                let missing = HistoryError::Missing {
                    revision: selected.revision,
                };
                let (_, history) = reader
                    .finish()
                    .next()
                    .ok_or_else(|| StateError::from(missing))?;
                let mut history = history.map_err(StateError::from)?;
                let won = match &lifecycle.terminal {
                    Some(Terminal {
                        disposition: Disposition::Won(won),
                        ..
                    }) => Some(won.result_id),
                    _ => None,
                };
                let decided = history.state.terminal.as_ref().map(|end| end.result_id);
                if won.is_none() {
                    history.state.terminal = None;
                } else if won != decided {
                    return Err(corrupt(
                        "the published result is not the one its history holds",
                    ));
                }
                Some(history)
            }
            None => None,
        };
        Ok(Some(Published {
            lifecycle,
            origin,
            run_id,
            parent,
            history,
        }))
    }
}

/// The integrity failure of published records that contradict each other,
/// logged with its `reason` and answered as unavailable.
fn corrupt(reason: &str) -> WyrdError {
    StateError::Corrupt(reason.to_owned()).into()
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use vala_verify_history::{HistoryKey, Won};
    use wyrd_spec::auth::Sha256Hex;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardName, VerificationResultId};
    use wyrd_spec::verification::{VerificationExecutionStatus, VerificationVerdict};

    use super::*;

    /// A published winner none of whose selected frames is visible, as when a
    /// direct outcome was lost but its summary was not, is unavailable, never
    /// served without its detail.
    ///
    /// # Panics
    /// Panics when it is served or refused as anything else.
    #[test]
    fn a_winner_without_its_history_is_unavailable() {
        let tenant = DataTenantId::new_v7();
        let ledger = ByteLedger::new(u64::MAX);
        let key = HistoryKey {
            tenant,
            execution: ExecutionId::new_v7(),
            admission_at: DateTime::UNIX_EPOCH,
        };
        let selected = Pointer {
            revision: 1,
            digest: Sha256Hex::from([1; 32]),
        };
        let name = CardName::new("lost-detail").expect("a Card name");
        let rows = Rows {
            tenant,
            ledger: &ledger,
            authorize: |_: &CardPermissionScope| Ok(()),
            seen: Some((
                CardPermissionScope::family(CardKind::Service, name),
                InputOrigin::Direct,
                None,
            )),
            versions: vec![Lifecycle {
                execution: key.execution,
                version: 1,
                status: VerificationExecutionStatus::Completed,
                input: Some(Sha256Hex::from([2; 32])),
                terminal: Some(Terminal {
                    selected: Some(selected),
                    disposition: Disposition::Won(Won {
                        result_id: VerificationResultId::new_v7(),
                        verdict: VerificationVerdict::Passed,
                        started_at: DateTime::UNIX_EPOCH,
                        ended_at: DateTime::UNIX_EPOCH,
                    }),
                }),
            }],
            reader: Some((
                selected,
                HistoryReader::new(&ledger, &[(key, selected)]).expect("the reader starts"),
            )),
        };
        let refused = rows.finish().err().expect("no detail, no answer");
        assert_eq!(refused.code(), "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE");
    }
}
