//! A group's sources: published lifecycle versions and the stored history
//! they name, read in one statement.
//!
//! The lifecycle rows discover the group's executions, whatever became of
//! them; a history row names no group. The headers of their stored revisions
//! follow and say, without a payload, which inputs are whole before the
//! cutoff and whether everything a winner selected is visible. A private
//! candidate appears as nothing but a header no published version selects.
//!
//! A supplied input counts from its own ingest, whatever the queue later
//! decides and however late that is published. So the inputs of the sources'
//! subjects that no lifecycle names yet are read too, and only their payloads
//! say which group each was supplied to. Otherwise only a declared input-key
//! order reads payloads: the ordered source's inputs. Payloads come last.

use std::collections::BTreeMap;

use arrow::array::RecordBatch;
use bifrost_oracle::oracle::verification::{FrameRows, LifecycleRows};
use bifrost_oracle::tables::verification::DATA;
use chrono::{DateTime, Utc};
use serde_json::Value;
use vala_verify_history::{
    Disposition, HistoryError, HistoryKey, HistoryReader, Lifecycle, Parent, Pointer, Source,
    Terminal, latest,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::verification::state::ExecutionIdentity;
use wyrd_sql::queries::verifier_executions::DueGroup;

use super::{GroupPollError, Sources, Visible, column, instant, malformed, times};
use crate::drift::ObservationWindow;
use crate::history::HISTORY_TABLE;
use crate::inputs::Payloads;
use crate::published::{EXECUTIONS_TABLE, absent};

/// The lifecycle columns a version is decoded from, with its source tuple.
pub(super) const LIFECYCLE: &str = "lifecycle_version, status, accepted_revision, accepted_digest, \
     disposition, error_code, error_message, result_id, verdict, started_at, ended_at, \
     verifier_card_uid, subject_card_uid, subject_kind, subject_name";

/// The header columns a frame is decoded from, with the payload's.
pub(super) const FRAME: &str =
    "kind, format, sequence, digest, predecessor_digest, facts, ordinal, frames";

/// The one statement reading `due`'s sources: every published version of its
/// executions, then the header of every wholly stored revision of theirs and
/// of every input of the same subjects no lifecycle names, an input's only
/// when all of it was ingested before the cutoff, then the frames of those
/// unnamed inputs and, for an input-key order, of the ordered source's.
/// `at` is the earliest ingest of a row or revision.
// ponytail: reads every revision header of the group's history, growing with
// it, and the execution IDs of its subjects' inputs and lifecycles, growing
// with theirs; a group column on the history would leave the first alone.
pub(super) fn statement(sources: &Sources, due: &DueGroup) -> String {
    let executions = format!("bifrost.verification.{EXECUTIONS_TABLE}");
    let history = format!("bifrost.verification.{HISTORY_TABLE}");
    let group = format!(
        "group_id = {}",
        ObservationWindow::text(due.group_id.as_str())
    );
    let before = format!(
        "wyrd_ingested_at < {}",
        ObservationWindow::instant(due.due_at)
    );
    let eligible = &sources.eligible;
    let cards: Vec<_> = sources
        .tuples
        .iter()
        .map(|(card, _)| ObservationWindow::text(card))
        .collect();
    let parents = if cards.is_empty() {
        "false".to_owned()
    } else {
        format!("subject_card_uid IN ({})", cards.join(", "))
    };
    let supplied = format!("{parents} AND sequence = 0 AND {before}");
    let unnamed = format!(
        "SELECT execution_id FROM {history} WHERE {supplied} \
         AND execution_id NOT IN (SELECT execution_id FROM {executions} WHERE {parents})"
    );
    let (no_lifecycle, no_frame) = (absent(LIFECYCLE), absent(FRAME));
    let header = format!(
        "SELECT 1 AS part, execution_id, admission_at, input_digest, \
         MIN(wyrd_ingested_at) AS at, {no_lifecycle}, \
         kind, format, sequence, digest, predecessor_digest, facts, 0 AS ordinal, frames, \
         CAST(NULL AS BYTEA) AS {DATA} FROM {history}"
    );
    let whole = "GROUP BY execution_id, admission_at, input_digest, kind, format, sequence, \
         digest, predecessor_digest, facts, frames HAVING COUNT(DISTINCT ordinal) = frames";
    let frames = format!(
        "SELECT 2 AS part, execution_id, admission_at, input_digest, \
         wyrd_ingested_at AS at, {no_lifecycle}, {FRAME}, {DATA} FROM {history}"
    );
    let mut statement = format!(
        "SELECT 0 AS part, execution_id, admission_at, input_digest, wyrd_ingested_at AS at, \
         {LIFECYCLE}, {no_frame}, CAST(NULL AS BYTEA) AS {DATA} \
         FROM {executions} WHERE {eligible} AND {group} \
         UNION ALL \
         {header} WHERE {parents} AND (sequence > 0 OR {before}) \
         AND execution_id IN (SELECT execution_id FROM {executions} WHERE {eligible} AND {group}) \
         {whole} \
         UNION ALL \
         {header} WHERE {supplied} AND execution_id IN ({unnamed}) {whole} \
         UNION ALL \
         {frames} WHERE {supplied} AND execution_id IN ({unnamed})"
    );
    let ordered = sources.order.as_ref().map(|order| {
        let (card, verifier) = &sources.tuples[order.tuple];
        format!(
            " UNION ALL \
             {frames} WHERE sequence = 0 AND {before} AND subject_card_uid = {} \
             AND execution_id IN (SELECT execution_id FROM {executions} \
             WHERE {eligible} AND {group} AND verifier_card_uid = {})",
            ObservationWindow::text(card),
            ObservationWindow::text(verifier),
        )
    });
    statement.extend(ordered);
    statement.push_str(" ORDER BY part");
    statement
}

/// One source execution as its published versions name it.
struct Named {
    /// Where its history is stored.
    key: HistoryKey,
    /// Index into [`Sources::tuples`].
    tuple: usize,
    /// Each distinct version seen.
    versions: Vec<Lifecycle>,
    /// The earliest ingest of a winning version.
    won_at: Option<DateTime<Utc>>,
    /// Whether its records contradict each other.
    contradicted: bool,
}

/// One wholly stored revision.
struct Stored {
    /// Its revision and claimed digest.
    pointer: Pointer,
    /// What it follows; `None` for an input.
    parent: Option<Parent>,
    /// Its earliest ingest.
    at: DateTime<Utc>,
}

/// What one group read has taken so far.
pub(super) struct Evidence<'s> {
    /// The tenant read.
    tenant: DataTenantId,
    /// The binding's sources.
    sources: &'s Sources,
    /// The group read, with its exclusive cutoff.
    due: &'s DueGroup,
    /// Charged for every input payload held.
    ledger: &'s ByteLedger,
    /// The group's executions.
    named: BTreeMap<ExecutionId, Named>,
    /// Their stored revisions, siblings together.
    stored: BTreeMap<(ExecutionId, i64), Vec<Stored>>,
    /// The stored inputs of executions no lifecycle names, of any group, by
    /// execution and admission instant.
    unnamed: BTreeMap<(ExecutionId, DateTime<Utc>), Vec<Stored>>,
    /// Folds those and the ordered source's inputs, from the first payload on.
    folding: Option<HistoryReader>,
    /// Rows taken.
    pub(super) rows: usize,
}

impl<'s> Evidence<'s> {
    /// Nothing taken yet of `due` of `tenant`.
    pub(super) const fn new(
        tenant: DataTenantId,
        sources: &'s Sources,
        due: &'s DueGroup,
        ledger: &'s ByteLedger,
    ) -> Self {
        Self {
            tenant,
            sources,
            due,
            ledger,
            named: BTreeMap::new(),
            stored: BTreeMap::new(),
            unnamed: BTreeMap::new(),
            folding: None,
            rows: 0,
        }
    }

    /// Take the rows of `batch`, which come in the order [`statement`] reads.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when a column is absent or not of its
    /// type, or an ordered input does not fit in memory.
    pub(super) fn take(&mut self, batch: &RecordBatch) -> Result<(), GroupPollError> {
        let versions = LifecycleRows::new(batch).map_err(malformed)?;
        let frames = FrameRows::new(batch).map_err(malformed)?;
        let times = times(batch, "at")?;
        let payloads = column(batch, DATA)?;
        self.rows += batch.num_rows();
        for row in 0..batch.num_rows() {
            let at = instant(times, row)?;
            if !frames.present(row) {
                self.version(batch, &versions, row, at)?;
                continue;
            }
            let Some(key) = frames.key(self.tenant, row) else {
                continue;
            };
            let known = self.named.get(&key.execution).map(|named| named.key);
            if known.is_some_and(|known| known != key) {
                continue;
            }
            let Some(frame) = frames.frame(key, row) else {
                continue;
            };
            if payloads.is_valid(row) {
                if self.folding.is_none() {
                    let reader = HistoryReader::new(self.ledger, &self.folded());
                    self.folding = Some(reader.map_err(malformed)?);
                }
                if let Some(reader) = &mut self.folding {
                    reader.push(frame);
                }
                continue;
            }
            let stored = Stored {
                pointer: frame.header.pointer,
                parent: frame.header.parent,
                at,
            };
            if known.is_none() {
                if stored.parent.is_none() {
                    let input = (key.execution, key.admission_at);
                    self.unnamed.entry(input).or_default().push(stored);
                }
                continue;
            }
            self.stored
                .entry((key.execution, stored.pointer.revision))
                .or_default()
                .push(stored);
        }
        Ok(())
    }

    /// Take lifecycle `row` of `batch`, ingested at `at`; a row of no source
    /// tuple or execution is dropped.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when a tuple column is absent.
    fn version(
        &mut self,
        batch: &RecordBatch,
        rows: &LifecycleRows,
        row: usize,
        at: DateTime<Utc>,
    ) -> Result<(), GroupPollError> {
        let (Some(tuple), Some(key)) =
            (self.sources.tuple(batch, row)?, rows.key(self.tenant, row))
        else {
            return Ok(());
        };
        let named = self.named.entry(key.execution).or_insert_with(|| Named {
            key,
            tuple,
            versions: Vec::new(),
            won_at: None,
            contradicted: false,
        });
        let version = rows.lifecycle(row);
        named.contradicted |= named.key != key || named.tuple != tuple || version.is_none();
        if let Some(version) = version {
            if won(&version).is_some() {
                named.won_at = Some(named.won_at.map_or(at, |known| known.min(at)));
            }
            if !named.versions.contains(&version) {
                named.versions.push(version);
            }
        }
        Ok(())
    }

    /// The input of `named`, the one its versions name when they name one.
    fn input(&self, named: &Named) -> Option<&Stored> {
        let digest = named.versions.iter().find_map(|version| version.input);
        self.stored
            .get(&(named.key.execution, 0))?
            .iter()
            .filter(|stored| digest.is_none_or(|digest| digest == stored.pointer.digest))
            .min_by_key(|stored| stored.at)
    }

    /// The input of each execution whose payload is read: the unnamed ones
    /// and those the declared order reads.
    fn folded(&self) -> Vec<(HistoryKey, Pointer)> {
        let tuple = self.sources.order.as_ref().map(|order| order.tuple);
        let ordered = self
            .named
            .values()
            .filter(|named| Some(named.tuple) == tuple)
            .filter_map(|named| Some((named.key, self.input(named)?.pointer)));
        let unnamed = self
            .unnamed
            .iter()
            .filter_map(|(&(execution, admission_at), stored)| {
                let key = HistoryKey {
                    tenant: self.tenant,
                    execution,
                    admission_at,
                };
                Some((key, first(stored)?.pointer))
            });
        ordered.chain(unnamed).collect()
    }

    /// The source tuple an execution admitted with `identity` belongs to;
    /// `None` when it is of another group, owner or source.
    fn tuple(&self, identity: &ExecutionIdentity) -> Option<usize> {
        if identity.group_id.as_ref() != Some(&self.due.group_id)
            || identity.owner_card_uid.as_ref() != Some(&self.due.owner_card_uid)
        {
            return None;
        }
        let card = identity.subject.uid.as_ref()?.as_str();
        let verifier = identity.verifier.uid.as_ref()?.as_str();
        let mut tuples = self.sources.tuples.iter();
        tuples.position(|(known, by)| known == card && by == verifier)
    }

    /// Whether every revision from `selected` down to `input` is stored.
    fn whole(&self, execution: ExecutionId, selected: Pointer, input: Pointer) -> bool {
        let mut wanted = selected;
        while wanted.revision > 0 {
            let parent = self
                .stored
                .get(&(execution, wanted.revision))
                .and_then(|siblings| siblings.iter().find(|stored| stored.pointer == wanted))
                .and_then(|stored| stored.parent)
                .filter(|parent| parent.input == input.digest);
            let Some(parent) = parent else {
                return false;
            };
            wanted = Pointer {
                revision: wanted.revision - 1,
                digest: parent.predecessor,
            };
        }
        wanted == input
    }

    /// The group's visible rows and each ordered execution's declared key,
    /// once the read ended.
    ///
    /// An input no lifecycle names is listed without a result, unless it was
    /// submitted under a key. A winner
    /// ingested before the cutoff counts at its first ingest. One
    /// whose selected history is not all visible, and an execution whose
    /// records contradict each other, are left unfinished.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when an ordered input does not fit in
    /// memory and [`GroupPollError::Incomplete`] when one cannot be used.
    pub(super) fn finish(
        mut self,
    ) -> Result<(Visible, BTreeMap<ExecutionId, Value>), GroupPollError> {
        let mut visible = Visible::default();
        let mut named = std::mem::take(&mut self.named);
        for (&execution, named) in &mut named {
            let current = latest(&mut named.versions, |version| version).map(Option::<&_>::cloned);
            let (Ok(Some(current)), false) = (current, named.contradicted) else {
                tracing::warn!(execution_id = %execution, "a group source's published versions contradict each other");
                visible.unfinished.insert(execution);
                continue;
            };
            let input = self.input(named);
            if let Some(input) = input {
                visible.input(named.tuple, execution, input.at, named.key.admission_at);
            }
            if let (Some((selected, result)), Some(at)) = (won(&current), named.won_at)
                && at < self.due.due_at
            {
                visible.result(
                    result.result_id,
                    named.tuple,
                    execution,
                    at,
                    result.started_at,
                );
                if !input.is_some_and(|input| self.whole(execution, selected, input.pointer)) {
                    visible.unfinished.insert(execution);
                }
            }
        }
        let keys = self.keys(&mut visible)?;
        Ok((visible, keys))
    }

    // ponytail: ordering by a value inside a chained group's list would need
    // its own sources' inputs, a second read; add it when a Verifier orders by one.
    /// The declared key of every ordered input holding one, once each
    /// unnamed input of this group is recorded in `visible`.
    ///
    /// An unnamed input that cannot be used names no group, so it is logged
    /// and left out; its lifecycle will say whose it is. A keyed
    /// submission's is left out too: only a lifecycle tells the attempt that
    /// was admitted from the key's repeated, conflicting and lost ones.
    /// A source that is itself a group execution was admitted with a
    /// selection and no input, so it has none and keeps the default order.
    ///
    /// # Errors
    /// As [`Self::finish`].
    fn keys(
        &mut self,
        visible: &mut Visible,
    ) -> Result<BTreeMap<ExecutionId, Value>, GroupPollError> {
        let mut keys = BTreeMap::new();
        let Some(reader) = self.folding.take() else {
            return Ok(keys);
        };
        let order = match &self.sources.order {
            Some(order) => Some((order, order.slot.1.parse().map_err(malformed)?.field)),
            None => None,
        };
        for (key, history) in reader.finish() {
            let unnamed = self.unnamed.get(&(key.execution, key.admission_at));
            let unnamed = unnamed.and_then(|stored| first(stored));
            let history = match history {
                Ok(history) => history,
                Err(error @ HistoryError::Pressure(_)) => return Err(malformed(error)),
                Err(error) => {
                    tracing::warn!(execution_id = %key.execution, %error, "a group source's input cannot be used");
                    if unnamed.is_some() {
                        continue;
                    }
                    return Err(GroupPollError::Incomplete(vec![key.execution]));
                }
            };
            if let Some(input) = unnamed {
                if let Some(Source::Submission(submitted)) = &history.admission.source
                    && submitted.idempotency_key.is_some()
                {
                    continue;
                }
                let Some(tuple) = self.tuple(&history.admission.identity) else {
                    continue;
                };
                visible.input(tuple, key.execution, input.at, key.admission_at);
                if order.as_ref().is_none_or(|(order, _)| order.tuple != tuple) {
                    continue;
                }
            }
            let Some((order, field)) = &order else {
                continue;
            };
            let mut payloads = Payloads::default();
            let inputs = serde_json::to_value(&history.admission.inputs).map_err(malformed)?;
            payloads.inputs.insert(key.execution, inputs);
            if let Some(found) = order.key(&payloads.value(key.execution, field)) {
                keys.insert(key.execution, found.clone());
            }
        }
        Ok(keys)
    }
}

/// The earliest ingested of `stored`.
fn first(stored: &[Stored]) -> Option<&Stored> {
    stored.iter().min_by_key(|stored| stored.at)
}

/// The revision a winning `version` ended at and its result; `None` for any
/// other version.
pub(super) fn won(version: &Lifecycle) -> Option<(Pointer, vala_verify_history::Won)> {
    match version.terminal.as_ref()? {
        Terminal {
            selected: Some(selected),
            disposition: Disposition::Won(won),
        } => Some((*selected, *won)),
        _ => None,
    }
}

/// Selection from the decoded rows of one read, which the grouped journeys
/// prove against stored ones.
#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, LargeBinaryArray, StringArray, TimestampMicrosecondArray};
    use chrono::TimeDelta;
    use serde_json::json;
    use uuid::Uuid;
    use vala_verify_history::{Admission, Candidate, Chain, Fact, Facts, SourceRef, Submitted};
    use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind};
    use wyrd_runtime::{AcceptedAuthority, PermissionSet};
    use wyrd_spec::ids::{BindingId, CardUid, GroupId, SlotName, VerificationResultId};
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::verification::GroupEndSettings;

    use super::*;

    /// Every text column of a read, in the order [`Rows`] fills them.
    const COLUMNS: [&str; 25] = [
        "execution_id",
        "admission_at",
        "input_digest",
        "lifecycle_version",
        "status",
        "accepted_revision",
        "accepted_digest",
        "disposition",
        "error_code",
        "error_message",
        "result_id",
        "verdict",
        "started_at",
        "ended_at",
        "verifier_card_uid",
        "subject_card_uid",
        "subject_kind",
        "subject_name",
        "kind",
        "format",
        "sequence",
        "digest",
        "predecessor_digest",
        "facts",
        "ordinal",
    ];

    /// The exclusive cutoff of every fixture group, in seconds.
    const DUE: i64 = 100;

    /// `seconds` after the epoch.
    ///
    /// # Panics
    /// Never: every fixture instant is in range.
    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + TimeDelta::seconds(seconds)
    }

    /// One returned row: its text by column, its ingest and its payload.
    type Row = (
        BTreeMap<&'static str, String>,
        DateTime<Utc>,
        Option<Vec<u8>>,
    );

    /// A due group over one source binding and the rows its read returns.
    struct Rows {
        /// The tenant.
        tenant: DataTenantId,
        /// The due group.
        due: DueGroup,
        /// What its read returns.
        returned: Vec<Row>,
    }

    impl Rows {
        /// No rows, for a Verifier reading the input twice and the outcome
        /// once, its lists in `order` when it declares one.
        ///
        /// # Panics
        /// Panics when the settings do not decode.
        fn new(order: Option<&str>) -> Self {
            let [card_uid, verifier, group, owner] =
                [(); 4].map(|()| CardUid::from_uuid(Uuid::now_v7()).expect("invariant: a v7 UUID"));
            let source = |reference: &str| {
                json!({
                    "reference": reference,
                    "subject_occurrence_key": "agent",
                    "card_uid": card_uid,
                    "verifier_card_uid": verifier,
                })
            };
            let settings: GroupEndSettings = serde_json::from_value(json!({
                "after": "1h",
                "sources": {
                    "answered": source("verifiers.chat.requirements.answered.outcome"),
                    "again": source("verifiers.chat.inputs.turn"),
                    "turns": source("verifiers.chat.inputs.turn"),
                },
                "order_by": order,
            }))
            .expect("group settings");
            Self {
                tenant: DataTenantId::new_v7(),
                due: DueGroup {
                    binding_id: BindingId::new_v7(),
                    group_id: GroupId::new("conversation").expect("a group"),
                    due_at: at(DUE),
                    owner_card_uid: owner,
                    verifier_card_uid: group,
                    card_uid,
                    subject: None,
                    settings,
                    owner: None,
                    active: true,
                    overdue: false,
                    generation: Uuid::now_v7(),
                },
                returned: Vec::new(),
            }
        }

        /// An execution admitted at `admitted` seconds whose `turn` is
        /// numbered `turn`, with nothing of it visible yet.
        ///
        /// # Panics
        /// Panics when its input does not encode.
        fn execution(&self, admitted: i64, turn: i64) -> Candidate {
            self.supplied(admitted, turn, self.due.group_id.as_str())
        }

        /// As [`Self::execution`], supplied to `group`.
        ///
        /// # Panics
        /// As [`Self::execution`].
        fn supplied(&self, admitted: i64, turn: i64, group: &str) -> Candidate {
            self.submitted(admitted, turn, group, None)
        }

        /// As [`Self::supplied`], submitted by a caller under `key` when set.
        ///
        /// # Panics
        /// As [`Self::execution`].
        fn submitted(&self, admitted: i64, turn: i64, group: &str, key: Option<&str>) -> Candidate {
            let card = |name: &str, uid: &CardUid| -> CardRef {
                serde_json::from_value(
                    json!({"kind": "Verifier", "name": name, "version": "1.0.0", "uid": uid}),
                )
                .expect("a Card reference")
            };
            let source = &self.due.settings.sources[&slot("turns")];
            let caller = Principal::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalKind::Service,
                self.tenant,
                PermissionSet::default(),
            );
            let admission = Admission {
                identity: ExecutionIdentity {
                    verifier: card("chat", &source.verifier_card_uid),
                    subject: card("subject", &source.card_uid),
                    deployment_environment: None,
                    group_id: Some(GroupId::new(group).expect("a group")),
                    owner_card_uid: Some(self.due.owner_card_uid.clone()),
                },
                inputs: serde_json::from_value(
                    json!({"turn": {"kind": "json", "value": {"turn": turn}}}),
                )
                .expect("inputs"),
                routes: BTreeMap::new(),
                source: Some(Source::Submission(Box::new(Submitted {
                    idempotency_key: key.map(str::to_owned),
                    request_sha256: None,
                    authority: AcceptedAuthority::new(&caller, &[]).expect("an authority"),
                }))),
            };
            let key = HistoryKey {
                tenant: self.tenant,
                execution: ExecutionId::new_v7(),
                admission_at: at(admitted),
            };
            Candidate::input(key, &admission, &ByteLedger::new(u64::MAX)).expect("an input")
        }

        /// Add the header of `revision`, wholly stored at `seconds`, and its
        /// payload when the read orders by it.
        fn header(&mut self, revision: &Candidate, seconds: i64, payload: bool) {
            for frame in revision.frames() {
                let header = frame.header;
                let mut row = BTreeMap::from([
                    ("execution_id", header.key.execution.to_string()),
                    ("admission_at", header.key.admission_at.to_rfc3339()),
                    (
                        "kind",
                        header.parent.map_or("input", |_| "progress").to_owned(),
                    ),
                    ("format", header.format.to_string()),
                    ("sequence", header.pointer.revision.to_string()),
                    ("digest", header.pointer.digest.to_string()),
                    ("facts", header.facts.to_string()),
                    ("ordinal", frame.ordinal.to_string()),
                ]);
                if let Some(parent) = header.parent {
                    row.insert("predecessor_digest", parent.predecessor.to_string());
                    row.insert("input_digest", parent.input.to_string());
                }
                let bytes = payload.then(|| frame.bytes.into_owned());
                self.returned.push((row, at(seconds), bytes));
            }
        }

        /// The columns of a lifecycle version of the execution of `input`.
        fn lifecycle(&self, input: &Candidate, version: i64) -> BTreeMap<&'static str, String> {
            let key = input.chain().key();
            let source = &self.due.settings.sources[&slot("turns")];
            BTreeMap::from([
                ("execution_id", key.execution.to_string()),
                ("admission_at", key.admission_at.to_rfc3339()),
                ("lifecycle_version", version.to_string()),
                ("status", "pending".to_owned()),
                ("input_digest", input.pointer().digest.to_string()),
                ("verifier_card_uid", source.verifier_card_uid.to_string()),
                ("subject_card_uid", source.card_uid.to_string()),
                ("subject_kind", "Agent".to_owned()),
                ("subject_name", "assistant".to_owned()),
            ])
        }

        /// Add the admission of the execution of `input`, ingested at
        /// `seconds`.
        fn admitted(&mut self, input: &Candidate, seconds: i64) {
            let row = self.lifecycle(input, 1);
            self.returned.push((row, at(seconds), None));
        }

        /// Add the refusal of the execution of `input`, which selected
        /// nothing, ingested at `seconds`.
        fn refused(&mut self, input: &Candidate, seconds: i64) {
            let mut row = self.lifecycle(input, 1);
            row.remove("input_digest");
            row.extend([
                ("status", "errored".to_owned()),
                ("disposition", "error".to_owned()),
                ("error_code", "WYRD_VERIFICATION_429_QUEUE_FULL".to_owned()),
                ("error_message", "full".to_owned()),
            ]);
            self.returned.push((row, at(seconds), None));
        }

        /// Add the version that won with `result` at revision `end` of the
        /// execution of `input`, ingested at `seconds`.
        fn won(
            &mut self,
            input: &Candidate,
            end: Pointer,
            result: VerificationResultId,
            seconds: i64,
        ) {
            let mut row = self.lifecycle(input, 2);
            row.extend([
                ("status", "completed".to_owned()),
                ("accepted_revision", end.revision.to_string()),
                ("accepted_digest", end.digest.to_string()),
                ("disposition", "result".to_owned()),
                ("result_id", result.to_string()),
                ("verdict", "passed".to_owned()),
                ("started_at", at(1).to_rfc3339()),
                ("ended_at", at(2).to_rfc3339()),
            ]);
            self.returned.push((row, at(seconds), None));
        }

        /// The executions each slot lists, in list order, over these rows
        /// each read in its own batch.
        ///
        /// # Errors
        /// As the read's own.
        ///
        /// # Panics
        /// Panics when the rows do not make a batch.
        fn select(&self) -> Result<BTreeMap<SlotName, Vec<SourceRef>>, GroupPollError> {
            let owner = self.due.owner_card_uid.to_string();
            let sources = Sources::new(&self.due.settings, &owner)?;
            let ledger = ByteLedger::new(u64::MAX);
            let mut evidence = Evidence::new(self.tenant, &sources, &self.due, &ledger);
            for (row, seconds, payload) in &self.returned {
                let text = COLUMNS.map(|name| {
                    let cell = StringArray::from(vec![row.get(name).cloned()]);
                    (name, Arc::new(cell) as ArrayRef)
                });
                let frames = row.contains_key("sequence").then_some("1");
                let ingest = TimestampMicrosecondArray::from(vec![seconds.timestamp_micros()]);
                let batch = RecordBatch::try_from_iter_with_nullable(
                    text.into_iter()
                        .chain([
                            ("frames", Arc::new(StringArray::from(vec![frames])) as _),
                            ("at", Arc::new(ingest) as _),
                            (
                                DATA,
                                Arc::new(LargeBinaryArray::from(vec![payload.as_deref()])) as _,
                            ),
                        ])
                        .map(|(name, column)| (name, column, true)),
                );
                evidence.take(&batch.expect("one row"))?;
            }
            let rows = evidence.rows;
            let (visible, mut keys) = evidence.finish()?;
            visible.observe(rows)?;
            let mut lists = visible.lists(&sources);
            if let Some(order) = &sources.order {
                let list = &mut lists[order.tuple];
                let keys = list.iter().map(|(id, _)| keys.remove(id)).collect();
                order.sort(list, keys);
            }
            let selector = visible.selector(&sources, &self.due, &lists);
            let slots = selector.slots.into_iter();
            Ok(slots
                .map(|(slot, selection)| (slot, selection.executions))
                .collect())
        }

        /// The one list every slot holds.
        ///
        /// # Panics
        /// Panics when the read fails or two slots of the one source differ.
        fn list(&self) -> Vec<(ExecutionId, Option<VerificationResultId>)> {
            let slots = self.select().expect("a selection");
            assert_eq!(slots.len(), 3, "{slots:?}");
            assert_eq!(slots[&slot("again")], slots[&slot("turns")]);
            assert_eq!(slots[&slot("answered")], slots[&slot("turns")]);
            slots[&slot("turns")]
                .iter()
                .map(|source| (source.execution_id, source.result_id))
                .collect()
        }

        /// The executions an incomplete read names.
        ///
        /// # Panics
        /// Panics when the read is anything else.
        fn incomplete(&self) -> Vec<ExecutionId> {
            match self.select() {
                Err(GroupPollError::Incomplete(executions)) => executions,
                other => panic!("an incomplete read: {other:?}"),
            }
        }
    }

    /// The slot called `name`.
    ///
    /// # Panics
    /// Panics when it is no slot name.
    fn slot(name: &str) -> SlotName {
        SlotName::new(name).expect("a slot")
    }

    /// The execution `revision` belongs to.
    fn id(revision: &Candidate) -> ExecutionId {
        revision.chain().key().execution
    }

    /// The revision after `parent`, waiting for `waiting`.
    ///
    /// # Panics
    /// Panics when it does not encode.
    fn next(parent: &Chain, waiting: &str) -> Candidate {
        let mut facts = Facts::new(&ByteLedger::new(u64::MAX));
        let waiting = Fact::Waiting(Cow::Owned(std::iter::once(slot(waiting)).collect()));
        assert!(facts.capture_if(&waiting, |_, _| true));
        parent.next(facts).expect("a revision")
    }

    /// Every slot of one source lists the same executions in admission order,
    /// whatever became of each: one still running and one refused after its
    /// input was staged keep their input beside no result, and a winner keeps
    /// its own. A private revision no published version selects adds nothing.
    ///
    /// # Panics
    /// Panics when a slot lists other executions, order or results.
    #[test]
    fn every_supplied_input_is_listed_whatever_became_of_it() {
        let mut rows = Rows::new(None);
        let [late, refused, won] =
            [(30, 0), (20, 1), (10, 2)].map(|(at, turn)| rows.execution(at, turn));
        let end = next(&won.chain(), "answer");
        let private = next(&late.chain(), "answer");
        let result = VerificationResultId::new_v7();
        rows.admitted(&late, 31);
        rows.refused(&refused, 90);
        rows.won(&won, end.pointer(), result, 40);
        for revision in [&late, &refused, &won, &end, &private] {
            rows.header(revision, 35, false);
        }
        assert_eq!(
            rows.list(),
            [
                (id(&won), Some(result)),
                (id(&refused), None),
                (id(&late), None)
            ]
        );
    }

    /// An input no lifecycle names yet is listed without a result, in the
    /// declared order when there is one, and one supplied to another group or
    /// stored only in part is not.
    ///
    /// # Panics
    /// Panics when the lists hold anything else.
    #[test]
    fn an_input_counts_before_any_lifecycle_names_it() {
        for (order, expected) in [(None, [0, 1]), (Some("inputs.turns.turn"), [1, 0])] {
            let mut rows = Rows::new(order);
            let inputs = [(10, 9), (20, 5)].map(|(at, turn)| rows.execution(at, turn));
            let elsewhere = rows.supplied(15, 1, "another");
            let partial = rows.execution(16, 1);
            rows.admitted(&inputs[0], 40);
            for input in inputs.iter().chain([&elsewhere]) {
                rows.header(input, 35, false);
            }
            for input in [&inputs[1], &elsewhere, &partial] {
                rows.header(input, 35, true);
            }
            if order.is_some() {
                rows.header(&inputs[0], 35, true);
            }
            assert_eq!(
                rows.list(),
                expected.map(|place| (id(&inputs[place]), None)),
                "{order:?}"
            );
        }
    }

    /// Of a key's staged attempts only the published ones count, each once at
    /// its own first ingest: the admitted one, a supplied one refused in its
    /// place, and the one a reused key admits later, which leaves the earlier
    /// standing. Repeated, conflicting and lost attempts are staged and never
    /// published, and a refusal that supplied nothing has no input to count.
    ///
    /// # Panics
    /// Panics when any other attempt is listed or a published one is not.
    #[test]
    fn a_keyed_input_counts_only_once_its_execution_is_published() {
        for order in [None, Some("inputs.turns.turn")] {
            let mut rows = Rows::new(order);
            let group = rows.due.group_id.to_string();
            let keyed = |admitted, turn| rows.submitted(admitted, turn, &group, Some("retry-1"));
            let [admitted, repeated, conflicting, refused, reused, unsupplied] =
                [(10, 1), (11, 1), (12, 7), (20, 2), (30, 3), (40, 4)]
                    .map(|(at, turn)| keyed(at, turn));
            let staged = [&admitted, &repeated, &conflicting, &refused, &reused];
            for payload in [false, true] {
                for input in staged {
                    rows.header(input, 35, payload);
                }
            }
            assert_eq!(rows.list(), [], "nothing is published yet, {order:?}");

            rows.returned.clear();
            rows.admitted(&admitted, 40);
            rows.admitted(&admitted, 45);
            rows.refused(&refused, 40);
            rows.admitted(&reused, 50);
            rows.refused(&unsupplied, 40);
            for payload in [false, true] {
                for input in staged {
                    rows.header(input, 35, payload);
                }
            }
            assert_eq!(
                rows.list(),
                [&admitted, &refused, &reused].map(|input| (id(input), None)),
                "{order:?}"
            );
        }
    }

    /// A row ingested at the due time is not before it: a result there leaves
    /// its execution listed without one, and an input no read returned leaves
    /// it out. A repeat after the due time does not move a result ingested
    /// before it.
    ///
    /// # Panics
    /// Panics when either side of the cutoff selects otherwise.
    #[test]
    fn a_result_counts_once_at_its_first_ingest_before_the_cutoff() {
        for (ingests, counts) in [
            (vec![DUE - 1], true),
            (vec![DUE], false),
            (vec![DUE + 5, DUE - 1], true),
            (vec![DUE + 5, DUE], false),
        ] {
            let mut rows = Rows::new(None);
            let [input, unseen] = [10, 20].map(|at| rows.execution(at, 0));
            let end = next(&input.chain(), "answer");
            let result = VerificationResultId::new_v7();
            rows.admitted(&unseen, 50);
            for ingest in &ingests {
                rows.won(&input, end.pointer(), result, *ingest);
            }
            rows.header(&input, 20, false);
            rows.header(&end, 30, false);
            assert_eq!(
                rows.list(),
                [(id(&input), counts.then_some(result))],
                "{ingests:?}"
            );
        }
    }

    /// A declared key orders the executions, one of whose inputs lacks it,
    /// before their admission does.
    ///
    /// # Panics
    /// Panics when the lists are ordered otherwise.
    #[test]
    fn a_declared_key_is_read_from_the_stored_inputs() {
        for (order, expected) in [
            ("inputs.turns.turn", [2, 1, 0]),
            ("inputs.turns.absent", [0, 1, 2]),
        ] {
            let mut rows = Rows::new(Some(order));
            let inputs = [(10, 9), (20, 5), (30, 1)].map(|(at, turn)| rows.execution(at, turn));
            for input in &inputs {
                rows.admitted(input, 40);
            }
            for payload in [false, true] {
                for input in &inputs {
                    rows.header(input, 35, payload);
                }
            }
            assert_eq!(
                rows.list(),
                expected.map(|place| (id(&inputs[place]), None)),
                "{order}"
            );
        }
    }

    /// A winner is incomplete until its input and every revision up to the
    /// one it selected are visible, a sibling of one standing in for none,
    /// and an execution published with two contradicting ends never counts.
    ///
    /// # Panics
    /// Panics when any of them is selected or another execution is named.
    #[test]
    fn a_winner_without_its_whole_history_is_incomplete() {
        let mut whole = Rows::new(None);
        let input = whole.execution(10, 0);
        let middle = next(&input.chain(), "answer");
        let sibling = next(&input.chain(), "other");
        let end = next(&middle.chain(), "answer");
        whole.won(&input, end.pointer(), VerificationResultId::new_v7(), 40);
        let revisions = [&input, &middle, &end];
        for missing in 0..revisions.len() {
            let mut rows = Rows {
                due: whole.due.clone(),
                returned: whole.returned.clone(),
                ..whole
            };
            rows.header(&sibling, 30, false);
            for (place, revision) in revisions.into_iter().enumerate() {
                if place != missing {
                    rows.header(revision, 30, false);
                }
            }
            assert_eq!(rows.incomplete(), [id(&input)], "without {missing}");
        }
        for revision in revisions {
            whole.header(revision, 30, false);
        }
        assert_eq!(whole.list().len(), 1, "nothing is missing");
        whole.won(&input, end.pointer(), VerificationResultId::new_v7(), 41);
        assert_eq!(whole.incomplete(), [id(&input)], "two ends");
    }
}
