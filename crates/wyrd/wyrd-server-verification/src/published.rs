//! The dedicated read of a published execution: its lifecycle versions and
//! its stored history, in one statement.
//!
//! The lifecycle rows come first and decide what the rest is. A published end
//! is final, so once its recorded parent is authorized the history it selects
//! is folded as it streams and nothing else needs to be asked. Anything else
//! is still the queue's to answer: its frames are kept as they were stored,
//! undecoded, so whoever then authorizes the queue row folds the pair it
//! selects without a second read. Vala validates the lifecycle and every
//! history; nothing here judges either.

use arrow::array::RecordBatch;
use bifrost_oracle::oracle::verification::{FrameRows, LifecycleRows};
use bifrost_oracle::tables::verification::DATA;
use vala_verify::StateError;
use vala_verify_history::{
    Disposition, Extent, HeldFrame, History, HistoryError, HistoryKey, HistoryReader, Lifecycle,
    Pointer, Terminal, latest,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId, GroupId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::ids::RunId;

use crate::drift::ObservationWindow;
use crate::history::{HISTORY_TABLE, Window, held, undecoded};
use crate::inputs::{InputOrigin, optional, parent};

/// The table of published lifecycle versions.
pub(crate) const EXECUTIONS_TABLE: &str = "executions";

/// One execution as it was published.
pub(crate) struct Published {
    /// Its current published version.
    pub(crate) lifecycle: Lifecycle,
    /// What admitted it.
    pub(crate) origin: InputOrigin,
    /// The application Run it judged, when it named one.
    pub(crate) run_id: Option<RunId>,
    /// What its summary says of it, input or none.
    pub(crate) summary: Summary,
    /// The trusted parent the read was authorized against.
    pub(crate) parent: CardPermissionScope,
    /// The history its terminal version selects; `None` before it ended, or
    /// when its input was never activated.
    pub(crate) history: Option<History>,
}

/// What a published execution's lifecycle rows name beside their versions.
#[derive(Debug, Clone, Default)]
pub(crate) struct Summary {
    /// The exact Verifier.
    pub(crate) verifier: Option<CardUid>,
    /// Its group, when it has one.
    pub(crate) group_id: Option<GroupId>,
    /// Whether a binding admitted it, so its end may have Operator
    /// dispatches.
    pub(crate) bound: bool,
}

/// What one read of an execution found.
pub(crate) enum Found {
    /// Its published end, read under its authorized parent.
    Ended(Box<Published>),
    /// No published end: its queue row, while it has one, is what answers.
    Open(Box<Snapshot>),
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

    /// Read `execution` in one statement, asking `authorize` about the parent
    /// its published end records before a frame of it is decoded.
    ///
    /// Published records that name no provable parent, or contradict each
    /// other, are not an end.
    ///
    /// # Errors
    /// Returns the refusal of `authorize`, the query's own refusal, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the published end
    /// contradicts its history, a selected frame is not visible, or memory
    /// for a buffer is refused.
    pub(crate) async fn read(
        &self,
        execution: ExecutionId,
        authorize: impl FnMut(&CardPermissionScope) -> Result<(), WyrdError> + Send,
    ) -> Result<Found, WyrdError> {
        // Declared before the query, so its buffers are gone first.
        let mut window = Window::open(self.ledger)?;
        let mut rows = Rows::new(self.tenant, self.ledger, authorize);
        let read = self.query.run_paced(
            statement(execution),
            |encoded| Ok(window.admit(encoded)?),
            |batch| std::future::ready(rows.take(&batch)),
        );
        match read.await {
            Ok(_) => rows.finish(),
            // A tenant that never recorded an execution published none.
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(Found::Open(Box::default())),
            Err(error) => Err(error),
        }
    }
}

/// The one statement reading every published version of `execution` and then
/// every stored frame of it, newest first. A row of either table has none of
/// the other's columns.
pub(crate) fn statement(execution: ExecutionId) -> BifrostQueryRequest {
    let execution = ObservationWindow::text(&execution.to_string());
    let lifecycle = "lifecycle_version, origin, status, accepted_revision, accepted_digest, \
         disposition, error_code, error_message, result_id, verdict, started_at, ended_at, \
         run_id, verifier_card_uid, group_id, binding_id, \
         subject_card_uid, subject_kind, subject_name";
    let frame = "format, sequence, digest, predecessor_digest, facts, ordinal, frames";
    let absent = |columns: &str| {
        let columns = columns
            .split(", ")
            .map(|column| format!("NULL AS {}", column.trim()));
        columns.collect::<Vec<_>>().join(", ")
    };
    BifrostQueryRequest {
        sql: format!(
            "SELECT 0 AS part, execution_id, admission_at, input_digest, {lifecycle}, {}, \
             NULL AS {DATA} \
             FROM bifrost.verification.{EXECUTIONS_TABLE} WHERE execution_id = {execution} \
             UNION ALL \
             SELECT 1 AS part, execution_id, admission_at, input_digest, {}, {frame}, {DATA} \
             FROM bifrost.verification.{HISTORY_TABLE} WHERE execution_id = {execution} \
             ORDER BY part, sequence DESC",
            absent(frame),
            absent(lifecycle),
        ),
        params: Vec::new(),
        deadline_ms: None,
        profile: false,
        row_limit: None,
    }
}

/// What an execution's lifecycle rows say of it.
#[derive(Default)]
struct Said {
    /// Its trusted parent, from the first row that proves one.
    parent: Option<CardPermissionScope>,
    /// Its origin, Run and summary, from the first valid row.
    about: Option<(InputOrigin, Option<RunId>, Summary)>,
    /// The history every row publishes.
    key: Option<HistoryKey>,
    /// Each distinct version seen.
    versions: Vec<Lifecycle>,
    /// Why no parent is proven, when a row names none or another one.
    unproven: Option<String>,
    /// Why the rows cannot be used, when one is malformed or contradicts
    /// another.
    contradicted: Option<&'static str>,
}

impl Said {
    /// Take lifecycle `row` of `batch`, which `rows` decodes for `tenant`.
    fn take(
        &mut self,
        tenant: DataTenantId,
        batch: &RecordBatch,
        rows: &LifecycleRows,
        row: usize,
    ) {
        match parent(batch, row) {
            Ok(Some(parent)) => {
                if *self.parent.get_or_insert_with(|| parent.clone()) != parent {
                    self.unproven = Some("its versions name different parents".to_owned());
                }
            }
            Ok(None) => self.unproven = Some("a version names no parent".to_owned()),
            Err(error) => self.unproven = Some(error.to_string()),
        }
        self.about = self.about.take().or_else(|| Self::about(batch, row));
        if self.about.is_none() {
            self.contradicted = Some("a published version has no valid summary");
        }
        let (Some(key), Some(version)) = (rows.key(tenant, row), rows.lifecycle(row)) else {
            self.contradicted = Some("a published version has no valid record");
            return;
        };
        if *self.key.get_or_insert(key) != key {
            self.contradicted = Some("published versions name different admissions");
        }
        if !self.versions.contains(&version) {
            self.versions.push(version);
        }
    }

    /// The origin, Run and summary lifecycle `row` of `batch` records; `None`
    /// when no writer could have stored them.
    fn about(batch: &RecordBatch, row: usize) -> Option<(InputOrigin, Option<RunId>, Summary)> {
        let text = |name| optional(batch, name, row).ok();
        let origin = InputOrigin::parse(&text("origin")??)?;
        let run_id = text("run_id")?.map(RunId::from_string);
        let verifier = CardUid::new(text("verifier_card_uid")??).ok()?;
        let group_id = text("group_id")?.map(GroupId::new).transpose().ok()?;
        let summary = Summary {
            verifier: Some(verifier),
            group_id,
            bound: text("binding_id")?.is_some(),
        };
        Some((origin, run_id, summary))
    }

    /// The execution's current version; `None` when none is published.
    ///
    /// # Errors
    /// Returns an integrity failure when the rows contradict each other.
    fn latest(&self) -> Result<Option<Lifecycle>, StateError> {
        if let Some(reason) = self.contradicted {
            return Err(StateError::Corrupt(reason.to_owned()));
        }
        latest(self.versions.iter().cloned())
            .map_err(|error| StateError::Corrupt(error.to_string()))
    }

    /// The published end and its history, unless there is none the rows
    /// agree on under one proven parent.
    fn end(&self) -> Option<(&CardPermissionScope, HistoryKey, Lifecycle)> {
        if self.unproven.is_some() {
            return None;
        }
        let parent = self.parent.as_ref()?;
        let ended = self.latest().ok()??;
        ended.terminal.as_ref()?;
        Some((parent, self.key?, ended))
    }

    /// `lifecycle` with what else these rows say and the `history` it
    /// selects; `None` when they prove no parent.
    fn published(self, lifecycle: Lifecycle, history: Option<History>) -> Option<Published> {
        let parent = self.parent?;
        let (origin, run_id, summary) = self.about?;
        Some(Published {
            lifecycle,
            origin,
            run_id,
            summary,
            parent,
            history,
        })
    }
}

/// An execution without a usable published end, as one read saw it: what its
/// lifecycle rows said, and its stored frames.
#[derive(Default)]
pub(crate) struct Snapshot {
    /// What its lifecycle rows said.
    said: Said,
    /// Every frame stored for it, newest first and undecoded, each holding
    /// its charge; `None` when they did not fit or were not read.
    frames: Option<Vec<HeldFrame>>,
}

impl Snapshot {
    /// The history `selected` ends among the frames seen, charging `ledger`,
    /// which they are charged to; `None` when it is not whole and valid among
    /// them, as when the row advanced after they were read.
    ///
    /// # Panics
    /// Panics when the frames are charged to another ledger.
    pub(crate) fn history(
        &mut self,
        ledger: &ByteLedger,
        key: HistoryKey,
        selected: Pointer,
    ) -> Option<History> {
        let mut reader = HistoryReader::new(ledger, &[(key, selected)]).ok()?;
        for frame in self.frames.take()? {
            reader.take(frame);
        }
        let (_, history) = reader.finish().next()?;
        history.ok()
    }

    /// The execution as published when no queue row answers for it, asking
    /// `authorize` about its recorded parent first; `None` when nothing of it
    /// is published. Records that prove no parent are logged and `None` too,
    /// so no caller can tell them from an unknown execution.
    ///
    /// # Errors
    /// Returns the refusal of `authorize`, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the published
    /// versions contradict each other.
    pub(crate) fn alone(
        self,
        execution: ExecutionId,
        authorize: impl FnOnce(&CardPermissionScope) -> Result<(), WyrdError>,
    ) -> Result<Option<Published>, WyrdError> {
        if let Some(reason) = &self.said.unproven {
            tracing::warn!(execution_id = %execution, reason, "a published execution proves no parent");
            return Ok(None);
        }
        let Some(parent) = &self.said.parent else {
            return Ok(None);
        };
        authorize(parent)?;
        let Some(lifecycle) = self.said.latest()? else {
            return Ok(None);
        };
        Ok(self.said.published(lifecycle, None))
    }
}

/// What the frames of one read are.
enum Frames {
    /// The history of a published end, whose parent is authorized.
    Ended {
        /// The end.
        lifecycle: Box<Lifecycle>,
        /// The history it selects; `None` when its input was never activated.
        reader: Option<Box<(HistoryKey, Pointer, HistoryReader)>>,
    },
    /// Kept as they were stored.
    Open(Option<Vec<HeldFrame>>),
}

/// What one read has taken so far.
struct Rows<'q, A> {
    /// The tenant read.
    tenant: DataTenantId,
    /// Charged for every frame before it is copied.
    ledger: &'q ByteLedger,
    /// Decides whether the recorded parent may be read.
    authorize: A,
    /// What the lifecycle rows said.
    said: Said,
    /// What the frames are, once the lifecycle rows ended.
    frames: Option<Frames>,
    /// The bytes of the frames kept as they were stored.
    kept: u64,
}

impl<'q, A: FnMut(&CardPermissionScope) -> Result<(), WyrdError>> Rows<'q, A> {
    /// Nothing taken yet of an execution of `tenant`.
    fn new(tenant: DataTenantId, ledger: &'q ByteLedger, authorize: A) -> Self {
        Self {
            tenant,
            ledger,
            authorize,
            said: Said::default(),
            frames: None,
            kept: 0,
        }
    }

    /// Take the rows of `batch`.
    ///
    /// # Errors
    /// As [`PublishedReader::read`].
    fn take(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        let versions = LifecycleRows::new(batch).map_err(|error| undecoded(&error))?;
        let frames = FrameRows::new(batch).map_err(|error| undecoded(&error))?;
        for row in 0..batch.num_rows() {
            if frames.present(row) {
                self.frame(&frames, row)?;
            } else {
                self.said.take(self.tenant, batch, &versions, row);
            }
        }
        Ok(())
    }

    /// What the frames are, decided on the first use, when every lifecycle
    /// row was taken.
    ///
    /// # Errors
    /// Returns the refusal of a published end's parent, and a retryable
    /// failure when its history does not fit in memory.
    fn frames(&mut self) -> Result<&mut Frames, WyrdError> {
        if self.frames.is_none() {
            let decided = match self.said.end() {
                None => Frames::Open(Some(Vec::new())),
                Some((parent, key, lifecycle)) => {
                    (self.authorize)(parent)?;
                    let selected = lifecycle.terminal.as_ref().and_then(|end| end.selected);
                    let reader = selected
                        .map(|selected| {
                            HistoryReader::new(self.ledger, &[(key, selected)])
                                .map(|reader| Box::new((key, selected, reader)))
                        })
                        .transpose()
                        .map_err(StateError::from)?;
                    Frames::Ended {
                        lifecycle: Box::new(lifecycle),
                        reader,
                    }
                }
            };
            self.frames = Some(decided);
        }
        self.frames
            .as_mut()
            .ok_or_else(|| WyrdError::internal("no frames were decided"))
    }

    /// Take the frame `row` of `rows` stores.
    ///
    /// Kept frames are bounded by what one history may hold. Past that, or
    /// past the process's memory, none is kept and the exact pair is read by
    /// itself later.
    ///
    /// # Errors
    /// As [`Self::frames`], and a retryable failure when a frame of a
    /// published end does not fit in memory.
    fn frame(&mut self, rows: &FrameRows, row: usize) -> Result<(), WyrdError> {
        let (tenant, ledger, before) = (self.tenant, self.ledger, self.kept);
        let kept = match self.frames()? {
            Frames::Ended { reader, .. } => {
                if let Some((key, _, reader)) = reader.as_deref_mut()
                    && let Some(frame) = rows.frame(*key, row)
                {
                    reader.take(held(frame, ledger)?);
                }
                before
            }
            Frames::Open(None) => before,
            Frames::Open(all @ Some(_)) => {
                let Some(frame) = rows.key(tenant, row).and_then(|key| rows.frame(key, row)) else {
                    return Ok(());
                };
                let kept = before.saturating_add(frame.bytes.len() as u64);
                let fitting = (kept <= Extent::LIMIT.bytes)
                    .then(|| held(frame, ledger).ok())
                    .flatten();
                match (fitting, all.as_mut()) {
                    (Some(frame), Some(all)) => all.push(frame),
                    _ => *all = None,
                }
                kept
            }
        };
        self.kept = kept;
        Ok(())
    }

    /// What was read, once the read ended cleanly.
    ///
    /// Only a winner's outcome leaves here: one its history selected before
    /// something else ended the execution stays private.
    ///
    /// # Errors
    /// As [`PublishedReader::read`].
    fn finish(mut self) -> Result<Found, WyrdError> {
        self.frames()?;
        let (lifecycle, reader) = match self.frames {
            Some(Frames::Ended { lifecycle, reader }) => (lifecycle, reader),
            Some(Frames::Open(frames)) => {
                let said = self.said;
                return Ok(Found::Open(Box::new(Snapshot { said, frames })));
            }
            None => return Ok(Found::Open(Box::default())),
        };
        let history = match reader {
            Some(ended) => {
                let (_, selected, reader) = *ended;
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
        let published = self.said.published(*lifecycle, history);
        let published = published.ok_or_else(|| corrupt("a published end names no parent"))?;
        Ok(Found::Ended(Box::new(published)))
    }
}

/// The integrity failure of published records that contradict each other,
/// logged with its `reason` and answered as unavailable.
fn corrupt(reason: &str) -> WyrdError {
    StateError::Corrupt(reason.to_owned()).into()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, LargeBinaryArray, StringArray};
    use wyrd_spec::ids::VerificationResultId;

    use super::*;

    /// Every column of [`statement`] but the payload, as one row of a direct
    /// winner fills it.
    ///
    /// # Panics
    /// Panics when a value does not serialize.
    fn winner(execution: ExecutionId) -> Vec<(&'static str, Option<String>)> {
        let text = |value: &str| Some(value.to_owned());
        let epoch = || text("1970-01-01T00:00:00Z");
        vec![
            ("execution_id", Some(execution.to_string())),
            ("admission_at", epoch()),
            ("input_digest", Some("02".repeat(32))),
            ("lifecycle_version", text("1")),
            ("origin", text("direct")),
            ("status", text("completed")),
            ("accepted_revision", text("1")),
            ("accepted_digest", Some("01".repeat(32))),
            ("disposition", text("result")),
            ("error_code", None),
            ("error_message", None),
            (
                "result_id",
                Some(VerificationResultId::new_v7().to_string()),
            ),
            ("verdict", text("passed")),
            ("started_at", epoch()),
            ("ended_at", epoch()),
            ("run_id", None),
            ("verifier_card_uid", Some(uuid::Uuid::now_v7().to_string())),
            ("group_id", None),
            ("binding_id", None),
            ("subject_card_uid", Some(uuid::Uuid::now_v7().to_string())),
            ("subject_kind", text("Service")),
            ("subject_name", text("published")),
            ("format", None),
            ("sequence", None),
            ("digest", None),
            ("predecessor_digest", None),
            ("facts", None),
            ("ordinal", None),
            ("frames", None),
        ]
    }

    /// `row` with `column` holding `value`.
    ///
    /// # Panics
    /// Panics when there is no such column.
    fn with(
        mut row: Vec<(&'static str, Option<String>)>,
        column: &str,
        value: Option<&str>,
    ) -> Vec<(&'static str, Option<String>)> {
        let at = row.iter().position(|(name, _)| *name == column);
        row[at.expect("a column of the statement")].1 = value.map(str::to_owned);
        row
    }

    /// What a reader allowed every parent, as an administrator is, finds in
    /// the published `rows`, and how often it was asked about one.
    ///
    /// # Panics
    /// Panics when the rows do not make a batch.
    fn found(rows: &[Vec<(&'static str, Option<String>)>]) -> (Result<Found, WyrdError>, usize) {
        let ledger = ByteLedger::new(u64::MAX);
        let mut asked = 0;
        let mut read = Rows::new(
            DataTenantId::new_v7(),
            &ledger,
            |_: &CardPermissionScope| {
                asked += 1;
                Ok(())
            },
        );
        let mut taken = Ok(());
        if let Some(first) = rows.first() {
            let columns = first.iter().enumerate().map(|(at, (name, _))| {
                let values = rows.iter().map(|row| row[at].1.clone());
                (*name, Arc::new(values.collect::<StringArray>()) as ArrayRef)
            });
            let payload = Arc::new(LargeBinaryArray::from(vec![None; rows.len()])) as ArrayRef;
            let batch = RecordBatch::try_from_iter(columns.chain([(DATA, payload)]));
            taken = read.take(&batch.expect("one batch"));
        }
        let found = taken.and_then(|()| read.finish());
        (found, asked)
    }

    /// A published winner none of whose selected frames is visible, as when a
    /// direct outcome was lost but its summary was not, is unavailable, never
    /// served without its detail.
    ///
    /// # Panics
    /// Panics when it is served or refused as anything else.
    #[test]
    fn a_winner_without_its_history_is_unavailable() {
        let (found, asked) = found(&[winner(ExecutionId::new_v7())]);
        let refused = found.err().expect("no detail, no answer");
        assert_eq!(refused.code(), "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE");
        assert_eq!(asked, 1, "its proven parent is asked about once");
    }

    /// A published execution whose parent is missing, malformed or not the
    /// same in every version is what an execution nobody recorded is, even to
    /// an administrator, who is never asked about it. One that contradicts
    /// itself under a proven parent is unavailable instead.
    ///
    /// # Panics
    /// Panics when a reader could tell it from an unknown execution, or a
    /// contradiction is hidden or served.
    #[test]
    fn an_unprovable_parent_is_an_unknown_execution() {
        let execution = ExecutionId::new_v7();
        let row = winner(execution);
        let other = uuid::Uuid::now_v7().to_string();
        let later = with(row.clone(), "lifecycle_version", Some("2"));
        for rows in [
            vec![],
            vec![with(row.clone(), "subject_kind", None)],
            vec![with(row.clone(), "subject_name", None)],
            vec![with(row.clone(), "subject_card_uid", None)],
            vec![with(row.clone(), "subject_kind", Some("Nothing"))],
            vec![with(row.clone(), "subject_name", Some("Not A Name"))],
            vec![with(row.clone(), "subject_card_uid", Some("not-a-uid"))],
            vec![
                row.clone(),
                with(row.clone(), "subject_card_uid", Some(&other)),
            ],
        ] {
            let (read, asked) = found(&rows);
            let Ok(Found::Open(snapshot)) = read else {
                panic!("an unprovable parent is served or told apart: {rows:?}");
            };
            let mut admitted = 0;
            let alone = snapshot.alone(execution, |_| {
                admitted += 1;
                Ok(())
            });
            assert!(matches!(alone, Ok(None)), "{rows:?}");
            assert_eq!((asked, admitted), (0, 0), "{rows:?}");
        }

        let (read, _) = found(&[row, later]);
        let Ok(Found::Open(snapshot)) = read else {
            panic!("two ends are not one");
        };
        let refused = snapshot.alone(execution, |_| Ok(())).err();
        assert_eq!(
            refused.expect("two ends are refused").code(),
            "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
        );
    }
}
