//! Span-level search reduction over a [`HistoryRegion`].
//!
//! [`HistoryRegion::search`] consumes [`HistoryRegion::occurrences`] in a
//! single pass, filters each occurrence before interning distinct decoded UTF-8
//! values by exact bytes, evaluates those distinct values once via
//! [`PreparedText::prepare`], [`PreparedText::bind_strs`], and [`BatchText::exact`]
//! (or a bounded literal byte scan), and reduces matches to the winning candidate
//! per `(field, trace_id, span_id)`. [`Candidates::merge`] combines partial results
//! for the same request using the exact same comparator.

use std::hash::{DefaultHasher, Hasher};
use std::ops::Range;

use arrow::array::{Array, ArrayRef, FixedSizeBinaryArray};
use arrow::datatypes::SchemaRef;

use super::archive::{ReopenedHistory, UnrelatedColumns};
use super::binding::{HistoryBinding, LogicalField, SensitiveField};
use super::sensitive::{
    SensitiveScratch, as_sensitive_field, bound_sensitive_path, extract_field_occurrences,
};
use super::{HistoryError, HistoryRegion, HistoryWork, Occurrence};
use crate::vortex::text::{
    ChargeKind, Charged, FieldStats, Predicate, PreparedText, SearchError, TextWork, WorkUnit,
};

/// Sentinel value marking an unoccupied slot in [`SlotTable`].
const EMPTY: u32 = u32::MAX;

/// Minimum slot count of an allocated [`SlotTable`].
const MIN_SLOTS: usize = 8;

/// Which logical history or trace-owner sensitive field of a span batch to search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    /// Captured input messages (`gen_ai.input.messages`).
    Input,
    /// Captured output messages (`gen_ai.output.messages`).
    Output,
    /// Opt-in system instructions (`gen_ai.system_instructions`).
    SystemInstructions,
    /// Opt-in tool call arguments (`gen_ai.tool.call.arguments`).
    ToolCallArguments,
    /// Opt-in standalone tool call result (`gen_ai.tool.call.result`).
    ToolCallResult,
    /// Opt-in retrieval documents (`gen_ai.retrieval.documents`).
    RetrievalDocuments,
}

impl Field {
    /// Returns the attribute name recorded by history and sensitive occurrences.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Input => "gen_ai.input.messages",
            Self::Output => "gen_ai.output.messages",
            Self::SystemInstructions => "gen_ai.system_instructions",
            Self::ToolCallArguments => "gen_ai.tool.call.arguments",
            Self::ToolCallResult => "gen_ai.tool.call.result",
            Self::RetrievalDocuments => "gen_ai.retrieval.documents",
        }
    }

    /// Maps ordinary message fields to [`LogicalField`], returning `None` for sensitive fields.
    pub(super) const fn logical_field(self) -> Option<LogicalField> {
        match self {
            Self::Input => Some(LogicalField::Input),
            Self::Output => Some(LogicalField::Output),
            Self::SystemInstructions
            | Self::ToolCallArguments
            | Self::ToolCallResult
            | Self::RetrievalDocuments => None,
        }
    }

    /// Stable single-byte wire tag (`0..=5`) shared across `WYHX` occurrence records.
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::Input => 0,
            Self::Output => 1,
            Self::SystemInstructions => 2,
            Self::ToolCallArguments => 3,
            Self::ToolCallResult => 4,
            Self::RetrievalDocuments => 5,
        }
    }

    /// Decodes a [`Field`] from its single-byte wire tag.
    pub(super) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Input),
            1 => Some(Self::Output),
            2 => Some(Self::SystemInstructions),
            3 => Some(Self::ToolCallArguments),
            4 => Some(Self::ToolCallResult),
            5 => Some(Self::RetrievalDocuments),
            _ => None,
        }
    }
}

/// Which recorded message part kind to admit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartKind {
    /// Ordinary message text (`type: "text"`).
    Text,
    /// Nested tool response text (`type: "tool_call_response"`).
    ToolResponse,
}

impl PartKind {
    /// Parses the kind name emitted by [`Occurrence::kind`].
    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "text" => Some(Self::Text),
            "tool_call_response" => Some(Self::ToolResponse),
            _ => None,
        }
    }

    /// Encodes this part kind as a stable single-byte tag.
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::Text => 0,
            Self::ToolResponse => 1,
        }
    }

    /// Decodes a single-byte tag produced by [`Self::tag`].
    pub(super) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Text),
            1 => Some(Self::ToolResponse),
            _ => None,
        }
    }
}

/// How matching and optional scoring run on one field request.
///
/// Distinct variants prevent a missing [`FieldStats`] from silently turning a
/// ranked request into an unscored filter.
#[derive(Debug)]
pub enum Mode<'a> {
    /// Unscored lexical filter using exact text evaluation.
    Filter(Predicate<'a>),
    /// Lexical ranking using exact text evaluation and supplied field statistics.
    Rank(Predicate<'a>, &'a FieldStats),
    /// Case-sensitive UTF-8 substring search with no analysis or scoring.
    Literal(&'a str),
}

impl Mode<'_> {
    /// Returns the mode tag stored on resulting [`Candidates`].
    pub(super) const fn kind(&self) -> CandidateMode {
        match self {
            Self::Filter(_) => CandidateMode::Filter,
            Self::Rank(_, _) => CandidateMode::Rank,
            Self::Literal(_) => CandidateMode::Literal,
        }
    }
}

/// Compatible request mode stored with [`Candidates`] to guard [`Candidates::merge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CandidateMode {
    /// Unscored lexical filter.
    Filter,
    /// Scored lexical ranking.
    Rank,
    /// Case-sensitive literal substring search.
    Literal,
}

/// One field-local search request over an encoded [`HistoryRegion`].
#[derive(Debug)]
pub struct SearchRequest<'a> {
    /// Logical history attribute to search.
    pub field: Field,
    /// Optional role filter; empty admits every role including missing roles.
    pub roles: &'a [&'a str],
    /// Optional part-kind filter; empty admits [`PartKind::Text`] only.
    pub kinds: &'a [PartKind],
    /// Matching and scoring mode.
    pub mode: Mode<'a>,
}

impl SearchRequest<'_> {
    /// Returns the [`PartKind`] if `occurrence` satisfies field, kind, and role filters.
    fn admits(&self, occurrence: &Occurrence<'_>) -> Option<PartKind> {
        if occurrence.field != self.field.name() {
            return None;
        }
        let kind = PartKind::from_name(occurrence.kind)?;
        self.admits_part(kind, occurrence.role).then_some(kind)
    }

    /// Returns `true` when `kind` and `role` satisfy `self.kinds` and `self.roles`.
    pub(super) fn admits_part(&self, kind: PartKind, role: Option<&str>) -> bool {
        let kind_ok = if self.kinds.is_empty() {
            match self.field {
                Field::ToolCallResult => matches!(kind, PartKind::Text | PartKind::ToolResponse),
                _ => kind == PartKind::Text,
            }
        } else {
            self.kinds.contains(&kind)
        };
        if !kind_ok {
            return false;
        }
        self.roles.is_empty() || role.is_some_and(|r| self.roles.contains(&r))
    }
}

/// Typed failure from searching a [`HistoryRegion`] or merging [`Candidates`].
#[derive(Debug, thiserror::Error)]
pub enum CandidateError {
    /// Failure resolving span identifiers or reading history occurrences.
    #[error(transparent)]
    History(#[from] HistoryError),
    /// Failure validating, admitting, interrupting, or scoring the text search.
    #[error(transparent)]
    Search(#[from] SearchError),
}

/// Compact metadata for one winning span candidate; strings live in [`Candidates::bytes`].
#[derive(Clone, Copy, Debug)]
struct CandidateEntry {
    /// Canonical 16-byte trace identifier.
    trace_id: [u8; 16],
    /// Canonical 8-byte span identifier.
    span_id: [u8; 8],
    /// Span within [`Candidates::bytes`] holding the recorded role, when present.
    role: Option<(usize, usize)>,
    /// Recorded part kind of the winning occurrence.
    kind: PartKind,
    /// Zero-based message ordinal within the span's history.
    message: usize,
    /// Zero-based part ordinal within the message.
    part: usize,
    /// First positive or literal match byte range in `text`, when present.
    range: Option<(usize, usize)>,
    /// Span within [`Candidates::bytes`] holding the decoded winning text.
    text: (usize, usize),
    /// BM25 score when ranked, or `None` for filter/literal searches.
    score: Option<f64>,
}

impl CandidateEntry {
    /// Returns the ordering key of this candidate with explicit tie sequence `seq`.
    const fn rank_key(&self, seq: usize) -> RankKey {
        RankKey {
            score: self.score,
            message: self.message,
            part: self.part,
            seq,
        }
    }
}

/// Borrowed view of one winning span candidate inside [`Candidates`].
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    /// Logical history field searched.
    field: Field,
    /// Stored entry metadata.
    entry: &'a CandidateEntry,
    /// Backing UTF-8 byte arena owned by [`Candidates`].
    bytes: &'a [u8],
}

impl<'a> Candidate<'a> {
    /// Returns the canonical 16-byte trace identifier.
    #[must_use]
    pub const fn trace_id(&self) -> &[u8; 16] {
        &self.entry.trace_id
    }

    /// Returns the canonical 8-byte span identifier.
    #[must_use]
    pub const fn span_id(&self) -> &[u8; 8] {
        &self.entry.span_id
    }

    /// Returns the logical history field searched.
    #[must_use]
    pub const fn field(&self) -> Field {
        self.field
    }

    /// Returns the winning occurrence's recorded role, if present.
    ///
    /// # Panics
    ///
    /// Never panics: every stored role span comes from valid UTF-8 written when
    /// constructing [`Candidates`].
    #[must_use]
    pub fn role(&self) -> Option<&'a str> {
        self.entry.role.map(|(start, end)| {
            std::str::from_utf8(&self.bytes[start..end])
                .expect("winning role bytes were copied from valid UTF-8")
        })
    }

    /// Returns the winning occurrence's recorded part kind.
    #[must_use]
    pub const fn kind(&self) -> PartKind {
        self.entry.kind
    }

    /// Returns the zero-based message ordinal of the winning occurrence.
    #[must_use]
    pub const fn message(&self) -> usize {
        self.entry.message
    }

    /// Returns the zero-based part ordinal of the winning occurrence.
    #[must_use]
    pub const fn part(&self) -> usize {
        self.entry.part
    }

    /// Returns the first positive lexical or literal byte range in [`Self::text`],
    /// or `None` when the match satisfied only a negated branch.
    #[must_use]
    pub fn range(&self) -> Option<Range<usize>> {
        self.entry.range.map(|(start, end)| start..end)
    }

    /// Returns the decoded UTF-8 text of the winning occurrence.
    ///
    /// # Panics
    ///
    /// Never panics: every stored text span comes from valid UTF-8 written when
    /// constructing [`Candidates`].
    #[must_use]
    pub fn text(&self) -> &'a str {
        let (start, end) = self.entry.text;
        std::str::from_utf8(&self.bytes[start..end])
            .expect("winning text bytes were copied from valid UTF-8")
    }

    /// Returns the BM25 score when ranked, or `None` for filter and literal modes.
    #[must_use]
    pub const fn score(&self) -> Option<f64> {
        self.entry.score
    }
}

/// Complete field-local span winners retained against [`TextWork`] output reservations.
#[derive(Debug)]
pub struct Candidates {
    /// Logical history field these winners belong to.
    field: Field,
    /// Search mode that produced these winners.
    mode: CandidateMode,
    /// Winning candidate metadata, one entry per matching `(trace_id, span_id)`.
    entries: Charged<CandidateEntry>,
    /// Owned UTF-8 bytes of every winner's role and text, independent of `HistoryWork`.
    bytes: Charged<u8>,
}

impl Candidates {
    /// Returns the number of winning span candidates.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when there are no winning span candidates.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over all winning candidates in reduction order.
    pub fn iter(&self) -> impl Iterator<Item = Candidate<'_>> {
        self.entries.iter().map(|entry| Candidate {
            field: self.field,
            entry,
            bytes: &self.bytes,
        })
    }

    /// Combines two partial candidate sets for the same field and mode under `text`,
    /// keeping the winning candidate for each `(trace_id, span_id)` pair.
    ///
    /// Both inputs are consumed so their output reservations drop whether the merge
    /// succeeds or fails; on error no partial output remains charged to `text`.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::Search`] with [`SearchError::Invalid`] when `self`
    /// and `other` come from different fields or modes; [`SearchError::Resource`] when
    /// scratch or output admission is refused; and [`SearchError::Cancelled`] or
    /// [`SearchError::Deadline`] observed at entry or while metering candidates of `other`.
    pub fn merge(self, other: Self, text: &mut TextWork) -> Result<Self, CandidateError> {
        text.check()?;
        if self.field != other.field || self.mode != other.mode {
            return Err(invalid_search(
                "cannot merge candidates from different fields or search modes",
            )
            .into());
        }

        let mut picks: Charged<MergePick> =
            Charged::with_capacity(self.entries.len(), text, ChargeKind::Scratch)?;
        let mut index = SlotTable::new(text);

        for (i, entry) in self.entries.iter().enumerate() {
            let hash = pair_hash(&entry.trace_id, entry.span_id);
            let existing = index.find(hash, |id| {
                let pick = picks[id as usize];
                let e = pick.entry(&self, &other);
                e.trace_id == entry.trace_id && e.span_id == entry.span_id
            });
            if let Some(pick_idx) = existing {
                let incumbent = picks[pick_idx as usize].entry(&self, &other);
                if entry.rank_key(0).beats(incumbent.rank_key(0)) {
                    picks[pick_idx as usize] = MergePick {
                        side: SourceSide::Left,
                        index: i,
                    };
                }
            } else {
                let id = u32::try_from(picks.len())
                    .map_err(|_| invalid_search("merged candidate count exceeds u32"))?;
                index.ensure(
                    picks.len(),
                    |existing| {
                        let e = picks[existing as usize].entry(&self, &other);
                        pair_hash(&e.trace_id, e.span_id)
                    },
                    text,
                )?;
                picks.push(
                    MergePick {
                        side: SourceSide::Left,
                        index: i,
                    },
                    text,
                )?;
                index.insert(hash, id);
            }
            text.advance(WorkUnit::Candidates, 1)?;
        }

        for (i, entry) in other.entries.iter().enumerate() {
            let hash = pair_hash(&entry.trace_id, entry.span_id);
            let existing = index.find(hash, |id| {
                let pick = picks[id as usize];
                let e = pick.entry(&self, &other);
                e.trace_id == entry.trace_id && e.span_id == entry.span_id
            });
            if let Some(pick_idx) = existing {
                let incumbent = picks[pick_idx as usize].entry(&self, &other);
                if entry.rank_key(0).beats(incumbent.rank_key(0)) {
                    picks[pick_idx as usize] = MergePick {
                        side: SourceSide::Right,
                        index: i,
                    };
                }
            } else {
                let id = u32::try_from(picks.len())
                    .map_err(|_| invalid_search("merged candidate count exceeds u32"))?;
                index.ensure(
                    picks.len(),
                    |existing| {
                        let e = picks[existing as usize].entry(&self, &other);
                        pair_hash(&e.trace_id, e.span_id)
                    },
                    text,
                )?;
                picks.push(
                    MergePick {
                        side: SourceSide::Right,
                        index: i,
                    },
                    text,
                )?;
                index.insert(hash, id);
            }
            text.advance(WorkUnit::Candidates, 1)?;
        }

        let merged = build_candidates(
            self.field,
            self.mode,
            picks.len(),
            picks.iter().map(|pick| pick.winner(&self, &other)),
            text,
        )?;
        drop(index);
        drop(picks);
        drop(self);
        drop(other);
        Ok(merged)
    }
}

/// Which input of [`Candidates::merge`] supplied a picked candidate.
#[derive(Clone, Copy)]
enum SourceSide {
    /// Entry from `self`.
    Left,
    /// Entry from `other`.
    Right,
}

/// Pointer into either input [`Candidates`] during [`Candidates::merge`].
#[derive(Clone, Copy)]
struct MergePick {
    /// Which input holds the entry.
    side: SourceSide,
    /// Index in that input's `entries`.
    index: usize,
}

impl MergePick {
    /// Resolves the [`CandidateEntry`] referenced by this pick.
    fn entry<'a>(&self, left: &'a Candidates, right: &'a Candidates) -> &'a CandidateEntry {
        match self.side {
            SourceSide::Left => &left.entries[self.index],
            SourceSide::Right => &right.entries[self.index],
        }
    }

    /// Materializes a borrowed [`Winner`] view from this pick.
    fn winner<'a>(&self, left: &'a Candidates, right: &'a Candidates) -> Winner<'a> {
        let source = match self.side {
            SourceSide::Left => left,
            SourceSide::Right => right,
        };
        let entry = &source.entries[self.index];
        let candidate = Candidate {
            field: source.field,
            entry,
            bytes: &source.bytes,
        };
        Winner {
            trace_id: entry.trace_id,
            span_id: entry.span_id,
            role: candidate.role(),
            kind: entry.kind,
            message: entry.message,
            part: entry.part,
            range: entry.range,
            text: candidate.text(),
            score: entry.score,
        }
    }
}

impl HistoryRegion {
    /// Searches one logical history field of this region and reduces matching
    /// occurrences to the winning candidate per `(trace_id, span_id)`.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::History`] when `trace_id` or `span_id` columns
    /// are missing, null, or wrong-width, or when [`Self::occurrences`] fails;
    /// and [`CandidateError::Search`] when the request is invalid, `text` memory
    /// admission fails, or work limits observe cancellation or deadline expiry.
    pub fn search(
        &self,
        request: SearchRequest<'_>,
        history: &mut HistoryWork,
        text: &mut TextWork,
    ) -> Result<Candidates, CandidateError> {
        history.release_escapes();
        text.check()?;
        let field = request.field;
        let mode_kind = request.mode.kind();
        let roles = request.roles;
        let kinds = request.kinds;
        let filter = SearchRequest {
            field,
            roles,
            kinds,
            mode: Mode::Literal(""),
        };

        let ids = SpanIds::resolve(self)?;

        if let Some(sensitive_field) = as_sensitive_field(field) {
            return search_sensitive_rows(
                SensitiveRowSource::Region(self),
                &ids,
                None,
                &filter,
                sensitive_field,
                request.mode,
                history,
                text,
            );
        }

        let prepared = PreparedMode::prepare(request.mode, text)?;

        let winners = {
            let mut distinct = DistinctTexts::new(text);
            let mut associations: Charged<Association<'_>> =
                Charged::new(text, ChargeKind::Scratch);
            for item in self.occurrences(history)? {
                let occurrence = item?;
                let Some(kind) = filter.admits(&occurrence) else {
                    continue;
                };
                let slot = distinct.intern(occurrence.text, text)?;
                associations.push(
                    Association {
                        row: occurrence.row,
                        role: occurrence.role,
                        kind,
                        message: occurrence.message,
                        part: occurrence.part,
                        slot,
                    },
                    text,
                )?;
            }

            evaluate_prepared_distinct(&distinct, &associations, &ids, text, prepared)?
        };

        build_candidates(
            field,
            mode_kind,
            winners.len(),
            winners.iter().map(WinnerRef::as_winner),
            text,
        )
    }
}

/// Evaluates `Mode` once prepared over deduplicated `distinct` texts and reduces `associations`.
///
/// # Errors
///
/// Propagates exact evaluation, missing statistics, literal matching, or candidate reduction errors.
fn evaluate_prepared_distinct<'a>(
    distinct: &DistinctTexts<'a>,
    associations: &Charged<Association<'a>>,
    ids: &SpanIds<'_>,
    text: &mut TextWork,
    prepared: PreparedMode<'_>,
) -> Result<Charged<WinnerRef<'a>>, CandidateError> {
    match prepared {
        PreparedMode::Filter(prepared) => {
            let bound = prepared.bind_strs(distinct.as_slice())?;
            let answer = bound.exact(None, text)?;
            drop(bound);
            reduce_matches(distinct, associations, ids, text, |slot| {
                (answer.truth()[slot] == Some(true)).then(|| SlotMatch {
                    range: answer.source_ranges(slot).first().map(|r| (r.start, r.end)),
                    score: None,
                })
            })
        }
        PreparedMode::Rank(prepared, stats) => {
            let bound = prepared.bind_strs(distinct.as_slice())?;
            let answer = bound.exact(Some(stats), text)?;
            drop(bound);
            reduce_matches(distinct, associations, ids, text, |slot| {
                (answer.truth()[slot] == Some(true)).then(|| SlotMatch {
                    range: answer.source_ranges(slot).first().map(|r| (r.start, r.end)),
                    score: answer.scores().and_then(|scores| scores[slot]),
                })
            })
        }
        PreparedMode::Literal(pattern) => {
            let mut ranges: Charged<Option<(usize, usize)>> =
                Charged::with_capacity(distinct.as_slice().len(), text, ChargeKind::Scratch)?;
            if !distinct.as_slice().is_empty() {
                let matcher = LiteralMatcher::build(pattern.as_bytes(), text)?;
                for value in distinct.as_slice() {
                    let hit = matcher.find_first(value, text)?;
                    ranges.push(hit, text)?;
                }
            }
            reduce_matches(distinct, associations, ids, text, |slot| {
                ranges[slot].map(|range| SlotMatch {
                    range: Some(range),
                    score: None,
                })
            })
        }
    }
}

/// Validated search mode held across occurrence reading before distinct-text binding.
enum PreparedMode<'a> {
    /// Unscored lexical predicate compiled before scanning history.
    Filter(PreparedText),
    /// Scored lexical predicate validated with `scored = true` before scanning history.
    Rank(PreparedText, &'a FieldStats),
    /// Non-empty case-sensitive literal substring pattern.
    Literal(&'a str),
}

impl<'a> PreparedMode<'a> {
    /// Validates and compiles `mode` before streaming occurrences.
    fn prepare(mode: Mode<'a>, text: &mut TextWork) -> Result<Self, CandidateError> {
        match mode {
            Mode::Filter(predicate) => {
                Ok(Self::Filter(PreparedText::prepare(predicate, false, text)?))
            }
            Mode::Rank(predicate, stats) => Ok(Self::Rank(
                PreparedText::prepare(predicate, true, text)?,
                stats,
            )),
            Mode::Literal(pattern) => {
                if pattern.is_empty() {
                    return Err(invalid_search("literal search pattern must not be empty").into());
                }
                Ok(Self::Literal(pattern))
            }
        }
    }
}

/// Ensures `HistoryWork::release_escapes` runs on every exit (including error paths) of
/// exact/literal history fallback scans.
pub(super) struct EscapeRelease<'h>(pub(super) &'h mut HistoryWork);

impl Drop for EscapeRelease<'_> {
    fn drop(&mut self) {
        self.0.release_escapes();
    }
}

/// Evaluates an uncovered ordinary field (`Input`/`Output` requesting `ToolResponse` before opt-in)
/// over `history.occurrences()` with `visible` gating before `FieldStats` consultation.
///
/// # Errors
///
/// Propagates [`CandidateError::History`] on archive/escape reads and [`CandidateError::Search`] on
/// validation, missing statistics, resource refusal, or interruption.
pub(super) fn search_ordinary_reopened_exact(
    history: &ReopenedHistory<'_>,
    ids: &SpanIds<'_>,
    visible: Option<&[bool]>,
    filter: &SearchRequest<'_>,
    mode: Mode<'_>,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<Candidates, CandidateError> {
    let field = filter.field;
    let mode_kind = mode.kind();
    let prepared = PreparedMode::prepare(mode, text_work)?;
    history_work.release_escapes();
    let guard = EscapeRelease(history_work);
    let wanted_field = field.name();
    let mut distinct = DistinctTexts::new(text_work);
    let mut associations: Charged<Association<'_>> = Charged::new(text_work, ChargeKind::Scratch);
    for item in history.occurrences(guard.0)? {
        let occ = item?;
        if occ.field != wanted_field {
            continue;
        }
        if let Some(vis) = visible
            && !vis[occ.row]
        {
            continue;
        }
        let Some(kind) = PartKind::from_name(occ.kind) else {
            continue;
        };
        if !filter.admits_part(kind, occ.role) {
            continue;
        }
        let slot = distinct.intern(occ.text, text_work)?;
        associations.push(
            Association {
                row: occ.row,
                role: occ.role,
                kind,
                message: occ.message,
                part: occ.part,
                slot,
            },
            text_work,
        )?;
    }
    let winners = evaluate_prepared_distinct(&distinct, &associations, ids, text_work, prepared)?;
    build_candidates(
        field,
        mode_kind,
        winners.len(),
        winners.iter().map(WinnerRef::as_winner),
        text_work,
    )
}

/// Selects either a live [`HistoryRegion`] or a [`ReopenedHistory`] for shared exact sensitive
/// search without duplicating extraction or reduction code.
pub(super) enum SensitiveRowSource<'a> {
    /// Live encoded region (`HistoryRegion::search`).
    Region(&'a HistoryRegion),
    /// Reopened immutable archive (`ReopenedHistoryTextIndex::search_history` fallback / literal).
    Reopened(&'a ReopenedHistory<'a>),
}

impl SensitiveRowSource<'_> {
    /// Owning history binding carrying the trace owner's sensitive attribute paths.
    const fn binding(&self) -> &HistoryBinding {
        match self {
            Self::Region(region) => region.binding(),
            Self::Reopened(archive) => archive.binding(),
        }
    }

    /// Streams non-null rows whose metadata mentions `fast_key`.
    fn for_each_row(
        &self,
        fast_key: &[u8],
        work: &mut HistoryWork,
        visit: impl FnMut(usize, &[u8], &[u8]) -> Result<(), SearchError>,
    ) -> Result<(), CandidateError> {
        let keys = [fast_key];
        match self {
            Self::Region(region) => region.for_each_sensitive_row(&keys, work, visit),
            Self::Reopened(archive) => archive.for_each_sensitive_row(&keys, work, visit),
        }
    }
}

/// Owned distinct-string and role interner backed by `TextWork`-charged arenas for sensitive exact
/// evaluation (independent of per-row reconstruction buffer lifetimes).
struct ArenaInterner {
    /// Packed UTF-8 bytes of all interned distinct texts and roles.
    arena: Charged<u8>,
    /// Byte spans `(start, end)` inside `arena` for each distinct text slot (`0..n`).
    text_spans: Charged<(usize, usize)>,
    /// Precomputed byte hashes parallel to `text_spans`.
    text_hashes: Charged<u64>,
    /// Open-addressing hash index over `text_spans`.
    text_index: SlotTable,
}

impl ArenaInterner {
    /// Allocates zero bytes upfront; all growth admits through `work`.
    fn new(work: &TextWork) -> Self {
        Self {
            arena: Charged::new(work, ChargeKind::Scratch),
            text_spans: Charged::new(work, ChargeKind::Scratch),
            text_hashes: Charged::new(work, ChargeKind::Scratch),
            text_index: SlotTable::new(work),
        }
    }

    /// Copies a role string into `arena` and returns its byte span.
    fn intern_role(
        &mut self,
        role: &str,
        work: &mut TextWork,
    ) -> Result<(usize, usize), SearchError> {
        let start = self.arena.len();
        self.arena.extend_from_slice(role.as_bytes(), work)?;
        Ok((start, self.arena.len()))
    }

    /// Returns the existing or newly allocated slot id for `text`, checked by exact bytes.
    fn intern_text(&mut self, text: &str, work: &mut TextWork) -> Result<u32, SearchError> {
        let hash = bytes_hash(text.as_bytes());
        if let Some(existing) = self.text_index.find(hash, |id| {
            let idx = id as usize;
            let (s, e) = self.text_spans[idx];
            self.text_hashes[idx] == hash && &self.arena[s..e] == text.as_bytes()
        }) {
            return Ok(existing);
        }
        let slot = u32::try_from(self.text_spans.len())
            .map_err(|_| invalid_search("distinct text count exceeds u32"))?;
        self.text_index.ensure(
            self.text_spans.len(),
            |id| self.text_hashes[id as usize],
            work,
        )?;
        let start = self.arena.len();
        self.arena.extend_from_slice(text.as_bytes(), work)?;
        let end = self.arena.len();
        self.text_spans.push((start, end), work)?;
        self.text_hashes.push(hash, work)?;
        self.text_index.insert(hash, slot);
        Ok(slot)
    }

    /// Resolves a stored `(start, end)` span as `&str`.
    fn str_at(&self, span: (usize, usize)) -> &str {
        std::str::from_utf8(&self.arena[span.0..span.1])
            .expect("arena bytes were copied from validated UTF-8")
    }
}

/// Owned association record for sensitive exact evaluation before A2 `(trace_id, span_id)` reduction.
#[derive(Clone, Copy)]
struct ArenaAssoc {
    /// Original batch row.
    row: usize,
    /// Role span in `ArenaInterner::arena`, if present.
    role: Option<(usize, usize)>,
    /// Recorded part kind.
    kind: PartKind,
    /// Original message ordinal.
    message: usize,
    /// Original part ordinal.
    part: usize,
    /// Interned text slot id.
    slot: u32,
}

/// Evaluates an authorized sensitive field over `source` via exact streaming extraction,
/// filtering by visibility, role, and part kind BEFORE consulting [`FieldStats`] or matching.
///
/// # Errors
///
/// Propagates [`CandidateError::History`] on archive/region reads and [`CandidateError::Search`] on
/// invalid modes, missing statistics, resource refusal, or work interruptions.
#[expect(
    clippy::too_many_arguments,
    reason = "shared exact sensitive evaluator across HistoryRegion and ReopenedHistory"
)]
pub(super) fn search_sensitive_rows(
    source: SensitiveRowSource<'_>,
    ids: &SpanIds<'_>,
    visible: Option<&[bool]>,
    filter: &SearchRequest<'_>,
    sensitive_field: SensitiveField,
    mode: Mode<'_>,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<Candidates, CandidateError> {
    let field = filter.field;
    let mode_kind = mode.kind();
    let prepared = PreparedMode::prepare(mode, text_work)?;

    let binding = source.binding();
    let Some(path) = bound_sensitive_path(binding, field) else {
        return build_candidates(
            field,
            mode_kind,
            0,
            std::iter::empty::<Winner<'_>>(),
            text_work,
        );
    };
    let fast_key = path[0].as_bytes();
    let mut interner = ArenaInterner::new(text_work);
    let mut assocs: Charged<ArenaAssoc> = Charged::new(text_work, ChargeKind::Scratch);
    let mut scratch = SensitiveScratch::new(text_work);

    source.for_each_row(fast_key, history_work, |row, meta, val| {
        if let Some(vis) = visible
            && !vis[row]
        {
            return Ok(());
        }
        extract_field_occurrences(
            meta,
            val,
            path,
            sensitive_field,
            &mut scratch,
            text_work,
            |occ, work| {
                if !filter.admits_part(occ.kind, occ.role) {
                    return Ok(true);
                }
                let role = occ
                    .role
                    .map(|r| interner.intern_role(r, work))
                    .transpose()?;
                let slot = interner.intern_text(occ.text, work)?;
                assocs.push(
                    ArenaAssoc {
                        row,
                        role,
                        kind: occ.kind,
                        message: occ.message,
                        part: occ.part,
                        slot,
                    },
                    work,
                )?;
                Ok(true)
            },
        )
    })?;
    drop(scratch);

    let mut strs: Charged<&str> =
        Charged::with_capacity(interner.text_spans.len(), text_work, ChargeKind::Scratch)?;
    for i in 0..interner.text_spans.len() {
        strs.push(interner.str_at(interner.text_spans[i]), text_work)?;
    }

    let mut distinct_proxy = DistinctTexts::new(text_work);
    for s in strs.iter() {
        distinct_proxy.values.push(*s, text_work)?;
    }
    let mut assoc_proxy: Charged<Association<'_>> =
        Charged::with_capacity(assocs.len(), text_work, ChargeKind::Scratch)?;
    for a in assocs.iter() {
        assoc_proxy.push(
            Association {
                row: a.row,
                role: a.role.map(|r| interner.str_at(r)),
                kind: a.kind,
                message: a.message,
                part: a.part,
                slot: a.slot,
            },
            text_work,
        )?;
    }

    let winners =
        evaluate_prepared_distinct(&distinct_proxy, &assoc_proxy, ids, text_work, prepared)?;

    build_candidates(
        field,
        mode_kind,
        winners.len(),
        winners.iter().map(WinnerRef::as_winner),
        text_work,
    )
}

/// Canonical `trace_id` and `span_id` columns resolved once from a region or archive batch.
pub(super) struct SpanIds<'a> {
    /// 16-byte trace identifier column.
    traces: &'a FixedSizeBinaryArray,
    /// 8-byte span identifier column.
    spans: &'a FixedSizeBinaryArray,
}

impl<'a> SpanIds<'a> {
    /// Resolves `trace_id` (16-byte) and `span_id` (8-byte) from `region`'s schema
    /// and retained columns without re-decoding `attributes`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] if either column is absent, duplicated,
    /// wrong type or width, mismatched in row count, or contains nulls.
    pub(super) fn resolve(region: &'a HistoryRegion) -> Result<Self, HistoryError> {
        let rest_len = region.rest.iter().count();
        Self::resolve_from_parts(
            &region.schema,
            region.attributes,
            rest_len,
            |i| region.rest.iter().nth(i),
            region.rows,
        )
    }

    /// Resolves `trace_id` (16-byte) and `span_id` (8-byte) from `unrelated` columns matching
    /// `binding`, optional `effective_field_id`, and `rows`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] if `binding` or identifier columns fail validation.
    pub(super) fn resolve_unrelated(
        unrelated: &'a UnrelatedColumns,
        binding: &HistoryBinding,
        effective_field_id: Option<i32>,
        rows: usize,
    ) -> Result<Self, HistoryError> {
        let bound_index =
            binding.resolve_schema_index_with_id(unrelated.schema(), effective_field_id)?;
        let cols = unrelated.columns();
        Self::resolve_from_parts(
            unrelated.schema(),
            bound_index,
            cols.len(),
            |i| cols.get(i),
            rows,
        )
    }

    /// Resolves `trace_id` and `span_id` from a schema, bound column index, and non-bound columns.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] if either column is missing, duplicated, malformed, or
    /// mismatched in row count.
    fn resolve_from_parts(
        schema: &'a SchemaRef,
        bound_index: usize,
        rest_len: usize,
        rest_at: impl Fn(usize) -> Option<&'a ArrayRef> + Copy,
        rows: usize,
    ) -> Result<Self, HistoryError> {
        if rest_len + 1 != schema.fields().len() {
            return Err(HistoryError::Input {
                detail: "unrelated columns count does not match schema minus bound column",
            });
        }
        Ok(Self {
            traces: Self::column(schema, bound_index, rest_at, rows, "trace_id", 16)?,
            spans: Self::column(schema, bound_index, rest_at, rows, "span_id", 8)?,
        })
    }

    /// Resolves one fixed-width non-null binary identifier column.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column fails schema, width, length,
    /// or null checks.
    fn column(
        schema: &'a SchemaRef,
        bound_index: usize,
        rest_at: impl Fn(usize) -> Option<&'a ArrayRef>,
        rows: usize,
        name: &str,
        width: i32,
    ) -> Result<&'a FixedSizeBinaryArray, HistoryError> {
        let mut indices = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| field.name() == name)
            .map(|(index, _)| index);
        let schema_index = indices.next().ok_or(HistoryError::Input {
            detail: "missing identifier column",
        })?;
        if indices.next().is_some() {
            return Err(HistoryError::Input {
                detail: "duplicate identifier column",
            });
        }
        if schema_index == bound_index {
            return Err(HistoryError::Input {
                detail: "identifier column cannot be attributes",
            });
        }
        let rest_index = if schema_index < bound_index {
            schema_index
        } else {
            schema_index - 1
        };
        let array = rest_at(rest_index).ok_or(HistoryError::Input {
            detail: "missing retained identifier column",
        })?;
        let binary = array
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .ok_or(HistoryError::Input {
                detail: "identifier column is not FixedSizeBinary",
            })?;
        if binary.value_length() != width {
            return Err(HistoryError::Input {
                detail: "identifier column has unexpected width",
            });
        }
        if binary.len() != rows || binary.null_count() > 0 {
            return Err(HistoryError::Input {
                detail: "identifier column contains nulls or wrong row count",
            });
        }
        Ok(binary)
    }

    /// Reads the `(trace_id, span_id)` pair for original batch `row`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] if `row` is out of bounds or invalid.
    pub(super) fn pair(&self, row: usize) -> Result<([u8; 16], [u8; 8]), HistoryError> {
        if row >= self.traces.len()
            || row >= self.spans.len()
            || !self.traces.is_valid(row)
            || !self.spans.is_valid(row)
        {
            return Err(HistoryError::Input {
                detail: "identifier row is out of bounds or null",
            });
        }
        let trace: [u8; 16] =
            self.traces
                .value(row)
                .try_into()
                .map_err(|_| HistoryError::Input {
                    detail: "trace_id width is not 16 bytes",
                })?;
        let span: [u8; 8] = self
            .spans
            .value(row)
            .try_into()
            .map_err(|_| HistoryError::Input {
                detail: "span_id width is not 8 bytes",
            })?;
        Ok((trace, span))
    }
}

/// Open-addressing hash table storing `u32` ids in a [`Charged`] buffer.
pub(super) struct SlotTable {
    /// Power-of-two probe slots; `EMPTY` marks unoccupied slots.
    slots: Charged<u32>,
}

impl SlotTable {
    /// Creates an empty table with no allocation.
    pub(super) fn new(work: &TextWork) -> Self {
        Self {
            slots: Charged::new(work, ChargeKind::Scratch),
        }
    }

    /// Ensures room for one more entry beside `existing` entries `0..existing` at <=50% load.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] if the larger table cannot be admitted; the
    /// existing table remains unchanged.
    pub(super) fn ensure(
        &mut self,
        existing: usize,
        hash_of: impl Fn(u32) -> u64,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let wanted = existing
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .ok_or_else(|| SearchError::Resource {
                detail: "lookup table size overflows usize".to_owned(),
            })?
            .max(MIN_SLOTS);
        if self.slots.len() >= wanted {
            return Ok(());
        }
        let size = wanted
            .checked_next_power_of_two()
            .ok_or_else(|| SearchError::Resource {
                detail: "lookup table power-of-two size overflows usize".to_owned(),
            })?;
        let mut table = Charged::with_capacity(size, work, ChargeKind::Scratch)?;
        table.extend_filled(size, EMPTY, work)?;
        let mut grown = Self { slots: table };
        for id in 0..existing {
            let id = u32::try_from(id).map_err(|_| invalid_search("lookup id exceeds u32"))?;
            grown.insert(hash_of(id), id);
        }
        *self = grown;
        Ok(())
    }

    /// Finds the first id in the probe chain of `hash` satisfying `matches`.
    pub(super) fn find(&self, hash: u64, mut matches: impl FnMut(u32) -> bool) -> Option<u32> {
        self.probe(hash)
            .map(|slot| self.slots[slot])
            .find(|id| matches(*id))
    }

    /// Inserts `id` at the end of `hash`'s probe chain; [`Self::ensure`] must precede it.
    pub(super) fn insert(&mut self, hash: u64, id: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let slot = (home(hash, mask) + self.probe(hash).count()) & mask;
        self.slots[slot] = id;
    }

    /// Iterates occupied slots in the probe chain of `hash`.
    fn probe(&self, hash: u64) -> impl Iterator<Item = usize> + '_ {
        let mask = self.slots.len().wrapping_sub(1);
        let start = (!self.slots.is_empty()).then(|| home(hash, mask));
        std::iter::successors(start, move |slot| Some((slot + 1) & mask))
            .take_while(|slot| self.slots[*slot] != EMPTY)
    }
}

/// Distinct eligible UTF-8 strings interned by exact bytes in charged storage.
pub(super) struct DistinctTexts<'a> {
    /// Borrowed distinct strings, passed directly to [`PreparedText::bind_strs`].
    values: Charged<&'a str>,
    /// Precomputed byte hashes parallel to `values`.
    hashes: Charged<u64>,
    /// Open-addressing index over `0..values.len()`.
    index: SlotTable,
}

impl<'a> DistinctTexts<'a> {
    /// Creates an empty exact-byte interner.
    pub(super) fn new(work: &TextWork) -> Self {
        Self {
            values: Charged::new(work, ChargeKind::Scratch),
            hashes: Charged::new(work, ChargeKind::Scratch),
            index: SlotTable::new(work),
        }
    }

    /// Returns the existing or newly assigned slot id for `text`, verifying hash
    /// collisions by exact UTF-8 byte equality.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] if table or vector growth is refused, or
    /// [`SearchError::Invalid`] if distinct text count exceeds `u32`.
    pub(super) fn intern(
        &mut self,
        text: &'a str,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        let hash = bytes_hash(text.as_bytes());
        if let Some(existing) = self.index.find(hash, |id| {
            let idx = id as usize;
            self.hashes[idx] == hash && self.values[idx].as_bytes() == text.as_bytes()
        }) {
            return Ok(existing);
        }
        let slot = u32::try_from(self.values.len())
            .map_err(|_| invalid_search("distinct text count exceeds u32"))?;
        self.index
            .ensure(self.values.len(), |id| self.hashes[id as usize], work)?;
        self.values.push(text, work)?;
        self.hashes.push(hash, work)?;
        self.index.insert(hash, slot);
        Ok(slot)
    }

    /// Returns all distinct borrowed strings in slot order.
    pub(super) fn as_slice(&self) -> &[&'a str] {
        &self.values
    }

    /// Returns the string at `slot`.
    fn get(&self, slot: usize) -> &'a str {
        self.values[slot]
    }
}

/// Compact link from one eligible history occurrence to its interned text slot and provenance.
#[derive(Clone, Copy)]
struct Association<'a> {
    /// Original batch row.
    row: usize,
    /// Recorded message role.
    role: Option<&'a str>,
    /// Recorded part kind.
    kind: PartKind,
    /// Original message ordinal.
    message: usize,
    /// Original part ordinal.
    part: usize,
    /// Interned text slot in [`DistinctTexts`].
    slot: u32,
}

/// Positive match evidence and optional score for one distinct text slot.
struct SlotMatch {
    /// First positive or literal byte range within the decoded text, when present.
    range: Option<(usize, usize)>,
    /// BM25 score when ranked, or `None` for filter and literal modes.
    score: Option<f64>,
}

/// Reduces evaluated occurrences in `associations` to the winning candidate per `(trace_id, span_id)`.
///
/// # Errors
///
/// Returns [`CandidateError::History`] if an identifier row cannot be read, or
/// [`CandidateError::Search`] on resource refusal or [`WorkUnit::Candidates`] interruption.
fn reduce_matches<'a>(
    distinct: &DistinctTexts<'a>,
    associations: &Charged<Association<'a>>,
    ids: &SpanIds<'_>,
    text: &mut TextWork,
    mut slot_match: impl FnMut(usize) -> Option<SlotMatch>,
) -> Result<Charged<WinnerRef<'a>>, CandidateError> {
    let mut winners: Charged<WinnerRef<'_>> = Charged::new(text, ChargeKind::Scratch);
    let mut winner_index = SlotTable::new(text);

    for (seq, assoc) in associations.iter().enumerate() {
        let Some(matched) = slot_match(assoc.slot as usize) else {
            continue;
        };
        text.advance(WorkUnit::Candidates, 1)?;
        let (trace_id, span_id) = ids.pair(assoc.row)?;
        let candidate = WinnerRef {
            trace_id,
            span_id,
            role: assoc.role,
            kind: assoc.kind,
            message: assoc.message,
            part: assoc.part,
            seq,
            range: matched.range,
            text: distinct.get(assoc.slot as usize),
            score: matched.score,
        };
        let hash = pair_hash(&trace_id, span_id);
        let existing = winner_index.find(hash, |id| {
            let w = &winners[id as usize];
            w.trace_id == trace_id && w.span_id == span_id
        });
        if let Some(winner_id) = existing {
            if candidate
                .rank_key()
                .beats(winners[winner_id as usize].rank_key())
            {
                winners[winner_id as usize] = candidate;
            }
        } else {
            let id = u32::try_from(winners.len())
                .map_err(|_| invalid_search("winner count exceeds u32"))?;
            winner_index.ensure(
                winners.len(),
                |existing| {
                    let w = &winners[existing as usize];
                    pair_hash(&w.trace_id, w.span_id)
                },
                text,
            )?;
            winners.push(candidate, text)?;
            winner_index.insert(hash, id);
        }
    }

    Ok(winners)
}

/// Borrowed candidate held in scratch during per-span reduction.
#[derive(Clone, Copy)]
struct WinnerRef<'a> {
    /// Canonical 16-byte trace identifier.
    trace_id: [u8; 16],
    /// Canonical 8-byte span identifier.
    span_id: [u8; 8],
    /// Recorded role.
    role: Option<&'a str>,
    /// Recorded part kind.
    kind: PartKind,
    /// Original message ordinal.
    message: usize,
    /// Original part ordinal.
    part: usize,
    /// Arrival sequence in the occurrence stream (orders nested texts within one part).
    seq: usize,
    /// Winning match range, if any.
    range: Option<(usize, usize)>,
    /// Winning decoded text.
    text: &'a str,
    /// BM25 score when ranked.
    score: Option<f64>,
}

impl<'a> WinnerRef<'a> {
    /// Returns the ordering key of this candidate.
    const fn rank_key(&self) -> RankKey {
        RankKey {
            score: self.score,
            message: self.message,
            part: self.part,
            seq: self.seq,
        }
    }

    /// Converts this reduction winner into a materializable [`Winner`].
    const fn as_winner(&self) -> Winner<'a> {
        Winner {
            trace_id: self.trace_id,
            span_id: self.span_id,
            role: self.role,
            kind: self.kind,
            message: self.message,
            part: self.part,
            range: self.range,
            text: self.text,
            score: self.score,
        }
    }
}

/// Owned-view winner passed to [`build_candidates`].
pub(super) struct Winner<'a> {
    /// Canonical 16-byte trace identifier.
    pub(super) trace_id: [u8; 16],
    /// Canonical 8-byte span identifier.
    pub(super) span_id: [u8; 8],
    /// Recorded role.
    pub(super) role: Option<&'a str>,
    /// Recorded part kind.
    pub(super) kind: PartKind,
    /// Original message ordinal.
    pub(super) message: usize,
    /// Original part ordinal.
    pub(super) part: usize,
    /// Winning match range, if any.
    pub(super) range: Option<(usize, usize)>,
    /// Winning decoded text.
    pub(super) text: &'a str,
    /// BM25 score when ranked.
    pub(super) score: Option<f64>,
}

/// Shared total comparison key for reduction and merge.
#[derive(Clone, Copy)]
pub(super) struct RankKey {
    /// Unrounded score (`None` when unscored).
    pub(super) score: Option<f64>,
    /// Original zero-based message ordinal.
    pub(super) message: usize,
    /// Original zero-based part ordinal.
    pub(super) part: usize,
    /// Nested occurrence arrival order within one recorded part.
    pub(super) seq: usize,
}

impl RankKey {
    /// Returns `true` iff `self` strictly outranks `incumbent`.
    pub(super) fn beats(self, incumbent: Self) -> bool {
        if let (Some(a), Some(b)) = (self.score, incumbent.score) {
            if a > b {
                return true;
            }
            if a < b {
                return false;
            }
        }
        (self.message, self.part, self.seq) < (incumbent.message, incumbent.part, incumbent.seq)
    }
}

/// Output-charged streaming builder producing [`Candidates`] without intermediate `Vec`s.
pub(super) struct CandidateBuilder {
    /// Target searched field.
    field: Field,
    /// Search mode tag.
    mode: CandidateMode,
    /// Output-charged entry table.
    entries: Charged<CandidateEntry>,
    /// Output-charged packed UTF-8 roles and excerpts.
    bytes: Charged<u8>,
}

impl CandidateBuilder {
    /// Creates an empty builder backed by `ChargeKind::Output` reservations.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::Search`] with [`SearchError::Resource`] if initial entry
    /// reservation is refused.
    pub(super) fn with_capacity(
        field: Field,
        mode: CandidateMode,
        count: usize,
        work: &mut TextWork,
    ) -> Result<Self, CandidateError> {
        let entries = Charged::with_capacity(count, work, ChargeKind::Output)?;
        let bytes = Charged::new(work, ChargeKind::Output);
        Ok(Self {
            field,
            mode,
            entries,
            bytes,
        })
    }

    /// Appends one winning candidate directly into output-charged buffers.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::Search`] with [`SearchError::Resource`] on output admission
    /// refusal.
    pub(super) fn push(
        &mut self,
        w: Winner<'_>,
        work: &mut TextWork,
    ) -> Result<(), CandidateError> {
        let role = if let Some(role) = w.role {
            let start = self.bytes.len();
            self.bytes.extend_from_slice(role.as_bytes(), work)?;
            Some((start, self.bytes.len()))
        } else {
            None
        };
        let text_start = self.bytes.len();
        self.bytes.extend_from_slice(w.text.as_bytes(), work)?;
        let text = (text_start, self.bytes.len());
        self.entries.push(
            CandidateEntry {
                trace_id: w.trace_id,
                span_id: w.span_id,
                role,
                kind: w.kind,
                message: w.message,
                part: w.part,
                range: w.range,
                text,
                score: w.score,
            },
            work,
        )?;
        Ok(())
    }

    /// Consumes this builder and returns the completed [`Candidates`].
    pub(super) fn finish(self) -> Candidates {
        Candidates {
            field: self.field,
            mode: self.mode,
            entries: self.entries,
            bytes: self.bytes,
        }
    }
}

/// Materializes winning candidates into output-charged [`Candidates`].
///
/// # Errors
///
/// Returns [`CandidateError::Search`] with [`SearchError::Resource`] if the
/// output buffers cannot be admitted against `work`.
pub(super) fn build_candidates<'a>(
    field: Field,
    mode: CandidateMode,
    count: usize,
    winners: impl Iterator<Item = Winner<'a>> + Clone,
    work: &mut TextWork,
) -> Result<Candidates, CandidateError> {
    let total_bytes: usize = winners
        .clone()
        .map(|w| w.text.len() + w.role.map_or(0, str::len))
        .sum();
    let mut entries = Charged::with_capacity(count, work, ChargeKind::Output)?;
    let mut bytes = Charged::with_capacity(total_bytes, work, ChargeKind::Output)?;
    for w in winners {
        let role = if let Some(role) = w.role {
            let start = bytes.len();
            bytes.extend_from_slice(role.as_bytes(), work)?;
            Some((start, bytes.len()))
        } else {
            None
        };
        let text_start = bytes.len();
        bytes.extend_from_slice(w.text.as_bytes(), work)?;
        let text = (text_start, bytes.len());
        entries.push(
            CandidateEntry {
                trace_id: w.trace_id,
                span_id: w.span_id,
                role,
                kind: w.kind,
                message: w.message,
                part: w.part,
                range: w.range,
                text,
                score: w.score,
            },
            work,
        )?;
    }
    Ok(Candidates {
        field,
        mode,
        entries,
        bytes,
    })
}

/// Incremental Knuth-Morris-Pratt byte matcher for case-sensitive UTF-8 literal scans.
///
/// Builds its prefix failure table once in [`ChargeKind::Scratch`] while metering
/// [`WorkUnit::InputBytes`], then streams each haystack in bounded windows with zero overlap
/// re-scans.
pub(super) struct LiteralMatcher<'a> {
    /// Non-empty UTF-8 pattern bytes.
    pattern: &'a [u8],
    /// Longest proper prefix-suffix lengths for `pattern`, charged to `TextWork` scratch.
    lps: Charged<u32>,
}

impl<'a> LiteralMatcher<'a> {
    /// Builds the KMP prefix table for non-empty `pattern`, metering pattern bytes through
    /// [`WorkUnit::InputBytes`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] if `pattern.len()` exceeds `u32`,
    /// [`SearchError::Resource`] if table admission is refused, or
    /// [`SearchError::Cancelled`] / [`SearchError::Deadline`] observed at an input-byte bound.
    pub(super) fn build(pattern: &'a [u8], work: &mut TextWork) -> Result<Self, SearchError> {
        let len = pattern.len();
        if u32::try_from(len).is_err() {
            return Err(invalid_search("literal pattern exceeds u32 length"));
        }
        let mut lps = Charged::with_capacity(len, work, ChargeKind::Scratch)?;
        if len > 0 {
            work.input_room(1)?;
            lps.push(0, work)?;
            work.advance(WorkUnit::InputBytes, 1)?;
        }
        let mut matched = 0usize;
        let mut cursor = 1usize;
        while cursor < len {
            let room = work.input_room(1)?;
            let limit = (cursor + room).min(len);
            let mut pos = cursor;
            while pos < limit {
                let b = pattern[pos];
                while matched > 0 && b != pattern[matched] {
                    matched = lps[matched - 1] as usize;
                }
                if b == pattern[matched] {
                    matched += 1;
                }
                lps.push(
                    u32::try_from(matched)
                        .map_err(|_| invalid_search("literal pattern exceeds u32 length"))?,
                    work,
                )?;
                pos += 1;
            }
            work.advance(WorkUnit::InputBytes, pos - cursor)?;
            cursor = pos;
        }
        Ok(Self { pattern, lps })
    }

    /// Streams `haystack` in chunks bounded by [`WorkUnit::InputBytes`] and returns the byte
    /// range of the first exact match, if any.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] observed at an input-byte
    /// bound.
    pub(super) fn find_first(
        &self,
        haystack: &str,
        work: &mut TextWork,
    ) -> Result<Option<(usize, usize)>, SearchError> {
        let bytes = haystack.as_bytes();
        let mut matched = 0usize;
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            let room = work.input_room(1)?;
            let limit = (cursor + room).min(bytes.len());
            let mut hit: Option<(usize, usize)> = None;
            let mut pos = cursor;
            while pos < limit {
                let b = bytes[pos];
                while matched > 0 && b != self.pattern[matched] {
                    matched = self.lps[matched - 1] as usize;
                }
                if b == self.pattern[matched] {
                    matched += 1;
                }
                pos += 1;
                if matched == self.pattern.len() {
                    hit = Some((pos - self.pattern.len(), pos));
                    break;
                }
            }
            record_literal_window_bytes(pos - cursor);
            work.advance(WorkUnit::InputBytes, pos - cursor)?;
            if let Some(range) = hit {
                return Ok(Some(range));
            }
            cursor = pos;
        }
        Ok(None)
    }
}

/// Computes a deterministic 64-bit hash of `bytes`.
pub(super) fn bytes_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write_usize(bytes.len());
    hasher.write(bytes);
    hasher.finish()
}

/// Computes a deterministic 64-bit hash of a `(trace_id, span_id)` pair.
pub(super) fn pair_hash(trace_id: &[u8; 16], span_id: [u8; 8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(trace_id);
    hasher.write(&span_id);
    hasher.finish()
}

/// Builds a [`SearchError::Invalid`] error with the given detail message.
pub(super) fn invalid_search(detail: impl Into<String>) -> SearchError {
    SearchError::Invalid {
        detail: detail.into(),
    }
}

/// Computes the initial probe slot for `hash` in a table of `mask + 1` slots.
fn home(hash: u64, mask: usize) -> usize {
    let low = usize::from_le_bytes(
        hash.to_le_bytes()[..size_of::<usize>()]
            .try_into()
            .unwrap_or([0; size_of::<usize>()]),
    );
    low & mask
}

#[cfg(test)]
thread_local! {
    /// Largest single literal-scan byte window observed on this thread.
    static MAX_LITERAL_WINDOW_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Records the number of bytes examined in one literal scan window in tests.
#[inline]
fn record_literal_window_bytes(bytes: usize) {
    #[cfg(test)]
    MAX_LITERAL_WINDOW_BYTES.with(|cell| cell.set(cell.get().max(bytes)));
    #[cfg(not(test))]
    let _ = bytes;
}

/// Runs `operation` and returns its result alongside the largest single literal
/// scan byte window observed on this thread.
#[cfg(test)]
pub(super) fn observe_max_literal_window_bytes_for_test<R>(
    operation: impl FnOnce() -> R,
) -> (R, usize) {
    let previous = MAX_LITERAL_WINDOW_BYTES.with(|cell| cell.replace(0));
    let result = operation();
    let max_bytes = MAX_LITERAL_WINDOW_BYTES.with(|cell| cell.replace(previous));
    (result, max_bytes)
}
