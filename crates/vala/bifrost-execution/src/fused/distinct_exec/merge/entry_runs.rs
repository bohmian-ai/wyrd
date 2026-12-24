//! Resident dictionary [`FingerprintRuns`] consumed by the plain global
//! `COUNT(DISTINCT)` owner beside ordinary [`BlockStore`] records.
//!
//! [`BlockStore`]: crate::engine::block_store::BlockStore

use std::iter::Peekable;
use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use crate::engine::owner::{PartitionInput, fill_threshold};
use crate::engine::topk::{CANCEL_POLL_INTERVAL, CancelFlag};
use crate::fused::memory::FusedReservation;
use crate::storage::dictionary::cache::{FINGERPRINT_RUN_BUCKET_BITS, FingerprintRuns};
use crate::storage::dictionary::key::{KeyHash, SUB_SPLIT_BITS};

use super::super::plan::DistinctEngineLayout;
use super::{PlainDistinctCtx, PlainSubState};

/// Identities between [`EntryRunSet::fold_into`]'s insert cursor and its
/// lookahead cursor: the table home of each is prefetched this far ahead.
const FOLD_RING: usize = 16;

/// Identities (256 bytes) past the lookahead cursor at which run input is
/// prefetched.
const INPUT_AHEAD: usize = 16;

/// Identities per 64-byte cache line.
const LINE_IDENTITIES: usize = 4;

/// Returns whether `layout` at `pbits` partition bits may take resident
/// fingerprint runs or direct identity appends: a [`pair_identity`] layout
/// at no more partition bits than the runs' buckets.
///
/// # Panics
///
/// Never panics.
#[must_use]
pub(crate) fn admits(layout: &DistinctEngineLayout, pbits: u8) -> bool {
    pair_identity(layout) && pbits <= FINGERPRINT_RUN_BUCKET_BITS
}

/// Returns whether `layout` is a `Single`/`Final` global single-argument
/// string `COUNT(DISTINCT)` with no riders whose pair is the 3-word
/// `[lo, hi, 1]` identity (both fingerprint words key and route it, an
/// implicit count is its only slot, no flags or validity word), so its owner
/// dedups `[lo, hi]` alone in a [`PairProbe`].
///
/// # Panics
///
/// Never panics.
#[must_use]
pub(crate) fn pair_identity(layout: &DistinctEngineLayout) -> bool {
    let rec = &layout.fold.record;
    let identity_arg = layout.fold.distinct.as_ref().is_some_and(|d| {
        d.tags == 1 && d.group_words == 0 && d.argument_words == 2 && d.flags_word.is_none()
    });
    identity_arg
        && layout.group_words == 0
        && layout.riders.is_empty()
        && layout.spec.distincts.len() == 1
        && layout.has_bytes_distinct
        && !layout.spec.output_mode.is_partial()
        && rec.words() == 3
        && rec.key_words == 2
        && rec.route_words == 2
        && rec.sentinel() == 2
        && rec.implicit_count
        && rec.slots.len() == 1
        && rec.validity.is_none()
}

/// Open-addressed `[lo, hi]` identity table of one plain distinct partition
/// probe, shared by its block records and its resident fingerprint runs.
///
/// `[0, 0]` marks an empty slot, so the zero identity is held in `saw_zero`
/// and counts once in `len`; it never fills the table.
pub(super) struct PairProbe<'t> {
    /// `cap` slots, `cap` a power of two.
    table: &'t mut [[u64; 2]],
    /// Whether the zero identity was seen.
    saw_zero: bool,
    /// `log2(cap)`.
    cap_bits: u32,
    /// `cap - 1`.
    mask: usize,
    /// Live identities at which a new non-zero identity no longer fits.
    full_at: usize,
    /// Route bits already consumed by the partition and its split path.
    used_bits: u32,
    /// Live identities, the zero identity included.
    len: usize,
    /// Identities inserted or found present.
    observed: usize,
    /// Identities visited, for cancellation polling.
    processed: usize,
}

impl<'t> PairProbe<'t> {
    /// Opens a probe over the empty (all-zero) `table` homing by the hash
    /// bits below `used_bits`.
    ///
    /// # Panics
    ///
    /// Panics if `table` is empty.
    fn new(table: &'t mut [[u64; 2]], used_bits: u32) -> Self {
        let cap = table.len();
        Self {
            table,
            saw_zero: false,
            cap_bits: cap.trailing_zeros(),
            mask: cap - 1,
            full_at: fill_threshold(cap),
            used_bits,
            len: 0,
            observed: 0,
            processed: 0,
        }
    }

    /// Prefetches the home slot of `hash`.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn prefetch_home(&self, hash: KeyHash) {
        prefetch_slice_element(self.table, hash.home(self.cap_bits, self.used_bits));
    }

    /// Inserts `id`, homed by `hash`, unless it is already live; returns
    /// `false`, leaving the table unchanged, when a new non-zero identity
    /// would pass the fill threshold.
    ///
    /// # Panics
    ///
    /// Never panics: `len` counts every occupied slot and stays below the
    /// fill threshold, which is below `cap`, so the probe meets an empty
    /// slot.
    fn insert(&mut self, id: [u64; 2], hash: KeyHash) -> bool {
        if id == [0, 0] {
            self.len += usize::from(!self.saw_zero);
            self.saw_zero = true;
            self.observed += 1;
            return true;
        }
        let mut slot = hash.home(self.cap_bits, self.used_bits);
        loop {
            let held = self.table[slot];
            if held == [0, 0] {
                if self.len >= self.full_at {
                    return false;
                }
                self.table[slot] = id;
                self.len += 1;
                break;
            }
            if held == id {
                break;
            }
            slot = (slot + 1) & self.mask;
        }
        self.observed += 1;
        true
    }
}

/// Probes `ctx.input`'s `[lo, hi, 1]` records and then `ctx.runs` for `sub`
/// into `table[..cap * 2]` as `[lo, hi]` slots, returning
/// `(filled, table_len, observed_n)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, a failed partition visit, or
/// an incompatible run geometry.
///
/// # Panics
///
/// Panics if `table` holds fewer than `cap * 2` words or `cap` is zero.
pub(super) fn probe_pair_partition<P: PartitionInput>(
    table: &mut [u64],
    table_dirty: &mut bool,
    ctx: &PlainDistinctCtx<'_, P>,
    sub: PlainSubState,
    cap: usize,
) -> DataFusionResult<(bool, usize, usize)> {
    let words = &mut table[..cap * 2];
    if *table_dirty {
        words.fill(0);
    }
    *table_dirty = true;
    let (bits, depth) = (u32::from(ctx.pbits), u32::from(sub.depth));
    let mut probe = PairProbe::new(words.as_chunks_mut().0, bits + depth * SUB_SPLIT_BITS);
    let mut filled = false;
    ctx.input.visit_partition(sub.partition, &mut |block| {
        for &[lo, hi, _] in block.as_chunks::<3>().0 {
            if probe.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                ctx.cancel.check_hot(probe.processed)?;
            }
            probe.processed += 1;
            let hash = KeyHash::of(&[lo, hi]);
            if depth > 0 && hash.sub(bits, depth) != sub.sub {
                continue;
            }
            if !probe.insert([lo, hi], hash) {
                filled = true;
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if !filled {
        filled = !ctx.runs.fold_into(&mut probe, sub, ctx.pbits, ctx.cancel)?;
    }
    Ok((filled, probe.len, probe.observed))
}

/// Lookahead cursor of [`EntryRunSet::fold_into`] over one partition's run
/// spans: yields each identity [`FOLD_RING`] places ahead of the insert
/// cursor, prefetching the input [`INPUT_AHEAD`] identities past it and, on
/// entering a span, the next span's first two cache lines.
struct Lead<'a, I: Iterator<Item = &'a [[u64; 2]]>> {
    /// Spans not yet entered.
    spans: Peekable<I>,
    /// Rest of the entered span.
    span: &'a [[u64; 2]],
}

impl<'a, I: Iterator<Item = &'a [[u64; 2]]>> Iterator for Lead<'a, I> {
    type Item = [u64; 2];

    /// Returns the next identity across spans, skipping empty spans, with
    /// its input and the next span's head prefetched.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn next(&mut self) -> Option<[u64; 2]> {
        while self.span.is_empty() {
            self.span = self.spans.next()?;
            if let Some(next) = self.spans.peek() {
                prefetch_slice_element(next, 0);
                prefetch_slice_element(next, LINE_IDENTITIES);
            }
        }
        let (&id, rest) = self.span.split_first()?;
        prefetch_slice_element(self.span, INPUT_AHEAD);
        self.span = rest;
        Some(id)
    }
}

/// Pinned [`FingerprintRuns`] of one worker or of every worker, read by the
/// plain owner phase as one more input of each partition.
///
/// A worker's set may hold a run more than once between compactions;
/// [`Self::absorb`] leaves the owner's set sorted by allocation address with
/// each run once. The pin vector's capacity is charged to the query pool
/// before it grows, and a full vector is compacted before growing, so
/// repeated publication of the same runs never grows memory.
pub(crate) struct EntryRunSet {
    /// Pinned runs; sorted and distinct after [`Self::absorb`].
    runs: Vec<Arc<FingerprintRuns>>,
    /// Query charge for `runs`' capacity.
    reservation: FusedReservation,
    /// Pins every compaction has visited, read by work-budget tests.
    #[cfg(test)]
    compacted: usize,
}

impl EntryRunSet {
    /// Logical bytes of one identity as the owner folds it: the 3-word
    /// `[lo, hi, 1]` record, whose implicit count the runs never store.
    #[cfg(test)]
    const LOGICAL_RECORD_BYTES: usize = 3 * std::mem::size_of::<u64>();

    /// Creates an empty set charging its pins to `pool` as `name`.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            runs: Vec::new(),
            reservation: FusedReservation::new(name, pool),
            #[cfg(test)]
            compacted: 0,
        }
    }

    /// Pins `run` unless it is the last run pinned, charging any pin-vector
    /// growth before it happens.
    ///
    /// A full vector is first compacted to its distinct runs and grows only
    /// while they fill at least half of it, so every compaction is followed
    /// by at least half a vector of pins: pinning is amortized
    /// `O(log n)` and capacity stays within four times the distinct runs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the query pool
    /// refuses the growth; the set holds the same runs.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub(crate) fn pin(&mut self, run: Arc<FingerprintRuns>) -> DataFusionResult<()> {
        if self.runs.last().is_some_and(|held| Arc::ptr_eq(held, &run)) {
            return Ok(());
        }
        if self.runs.len() == self.runs.capacity() {
            self.compact();
            if 2 * self.runs.len() >= self.runs.capacity() {
                let extra = self.runs.len().max(1);
                self.reservation.reserve_list(&mut self.runs, extra)?;
            }
        }
        self.runs.push(run);
        Ok(())
    }

    /// Sorts the pins by allocation address and drops repeated runs.
    fn compact(&mut self) {
        #[cfg(test)]
        {
            self.compacted += self.runs.len();
        }
        self.runs
            .sort_unstable_by_key(|run| Arc::as_ptr(run).addr());
        self.runs.dedup_by(|a, b| Arc::ptr_eq(a, b));
    }

    /// Pins every run of `other`, then releases `other`'s charge, leaving
    /// this set sorted and distinct.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the query pool
    /// refuses a pin; both sets' pins and charges drop with their owners.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub(crate) fn absorb(&mut self, other: Self) -> DataFusionResult<()> {
        other.runs.into_iter().try_for_each(|run| self.pin(run))?;
        self.compact();
        Ok(())
    }

    /// Returns the address of every distinct pinned run, ascending.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[cfg(test)]
    pub(crate) fn addrs(&self) -> Vec<usize> {
        let mut addrs: Vec<usize> = self.runs.iter().map(|r| Arc::as_ptr(r).addr()).collect();
        addrs.sort_unstable();
        addrs.dedup();
        addrs
    }

    /// Returns whether no run was pinned.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Returns the identities across every run.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[must_use]
    pub(crate) fn records(&self) -> usize {
        self.runs.iter().map(|run| run.len()).sum()
    }

    /// Returns the logical bytes the owner plans for the runs' identities:
    /// [`Self::LOGICAL_RECORD_BYTES`] each, independent of the 16 bytes a
    /// run physically stores per identity.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn logical_bytes(&self) -> usize {
        self.records().saturating_mul(Self::LOGICAL_RECORD_BYTES)
    }

    /// Returns the identities of owner partition `part` of `2^pbits`,
    /// polling `cancel` before each run.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires, and
    /// [`DataFusionError::Internal`] when `pbits` exceeds the runs' bucket
    /// bits or `part` is out of range.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub(super) fn partition_records(
        &self,
        part: u32,
        pbits: u8,
        cancel: &CancelFlag,
    ) -> DataFusionResult<usize> {
        self.runs
            .iter()
            .enumerate()
            .try_fold(0_usize, |sum, (idx, run)| {
                cancel.check_hot(idx)?;
                Ok(sum + Self::slice(run, part, pbits)?.len())
            })
    }

    /// Folds every run's identities of `sub` into `probe`, filtering by
    /// `sub`'s split path below `pbits`, and returns `false` as soon as
    /// `probe` fills. `cancel` is polled before each run, so runs with empty
    /// spans still observe cancellation.
    ///
    /// One [`FOLD_RING`]-deep ring of hashes spans every run's span of the
    /// partition, so the table home of each identity is prefetched that many
    /// identities ahead across span boundaries, the input ahead of the ring
    /// and each next span's head on entry ([`Lead`]).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires, and
    /// [`DataFusionError::Internal`] on an incompatible partition geometry.
    ///
    /// # Panics
    ///
    /// Never panics.
    pub(super) fn fold_into(
        &self,
        probe: &mut PairProbe<'_>,
        sub: PlainSubState,
        pbits: u8,
        cancel: &CancelFlag,
    ) -> DataFusionResult<bool> {
        let (bits, depth) = (u32::from(pbits), u32::from(sub.depth));
        let spans = self
            .runs
            .iter()
            .filter_map(|run| run.partition(sub.partition, pbits));
        let mut lead = Lead {
            spans: spans.peekable(),
            span: &[],
        };
        let mut ring = [KeyHash::of(&[0, 0]); FOLD_RING];
        for home in &mut ring {
            let Some(id) = lead.next() else { break };
            *home = KeyHash::of(&id);
            probe.prefetch_home(*home);
        }
        let mut k = 0_usize;
        for run in &self.runs {
            cancel.check_hot(probe.processed)?;
            for &id in Self::slice(run, sub.partition, pbits)? {
                if probe.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    cancel.check_hot(probe.processed)?;
                }
                probe.processed += 1;
                let hash = ring[k % FOLD_RING];
                if let Some(ahead) = lead.next() {
                    ring[k % FOLD_RING] = KeyHash::of(&ahead);
                    probe.prefetch_home(ring[k % FOLD_RING]);
                }
                k += 1;
                if depth > 0 && hash.sub(bits, depth) != sub.sub {
                    continue;
                }
                if !probe.insert(id, hash) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Returns `run`'s identities of owner partition `part` of `2^pbits`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when `pbits` exceeds the runs'
    /// bucket bits or `part` is out of range.
    ///
    /// # Panics
    ///
    /// Never panics.
    fn slice(run: &FingerprintRuns, part: u32, pbits: u8) -> DataFusionResult<&[[u64; 2]]> {
        run.partition(part, pbits).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "fingerprint runs cannot serve partition {part} of 2^{pbits}"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The zero identity counts once outside the table, colliding identities
    /// probe past one another, a full table refuses only new non-zero
    /// identities, and a refusal leaves the table unchanged.
    ///
    /// # Panics
    ///
    /// Panics if an assertion does not hold.
    #[test]
    fn pair_probe_holds_zero_apart_and_refuses_past_full() {
        let mut table = [[0_u64; 2]; 8];
        let mut probe = PairProbe::new(&mut table, 0);
        let zero = KeyHash::of(&[0, 0]);
        assert!(probe.insert([0, 0], zero) && probe.insert([0, 0], zero));
        assert_eq!((probe.len, probe.observed), (1, 2));
        let home = KeyHash::of(&[5, 5]);
        for lo in 1..=6 {
            assert!(probe.insert([lo, 9], home), "collision {lo}");
        }
        assert!(probe.insert([3, 9], home), "colliding identity found");
        assert_eq!(probe.len, fill_threshold(8));
        assert!(!probe.insert([7, 9], home), "new identity past full");
        assert!(probe.insert([0, 0], zero), "zero never fills");
        assert!(probe.insert([2, 9], home), "live identity found when full");
        assert_eq!((probe.len, probe.observed), (7, 11));
        assert_eq!(table.iter().filter(|&&s| s != [0, 0]).count(), 6);
    }

    /// Pinning three runs in rotation, so the last-pin check never skips
    /// one, compacts at most about two pins of work per pin, keeps the pin
    /// vector within four times the distinct runs, and absorbs to the
    /// three distinct runs.
    ///
    /// # Errors
    ///
    /// Propagates a refused runs build or pin.
    #[test]
    fn duplicate_heavy_pins_stay_within_work_and_capacity_budget() -> DataFusionResult<()> {
        use crate::storage::dictionary::cache::runs_harness::build_runs;

        let resources = crate::resources::OracleResources::for_test().metadata();
        let live = tokio_util::sync::CancellationToken::new();
        let runs = (1..=3_u64)
            .map(|i| {
                build_runs(&[[i, !i]], None, &live, |b| {
                    resources.try_reserve_metadata(b).ok()
                })?
                .map(Arc::new)
                .ok_or_else(|| DataFusionError::Internal("runs refused".to_owned()))
            })
            .collect::<DataFusionResult<Vec<_>>>()?;
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
        );
        let mut pins = EntryRunSet::new("pins", &pool);
        let count = 30_000;
        for i in 0..count {
            pins.pin(Arc::clone(&runs[i % runs.len()]))?;
        }
        assert!(
            pins.compacted <= 2 * count + 64,
            "compaction work {}",
            pins.compacted
        );
        assert!(
            pins.runs.capacity() <= 4 * runs.len(),
            "capacity {}",
            pins.runs.capacity()
        );
        let mut owner = EntryRunSet::new("owner", &pool);
        owner.absorb(pins)?;
        assert_eq!((owner.addrs().len(), owner.records()), (3, 3));
        drop(owner);
        assert_eq!(pool.reserved(), 0);
        Ok(())
    }
}
