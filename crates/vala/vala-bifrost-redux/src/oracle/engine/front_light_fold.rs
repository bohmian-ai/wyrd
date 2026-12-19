//! Single-key code-domain folding for [`FrontLight`]: the per-window row
//! visit that counts a single key's codes ([`count_single_rows`]), the
//! staged compact counted flush target ([`CompactCountTarget`]), and
//! cross-worker folding, where a finished single-key part parks its counts
//! ([`FrontLight::park`]) so a peer bound to the same immutable dictionary
//! folds them by code ([`FrontLight::absorb`]) and each touched code reaches
//! `T1` once instead of once per worker.

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;

use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::TileValidity;

use super::{
    BlockSink, BoundPart, CANCEL_POLL_INTERVAL, CodeRepresentative, CodeWindow, CompactCountWriter,
    FrontLight, MAX_LIGHT_KEYS, RetainedKeyDict, SingleCodeIdentity, SingleCountTarget,
    SingleCounts, T1, check_cancel_opt, flush_single_key, poll_cancel_at, walk_single_counts,
};
use crate::resources::memory::TrackedReservation;

/// Visits every row of `window`'s single key with its selection and row
/// validity dispatched once per window, not per row: each row-valid row
/// calls `count(row, code)` once `code` is checked below `dict_len`, and each
/// row-level `NULL` is tallied. Dictionary-entry validity is left to the
/// flush, which folds a null entry's count into the `NULL` group once per
/// code. Returns `(counted, nulls)` rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or a code at or
/// past `dict_len`.
///
/// # Panics
///
/// Panics if a selected row or `window.bounds` lies outside the key's codes
/// or row mask.
pub(super) fn count_single_rows<C: Copy + Into<u32>>(
    window: &CodeWindow<'_, C>,
    dict_len: usize,
    cancel: Option<&CancellationToken>,
    mut count: impl FnMut(usize, u32),
) -> DataFusionResult<(u64, u64)> {
    let kw = &window.keys[0];
    let checked = |c: C| {
        let code: u32 = c.into();
        if code as usize >= dict_len {
            return Err(DataFusionError::Execution(format!(
                "dictionary code {code} exceeds dict_len {dict_len}"
            )));
        }
        Ok(code)
    };
    let rows = window.selection.map_or(window.bounds.len(), <[u32]>::len) as u64;
    let mut nulls = 0_u64;
    let codes = &kw.codes[window.bounds.clone()];
    match (window.selection, kw.validity) {
        (_, TileValidity::AllNull) => nulls = rows,
        (Some(sel), TileValidity::AllValid) => {
            for (idx, &raw) in sel.iter().enumerate() {
                poll_cancel_at(idx, cancel)?;
                count(raw as usize, checked(kw.codes[raw as usize])?);
            }
        }
        (Some(sel), TileValidity::Mask(mask)) => {
            for (idx, &raw) in sel.iter().enumerate() {
                poll_cancel_at(idx, cancel)?;
                let row = raw as usize;
                if mask[row] {
                    count(row, checked(kw.codes[row])?);
                } else {
                    nulls += 1;
                }
            }
        }
        (None, TileValidity::AllValid) => {
            for (idx, (row, &c)) in window.bounds.clone().zip(codes).enumerate() {
                poll_cancel_at(idx, cancel)?;
                count(row, checked(c)?);
            }
        }
        (None, TileValidity::Mask(mask)) => {
            let rows = window
                .bounds
                .clone()
                .zip(codes.iter().zip(&mask[window.bounds.clone()]));
            for (idx, (row, (&c, &valid))) in rows.enumerate() {
                poll_cancel_at(idx, cancel)?;
                if valid {
                    count(row, checked(c)?);
                } else {
                    nulls += 1;
                }
            }
        }
    }
    Ok((rows - nulls, nulls))
}

/// Occupied-code records a [`CompactCountTarget`] stages per
/// [`CompactCountWriter::push_all`].
const COMPACT_STAGE: usize = 64;

/// Compact counted single-key flush target: stages each valid code as
/// `[fp_lo, fp_hi, count, rep]` and writes every [`COMPACT_STAGE`] staged
/// records through one [`CompactCountWriter::push_all`], which dispatches
/// the held or bypass route once per run and, while `T1` probes, prefetches
/// each chunk's homes before probing them. Null codes fold into
/// `null_count`. Callers [`Self::flush`] after the walk; staged records are
/// not yet in `T1`.
pub(super) struct CompactCountTarget<'w, 'a, 'i, S> {
    /// Held-to-bypass record writer.
    writer: CompactCountWriter<'w, 'a>,
    /// Code identity resolver of the flushed part.
    identity: &'i SingleCodeIdentity<'i>,
    /// Sink receiving flushed `T1` blocks.
    sink: &'i mut S,
    /// Token polled by held pushes and bypass pool flushes.
    cancel: Option<&'i CancellationToken>,
    /// Part whose codes form each record's representative.
    part_id: u32,
    /// Rows of null codes, emitted as one `NULL` group after the walk.
    pub(super) null_count: u64,
    /// Staged records; `staged[..len]` are not yet written.
    staged: [[u64; 4]; COMPACT_STAGE],
    /// Staged record count.
    len: usize,
}

impl<'w, 'a, 'i, S: BlockSink> CompactCountTarget<'w, 'a, 'i, S> {
    /// Opens an empty target over `writer` for `(part_id, null_count)`.
    pub(super) const fn new(
        writer: CompactCountWriter<'w, 'a>,
        identity: &'i SingleCodeIdentity<'i>,
        sink: &'i mut S,
        cancel: Option<&'i CancellationToken>,
        (part_id, null_count): (u32, u64),
    ) -> Self {
        Self {
            writer,
            identity,
            sink,
            cancel,
            part_id,
            null_count,
            staged: [[0; 4]; COMPACT_STAGE],
            len: 0,
        }
    }

    /// Writes every staged record in staging order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`CompactCountWriter::push_all`] does;
    /// the refused record and every later one stay staged, in order, so a
    /// retried flush delivers each record exactly once.
    pub(super) fn flush(&mut self) -> DataFusionResult<()> {
        let mut done = 0;
        let staged = &self.staged[..self.len];
        let res = self
            .writer
            .push_all(staged, &mut done, self.sink, self.cancel);
        self.staged.copy_within(done..self.len, 0);
        self.len -= done;
        res
    }
}

impl<S: BlockSink> SingleCountTarget for CompactCountTarget<'_, '_, '_, S> {
    /// Nothing to prefetch per code: [`CompactCountWriter::push_all`]
    /// prefetches the homes of each staged chunk, occupied codes only.
    #[inline]
    fn ahead(&self, _code: usize) {}

    /// Stages `code`'s record, first flushing a full stage, or folds `count`
    /// into `null_count` for a null dictionary entry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on a missing fingerprint or as
    /// [`Self::flush`] does; a refused record is not staged.
    #[inline]
    fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()> {
        let Some(fp) = self.identity.resolve(code)? else {
            self.null_count += count;
            return Ok(());
        };
        if self.len == COMPACT_STAGE {
            self.flush()?;
        }
        let rep = CodeRepresentative::new(self.part_id, code).word();
        self.staged[self.len] = [fp[0], fp[1], count, rep];
        self.len += 1;
        Ok(())
    }
}

/// Code-domain counts of one single-key part moved off a [`FrontLight`] by
/// [`FrontLight::park`], so a peer over the same immutable dictionary folds
/// them by code ([`FrontLight::absorb`]) and each touched code reaches `T1`
/// once instead of once per worker.
pub(crate) struct ParkedCodes {
    /// Dictionary whose codes key `counts`.
    key: RetainedKeyDict,
    /// Part retaining that dictionary, the representative of emitted codes.
    part_id: u32,
    /// Row-level `NULL`s counted beside the codes.
    null_count: u64,
    /// Rows counted in `counts`, at most `u32::MAX`.
    rows: u64,
    /// `[code, count]` per counted code, dictionary-`NULL` entries included.
    counts: Vec<[u32; 2]>,
    /// Pool charge for the exact capacity of `counts`.
    _res: TrackedReservation,
}

impl ParkedCodes {
    /// Returns the representative part these counts emit on.
    #[must_use]
    pub(crate) const fn part_id(&self) -> u32 {
        self.part_id
    }

    /// Returns the counted rows and the `[code, count]` pairs.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn counts(&self) -> (u64, &[[u32; 2]]) {
        (self.rows, &self.counts)
    }
}

impl FrontLight<'_> {
    /// Returns the bound part's id, which a scan worker maps to the
    /// dictionary it parks or absorbs for.
    #[must_use]
    pub(crate) fn bound_part_id(&self) -> Option<u32> {
        self.bound.as_ref().map(|b| b.part_id)
    }

    /// Moves the bound single-key part's counts into [`ParkedCodes`] charged
    /// on `pool`, zeroing its counters as a flush does. Returns `None`,
    /// leaving any part bound, when no single-key part is bound or `pool`
    /// refuses the counts.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or a non-refusal
    /// reservation error.
    pub(crate) fn park(
        &mut self,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<ParkedCodes>> {
        let Some(mut bound) = self.bound.take_if(|b| b.nkeys == 1) else {
            return Ok(None);
        };
        let mut res = TrackedReservation::new("FrontLight[parked]", pool);
        let mut counts = Vec::new();
        let most =
            usize::try_from(bound.counted_rows).map_or(bound.product, |r| r.min(bound.product));
        match res.reserve_list(&mut counts, most) {
            Ok(()) => {}
            Err(DataFusionError::ResourcesExhausted(_)) => {
                self.bound = Some(bound);
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let key = bound.keys[0].take().ok_or_else(|| {
            DataFusionError::Internal("single-key part without a bound key".to_owned())
        })?;
        let mut source = SingleCounts::Bound(self.storage.words(), &bound);
        walk_single_counts(
            &mut source,
            &self.plan,
            &SingleCodeIdentity::new(&key),
            &mut counts,
        )?;
        counts.shrink_to_fit();
        res.sync_exact(counts.capacity().saturating_mul(size_of::<[u32; 2]>()))?;
        Ok(Some(ParkedCodes {
            key,
            part_id: bound.part_id,
            null_count: bound.null_count,
            rows: bound.counted_rows,
            counts,
            _res: res,
        }))
    }

    /// Folds `parked` into the bound single-key part by code, so each code
    /// emits once on that part's representative. The caller vouches that
    /// both count the same immutable dictionary; `dict_id` and `dict_len`
    /// are rechecked. When they differ, nothing is bound, or the combined
    /// rows would overflow a `u32` counter, `parked` emits on its own part
    /// instead, as [`Self::emit_parked`] does.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, a missing fingerprint, or
    /// `producer` push failure.
    pub(crate) fn absorb(
        &mut self,
        parked: ParkedCodes,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let cancel = self.plan.cancel.as_ref();
        check_cancel_opt(cancel)?;
        let Some(bound) = self.bound.as_mut().filter(|b| {
            b.keys[0].as_ref().is_some_and(|k| {
                b.nkeys == 1 && k.dict_id == parked.key.dict_id && k.dict_len == parked.key.dict_len
            }) && u32::try_from(b.counted_rows.saturating_add(parked.rows)).is_ok()
        }) else {
            return self.emit_parked(parked, producer, sink);
        };
        let pairs = (parked.counts.as_slice(), parked.null_count, parked.rows);
        add_parked_counts(self.storage.words(), bound, pairs, cancel)
    }

    /// Rebinds `parked`, which [`Self::park`] moved off this `FrontLight`, as
    /// its bound one-way single-key part on the same representative, so a
    /// peer's part over that dictionary can still fold in by code
    /// ([`Self::absorb`]) before anything emits.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when a part is still bound or
    /// storage cannot hold the dictionary's one-way counters and code list
    /// (so `parked` came from elsewhere), and [`DataFusionError`] on
    /// cancellation.
    pub(crate) fn unpark(&mut self, parked: ParkedCodes) -> DataFusionResult<()> {
        let product = parked.key.dict_len;
        let cnt_words = product.div_ceil(2);
        if self.bound.is_some() || cnt_words.saturating_mul(2) > self.storage.len() {
            return Err(DataFusionError::Internal(
                "unpark needs the unbound FrontLight that parked the part".to_owned(),
            ));
        }
        if cnt_words > self.clean_cnt_words {
            self.storage.words()[self.clean_cnt_words..cnt_words].fill(0);
        }
        // The one-way code list begins at `cnt_words` and dirties words past it.
        self.clean_cnt_words = cnt_words;
        let ParkedCodes {
            key,
            part_id,
            null_count,
            rows,
            counts,
            ..
        } = parked;
        let mut keys: [Option<RetainedKeyDict>; MAX_LIGHT_KEYS] = Default::default();
        keys[0] = Some(key);
        let bound = self.bound.insert(BoundPart {
            part_id,
            nkeys: 1,
            product,
            cnt_words,
            four_way: false,
            touched_len: 0,
            null_count: 0,
            counted_rows: 0,
            keys,
        });
        let cancel = self.plan.cancel.as_ref();
        add_parked_counts(
            self.storage.words(),
            bound,
            (&counts, null_count, rows),
            cancel,
        )
    }

    /// Emits `parked` into `producer` on its own part, one record per code.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, unexpected `NULL`, a
    /// missing fingerprint, or `producer` push failure.
    pub(crate) fn emit_parked(
        &self,
        parked: ParkedCodes,
        producer: &mut T1<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = (&parked.key, parked.part_id, parked.null_count);
        flush_single_key(
            &self.plan,
            SingleCounts::Parked(&parked.counts),
            part,
            producer,
            sink,
        )
    }
}

/// Adds parked `(pairs, null_count, rows)` into `bound`'s counters in
/// `storage` by code, appending first-touched codes to a one-way part's code
/// list. The caller keeps `bound`'s rows within `u32`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation.
fn add_parked_counts(
    storage: &mut [u64],
    bound: &mut BoundPart,
    (pairs, null_count, rows): (&[[u32; 2]], u64, u64),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    for (i, &[code, count]) in pairs.iter().enumerate() {
        if i & (CANCEL_POLL_INTERVAL - 1) == 0 && i > 0 {
            check_cancel_opt(cancel)?;
        }
        // Lane 0 of a 4-way part and the 1-way counter share index `code`.
        let cur = T1::read_u32(storage, 0, code as usize);
        if cur == 0 && !bound.four_way {
            T1::write_u32(storage, bound.cnt_words, bound.touched_len, code);
            bound.touched_len += 1;
        }
        T1::write_u32(storage, 0, code as usize, cur + count);
    }
    bound.null_count = bound.null_count.saturating_add(null_count);
    bound.counted_rows = bound.counted_rows.saturating_add(rows);
    Ok(())
}

/// Parking target: records each counted code, dictionary-`NULL` entries
/// included, for [`FrontLight::absorb`] or [`FrontLight::emit_parked`].
impl SingleCountTarget for Vec<[u32; 2]> {
    /// Parking reads no `T1` home, so there is nothing to prefetch.
    fn ahead(&self, _code: usize) {}

    /// Appends `[code, count]`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when `count` exceeds `u32`,
    /// which the bound part's `u32` row cap rules out.
    fn emit(&mut self, code: u32, count: u64) -> DataFusionResult<()> {
        let count = u32::try_from(count)
            .map_err(|_| DataFusionError::Internal("parked code count exceeds u32".to_owned()))?;
        self.push([code, count]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::{
        BlockSink, COMPACT_STAGE, CodeRepresentative, CompactCountTarget, SingleCountTarget as _,
    };
    use crate::oracle::engine::block_store::BlockStore;
    use crate::oracle::engine::front_light::{
        CodeFingerprints, CompactCountWriter, DictEntryValidity, FrontCostFacts, FrontPlan,
        RetainedKeyDict, SingleCodeIdentity, SingleCounts, walk_single_counts,
    };
    use crate::oracle::engine::owner::PartitionInput as _;
    use crate::oracle::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::oracle::engine::{RecordDesc, SlotKind};
    use crate::resources::memory::TrackedReservation;

    /// A compact counted flush of `n` occupied codes stays within one writer
    /// operation per 16 codes, not one per code, both when `T1` stays held
    /// (20 codes) and when it turns to bypass mid-flush (20,000 codes), and
    /// every code's count reaches `T1`.
    ///
    /// # Panics
    ///
    /// Panics if the writer operations exceed that budget, or the final bypass
    /// state or stored total differs from the expectation.
    ///
    /// # Errors
    ///
    /// Propagates a setup, walk, flush, or visit failure.
    #[test]
    fn compact_flush_writes_one_run_per_stage_held_and_bypass() -> Result<(), DataFusionError> {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let desc =
            RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)?;
        let cost = FrontCostFacts::reference();
        let plan = FrontPlan::single_str(desc.clone(), 0, Some(1), None, false, 512, cost)?;
        for (n, want_bypass) in [(20_u32, false), (20_000, true)] {
            let fps: Arc<[[u64; 2]]> = (0..u64::from(n))
                .map(|c| [c.wrapping_mul(0x9e37_79b9_7f4a_7c15), c])
                .collect();
            let key = RetainedKeyDict {
                dict_len: n as usize,
                dict_id: 1,
                stride: 1,
                dict_validity: DictEntryValidity::AllValid,
                fingerprints: CodeFingerprints::ArcSlice(fps),
            };
            let pairs: Vec<[u32; 2]> = (0..n).map(|c| [c, 1]).collect();
            let t1_plan = T1Plan {
                machine: MachineFacts::reference(),
                pinned_partition_bits: Some(3),
                groups: 512,
                ..T1Plan::default()
            };
            let mut t1_buf = vec![0_u64; 4_096];
            let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
            let mut store = BlockStore::new(8, 4, TrackedReservation::new("fold_stage", &pool))?;
            let identity = SingleCodeIdentity::new(&key);
            let writer = CompactCountWriter::open(&mut t1);
            let mut target = CompactCountTarget::new(writer, &identity, &mut store, None, (0, 0));
            walk_single_counts(
                &mut SingleCounts::Parked(&pairs),
                &plan,
                &identity,
                &mut target,
            )?;
            target.flush()?;
            let budget = (n as usize).div_ceil(16);
            assert!(target.writer.ops() <= budget, "ops > {budget}, n={n}");
            assert_eq!(target.writer.is_bypass(), want_bypass, "n={n}");
            drop(target);
            t1.finish(&mut store)?;
            let mut total = 0;
            for part in 0..8 {
                store.visit_partition(part, &mut |words| {
                    total += words.as_chunks::<4>().0.iter().map(|r| r[2]).sum::<u64>();
                    Ok(std::ops::ControlFlow::Continue(()))
                })?;
            }
            assert_eq!(total, u64::from(n), "n={n}");
        }
        Ok(())
    }

    /// Sink forwarding blocks to `store`, refusing the `fail_at`-th block
    /// while `armed`.
    struct FlakyStore {
        /// Store receiving every accepted block.
        store: BlockStore,
        /// Blocks accepted so far.
        blocks: usize,
        /// `0`-based index of the block refused while `armed`.
        fail_at: usize,
        /// Whether the refusal at `fail_at` is active.
        armed: bool,
    }

    impl BlockSink for FlakyStore {
        /// Forwards the block to [`Self::store`] unless the armed refusal
        /// matches the next block index.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::ResourcesExhausted`] for the
        /// `fail_at`-th block while `armed`, or as the store does.
        fn flush_block(
            &mut self,
            part: u32,
            records: &[u64],
            count: usize,
        ) -> DataFusionResult<()> {
            if self.armed && self.blocks == self.fail_at {
                return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
            }
            self.blocks += 1;
            self.store.flush_block(part, records, count)
        }
    }

    /// A sink refusal partway through a staged run leaves the refused record
    /// and its successors staged; re-emitting the refused code once healed
    /// delivers every code exactly once with its count and representative.
    ///
    /// # Panics
    ///
    /// Panics if the refusal does not land mid-run, or any code is missing,
    /// duplicated, or carries a wrong count or representative.
    ///
    /// # Errors
    ///
    /// Propagates a setup, healed emit, flush, or visit failure.
    #[test]
    fn compact_flush_refused_mid_run_retries_exactly_once() -> Result<(), DataFusionError> {
        let n = 20_000_u32;
        let rec = |c: u32| {
            let rep = CodeRepresentative::new(2, c).word();
            let c = u64::from(c);
            [c.wrapping_mul(0x9e37_79b9_7f4a_7c15), c, c % 7 + 1, rep]
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let desc =
            RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)?;
        let key = RetainedKeyDict {
            dict_len: n as usize,
            dict_id: 1,
            stride: 1,
            dict_validity: DictEntryValidity::AllValid,
            fingerprints: CodeFingerprints::ArcSlice(
                (0..n).map(|c| [rec(c)[0], rec(c)[1]]).collect(),
            ),
        };
        let t1_plan = T1Plan {
            machine: MachineFacts::reference(),
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        };
        let mut t1_buf = vec![0_u64; 4_096];
        let mut t1 = T1::try_open(&mut t1_buf, &desc, t1_plan)?;
        let store = BlockStore::new(8, 4, TrackedReservation::new("fold_retry", &pool))?;
        let (blocks, fail_at, armed) = (0, 3, true);
        let mut sink = FlakyStore {
            store,
            blocks,
            fail_at,
            armed,
        };
        let identity = SingleCodeIdentity::new(&key);
        let writer = CompactCountWriter::open(&mut t1);
        let mut target = CompactCountTarget::new(writer, &identity, &mut sink, None, (2, 0));
        let mut refused = false;
        for code in 0..n {
            if target.emit(code, rec(code)[2]).is_err() {
                assert!(
                    !refused && (1..COMPACT_STAGE).contains(&target.len),
                    "{}",
                    target.len
                );
                (refused, target.sink.armed) = (true, false);
                target.emit(code, rec(code)[2])?;
            }
        }
        target.flush()?;
        drop(target);
        t1.finish(&mut sink)?;
        let mut got = Vec::new();
        for part in 0..8 {
            sink.store.visit_partition(part, &mut |words| {
                got.extend_from_slice(words.as_chunks::<4>().0);
                Ok(std::ops::ControlFlow::Continue(()))
            })?;
        }
        got.sort_unstable_by_key(|r| r[1]);
        assert!(refused, "no refusal injected");
        assert_eq!(got, (0..n).map(rec).collect::<Vec<_>>());
        Ok(())
    }
}
