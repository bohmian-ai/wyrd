//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use datafusion::error::Result as DataFusionResult;

use super::fold_record;
use super::key::{KeyHash, route_and_full};
use super::t1::{BlockSink, T1, T1_HDR_BYTES, T1PoolRef, T1Writer};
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
/// is exact however the walk ends (drop, early return, refusal, or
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
    /// Returns [`datafusion::error::DataFusionError`] if cancellation is
    /// requested during a pool flush, flushing fails, or the drained pool
    /// cannot accept the record.
    #[inline]
    pub(crate) fn append(
        &mut self,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let part = hash_fp2(rec[0], rec[1]).partition(self.pbits);
        let head_idx = self.heads_at + part as usize;
        let head = self.pool.meta_words[head_idx];
        let (block, used) = T1::unpack_head(head);
        if used as usize >= self.block_recs {
            return self.append_cold(part, rec, sink, cancel);
        }
        let off = block as usize * self.block_words + used as usize * 4;
        self.pool.pool_words[off..off + 4].copy_from_slice(&rec);
        self.pool.meta_words[head_idx] = head + 1;
        self.pending += 1;
        Ok(())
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

    /// Block-boundary path for [`Self::append`]: links a fresh block for
    /// `part`, or flushes every pool chain to `sink` and retries once on the
    /// drained pool.
    ///
    /// A refused flush keeps every unflushed block linked and `rec` unwritten,
    /// so the caller may retry the same record after the sink recovers.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if cancellation is
    /// requested while flushing, flushing fails, or the drained pool still
    /// cannot accept `rec`.
    #[cold]
    #[inline(never)]
    fn append_cold(
        &mut self,
        part: u32,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        if self.try_write_slot(part, rec) {
            return Ok(());
        }
        self.settle();
        self.pool.flush_pool(4, sink, cancel)?;
        if self.try_write_slot(part, rec) {
            return Ok(());
        }
        Err(datafusion::error::DataFusionError::ResourcesExhausted(
            "T1 block pool exhausted even after flush".to_owned(),
        ))
    }
}

/// Record width that no `T1` record has: a loop monomorphized at
/// [`T1Writer::push_lifted`]`::<UNLIFTED>` keeps every record on the general
/// runtime-width [`T1Writer::push`].
pub(crate) const UNLIFTED: usize = 0;

impl T1Writer<'_, '_> {
    /// Pushes one `W`-word record the caller assembled by value, so in bypass
    /// mode each word is stored once, straight into its reserved pool slot,
    /// at a compile-time-constant width and stride: no staging buffer and no
    /// runtime-width copy. Table mode or a width other than the writer's
    /// falls back to [`Self::push`], so every outcome matches it exactly.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] as [`Self::push`] does;
    /// a refused record is not written and may be retried.
    #[inline]
    pub(crate) fn push_fixed<const W: usize>(
        &mut self,
        rec: [u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if !self.bypass || W != self.rw {
            return self.push(&rec, sink);
        }
        self.push_open(&rec, sink, |dst| dst.copy_from_slice(&rec))
    }

    /// Pushes `rec` through [`Self::push_fixed`] when it holds exactly `W`
    /// words, otherwise through [`Self::push`]; callers lift a runtime record
    /// width to `W` once per tile (or pass [`UNLIFTED`]) instead of
    /// dispatching on it per record.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] as [`Self::push`] does.
    #[inline]
    pub(crate) fn push_lifted<const W: usize>(
        &mut self,
        rec: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        match <[u64; W]>::try_from(rec) {
            Ok(fixed) => self.push_fixed(fixed, sink),
            Err(_) => self.push(rec, sink),
        }
    }

    /// Bypass hot path shared by [`Self::push`] and [`Self::push_fixed`]:
    /// routes `rec` by its leading key words, lets `write` initialize the
    /// open block's next `rec.len()`-word slot, then advances the packed head
    /// and counts the record into `buffered`. A full or absent block goes out
    /// of line to [`Self::append_cold`]; the slot is written before the head
    /// moves, so a record is never visible half-written.
    ///
    /// `rec.len()` equals the writer's record width, and `write` fills the
    /// whole slot it is handed.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] as
    /// [`Self::append_cold`] does.
    #[inline]
    pub(super) fn push_open(
        &mut self,
        rec: &[u64],
        sink: &mut impl BlockSink,
        write: impl FnOnce(&mut [u64]),
    ) -> DataFusionResult<()> {
        let part = KeyHash::of(&rec[..self.route_words]).partition(self.pbits);
        let at = T1_HDR_BYTES / 8 + part as usize;
        let head = self.t1.meta_words[at];
        let (block, used) = T1::unpack_head(head);
        if used as usize >= self.block_recs {
            return self.append_cold(part, rec, sink);
        }
        let off = block as usize * self.block_words + used as usize * rec.len();
        write(&mut self.t1.pool_words[off..off + rec.len()]);
        self.t1.meta_words[at] = head + 1;
        self.t1.buffered += 1;
        Ok(())
    }

    /// Block-boundary path for [`Self::push_open`] (`HEAD_EMPTY` or a full
    /// block): links a fresh block, or flushes every chain to `sink` and
    /// retries once.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on cancellation, `sink`
    /// failure, or a pool still full after flushing.
    #[cold]
    #[inline(never)]
    fn append_cold(
        &mut self,
        part: u32,
        rec: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.t1.append_with_flush(part, rec, sink, self.cancel)
    }
}

/// Settles the writer's `pending` records into `T1`'s `buffered` count on
/// every exit, so dropping the writer ends its walk.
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
