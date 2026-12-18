//! Sparse history search over [`ReopenedHistoryTextIndex`] and [`ReopenedHistory`].
//!
//! Evaluates predicates per sealed region through `ReopenedTextIndex::evaluate_sparse`,
//! filtering candidate unique text slots by visibility, logical field, part kind, and role
//! via lazy CRC32C-verified reverse-map pages BEFORE consulting [`FieldStats`]. Matching
//! eligible slots expand through DFS Euler endpoint intervals `[ep_lo, ep_hi)` with
//! [`WorkUnit::Postings`] metering inside dense endpoint intervals and reduce per
//! `(trace_id, span_id)` using the exact A2 [`RankKey`] comparator, lazily resolving role and
//! excerpt text only for winning spans.

use super::HistoryWork;
use super::archive::ReopenedHistory;
use super::archive::UnrelatedColumns;
use super::binding::{LogicalField, SensitiveField};
use super::format::ReopenedRegion;
use super::postings::{
    CANONICAL_SCOPE_ID, RegionDirEntry, ReopenedHistoryTextIndex, SlotOccSpan, corrupt_search,
};
use super::search::{
    CandidateBuilder, CandidateError, CandidateMode, Candidates, EscapeRelease, Field,
    LiteralMatcher, Mode, PartKind, RankKey, SearchRequest, SensitiveRowSource, SlotTable, SpanIds,
    Winner, build_candidates, invalid_search, pair_hash, search_ordinary_reopened_exact,
    search_sensitive_rows,
};
use super::sensitive::{as_sensitive_field, extract_direct_slice};
use crate::vortex::text::{
    ChargeKind, Charged, ChargedString, FieldStats, PreparedText, SearchError, SparseMatches,
    TextWork, WorkUnit,
};

/// One expanded matching occurrence emitted before A2 `(trace_id, span_id)` reduction.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(super) struct ExpandedOccurrence {
    /// Original batch row index.
    pub(super) row: usize,
    /// Region-local (or global canonical) role id, or `NO_ROLE`.
    pub(super) role_id: u32,
    /// Base role offset in `RoleDir`.
    pub(super) role_base: u32,
    /// Available role count in the scope of `role_base`.
    pub(super) role_count: u32,
    /// Recorded part kind (`Text` or `ToolResponse`).
    pub(super) kind: PartKind,
    /// Zero-based message ordinal.
    pub(super) message: usize,
    /// Zero-based part ordinal within that message.
    pub(super) part: usize,
    /// First positive or literal match byte range within the excerpt text, if any.
    pub(super) range: Option<(usize, usize)>,
}

/// Non-test slim metadata passed during streaming candidate reduction.
#[derive(Clone, Copy)]
struct OccurrenceCandidate {
    /// Original batch row index.
    row: usize,
    /// Region-local (or global canonical) role id, or `NO_ROLE`.
    role_id: u32,
    /// Base role offset in `RoleDir`.
    role_base: u32,
    /// Available role count in the scope of `role_base`.
    role_count: u32,
    /// Recorded part kind (`Text` or `ToolResponse`).
    kind: PartKind,
    /// Zero-based message ordinal.
    message: usize,
    /// Zero-based part ordinal within that message.
    part: usize,
    /// Zero-based text ordinal within that part.
    text_ordinal: usize,
    /// Whether this occurrence originates from a canonical fallback row.
    is_canonical: bool,
    /// First positive or literal match byte range within the excerpt text, if any.
    range: Option<(usize, usize)>,
    /// BM25 score when ranked, or `None` for filter and literal searches.
    score: Option<f64>,
    /// Lazy locator for the winning excerpt text.
    excerpt: ExcerptLocator,
}

/// Lazy single-part or single-row locator resolving winning candidate excerpts without decoding
/// non-winning message bodies.
#[derive(Clone, Copy, Debug)]
enum ExcerptLocator {
    /// Occurrence inside a sealed region part.
    Sealed {
        /// Region index inside `ReopenedHistory` (`region_idx`, NOT `region_number`).
        region_idx: usize,
        /// Part id inside that region.
        part_id: u32,
        /// Text ordinal inside that part.
        text_ordinal: usize,
    },
    /// Occurrence inside a canonical fallback row.
    Canonical {
        /// Logical field inside the canonical row.
        field: LogicalField,
    },
    /// Occurrence inside a standalone opted-in sensitive field row, addressed by exact `value` slice.
    Sensitive {
        /// Byte offset inside the row's Variant `value` bytes.
        val_off: u32,
        /// Byte length inside the row's Variant `value` bytes.
        val_len: u32,
        /// Whether the recorded byte slice requires JSON unescaping.
        escaped: bool,
    },
}

/// Compact winning candidate slot held in scratch before lazy excerpt materialization.
#[derive(Clone, Copy)]
struct WinnerSlot {
    /// Canonical 16-byte trace identifier.
    trace_id: [u8; 16],
    /// Canonical 8-byte span identifier.
    span_id: [u8; 8],
    /// Original batch row index.
    row: usize,
    /// Role offset in `RoleDir`.
    role_base: u32,
    /// Role count in the owning scope.
    role_count: u32,
    /// Role id or `NO_ROLE`.
    role_id: u32,
    /// Part kind.
    kind: PartKind,
    /// Message ordinal.
    message: usize,
    /// Part ordinal.
    part: usize,
    /// Text ordinal inside the part.
    text_ordinal: usize,
    /// Whether canonical fallback supplied this winner.
    is_canonical: bool,
    /// First match byte range, if present.
    range: Option<(usize, usize)>,
    /// Unrounded BM25 score, when ranked.
    score: Option<f64>,
    /// Single-part or canonical excerpt locator.
    excerpt: ExcerptLocator,
}

impl WinnerSlot {
    /// Returns the total ordering key matching [`super::search::RankKey`].
    const fn rank_key(&self) -> (RankKey, (bool, usize, usize)) {
        (
            RankKey {
                score: self.score,
                message: self.message,
                part: self.part,
                seq: 0,
            },
            (self.is_canonical, self.row, self.text_ordinal),
        )
    }
}

/// Compares two candidate rank keys identically to A2 [`RankKey::beats`] with exact tie order
/// `(is_canonical, row, text_ordinal)` matching `Occurrences`.
fn winner_beats(
    candidate: (RankKey, (bool, usize, usize)),
    incumbent: (RankKey, (bool, usize, usize)),
) -> bool {
    if let (Some(a), Some(b)) = (candidate.0.score, incumbent.0.score) {
        if a > b {
            return true;
        }
        if a < b {
            return false;
        }
    }
    let lhs = (candidate.0.message, candidate.0.part, candidate.1);
    let rhs = (incumbent.0.message, incumbent.0.part, incumbent.1);
    lhs < rhs
}

/// Ensures `WorkUnit::Postings` has room before inspecting one endpoint or canonical occurrence so
/// dense hidden endpoint intervals respect cancellation and deadline bounds.
///
/// # Errors
///
/// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] if interrupted at a posting
/// check boundary.
fn meter_posting_step(work: &mut TextWork) -> Result<(), SearchError> {
    if work.room(WorkUnit::Postings) == 0 {
        work.check()?;
    }
    work.advance(WorkUnit::Postings, 1)
}

/// Resolves the `text_ordinal`-th UTF-8 string of `part_id` inside `region` lazily without decoding
/// any other part or row.
///
/// # Errors
///
/// Returns [`super::HistoryError::Corrupt`] when `part_id`, `text_ordinal`, or UTF-8 is invalid.
fn region_part_text<'a>(
    region: &ReopenedRegion<'a>,
    part_id: u32,
    text_ordinal: usize,
) -> Result<&'a str, super::HistoryError> {
    let part = region.part_record(part_id)?;
    if text_ordinal >= part.texts_len {
        return Err(super::HistoryError::Corrupt {
            region: region.region_number(),
            detail: "text ordinal out of bounds",
        });
    }
    region.text_str(part, part.texts_start + text_ordinal)
}

impl<'a> ReopenedHistoryTextIndex<'a> {
    /// Searches `request.field` across this reopened history posting + reverse-map archive using
    /// `history` only for lazy winning excerpt reads (plus `unrelated` for `trace_id`/`span_id`),
    /// applying optional row `visible`, role, kind, and field eligibility BEFORE consulting
    /// `FieldStats`.
    ///
    /// Diagnostic counters are recorded on `text_work.observations()` only when diagnostics are
    /// enabled; disabled diagnostics perform zero counter updates.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::History`] if `unrelated` identifier columns, `history` consistency,
    /// or lazy excerpt reads fail, and [`CandidateError::Search`] on invalid requests, visibility
    /// length mismatch, profile mismatch, resource refusal, corruption, or interruption.
    pub fn search_history(
        &self,
        history: &ReopenedHistory<'a>,
        unrelated: &UnrelatedColumns,
        visible: Option<&[bool]>,
        request: SearchRequest<'_>,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Candidates, CandidateError> {
        history_work.check_cancelled(0)?;
        text_work.check()?;
        if self.row_count() != history.row_count() {
            return Err(
                invalid_search("history text index row count disagrees with archive").into(),
            );
        }
        if let Some(vis) = visible
            && vis.len() != self.row_count()
        {
            return Err(invalid_search("visibility slice length disagrees with archive").into());
        }
        let ids = SpanIds::resolve_unrelated(
            unrelated,
            history.binding(),
            history.containing_field_id(),
            self.row_count(),
        )?;

        let field = request.field;
        let mode_kind = request.mode.kind();
        let filter = SearchRequest {
            field,
            roles: request.roles,
            kinds: request.kinds,
            mode: Mode::Literal(""),
        };

        if let Mode::Literal(pattern) = request.mode {
            if let Some(sensitive_field) = as_sensitive_field(field) {
                return search_sensitive_rows(
                    SensitiveRowSource::Reopened(history),
                    &ids,
                    visible,
                    &filter,
                    sensitive_field,
                    Mode::Literal(pattern),
                    history_work,
                    text_work,
                );
            }
            return search_literal_fallback(
                history,
                &ids,
                visible,
                &filter,
                pattern,
                history_work,
                text_work,
            );
        }

        if !self.covers_request(field, request.kinds, history.binding())? {
            if let Some(sensitive_field) = as_sensitive_field(field) {
                return search_sensitive_rows(
                    SensitiveRowSource::Reopened(history),
                    &ids,
                    visible,
                    &filter,
                    sensitive_field,
                    request.mode,
                    history_work,
                    text_work,
                );
            }
            return search_ordinary_reopened_exact(
                history,
                &ids,
                visible,
                &filter,
                request.mode,
                history_work,
                text_work,
            );
        }

        let (prepared, stats) = match request.mode {
            Mode::Filter(predicate) => (PreparedText::prepare(predicate, false, text_work)?, None),
            Mode::Rank(predicate, stats) => (
                PreparedText::prepare(predicate, true, text_work)?,
                Some(stats),
            ),
            Mode::Literal(_) => unreachable!("literal mode returned above"),
        };

        if let Some(sensitive_field) = as_sensitive_field(field) {
            if !self.has_sensitive() {
                return build_candidates(
                    field,
                    mode_kind,
                    0,
                    std::iter::empty::<Winner<'_>>(),
                    text_work,
                );
            }
            let mut winners: Charged<WinnerSlot> = Charged::new(text_work, ChargeKind::Scratch);
            let mut winner_index = SlotTable::new(text_work);
            self.for_each_matching_sensitive_occurrence(
                sensitive_field,
                visible,
                &filter,
                &prepared,
                stats,
                text_work,
                |occ, work| {
                    work.advance(WorkUnit::Candidates, 1)?;
                    let (trace_id, span_id) = ids.pair(occ.row)?;
                    let candidate = WinnerSlot {
                        trace_id,
                        span_id,
                        row: occ.row,
                        role_base: occ.role_base,
                        role_count: occ.role_count,
                        role_id: occ.role_id,
                        kind: occ.kind,
                        message: occ.message,
                        part: occ.part,
                        text_ordinal: occ.text_ordinal,
                        is_canonical: occ.is_canonical,
                        range: occ.range,
                        score: occ.score,
                        excerpt: occ.excerpt,
                    };
                    let hash = pair_hash(&trace_id, span_id);
                    let existing = winner_index.find(hash, |id| {
                        let w = &winners[id as usize];
                        w.trace_id == trace_id && w.span_id == span_id
                    });
                    if let Some(idx) = existing {
                        if winner_beats(candidate.rank_key(), winners[idx as usize].rank_key()) {
                            winners[idx as usize] = candidate;
                        }
                    } else {
                        let id = u32::try_from(winners.len())
                            .map_err(|_| invalid_search("winner count exceeds u32"))?;
                        winner_index.ensure(winners.len(), work)?;
                        winners.push(candidate, work)?;
                        winner_index.insert(hash, id);
                    }
                    Ok(())
                },
            )?;
            return materialize_winners(
                self,
                history,
                &winners,
                field,
                mode_kind,
                history_work,
                text_work,
            );
        }

        let Some(wanted_field) = field.logical_field() else {
            unreachable!("sensitive fields handled above");
        };
        if !history.binding().contains_logical_field(wanted_field) {
            return build_candidates(
                field,
                mode_kind,
                0,
                std::iter::empty::<Winner<'_>>(),
                text_work,
            );
        }

        let mut winners: Charged<WinnerSlot> = Charged::new(text_work, ChargeKind::Scratch);
        let mut winner_index = SlotTable::new(text_work);

        self.for_each_matching_occurrence(
            history,
            visible,
            &filter,
            &prepared,
            stats,
            history_work,
            text_work,
            |occ, work| {
                work.advance(WorkUnit::Candidates, 1)?;
                let (trace_id, span_id) = ids.pair(occ.row)?;
                let candidate = WinnerSlot {
                    trace_id,
                    span_id,
                    row: occ.row,
                    role_base: occ.role_base,
                    role_count: occ.role_count,
                    role_id: occ.role_id,
                    kind: occ.kind,
                    message: occ.message,
                    part: occ.part,
                    text_ordinal: occ.text_ordinal,
                    is_canonical: occ.is_canonical,
                    range: occ.range,
                    score: occ.score,
                    excerpt: occ.excerpt,
                };
                let hash = pair_hash(&trace_id, span_id);
                let existing = winner_index.find(hash, |id| {
                    let w = &winners[id as usize];
                    w.trace_id == trace_id && w.span_id == span_id
                });
                if let Some(idx) = existing {
                    if winner_beats(candidate.rank_key(), winners[idx as usize].rank_key()) {
                        winners[idx as usize] = candidate;
                    }
                } else {
                    let id = u32::try_from(winners.len())
                        .map_err(|_| invalid_search("winner count exceeds u32"))?;
                    winner_index.ensure(winners.len(), work)?;
                    winners.push(candidate, work)?;
                    winner_index.insert(hash, id);
                }
                Ok(())
            },
        )?;

        materialize_winners(
            self,
            history,
            &winners,
            field,
            mode_kind,
            history_work,
            text_work,
        )
    }

    /// Collects all visible, filter-eligible matching occurrences BEFORE A2 `(trace_id, span_id)`
    /// reduction so acceptance tests can verify exact A1 occurrence-multiset and span-membership
    /// parity.
    ///
    /// # Errors
    ///
    /// Propagates validation, corruption, resource, and interruption errors from sparse evaluation
    /// and lazy reverse-map reads.
    #[cfg(test)]
    pub(super) fn collect_visible_occurrences(
        &self,
        history: &ReopenedHistory<'a>,
        visible: Option<&[bool]>,
        request: SearchRequest<'_>,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
    ) -> Result<Vec<ExpandedOccurrence>, CandidateError> {
        let filter = SearchRequest {
            field: request.field,
            roles: request.roles,
            kinds: request.kinds,
            mode: Mode::Literal(""),
        };
        let (prepared, stats) = match request.mode {
            Mode::Filter(predicate) => (PreparedText::prepare(predicate, false, text_work)?, None),
            Mode::Rank(predicate, stats) => (
                PreparedText::prepare(predicate, true, text_work)?,
                Some(stats),
            ),
            Mode::Literal(_) => {
                return Err(
                    invalid_search("collect_visible_occurrences expects lexical mode").into(),
                );
            }
        };
        let mut out = Vec::new();
        self.for_each_matching_occurrence(
            history,
            visible,
            &filter,
            &prepared,
            stats,
            history_work,
            text_work,
            |occ, _| {
                out.push(ExpandedOccurrence {
                    row: occ.row,
                    role_id: occ.role_id,
                    role_base: occ.role_base,
                    role_count: occ.role_count,
                    kind: occ.kind,
                    message: occ.message,
                    part: occ.part,
                    range: occ.range,
                });
                Ok(())
            },
        )?;
        Ok(out)
    }

    /// Evaluates `prepared` sparsely across sealed regions (and optional canonical fallback),
    /// calling `emit` for every visible, eligible occurrence without decoding message text bodies.
    ///
    /// # Errors
    ///
    /// Returns [`CandidateError::Search`] or [`CandidateError::History`] on invalid bounds,
    /// corrupt reverse-map/posting pages, missing `FieldStats`, resource refusal, or interruption.
    #[expect(
        clippy::too_many_arguments,
        reason = "streams sparse evaluated occurrences directly into reduction or parity checks"
    )]
    fn for_each_matching_occurrence(
        &self,
        history: &ReopenedHistory<'a>,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        prepared: &PreparedText,
        stats: Option<&FieldStats>,
        history_work: &mut HistoryWork,
        text_work: &mut TextWork,
        mut emit: impl FnMut(OccurrenceCandidate, &mut TextWork) -> Result<(), CandidateError>,
    ) -> Result<(), CandidateError> {
        let Some(wanted_field) = request.field.logical_field() else {
            return Ok(());
        };
        if !history.binding().contains_logical_field(wanted_field) {
            return Ok(());
        }
        if self.region_count() != history.region_count() {
            return Err(
                invalid_search("history text index region count disagrees with archive").into(),
            );
        }

        for reg_idx in 0..self.region_count() {
            history_work.check_cancelled(reg_idx)?;
            text_work.check()?;
            let dir = self.region_dir_entry(reg_idx, text_work)?;
            let Some(region) = history.region(reg_idx) else {
                return Err(corrupt_search("missing region in history archive").into());
            };
            if dir.region_number != region.region_number() as u64 {
                return Err(corrupt_search("region number mismatch").into());
            }
            if dir.slot_count == 0 {
                continue;
            }
            let text_idx = self.open_region_text_index(&dir, text_work)?;
            let sparse: SparseMatches =
                text_idx.evaluate_sparse(prepared, stats, true, text_work, |slot, work| {
                    self.slot_is_eligible(&dir, slot, wanted_field, visible, request, work)
                })?;
            for m in sparse.iter() {
                text_work.record(|p| &mut p.history_slot_expansions, 1);
                let span = self.slot_span(dir.slot_start, dir.slot_count, m.slot, text_work)?;
                let range = m.first_range.as_ref().map(|r| (r.start, r.end));
                self.expand_region_slot(
                    &dir,
                    reg_idx,
                    span,
                    wanted_field,
                    visible,
                    request,
                    range,
                    m.score,
                    text_work,
                    &mut emit,
                )?;
            }
        }

        if self.has_canonical() {
            let (canon_start, canon_count) = self.canonical_slot_window();
            let total_roles = self.total_roles()?;
            let canon_idx = self.open_canonical_text_index(text_work)?;
            let sparse: SparseMatches =
                canon_idx.evaluate_sparse(prepared, stats, true, text_work, |slot, work| {
                    self.canonical_slot_is_eligible(
                        canon_start,
                        canon_count,
                        total_roles,
                        slot,
                        wanted_field,
                        visible,
                        request,
                        work,
                    )
                })?;
            for m in sparse.iter() {
                text_work.record(|p| &mut p.history_slot_expansions, 1);
                let span = self.slot_span(canon_start, canon_count, m.slot, text_work)?;
                let range = m.first_range.as_ref().map(|r| (r.start, r.end));
                let mut inner_err: Option<CandidateError> = None;
                self.visit_canonical_occurrences(span, text_work, |text_work, occ| {
                    meter_posting_step(text_work)?;
                    if occ.field != wanted_field {
                        return Ok(true);
                    }
                    let row = usize::try_from(occ.row)
                        .map_err(|_| corrupt_search("canonical row overflows usize"))?;
                    if row >= self.row_count() {
                        return Err(corrupt_search("canonical row out of bounds"));
                    }
                    if let Some(vis) = visible
                        && !vis[row]
                    {
                        return Ok(true);
                    }
                    if !self.admits_occ_role_kind(
                        0,
                        total_roles,
                        occ.role_id,
                        occ.kind,
                        request,
                        text_work,
                    )? {
                        return Ok(true);
                    }
                    text_work.record(|p| &mut p.history_occurrences_expanded, 1);
                    let candidate = OccurrenceCandidate {
                        row,
                        role_id: occ.role_id,
                        role_base: 0,
                        role_count: total_roles,
                        kind: occ.kind,
                        message: occ.message as usize,
                        part: occ.part_ordinal as usize,
                        text_ordinal: occ.text_ordinal as usize,
                        is_canonical: true,
                        range,
                        score: m.score,
                        excerpt: ExcerptLocator::Canonical { field: occ.field },
                    };
                    if let Err(err) = emit(candidate, text_work) {
                        inner_err = Some(err);
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                if let Some(err) = inner_err {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Returns `true` iff `slot` in region `dir` has at least one occurrence matching `visible`,
    /// `wanted_field`, `request.kinds`, and `request.roles`, stopping on first witness so
    /// [`FieldStats`] lookups are skipped completely for ineligible slots.
    ///
    /// Both `SlotOccurrences` (including rejected occurrences) and dense endpoint intervals under
    /// `[ep_lo, ep_hi)` meter [`WorkUnit::Postings`] so large/hidden-heavy spans remain
    /// cancellable and deadline-bounded.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on out-of-bounds reverse-map records or page CRC32C failures,
    /// [`SearchError::Resource`] on cross-page role refusal, or interruption observed during
    /// occurrence or dense endpoint checks.
    fn slot_is_eligible(
        &self,
        dir: &RegionDirEntry,
        slot: u32,
        wanted_field: LogicalField,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        let span = self.slot_span(dir.slot_start, dir.slot_count, slot, work)?;
        let field_bit = 1_u8 << wanted_field.tag();
        let mut eligible = false;
        self.visit_slot_occurrences(dir, span, work, |work, occ| {
            meter_posting_step(work)?;
            if !kind_matches(request.field, request.kinds, occ.kind) {
                return Ok(true);
            }
            let interval = self.node_interval(dir, occ.node_id, work)?;
            if (interval.field_mask & field_bit) == 0 {
                return Ok(true);
            }
            if !request.roles.is_empty()
                && !self.admits_occ_role_kind(
                    dir.role_start,
                    dir.role_count,
                    occ.role_id,
                    occ.kind,
                    request,
                    work,
                )?
            {
                return Ok(true);
            }
            if let Some(vis) = visible {
                self.visit_node_endpoints(dir, interval, work, |work, ep| {
                    meter_posting_step(work)?;
                    let row = usize::try_from(ep.row)
                        .map_err(|_| corrupt_search("endpoint row overflows usize"))?;
                    if row >= self.row_count() {
                        return Err(corrupt_search("endpoint row out of bounds"));
                    }
                    if ep.field == wanted_field && vis[row] {
                        eligible = true;
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                if eligible {
                    return Ok(false);
                }
            } else {
                eligible = true;
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(eligible)
    }

    /// Expands all eligible occurrences of `span` inside `dir` in `(slot_occ, endpoint)` order.
    ///
    /// # Errors
    ///
    /// Propagates reverse-map corruption, resource refusal, or interruption from `emit`.
    #[expect(
        clippy::too_many_arguments,
        reason = "expands one verified sparse slot match without allocating intermediate collections"
    )]
    fn expand_region_slot(
        &self,
        dir: &RegionDirEntry,
        reg_idx: usize,
        span: SlotOccSpan,
        wanted_field: LogicalField,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        range: Option<(usize, usize)>,
        score: Option<f64>,
        text_work: &mut TextWork,
        emit: &mut impl FnMut(OccurrenceCandidate, &mut TextWork) -> Result<(), CandidateError>,
    ) -> Result<(), CandidateError> {
        let field_bit = 1_u8 << wanted_field.tag();
        let mut inner_err: Option<CandidateError> = None;
        self.visit_slot_occurrences(dir, span, text_work, |text_work, occ| {
            meter_posting_step(text_work)?;
            if !kind_matches(request.field, request.kinds, occ.kind) {
                return Ok(true);
            }
            let interval = self.node_interval(dir, occ.node_id, text_work)?;
            if (interval.field_mask & field_bit) == 0 {
                return Ok(true);
            }
            if !request.roles.is_empty()
                && !self.admits_occ_role_kind(
                    dir.role_start,
                    dir.role_count,
                    occ.role_id,
                    occ.kind,
                    request,
                    text_work,
                )?
            {
                return Ok(true);
            }
            self.visit_node_endpoints(dir, interval, text_work, |text_work, ep| {
                meter_posting_step(text_work)?;
                if ep.field != wanted_field {
                    return Ok(true);
                }
                let row = usize::try_from(ep.row)
                    .map_err(|_| corrupt_search("endpoint row overflows usize"))?;
                if row >= self.row_count() {
                    return Err(corrupt_search("endpoint row out of bounds"));
                }
                if let Some(vis) = visible
                    && !vis[row]
                {
                    return Ok(true);
                }
                text_work.record(|p| &mut p.history_occurrences_expanded, 1);
                let candidate = OccurrenceCandidate {
                    row,
                    role_id: occ.role_id,
                    role_base: dir.role_start,
                    role_count: dir.role_count,
                    kind: occ.kind,
                    message: interval.message as usize,
                    part: occ.part_ordinal as usize,
                    text_ordinal: occ.text_ordinal as usize,
                    is_canonical: false,
                    range,
                    score,
                    excerpt: ExcerptLocator::Sealed {
                        region_idx: reg_idx,
                        part_id: occ.part_id,
                        text_ordinal: occ.text_ordinal as usize,
                    },
                };
                if let Err(err) = emit(candidate, text_work) {
                    inner_err = Some(err);
                    return Ok(false);
                }
                Ok(true)
            })?;
            Ok(inner_err.is_none())
        })?;
        if let Some(err) = inner_err {
            return Err(err);
        }
        Ok(())
    }

    /// Returns `true` iff canonical `slot` has at least one visible, field-, kind-, and role-
    /// eligible occurrence.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on invalid canonical spans or page CRC32C failure, or
    /// interruption observed during dense canonical occurrence checks.
    #[expect(
        clippy::too_many_arguments,
        reason = "eligibility check mirrors region slot_is_eligible for canonical rows"
    )]
    fn canonical_slot_is_eligible(
        &self,
        canon_start: u32,
        canon_count: u32,
        total_roles: u32,
        slot: u32,
        wanted_field: LogicalField,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        let span = self.slot_span(canon_start, canon_count, slot, work)?;
        let mut eligible = false;
        self.visit_canonical_occurrences(span, work, |work, occ| {
            meter_posting_step(work)?;
            if occ.field != wanted_field {
                return Ok(true);
            }
            let row = usize::try_from(occ.row)
                .map_err(|_| corrupt_search("canonical row overflows usize"))?;
            if row >= self.row_count() {
                return Err(corrupt_search("canonical row out of bounds"));
            }
            if let Some(vis) = visible
                && !vis[row]
            {
                return Ok(true);
            }
            if !self.admits_occ_role_kind(0, total_roles, occ.role_id, occ.kind, request, work)? {
                return Ok(true);
            }
            eligible = true;
            Ok(false)
        })?;
        Ok(eligible)
    }

    /// Checks kind and optional role filter using lazy role lookup only when `request.roles` is
    /// non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if `role_id` or its page CRC32C fails validation, and
    /// [`SearchError::Resource`] if a cross-page role buffer cannot be admitted.
    fn admits_occ_role_kind(
        &self,
        role_base: u32,
        role_count: u32,
        role_id: u32,
        kind: PartKind,
        request: &SearchRequest<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        if !kind_matches(request.field, request.kinds, kind) {
            return Ok(false);
        }
        if request.roles.is_empty() {
            return Ok(true);
        }
        let role = self.role_str(role_base, role_count, role_id, work)?;
        Ok(role.as_str().is_some_and(|r| request.roles.contains(&r)))
    }

    /// Evaluates `prepared` sparsely over opted-in `Section::Sensitive`, gating eligibility by
    /// `sensitive_field`, visibility, role, and kind BEFORE `FieldStats`.
    ///
    /// # Errors
    ///
    /// Propagates index/reverse-map corruption, missing `FieldStats`, resource refusal, or work
    /// interruption errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "streams sparse opted-in sensitive matches into winner reduction"
    )]
    fn for_each_matching_sensitive_occurrence(
        &self,
        sensitive_field: SensitiveField,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        prepared: &PreparedText,
        stats: Option<&FieldStats>,
        text_work: &mut TextWork,
        mut emit: impl FnMut(OccurrenceCandidate, &mut TextWork) -> Result<(), CandidateError>,
    ) -> Result<(), CandidateError> {
        let wanted_field = Field::from_tag(sensitive_field.tag())
            .ok_or_else(|| corrupt_search("invalid sensitive field tag"))?;
        let total_roles = self.total_roles()?;

        if self.has_sensitive_text_blob() {
            let sens_idx = self.open_sensitive_text_index(text_work)?;
            let sparse: SparseMatches =
                sens_idx.evaluate_sparse(prepared, stats, true, text_work, |slot, work| {
                    let span = self.sensitive_slot_span(slot, work)?;
                    self.sensitive_span_is_eligible(
                        total_roles,
                        span,
                        wanted_field,
                        visible,
                        request,
                        work,
                    )
                })?;
            for m in sparse.iter() {
                text_work.record(|p| &mut p.history_slot_expansions, 1);
                let span = self.sensitive_slot_span(m.slot, text_work)?;
                let range = m.first_range.as_ref().map(|r| (r.start, r.end));
                self.emit_sensitive_span_occurrences(
                    total_roles,
                    span,
                    wanted_field,
                    visible,
                    request,
                    range,
                    m.score,
                    text_work,
                    &mut emit,
                )?;
            }
        }

        if self.has_shared_sensitive() {
            self.visit_shared_sensitive_scopes(text_work, |scope_id, work| {
                if scope_id == CANONICAL_SCOPE_ID {
                    if self.has_canonical() {
                        let canon_idx = self.open_canonical_text_index(work)?;
                        self.evaluate_shared_sensitive_scope(
                            CANONICAL_SCOPE_ID,
                            total_roles,
                            &canon_idx,
                            wanted_field,
                            visible,
                            request,
                            prepared,
                            stats,
                            work,
                            &mut emit,
                        )?;
                    }
                } else {
                    let dir = self.region_dir_entry(scope_id as usize, work)?;
                    let text_idx = self.open_region_text_index(&dir, work)?;
                    self.evaluate_shared_sensitive_scope(
                        scope_id,
                        total_roles,
                        &text_idx,
                        wanted_field,
                        visible,
                        request,
                        prepared,
                        stats,
                        work,
                        &mut emit,
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Evaluates `prepared` against an ordinary region or canonical `ReopenedTextIndex` on behalf
    /// of shared standalone sensitive slots belonging to `scope_id`, enforcing visibility, field,
    /// kind, and role gates before consulting `FieldStats`.
    ///
    /// # Errors
    ///
    /// Propagates index/reverse-map corruption, missing `FieldStats`, resource refusal, or work
    /// interruption errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "shared evaluation of ordinary region/canonical slots for opted-in sensitive fields"
    )]
    fn evaluate_shared_sensitive_scope(
        &self,
        scope_id: u32,
        total_roles: u32,
        text_idx: &crate::vortex::text::ReopenedTextIndex<'_>,
        wanted_field: Field,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        prepared: &PreparedText,
        stats: Option<&FieldStats>,
        text_work: &mut TextWork,
        emit: &mut impl FnMut(OccurrenceCandidate, &mut TextWork) -> Result<(), CandidateError>,
    ) -> Result<(), CandidateError> {
        let sparse: SparseMatches =
            text_idx.evaluate_sparse(prepared, stats, true, text_work, |slot, work| {
                let Some(span) = self.find_shared_sensitive_span(scope_id, slot, work)? else {
                    return Ok(false);
                };
                self.sensitive_span_is_eligible(
                    total_roles,
                    span,
                    wanted_field,
                    visible,
                    request,
                    work,
                )
            })?;
        for m in sparse.iter() {
            text_work.record(|p| &mut p.history_slot_expansions, 1);
            let Some(span) = self.find_shared_sensitive_span(scope_id, m.slot, text_work)? else {
                return Err(corrupt_search("matched shared sensitive slot disappeared").into());
            };
            let range = m.first_range.as_ref().map(|r| (r.start, r.end));
            self.emit_sensitive_span_occurrences(
                total_roles,
                span,
                wanted_field,
                visible,
                request,
                range,
                m.score,
                text_work,
                emit,
            )?;
        }
        Ok(())
    }

    /// Streams eligible `SensitiveOccRecord` entries in `span` into `emit`.
    ///
    /// # Errors
    ///
    /// Propagates occurrence decoding, visibility/role checks, or downstream `emit` errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "shared emission path for standalone and shared sensitive spans"
    )]
    fn emit_sensitive_span_occurrences(
        &self,
        total_roles: u32,
        span: SlotOccSpan,
        wanted_field: Field,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        range: Option<(usize, usize)>,
        score: Option<f64>,
        text_work: &mut TextWork,
        emit: &mut impl FnMut(OccurrenceCandidate, &mut TextWork) -> Result<(), CandidateError>,
    ) -> Result<(), CandidateError> {
        let mut inner_err: Option<CandidateError> = None;
        self.visit_sensitive_occurrences(span, text_work, |text_work, occ| {
            meter_posting_step(text_work)?;
            if occ.field != wanted_field {
                return Ok(true);
            }
            let row = usize::try_from(occ.row)
                .map_err(|_| corrupt_search("sensitive row overflows usize"))?;
            if row >= self.row_count() {
                return Err(corrupt_search("sensitive row out of bounds"));
            }
            if let Some(vis) = visible
                && !vis[row]
            {
                return Ok(true);
            }
            if !self.admits_occ_role_kind(
                0,
                total_roles,
                occ.role_id,
                occ.kind,
                request,
                text_work,
            )? {
                return Ok(true);
            }
            text_work.record(|p| &mut p.history_occurrences_expanded, 1);
            let candidate = OccurrenceCandidate {
                row,
                role_id: occ.role_id,
                role_base: 0,
                role_count: total_roles,
                kind: occ.kind,
                message: occ.message as usize,
                part: occ.part_ordinal as usize,
                text_ordinal: occ.text_ordinal as usize,
                is_canonical: false,
                range,
                score,
                excerpt: ExcerptLocator::Sensitive {
                    val_off: occ.val_off,
                    val_len: occ.val_len,
                    escaped: occ.escaped,
                },
            };
            if let Err(err) = emit(candidate, text_work) {
                inner_err = Some(err);
                return Ok(false);
            }
            Ok(true)
        })?;
        if let Some(err) = inner_err {
            return Err(err);
        }
        Ok(())
    }

    /// Returns `true` iff standalone sensitive occurrence range `span` has at least one visible,
    /// field-, kind-, and role-eligible occurrence before `FieldStats` lookup.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on out-of-bounds spans or page CRC32C failure, or
    /// interruption observed during occurrence metering.
    fn sensitive_span_is_eligible(
        &self,
        total_roles: u32,
        span: SlotOccSpan,
        wanted_field: Field,
        visible: Option<&[bool]>,
        request: &SearchRequest<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        let mut eligible = false;
        self.visit_sensitive_occurrences(span, work, |work, occ| {
            meter_posting_step(work)?;
            if occ.field != wanted_field {
                return Ok(true);
            }
            let row = usize::try_from(occ.row)
                .map_err(|_| corrupt_search("sensitive row overflows usize"))?;
            if row >= self.row_count() {
                return Err(corrupt_search("sensitive row out of bounds"));
            }
            if let Some(vis) = visible
                && !vis[row]
            {
                return Ok(true);
            }
            if !self.admits_occ_role_kind(0, total_roles, occ.role_id, occ.kind, request, work)? {
                return Ok(true);
            }
            eligible = true;
            Ok(false)
        })?;
        Ok(eligible)
    }
}

/// Checks whether `kind` matches the caller's optional `kinds` filter (`[]` admits `Text` on
/// ordinary/other fields and both `Text | ToolResponse` on standalone `Field::ToolCallResult`).
fn kind_matches(field: Field, kinds: &[PartKind], kind: PartKind) -> bool {
    if kinds.is_empty() {
        match field {
            Field::ToolCallResult => matches!(kind, PartKind::Text | PartKind::ToolResponse),
            _ => kind == PartKind::Text,
        }
    } else {
        kinds.contains(&kind)
    }
}

/// Lazily resolves roles and single-part excerpts ONLY for final winning spans directly into
/// output-charged [`Candidates`] with zero uncharged heap allocations.
///
/// # Errors
///
/// Returns [`CandidateError::History`] if excerpt resolution fails and [`CandidateError::Search`]
/// on role corruption or output resource refusal.
fn materialize_winners<'a>(
    index: &ReopenedHistoryTextIndex<'a>,
    history: &ReopenedHistory<'a>,
    winners: &Charged<WinnerSlot>,
    field: Field,
    mode: CandidateMode,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<Candidates, CandidateError> {
    let mut builder = CandidateBuilder::with_capacity(field, mode, winners.len(), text_work)?;
    let mut canon_buf: Charged<u8> = Charged::new(text_work, ChargeKind::Scratch);
    let mut sens_buf = ChargedString::new(text_work, ChargeKind::Scratch);
    for slot in winners.iter() {
        let role = index.role_str(slot.role_base, slot.role_count, slot.role_id, text_work)?;
        let role_str = role.as_str();
        text_work.record(|p| &mut p.history_excerpt_reads, 1);
        let text: &str = match slot.excerpt {
            ExcerptLocator::Sealed {
                region_idx,
                part_id,
                text_ordinal,
            } => {
                let Some(region) = history.region(region_idx) else {
                    return Err(corrupt_search("missing winning excerpt region").into());
                };
                region_part_text(region, part_id, text_ordinal)?
            }
            ExcerptLocator::Canonical { field: logical } => {
                canon_buf.clear();
                history.canonical_occurrence_text(
                    slot.row,
                    logical,
                    slot.message,
                    slot.part,
                    slot.text_ordinal,
                    &mut canon_buf,
                    history_work,
                    text_work,
                )?;
                std::str::from_utf8(&canon_buf)
                    .map_err(|_| corrupt_search("canonical excerpt utf8 invalid"))?
            }
            ExcerptLocator::Sensitive {
                val_off,
                val_len,
                escaped,
            } => {
                sens_buf.clear();
                history.visit_row_attributes(slot.row, history_work, |_meta, val| {
                    extract_direct_slice(val, val_off, val_len, escaped, &mut sens_buf, text_work)
                })?;
                sens_buf.as_str()
            }
        };
        builder.push(
            Winner {
                trace_id: slot.trace_id,
                span_id: slot.span_id,
                role: role_str,
                kind: slot.kind,
                message: slot.message,
                part: slot.part,
                range: slot.range,
                text,
                score: slot.score,
            },
            text_work,
        )?;
    }
    Ok(builder.finish())
}

/// Evaluates `Mode::Literal` over `history` occurrences with `visible` gating and exact A2 tie rules,
/// releasing both `HistoryWork` escapes and `TextWork` scratch reservations before returning.
///
/// # Errors
///
/// Returns [`CandidateError::Search`] when `pattern` is empty or admission/interruption fires, and
/// [`CandidateError::History`] if reading `history` or `ids` fails.
fn search_literal_fallback(
    history: &ReopenedHistory<'_>,
    ids: &SpanIds<'_>,
    visible: Option<&[bool]>,
    request: &SearchRequest<'_>,
    pattern: &str,
    history_work: &mut HistoryWork,
    text_work: &mut TextWork,
) -> Result<Candidates, CandidateError> {
    if pattern.is_empty() {
        return Err(invalid_search("literal search pattern must not be empty").into());
    }
    let matcher = LiteralMatcher::build(pattern.as_bytes(), text_work)?;
    let wanted_field_name = request.field.name();
    let guard = EscapeRelease(history_work);
    let result = {
        let mut winners: Charged<Winner<'_>> = Charged::new(text_work, ChargeKind::Scratch);
        let mut winner_index = SlotTable::new(text_work);
        let mut tie_keys: Charged<(RankKey, usize)> = Charged::new(text_work, ChargeKind::Scratch);

        for (seq, item) in history.occurrences(guard.0)?.enumerate() {
            let occ = item?;
            if occ.field != wanted_field_name {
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
            if !request.admits_part(kind, occ.role) {
                continue;
            }
            let Some(range) = matcher.find_first(occ.text, text_work)? else {
                continue;
            };
            text_work.advance(WorkUnit::Candidates, 1)?;
            let (trace_id, span_id) = ids.pair(occ.row)?;
            let key = RankKey {
                score: None,
                message: occ.message,
                part: occ.part,
                seq,
            };
            let hash = pair_hash(&trace_id, span_id);
            let candidate = Winner {
                trace_id,
                span_id,
                role: occ.role,
                kind,
                message: occ.message,
                part: occ.part,
                range: Some(range),
                text: occ.text,
                score: None,
            };
            if let Some(idx) = winner_index.find(hash, |id| {
                let w = &winners[id as usize];
                w.trace_id == trace_id && w.span_id == span_id
            }) {
                let inc = tie_keys[idx as usize];
                if key.beats(RankKey {
                    seq: inc.1,
                    ..inc.0
                }) {
                    winners[idx as usize] = candidate;
                    tie_keys[idx as usize] = (key, seq);
                }
            } else {
                let id = u32::try_from(winners.len())
                    .map_err(|_| invalid_search("winner count exceeds u32"))?;
                winner_index.ensure(winners.len(), text_work)?;
                winners.push(candidate, text_work)?;
                tie_keys.push((key, seq), text_work)?;
                winner_index.insert(hash, id);
            }
        }

        build_candidates(
            request.field,
            CandidateMode::Literal,
            winners.len(),
            winners.iter().map(|w| Winner {
                trace_id: w.trace_id,
                span_id: w.span_id,
                role: w.role,
                kind: w.kind,
                message: w.message,
                part: w.part,
                range: w.range,
                text: w.text,
                score: None,
            }),
            text_work,
        )
    };
    drop(guard);
    result
}
