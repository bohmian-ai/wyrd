//! One shared row evaluator for exact scans and posting reads.
//!
//! Both readers reduce a value to the occurrences of query terms and pattern
//! matches, sorted by slot, key bytes and position. The evaluator first
//! decides every node's truth without scoring. Only when the root is true
//! does it walk the nodes that support that truth, collecting evidence from
//! the satisfied clauses at even negation depth and, when statistics are
//! supplied, scoring exactly those clauses for the REQ-005 sum. A rejected
//! row therefore performs no scoring work, and every scored row is metered
//! as one [`WorkUnit::Candidates`].

use std::cmp::Ordering;

use super::answer::{Answer, Hit};
use super::error::SearchError;
use super::format::{FrequenciesView, LengthsView, PositionsView, TextIndexHeader};
use super::index::Postings;
use super::query::{Node, Query, Span};
use super::stats::FieldStats;
use super::work::{ChargeKind, Charged, TextWork, WorkUnit};

/// One occurrence of a query slot in one value.
///
/// Slots below [`Query::term_count`] are literal terms; the rest are pattern
/// ids offset by that count. `key` names the matched key in the reader's
/// [`Keys`] and is only read for pattern slots.
#[derive(Debug, Clone, Copy)]
pub(super) struct Occurrence {
    /// Row of the value.
    pub(super) row: u32,
    /// Literal term id, or term count plus pattern id.
    pub(super) slot: u32,
    /// Matched key in the reader's key store.
    pub(super) key: u32,
    /// The matched word.
    pub(super) hit: Hit,
}

/// Where a reader's matched pattern keys live.
#[derive(Debug, Clone, Copy)]
pub(super) enum Keys<'a> {
    /// Dictionary term ids of a posting index; ids order like key bytes.
    Dictionary(&'a Postings),
    /// Borrowed key slices for one detached row's groups.
    Detached(&'a [DetachedGroup<'a>]),
    /// Spans into the current value's copied keys.
    Row {
        /// Copied key bytes.
        bytes: &'a [u8],
        /// Key spans by id.
        spans: &'a [Span],
    },
}

impl<'a> Keys<'a> {
    /// Returns the bytes of key `id`.
    pub(super) fn bytes(&self, id: u32) -> &'a [u8] {
        match self {
            Self::Dictionary(postings) => postings.term_key(id).as_bytes(),
            Self::Detached(groups) => groups[id as usize].key_bytes,
            Self::Row { bytes, spans } => spans[id as usize].of(bytes),
        }
    }

    /// Orders two key ids by their bytes.
    fn compare(&self, a: u32, b: u32) -> Ordering {
        match self {
            Self::Dictionary(_) => a.cmp(&b),
            Self::Detached(_) | Self::Row { .. } => self.bytes(a).cmp(self.bytes(b)),
        }
    }

    /// Orders occurrences by row, slot, pattern key bytes and position.
    pub(super) fn order(&self, terms: u32, a: &Occurrence, b: &Occurrence) -> Ordering {
        a.row
            .cmp(&b.row)
            .then(a.slot.cmp(&b.slot))
            .then_with(|| {
                if a.slot >= terms {
                    self.compare(a.key, b.key)
                } else {
                    Ordering::Equal
                }
            })
            .then(a.hit.position.cmp(&b.hit.position))
    }
}

/// One matched `(slot, key)` posting entry in a detached row.
#[derive(Debug, Clone, Copy)]
pub(super) struct DetachedGroup<'a> {
    /// Predicate slot ID.
    pub(super) slot: u32,
    /// Validated dictionary key bytes.
    pub(super) key_bytes: &'a [u8],
    /// Global posting entry index in the detached index.
    pub(super) entry_idx: u32,
    /// Start index into `loaded_hits` when positions were pre-loaded, else `0`.
    pub(super) occ_start: u32,
    /// End index into `loaded_hits` when positions were pre-loaded, else `0`.
    pub(super) occ_end: u32,
}

/// Optional section views opened eagerly or lazily on first eligible row need.
#[derive(Debug, Clone, Copy)]
pub(super) struct DetachedSections<'a> {
    /// Header metadata validating lazily opened section views.
    header: TextIndexHeader<'a>,
    /// Borrowed `Positions` slice, if supplied.
    positions_bytes: Option<&'a [u8]>,
    /// Borrowed `Lengths` slice, if supplied.
    lengths_bytes: Option<&'a [u8]>,
    /// Borrowed `Frequencies` slice, if supplied.
    frequencies_bytes: Option<&'a [u8]>,
    /// Validated `Positions` view once opened.
    positions: Option<PositionsView<'a>>,
    /// Validated `Lengths` view once opened.
    lengths: Option<LengthsView<'a>>,
    /// Validated `Frequencies` view once opened.
    frequencies: Option<FrequenciesView<'a>>,
}

impl<'a> DetachedSections<'a> {
    /// Creates an unopened handle over optional detached section slices.
    pub(super) const fn new(
        header: TextIndexHeader<'a>,
        positions_bytes: Option<&'a [u8]>,
        lengths_bytes: Option<&'a [u8]>,
        frequencies_bytes: Option<&'a [u8]>,
    ) -> Self {
        Self {
            header,
            positions_bytes,
            lengths_bytes,
            frequencies_bytes,
            positions: None,
            lengths: None,
            frequencies: None,
        }
    }

    /// Opens and caches [`PositionsView`] on first use.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if `Positions` is missing or invalid.
    pub(super) fn open_positions(
        &mut self,
        work: &mut TextWork,
    ) -> Result<PositionsView<'a>, SearchError> {
        if let Some(view) = self.positions {
            return Ok(view);
        }
        work.record(|probe| &mut probe.range_reads, 1);
        let view = PositionsView::open(
            self.positions_bytes,
            self.header.posting_count(),
            self.header.max_doc_length(),
        )?;
        self.positions = Some(view);
        Ok(view)
    }

    /// Opens and caches [`LengthsView`] on first use.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if `Lengths` is missing or invalid.
    pub(super) fn open_lengths(
        &mut self,
        work: &mut TextWork,
    ) -> Result<LengthsView<'a>, SearchError> {
        if let Some(view) = self.lengths {
            return Ok(view);
        }
        work.record(|probe| &mut probe.range_reads, 1);
        let view = LengthsView::open(
            self.lengths_bytes,
            self.header.row_count(),
            self.header.length_width(),
            self.header.max_doc_length(),
        )?;
        self.lengths = Some(view);
        Ok(view)
    }

    /// Opens and caches [`FrequenciesView`] on first use.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if `Frequencies` is missing or invalid.
    pub(super) fn open_frequencies(
        &mut self,
        work: &mut TextWork,
    ) -> Result<FrequenciesView<'a>, SearchError> {
        if let Some(view) = self.frequencies {
            return Ok(view);
        }
        work.record(|probe| &mut probe.range_reads, 1);
        let view = FrequenciesView::open(
            self.frequencies_bytes,
            self.header.posting_count(),
            self.header.freq_width(),
            self.header.max_doc_length(),
        )?;
        self.frequencies = Some(view);
        Ok(view)
    }
}

/// Mutable per-row detached range context handed to [`Evaluator::row_detached_admitted`].
pub(super) struct DetachedRow<'a, 'b, 's> {
    /// Row coordinate in `0..row_count`.
    pub(super) row: u32,
    /// Sorted matched groups in this row.
    pub(super) groups: &'a [DetachedGroup<'a>],
    /// Optional section views, opened lazily on first eligible access.
    pub(super) sections: &'b mut DetachedSections<'s>,
    /// Row-local buffer holding hits loaded from `positions`.
    pub(super) loaded_hits: &'b mut Charged<Hit>,
    /// Cached row length once read from `lengths`.
    pub(super) cached_length: Option<u32>,
    /// Whether positive evidence hits must be collected into `Evaluator::evidence`.
    pub(super) need_evidence: bool,
}

/// Occurrences of one slot and key within a value.
#[derive(Debug, Clone, Copy)]
struct Group {
    /// The slot.
    slot: u32,
    /// The matched key id.
    key: u32,
    /// Occurrence index range.
    start: u32,
    /// One past the last occurrence index.
    end: u32,
    /// Global detached posting entry index (`0` for in-memory evaluation).
    entry_idx: u32,
}

/// Unified hit slice accessor for in-memory occurrences and detached row hits.
#[derive(Clone, Copy)]
enum RowHits<'a> {
    /// In-memory occurrence slice.
    Occurrences(&'a [Occurrence]),
    /// Detached row-local hit slice.
    Hits(&'a [Hit]),
}

impl RowHits<'_> {
    /// Number of hits in `group`.
    fn len_of(self, group: Group) -> usize {
        (group.end - group.start) as usize
    }

    /// Returns the hit at `offset` within `group`.
    fn hit(self, group: Group, offset: usize) -> Hit {
        let idx = group.start as usize + offset;
        match self {
            Self::Occurrences(occs) => occs[idx].hit,
            Self::Hits(hits) => hits[idx],
        }
    }

    /// Partition point over `group`'s sorted positions.
    fn partition_point_pos(self, group: Group, pred: impl Fn(u32) -> bool) -> usize {
        let start = group.start as usize;
        let end = group.end as usize;
        match self {
            Self::Occurrences(occs) => occs[start..end].partition_point(|o| pred(o.hit.position)),
            Self::Hits(hits) => hits[start..end].partition_point(|h| pred(h.position)),
        }
    }
}

/// Borrowed source for evaluating one row either in-memory or from detached ranges.
enum EvalSource<'v, 'a, 'b, 's> {
    /// In-memory `exact` / `indexed` evaluation.
    InMemory(Value<'v>),
    /// Detached immutable byte-range evaluation.
    Detached(&'v mut DetachedRow<'a, 'b, 's>),
}

impl EvalSource<'_, '_, '_, '_> {
    /// Borrows the current hit buffer.
    fn hits(&self) -> RowHits<'_> {
        match self {
            Self::InMemory(v) => RowHits::Occurrences(v.occurrences),
            Self::Detached(r) => RowHits::Hits(r.loaded_hits),
        }
    }

    /// Borrows the key store.
    fn keys(&self) -> Keys<'_> {
        match self {
            Self::InMemory(v) => v.keys,
            Self::Detached(r) => Keys::Detached(r.groups),
        }
    }

    /// Whether positive clause occurrences should be collected into `evidence`.
    fn collect_evidence(&self) -> bool {
        match self {
            Self::InMemory(_) => true,
            Self::Detached(r) => r.need_evidence,
        }
    }

    /// Ensures `group` has its positions loaded (for detached evidence) and
    /// returns its hit slice bounds inside `self.hits()`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if detached position ranges are
    /// omitted, invalid, or truncated, [`SearchError::Invalid`] if loaded hits
    /// overflow `u32`, or [`SearchError::Resource`] and interruption errors
    /// from [`TextWork`].
    fn ensure_hits(&mut self, group: &mut Group, work: &mut TextWork) -> Result<(), SearchError> {
        let Self::Detached(r) = self else {
            return Ok(());
        };
        if group.end > group.start {
            return Ok(());
        }
        let positions = r.sections.open_positions(work)?;
        let start = u32::try_from(r.loaded_hits.len())
            .map_err(|_| SearchError::invalid("loaded row hits exceed u32"))?;
        positions.read_entry(group.entry_idx, r.cached_length, r.loaded_hits, work)?;
        let end = u32::try_from(r.loaded_hits.len())
            .map_err(|_| SearchError::invalid("loaded row hits exceed u32"))?;
        group.start = start;
        group.end = end;
        Ok(())
    }

    /// Resolves `(row_length, term_frequency)` for `group`, reading `Lengths`
    /// and `Frequencies` lazily on the detached path.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] if required `Lengths` or `Frequencies`
    /// ranges are omitted, invalid, or contradict loaded hit positions, or
    /// [`SearchError::Resource`] and interruption errors from [`TextWork`].
    fn length_and_tf(
        &mut self,
        group: Group,
        work: &mut TextWork,
    ) -> Result<(u32, usize), SearchError> {
        match self {
            Self::InMemory(v) => Ok((v.length, (group.end - group.start) as usize)),
            Self::Detached(r) => {
                let len = if let Some(len) = r.cached_length {
                    len
                } else {
                    let lengths = r.sections.open_lengths(work)?;
                    let len = lengths.read(r.row, false, work)?;
                    for hit in r.loaded_hits.iter() {
                        if hit.position >= len {
                            return Err(SearchError::corrupt(format!(
                                "row {} stores position {} of {len} words",
                                r.row, hit.position
                            )));
                        }
                    }
                    r.cached_length = Some(len);
                    len
                };
                let frequencies = r.sections.open_frequencies(work)?;
                let tf = frequencies.read(group.entry_idx, len, work)?;
                if group.end > group.start && tf as usize != (group.end - group.start) as usize {
                    return Err(SearchError::corrupt(format!(
                        "row {} posting entry {} frequency {tf} disagrees with {} positions",
                        r.row,
                        group.entry_idx,
                        group.end - group.start
                    )));
                }
                Ok((len, tf as usize))
            }
        }
    }
}

/// A key that contributes to a score.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// A literal term id.
    Term(u32),
    /// A key id in the reader's store.
    Key(u32),
}

/// One scored key of a satisfied positive clause.
#[derive(Debug, Clone, Copy)]
struct Contribution {
    /// Which key.
    source: Source,
    /// Its term score in this value.
    score: f64,
}

/// One value under evaluation.
#[derive(Debug, Clone, Copy)]
pub(super) struct Value<'a> {
    /// The value's occurrences in [`Keys::order`].
    pub(super) occurrences: &'a [Occurrence],
    /// The reader's key store.
    pub(super) keys: Keys<'a>,
    /// Exact token count of the value.
    pub(super) length: u32,
}

/// Charged scratch shared by every row of one evaluation.
#[derive(Debug)]
pub(super) struct Evaluator<'q> {
    /// The compiled predicate.
    query: &'q Query,
    /// Population statistics when scoring.
    stats: Option<&'q FieldStats>,
    /// Groups of the current value, ordered like occurrences.
    groups: Charged<Group>,
    /// Truth of every node of the current value, by node id.
    truths: Charged<bool>,
    /// Hits of satisfied positive clauses.
    evidence: Charged<Hit>,
    /// Scores of satisfied positive clauses.
    contributions: Charged<Contribution>,
    /// Phrase chain flags, one per step occurrence.
    flags: Charged<bool>,
    /// Phrase chain prefix counts, one more than step occurrences per step.
    counts: Charged<u32>,
    /// Cross-entry `(hit, entry_idx)` consistency scratch for detached rows.
    hit_checks: Charged<(Hit, u32)>,
}

impl<'q> Evaluator<'q> {
    /// Creates evaluation scratch that reserves nothing until used.
    pub(super) fn new(query: &'q Query, stats: Option<&'q FieldStats>, work: &TextWork) -> Self {
        Self {
            query,
            stats,
            groups: Charged::new(work, ChargeKind::Scratch),
            truths: Charged::new(work, ChargeKind::Scratch),
            evidence: Charged::new(work, ChargeKind::Scratch),
            contributions: Charged::new(work, ChargeKind::Scratch),
            flags: Charged::new(work, ChargeKind::Scratch),
            counts: Charged::new(work, ChargeKind::Scratch),
            hit_checks: Charged::new(work, ChargeKind::Scratch),
        }
    }

    /// Evaluates one present value and appends its row to `answer`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch or output is refused,
    /// [`SearchError::Invalid`] when supplied statistics lack a matched key,
    /// and interruptions observed while scoring.
    pub(super) fn row(
        &mut self,
        value: Value<'_>,
        answer: &mut Answer,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.groups.clear();
        self.evidence.clear();
        self.contributions.clear();
        for (index, occurrence) in value.occurrences.iter().enumerate() {
            let index = u32::try_from(index)
                .map_err(|_| SearchError::invalid("a value has more than u32::MAX hits"))?;
            match self.groups.last_mut() {
                Some(group)
                    if group.slot == occurrence.slot
                        && (occurrence.slot < self.query.term_count()
                            || value.keys.compare(group.key, occurrence.key)
                                == Ordering::Equal) =>
                {
                    group.end = index + 1;
                }
                _ => self.groups.push(
                    Group {
                        slot: occurrence.slot,
                        key: occurrence.key,
                        start: index,
                        end: index + 1,
                        entry_idx: 0,
                    },
                    work,
                )?,
            }
        }
        let mut source = EvalSource::InMemory(value);
        let (truth, score) = self.eval_source(&mut source, work, &mut |_| Ok(true))?;
        answer.push_row(truth, &self.evidence, score, work)
    }

    /// Evaluates one present row from detached immutable byte ranges, invoking
    /// `admit` once the predicate evaluates to `true` and before any evidence
    /// position reads, length/frequency reads, or `FieldStats` lookups run.
    ///
    /// Returns `(true, optional_score)` only when the predicate matches and
    /// `admit` returns `Ok(true)`; returns `(false, None)` otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] when required detached sections are
    /// missing or malformed, [`SearchError::Resource`] when scratch is refused,
    /// [`SearchError::Invalid`] when statistics lack a matched key,
    /// interruptions observed during position reads or scoring, and any error
    /// returned by `admit`.
    pub(super) fn row_detached_admitted(
        &mut self,
        detached: &mut DetachedRow<'_, '_, '_>,
        work: &mut TextWork,
        mut admit: impl FnMut(&mut TextWork) -> Result<bool, SearchError>,
    ) -> Result<(bool, Option<f64>), SearchError> {
        self.groups.clear();
        self.evidence.clear();
        self.contributions.clear();
        self.groups.reserve(detached.groups.len(), work)?;
        for (idx, group) in detached.groups.iter().enumerate() {
            let key = u32::try_from(idx)
                .map_err(|_| SearchError::invalid("row groups exceed u32 coordinates"))?;
            self.groups.push(
                Group {
                    slot: group.slot,
                    key,
                    start: group.occ_start,
                    end: group.occ_end,
                    entry_idx: group.entry_idx,
                },
                work,
            )?;
        }
        self.validate_detached_hits(detached.loaded_hits, work)?;
        let mut source = EvalSource::Detached(detached);
        self.eval_source(&mut source, work, &mut admit)
    }

    /// Validates that all jointly loaded detached hits across a row define a
    /// single consistent `(position, start, end)` timeline, permitting repeated
    /// references to the same posting entry while rejecting distinct entries or
    /// disjoint spans at the same position and insufficient source-byte gaps.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] on inconsistent consumed coordinates or
    /// [`SearchError::Resource`] if scratch reservation is refused.
    fn validate_detached_hits(
        &mut self,
        loaded_hits: &[Hit],
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        if loaded_hits.is_empty() {
            return Ok(());
        }
        self.hit_checks.clear();
        self.hit_checks.reserve(loaded_hits.len(), work)?;
        for &group in self.groups.iter() {
            if group.end > group.start {
                for &hit in &loaded_hits[group.start as usize..group.end as usize] {
                    self.hit_checks.push((hit, group.entry_idx), work)?;
                }
            }
        }
        self.hit_checks
            .sort_unstable_by_key(|(hit, _)| (hit.position, hit.start, hit.end));
        for pair in self.hit_checks.windows(2) {
            let (prev, prev_entry) = pair[0];
            let (cur, cur_entry) = pair[1];
            if cur.position == prev.position {
                if cur_entry != prev_entry || cur.start != prev.start || cur.end != prev.end {
                    return Err(SearchError::corrupt(format!(
                        "conflicting posting entries at row position {}",
                        cur.position
                    )));
                }
            } else {
                let pos_gap = cur.position - prev.position - 1;
                if cur.start < prev.end || (cur.start - prev.end) < pos_gap {
                    return Err(SearchError::corrupt(format!(
                        "inconsistent position gap {}..{} vs source gap {}..{} across row entries",
                        prev.position, cur.position, prev.end, cur.start
                    )));
                }
            }
        }
        Ok(())
    }

    /// Borrows the deduplicated evidence hits collected by the most recent row evaluation.
    pub(super) fn evidence(&self) -> &[Hit] {
        &self.evidence
    }

    /// Shared row truth, evidence collection, and scoring pipeline.
    ///
    /// # Errors
    ///
    /// Propagates evaluation errors from detached range reads, malformed
    /// predicates, or [`TextWork`] memory/cancellation limits.
    fn eval_source(
        &mut self,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
        admit: &mut dyn FnMut(&mut TextWork) -> Result<bool, SearchError>,
    ) -> Result<(bool, Option<f64>), SearchError> {
        let root = self.query.root();
        self.truths.clear();
        for id in 0..=root {
            let truth = self.truth(id, source, work)?;
            self.truths.push(truth, work)?;
        }
        if !self.truths[root as usize] || !admit(work)? {
            return Ok((false, None));
        }
        if source.collect_evidence() || self.stats.is_some() {
            let before_loaded = match &*source {
                EvalSource::Detached(r) => r.loaded_hits.len(),
                EvalSource::InMemory(_) => 0,
            };
            self.collect(root, true, source, work)?;
            if let EvalSource::Detached(r) = source
                && r.loaded_hits.len() > before_loaded
            {
                self.validate_detached_hits(r.loaded_hits, work)?;
            }
        }
        if source.collect_evidence() {
            self.evidence.sort_unstable_by_key(|hit| hit.position);
            let mut kept = 0;
            for index in 0..self.evidence.len() {
                if kept == 0 || self.evidence[index].position != self.evidence[kept - 1].position {
                    self.evidence[kept] = self.evidence[index];
                    kept += 1;
                }
            }
            self.evidence.truncate(kept);
        }
        let score = if self.stats.is_some() {
            work.record(|probe| &mut probe.scored_candidates, 1);
            let score = self.sum(source.keys());
            work.advance(WorkUnit::Candidates, 1)?;
            Some(score)
        } else {
            None
        };
        Ok((true, score))
    }

    /// Returns the index range in `self.groups` of `slot`.
    fn slot_range(&self, slot: u32) -> std::ops::Range<usize> {
        let start = self.groups.partition_point(|group| group.slot < slot);
        let end = self.groups.partition_point(|group| group.slot <= slot);
        start..end
    }

    /// Returns the groups of `slot`.
    fn slot(&self, slot: u32) -> &[Group] {
        &self.groups[self.slot_range(slot)]
    }

    /// Decides node `id` from the value and the truths of its children,
    /// which precede it; collects nothing and scores nothing.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when phrase scratch is refused.
    fn truth(
        &mut self,
        id: u32,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        let query = self.query;
        Ok(match query.node_at(id) {
            Node::Term(term) => self.present(&[term], 1),
            Node::All(span) => {
                let terms = query.sequence(span);
                self.present(terms, terms.len())
            }
            Node::Any(span, min) => self.present(query.sequence(span), min as usize),
            Node::Pattern(pattern) => !self.slot(query.term_count() + pattern).is_empty(),
            Node::Phrase {
                terms,
                min_gap,
                max_gap,
            } => self.phrase(query.sequence(terms), min_gap, max_gap, false, source, work)?,
            Node::And(left, right) => self.truths[left as usize] && self.truths[right as usize],
            Node::Or(left, right) => self.truths[left as usize] || self.truths[right as usize],
            Node::Not(inner) => !self.truths[inner as usize],
        })
    }

    /// Collects evidence and contributions under node `id`, whose truth
    /// equals `positive` and so supports the root's truth.
    ///
    /// A leaf contributes only at even negation depth. A compound node
    /// descends into the children whose truth also equals `positive`, and
    /// `NOT` flips the polarity, so `NOT NOT a` keeps the evidence of `a`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused and
    /// [`SearchError::Invalid`] when supplied statistics lack a scored key.
    fn collect(
        &mut self,
        id: u32,
        positive: bool,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let query = self.query;
        let node = query.node_at(id);
        match node {
            Node::And(left, right) | Node::Or(left, right) => {
                for child in [left, right] {
                    if self.truths[child as usize] == positive {
                        self.collect(child, positive, source, work)?;
                    }
                }
                return Ok(());
            }
            Node::Not(inner) => return self.collect(inner, !positive, source, work),
            _ if !positive => return Ok(()),
            _ => {}
        }
        match node {
            Node::Term(term) => self.terms(&[term], source, work),
            Node::All(span) | Node::Any(span, _) => self.terms(query.sequence(span), source, work),
            Node::Pattern(pattern) => self.pattern(query.term_count() + pattern, source, work),
            Node::Phrase {
                terms,
                min_gap,
                max_gap,
            } => self
                .phrase(query.sequence(terms), min_gap, max_gap, true, source, work)
                .map(drop),
            Node::And(..) | Node::Or(..) | Node::Not(_) => Ok(()),
        }
    }

    /// Returns whether at least `min` of the distinct literal `terms` occur.
    fn present(&self, terms: &[u32], min: usize) -> bool {
        terms
            .iter()
            .filter(|term| !self.slot(**term).is_empty())
            .count()
            >= min
    }

    /// Witnesses and scores every present term of a satisfied term node.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused and
    /// [`SearchError::Invalid`] when supplied statistics lack a term.
    fn terms(
        &mut self,
        terms: &[u32],
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        for term in terms {
            let range = self.slot_range(*term);
            if !range.is_empty() {
                let group_idx = range.start;
                self.witness(group_idx, source, work)?;
                let group = self.groups[group_idx];
                self.contribute(Source::Term(*term), group, source, work)?;
            }
        }
        Ok(())
    }

    /// Witnesses every key of a satisfied pattern slot and contributes its
    /// strongest key.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused and
    /// [`SearchError::Invalid`] when supplied statistics lack a matched key.
    fn pattern(
        &mut self,
        slot: u32,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let range = self.slot_range(slot);
        let mut best: Option<(f64, Group)> = None;
        for index in range {
            self.witness(index, source, work)?;
            if let Some(stats) = self.stats {
                let group = self.groups[index];
                let (length, tf) = source.length_and_tf(group, work)?;
                let key_bytes = source.keys().bytes(group.key);
                let score = stats.score(key_bytes, tf, length)?;
                // Groups ascend by key bytes, so a strict comparison keeps
                // the smaller key on equal scores.
                if best.is_none_or(|(strongest, _)| score > strongest) {
                    best = Some((score, group));
                }
            }
        }
        if let Some((score, group)) = best {
            self.contributions.push(
                Contribution {
                    source: Source::Key(group.key),
                    score,
                },
                work,
            )?;
        }
        Ok(())
    }

    /// Returns whether an ordered chain of `terms` has every adjacent gap in
    /// `min_gap..=max_gap`; when `collect`, also witnesses every occurrence
    /// on some chain and scores the terms.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch is refused and
    /// [`SearchError::Invalid`] when supplied statistics lack a term.
    fn phrase(
        &mut self,
        terms: &[u32],
        min_gap: u32,
        max_gap: u32,
        collect: bool,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        self.flags.clear();
        self.counts.clear();
        for term in terms {
            let Some(&group) = self.slot(*term).first() else {
                return Ok(false);
            };
            let width = source.hits().len_of(group);
            self.flags.reserve(width, work)?;
            self.counts.reserve(width + 1, work)?;
            for _ in 0..width {
                self.flags.push(false, work)?;
            }
            for _ in 0..=width {
                self.counts.push(0, work)?;
            }
        }
        let group_at = |evaluator: &Self, step: usize| evaluator.slot(terms[step])[0];
        // Forward: an occurrence is reachable when a reachable occurrence of
        // the previous step lies within the gap window before it.
        let (mut flag_base, mut count_base) = (0, 0);
        let mut previous: Option<(Group, usize, usize)> = None;
        for step in 0..terms.len() {
            let current = group_at(self, step);
            let hits = source.hits();
            let current_len = hits.len_of(current);
            for index in 0..current_len {
                let pos = hits.hit(current, index).position;
                let reachable = previous.is_none_or(|(before, _, before_counts)| {
                    let window = window_before(pos, min_gap, max_gap);
                    window.is_some_and(|(low, high)| {
                        let a = hits.partition_point_pos(before, |p| p < low);
                        let b = hits.partition_point_pos(before, |p| p <= high);
                        self.counts[before_counts + b] > self.counts[before_counts + a]
                    })
                });
                self.flags[flag_base + index] = reachable;
                self.counts[count_base + index + 1] =
                    self.counts[count_base + index] + u32::from(reachable);
            }
            previous = Some((current, flag_base, count_base));
            flag_base += current_len;
            count_base += current_len + 1;
        }
        let Some((last, last_flags, last_counts)) = previous else {
            return Ok(false);
        };
        if self.counts[last_counts + source.hits().len_of(last)] == 0 {
            return Ok(false);
        }
        if !collect {
            return Ok(true);
        }
        // Backward: keep occurrences that also reach a kept occurrence of the
        // next step, then witness every kept occurrence.
        let mut next = (last, last_flags, last_counts);
        self.witness_flags(last, last_flags, source, work)?;
        for step in (0..terms.len().saturating_sub(1)).rev() {
            let current = group_at(self, step);
            let hits = source.hits();
            let current_len = hits.len_of(current);
            let flag_start = next.1 - current_len;
            let count_start = next.2 - current_len - 1;
            for index in 0..current_len {
                if !self.flags[flag_start + index] {
                    continue;
                }
                let pos = hits.hit(current, index).position;
                let (low, high) = window_after(pos, min_gap, max_gap);
                let a = hits.partition_point_pos(next.0, |p| u64::from(p) < low);
                let b = hits.partition_point_pos(next.0, |p| u64::from(p) <= high);
                self.flags[flag_start + index] = self.counts[next.2 + b] > self.counts[next.2 + a];
            }
            for index in 0..current_len {
                self.counts[count_start + index + 1] =
                    self.counts[count_start + index] + u32::from(self.flags[flag_start + index]);
            }
            self.witness_flags(current, flag_start, source, work)?;
            next = (current, flag_start, count_start);
        }
        for term in terms {
            let group = self.slot(*term)[0];
            self.contribute(Source::Term(*term), group, source, work)?;
        }
        Ok(true)
    }

    /// Witnesses the flagged occurrences of one phrase step.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when evidence growth is refused.
    fn witness_flags(
        &mut self,
        group: Group,
        flags: usize,
        source: &EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        if !source.collect_evidence() {
            return Ok(());
        }
        let hits = source.hits();
        let len = hits.len_of(group);
        for index in 0..len {
            if self.flags[flags + index] {
                self.evidence.push(hits.hit(group, index), work)?;
            }
        }
        Ok(())
    }

    /// Witnesses every occurrence of `group` when evidence collection is active.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when evidence growth is refused and
    /// [`SearchError::Corrupt`] if detached positions fail validation.
    fn witness(
        &mut self,
        group_idx: usize,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        if !source.collect_evidence() {
            return Ok(());
        }
        let mut group = self.groups[group_idx];
        source.ensure_hits(&mut group, work)?;
        self.groups[group_idx] = group;
        let hits = source.hits();
        let len = hits.len_of(group);
        self.evidence.reserve(len, work)?;
        for index in 0..len {
            self.evidence.push(hits.hit(group, index), work)?;
        }
        Ok(())
    }

    /// Scores one key's group when scoring.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when contribution growth is refused,
    /// [`SearchError::Corrupt`] when detached length/frequency bytes are missing
    /// or corrupt, and [`SearchError::Invalid`] when supplied statistics lack
    /// the key.
    fn contribute(
        &mut self,
        source_kind: Source,
        group: Group,
        source: &mut EvalSource<'_, '_, '_, '_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let Some(stats) = self.stats else {
            return Ok(());
        };
        let (length, tf) = source.length_and_tf(group, work)?;
        let key = self.key(source_kind, source.keys());
        let score = stats.score(key, tf, length)?;
        self.contributions.push(
            Contribution {
                source: source_kind,
                score,
            },
            work,
        )
    }

    /// Returns a contribution's key bytes.
    fn key<'k>(&'k self, source: Source, keys: Keys<'k>) -> &'k [u8] {
        match source {
            Source::Term(term) => self.query.term(term),
            Source::Key(key) => keys.bytes(key),
        }
    }

    /// Sums distinct contributing keys once each in key byte order.
    fn sum(&mut self, keys: Keys<'_>) -> f64 {
        let query = self.query;
        let bytes = |source: Source| match source {
            Source::Term(term) => query.term(term),
            Source::Key(key) => keys.bytes(key),
        };
        self.contributions
            .sort_unstable_by(|a, b| bytes(a.source).cmp(bytes(b.source)));
        let mut total = 0.0;
        let mut previous: Option<&[u8]> = None;
        for contribution in self.contributions.iter() {
            let key = bytes(contribution.source);
            if previous != Some(key) {
                total += contribution.score;
                previous = Some(key);
            }
        }
        total
    }
}

/// Returns the inclusive window of earlier positions whose gap before
/// `position` lies in `min_gap..=max_gap`, or `None` when it is empty.
fn window_before(position: u32, min_gap: u32, max_gap: u32) -> Option<(u32, u32)> {
    let high = position.checked_sub(min_gap)?.checked_sub(1)?;
    let low = position.saturating_sub(max_gap).saturating_sub(1);
    Some((low, high))
}

/// Returns the inclusive window of later positions whose gap after
/// `position` lies in `min_gap..=max_gap`.
fn window_after(position: u32, min_gap: u32, max_gap: u32) -> (u64, u64) {
    let base = u64::from(position) + 1;
    (base + u64::from(min_gap), base + u64::from(max_gap))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, StringArray};
    use arrow::record_batch::RecordBatch;

    use crate::vortex::text::stats::count_scores_for_test;
    use crate::vortex::text::{Answer, BatchText, FieldStats, Predicate, TextWork, WorkUnit};

    /// Builds a one-column batch of present values.
    fn batch(values: &[&str]) -> RecordBatch {
        let column: ArrayRef = Arc::new(StringArray::from(values.to_vec()));
        RecordBatch::try_from_iter([("detail", column)]).expect("one column")
    }

    /// Evaluates `predicate` with `stats` through the exact and indexed
    /// readers, returning both answers, the scores each computed and the
    /// candidates each metered.
    fn both(
        values: &[&str],
        predicate: Predicate<'_>,
        stats: &FieldStats,
    ) -> [(Answer, usize, usize); 2] {
        let batch = batch(values);
        let mut work = TextWork::observed(64 << 20);
        let query = BatchText::bind(&batch, "detail", predicate, &mut work).expect("bind");
        let index = query.build(&mut work).expect("postings");
        [false, true].map(|indexed| {
            work.reset_observations();
            let mut answer = None;
            let scores = count_scores_for_test(|| {
                answer = Some(if indexed {
                    query.indexed(&index, Some(stats), &mut work)
                } else {
                    query.exact(Some(stats), &mut work)
                });
            });
            let probe = work.observations().expect("probe");
            let metered = probe.completed_units(WorkUnit::Candidates);
            assert_eq!(metered, probe.scored_candidates);
            (answer.expect("ran").expect("evaluation"), scores, metered)
        })
    }

    /// `NOT NOT a` keeps the evidence and BM25 contribution of `a`, and a
    /// negated conjunction of negations keeps both positive leaves.
    #[test]
    fn double_negation_keeps_positive_evidence_and_score() {
        use Predicate::{And, Not, Token};
        let stats = FieldStats::try_new(1, 1, &[("a", 1)]).expect("population");
        let twice = Not(Box::new(Not(Box::new(Token("a")))));
        for (answer, scores, metered) in both(&["a"], twice, &stats) {
            assert_eq!(answer.truth(), &[Some(true)]);
            assert_eq!(answer.positions(0), &[0]);
            assert_eq!(answer.source_ranges(0), std::slice::from_ref(&(0..1)));
            let score = answer.scores().expect("scored")[0].expect("matched");
            assert!((score - (4.0_f64 / 3.0).ln()).abs() < 1e-12, "{score}");
            assert_eq!((scores, metered), (1, 1));
        }
        let stats = FieldStats::try_new(1, 2, &[("a", 1), ("b", 1)]).expect("population");
        let either = Not(Box::new(And(
            Box::new(Not(Box::new(Token("a")))),
            Box::new(Not(Box::new(Token("b")))),
        )));
        for (answer, scores, _) in both(&["a b"], either, &stats) {
            assert_eq!(answer.truth(), &[Some(true)]);
            assert_eq!(answer.positions(0), &[0, 1]);
            assert_eq!(answer.source_ranges(0), &[0..1, 2..3]);
            assert_eq!(scores, 2);
        }
    }

    /// Rows that fail a scored conjunction compute no score in either
    /// reader, while every accepted row is scored and metered as one
    /// candidate, so the candidate bound checks scorer work.
    #[test]
    fn rejected_rows_compute_no_scores() {
        use Predicate::{And, Token};
        let stats =
            FieldStats::try_new(4096, 8192, &[("a", 4096), ("b", 2048)]).expect("population");
        let rows = 2048;
        let conjunction = || And(Box::new(Token("a")), Box::new(Token("b")));
        for (answer, scores, metered) in both(&vec!["a"; rows], conjunction(), &stats) {
            assert_eq!(answer.truth(), vec![Some(false); rows]);
            assert_eq!(answer.scores().expect("requested"), vec![None; rows]);
            assert_eq!((scores, metered), (0, 0));
        }
        for (answer, scores, metered) in both(&vec!["a b"; rows], conjunction(), &stats) {
            assert_eq!(answer.truth(), vec![Some(true); rows]);
            assert_eq!((scores, metered), (2 * rows, rows));
        }
    }
}
