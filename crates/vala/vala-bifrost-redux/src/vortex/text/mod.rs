//! In-memory lexical search over one text field of a final-order Arrow batch.
//!
//! A caller binds a field and a [`Predicate`] once with [`BatchText::bind`],
//! then evaluates it exactly by analyzing every value or through positional
//! [`Postings`] built from the whole field. Both readers share one analyzer
//! ([`ANALYZER_PROFILE`]) and one row evaluator, so they return identical
//! truth, positions and original byte ranges. Supplying [`FieldStats`]
//! additionally scores matching rows with BM25; without them no scoring work
//! runs.
//!
//! Every byte an operation grows is admitted against the caller's
//! [`TextWork`] grant and memory pool before the growth, and work is checked
//! for cancellation and the deadline at each [`WorkUnit`] bound. Errors are
//! terminal and release every reservation the operation took.

mod analyzer;
mod answer;
mod column;
mod detached;
mod encoded;
mod error;
mod eval;
mod exact;
mod format;
mod index;
mod indexed;
mod pattern;
mod probe;
mod query;
mod stats;
mod work;

#[cfg(test)]
mod acceptance;

use arrow::record_batch::RecordBatch;

pub use analyzer::ANALYZER_PROFILE;
pub use answer::{Answer, Matches};
pub(in crate::vortex) use detached::SparseMatches;
#[cfg_attr(
    not(test),
    expect(
        unused_imports,
        reason = "re-exported for sibling crate::vortex history readers"
    )
)]
pub(in crate::vortex) use detached::SparseSlotMatch;
pub use detached::{DetachedPostingReader, ReopenedTextIndex};
pub use encoded::EncodedTextIndex;
pub use error::SearchError;
pub use format::{TextIndexHeader, TextIndexRanges, TextSection};
pub use index::{PostingReader, Postings};
pub use probe::Observations;
pub use query::Predicate;
pub use stats::FieldStats;
pub(in crate::vortex) use work::{Charge, ChargeKind, Charged, ChargedString};
pub use work::{TextWork, WorkUnit};

#[cfg(test)]
pub(crate) use probe::{
    exercise_diagnostic_operations_for_test, observe_diagnostic_operations_for_test,
};

use column::TextColumn;
use query::Query;

/// Verifies the analyzer profile, checks work limits, resolves `before_compile`,
/// compiles `predicate`, and enforces scorable-clause rules.
///
/// # Errors
///
/// Propagates profile, input, resource, and interruption failures from the
/// shared query-preparation stages.
fn prepare_with<T>(
    predicate: Predicate<'_>,
    scored: bool,
    work: &mut TextWork,
    before_compile: impl FnOnce() -> Result<T, SearchError>,
) -> Result<(T, Query), SearchError> {
    analyzer::verify_profile()?;
    work.check()?;
    let resolved = before_compile()?;
    let query = Query::compile(&predicate, work)?;
    query.require_scorable(scored)?;
    Ok((resolved, query))
}

/// A validated, compiled lexical query awaiting attachment to a borrowed
/// column of UTF-8 values or a [`ReopenedTextIndex`].
///
/// Holds its compiled query reservations until attached to [`BatchText`] or
/// dropped.
#[derive(Debug)]
pub struct PreparedText {
    /// The compiled predicate.
    query: Query,
}

impl PreparedText {
    /// Verifies the analyzer profile, checks work limits, validates and
    /// compiles `predicate`, and checks scorable-clause rules before any text
    /// column is attached.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] when the linked Unicode data differs
    /// from the analyzer profile, [`SearchError::Invalid`] for an invalid
    /// predicate or a negative-only predicate when `scored` is true,
    /// [`SearchError::Resource`] when compilation is refused, and
    /// interruptions observed at the entry or analysis check.
    pub fn prepare(
        predicate: Predicate<'_>,
        scored: bool,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        let ((), query) = prepare_with(predicate, scored, work, || Ok(()))?;
        Ok(Self { query })
    }

    /// Attaches a borrowed slice of non-null UTF-8 values to this compiled
    /// query without allocating an Arrow batch.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when `values` exceeds `u32`
    /// coordinates.
    pub(in crate::vortex) fn bind_strs<'a>(
        self,
        values: &'a [&'a str],
    ) -> Result<BatchText<'a>, SearchError> {
        Ok(BatchText {
            column: TextColumn::from_strs(values)?,
            query: self.query,
        })
    }
}

/// A validated predicate bound to one text field of one batch.
///
/// Holds its compiled query reservations until dropped. The bound field is
/// selected by name, never by ordinal.
#[derive(Debug)]
pub struct BatchText<'a> {
    /// The selected column.
    column: TextColumn<'a>,
    /// The compiled predicate.
    query: Query,
}

impl<'a> BatchText<'a> {
    /// Selects `field` in `batch` and validates and compiles `predicate`
    /// before any value is read.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] when the linked Unicode data differs
    /// from the analyzer profile, [`SearchError::Invalid`] for a missing,
    /// duplicate or non-string field or an invalid predicate,
    /// [`SearchError::Resource`] when compilation is refused, and
    /// interruptions observed at the entry check.
    pub fn bind(
        batch: &'a RecordBatch,
        field: &str,
        predicate: Predicate<'_>,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        let (column, query) =
            prepare_with(predicate, false, work, || TextColumn::resolve(batch, field))?;
        Ok(Self { column, query })
    }

    /// Indexes every value of the bound field in supplied order,
    /// independent of the predicate.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when scratch or output is refused
    /// and [`SearchError::Cancelled`] or [`SearchError::Deadline`] observed
    /// during analysis.
    pub fn build(&self, work: &mut TextWork) -> Result<Postings, SearchError> {
        Postings::build(self.column, work)
    }

    /// Evaluates every row by analyzing its value; scores when `stats` are
    /// supplied.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for a negative-only scored predicate
    /// or statistics lacking a matched key, [`SearchError::Resource`] when
    /// scratch or output is refused, and interruptions observed during
    /// analysis or scoring.
    pub fn exact(
        &self,
        stats: Option<&FieldStats>,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        exact::evaluate(self.column, &self.query, stats, work)
    }

    /// Evaluates every row from `postings` of this field without reading
    /// values; scores when `stats` are supplied.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when `postings` index another row
    /// count, for a negative-only scored predicate or incomplete statistics;
    /// [`SearchError::Resource`] when scratch or output is refused;
    /// [`SearchError::Corrupt`] for invalid stored postings; and
    /// interruptions observed while reading, expanding or scoring.
    pub fn indexed(
        &self,
        postings: &Postings,
        stats: Option<&FieldStats>,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        indexed::evaluate(self.column.len(), postings, &self.query, stats, work)
    }

    /// Encodes every value of the bound field in supplied final order into
    /// a detached [`EncodedTextIndex`] tagged with `field_id` and
    /// [`ANALYZER_PROFILE`].
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] on analyzer mismatch,
    /// [`SearchError::Invalid`] when `field_id <= 0` or coordinates exceed
    /// `u32`, [`SearchError::Resource`] when scratch or finalization output
    /// is refused (leaving zero bytes emitted), and work interruptions.
    pub fn encode_detached(
        &self,
        field_id: i32,
        work: &mut TextWork,
    ) -> Result<EncodedTextIndex, SearchError> {
        analyzer::verify_profile()?;
        work.check()?;
        EncodedTextIndex::encode_column(self.column, field_id, ANALYZER_PROFILE, work)
    }

    /// Counts matching rows using `ranges` when present and compatible with
    /// `(expected_field_id, ANALYZER_PROFILE)`, falling back to exact
    /// evaluation when `ranges` is `None` or intact with an incompatible
    /// field ID or analyzer revision.
    ///
    /// # Errors
    ///
    /// Propagates [`SearchError::Corrupt`] without falling back if supplied
    /// range bytes are damaged, [`SearchError::Invalid`] if compatible ranges
    /// index a different row count, plus [`SearchError::Resource`],
    /// [`SearchError::Profile`], and work interruptions.
    pub fn count_detached(
        &self,
        expected_field_id: i32,
        ranges: Option<TextIndexRanges<'_>>,
        work: &mut TextWork,
    ) -> Result<u64, SearchError> {
        analyzer::verify_profile()?;
        work.check()?;
        if let Some(ranges) = ranges {
            let reopened = ReopenedTextIndex::open(ranges, work)?;
            if reopened.is_compatible(expected_field_id, ANALYZER_PROFILE) {
                if reopened.row_count() as usize != self.column.len() {
                    return Err(SearchError::invalid(format!(
                        "detached postings index {} rows, the batch has {}",
                        reopened.row_count(),
                        self.column.len()
                    )));
                }
                return reopened.count_query(&self.query, work);
            }
        }
        let exact = exact::evaluate(self.column, &self.query, None, work)?;
        Ok(exact
            .truth()
            .iter()
            .filter(|truth| **truth == Some(true))
            .count() as u64)
    }

    /// Evaluates every row using `ranges` when present and compatible with
    /// `(expected_field_id, ANALYZER_PROFILE)`, falling back to exact
    /// evaluation when `ranges` is `None` or intact with an incompatible
    /// field ID or analyzer revision.
    ///
    /// When `need_evidence` is false and compatible ranges are supplied,
    /// non-phrase evaluations skip reading positions and source offsets.
    ///
    /// # Errors
    ///
    /// Propagates [`SearchError::Corrupt`] without falling back if supplied
    /// range bytes are damaged, [`SearchError::Invalid`] for invalid scoring
    /// requests or row-count mismatches, plus [`SearchError::Resource`],
    /// [`SearchError::Profile`], and work interruptions.
    pub fn evaluate_detached(
        &self,
        expected_field_id: i32,
        ranges: Option<TextIndexRanges<'_>>,
        stats: Option<&FieldStats>,
        need_evidence: bool,
        work: &mut TextWork,
    ) -> Result<Answer, SearchError> {
        analyzer::verify_profile()?;
        work.check()?;
        self.query.require_scorable(stats.is_some())?;
        if let Some(ranges) = ranges {
            let reopened = ReopenedTextIndex::open(ranges, work)?;
            if reopened.is_compatible(expected_field_id, ANALYZER_PROFILE) {
                if reopened.row_count() as usize != self.column.len() {
                    return Err(SearchError::invalid(format!(
                        "detached postings index {} rows, the batch has {}",
                        reopened.row_count(),
                        self.column.len()
                    )));
                }
                return if need_evidence {
                    reopened.matches_query(&self.query, stats, work)
                } else if let Some(stats) = stats {
                    reopened.score_query(&self.query, stats, work)
                } else {
                    reopened.filter_query(&self.query, work)
                };
            }
        }
        exact::evaluate(self.column, &self.query, stats, work)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Int64Array, StringArray};
    use arrow::record_batch::RecordBatch;

    use super::{BatchText, FieldStats, Predicate, PreparedText, SearchError, TextWork};

    /// `PreparedText::prepare` rejects negative-only scored queries before any
    /// column exists and releases reservations, while valid prepared queries
    /// hold compile bytes until attached to borrowed values and dropped.
    #[test]
    fn prepared_text_validates_scoring_and_binds_borrowed_strs() {
        let mut work = TextWork::observed(1 << 20);
        let negative = Predicate::Not(Box::new(Predicate::Token("a")));
        assert!(matches!(
            PreparedText::prepare(negative, true, &mut work),
            Err(SearchError::Invalid { .. })
        ));
        assert_eq!(work.held_bytes(), 0);

        let prepared =
            PreparedText::prepare(Predicate::Token("café"), true, &mut work).expect("prepare");
        assert!(work.held_bytes() > 0);
        let bound = prepared
            .bind_strs(&["cafe\u{301}", "other"])
            .expect("bind strs");
        let stats = FieldStats::try_new(2, 2, &[("café", 1)]).expect("stats");
        let answer = bound.exact(Some(&stats), &mut work).expect("exact");
        assert_eq!(answer.truth(), &[Some(true), Some(false)]);
        assert!(answer.scores().expect("scores")[0].is_some());
        drop((answer, bound));
        assert_eq!(work.held_bytes(), 0);
    }

    /// `BatchText::bind` resolves and validates the Arrow column before
    /// compiling the predicate, so missing or non-string fields fail with
    /// `SearchError::Invalid` even under a zero-byte grant.
    #[test]
    fn batch_text_bind_rejects_missing_and_non_string_fields_before_compile() {
        let count_col: ArrayRef = Arc::new(Int64Array::from(vec![1, 2]));
        let text_col: ArrayRef = Arc::new(StringArray::from(vec!["needle", "other"]));
        let batch = RecordBatch::try_from_iter([("count", count_col), ("detail", text_col)])
            .expect("batch");

        for field in ["missing", "count"] {
            let mut work = TextWork::observed(0);
            let outcome = BatchText::bind(&batch, field, Predicate::Token("needle"), &mut work);
            assert!(
                matches!(outcome, Err(SearchError::Invalid { .. })),
                "field {field} got {outcome:?}"
            );
            assert_eq!(work.held_bytes(), 0);
        }
    }
}
