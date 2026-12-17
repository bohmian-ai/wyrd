//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use datafusion::error::Result as DataFusionResult;

use super::fold_record;
use super::key::{KeyHash, route_and_full};
use super::t1::{BlockSink, T1, T1_HDR_BYTES, T1PoolRef};
use tokio_util::sync::CancellationToken;

/// Copies `src.len()` 64-bit words into `dst` via direct register moves for
/// widths `1..=8`, avoiding dynamic `copy_words`/`memcpy` calls on hot paths.
#[inline]
pub(super) fn copy_t1_words(dst: &mut [u64], src: &[u64]) {
    match (dst, src) {
        ([], []) => {}
        ([d0], [s0]) => *d0 = *s0,
        ([d0, d1], [s0, s1]) => {
            *d0 = *s0;
            *d1 = *s1;
        }
        ([d0, d1, d2], [s0, s1, s2]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
        }
        ([d0, d1, d2, d3], [s0, s1, s2, s3]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
        }
        ([d0, d1, d2, d3, d4], [s0, s1, s2, s3, s4]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
        }
        ([d0, d1, d2, d3, d4, d5], [s0, s1, s2, s3, s4, s5]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
            *d5 = *s5;
        }
        ([d0, d1, d2, d3, d4, d5, d6], [s0, s1, s2, s3, s4, s5, s6]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
            *d5 = *s5;
            *d6 = *s6;
        }
        ([d0, d1, d2, d3, d4, d5, d6, d7], [s0, s1, s2, s3, s4, s5, s6, s7]) => {
            *d0 = *s0;
            *d1 = *s1;
            *d2 = *s2;
            *d3 = *s3;
            *d4 = *s4;
            *d5 = *s5;
            *d6 = *s6;
            *d7 = *s7;
        }
        (d, s) => d.copy_from_slice(s),
    }
}

/// Compares `a` and `b` key slices via direct register loads for `1..=6` words.
#[inline]
pub(super) fn eq_t1_words(a: &[u64], b: &[u64]) -> bool {
    match (a, b) {
        ([a0], [b0]) => *a0 == *b0,
        ([a0, a1], [b0, b1]) => *a0 == *b0 && *a1 == *b1,
        ([a0, a1, a2], [b0, b1, b2]) => *a0 == *b0 && *a1 == *b1 && *a2 == *b2,
        ([a0, a1, a2, a3], [b0, b1, b2, b3]) => {
            *a0 == *b0 && *a1 == *b1 && *a2 == *b2 && *a3 == *b3
        }
        ([a0, a1, a2, a3, a4], [b0, b1, b2, b3, b4]) => {
            *a0 == *b0 && *a1 == *b1 && *a2 == *b2 && *a3 == *b3 && *a4 == *b4
        }
        ([a0, a1, a2, a3, a4, a5], [b0, b1, b2, b3, b4, b5]) => {
            *a0 == *b0 && *a1 == *b1 && *a2 == *b2 && *a3 == *b3 && *a4 == *b4 && *a5 == *b5
        }
        _ => a == b,
    }
}

/// Computes the 2-word complete-image [`KeyHash`] for `(fp_lo, fp_hi)` inline.
#[inline]
pub(super) const fn hash_fp2(fp_lo: u64, fp_hi: u64) -> KeyHash {
    const PHI64: u64 = 0x9e37_79b9_7f4a_7c15;
    const IMAGE_FOLD_SHIFT: u32 = 29;
    let mut h = ((PHI64 ^ 2) ^ fp_lo).wrapping_mul(PHI64);
    h ^= h >> IMAGE_FOLD_SHIFT;
    h = (h ^ fp_hi).wrapping_mul(PHI64);
    h ^= h >> IMAGE_FOLD_SHIFT;
    KeyHash::from_bits(h.wrapping_mul(PHI64))
}

/// Scoped bypass writer for compact 4-word (`key_words == 2`,
/// `route_words == 2`, no validity word) records `[fp_lo, fp_hi, count, rep]`,
/// retained across a whole code walk.
///
/// Records stay resident in their partition's pool chain until the pool is
/// exhausted; [`T1PoolRef::flush_pool`] then hands each partition's blocks to
/// the sink as whole runs, so sink partition metadata changes once per block,
/// never per record. Geometry is hoisted at open: the common case is one head
/// load and compare, four final stores, one head advance, and one writer-local
/// count. Published records accumulate in `pending` and settle into `T1`'s
/// `buffered` before every flush and when the writer drops, so `T1` accounting
/// is exact however the walk ends (finish, early return, refusal, or
/// cancellation).
pub(crate) struct T1Bypass4Writer<'w, 'a> {
    pool: T1PoolRef<'w, 'a>,
    pbits: u32,
    /// Records published since the last settlement into `T1`'s `buffered`.
    pending: u64,
    /// Word index of partition 0's packed write head inside `meta_words`.
    heads_at: usize,
    /// Whole records per pool block (`geo.block_recs`).
    block_recs: usize,
    /// Word stride of one pool block (`geo.block_words`).
    block_words: usize,
    /// Record (with its precomputed partition) whose fresh-block or flush
    /// path was refused inside [`Self::append_run`]; the next run places it
    /// first, so a retried run publishes it exactly once.
    refused: Option<(u32, [u64; 4])>,
}

/// Why [`T1Bypass4Writer::run_open_blocks`] stopped its block-local walk.
enum RunStop {
    /// The record source is exhausted.
    Done,
    /// The routed partition's open block is full or absent; the record and
    /// its partition go to the cold path.
    Blocked(u32, [u64; 4]),
    /// The record source failed (for example, cancellation).
    Failed(datafusion::error::DataFusionError),
}

impl T1PoolRef<'_, '_> {
    /// Appends `src` (`rw` words), flushing every pool chain and retrying once
    /// if the pool is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if flushing fails or the pool remains full.
    #[cfg(test)]
    pub(super) fn append_with_flush(
        &mut self,
        rw: usize,
        part: u32,
        src: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        if self.try_append(rw, part, src) {
            return Ok(());
        }
        self.flush_pool(rw, sink, cancel)?;
        if self.try_append(rw, part, src) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }
}

impl T1Bypass4Writer<'_, '_> {
    /// Writes `[fp_lo, fp_hi, count, rep_word]` once, into the next slot of
    /// its routed partition's open pool block, without staging or sorting.
    ///
    /// The packed head's low half holds the block's used records, so one
    /// compare both rejects `HEAD_EMPTY` and detects a full block; the slot is
    /// written before the advanced head is stored, so a record is never
    /// visible half-written. Opening a block and flushing an exhausted pool
    /// run out of line in [`Self::append_cold`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// drained pool cannot accept the record.
    #[inline]
    pub(crate) fn append(
        &mut self,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = hash_fp2(rec[0], rec[1]).partition(self.pbits);
        let head_idx = self.heads_at + part as usize;
        let head = self.pool.meta_words[head_idx];
        let (block, used) = T1::unpack_head(head);
        if used as usize >= self.block_recs {
            return self.append_cold(part, rec, sink);
        }
        let off = block as usize * self.block_words + used as usize * 4;
        self.pool.pool_words[off..off + 4].copy_from_slice(&rec);
        self.pool.meta_words[head_idx] = head + 1;
        self.pending += 1;
        Ok(())
    }

    /// Writes every record of `recs` into its routed partition's pool slot as
    /// one fixed-width run, flushing the pool to `sink` when it is exhausted.
    ///
    /// Each record's partition is routed once. The walk keeps the partition
    /// heads, pool words, block geometry, and published count in locals, so
    /// the common record is one head compare, four stores, and one head
    /// advance; fresh-block acquisition and pool flushes run out of line.
    /// Records yielded before a failure stay published exactly once. A record
    /// whose cold path is refused is retained, and the next run places it
    /// before reading `recs` again, so retrying with the same iterator after
    /// the sink recovers publishes every record exactly once.
    ///
    /// # Errors
    ///
    /// Returns the first error yielded by `recs`, or the
    /// [`datafusion::error::DataFusionError`] of a refused flush or a pool
    /// that cannot accept a record even after flushing.
    pub(crate) fn append_run(
        &mut self,
        recs: impl IntoIterator<Item = DataFusionResult<[u64; 4]>>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if let Some((part, rec)) = self.refused.take() {
            self.place_cold(part, rec, sink)?;
        }
        let mut recs = recs.into_iter();
        loop {
            match self.run_open_blocks(&mut recs) {
                RunStop::Done => return Ok(()),
                RunStop::Failed(err) => return Err(err),
                RunStop::Blocked(part, rec) => self.place_cold(part, rec, sink)?,
            }
        }
    }

    /// Block-local hot walk of [`Self::append_run`]: writes records into
    /// open blocks until one routes to a full or absent block, then settles
    /// the run's published count into `pending`.
    #[inline]
    fn run_open_blocks(
        &mut self,
        recs: &mut impl Iterator<Item = DataFusionResult<[u64; 4]>>,
    ) -> RunStop {
        let (pbits, block_recs, block_words) = (self.pbits, self.block_recs, self.block_words);
        let parts = self.pool.geo.parts;
        let heads = &mut self.pool.meta_words[self.heads_at..self.heads_at + parts];
        let pool = &mut *self.pool.pool_words;
        let mut published = 0_u64;
        let stop = loop {
            let rec = match recs.next() {
                None => break RunStop::Done,
                Some(Ok(rec)) => rec,
                Some(Err(err)) => break RunStop::Failed(err),
            };
            let part = hash_fp2(rec[0], rec[1]).partition(pbits);
            let head = &mut heads[part as usize];
            let (block, used) = T1::unpack_head(*head);
            if used as usize >= block_recs {
                break RunStop::Blocked(part, rec);
            }
            let off = block as usize * block_words + used as usize * 4;
            pool[off..off + 4].copy_from_slice(&rec);
            *head += 1;
            published += 1;
        };
        self.pending += published;
        stop
    }

    /// Cold placement for [`Self::append_run`]: [`Self::append_cold`], keeping
    /// a refused record in `refused` for the next run.
    ///
    /// # Errors
    ///
    /// Propagates the refusal from [`Self::append_cold`].
    #[cold]
    #[inline(never)]
    fn place_cold(
        &mut self,
        part: u32,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let placed = self.append_cold(part, rec, sink);
        if placed.is_err() {
            self.refused = Some((part, rec));
        }
        placed
    }

    /// Writes `rec` into `part`'s next reserved pool slot, linking a fresh
    /// block when needed; `false` when the pool has no free block.
    fn try_write_slot(&mut self, part: u32, rec: [u64; 4]) -> bool {
        let Some((head, off)) = self.pool.reserve_packed(part, 4) else {
            return false;
        };
        self.pool.pool_words[off..off + 4].copy_from_slice(&rec);
        self.pool.publish_slot(part, head);
        self.pending += 1;
        true
    }

    /// Publishes `pending` into `T1`'s `buffered` count so a flush or the
    /// writer's exit observes every published record exactly once.
    #[inline]
    fn settle(&mut self) {
        *self.pool.buffered += self.pending;
        self.pending = 0;
    }

    /// Ends the walk, settling every published record into `T1`'s `buffered`
    /// count and releasing the `T1` borrow; equivalent to dropping the writer.
    /// Abandons a record retained by a refused [`Self::append_run`].
    #[inline]
    pub(crate) fn finish(self) {}

    /// Takes the record a refused [`Self::append_run`] retained, so a caller
    /// that abandons this writer can return it to its source; the writer then
    /// no longer places it.
    pub(crate) fn take_refused(&mut self) -> Option<[u64; 4]> {
        self.refused.take().map(|(_, rec)| rec)
    }

    /// Block-boundary path for [`Self::append`]: links a fresh block for
    /// `part`, or flushes every pool chain to `sink` and retries once on the
    /// drained pool.
    ///
    /// A refused flush keeps every unflushed block linked and `rec` unwritten,
    /// so the caller may retry the same record after the sink recovers.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if flushing fails or the
    /// drained pool still cannot accept `rec`.
    #[cold]
    #[inline(never)]
    fn append_cold(
        &mut self,
        part: u32,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if self.try_write_slot(part, rec) {
            return Ok(());
        }
        self.settle();
        self.pool.flush_pool(4, sink, None)?;
        if self.try_write_slot(part, rec) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }
}

/// Settles the writer's `pending` records into `T1`'s `buffered` count on
/// every exit, so dropping the writer is its finish; a record still retained
/// from a refused [`T1Bypass4Writer::append_run`] was never published and is
/// discarded with the writer.
impl Drop for T1Bypass4Writer<'_, '_> {
    /// Settles `pending` into `T1`'s `buffered` count via [`Self::settle`].
    fn drop(&mut self) {
        self.settle();
    }
}

impl<'a> T1<'a> {
    /// Appends `record` in bypass mode into `part`'s pool chain, flushing every
    /// chain to `sink` while polling `cancel` and retrying once when the pool
    /// is exhausted, so records reach the sink as whole partition blocks.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `cancel` triggers, flushing fails, or the
    /// pool remains unable to accept `record`.
    pub(super) fn append_with_flush(
        &mut self,
        part: u32,
        record: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        if self.try_append_record(part, record) {
            return Ok(());
        }
        self.flush_pool(sink, cancel)?;
        if self.try_append_record(part, record) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }

    /// Returns `true` when `self` is in bypass mode with compact 4-word
    /// (`key_words == 2`, `route_words == 2`, no validity word) records.
    #[inline]
    #[must_use]
    pub(crate) const fn is_bypass_4w_eligible(&self) -> bool {
        self.is_bypass()
            && self.desc.words == 4
            && self.desc.key_words == 2
            && self.desc.route_words == 2
            && self.desc.validity.is_none()
    }

    /// Opens a [`T1Bypass4Writer`] once if eligible, or returns `Err(self)` so
    /// callers validate eligibility once per drain without re-checking.
    ///
    /// # Errors
    ///
    /// Returns `Err(self)`, not a failure, when `T1` is not eligible for the
    /// 4-word bypass writer, so the caller falls back to the general path.
    #[inline]
    pub(crate) fn open_bypass_4w_or_general(
        &mut self,
    ) -> Result<T1Bypass4Writer<'_, 'a>, &mut Self> {
        if self.is_bypass_4w_eligible() {
            let geo = self.geo;
            Ok(T1Bypass4Writer {
                pool: self.pool_ref(),
                pbits: u32::from(geo.pbits),
                pending: 0,
                heads_at: T1_HDR_BYTES / 8,
                block_recs: geo.block_recs,
                block_words: geo.block_words,
                refused: None,
            })
        } else {
            Err(self)
        }
    }

    /// Pushes a batch of non-null `[arg, 0, 1]` 3-word distinct pair records
    /// into `T1` (`key_words == 2`, `desc.words() == 3`), amortized across hot
    /// table parameters and falling back to [`Self::push_cancellable`] for any
    /// mismatch, bypass record, or probe miss. `cancel` is polled at every
    /// flush, drain, and eviction those fallbacks trigger; the hoisted two-slot
    /// probe itself never flushes, so it never polls.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on cancellation, `sink`
    /// failure, or unrecoverable pool exhaustion.
    pub(crate) fn push_fixed_3_batch(
        &mut self,
        args: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        if self.desc.words() != 3 || self.desc.key_words != 2 {
            for &arg in args {
                self.push_cancellable(&[arg, 0, 1], sink, cancel)?;
            }
            return Ok(());
        }
        let no_slots = self.desc.slots.is_empty();
        for &arg in args {
            let rec = [arg, 0, 1];
            if self.is_bypass() {
                self.push_cancellable(&rec, sink, cancel)?;
                continue;
            }
            let (route_hash, full_hash) = route_and_full(&rec[..2], self.desc.route_words);
            let cap = self.geo.cap;
            let mask = cap - 1;
            let home = full_hash.home(cap.trailing_zeros(), 0);
            let next = (home + 1) & mask;
            let off0 = home * 3;
            let off1 = next * 3;
            if self.table_words[off0 + 2] == 0 {
                let part = route_hash.partition(u32::from(self.geo.pbits));
                self.table_words[off0] = arg;
                self.table_words[off0 + 1] = 0;
                self.table_words[off0 + 2] = 1;
                self.set_part_of_slot(home, part);
                self.note_open(home);
                self.len += 1;
                self.inserts += 1;
                continue;
            }
            if self.table_words[off0] == arg && self.table_words[off0 + 1] == 0 {
                if !no_slots {
                    fold_record(self.desc, &mut self.table_words[off0..off0 + 3], &rec)?;
                }
                continue;
            }
            if self.table_words[off1 + 2] == 0 {
                let part = route_hash.partition(u32::from(self.geo.pbits));
                self.table_words[off1] = arg;
                self.table_words[off1 + 1] = 0;
                self.table_words[off1 + 2] = 1;
                self.set_part_of_slot(next, part);
                self.note_open(next);
                self.len += 1;
                self.inserts += 1;
                continue;
            }
            if self.table_words[off1] == arg && self.table_words[off1 + 1] == 0 {
                if !no_slots {
                    fold_record(self.desc, &mut self.table_words[off1..off1 + 3], &rec)?;
                }
                continue;
            }
            self.push_with_hashes(&rec, route_hash, full_hash, sink, cancel)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::*;
    use crate::oracle::engine::block_store::BlockStore;
    use crate::oracle::engine::owner::PartitionInput as _;
    use crate::oracle::engine::t1::{T1BypassPolicy, T1Plan};
    use crate::oracle::engine::{RecordDesc, SlotKind};
    use crate::oracle::memory::TrackedReservation;

    /// Sink keeping every flushed 4-word record by partition.
    #[derive(Default)]
    struct Collect(
        /// Flushed `[fp_lo, fp_hi, count, rep]` records keyed by `T1` partition,
        /// in flush order.
        BTreeMap<u32, Vec<[u64; 4]>>,
    );

    impl BlockSink for Collect {
        /// Appends the block's records to `part`, checking its word length.
        ///
        /// # Errors
        ///
        /// Never fails; the signature matches [`BlockSink`].
        ///
        /// # Panics
        ///
        /// Panics if `records` is not exactly `count` 4-word records.
        fn flush_block(
            &mut self,
            part: u32,
            records: &[u64],
            count: usize,
        ) -> DataFusionResult<()> {
            assert_eq!(records.len(), count * 4);
            self.0
                .entry(part)
                .or_default()
                .extend_from_slice(records.as_chunks::<4>().0);
            Ok(())
        }
    }

    impl Collect {
        /// Every record's representative word, sorted.
        fn reps(&self) -> Vec<u64> {
            let mut reps: Vec<u64> = self.0.values().flatten().map(|rec| rec[3]).collect();
            reps.sort_unstable();
            reps
        }
    }

    /// The compact `[fp_lo, fp_hi, count, rep]` descriptor.
    fn desc_4w() -> RecordDesc {
        RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
            .expect("4w")
    }

    /// A declared-bypass plan over 8 partitions.
    fn bypass_plan() -> T1Plan {
        let policy = T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        };
        T1Plan {
            pinned_partition_bits: Some(3),
            policy,
            ..T1Plan::default()
        }
    }

    /// Record `i` with spread fingerprints.
    fn spread(i: u64) -> [u64; 4] {
        [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x55, 1, i]
    }

    /// Records sharing one fingerprint route to one partition: a run of exactly
    /// the pool's capacity fills it without flushing, and one record past full
    /// flushes the full pool once and buffers the last record; dirty storage
    /// from the previous round is reused safely.
    #[test]
    fn run_fills_pool_exactly_and_flushes_once_one_past_full() {
        let desc = desc_4w();
        let mut storage = vec![0_u64; (64 << 10) / 8];
        for extra in [0_u64, 1] {
            let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan()).expect("open");
            let cap = (t1.geo.nblocks * t1.geo.block_recs) as u64;
            let mut sink = Collect::default();
            let recs = (0..cap + extra).map(|i| Ok([7, 9, 1, i]));
            let mut writer = t1.open_bypass_4w_or_general().ok().expect("4w");
            writer.append_run(recs, &mut sink).expect("run");
            writer.finish();
            assert_eq!(
                (t1.flushes(), t1.buffered),
                (extra, if extra == 0 { cap } else { 1 })
            );
            assert_eq!(
                sink.0.len() as u64,
                extra,
                "one partition flushed past full"
            );
            assert_eq!(sink.reps().len() as u64, extra * cap);
            t1.finish(&mut sink).expect("finish");
            assert_eq!(sink.0.len(), 1);
            assert_eq!(sink.reps(), (0..cap + extra).collect::<Vec<_>>());
        }
    }

    /// A run routes every record to the partition a single [`T1Bypass4Writer::append`]
    /// chooses, and a failing source stops the run with every prior record
    /// published once and counted in `T1`'s `buffered`.
    #[test]
    fn run_routes_like_append_and_failed_source_keeps_prior_records() {
        let desc = desc_4w();
        let (mut run_storage, mut one_storage) =
            (vec![0_u64; (64 << 10) / 8], vec![0_u64; (64 << 10) / 8]);
        let mut run_t1 = T1::try_open(&mut run_storage, &desc, bypass_plan()).expect("run");
        let mut one_t1 = T1::try_open(&mut one_storage, &desc, bypass_plan()).expect("one");
        let (mut run_sink, mut one_sink) = (Collect::default(), Collect::default());
        let recs = (0..9_000_u64).map(|i| {
            if i == 6_000 {
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            } else {
                Ok(spread(i))
            }
        });
        let failed = run_t1
            .open_bypass_4w_or_general()
            .ok()
            .expect("4w")
            .append_run(recs, &mut run_sink);
        assert!(matches!(failed, Err(DataFusionError::Execution(_))));
        assert!(run_t1.flushes() > 0);
        assert_eq!(run_t1.buffered + run_sink.reps().len() as u64, 6_000);
        let mut one = one_t1.open_bypass_4w_or_general().ok().expect("4w");
        for i in 0..6_000 {
            one.append(spread(i), &mut one_sink).expect("append");
        }
        one.finish();
        run_t1.finish(&mut run_sink).expect("finish run");
        one_t1.finish(&mut one_sink).expect("finish one");
        let sorted = |sink: &Collect| {
            sink.0
                .iter()
                .map(|(p, recs)| {
                    let mut recs = recs.clone();
                    recs.sort_unstable();
                    (*p, recs)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(sorted(&run_sink), sorted(&one_sink));
    }

    /// A run whose pool flush is refused by the store leaves no record visible
    /// there and retains the refused record; retries while still refused add
    /// nothing, and the retry after memory frees publishes every record
    /// exactly once and releases every reservation.
    #[test]
    fn refused_run_flush_retains_record_and_retry_publishes_exactly_once() {
        let cap = 1 << 20;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
        let desc = desc_4w();
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan()).expect("open");
        let n = 3 * (t1.geo.nblocks * t1.geo.block_recs) as u64;
        let mut store =
            BlockStore::new(8, 4, TrackedReservation::new("run_store", &pool)).expect("store");
        let mut hog = TrackedReservation::new("hog", &pool);
        hog.sync_exact(cap).expect("hog");
        let mut recs = (0..n).map(|i| Ok(spread(i)));
        let mut writer = t1.open_bypass_4w_or_general().ok().expect("4w");
        for _ in 0..2 {
            let refused = writer.append_run(&mut recs, &mut store);
            assert!(matches!(
                refused,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(
                store.total_records(),
                0,
                "refused growth leaves no visible record"
            );
        }
        drop(hog);
        writer.append_run(&mut recs, &mut store).expect("retry");
        writer.finish();
        t1.finish(&mut store).expect("finish");
        let mut reps = Vec::new();
        for part in 0..8 {
            store
                .visit_partition(part, &mut |words| {
                    reps.extend(words.as_chunks::<4>().0.iter().map(|rec| rec[3]));
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .expect("visit");
        }
        reps.sort_unstable();
        assert_eq!(reps, (0..n).collect::<Vec<_>>());
        drop(store);
        assert_eq!(pool.reserved(), 0);
    }
}
