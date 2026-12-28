//! The values a group's pinned selection names, read back from its sources'
//! stored history.
//!
//! The runner that judges a group and the read that inspects it resolve the
//! same selection here, outside any scheduling transaction. Nothing is
//! selected again: a slot lists its pinned executions in their pinned order,
//! each with the input it was supplied or the outcome of the one result named
//! beside it. A source that is itself a group supplied no input, so its slot is
//! the list its own selection pins, one level further down. Every level is
//! read in one statement, however many sources it has, and a source several
//! slots or levels name is read once.
//!
//! A source that cannot be read whole makes the selection unreadable, never
//! shorter or null. Null is what a source that supplied no such input, or that
//! no result was selected of, contributes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use arrow::array::RecordBatch;
use bifrost_oracle::oracle::verification::{FrameRows, LifecycleRows};
use bifrost_oracle::tables::verification::DATA;
use chrono::TimeDelta;
use serde::Serialize;
use serde_json::Value;
use vala_verify::StateError;
use vala_verify_history::{
    Admission, EndReader, Footprint, Frame, GroupSelector, History, HistoryError, HistoryKey,
    HistoryReader, Judged, Lifecycle, Pointer, SelectionRange, SlotSelection, Source, SourceRef,
    latest,
};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::verifier::SourceField;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ExecutionId, SlotName, VerificationResultId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::verification::execution::InputDeclaration;

use super::history::{FRAME, LIFECYCLE, won};
use crate::drift::ObservationWindow;
use crate::history::{HISTORY_TABLE, Window, held, undecoded};
use crate::published::{EXECUTIONS_TABLE, absent};

/// How far outside a selection's own instants its sources' rows are looked
/// for. A selection names when its inputs and results were ingested, which a
/// revision stored just before its input, or an admission stamped by another
/// clock, may miss.
const MARGIN: TimeDelta = TimeDelta::days(1);

/// The resolved slots of one selection.
#[derive(Debug)]
pub(crate) struct Slots {
    /// One ordered JSON list per slot, a value for each pinned source.
    pub(crate) lists: BTreeMap<SlotName, InputDeclaration>,
    /// What [`Self::lists`] occupies; its owner keeps it as long as them.
    pub(crate) memory: ByteCharge,
}

/// The one reader of pinned selections of one tenant.
pub(crate) struct SourceReader<'q> {
    /// Reads as the tenant's SYSTEM principal, granted the two history
    /// tables.
    query: &'q AuthorizedQueryRunner,
    /// The tenant.
    tenant: DataTenantId,
    /// Charged for everything a read holds and returns.
    ledger: &'q ByteLedger,
}

impl<'q> SourceReader<'q> {
    /// Read `tenant`'s sources with `query`, charging `ledger`.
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

    /// Resolve every slot of `selector`, one statement for each level of
    /// sources not read before.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when a buffer or value does not fit now,
    /// [`StateError::Unavailable`] when a statement fails or a source's input
    /// or named result is not wholly visible, and [`StateError::Corrupt`] or
    /// [`StateError::Incompatible`] when a source's records contradict the
    /// selection or cannot be read by this release.
    pub(crate) async fn resolve(&self, selector: &GroupSelector) -> Result<Slots, StateError> {
        let mut pinned = Pinned::new(self.tenant, self.ledger, selector);
        while let Some(level) = pinned.level()? {
            let read = self.read(level).await?;
            pinned.hold(read.finish()?);
        }
        pinned.slots()
    }

    /// `level` with every row its one statement returned.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    async fn read<'l>(&self, level: Level<'l>) -> Result<Level<'l>, StateError> {
        // Declared before the query, so its buffers are gone first.
        let mut window = Window::open(self.ledger)?;
        let statement = level.statement();
        let level = Mutex::new(level);
        let refusal = OnceLock::new();
        let refuse = |error: StateError| {
            let public = WyrdError::internal(error.to_string());
            let _ = refusal.set(error);
            public
        };
        let read = self.query.run_paced(
            statement,
            |encoded| window.admit(encoded).map_err(refuse),
            |batch| std::future::ready(locked(&level).take(&batch).map_err(refuse)),
        );
        let read = read.await;
        match (refusal.into_inner(), read) {
            (Some(refused), _) => return Err(refused),
            (None, Ok(_)) => {}
            // A tenant without the tables stored none of the sources.
            (None, Err(error)) if error.code() == TABLE_NOT_FOUND => {}
            (None, Err(error)) => return Err(StateError::Unavailable(error.to_string())),
        }
        Ok(level.into_inner().unwrap_or_else(PoisonError::into_inner))
    }

    /// The plan the first level of `selector` is read with, run to its end.
    ///
    /// # Errors
    /// Returns the query's refusal, and a visibility error when the selection
    /// is malformed or names nothing to read.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn plan(&self, selector: &GroupSelector) -> Result<String, WyrdError> {
        let level = Pinned::new(self.tenant, self.ledger, selector).level()?;
        let level = level.ok_or_else(|| StateError::Unavailable("no source".to_owned()))?;
        crate::history::explain(self.query, level.statement()).await
    }
}

/// What `level` holds. Nothing panics while it is locked, so a poisoned lock
/// is still whole.
fn locked<'g, 'l>(level: &'g Mutex<Level<'l>>) -> MutexGuard<'g, Level<'l>> {
    level.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The field each source of `selection` contributes.
///
/// # Errors
/// Returns [`StateError::Corrupt`] when the pinned reference does not parse.
fn field(selection: &SlotSelection) -> Result<SourceField, StateError> {
    let reference = selection.reference.parse();
    reference
        .map(|reference| reference.field)
        .map_err(|error| StateError::Corrupt(format!("a selected source is malformed: {error}")))
}

/// `execution` as part of a selection that cannot be read whole.
fn invisible(execution: ExecutionId, what: &str) -> StateError {
    StateError::Unavailable(format!("the {what} of source {execution} is not visible"))
}

/// One selection being resolved: its sources read so far and the lists whose
/// sources are wanted next.
struct Pinned<'s> {
    /// The tenant.
    tenant: DataTenantId,
    /// Charged for every value.
    ledger: &'s ByteLedger,
    /// The selection.
    selector: &'s GroupSelector,
    /// The slots to look at next: of the selection itself, or of the source
    /// named.
    frontier: Vec<(Option<ExecutionId>, SlotName)>,
    /// Every slot of a source looked at or about to be, so none is twice.
    seen: BTreeSet<(ExecutionId, SlotName)>,
    /// The admission of each source whose input was read.
    inputs: BTreeMap<ExecutionId, Admission>,
    /// What each named result judged.
    results: BTreeMap<VerificationResultId, Judged>,
    /// Charged for [`Self::inputs`]; each result carries its own.
    memory: ByteCharge,
}

impl<'s> Pinned<'s> {
    /// `selector` of `tenant` with nothing read, charging `ledger`.
    fn new(tenant: DataTenantId, ledger: &'s ByteLedger, selector: &'s GroupSelector) -> Self {
        let slots = selector.slots.keys();
        Self {
            tenant,
            ledger,
            selector,
            frontier: slots.map(|slot| (None, slot.clone())).collect(),
            seen: BTreeSet::new(),
            inputs: BTreeMap::new(),
            results: BTreeMap::new(),
            memory: ledger.empty_charge(),
        }
    }

    /// The next level that names a source not read yet; `None` once all are.
    ///
    /// # Errors
    /// Returns [`StateError::Corrupt`] when a selection is malformed or names
    /// two results of one execution.
    fn level(&mut self) -> Result<Option<Level<'s>>, StateError> {
        while !self.frontier.is_empty() {
            let mut level = Level::new(self.tenant, self.ledger);
            for (owner, slot) in std::mem::take(&mut self.frontier) {
                let selector = match owner {
                    None => Some(self.selector),
                    Some(owner) => match self.inputs.get(&owner).map(|input| &input.source) {
                        Some(Some(Source::Group(nested))) => Some(nested),
                        _ => None,
                    },
                };
                let Some((selector, selection)) =
                    selector.and_then(|selector| Some((selector, selector.slots.get(&slot)?)))
                else {
                    continue;
                };
                level.cover(selector.range);
                match field(selection)? {
                    SourceField::Input(name) => {
                        for source in &selection.executions {
                            let execution = source.execution_id;
                            if !self.seen.insert((execution, name.clone())) {
                                continue;
                            }
                            if !self.inputs.contains_key(&execution) {
                                level.inputs.entry(execution).or_default();
                            }
                            self.frontier.push((Some(execution), name.clone()));
                        }
                    }
                    SourceField::Outcome(_) => {
                        for source in &selection.executions {
                            let Some(result) = source.result_id else {
                                continue;
                            };
                            if self.results.contains_key(&result) {
                                continue;
                            }
                            let execution = source.execution_id;
                            if *level.results.entry(execution).or_insert(result) != result {
                                return Err(StateError::Corrupt(format!(
                                    "two results of source {execution} are selected"
                                )));
                            }
                        }
                    }
                }
            }
            if !(level.inputs.is_empty() && level.results.is_empty()) {
                return Ok(Some(level));
            }
        }
        Ok(None)
    }

    /// Keep what one level's read found.
    ///
    /// # Panics
    /// Panics when a source is charged to another ledger than this one.
    fn hold(&mut self, (inputs, results): Found) {
        for (execution, history) in inputs {
            self.memory.merge(history.memory);
            self.inputs.insert(execution, history.admission);
        }
        let results = results.into_iter();
        self.results
            .extend(results.map(|judged| (judged.result_id, judged)));
    }

    /// The list of every slot, once every level is read. What was read for
    /// them is released.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when they do not fit beside it.
    fn slots(self) -> Result<Slots, StateError> {
        let mut memory = self.ledger.empty_charge();
        let mut lists = BTreeMap::new();
        for (slot, selection) in &self.selector.slots {
            let value = self.list(selection, &mut memory)?;
            lists.insert(slot.clone(), InputDeclaration::Json { value });
        }
        Ok(Slots { lists, memory })
    }

    /// The value of each source of `selection`, in its order and as often as
    /// it is listed, charged to `memory`.
    ///
    /// # Errors
    /// As [`Self::slots`].
    fn list(
        &self,
        selection: &SlotSelection,
        memory: &mut ByteCharge,
    ) -> Result<Value, StateError> {
        let field = field(selection)?;
        let sources = &selection.executions;
        memory
            .try_grow((sources.len() * size_of::<Value>()) as u64)
            .map_err(HistoryError::from)?;
        let mut values = Vec::with_capacity(sources.len());
        for source in sources {
            values.push(self.value(source, &field, memory)?);
        }
        Ok(Value::Array(values))
    }

    /// What `source` contributes for `field`: a JSON input's value, a trace
    /// input's trace ID, a file or Artifact input's declaration, a group's
    /// own list, or the named requirement's outcome in the selected result;
    /// null when it has none.
    ///
    /// # Errors
    /// As [`Self::slots`], and [`StateError::Unavailable`] for a source no
    /// level read.
    fn value(
        &self,
        source: &SourceRef,
        field: &SourceField,
        memory: &mut ByteCharge,
    ) -> Result<Value, StateError> {
        match field {
            SourceField::Input(slot) => {
                let input = self.inputs.get(&source.execution_id);
                let input = input.ok_or_else(|| invisible(source.execution_id, "input"))?;
                if let Some(Source::Group(nested)) = &input.source {
                    return match nested.slots.get(slot) {
                        Some(selection) => self.list(selection, memory),
                        None => Ok(Value::Null),
                    };
                }
                match input.inputs.get(slot) {
                    None => Ok(Value::Null),
                    Some(InputDeclaration::Json { value }) => copied(value, memory),
                    Some(InputDeclaration::Trace { trace_id }) => copied(trace_id, memory),
                    Some(declaration) => copied(declaration, memory),
                }
            }
            SourceField::Outcome(requirement) => {
                let Some(result) = source.result_id else {
                    return Ok(Value::Null);
                };
                let judged = self.results.get(&result);
                let judged = judged.ok_or_else(|| invisible(source.execution_id, "result"))?;
                match judged.outcomes.get(requirement) {
                    Some(outcome) => copied(outcome, memory),
                    None => Ok(Value::Null),
                }
            }
        }
    }
}

/// `item` as a value of its own, which `memory` is charged for before it is
/// made.
///
/// # Errors
/// Returns [`StateError::Busy`] when it does not fit, and
/// [`StateError::Corrupt`] when it is not JSON.
fn copied(item: &impl Serialize, memory: &mut ByteCharge) -> Result<Value, StateError> {
    let corrupt = |error: serde_json::Error| StateError::Corrupt(error.to_string());
    let copy = Footprint::of(item).map_err(corrupt)?;
    memory.try_grow(copy.decoded).map_err(HistoryError::from)?;
    serde_json::to_value(item).map_err(corrupt)
}

/// The history of each input and the judgments of each result one level read.
type Found = (Vec<(ExecutionId, History)>, Vec<Judged>);

/// The stored inputs of one execution, each folded as it arrives, by their
/// first ingest.
type Stored = Vec<(HistoryKey, Pointer, HistoryReader)>;

/// The sources of one level, and what its statement returned of them.
struct Level<'l> {
    /// The tenant read.
    tenant: DataTenantId,
    /// Charged for every frame kept.
    ledger: &'l ByteLedger,
    /// The executions whose input is wanted.
    inputs: BTreeMap<ExecutionId, Stored>,
    /// The result wanted of each execution.
    results: BTreeMap<ExecutionId, VerificationResultId>,
    /// What the selections naming them span together.
    range: Option<SelectionRange>,
    /// Each distinct published version of either; `None` for a contradiction.
    versions: BTreeMap<ExecutionId, Option<(HistoryKey, Vec<Lifecycle>)>>,
    /// Reads the wanted results, once the versions selecting them are known.
    ends: Option<EndReader<Judged>>,
}

impl<'l> Level<'l> {
    /// No sources of `tenant`, charging `ledger`.
    const fn new(tenant: DataTenantId, ledger: &'l ByteLedger) -> Self {
        Self {
            tenant,
            ledger,
            inputs: BTreeMap::new(),
            results: BTreeMap::new(),
            range: None,
            versions: BTreeMap::new(),
            ends: None,
        }
    }

    /// Have the read reach every source selected in `range` too.
    fn cover(&mut self, range: SelectionRange) {
        let held = self.range.unwrap_or(range);
        self.range = Some(SelectionRange {
            start: held.start.min(range.start),
            end: held.end.max(range.end),
        });
    }

    /// The condition that a row is of one of `executions`, and stored and
    /// admitted when a selected source's is. An execution ID need not follow
    /// time, so only the instants keep a read off the files of other days.
    fn within<'e>(&self, executions: impl Iterator<Item = &'e ExecutionId>) -> String {
        let selected = self.range.map(|range| {
            format!(
                " AND wyrd_ingested_at >= {} AND admission_at < {}",
                ObservationWindow::instant(range.start - MARGIN),
                ObservationWindow::instant(range.end + MARGIN)
            )
        });
        format!(
            "execution_id IN ({}){}",
            list(executions),
            selected.unwrap_or_default()
        )
    }

    /// The one statement reading this level: the published versions of its
    /// executions, then the frames of the wanted inputs, then those of the
    /// revisions the wanted results were published with, each by ingest.
    // ponytail: one ID list per level, growing with the group; page it if a
    // large group's statement exceeds the query bounds.
    fn statement(&self) -> BifrostQueryRequest {
        let executions = format!("bifrost.verification.{EXECUTIONS_TABLE}");
        let history = format!("bifrost.verification.{HISTORY_TABLE}");
        let all: BTreeSet<_> = self.inputs.keys().chain(self.results.keys()).collect();
        let (no_lifecycle, no_frame) = (absent(LIFECYCLE), absent(FRAME));
        let frames = |part: u8| {
            format!(
                "SELECT {part} AS part, execution_id, admission_at, input_digest, \
                 wyrd_ingested_at AS at, {no_lifecycle}, {FRAME}, {DATA} FROM {history}"
            )
        };
        let mut sql = format!(
            "SELECT 0 AS part, execution_id, admission_at, input_digest, wyrd_ingested_at AS at, \
             {LIFECYCLE}, {no_frame}, CAST(NULL AS BYTEA) AS {DATA} FROM {executions} WHERE {}",
            self.within(all.into_iter())
        );
        if !self.inputs.is_empty() {
            let inputs = format!(
                " UNION ALL {} WHERE {} AND kind = 'input' AND sequence = 0",
                frames(1),
                self.within(self.inputs.keys())
            );
            sql.push_str(&inputs);
        }
        if !self.results.is_empty() {
            let named = self.within(self.results.keys());
            let results = format!(
                " UNION ALL {} WHERE {named} AND kind = 'progress' AND digest IN \
                 (SELECT accepted_digest FROM {executions} WHERE {named} AND result_id IN ({}))",
                frames(2),
                list(self.results.values())
            );
            sql.push_str(&results);
        }
        sql.push_str(" ORDER BY part, at");
        BifrostQueryRequest {
            sql,
            params: Vec::new(),
            deadline_ms: None,
            profile: false,
            row_limit: None,
        }
    }

    /// Take the rows of `batch`, which come in the order [`Self::statement`]
    /// reads.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when a frame does not fit,
    /// [`StateError::Unavailable`] when a column is absent or not of its
    /// type, and [`StateError::Corrupt`] when published versions contradict
    /// each other or the selection.
    fn take(&mut self, batch: &RecordBatch) -> Result<(), StateError> {
        let versions = LifecycleRows::new(batch).map_err(|error| undecoded(&error))?;
        let frames = FrameRows::new(batch).map_err(|error| undecoded(&error))?;
        for row in 0..batch.num_rows() {
            if !frames.present(row) {
                self.version(&versions, row);
                continue;
            }
            let Some(key) = frames.key(self.tenant, row) else {
                continue;
            };
            let Some(frame) = frames.frame(key, row) else {
                continue;
            };
            if frame.header.parent.is_none() {
                self.input(key, frame)?;
            } else {
                let held = held(frame, self.ledger)?;
                self.ends()?.take(held);
            }
        }
        Ok(())
    }

    /// Take lifecycle `row` of `rows`.
    fn version(&mut self, rows: &LifecycleRows, row: usize) {
        let Some(key) = rows.key(self.tenant, row) else {
            return;
        };
        let known = self.versions.entry(key.execution);
        let known = known.or_insert_with(|| Some((key, Vec::new())));
        match (known.as_mut(), rows.lifecycle(row)) {
            (Some((named, versions)), Some(version)) if *named == key => {
                if !versions.contains(&version) {
                    versions.push(version);
                }
            }
            _ => *known = None,
        }
    }

    /// Fold input `frame` of `key` when it is wanted. Where a lifecycle names
    /// the input it was admitted with, no other is.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when it does not fit.
    fn input(&mut self, key: HistoryKey, frame: Frame<'_>) -> Result<(), StateError> {
        let Some(stored) = self.inputs.get_mut(&key.execution) else {
            return Ok(());
        };
        let pointer = frame.header.pointer;
        if let Some(Some((named, versions))) = self.versions.get(&key.execution) {
            let digest = versions.iter().find_map(|version| version.input);
            if digest.is_some_and(|digest| digest != pointer.digest || *named != key) {
                return Ok(());
            }
        }
        let known = stored
            .iter()
            .position(|(held, at, _)| (*held, *at) == (key, pointer));
        let known = if let Some(known) = known {
            known
        } else {
            let reader = HistoryReader::new(self.ledger, &[(key, pointer)])?;
            stored.push((key, pointer, reader));
            stored.len() - 1
        };
        stored[known].2.push(frame);
        Ok(())
    }

    /// The reader of the wanted results, made from the published versions,
    /// which are all taken by now.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when a wanted result is not
    /// published yet, and [`StateError::Corrupt`] when its execution's
    /// versions contradict each other or publish another end.
    fn ends(&mut self) -> Result<&mut EndReader<Judged>, StateError> {
        if self.ends.is_none() {
            let mut selected = Vec::with_capacity(self.results.len());
            for (execution, result) in &self.results {
                let (key, ended) = self.ended(*execution)?;
                let ended = ended.ok_or_else(|| invisible(*execution, "result"))?;
                let (pointer, _) = won(&ended)
                    .filter(|(_, won)| won.result_id == *result)
                    .ok_or_else(|| {
                        StateError::Corrupt(format!(
                            "source {execution} ended without its selected result"
                        ))
                    })?;
                selected.push((key, pointer));
            }
            self.ends = Some(EndReader::judged(self.ledger, &selected));
        }
        let missing = || StateError::Unavailable("no selected result".to_owned());
        self.ends.as_mut().ok_or_else(missing)
    }

    /// Where `execution`'s history is stored and its published end, `None`
    /// before it ended.
    ///
    /// # Errors
    /// Returns [`StateError::Unavailable`] when nothing of it is published
    /// and [`StateError::Corrupt`] when its versions contradict each other.
    fn ended(&self, execution: ExecutionId) -> Result<(HistoryKey, Option<Lifecycle>), StateError> {
        let published = self.versions.get(&execution);
        let published = published.ok_or_else(|| invisible(execution, "result"))?;
        let (key, versions) = published.as_ref().ok_or_else(|| contradicted(execution))?;
        let mut versions = versions.clone();
        let current = latest(&mut versions, |version| version)
            .map_err(|error| StateError::Corrupt(format!("source {execution}: {error}")))?;
        let ended = current.filter(|version| version.terminal.is_some());
        Ok((*key, ended.cloned()))
    }

    /// Everything this level wanted, once its read ended successfully.
    ///
    /// An execution refused after its input was stored activated none, so the
    /// first input stored whole is the one it was supplied.
    ///
    /// # Errors
    /// Returns why the first incomplete source cannot be used.
    fn finish(mut self) -> Result<Found, StateError> {
        let mut results = Vec::with_capacity(self.results.len());
        if !self.results.is_empty() {
            self.ends()?;
            let read = self.ends.take().map(EndReader::finish).unwrap_or_default();
            for (execution, judged) in read {
                let judged = judged?;
                if self.results.get(&execution) != Some(&judged.result_id) {
                    return Err(StateError::Corrupt(format!(
                        "the history of source {execution} holds another result"
                    )));
                }
                results.push(judged);
            }
        }
        let mut inputs = Vec::with_capacity(self.inputs.len());
        for (execution, stored) in std::mem::take(&mut self.inputs) {
            if matches!(self.versions.get(&execution), Some(None)) {
                return Err(contradicted(execution));
            }
            let mut found = Err(invisible(execution, "input"));
            for (_, history) in stored.into_iter().flat_map(|(_, _, read)| read.finish()) {
                found = history.map_err(StateError::from);
                if matches!(found, Ok(_) | Err(StateError::Busy)) {
                    break;
                }
            }
            inputs.push((execution, found?));
        }
        Ok((inputs, results))
    }
}

/// `execution`, whose published records no writer could have made together.
fn contradicted(execution: ExecutionId) -> StateError {
    StateError::Corrupt(format!(
        "the published versions of source {execution} contradict each other"
    ))
}

/// `ids` as a comma-separated list of SQL string literals.
fn list(ids: impl Iterator<Item = impl ToString>) -> String {
    let ids = ids.map(|id| ObservationWindow::text(&id.to_string()));
    ids.collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests;
