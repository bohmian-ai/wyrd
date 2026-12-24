//! Single-loop streaming reservoir feeder driven inline inside the existing
//! value loops of `AutoBloomAccumulator` and `StreamHllAccumulator`.
//!
//! Advances the deterministic Algorithm L schedule once per chunk and answers
//! `next_slot_for(row)` in `O(1)` inside each value loop so Bloom/HLL
//! (`XxHash64`) and reservoir skew/NDV (`XxHash3_128`) execute in a single
//! shared traversal with zero duplicate array/code/scalar reads.

use super::{
    ColumnSketch, ColumnSketchSummary, RESERVOIR_CAP_U64, ReservoirState, SampleOp,
    hash_bytes_nonzero,
};

/// Computes the canonical non-zero 64-bit `XxHash3_128` reservoir digest for
/// `bytes`.
#[inline]
pub(crate) fn hash_sketch_bytes(bytes: &[u8]) -> u64 {
    hash_bytes_nonzero(bytes)
}

/// Target reservoir slot for a scheduled sampled row.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SampleSlot {
    /// Append during initial reservoir fill (`total_rows <= RESERVOIR_CAP`).
    Append,
    /// Overwrite an existing reservoir slot during Algorithm L replacement.
    Replace(usize),
}

/// Per-column streaming reservoir feeder consumed inline inside the column's
/// single parallel Vortex observation loop (`AutoBloomAccumulator` or
/// `StreamHllAccumulator`).
pub(crate) struct ColumnSketchFeeder {
    sketch: ColumnSketch,
    reservoir: ReservoirState,
    sample_ops: Vec<SampleOp>,
    use_all: bool,
    cursor: usize,
}

impl ColumnSketchFeeder {
    /// Creates a fused per-column reservoir feeder for `column_name`.
    #[must_use]
    pub(crate) fn new(column_name: impl Into<String>) -> Self {
        Self {
            sketch: ColumnSketch::new(column_name),
            reservoir: ReservoirState::new(),
            sample_ops: Vec::new(),
            use_all: true,
            cursor: 0,
        }
    }

    /// Schedules deterministic Algorithm L reservoir samples for a chunk of
    /// `len` rows whose exact `non_null_rows` count will be reported via
    /// [`Self::finish_chunk_non_null`] after the single value loop completes.
    pub(crate) fn begin_chunk_streaming(&mut self, len: usize) {
        self.begin_chunk(len, 0);
    }

    /// Adds the exact `non_null_rows` count observed during a chunk started
    /// with [`Self::begin_chunk_streaming`].
    #[inline]
    pub(crate) fn finish_chunk_non_null(&mut self, non_null_rows: u64) {
        self.sketch.record_batch_counts(0, non_null_rows);
    }

    /// Schedules deterministic Algorithm L reservoir samples for a chunk of
    /// `len` rows with `non_null_rows` valid entries before the single value
    /// loop runs over `row in 0..len`.
    pub(crate) fn begin_chunk(&mut self, len: usize, non_null_rows: u64) {
        if len == 0 {
            self.sample_ops.clear();
            self.use_all = false;
            self.cursor = 0;
            return;
        }
        let rows_u64 = u64::try_from(len).unwrap_or(u64::MAX);
        self.sketch.record_batch_counts(rows_u64, non_null_rows);
        self.cursor = 0;
        let use_all = self.reservoir.total_rows.saturating_add(rows_u64) <= RESERVOIR_CAP_U64;
        if use_all {
            self.reservoir.total_rows = self.reservoir.total_rows.saturating_add(rows_u64);
            if self.reservoir.total_rows == RESERVOIR_CAP_U64 {
                self.reservoir.init_algorithm_l();
            }
            self.use_all = true;
            return;
        }
        self.use_all = false;
        self.sample_ops.clear();
        let chunk_start = self.reservoir.total_rows;
        let chunk_end = chunk_start.saturating_add(rows_u64);
        if chunk_start < RESERVOIR_CAP_U64 {
            let fill_end = RESERVOIR_CAP_U64.min(chunk_end);
            let fill_len = usize::try_from(fill_end - chunk_start).unwrap_or(len);
            for row in 0..fill_len {
                self.sample_ops.push(SampleOp { row, slot: None });
            }
            if fill_end == RESERVOIR_CAP_U64 {
                self.reservoir.init_algorithm_l();
            }
        }
        while self.reservoir.next_pick < chunk_end {
            let pick = self.reservoir.next_pick;
            let slot = self.reservoir.advance_and_pick_slot();
            if pick >= chunk_start
                && let Ok(row) = usize::try_from(pick - chunk_start)
                && row < len
            {
                self.sample_ops.push(SampleOp {
                    row,
                    slot: Some(slot),
                });
            }
        }
        self.reservoir.total_rows = chunk_end;
    }

    /// Returns `Some(slot)` if chunk-relative `row` (visited strictly in
    /// ascending order `0..len`) is scheduled for reservoir sampling, advancing
    /// the cursor in `O(1)`.
    #[inline]
    pub(crate) fn next_slot_for(&mut self, row: usize) -> Option<SampleSlot> {
        if self.use_all {
            return Some(SampleSlot::Append);
        }
        if let Some(op) = self.sample_ops.get(self.cursor)
            && op.row == row
        {
            self.cursor += 1;
            return Some(match op.slot {
                None => SampleSlot::Append,
                Some(idx) => SampleSlot::Replace(idx),
            });
        }
        None
    }

    /// Records a precomputed `XxHash3_128` sample digest into `slot`.
    #[inline]
    pub(crate) fn record_sample(&mut self, slot: SampleSlot, hash: u64) {
        match slot {
            SampleSlot::Append => self.sketch.push_sample(hash),
            SampleSlot::Replace(idx) => self.sketch.apply_sample(Some(idx), hash),
        }
    }

    /// Records the `0` NULL sentinel when `row` is scheduled for sampling.
    #[inline]
    pub(crate) fn record_null_if_sampled(&mut self, row: usize) {
        if let Some(slot) = self.next_slot_for(row) {
            self.record_sample(slot, 0);
        }
    }

    /// Observes an all-null chunk of `len` rows in `O(sample_ops)`.
    pub(crate) fn observe_all_null(&mut self, len: usize) {
        if len == 0 {
            return;
        }
        self.begin_chunk(len, 0);
        if self.use_all {
            for _ in 0..len {
                self.sketch.push_sample(0);
            }
        } else {
            for op in &self.sample_ops {
                self.sketch.apply_sample(op.slot, 0);
            }
            self.cursor = self.sample_ops.len();
        }
    }

    /// Observes a constant chunk of `len` rows, hashing `single_bytes` once.
    pub(crate) fn observe_constant_bytes(&mut self, len: usize, single_bytes: Option<&[u8]>) {
        if len == 0 {
            return;
        }
        let non_null = if single_bytes.is_some() {
            u64::try_from(len).unwrap_or(u64::MAX)
        } else {
            0
        };
        let digest = single_bytes.map_or(0, hash_bytes_nonzero);
        self.begin_chunk(len, non_null);
        if self.use_all {
            for _ in 0..len {
                self.sketch.push_sample(digest);
            }
        } else {
            for op in &self.sample_ops {
                self.sketch.apply_sample(op.slot, digest);
            }
            self.cursor = self.sample_ops.len();
        }
    }

    /// Consumes this feeder and produces the finalized [`ColumnSketchSummary`].
    #[must_use]
    pub(crate) fn finish(self) -> ColumnSketchSummary {
        self.sketch.summary()
    }
}
