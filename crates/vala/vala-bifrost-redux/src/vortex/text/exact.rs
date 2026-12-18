//! Exact evaluation by analyzing every value of the field.

use std::ops::Range;

use super::analyzer::{Tokenizer, Tokens};
use super::answer::{Answer, Hit};
use super::column::TextColumn;
use super::error::{SearchError, coordinate};
use super::eval::{Evaluator, Keys, Occurrence, Value};
use super::pattern::Matching;
use super::query::{Query, Span};
use super::stats::FieldStats;
use super::work::{ChargeKind, Charged, TextWork};

/// Receives one value's words and records query occurrences.
struct Matcher<'m> {
    /// The compiled predicate.
    query: &'m Query,
    /// Occurrences of the current value.
    occurrences: &'m mut Charged<Occurrence>,
    /// Copied keys of pattern matches.
    bytes: &'m mut Charged<u8>,
    /// Spans of the copied keys.
    spans: &'m mut Charged<Span>,
    /// Pattern matching scratch.
    matching: &'m mut Matching,
}

impl Tokens for Matcher<'_> {
    /// Records the word under its literal term and every matching pattern.
    fn token(
        &mut self,
        key: &str,
        source: Range<usize>,
        position: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let hit = Hit {
            position,
            start: coordinate(source.start, "source offsets")?,
            end: coordinate(source.end, "source offsets")?,
        };
        if let Some(term) = self.query.find(key.as_bytes()) {
            self.occurrences.push(
                Occurrence {
                    row: 0,
                    slot: term,
                    key: 0,
                    hit,
                },
                work,
            )?;
        }
        let mut copied: Option<u32> = None;
        for (pattern, compiled) in self.query.patterns().iter().enumerate() {
            if !self
                .matching
                .matches(pattern, compiled, key, self.query.operands(), work)?
            {
                continue;
            }
            let id = if let Some(id) = copied {
                id
            } else {
                let start = coordinate(self.bytes.len(), "row key bytes")?;
                self.bytes.extend_from_slice(key.as_bytes(), work)?;
                let end = coordinate(self.bytes.len(), "row key bytes")?;
                let id = coordinate(self.spans.len(), "row keys")?;
                self.spans.push(Span { start, end }, work)?;
                copied = Some(id);
                id
            };
            self.occurrences.push(
                Occurrence {
                    row: 0,
                    slot: self.query.term_count() + coordinate(pattern, "patterns")?,
                    key: id,
                    hit,
                },
                work,
            )?;
        }
        Ok(())
    }
}

/// Analyzes and evaluates every value of `column`.
///
/// # Errors
///
/// Returns [`SearchError::Invalid`] for a negative-only scored request or
/// incomplete statistics, [`SearchError::Resource`] when output or scratch
/// is refused, and interruptions observed during analysis or scoring.
pub(super) fn evaluate(
    column: TextColumn<'_>,
    query: &Query,
    stats: Option<&FieldStats>,
    work: &mut TextWork,
) -> Result<Answer, SearchError> {
    work.check()?;
    query.require_scorable(stats.is_some())?;
    let mut answer = Answer::new(column.len(), stats.is_some(), work)?;
    let mut tokenizer = Tokenizer::new(work);
    let mut occurrences = Charged::new(work, ChargeKind::Scratch);
    let mut bytes = Charged::new(work, ChargeKind::Scratch);
    let mut spans = Charged::new(work, ChargeKind::Scratch);
    let mut matching = Matching::new(query.patterns(), work)?;
    let mut evaluator = Evaluator::new(query, stats, work);
    for row in 0..column.len() {
        let Some(text) = column.value(row) else {
            answer.push_null(work)?;
            continue;
        };
        work.record(|probe| &mut probe.body_decodes, 1);
        work.record(|probe| &mut probe.analyzed_rows, 1);
        occurrences.clear();
        bytes.clear();
        spans.clear();
        let mut matcher = Matcher {
            query,
            occurrences: &mut occurrences,
            bytes: &mut bytes,
            spans: &mut spans,
            matching: &mut matching,
        };
        let length = tokenizer.analyze(text, &mut matcher, work)?;
        let keys = Keys::Row {
            bytes: &bytes,
            spans: &spans,
        };
        let terms = query.term_count();
        occurrences.sort_unstable_by(|a, b| keys.order(terms, a, b));
        let value = Value {
            occurrences: &occurrences,
            keys,
            length,
        };
        evaluator.row(value, &mut answer, work)?;
    }
    Ok(answer)
}
