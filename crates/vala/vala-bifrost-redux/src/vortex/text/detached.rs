//! Detached immutable byte-range reader over encoded file-local text postings.
//!
//! [`ReopenedTextIndex`] binds strictly to borrowed immutable byte ranges
//! ([`TextIndexRanges`]) with no access to Arrow batches, builder state, or
//! original body text. Selective operations open and touch only the ranges they
//! require:
//! - Term counts and non-phrase filters read only `Dictionary`, `Ids`, and
//!   `Nulls` (when nulls exist).
//! - Unscored phrases additionally read `Positions` only for rows containing all
//!   terms of a candidate phrase.
//! - Scored non-phrase queries read `Frequencies` and `Lengths` only for matched
//!   rows that contribute to the score, never reading `Positions`.
//! - Evidence queries (`matches`) additionally read `Positions` for satisfied
//!   positive clauses.
//!
//! Every temporary buffer is admitted via [`Charged`] against [`TextWork`], and
//! every decoding loop respects [`WorkUnit`] bounds and releases all grants on
//! completion, corruption, refusal, cancellation, or deadline expiry.

use std::ops::{Deref, Range};

use super::PreparedText;
use super::analyzer::verify_profile;
use super::answer::{Answer, Hit};
use super::error::{SearchError, coordinate};
use super::eval::{DetachedGroup, DetachedRow, DetachedSections, Evaluator};
use super::format::{
    DictionaryView, LengthsView, NullsView, ProbeNeighborhood, TextIndexHeader, TextIndexRanges,
    ValidatedKey, decode_ids_block, decode_u32_varint,
};
use super::index::BLOCK;
use super::pattern::{PatternDictionary, expand_patterns};
use super::query::{Node, Query};
use super::stats::FieldStats;
use super::work::{ChargeKind, Charged, TextWork, WorkUnit};

/// One matching slot produced by [`ReopenedTextIndex::evaluate_sparse`].
#[derive(Debug, Clone, PartialEq)]
pub(in crate::vortex) struct SparseSlotMatch {
    /// Matching slot/row ID in `0..row_count`, in strictly ascending order.
    pub(in crate::vortex) slot: u32,
    /// First positive match byte range in the slot's source text when
    /// `need_evidence` was requested and a positive clause matched.
    pub(in crate::vortex) first_range: Option<Range<usize>>,
    /// Unrounded BM25 score when `FieldStats` were supplied, else `None`.
    pub(in crate::vortex) score: Option<f64>,
}

/// Output-admitted sparse slot matches returned by [`ReopenedTextIndex::evaluate_sparse`].
///
/// Holds its buffer against [`ChargeKind::Output`] until dropped, so peak
/// output memory scales with matching eligible slots rather than `row_count`.
#[derive(Debug)]
pub(in crate::vortex) struct SparseMatches {
    /// Matching eligible slots in strictly ascending `slot` order.
    hits: Charged<SparseSlotMatch>,
}

impl SparseMatches {
    /// Returns the number of matching eligible slots.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "consumed by sibling crate::vortex history readers"
        )
    )]
    #[must_use]
    pub(in crate::vortex) fn len(&self) -> usize {
        self.hits.len()
    }

    /// Returns `true` when zero eligible slots matched.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "consumed by sibling crate::vortex history readers"
        )
    )]
    #[must_use]
    pub(in crate::vortex) fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    /// Borrows the matching slots in ascending `slot` order.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "consumed by sibling crate::vortex history readers"
        )
    )]
    #[must_use]
    pub(in crate::vortex) fn as_slice(&self) -> &[SparseSlotMatch] {
        &self.hits
    }

    /// Iterates over the matching slots in ascending `slot` order.
    pub(in crate::vortex) fn iter(&self) -> std::slice::Iter<'_, SparseSlotMatch> {
        self.hits.iter()
    }
}

impl Deref for SparseMatches {
    /// Slice of sparse slot matches ordered by ascending slot ID.
    type Target = [SparseSlotMatch];

    /// Borrows the matching slots as a slice.
    fn deref(&self) -> &[SparseSlotMatch] {
        &self.hits
    }
}

/// One decoded posting entry awaiting row-major grouping.
#[derive(Debug, Clone, Copy)]
struct PostingRef<'a> {
    /// Row index in `0..row_count`.
    row: u32,
    /// Query slot ID (`< term_count` for literals, else `term_count + pattern`).
    slot: u32,
    /// Validated normalized key bytes.
    key_bytes: &'a [u8],
    /// Global posting entry index in the detached index.
    entry_idx: u32,
}

/// Summary properties of a compiled [`Query`] inspected once per evaluation.
#[derive(Debug, Clone, Copy)]
struct QueryShape {
    /// Whether any node is a `Phrase` or `Proximity`.
    has_phrases: bool,
    /// Whether any node is a `Not` (so empty rows can evaluate to `true`).
    has_negation: bool,
}

impl QueryShape {
    /// Inspects `0..=query.root()` without allocating.
    fn of(query: &Query) -> Self {
        let mut has_phrases = false;
        let mut has_negation = false;
        for id in 0..=query.root() {
            match query.node_at(id) {
                Node::Phrase { .. } => has_phrases = true,
                Node::Not(_) => has_negation = true,
                _ => {}
            }
        }
        Self {
            has_phrases,
            has_negation,
        }
    }

    /// Returns whether a non-null row with zero matching postings evaluates to
    /// `true` under `query`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] if large-query scratch admission fails.
    fn matches_empty(self, query: &Query, work: &mut TextWork) -> Result<bool, SearchError> {
        if !self.has_negation {
            return Ok(false);
        }
        let root = query.root() as usize;
        if root < u128::BITS as usize {
            let mut bits = 0u128;
            for id in 0..=query.root() {
                let truth = match query.node_at(id) {
                    Node::And(left, right) => {
                        ((bits >> left) & 1) == 1 && ((bits >> right) & 1) == 1
                    }
                    Node::Or(left, right) => {
                        ((bits >> left) & 1) == 1 || ((bits >> right) & 1) == 1
                    }
                    Node::Not(inner) => ((bits >> inner) & 1) == 0,
                    _ => false,
                };
                if truth {
                    bits |= 1u128 << id;
                }
            }
            return Ok(((bits >> root) & 1) == 1);
        }
        let mut truths = Charged::with_capacity(root + 1, work, ChargeKind::Scratch)?;
        for id in 0..=query.root() {
            let truth = match query.node_at(id) {
                Node::And(left, right) => truths[left as usize] && truths[right as usize],
                Node::Or(left, right) => truths[left as usize] || truths[right as usize],
                Node::Not(inner) => !truths[inner as usize],
                _ => false,
            };
            truths.push(truth, work)?;
        }
        Ok(truths[root])
    }
}

/// Detached range reader bound solely to supplied immutable byte slices.
///
/// Holds no original body text, `RecordBatch`, or builder state.
#[derive(Debug, Clone, Copy)]
pub struct ReopenedTextIndex<'a> {
    /// Validated index header metadata.
    header: TextIndexHeader<'a>,
    /// Validated dictionary view.
    dict: DictionaryView<'a>,
    /// Validated null validity bitmap view.
    nulls: NullsView<'a>,
    /// Raw delta-varint `Ids` section slice.
    ids: &'a [u8],
    /// Raw `Frequencies` section slice, opened lazily only when scoring.
    frequencies_bytes: Option<&'a [u8]>,
    /// Raw `Lengths` section slice, opened lazily only when scoring.
    lengths_bytes: Option<&'a [u8]>,
    /// Raw `Positions` section slice, opened lazily only for phrases or evidence.
    positions_bytes: Option<&'a [u8]>,
}

impl<'a> ReopenedTextIndex<'a> {
    /// Opens a detached reader over `ranges` without reading unused optional
    /// sections (`frequencies`, `lengths`, `positions`).
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] on analyzer profile mismatch,
    /// [`SearchError::Corrupt`] when the header, dictionary framing, or
    /// required null bitmap is invalid, and interruptions observed at entry.
    pub fn open(ranges: TextIndexRanges<'a>, work: &mut TextWork) -> Result<Self, SearchError> {
        verify_profile()?;
        work.check()?;
        let header = TextIndexHeader::parse(ranges.header)?;
        work.record(|probe| &mut probe.range_reads, 1);
        let dict = DictionaryView::open(
            ranges.dictionary,
            header.term_count(),
            header.posting_count(),
            ranges.ids.len(),
        )?;
        work.record(|probe| &mut probe.range_reads, 1);
        let nulls = NullsView::open(ranges.nulls, header.has_nulls(), header.row_count())?;
        if nulls.has_nulls() {
            work.record(|probe| &mut probe.range_reads, 1);
        }
        Ok(Self {
            header,
            dict,
            nulls,
            ids: ranges.ids,
            frequencies_bytes: ranges.frequencies,
            lengths_bytes: ranges.lengths,
            positions_bytes: ranges.positions,
        })
    }

    /// Slices and opens a detached reader from a complete encoded archive buffer.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when archive framing is invalid, plus
    /// the errors of [`Self::open`].
    pub fn open_archive(bytes: &'a [u8], work: &mut TextWork) -> Result<Self, SearchError> {
        let ranges = TextIndexRanges::from_archive(bytes)?;
        Self::open(ranges, work)
    }

    /// Returns the validated header metadata.
    #[must_use]
    pub const fn header(&self) -> TextIndexHeader<'a> {
        self.header
    }

    /// Returns the positive field ID covered by this index.
    #[must_use]
    pub const fn field_id(&self) -> i32 {
        self.header.field_id()
    }

    /// Returns the analyzer revision string recorded in the header.
    #[must_use]
    pub const fn analyzer(&self) -> &'a str {
        self.header.analyzer()
    }

    /// Returns the number of final-order rows covered by this index.
    #[must_use]
    pub const fn row_count(&self) -> u32 {
        self.header.row_count()
    }

    /// Returns the number of distinct dictionary terms.
    #[must_use]
    pub const fn term_count(&self) -> usize {
        self.dict.term_count()
    }

    /// Returns whether this index covers `expected_field_id` under
    /// `expected_analyzer`.
    #[must_use]
    pub fn is_compatible(&self, expected_field_id: i32, expected_analyzer: &str) -> bool {
        self.header.field_id() == expected_field_id && self.header.analyzer() == expected_analyzer
    }

    /// Opens a block reader over the ascending row IDs of normalized `key`.
    ///
    /// Reads only `Dictionary` and `Ids`, reserving one [`BLOCK`]-entry
    /// scratch buffer when `key` is present and zero bytes when `key` is absent.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if dictionary offsets are malformed,
    /// [`SearchError::Resource`] when the block buffer is refused, and
    /// interruptions observed at the entry check.
    pub fn posting_reader<'w>(
        &self,
        key: &str,
        work: &'w mut TextWork,
    ) -> Result<DetachedPostingReader<'a, 'w>, SearchError> {
        work.check()?;
        work.record(|probe| &mut probe.dictionary_lookups, 1);
        let cursor = match self.dict.find(key.as_bytes(), work)? {
            Some((term, _)) => {
                work.record(|probe| &mut probe.range_reads, 1);
                Some(DetachedCursor::new(self, term)?)
            }
            None => None,
        };
        let block = cursor
            .is_some()
            .then(|| Charged::with_capacity(BLOCK, work, ChargeKind::Scratch))
            .transpose()?;
        Ok(DetachedPostingReader {
            work,
            cursor,
            block,
        })
    }

    /// Counts matching rows (`truth == Some(true)`) for `query` without
    /// scoring or collecting position evidence.
    ///
    /// Reads `Positions` only when `query` contains a phrase or proximity node;
    /// never reads `Frequencies`, `Lengths`, or original bodies.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`], [`SearchError::Corrupt`],
    /// [`SearchError::Resource`], and interruptions from work checks.
    pub fn count(&self, query: &PreparedText, work: &mut TextWork) -> Result<u64, SearchError> {
        self.count_query(&query.query, work)
    }

    /// Evaluates per-row SQL 3-valued truth for `query` without scoring or
    /// collecting position evidence.
    ///
    /// Reads `Positions` only when `query` contains a phrase or proximity node;
    /// never reads `Frequencies`, `Lengths`, or original bodies.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`], [`SearchError::Corrupt`],
    /// [`SearchError::Resource`], and interruptions from work checks.
    pub fn filter(&self, query: &PreparedText, work: &mut TextWork) -> Result<Answer, SearchError> {
        self.filter_query(&query.query, work)
    }

    /// Evaluates per-row truth and unrounded BM25 scores for `query` under
    /// `stats` without collecting position/source-range evidence.
    ///
    /// Reads `Positions` only when `query` contains a phrase or proximity node;
    /// reads `Frequencies` and `Lengths` only for scoring rows.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for negative-only queries or incomplete
    /// `stats`, plus [`SearchError::Corrupt`], [`SearchError::Resource`], and
    /// work interruptions.
    pub fn score(
        &self,
        query: &PreparedText,
        stats: &FieldStats,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        self.score_query(&query.query, stats, work)
    }

    /// Evaluates full matching truth, positions, original byte offsets, and
    /// optional BM25 scores matching [`super::BatchText::exact`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`], [`SearchError::Corrupt`],
    /// [`SearchError::Resource`], and work interruptions.
    pub fn matches(
        &self,
        query: &PreparedText,
        stats: Option<&FieldStats>,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        self.matches_query(&query.query, stats, work)
    }

    /// Counts matching rows for compiled `query`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`], [`SearchError::Corrupt`],
    /// [`SearchError::Resource`], and interruptions from work checks.
    pub(super) fn count_query(
        &self,
        query: &Query,
        work: &mut TextWork,
    ) -> Result<u64, SearchError> {
        self.evaluate_internal(query, None, false, None, work)
    }

    /// Evaluates per-row filter truth for compiled `query`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`], [`SearchError::Corrupt`],
    /// [`SearchError::Resource`], and interruptions from work checks.
    pub(super) fn filter_query(
        &self,
        query: &Query,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        let mut answer = Answer::new(self.header.row_count() as usize, false, work)?;
        self.evaluate_internal(query, None, false, Some(&mut answer), work)?;
        Ok(answer)
    }

    /// Evaluates per-row truth and scores for compiled `query`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`], [`SearchError::Invalid`] for
    /// negative-only queries or incomplete statistics, [`SearchError::Corrupt`],
    /// [`SearchError::Resource`], and interruptions from work checks.
    pub(super) fn score_query(
        &self,
        query: &Query,
        stats: &FieldStats,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        let mut answer = Answer::new(self.header.row_count() as usize, true, work)?;
        self.evaluate_internal(query, Some(stats), false, Some(&mut answer), work)?;
        Ok(answer)
    }

    /// Evaluates full matches (positions, source offsets, optional scores) for
    /// compiled `query`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`], [`SearchError::Invalid`] for
    /// negative-only scored queries or incomplete statistics,
    /// [`SearchError::Corrupt`], [`SearchError::Resource`], and interruptions
    /// from work checks.
    pub(super) fn matches_query(
        &self,
        query: &Query,
        stats: Option<&FieldStats>,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        let mut answer = Answer::new(self.header.row_count() as usize, stats.is_some(), work)?;
        self.evaluate_internal(query, stats, true, Some(&mut answer), work)?;
        Ok(answer)
    }

    /// Reads and validates the exact analyzed token count of `slot` from
    /// [`TextSection::Lengths`](super::TextSection::Lengths) without reading
    /// `Frequencies`, `Positions`, or original body text.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] on analyzer mismatch,
    /// [`SearchError::Corrupt`] if `Lengths` is missing or malformed, `slot >=
    /// row_count()`, or the stored length violates header or null invariants,
    /// and work interruptions observed at entry.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "consumed by sibling crate::vortex history readers"
        )
    )]
    pub(in crate::vortex) fn doc_len(
        &self,
        slot: u32,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        verify_profile()?;
        work.check()?;
        work.record(|probe| &mut probe.range_reads, 1);
        let lengths = LengthsView::open(
            self.lengths_bytes,
            self.header.row_count(),
            self.header.length_width(),
            self.header.max_doc_length(),
        )?;
        lengths.read(slot, self.nulls.is_null(slot)?, work)
    }

    /// Evaluates `query` sparsely over matching slots of this detached index,
    /// consulting `eligible(slot)` before reading `Positions` (for evidence or
    /// candidate phrases), `Lengths`, `Frequencies`, or `FieldStats`.
    ///
    /// Positive predicates stay strictly sparse over matching posting blocks
    /// without scanning `0..row_count`; predicates that can match an empty slot
    /// (such as pure `Not` or `Or(..., Not(...))`) iterate non-null slots in
    /// `0..row_count`.
    ///
    /// Returns matching eligible slots in strictly ascending `slot` order with
    /// zero duplicate slots and zero original body decodes.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] on analyzer mismatch,
    /// [`SearchError::Invalid`] for non-scorable queries or missing statistics
    /// on an eligible matching key, [`SearchError::Corrupt`] for missing or
    /// malformed consumed ranges or coordinates, [`SearchError::Resource`] when
    /// scratch or output admission is refused, work interruptions, and any
    /// error returned by `eligible`.
    pub(in crate::vortex) fn evaluate_sparse(
        &self,
        query: &PreparedText,
        stats: Option<&FieldStats>,
        need_evidence: bool,
        work: &mut TextWork,
        mut eligible: impl FnMut(u32, &mut TextWork) -> Result<bool, SearchError>,
    ) -> Result<SparseMatches, SearchError> {
        let query = &query.query;
        verify_profile()?;
        work.check()?;
        query.require_scorable(stats.is_some())?;

        let shape = QueryShape::of(query);
        let matches_empty = shape.matches_empty(query, work)?;
        let sections = self.deferred_sections();
        let refs = self.collect_sorted_refs(query, work)?;

        let mut hits = Charged::new(work, ChargeKind::Output);
        if refs.is_empty() && !matches_empty {
            return Ok(SparseMatches { hits });
        }

        let mut ctx = RowEvalCtx::new(
            query,
            shape.has_phrases,
            sections,
            need_evidence,
            stats,
            work,
        );

        if !matches_empty {
            let mut at = 0usize;
            while at < refs.len() {
                let row = refs[at].row;
                let start = at;
                while refs.get(at).is_some_and(|r| r.row == row) {
                    at += 1;
                }
                let (matched, score) =
                    ctx.evaluate_present_row_admitted(row, &refs[start..at], work, &mut eligible)?;
                if matched {
                    let first_range = ctx
                        .evaluator
                        .evidence()
                        .first()
                        .map(|hit| hit.start as usize..hit.end as usize);
                    hits.push(
                        SparseSlotMatch {
                            slot: row,
                            first_range,
                            score,
                        },
                        work,
                    )?;
                }
            }
            return Ok(SparseMatches { hits });
        }

        let rows = self.header.row_count() as usize;
        let mut at = 0usize;
        for row_idx in 0..rows {
            if stats.is_none() && row_idx > 0 && row_idx % WorkUnit::Postings.limit() == 0 {
                work.check()?;
            }
            let row = coordinate(row_idx, "rows")?;
            let start = at;
            while refs.get(at).is_some_and(|r| r.row == row) {
                at += 1;
            }
            let row_refs = &refs[start..at];
            if self.nulls.is_null(row)? {
                debug_assert!(row_refs.is_empty());
                continue;
            }
            if row_refs.is_empty() {
                if !eligible(row, work)? {
                    continue;
                }
                let score = if stats.is_some() {
                    work.record(|probe| &mut probe.scored_candidates, 1);
                    work.advance(WorkUnit::Candidates, 1)?;
                    Some(0.0)
                } else {
                    None
                };
                hits.push(
                    SparseSlotMatch {
                        slot: row,
                        first_range: None,
                        score,
                    },
                    work,
                )?;
                continue;
            }
            let (matched, score) =
                ctx.evaluate_present_row_admitted(row, row_refs, work, &mut eligible)?;
            if matched {
                let first_range = ctx
                    .evaluator
                    .evidence()
                    .first()
                    .map(|hit| hit.start as usize..hit.end as usize);
                hits.push(
                    SparseSlotMatch {
                        slot: row,
                        first_range,
                        score,
                    },
                    work,
                )?;
            }
        }

        Ok(SparseMatches { hits })
    }

    /// Creates unopened lazy handles over optional detached section slices.
    const fn deferred_sections(&self) -> DetachedSections<'a> {
        DetachedSections::new(
            self.header,
            self.positions_bytes,
            self.lengths_bytes,
            self.frequencies_bytes,
        )
    }

    /// Opens only the optional section views required by one dense evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if any required section is missing or
    /// fails framing validation.
    fn open_eval_sections(
        &self,
        need_positions: bool,
        scored: bool,
        work: &mut TextWork,
    ) -> Result<DetachedSections<'a>, SearchError> {
        let mut sections = self.deferred_sections();
        if need_positions {
            sections.open_positions(work)?;
        }
        if scored {
            sections.open_lengths(work)?;
            sections.open_frequencies(work)?;
        }
        Ok(sections)
    }

    /// Collects and sorts matching posting entries for every literal and
    /// pattern slot in `query`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`], [`SearchError::Resource`],
    /// [`SearchError::Invalid`], and interruptions from dictionary lookups,
    /// pattern expansion, or posting block decoding.
    fn collect_sorted_refs(
        &self,
        query: &Query,
        work: &mut TextWork,
    ) -> Result<Charged<PostingRef<'a>>, SearchError> {
        let mut collector = PostingCollector {
            index: self,
            refs: Charged::new(work, ChargeKind::Scratch),
            block: Charged::with_capacity(BLOCK, work, ChargeKind::Scratch)?,
            ids_read_recorded: false,
        };
        for term in 0..query.term_count() {
            work.record(|probe| &mut probe.dictionary_lookups, 1);
            let key = query.term(term);
            if let Some((term_id, validated_key)) = self.dict.find(key, work)? {
                collector.collect(term_id, term, validated_key.raw_bytes(), work)?;
            }
        }
        expand_patterns(&mut collector, query, work)?;

        let mut refs = collector.refs;
        drop(collector.block);
        refs.sort_unstable_by(|a, b| {
            a.row
                .cmp(&b.row)
                .then(a.slot.cmp(&b.slot))
                .then(a.key_bytes.cmp(b.key_bytes))
        });
        Ok(refs)
    }

    /// Core selective evaluation pipeline shared by `count`, `filter`, `score`,
    /// and `matches`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] on analyzer mismatch,
    /// [`SearchError::Invalid`] for non-scorable queries or missing statistics,
    /// [`SearchError::Corrupt`] for missing/malformed required ranges or
    /// coordinates, [`SearchError::Resource`] when scratch or output is
    /// refused, and work interruptions.
    fn evaluate_internal(
        &self,
        query: &Query,
        stats: Option<&FieldStats>,
        need_evidence: bool,
        mut answer: Option<&mut Answer>,
        work: &mut TextWork,
    ) -> Result<u64, SearchError> {
        verify_profile()?;
        work.check()?;
        query.require_scorable(stats.is_some())?;

        let shape = QueryShape::of(query);
        let matches_empty = shape.matches_empty(query, work)?;
        let sections =
            self.open_eval_sections(shape.has_phrases || need_evidence, stats.is_some(), work)?;
        let rows = self.header.row_count() as usize;
        let refs = self.collect_sorted_refs(query, work)?;
        let mut ctx = RowEvalCtx::new(
            query,
            shape.has_phrases,
            sections,
            need_evidence,
            stats,
            work,
        );

        if answer.is_none() && !matches_empty {
            let mut count = 0u64;
            let mut at = 0usize;
            while at < refs.len() {
                let row = refs[at].row;
                let start = at;
                while refs.get(at).is_some_and(|r| r.row == row) {
                    at += 1;
                }
                if ctx.evaluate_present_row(row, &refs[start..at], work)?.0 {
                    count += 1;
                }
            }
            return Ok(count);
        }

        let mut count = 0u64;
        let mut at = 0usize;
        for row_idx in 0..rows {
            let row = coordinate(row_idx, "rows")?;
            let start = at;
            while refs.get(at).is_some_and(|r| r.row == row) {
                at += 1;
            }
            let row_refs = &refs[start..at];
            if self.nulls.is_null(row)? {
                debug_assert!(row_refs.is_empty());
                if let Some(ans) = answer.as_deref_mut() {
                    ans.push_null(work)?;
                }
                continue;
            }
            if row_refs.is_empty() && !matches_empty {
                if let Some(ans) = answer.as_deref_mut() {
                    ans.push_row(false, &[], None, work)?;
                }
                continue;
            }
            let (truth, score) = ctx.evaluate_present_row(row, row_refs, work)?;
            if truth {
                count += 1;
            }
            if let Some(ans) = answer.as_deref_mut() {
                ans.push_row(truth, ctx.evaluator.evidence(), score, work)?;
            }
        }

        Ok(count)
    }
}

/// Collects matching `(row, slot, key_bytes, entry_idx)` postings from `Ids`.
struct PostingCollector<'r, 'a> {
    /// Detached index being read.
    index: &'r ReopenedTextIndex<'a>,
    /// Collected posting entries.
    refs: Charged<PostingRef<'a>>,
    /// Reusable block buffer of [`BLOCK`] row IDs.
    block: Charged<u32>,
    /// Whether `Ids` section access has already been recorded on `range_reads`.
    ids_read_recorded: bool,
}

impl<'a> PostingCollector<'_, 'a> {
    /// Decodes all row IDs of dictionary `term_id` under `slot` into `refs`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] for malformed offsets, row deltas,
    /// varints, or postings referencing null rows; [`SearchError::Resource`]
    /// when `refs` growth is refused; [`SearchError::Invalid`] if entry offsets
    /// overflow `u32`; and interruptions observed at posting checks.
    fn collect(
        &mut self,
        term_id: u32,
        slot: u32,
        key_bytes: &'a [u8],
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        if !self.ids_read_recorded {
            work.record(|probe| &mut probe.range_reads, 1);
            self.ids_read_recorded = true;
        }
        let mut cursor = DetachedCursor::new(self.index, term_id)?;
        while let Some(first_entry) = cursor.decode(&mut self.block, work)? {
            self.refs.reserve(self.block.len(), work)?;
            for (offset, &row) in self.block.iter().enumerate() {
                let entry_idx = first_entry + coordinate(offset, "entry offset")?;
                self.refs.push(
                    PostingRef {
                        row,
                        slot,
                        key_bytes,
                        entry_idx,
                    },
                    work,
                )?;
            }
        }
        Ok(())
    }
}

impl PatternDictionary for PostingCollector<'_, '_> {
    fn term_count(&self) -> usize {
        self.index.dict.term_count()
    }

    fn probe_key(
        &self,
        id: u32,
        work: &mut TextWork,
    ) -> Result<ProbeNeighborhood<'_>, SearchError> {
        self.index.dict.probe_key(id, work)
    }

    fn scan_key(&self, id: u32, work: &mut TextWork) -> Result<ValidatedKey<'_>, SearchError> {
        self.index.dict.metered_term_key(id, work)
    }

    fn collect_term(
        &mut self,
        term: u32,
        slot: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let key = self.index.dict.metered_term_key(term, work)?;
        self.collect(term, slot, key.raw_bytes(), work)
    }
}

/// Reusable per-row evaluation state for [`ReopenedTextIndex::evaluate_internal`]
/// and [`ReopenedTextIndex::evaluate_sparse`].
struct RowEvalCtx<'a, 'q> {
    /// Compiled predicate.
    query: &'q Query,
    /// Whether `query` contains any phrase or proximity node.
    has_phrases: bool,
    /// Optional section views, opened lazily on first eligible access.
    sections: DetachedSections<'a>,
    /// Whether evidence hits must be collected.
    need_evidence: bool,
    /// Reusable per-row group scratch.
    row_groups: Charged<DetachedGroup<'a>>,
    /// Reusable per-row hit scratch.
    row_hits: Charged<Hit>,
    /// Shared row evaluator.
    evaluator: Evaluator<'q>,
}

impl<'a, 'q> RowEvalCtx<'a, 'q> {
    /// Creates reusable per-row evaluation state with empty scratch buffers.
    fn new(
        query: &'q Query,
        has_phrases: bool,
        sections: DetachedSections<'a>,
        need_evidence: bool,
        stats: Option<&'q FieldStats>,
        work: &TextWork,
    ) -> Self {
        Self {
            query,
            has_phrases,
            sections,
            need_evidence,
            row_groups: Charged::new(work, ChargeKind::Scratch),
            row_hits: Charged::new(work, ChargeKind::Scratch),
            evaluator: Evaluator::new(query, stats, work),
        }
    }

    /// Evaluates one non-null row using `row_refs`, pre-loading `Positions` only
    /// for candidate phrases whose terms all co-occur in this row.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if required `Positions`, `Lengths`, or
    /// `Frequencies` data is missing or violates consistency invariants,
    /// [`SearchError::Invalid`] if statistics lack a matched key or row groups
    /// overflow `u32`, [`SearchError::Resource`] when scratch is refused, and
    /// work interruptions.
    fn evaluate_present_row(
        &mut self,
        row: u32,
        row_refs: &[PostingRef<'a>],
        work: &mut TextWork,
    ) -> Result<(bool, Option<f64>), SearchError> {
        self.evaluate_present_row_admitted(row, row_refs, work, &mut |_, _| Ok(true))
    }

    /// Evaluates one non-null row using `row_refs`, invoking `eligible(row, work)` at
    /// most once before opening or reading `Positions`, `Lengths`,
    /// `Frequencies`, or consulting `FieldStats`.
    ///
    /// # Errors
    ///
    /// Propagates [`SearchError`] from `eligible`, detached range reads,
    /// missing statistics, scratch admission, or work interruptions.
    fn evaluate_present_row_admitted(
        &mut self,
        row: u32,
        row_refs: &[PostingRef<'a>],
        work: &mut TextWork,
        eligible: &mut impl FnMut(u32, &mut TextWork) -> Result<bool, SearchError>,
    ) -> Result<(bool, Option<f64>), SearchError> {
        self.row_groups.clear();
        self.row_hits.clear();
        self.row_groups.reserve(row_refs.len(), work)?;
        for r in row_refs {
            self.row_groups.push(
                DetachedGroup {
                    slot: r.slot,
                    key_bytes: r.key_bytes,
                    entry_idx: r.entry_idx,
                    occ_start: 0,
                    occ_end: 0,
                },
                work,
            )?;
        }

        let mut cached_eligible: Option<bool> = None;
        let mut check_eligible = |work: &mut TextWork| -> Result<bool, SearchError> {
            if let Some(decision) = cached_eligible {
                return Ok(decision);
            }
            let decision = eligible(row, work)?;
            cached_eligible = Some(decision);
            Ok(decision)
        };

        if self.has_phrases && !self.row_groups.is_empty() {
            for node_id in 0..=self.query.root() {
                if let Node::Phrase { terms, .. } = self.query.node_at(node_id) {
                    let seq = self.query.sequence(terms);
                    let all_present = seq.iter().all(|term| {
                        let idx = self.row_groups.partition_point(|g| g.slot < *term);
                        self.row_groups.get(idx).is_some_and(|g| g.slot == *term)
                    });
                    if !all_present {
                        continue;
                    }
                    if !check_eligible(work)? {
                        return Ok((false, None));
                    }
                    let pos_view = self.sections.open_positions(work)?;
                    for &term in seq {
                        let idx = self.row_groups.partition_point(|g| g.slot < term);
                        if self.row_groups[idx].occ_end > self.row_groups[idx].occ_start {
                            continue;
                        }
                        let start = coordinate(self.row_hits.len(), "row hits")?;
                        pos_view.read_entry(
                            self.row_groups[idx].entry_idx,
                            None,
                            &mut self.row_hits,
                            work,
                        )?;
                        let end = coordinate(self.row_hits.len(), "row hits")?;
                        self.row_groups[idx].occ_start = start;
                        self.row_groups[idx].occ_end = end;
                    }
                }
            }
        }

        let mut detached = DetachedRow {
            row,
            groups: &self.row_groups,
            sections: &mut self.sections,
            loaded_hits: &mut self.row_hits,
            cached_length: None,
            need_evidence: self.need_evidence,
        };
        self.evaluator
            .row_detached_admitted(&mut detached, work, check_eligible)
    }
}

/// Cursor decoding one term's delta-varint row IDs in CRC32C-verified blocks.
#[derive(Debug, Clone, Copy)]
struct DetachedCursor<'a> {
    /// Dictionary term ID owning this stream.
    term_id: u32,
    /// Borrowed `Ids` slice for this single term.
    slice: &'a [u8],
    /// Current byte cursor inside `slice`.
    byte_pos: usize,
    /// Next block index inside `term_id`.
    block_idx: u32,
    /// Borrowed payload of the currently verified block.
    block_slice: &'a [u8],
    /// Current byte cursor inside `block_slice`.
    block_pos: usize,
    /// Remaining postings in the currently verified block.
    block_remaining: u32,
    /// Remaining posting entries to decode across the term.
    remaining: u32,
    /// Next global posting entry index.
    next_entry: u32,
    /// Previously decoded row ID.
    previous_row: Option<u32>,
    /// Total rows in the index.
    row_count: u32,
    /// Null validity bitmap view checked on every decoded row ID.
    nulls: NullsView<'a>,
}

impl<'a> DetachedCursor<'a> {
    /// Starts a cursor at dictionary term `term_id`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if `term_id`'s entry or `Ids` byte
    /// ranges are out of bounds.
    fn new(index: &ReopenedTextIndex<'a>, term_id: u32) -> Result<Self, SearchError> {
        let entry_range = index.dict.term_entry_range(term_id)?;
        let ids_range = index.dict.term_ids_range(term_id)?;
        let slice = index
            .ids
            .get(ids_range)
            .ok_or_else(|| SearchError::corrupt("term ids slice exceeds ids section"))?;
        Ok(Self {
            term_id,
            slice,
            byte_pos: 0,
            block_idx: 0,
            block_slice: &[],
            block_pos: 0,
            block_remaining: 0,
            remaining: entry_range.end - entry_range.start,
            next_entry: entry_range.start,
            previous_row: None,
            row_count: index.header.row_count(),
            nulls: index.nulls,
        })
    }

    /// Decodes the next block of up to [`BLOCK`] ascending row IDs into `block`,
    /// lazily validating each block's CRC32C before trusting any decoded ID,
    /// and returns the global entry index of its first row or `None` when done.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] for CRC32C mismatches, truncated or
    /// overflowing varints, trailing unread bytes, non-ascending or out-of-range
    /// row IDs, or any posting pointing to a null row; [`SearchError::Invalid`]
    /// if `take` overflows `u32`; [`SearchError::Resource`] if `block` growth
    /// is refused; and interruptions observed at posting checks.
    fn decode(
        &mut self,
        block: &mut Charged<u32>,
        work: &mut TextWork,
    ) -> Result<Option<u32>, SearchError> {
        if self.remaining == 0 {
            if self.byte_pos != self.slice.len() {
                return Err(SearchError::corrupt(
                    "trailing unread bytes in term ids slice",
                ));
            }
            return Ok(None);
        }
        let mut room = work.room(WorkUnit::Postings);
        if room == 0 {
            work.check()?;
            room = work.room(WorkUnit::Postings);
        }
        if self.block_remaining == 0 {
            let payload = decode_ids_block(
                self.slice,
                &mut self.byte_pos,
                self.term_id,
                self.block_idx,
                work,
            )?;
            self.block_slice = payload;
            self.block_pos = 0;
            let block_limit = coordinate(BLOCK, "posting block")?;
            self.block_remaining = block_limit.min(self.remaining);
            self.block_idx += 1;
        }
        let take = (self.block_remaining as usize).min(room);
        block.clear();
        for _ in 0..take {
            let delta = decode_u32_varint(self.block_slice, &mut self.block_pos)?;
            let row = match self.previous_row {
                None => Some(delta),
                Some(prev) if delta > 0 => prev.checked_add(delta),
                Some(_) => None,
            }
            .filter(|&row| row < self.row_count)
            .ok_or_else(|| SearchError::corrupt("detached posting row is out of order or range"))?;
            if self.nulls.is_null(row)? {
                return Err(SearchError::corrupt(format!(
                    "detached posting references null row {row}"
                )));
            }
            block.push(row, work)?;
            self.previous_row = Some(row);
        }
        let first_entry = self.next_entry;
        let take_u32 = coordinate(take, "posting block")?;
        self.next_entry += take_u32;
        self.block_remaining -= take_u32;
        self.remaining -= take_u32;
        if self.block_remaining == 0 && self.block_pos != self.block_slice.len() {
            return Err(SearchError::corrupt(
                "trailing unread bytes in ids block payload",
            ));
        }
        if self.remaining == 0 && self.byte_pos != self.slice.len() {
            return Err(SearchError::corrupt(
                "trailing unread bytes after last term posting",
            ));
        }
        work.record(|probe| &mut probe.postings_read, take);
        work.advance(WorkUnit::Postings, take)?;
        Ok(Some(first_entry))
    }
}

/// Zero-allocation-per-block reader over one term's ascending row IDs in a
/// [`ReopenedTextIndex`].
#[derive(Debug)]
pub struct DetachedPostingReader<'a, 'w> {
    /// Operation work context.
    work: &'w mut TextWork,
    /// Active cursor; `None` when absent, exhausted, or failed.
    cursor: Option<DetachedCursor<'a>>,
    /// Pre-admitted block scratch; `None` when absent, exhausted, or failed.
    block: Option<Charged<u32>>,
}

impl DetachedPostingReader<'_, '_> {
    /// Returns the next block of ascending row IDs, or `None` when exhausted.
    ///
    /// Exhaustion and errors are terminal: the block buffer is released
    /// immediately so subsequent calls return `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] for invalid row deltas or truncated
    /// varints, and interruptions observed at posting checks.
    pub fn next_block(&mut self) -> Result<Option<&[u32]>, SearchError> {
        let (Some(cursor), Some(block)) = (self.cursor.as_mut(), self.block.as_mut()) else {
            return Ok(None);
        };
        match cursor.decode(block, self.work) {
            Ok(Some(_)) => Ok(self.block.as_deref()),
            Ok(None) => {
                self.cursor = None;
                self.block = None;
                Ok(None)
            }
            Err(error) => {
                self.cursor = None;
                self.block = None;
                Err(error)
            }
        }
    }
}
