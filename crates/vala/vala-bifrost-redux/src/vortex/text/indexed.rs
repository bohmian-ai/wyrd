//! Evaluation through positional postings without reading field values.

use super::answer::Answer;
use super::error::SearchError;
use super::eval::{Evaluator, Keys, Occurrence, Value};
use super::index::{BLOCK, Cursor, Postings};
use super::pattern::Matching;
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
    let capacity = work.expansion_terms();
    let mut buffer = Charged::with_capacity(capacity, work, ChargeKind::Scratch)?;
    let mut matching = Matching::new(query.patterns(), work)?;
    for (pattern, compiled) in query.patterns().iter().enumerate() {
        let slot = query.term_count() + super::error::coordinate(pattern, "patterns")?;
        work.record(|probe| &mut probe.dictionary_lookups, 1);
        let range = compiled
            .prefix(query.operands())
            .map_or(0..postings.term_count(), |prefix| {
                postings.prefix_range(prefix)
            });
        let mut next = range.start;
        while next < range.end {
            let take = work.room(WorkUnit::Terms).min(range.end - next);
            let mut examined = 0;
            while examined < take && buffer.len() < capacity {
                let id = super::error::coordinate(next + examined, "dictionary terms")?;
                examined += 1;
                let key = postings.term_key(id);
                if matching.matches(pattern, compiled, key, query.operands(), work)? {
                    buffer.push(id, work)?;
                }
            }
            next += examined;
            work.advance(WorkUnit::Terms, examined)?;
            if buffer.len() == capacity {
                flush(&mut reads, &mut buffer, slot, work)?;
            }
        }
        flush(&mut reads, &mut buffer, slot, work)?;
    }
    drop((buffer, matching));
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

/// Reads the postings of every buffered expansion term, then empties the
/// buffer.
///
/// # Errors
///
/// Returns the errors of reading one term's postings.
fn flush(
    reads: &mut Reads<'_>,
    buffer: &mut Charged<u32>,
    slot: u32,
    work: &mut TextWork,
) -> Result<(), SearchError> {
    if buffer.is_empty() {
        return Ok(());
    }
    work.record(|probe| &mut probe.expansion_batches, 1);
    work.record(|probe| &mut probe.expansion_terms, buffer.len());
    let buffered = buffer.len();
    if let Some(probe) = work.probe() {
        let grown = buffered.saturating_sub(probe.max_buffered_terms);
        super::probe::Observations::add(&mut probe.max_buffered_terms, grown);
    }
    for &term in buffer.iter() {
        reads.collect(term, slot, work)?;
    }
    buffer.clear();
    Ok(())
}
