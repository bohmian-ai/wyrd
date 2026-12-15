//! Row truth, matched evidence and optional scores returned to the caller.

use std::ops::Range;

use super::error::{SearchError, coordinate};
use super::work::{ChargeKind, Charged, TextWork};

/// One matched word: its position and original UTF-8 byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hit {
    /// Zero-based word position in the value.
    pub(super) position: u32,
    /// First source byte.
    pub(super) start: u32,
    /// One past the last source byte.
    pub(super) end: u32,
}

/// The answer of one exact or indexed evaluation over a whole batch.
///
/// Every buffer is an output reservation held until the answer drops.
#[derive(Debug)]
pub struct Answer {
    /// SQL truth per row: `None` for a null value.
    truth: Charged<Option<bool>>,
    /// Per-row offsets into `positions` and `ranges`; one more than rows.
    offsets: Charged<u32>,
    /// Matched positions of satisfied positive clauses, ascending per row.
    positions: Charged<u32>,
    /// Original byte ranges parallel to `positions`.
    ranges: Charged<Range<usize>>,
    /// BM25 per row when scoring was requested: `None` unless matched.
    scores: Option<Charged<Option<f64>>>,
}

/// Comparable row truth and evidence, excluding scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Matches<'a> {
    /// SQL truth per row.
    pub truth: &'a [Option<bool>],
    /// Per-row evidence offsets.
    pub offsets: &'a [u32],
    /// Matched positions.
    pub positions: &'a [u32],
    /// Original byte ranges of the matched positions.
    pub ranges: &'a [Range<usize>],
}

impl Answer {
    /// Admits the fixed-size outputs for `rows` rows, truth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when an output reservation is refused.
    pub(super) fn new(rows: usize, scored: bool, work: &mut TextWork) -> Result<Self, SearchError> {
        let truth = Charged::with_capacity(rows, work, ChargeKind::Output)?;
        let mut offsets = Charged::with_capacity(rows.saturating_add(1), work, ChargeKind::Output)?;
        offsets.push(0, work)?;
        let scores = if scored {
            Some(Charged::with_capacity(rows, work, ChargeKind::Output)?)
        } else {
            None
        };
        Ok(Self {
            truth,
            offsets,
            positions: Charged::new(work, ChargeKind::Output),
            ranges: Charged::new(work, ChargeKind::Output),
            scores,
        })
    }

    /// Appends a null row.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when output growth is refused.
    pub(super) fn push_null(&mut self, work: &mut TextWork) -> Result<(), SearchError> {
        self.truth.push(None, work)?;
        self.close_row(work)?;
        if let Some(scores) = self.scores.as_mut() {
            scores.push(None, work)?;
        }
        Ok(())
    }

    /// Appends a present row with its evidence, sorted and distinct by
    /// position, and its score when scoring.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when output growth is refused.
    pub(super) fn push_row(
        &mut self,
        truth: bool,
        evidence: &[Hit],
        score: Option<f64>,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.truth.push(Some(truth), work)?;
        self.positions.reserve(evidence.len(), work)?;
        self.ranges.reserve(evidence.len(), work)?;
        for hit in evidence {
            self.positions.push(hit.position, work)?;
            self.ranges
                .push(hit.start as usize..hit.end as usize, work)?;
        }
        self.close_row(work)?;
        if let Some(scores) = self.scores.as_mut() {
            scores.push(score, work)?;
        }
        Ok(())
    }

    /// Records the end offset of the row just appended.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when the evidence position count exceeds
    /// `u32::MAX` and [`SearchError::Resource`] when the offset's growth is
    /// refused.
    fn close_row(&mut self, work: &mut TextWork) -> Result<(), SearchError> {
        let end = coordinate(self.positions.len(), "evidence positions")?;
        self.offsets.push(end, work)
    }

    /// Returns SQL truth per row: `None` for null values.
    #[must_use]
    pub fn truth(&self) -> &[Option<bool>] {
        &self.truth
    }

    /// Returns truth and evidence for comparing two evaluations.
    #[must_use]
    pub fn matches(&self) -> Matches<'_> {
        Matches {
            truth: &self.truth,
            offsets: &self.offsets,
            positions: &self.positions,
            ranges: &self.ranges,
        }
    }

    /// Returns the matched positions of `row`, ascending.
    ///
    /// # Panics
    ///
    /// Panics when `row` is not a row of the evaluated batch.
    #[must_use]
    pub fn positions(&self, row: usize) -> &[u32] {
        &self.positions[self.evidence(row)]
    }

    /// Returns the original UTF-8 byte ranges of `row`'s matched positions.
    ///
    /// # Panics
    ///
    /// Panics when `row` is not a row of the evaluated batch.
    #[must_use]
    pub fn source_ranges(&self, row: usize) -> &[Range<usize>] {
        &self.ranges[self.evidence(row)]
    }

    /// Returns per-row scores when statistics were supplied.
    #[must_use]
    pub fn scores(&self) -> Option<&[Option<f64>]> {
        self.scores.as_deref()
    }

    /// Returns `row`'s evidence index range.
    fn evidence(&self, row: usize) -> Range<usize> {
        self.offsets[row] as usize..self.offsets[row + 1] as usize
    }
}
