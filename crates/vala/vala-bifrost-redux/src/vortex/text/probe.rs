//! Operation-local observations recorded at the real work and reservation sites.
//!
//! A [`super::TextWork`] with diagnostics enabled owns one [`Observations`];
//! nothing is shared between operations. With diagnostics disabled no site
//! touches it, so the disabled path performs no diagnostic update. Every
//! update goes through [`note_update`], the single diagnostic primitive, which
//! a test can count independently of the observations themselves.

use super::work::WorkUnit;

/// Samples recorded since the last reset of one operation's probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observations {
    /// Buffer capacity changes observed after they happened.
    pub growths: usize,
    /// Capacity changes not covered by the buffer's live charge.
    pub unadmitted_growths: usize,
    /// Capacity changes observed after a refused reservation.
    pub refused_growths: usize,
    /// Successful reservation growths.
    pub admissions: usize,
    /// Refused reservation growths, including output refusals.
    pub refusals: usize,
    /// Refused output reservations.
    pub output_refusals: usize,
    /// Highest held bytes after an admission, starting at the held bytes at
    /// reset.
    pub peak_bytes: usize,
    /// Input bytes consumed by analysis, including any re-read context.
    pub analyzed_bytes: usize,
    /// Tokens produced by analysis across analyzed values.
    pub analyzed_tokens: usize,
    /// Field values analyzed.
    pub analyzed_rows: usize,
    /// Field values read from the Arrow column.
    pub body_decodes: usize,
    /// Dictionary lookups and range resolutions.
    pub dictionary_lookups: usize,
    /// Posting entries decoded.
    pub postings_read: usize,
    /// Stored positions read and validated.
    pub positions_read: usize,
    /// Stored posting term frequencies read from the frequencies range.
    pub frequency_reads: usize,
    /// Stored document token lengths read from the lengths range.
    pub length_reads: usize,
    /// Detached index ranges opened or read during evaluation.
    pub range_reads: usize,
    /// History `RegionDir` pages verified.
    pub history_dir_pages: usize,
    /// History `NodeIntervals` pages verified.
    pub history_node_pages: usize,
    /// History `OrderedEndpoints` pages verified.
    pub history_endpoint_pages: usize,
    /// History `SlotOccSpans` pages verified.
    pub history_slot_pages: usize,
    /// History `SlotOccurrences` pages verified.
    pub history_occ_pages: usize,
    /// History `RoleDir` and `RoleBytes` page reads verified.
    pub history_role_pages: usize,
    /// History `Canonical` occurrence pages verified.
    pub history_canonical_pages: usize,
    /// Per-region `ReopenedTextIndex` opens performed during history search.
    pub history_text_index_opens: usize,
    /// Matching history slot occurrence expansions performed.
    pub history_slot_expansions: usize,
    /// Eligible history occurrences expanded before reduction.
    pub history_occurrences_expanded: usize,
    /// Lazy single-part or canonical excerpt reads performed for winners.
    pub history_excerpt_reads: usize,
    /// Matching rows scored.
    pub scored_candidates: usize,
    /// Dictionary terms selected by pattern expansion.
    pub expansion_terms: usize,
    /// Expansion buffers flushed.
    pub expansion_batches: usize,
    /// Largest expansion buffer flushed.
    pub max_buffered_terms: usize,
    /// Cancellation and deadline checks.
    pub polls: usize,
    /// Work chunks recorded by the meter.
    pub chunks: usize,
    /// Cross-thread synchronizations: one cancellation-token read per check.
    pub synchronizations: usize,
    /// Units completed, per dimension.
    completed: [usize; 4],
    /// Closed per-dimension intervals between checks; recorded only after a
    /// test arms an interruption, so enabled diagnostics never grow a buffer.
    #[cfg(test)]
    intervals: Option<[Vec<usize>; 4]>,
    /// Units since the latest check, per dimension.
    #[cfg(test)]
    open: [usize; 4],
    /// Units completed in each dimension when its interruption fired.
    #[cfg(test)]
    injected: [Option<usize>; 4],
}

impl Observations {
    /// Starts an empty sample whose peak begins at the bytes already held.
    pub(super) fn starting_at(held: usize) -> Self {
        Self {
            peak_bytes: held,
            ..Self::default()
        }
    }

    /// Returns the units of `unit` completed when its armed interruption
    /// fired, or `None` when none fired.
    #[cfg(test)]
    #[must_use]
    pub fn injected_after(&self, unit: WorkUnit) -> Option<usize> {
        self.injected[unit.index()]
    }

    /// Returns the units of `unit` between consecutive checks recorded since
    /// an interruption was armed, ending with the interval still open at exit.
    #[cfg(test)]
    #[must_use]
    pub fn intervals_including_exit(&self, unit: WorkUnit) -> Vec<usize> {
        let slot = unit.index();
        let mut intervals = self
            .intervals
            .as_ref()
            .map_or_else(Vec::new, |history| history[slot].clone());
        intervals.push(self.open[slot]);
        intervals
    }

    /// Returns the units of `unit` completed since reset.
    #[must_use]
    pub fn completed_units(&self, unit: WorkUnit) -> usize {
        self.completed[unit.index()]
    }

    /// Adds `amount` to one counter through the diagnostic primitive.
    pub(super) fn add(counter: &mut usize, amount: usize) {
        note_update();
        *counter = counter.saturating_add(amount);
    }

    /// Records an admitted reservation and the held total after it.
    pub(super) fn admitted(&mut self, held: usize) {
        Self::add(&mut self.admissions, 1);
        note_update();
        self.peak_bytes = self.peak_bytes.max(held);
    }

    /// Records a refused reservation.
    pub(super) fn refused(&mut self, output: bool) {
        Self::add(&mut self.refusals, 1);
        if output {
            Self::add(&mut self.output_refusals, 1);
        }
    }

    /// Matches an observed capacity change to the charge covering it.
    pub(super) fn capacity_changed(&mut self, before: usize, after: usize, covered: usize) {
        if after == before {
            return;
        }
        Self::add(&mut self.growths, 1);
        if after > covered {
            Self::add(&mut self.unadmitted_growths, 1);
        }
    }

    /// Records any capacity change that followed a refused reservation.
    pub(super) fn refused_capacity(&mut self, before: usize, after: usize) {
        if after != before {
            Self::add(&mut self.refused_growths, 1);
        }
    }

    /// Records one metered chunk of `units` in `unit`.
    pub(super) fn worked(&mut self, unit: WorkUnit, units: usize) {
        let slot = unit.index();
        Self::add(&mut self.chunks, 1);
        Self::add(&mut self.completed[slot], units);
        #[cfg(test)]
        Self::add(&mut self.open[slot], units);
    }

    /// Records one check; in tests that armed an interruption, also closes
    /// every dimension's open interval.
    pub(super) fn polled(&mut self) {
        Self::add(&mut self.polls, 1);
        Self::add(&mut self.synchronizations, 1);
        #[cfg(test)]
        for unit in WorkUnit::ALL {
            let slot = unit.index();
            let closed = std::mem::take(&mut self.open[slot]);
            if let Some(history) = self.intervals.as_mut() {
                note_update();
                history[slot].push(closed);
            }
        }
    }

    /// Starts recording interval history.
    #[cfg(test)]
    pub(super) fn record_intervals(&mut self) {
        self.intervals.get_or_insert_with(Default::default);
    }

    /// Records the units of `unit` completed when its interruption fired.
    #[cfg(test)]
    pub(super) fn injected(&mut self, unit: WorkUnit) {
        let slot = unit.index();
        note_update();
        self.injected[slot] = Some(self.completed[slot]);
    }
}

/// Diagnostic primitive operations counted on the current thread.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DiagnosticOperations {
    /// Diagnostic counter updates.
    pub(crate) updates: usize,
    /// Diagnostic lock acquisitions.
    pub(crate) locks: usize,
    /// Diagnostic clock reads.
    pub(crate) clock_reads: usize,
}

#[cfg(test)]
thread_local! {
    /// Active count of diagnostic primitives on this thread, if observing.
    static DIAGNOSTIC_OPERATIONS: std::cell::Cell<Option<DiagnosticOperations>> =
        const { std::cell::Cell::new(None) };
}

/// Counts one primitive on this thread while an observation scope is active.
#[cfg(test)]
fn note(apply: impl FnOnce(&mut DiagnosticOperations)) {
    DIAGNOSTIC_OPERATIONS.with(|cell| {
        if let Some(mut operations) = cell.get() {
            apply(&mut operations);
            cell.set(Some(operations));
        }
    });
}

/// Marks one diagnostic counter update; free outside tests.
#[inline]
fn note_update() {
    #[cfg(test)]
    note(|operations| operations.updates += 1);
}

/// Acquires a lock through the counted diagnostic primitive.
///
/// Diagnostics take no locks today; this primitive is how one would, and it
/// exists so the probe's control can show that it would be seen.
#[cfg(test)]
fn diagnostic_lock<T>(mutex: &std::sync::Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    note(|operations| operations.locks += 1);
    mutex.lock().ok()
}

/// Reads the clock through the counted diagnostic primitive.
///
/// Diagnostics read no clock today; deadline checks are work control, not
/// diagnostics, and do not use this primitive.
#[cfg(test)]
fn diagnostic_clock() -> std::time::Instant {
    note(|operations| operations.clock_reads += 1);
    std::time::Instant::now()
}

/// Counts the diagnostic primitives `operation` performs on this thread.
///
/// Allocation-free: the count lives in a constant-initialized thread local.
#[cfg(test)]
pub(crate) fn observe_diagnostic_operations_for_test(
    operation: impl FnOnce(),
) -> DiagnosticOperations {
    let previous =
        DIAGNOSTIC_OPERATIONS.with(|cell| cell.replace(Some(DiagnosticOperations::default())));
    operation();
    DIAGNOSTIC_OPERATIONS
        .with(|cell| cell.replace(previous))
        .unwrap_or_default()
}

/// Performs each diagnostic primitive once as the probe's positive control.
#[cfg(test)]
pub(crate) fn exercise_diagnostic_operations_for_test() {
    let mut counter = 0;
    Observations::add(&mut counter, 1);
    let mutex = std::sync::Mutex::new(counter);
    drop(diagnostic_lock(&mutex));
    std::hint::black_box(diagnostic_clock());
}
