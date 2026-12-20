//! Subdivision state, capacity sizing, and optional execution-local work
//! diagnostics owned by [`super::OwnerFold`].

use std::sync::atomic::{AtomicU64, Ordering};

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use super::OwnerFailureKind;
use crate::storage::dictionary::key::SUB_SPLIT_BITS;

/// Process-wide count of owner saturation retries: a filled table sized
/// below its estimate (`groups < est`) rereading its partition at the same
/// depth with `groups = est`. Diagnostics read it to see how often group
/// estimates undersize owner tables; it never affects a fold.
pub(crate) static TABLE_RETRIES: AtomicU64 = AtomicU64::new(0);

/// Recursive partition/sub-partition state bundled to keep fold calls concise.
#[derive(Clone, Copy)]
pub(crate) struct SubState {
    pub(crate) partition: u32,
    pub(crate) depth: u8,
    pub(crate) reread: u8,
    pub(crate) sub: u64,
    pub(crate) est: usize,
    pub(crate) groups: usize,
}

impl SubState {
    /// Creates the root [`SubState`] at `depth = 0`, `reread = 0` for `partition`.
    pub(crate) const fn root(partition: u32, est: usize, groups: usize) -> Self {
        Self {
            partition,
            depth: 0,
            reread: 0,
            sub: 0,
            est,
            groups,
        }
    }

    /// Returns total consumed route bits (`pbits + 3 * depth`).
    pub(super) const fn used_bits(self, pbits: u8) -> u32 {
        (pbits as u32) + (self.depth as u32) * SUB_SPLIT_BITS
    }

    /// Returns total route bits that a child subdivision would consume.
    pub(crate) const fn next_used_bits(self, pbits: u8) -> u32 {
        (pbits as u32) + ((self.depth as u32) + 1) * SUB_SPLIT_BITS
    }

    /// Returns `true` when a filled table was sized below the estimate
    /// (`groups < est`), so the node rereads once at the same depth with
    /// `groups = est` before splitting, even when grant clamping yields the
    /// same capacity in Round 1 or Round 2. The reread sets `groups = est`,
    /// so it never retries again.
    pub(crate) const fn should_reread(self) -> bool {
        self.groups < self.est
    }

    /// Promotes `self` into its single same-depth reread (`reread = 1`,
    /// `groups = est`), counting the retry in [`TABLE_RETRIES`]. Call it only
    /// when the reread runs.
    pub(crate) fn into_reread(self) -> Self {
        TABLE_RETRIES.fetch_add(1, Ordering::Relaxed);
        Self {
            reread: 1,
            groups: self.est,
            ..self
        }
    }

    /// Derives child branch `branch` (`0..8`) using `child_groups = n / 8 + 1`
    /// and `child_est = max(est / 8 + 1, child_groups)`.
    pub(crate) const fn child(self, branch: u64, observed_n: usize) -> Self {
        let child_groups = observed_n / 8 + 1;
        let est_div = self.est / 8 + 1;
        let child_est = if est_div > child_groups {
            est_div
        } else {
            child_groups
        };
        Self {
            partition: self.partition,
            depth: self.depth + 1,
            reread: 0,
            sub: (self.sub << 3) | branch,
            est: child_est,
            groups: child_groups,
        }
    }
}

/// Computes `floor_pow2(x.max(1))`.
#[inline]
#[must_use]
pub(crate) const fn floor_pow2(x: usize) -> usize {
    if x <= 1 {
        1
    } else {
        1_usize << (usize::BITS - 1 - x.leading_zeros())
    }
}

/// Computes `full_at = cap - max(1, cap / 8)`.
#[inline]
#[must_use]
pub(crate) const fn fill_threshold(cap: usize) -> usize {
    let slack = cap / 8;
    cap - if slack == 0 { 1 } else { slack }
}

/// Computes root partition group estimate (`min(est, 1 MiB / rec)` below 11 bits).
#[inline]
#[must_use]
pub(crate) const fn table_groups(est: usize, pbits: u8, rec_bytes: usize) -> usize {
    if pbits >= 11 {
        est
    } else {
        let cap = (1_usize << 20) / if rec_bytes == 0 { 1 } else { rec_bytes };
        if est < cap { est } else { cap }
    }
}

/// Computes open-addressed table capacity clamped to `[2, fit]`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `fit < 2`.
pub(crate) fn table_cap_for(groups: usize, fit: usize) -> DataFusionResult<usize> {
    let cap = groups
        .saturating_mul(2)
        .checked_next_power_of_two()
        .unwrap_or(fit)
        .max(64)
        .min(fit);
    if cap < 2 {
        return Err(DataFusionError::ResourcesExhausted(
            "owner fold table capacity below 2".to_owned(),
        ));
    }
    Ok(cap)
}

/// Execution-local saturating counters allocated inline on [`super::OwnerExec`]
/// only when [`crate::diagnostics::work_diagnostics_enabled`] is `true`.
/// Emits one numeric `tracing::info!` summary at completion, error, or drop.
#[derive(Default)]
pub(super) struct OwnerWork {
    pub(super) root_visits: u64,
    rereads: u64,
    unchanged_cap_rereads: u64,
    child_visits: u64,
    pub(super) saturated_visits: u64,
    dense_domain_replays: u64,
    pub(super) input_words: u64,
    reread_words: u64,
    child_words: u64,
    pub(super) probe_ops: u64,
    maximum_depth: u64,
    /// Total 2-key 4-word compact `CountRep` blocks folded across visits.
    compact_kernel_2x4_blocks: u64,
    /// Total 2-key 4-word compact `CountRep` records folded across visits.
    compact_kernel_2x4_records: u64,
    emitted: bool,
}

impl OwnerWork {
    /// Records one partition visit using actual `input_words` and `probe_ops`.
    pub(super) fn record_visit(
        &mut self,
        state: SubState,
        cap: usize,
        fit: usize,
        input_words: usize,
        probe_ops: usize,
        filled: bool,
    ) {
        let words = u64::try_from(input_words).unwrap_or(u64::MAX);
        if state.reread > 0 {
            self.rereads = self.rereads.saturating_add(1);
            self.reread_words = self.reread_words.saturating_add(words);
        } else if state.depth == 0 {
            self.root_visits = self.root_visits.saturating_add(1);
        } else {
            self.child_visits = self.child_visits.saturating_add(1);
            self.child_words = self.child_words.saturating_add(words);
        }
        self.input_words = self.input_words.saturating_add(words);
        self.probe_ops = self
            .probe_ops
            .saturating_add(u64::try_from(probe_ops).unwrap_or(u64::MAX));
        self.maximum_depth = self.maximum_depth.max(u64::from(state.depth));
        if filled {
            self.saturated_visits = self.saturated_visits.saturating_add(1);
            if state.should_reread() && table_cap_for(state.est, fit).is_ok_and(|next| next == cap)
            {
                self.unchanged_cap_rereads = self.unchanged_cap_rereads.saturating_add(1);
            }
        }
    }

    /// Counts a dense invalid-domain replay separately from ordinary saturation.
    pub(super) fn record_dense_domain_replay(&mut self) {
        self.dense_domain_replays = self.dense_domain_replays.saturating_add(1);
    }

    /// Accumulates 2-key 4-word compact `CountRep` kernel dispatches for the
    /// single owner lifecycle summary.
    pub(super) fn record_compact_kernel_2x4(&mut self, blocks: u64, records: u64) {
        self.compact_kernel_2x4_blocks = self.compact_kernel_2x4_blocks.saturating_add(blocks);
        self.compact_kernel_2x4_records = self.compact_kernel_2x4_records.saturating_add(records);
    }

    /// Emits the single numeric diagnostic summary for this owner lifecycle.
    pub(super) fn emit(&mut self, outcome: &'static str, failure: Option<OwnerFailureKind>) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        let fail = match failure {
            None => "none",
            Some(OwnerFailureKind::ResultExhausted) => "result_exhausted",
            Some(OwnerFailureKind::TableSaturated) => "table_saturated",
            Some(OwnerFailureKind::DirectoryExhausted) => "directory_exhausted",
            Some(OwnerFailureKind::ReservationRefused) => "reservation_refused",
        };
        tracing::info!(
            target: "bifrost_execution::work_diag",
            event = "owner_work_summary",
            outcome,
            failure = fail,
            root_visits = self.root_visits,
            rereads = self.rereads,
            unchanged_cap_rereads = self.unchanged_cap_rereads,
            child_visits = self.child_visits,
            saturated_visits = self.saturated_visits,
            dense_domain_replays = self.dense_domain_replays,
            input_words = self.input_words,
            reread_words = self.reread_words,
            child_words = self.child_words,
            probe_ops = self.probe_ops,
            maximum_depth = self.maximum_depth,
            compact_kernel_2x4_blocks = self.compact_kernel_2x4_blocks,
            compact_kernel_2x4_records = self.compact_kernel_2x4_records,
        );
    }
}

impl Drop for OwnerWork {
    fn drop(&mut self) {
        if !self.emitted {
            self.emit("dropped", None);
        }
    }
}
