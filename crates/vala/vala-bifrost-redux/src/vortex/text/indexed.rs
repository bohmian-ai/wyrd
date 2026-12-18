//! Evaluation through positional postings without reading field values.

use super::answer::Answer;
use super::error::SearchError;
use super::eval::{Evaluator, Keys, Occurrence, Value};
use super::format::{ProbeNeighborhood, ValidatedKey};
use super::index::{BLOCK, Cursor, Postings};
use super::pattern::{PatternDictionary, expand_patterns};
use super::query::Query;
use super::stats::FieldStats;
use super::work::{ChargeKind, Charged, TextWork, WorkUnit};

/// Scratch shared by every term read of one evaluation.
struct Reads<'r> {
    /// The postings read.
    postings: &'r Postings,
    /// Occurrences of every query slot across the batch.
    occurrences: Charged<Occurrence>,
    /// Admitted block of decoded rows.
    block: Charged<u32>,
}

impl Reads<'_> {
    /// Decodes every posting and position of dictionary `term` as `slot`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Corrupt`] for an invalid stored row, offset or
    /// position, [`SearchError::Resource`] when occurrence growth is refused,
    /// and interruptions observed at the posting check.
    fn collect(&mut self, term: u32, slot: u32, work: &mut TextWork) -> Result<(), SearchError> {
        let postings = self.postings;
        let mut cursor = Cursor::new(postings, term);
        while let Some(first) = cursor.decode(postings, &mut self.block, work)? {
            for (offset, &row) in self.block.iter().enumerate() {
                let stored = postings.entry_range(first + offset)?;
                let length = postings.length(row as usize);
                let mut previous: Option<u32> = None;
                let mut at = stored.start;
                while at < stored.end {
                    let take = work.room(WorkUnit::Postings).min(stored.end - at);
                    self.occurrences.reserve(take, work)?;
                    for index in at..at + take {
                        let hit = postings.hit(index);
                        if hit.position >= length
                            || previous.is_some_and(|before| hit.position <= before)
                            || hit.start >= hit.end
                        {
                            return Err(SearchError::corrupt(format!(
                                "row {row} stores position {} of {length} words",
                                hit.position
                            )));
                        }
                        previous = Some(hit.position);
                        self.occurrences.push(
                            Occurrence {
                                row,
                                slot,
                                key: term,
                                hit,
                            },
                            work,
                        )?;
                    }
                    at += take;
                    work.record(|probe| &mut probe.positions_read, take);
                    work.advance(WorkUnit::Postings, take)?;
                }
            }
        }
        Ok(())
    }
}

impl PatternDictionary for Reads<'_> {
    fn term_count(&self) -> usize {
        self.postings.term_count()
    }

    fn probe_key(
        &self,
        id: u32,
        work: &mut TextWork,
    ) -> Result<ProbeNeighborhood<'_>, SearchError> {
        if work.room(WorkUnit::Terms) == 0 {
            work.check()?;
        }
        work.advance(WorkUnit::Terms, 1)?;
        Ok(ProbeNeighborhood {
            left: None,
            mid: (id, ValidatedKey::Borrowed(self.postings.term_key(id))),
            right: None,
        })
    }

    fn scan_key(&self, id: u32, work: &mut TextWork) -> Result<ValidatedKey<'_>, SearchError> {
        if work.room(WorkUnit::Terms) == 0 {
            work.check()?;
        }
        work.advance(WorkUnit::Terms, 1)?;
        Ok(ValidatedKey::Borrowed(self.postings.term_key(id)))
    }

    fn collect_term(
        &mut self,
        term: u32,
        slot: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.collect(term, slot, work)
    }
}

/// Evaluates every row of the indexed field from its postings.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] when the postings index another row
/// count, for a negative-only scored request or incomplete statistics;
/// [`SearchError::Resource`] when output or scratch is refused;
/// [`SearchError::Corrupt`] for invalid stored postings; and interruptions
/// observed while reading, expanding or scoring.
pub(super) fn evaluate(
    rows: usize,
    postings: &Postings,
    query: &Query,
    stats: Option<&FieldStats>,
    work: &mut TextWork,
) -> Result<Answer, SearchError> {
    work.check()?;
    query.require_scorable(stats.is_some())?;
    if postings.rows() as usize != rows {
        return Err(SearchError::invalid(format!(
            "postings index {} rows, the batch has {rows}",
            postings.rows()
        )));
    }
    let mut answer = Answer::new(rows, stats.is_some(), work)?;
    let mut reads = Reads {
        postings,
        occurrences: Charged::new(work, ChargeKind::Scratch),
        block: Charged::with_capacity(BLOCK, work, ChargeKind::Scratch)?,
    };
    for term in 0..query.term_count() {
        work.record(|probe| &mut probe.dictionary_lookups, 1);
        if let Some(id) = postings.find(query.term(term)) {
            reads.collect(id, term, work)?;
        }
    }
    expand_patterns(&mut reads, query, work)?;
    let keys = Keys::Dictionary(postings);
    let terms = query.term_count();
    let mut occurrences = reads.occurrences;
    drop(reads.block);
    occurrences.sort_unstable_by(|a, b| keys.order(terms, a, b));
    let mut evaluator = Evaluator::new(query, stats, work);
    let mut at = 0;
    for row in 0..rows {
        let start = at;
        while occurrences
            .get(at)
            .is_some_and(|occurrence| occurrence.row as usize == row)
        {
            at += 1;
        }
        if postings.is_null(row) {
            answer.push_null(work)?;
            continue;
        }
        let value = Value {
            occurrences: &occurrences[start..at],
            keys,
            length: postings.length(row),
        };
        evaluator.row(value, &mut answer, work)?;
    }
    Ok(answer)
}
