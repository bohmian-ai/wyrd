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
mod error;
mod eval;
mod exact;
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
pub use error::SearchError;
pub use index::{PostingReader, Postings};
pub use probe::Observations;
pub use query::Predicate;
pub use stats::FieldStats;
pub(in crate::vortex) use work::{ChargeKind, Charged};
pub use work::{TextWork, WorkUnit};

#[cfg(test)]
pub(crate) use probe::{
    exercise_diagnostic_operations_for_test, observe_diagnostic_operations_for_test,
};

use column::TextColumn;
use query::Query;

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
        Self::bind_with(predicate, work, || TextColumn::resolve(batch, field))
    }

    /// Binds `predicate` to a borrowed slice of non-null UTF-8 values without
    /// allocating an Arrow batch.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Profile`] when the linked Unicode data differs
    /// from the analyzer profile, [`SearchError::Invalid`] when `values`
    /// exceeds `u32` coordinates or `predicate` is invalid,
    /// [`SearchError::Resource`] when compilation is refused, and
    /// interruptions observed at the entry check.
    pub(in crate::vortex) fn bind_strs(
        values: &'a [&'a str],
        predicate: Predicate<'_>,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        Self::bind_with(predicate, work, || TextColumn::from_strs(values))
    }

    /// Verifies the analyzer profile, checks work limits, resolves `column`,
    /// and compiles `predicate`.
    ///
    /// # Errors
    ///
    /// Propagates profile, input, resource, and interruption failures from the
    /// shared bind stages.
    fn bind_with(
        predicate: Predicate<'_>,
        work: &mut TextWork,
        column: impl FnOnce() -> Result<TextColumn<'a>, SearchError>,
    ) -> Result<Self, SearchError> {
        analyzer::verify_profile()?;
        work.check()?;
        let column = column()?;
        let query = Query::compile(&predicate, work)?;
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
}
