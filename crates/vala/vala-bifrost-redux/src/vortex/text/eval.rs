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
            Self::Dictionary(postings) => postings.term_key(id),
            Self::Row { bytes, spans } => spans[id as usize].of(bytes),
        }
    }

    /// Orders two key ids by their bytes.
    fn compare(&self, a: u32, b: u32) -> Ordering {
        match self {
            Self::Dictionary(_) => a.cmp(&b),
            Self::Row { .. } => self.bytes(a).cmp(self.bytes(b)),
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
                    },
                    work,
                )?,
            }
        }
        let root = self.query.root();
        self.truths.clear();
        for id in 0..=root {
            let truth = self.truth(id, value, work)?;
            self.truths.push(truth, work)?;
        }
        let truth = self.truths[root as usize];
        if truth {
            self.collect(root, true, value, work)?;
        }
        self.evidence.sort_unstable_by_key(|hit| hit.position);
        let mut kept = 0;
        for index in 0..self.evidence.len() {
            if kept == 0 || self.evidence[index].position != self.evidence[kept - 1].position {
                self.evidence[kept] = self.evidence[index];
                kept += 1;
            }
        }
        self.evidence.truncate(kept);
        let score = match (truth, self.stats) {
            (true, Some(_)) => {
                work.record(|probe| &mut probe.scored_candidates, 1);
                let score = self.sum(value.keys);
                work.advance(WorkUnit::Candidates, 1)?;
                Some(score)
            }
            _ => None,
        };
        answer.push_row(truth, &self.evidence, score, work)
    }

    /// Returns the groups of `slot`.
    fn slot(&self, slot: u32) -> &[Group] {
        let start = self.groups.partition_point(|group| group.slot < slot);
        let end = self.groups.partition_point(|group| group.slot <= slot);
        &self.groups[start..end]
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
        value: Value<'_>,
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
            } => self.phrase(query.sequence(terms), min_gap, max_gap, false, value, work)?,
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
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let query = self.query;
        let node = query.node_at(id);
        match node {
            Node::And(left, right) | Node::Or(left, right) => {
                for child in [left, right] {
                    if self.truths[child as usize] == positive {
                        self.collect(child, positive, value, work)?;
                    }
                }
                return Ok(());
            }
            Node::Not(inner) => return self.collect(inner, !positive, value, work),
            _ if !positive => return Ok(()),
            _ => {}
        }
        match node {
            Node::Term(term) => self.terms(&[term], value, work),
            Node::All(span) | Node::Any(span, _) => self.terms(query.sequence(span), value, work),
            Node::Pattern(pattern) => self.pattern(query.term_count() + pattern, value, work),
            Node::Phrase {
                terms,
                min_gap,
                max_gap,
            } => self
                .phrase(query.sequence(terms), min_gap, max_gap, true, value, work)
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
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        for term in terms {
            if let Some(&group) = self.slot(*term).first() {
                self.witness(group, value, work)?;
                self.contribute(Source::Term(*term), group, value, work)?;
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
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let start = self.groups.partition_point(|group| group.slot < slot);
        let end = self.groups.partition_point(|group| group.slot <= slot);
        let mut best: Option<(f64, Group)> = None;
        for index in start..end {
            let group = self.groups[index];
            self.witness(group, value, work)?;
            if let Some(stats) = self.stats {
                let score = stats.score(
                    value.keys.bytes(group.key),
                    (group.end - group.start) as usize,
                    value.length,
                )?;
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
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<bool, SearchError> {
        self.flags.clear();
        self.counts.clear();
        for term in terms {
            let Some(&group) = self.slot(*term).first() else {
                return Ok(false);
            };
            let width = (group.end - group.start) as usize;
            self.flags.reserve(width, work)?;
            self.counts.reserve(width + 1, work)?;
            for _ in 0..width {
                self.flags.push(false, work)?;
            }
            for _ in 0..=width {
                self.counts.push(0, work)?;
            }
        }
        let group = |evaluator: &Self, step: usize| evaluator.slot(terms[step])[0];
        let positions = |group: Group| &value.occurrences[group.start as usize..group.end as usize];
        // Forward: an occurrence is reachable when a reachable occurrence of
        // the previous step lies within the gap window before it.
        let (mut flag_base, mut count_base) = (0, 0);
        let mut previous: Option<(Group, usize, usize)> = None;
        for step in 0..terms.len() {
            let current = group(self, step);
            let hits = positions(current);
            for (index, occurrence) in hits.iter().enumerate() {
                let reachable = previous.is_none_or(|(before, _, before_counts)| {
                    let window = window_before(occurrence.hit.position, min_gap, max_gap);
                    window.is_some_and(|(low, high)| {
                        let earlier = positions(before);
                        let a = earlier.partition_point(|o| o.hit.position < low);
                        let b = earlier.partition_point(|o| o.hit.position <= high);
                        self.counts[before_counts + b] > self.counts[before_counts + a]
                    })
                });
                self.flags[flag_base + index] = reachable;
                self.counts[count_base + index + 1] =
                    self.counts[count_base + index] + u32::from(reachable);
            }
            previous = Some((current, flag_base, count_base));
            flag_base += hits.len();
            count_base += hits.len() + 1;
        }
        let Some((last, last_flags, last_counts)) = previous else {
            return Ok(false);
        };
        if self.counts[last_counts + positions(last).len()] == 0 {
            return Ok(false);
        }
        if !collect {
            return Ok(true);
        }
        // Backward: keep occurrences that also reach a kept occurrence of the
        // next step, then witness every kept occurrence.
        let mut next = (last, last_flags, last_counts);
        self.witness_flags(last, last_flags, value, work)?;
        for step in (0..terms.len().saturating_sub(1)).rev() {
            let current = group(self, step);
            let hits = positions(current);
            let flag_start = next.1 - hits.len();
            let count_start = next.2 - hits.len() - 1;
            let later = positions(next.0);
            for (index, occurrence) in hits.iter().enumerate() {
                if !self.flags[flag_start + index] {
                    continue;
                }
                let (low, high) = window_after(occurrence.hit.position, min_gap, max_gap);
                let a = later.partition_point(|o| u64::from(o.hit.position) < low);
                let b = later.partition_point(|o| u64::from(o.hit.position) <= high);
                self.flags[flag_start + index] = self.counts[next.2 + b] > self.counts[next.2 + a];
            }
            for index in 0..hits.len() {
                self.counts[count_start + index + 1] =
                    self.counts[count_start + index] + u32::from(self.flags[flag_start + index]);
            }
            self.witness_flags(current, flag_start, value, work)?;
            next = (current, flag_start, count_start);
        }
        for term in terms {
            let group = self.slot(*term)[0];
            self.contribute(Source::Term(*term), group, value, work)?;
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
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        for (index, occurrence) in value.occurrences[group.start as usize..group.end as usize]
            .iter()
            .enumerate()
        {
            if self.flags[flags + index] {
                self.evidence.push(occurrence.hit, work)?;
            }
        }
        Ok(())
    }

    /// Witnesses every occurrence of `group`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when evidence growth is refused.
    fn witness(
        &mut self,
        group: Group,
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let hits = &value.occurrences[group.start as usize..group.end as usize];
        self.evidence.reserve(hits.len(), work)?;
        for occurrence in hits {
            self.evidence.push(occurrence.hit, work)?;
        }
        Ok(())
    }

    /// Scores one key's group when scoring.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when contribution growth is refused
    /// and [`SearchError::Invalid`] when supplied statistics lack the key.
    fn contribute(
        &mut self,
        source: Source,
        group: Group,
        value: Value<'_>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let Some(stats) = self.stats else {
            return Ok(());
        };
        let key = self.key(source, value.keys);
        let score = stats.score(key, (group.end - group.start) as usize, value.length)?;
        self.contributions
            .push(Contribution { source, score }, work)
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
