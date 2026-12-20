//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use super::fold_record;
use super::t1::{BlockSink, T1, T1_HDR_BYTES, T1PoolRef, T1Writer, check_opt_cancel};
use crate::storage::dictionary::key::{KeyHash, route_and_full};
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
    /// The packed head stores `(remaining_words << 32) | word_offset`, so one
    /// compare both rejects `HEAD_EMPTY` (`0`) and detects a full block; the
    /// slot is written before the advanced head is stored, so a record is
    /// never visible half-written. Opening a block and flushing an exhausted
    /// pool run out of line in [`Self::append_cold`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if cancellation is
    /// requested at a block rollover, flushing fails, or the drained pool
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
        let Some((advanced, off)) = T1::advance_head(self.pool.meta_words[head_idx], 4) else {
            return self.append_cold(part, rec, sink, cancel);
        };
        self.pool.pool_words[off..off + 4].copy_from_slice(&rec);
        self.pool.meta_words[head_idx] = advanced;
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
        self.pool.publish_slot(part, head, 4);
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

    /// Block-boundary path for [`Self::append`]: polls `cancel` before taking
    /// any block, then links a fresh block for `part`, or flushes every pool
    /// chain to `sink` and retries once on the drained pool.
    ///
    /// A cancelled rollover takes no block, and a refused flush keeps every
    /// unflushed block linked; either way `rec` stays unwritten, so the caller
    /// may retry the same record.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] if cancellation is
    /// requested, flushing fails, or the drained pool still cannot accept
    /// `rec`.
    #[cold]
    #[inline(never)]
    fn append_cold(
        &mut self,
        part: u32,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        check_opt_cancel(cancel)?;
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

/// Counted single-key record writer for the compact
/// `[fp_lo, fp_hi, count, rep]` layout
/// ([`FrontPlan::is_compact_counted`](super::front_light::FrontPlan::is_compact_counted)).
///
/// While `T1` probes, each record is pushed as [`T1::push_cancellable`]
/// would; the first push that leaves `T1` eligible for
/// [`T1::open_bypass_4w_or_general`] switches to its [`T1Bypass4Writer`] for
/// the rest of the walk, which writes each record straight into its
/// partition's pool slot. [`Self::push_all`] writes a staged run with one
/// route dispatch. Dropping the writer settles every bypass record into
/// `T1`'s accounting.
pub(crate) struct CompactCountWriter<'w, 'a> {
    /// Current `T1` route; `None` only inside the infallible held-to-bypass
    /// switch of [`Self::push`] or [`Self::push_all`].
    route: Option<CompactCountRoute<'w, 'a>>,
    /// [`Self::push`] and [`Self::push_all`] calls, so tests prove a flush
    /// issues one writer operation per staged run rather than per code.
    #[cfg(test)]
    ops: usize,
}

/// Route a [`CompactCountWriter`] takes into `T1`.
enum CompactCountRoute<'w, 'a> {
    /// `T1` still probes; records go through [`T1::push_cancellable`].
    Held(&'w mut T1<'a>),
    /// `T1` is in 4-word bypass; records are appended in place.
    Bypass(T1Bypass4Writer<'w, 'a>),
}

impl<'w, 'a> CompactCountRoute<'w, 'a> {
    /// Opens the bypass writer when `t1` is 4-word bypass eligible, else
    /// holds `t1` for probing pushes.
    fn open(t1: &'w mut T1<'a>) -> Self {
        t1.open_bypass_4w_or_general()
            .map_or_else(Self::Held, Self::Bypass)
    }
}

impl<'w, 'a> CompactCountWriter<'w, 'a> {
    /// Opens a writer over `t1`, starting in bypass when `t1` already is.
    #[must_use]
    pub(crate) fn open(t1: &'w mut T1<'a>) -> Self {
        Self {
            route: Some(CompactCountRoute::open(t1)),
            #[cfg(test)]
            ops: 0,
        }
    }

    /// Returns how many [`Self::push`] and [`Self::push_all`] calls this
    /// writer served.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn ops(&self) -> usize {
        self.ops
    }

    /// Returns whether records are currently appended through the 4-word
    /// bypass writer.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_bypass(&self) -> bool {
        matches!(self.route, Some(CompactCountRoute::Bypass(_)))
    }

    /// Writes one `[fp_lo, fp_hi, count, rep]` record, switching to the
    /// bypass writer right after the push that puts `T1` into 4-word bypass.
    /// `cancel` is polled by held pushes and bypass block rollovers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, fold overflow, `sink`
    /// failure, or a pool still full after flushing; a refused record is not
    /// written and may be retried.
    #[inline]
    pub(crate) fn push(
        &mut self,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            self.ops += 1;
        }
        match self.route.as_mut() {
            Some(CompactCountRoute::Bypass(writer)) => return writer.append(rec, sink, cancel),
            Some(CompactCountRoute::Held(t1)) => {
                if !Self::push_held(t1, rec, sink, cancel)? {
                    return Ok(());
                }
            }
            None => {
                return Err(DataFusionError::Internal(
                    "compact count writer has no T1 route".to_owned(),
                ));
            }
        }
        if let Some(CompactCountRoute::Held(t1)) = self.route.take() {
            self.route = Some(CompactCountRoute::open(t1));
        }
        Ok(())
    }

    /// Held-route push for [`Self::push`], taking `rec` by value out of line
    /// so the bypass append never addresses it; returns whether `t1` is now
    /// 4-word bypass eligible.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`T1::push_cancellable`] does.
    #[inline(never)]
    fn push_held(
        t1: &mut T1<'_>,
        rec: [u64; 4],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<bool> {
        t1.push_cancellable(&rec, sink, cancel)?;
        Ok(t1.is_bypass_4w_eligible())
    }

    /// Writes `recs[*done..]` in order, advancing `done` past each record
    /// written, exactly as [`Self::push`] would one by one, but dispatching
    /// the route once per run instead of once per record: held chunks of up
    /// to [`T1_FIXED_BATCH`] records prefetch every home before probing
    /// ([`Self::push_held_run`]) until a push makes `T1` 4-word bypass
    /// eligible, and every record left is then appended in place through the
    /// bypass writer. `cancel` is polled by held pushes and bypass block
    /// rollovers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does; `done` then
    /// indexes the refused record, which is not written and may be retried.
    ///
    /// # Panics
    ///
    /// Panics if `*done > recs.len()`.
    pub(crate) fn push_all(
        &mut self,
        recs: &[[u64; 4]],
        done: &mut usize,
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            self.ops += 1;
        }
        loop {
            let eligible = match self.route.as_mut() {
                Some(CompactCountRoute::Bypass(writer)) => {
                    for &rec in &recs[*done..] {
                        writer.append(rec, sink, cancel)?;
                        *done += 1;
                    }
                    return Ok(());
                }
                Some(CompactCountRoute::Held(t1)) => {
                    Self::push_held_run(t1, recs, done, sink, cancel)?
                }
                None => {
                    return Err(DataFusionError::Internal(
                        "compact count writer has no T1 route".to_owned(),
                    ));
                }
            };
            if !eligible {
                return Ok(());
            }
            if let Some(CompactCountRoute::Held(t1)) = self.route.take() {
                self.route = Some(CompactCountRoute::open(t1));
            }
        }
    }

    /// Held-route body of [`Self::push_all`]: pushes `recs[*done..]` as
    /// [`T1::push_cancellable`] in chunks of up to [`T1_FIXED_BATCH`],
    /// prefetching each chunk's homes first while `T1` probes, and stops
    /// right after the push that makes `T1` 4-word bypass eligible. Returns
    /// whether it stopped there.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`T1::push_cancellable`] does; `done`
    /// then indexes the refused record, which is not written.
    #[inline(never)]
    fn push_held_run(
        t1: &mut T1<'_>,
        recs: &[[u64; 4]],
        done: &mut usize,
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<bool> {
        while *done < recs.len() {
            let chunk = &recs[*done..recs.len().min(*done + T1_FIXED_BATCH)];
            if !t1.is_bypass() {
                for rec in chunk {
                    t1.prefetch_home(hash_fp2(rec[0], rec[1]));
                }
            }
            for rec in chunk {
                t1.push_cancellable(rec, sink, cancel)?;
                *done += 1;
                if t1.is_bypass_4w_eligible() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Record width that no `T1` record has: a loop monomorphized at
/// [`T1Writer::push_lifted`]`::<UNLIFTED>` keeps every record on the general
/// runtime-width [`T1Writer::push`].
pub(crate) const UNLIFTED: usize = 0;

impl T1Writer<'_, '_> {
    /// Pushes one `rec` exactly as [`T1::push_cancellable`] would.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on a width mismatch, cancellation, fold
    /// overflow, `sink` failure, or a pool still full after flushing; a
    /// refused record is not written and may be retried.
    #[inline]
    pub(crate) fn push(&mut self, rec: &[u64], sink: &mut impl BlockSink) -> DataFusionResult<()> {
        if !self.bypass || rec.len() != self.rw {
            let res = self.t1.push_cancellable(rec, sink, self.cancel);
            self.bypass = self.t1.is_bypass();
            return res;
        }
        self.push_open(rec, sink)
    }

    /// Pushes `[arg, 0, 1]` for every `args` word: direct slot writes via
    /// [`Self::push_fixed`] in 3-word bypass mode, otherwise
    /// [`T1::push_fixed_3_batch`]'s hoisted probe, which polls the writer's
    /// token at every flush, drain, and eviction it triggers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
    pub(crate) fn push_args3(
        &mut self,
        args: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if self.bypass && self.rw == 3 {
            return args
                .iter()
                .try_for_each(|&arg| self.push_fixed([arg, 0, 1], sink));
        }
        let res = self.t1.push_fixed_3_batch(args, sink, self.cancel);
        self.bypass = self.t1.is_bypass();
        res
    }

    /// Pushes one `W`-word record the caller assembled by value, so in bypass
    /// mode each word is stored once, straight into its reserved pool slot,
    /// at a compile-time-constant width and stride: no staging buffer and no
    /// runtime-width copy. The route hash inlines through
    /// [`Self::route_part`], and table mode, a width other than the writer's,
    /// and block boundaries take the record by value out of line. Every outcome matches [`Self::push`] exactly.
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
        let res = if !self.bypass || W != self.rw {
            self.push_by_value(rec, sink)
        } else {
            self.append_open_fixed(rec, sink)
        };
        #[cfg(test)]
        if res.is_ok() {
            self.t1
                .fixed_push_calls
                .set(self.t1.fixed_push_calls.get() + 1);
        }
        res
    }

    /// Bypass body of [`Self::push_fixed`] for a writer already known to be
    /// in bypass with record width `W`: routes `rec` through
    /// [`Self::route_part`] and copies it into its partition's open block, or
    /// rolls the block over out of line through [`Self::append_cold`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] as
    /// [`Self::append_cold`] does; a refused record is not written.
    ///
    /// # Panics
    ///
    /// Panics if `W < self.route_words`.
    #[inline]
    fn append_open_fixed<const W: usize>(
        &mut self,
        rec: [u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let part = self.route_part(&rec);
        let Some((at, head, off)) = self.open_slot(part, W) else {
            return self.append_cold_by_value(part, rec, sink);
        };
        self.t1.pool_words[off..off + W].copy_from_slice(&rec);
        self.publish_open(at, head);
        Ok(())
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

    /// Appends the plain `COUNT(DISTINCT)` identity record `[lo, hi, 1]`
    /// straight into its routed partition's open pool block, in table and
    /// bypass mode alike, without probing the table or changing its mode.
    ///
    /// The partition is `KeyHash::of(&[lo, hi])`'s top bits, the route every
    /// other push gives the same record; a full
    /// or absent block rolls over through [`Self::append_cold`], which polls
    /// the writer's token, links a block or flushes the pool to `sink`, and
    /// counts the record into `T1`'s `buffered` exactly as any pool append.
    /// The owner phase folds duplicates the table would have absorbed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when the writer's record is not
    /// the 3-word identity routed by both fingerprint words, and otherwise
    /// returns [`DataFusionError`] as [`Self::append_cold`] does; a refused
    /// record is not written and may be retried.
    ///
    /// # Panics
    ///
    /// Never panics: a slot `open_slot` grants holds the 3-word record.
    #[inline]
    pub(crate) fn append_identity(
        &mut self,
        [lo, hi]: [u64; 2],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if self.rw != 3 || self.route_words != 2 {
            return Err(DataFusionError::Internal(format!(
                "direct identity append needs a 3-word record routed by 2 words, not {}/{}",
                self.rw, self.route_words
            )));
        }
        let rec = [lo, hi, 1];
        let part = KeyHash::of(&[lo, hi]).partition(self.pbits);
        let Some((at, head, off)) = self.open_slot(part, 3) else {
            return self.append_cold_by_value(part, rec, sink);
        };
        self.t1.pool_words[off..off + 3].copy_from_slice(&rec);
        self.publish_open(at, head);
        Ok(())
    }

    /// Bypass hot path of [`Self::push`]: routes the runtime-width `rec` by
    /// its leading key words through [`Self::route_part`], copies it into the
    /// open block's next slot, then advances the packed head and counts the record into `buffered`. A full
    /// or absent block goes out of line to [`Self::append_cold`]; the slot is
    /// written before the head moves, so a record is never visible
    /// half-written.
    ///
    /// `rec.len()` equals the writer's record width.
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
    ) -> DataFusionResult<()> {
        let part = self.route_part(rec);
        let Some((at, head, off)) = self.open_slot(part, rec.len()) else {
            return self.append_cold(part, rec, sink);
        };
        copy_t1_words(&mut self.t1.pool_words[off..off + rec.len()], rec);
        self.publish_open(at, head);
        Ok(())
    }

    /// Returns the partition `rec` routes to: hashes its leading
    /// `route_words` words exactly as [`KeyHash::of`] does, through
    /// constant-width arms for one- to four-word routes, so the writer's
    /// loop-invariant width costs one predictable branch and the hash inlines
    /// into each append instead of an indirect call.
    ///
    /// # Panics
    ///
    /// Panics if `rec` holds fewer than `route_words` words.
    #[inline]
    fn route_part(&self, rec: &[u64]) -> u32 {
        let hash = match self.route_words {
            1 => KeyHash::of(&rec[..1]),
            2 => KeyHash::of(&rec[..2]),
            3 => KeyHash::of(&rec[..3]),
            4 => KeyHash::of(&rec[..4]),
            n => KeyHash::of(&rec[..n]),
        };
        hash.partition(self.pbits)
    }

    /// Prefetches the `T1` home slot of the record whose complete key image
    /// hashes to what `full` yields, calling `full` only while `T1` still
    /// probes: bypass appends never probe, so a bypass writer loads neither
    /// the key image nor the home.
    #[inline]
    pub(crate) fn prefetch_home(&self, full: impl FnOnce() -> Option<KeyHash>) {
        if !self.bypass
            && let Some(full) = full()
        {
            self.t1.prefetch_home(full);
        }
    }

    /// Derives `part`'s next writable `rw`-word slot straight from its packed
    /// head `(remaining_words << 32) | word_offset` as `(head index, advanced
    /// head, slot word offset)`; `None` when the head is `HEAD_EMPTY` (`0`) or
    /// its block lacks `rw` remaining words, so block acquisition stays out of
    /// line.
    #[inline]
    fn open_slot(&self, part: u32, rw: usize) -> Option<(usize, u64, usize)> {
        let at = T1_HDR_BYTES / 8 + part as usize;
        let (advanced, off) = T1::advance_head(self.t1.meta_words[at], rw)?;
        Some((at, advanced, off))
    }

    /// Publishes the slot [`Self::open_slot`] reserved once its words are
    /// written: stores `advanced` at `at` and counts the record into
    /// `buffered`.
    #[inline]
    fn publish_open(&mut self, at: usize, advanced: u64) {
        self.t1.meta_words[at] = advanced;
        self.t1.buffered += 1;
    }

    /// Table-mode or width-mismatch path of [`Self::push_fixed`], taking the
    /// record by value out of line so only this call materializes it.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] as [`Self::push`] does.
    #[inline(never)]
    fn push_by_value<const W: usize>(
        &mut self,
        rec: [u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.push(&rec, sink)
    }

    /// Block-boundary path of [`Self::push_fixed`], taking the record by
    /// value so only the cold call materializes it.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] as
    /// [`Self::append_cold`] does.
    #[cold]
    #[inline(never)]
    fn append_cold_by_value<const W: usize>(
        &mut self,
        part: u32,
        rec: [u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.append_cold(part, &rec, sink)
    }

    /// Block-boundary path for [`Self::push_open`] and
    /// [`Self::push_fixed`] (`HEAD_EMPTY` or a full block): links a fresh
    /// block, or flushes every chain to `sink` and retries once.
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

    /// Writes `recs[*done..]` in order, advancing `done` past each record
    /// written, exactly as [`Self::push_fixed`] would one by one. The width
    /// and mode are dispatched per slice, not per record: a width other than
    /// the writer's takes [`Self::push`]; table-mode chunks of up to
    /// [`T1_FIXED_BATCH`] records take [`Self::probe_fixed_chunk`] until one
    /// turns `T1` to bypass (which never reverts); every record left then
    /// takes [`Self::append_open_fixed`] directly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does; `done` then
    /// indexes the refused record, which is not written.
    ///
    /// # Panics
    ///
    /// Panics if `*done > recs.len()`.
    #[cfg(test)]
    fn push_fixed_batch<const W: usize>(
        &mut self,
        recs: &[[u64; W]],
        done: &mut usize,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if W != self.rw {
            for rec in &recs[*done..] {
                self.push(rec, sink)?;
                *done += 1;
            }
            return Ok(());
        }
        while *done < recs.len() && !self.bypass {
            let end = recs.len().min(*done + T1_FIXED_BATCH);
            self.probe_fixed_chunk(&recs[*done..end], done, sink)?;
        }
        for &rec in &recs[*done..] {
            self.append_open_fixed(rec, sink)?;
            *done += 1;
        }
        Ok(())
    }

    /// Table-mode body of [`Self::push_fixed_batch`] for at most
    /// [`T1_FIXED_BATCH`] `rw`-word records: hashes every key image once with
    /// the hoisted key and route widths and prefetches its home slot, then
    /// probes each record with those hashes through [`T1::push_with_hashes`].
    /// It stops right after a record that turns `T1` to bypass, leaving the
    /// rest of the chunk to [`Self::push_fixed_batch`]'s bypass loop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`T1::push_cancellable`] does; `done`
    /// then indexes the refused record, which is not written.
    ///
    /// # Panics
    ///
    /// Panics if `recs` holds more than [`T1_FIXED_BATCH`] records or `W` is
    /// not the record width, whose key words it would overrun.
    #[cfg(test)]
    fn probe_fixed_chunk<const W: usize>(
        &mut self,
        recs: &[[u64; W]],
        done: &mut usize,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let (kw, route_words) = (self.t1.desc.key_words, self.route_words);
        let mut hashes = [(KeyHash::from_bits(0), KeyHash::from_bits(0)); T1_FIXED_BATCH];
        for (hash, rec) in hashes[..recs.len()].iter_mut().zip(recs) {
            *hash = route_and_full(&rec[..kw], route_words);
            self.t1.prefetch_home(hash.1);
        }
        for (&(route, full), rec) in hashes.iter().zip(recs) {
            let res = self
                .t1
                .push_with_hashes(rec, route, full, sink, self.cancel);
            self.bypass = self.t1.is_bypass();
            res?;
            *done += 1;
            if self.bypass {
                break;
            }
        }
        Ok(())
    }
}

/// Records a [`T1FixedBatch`] stages per flush: enough lookahead for each
/// prefetched table home to land before its probe.
// ponytail: fixed prefetch distance; tune per host if owner probes still stall.
const T1_FIXED_BATCH: usize = 16;

/// Up to [`T1_FIXED_BATCH`] `W`-word records staged for one hashed and
/// prefetched [`T1Writer`] flush, so a tile kernel closing many short runs
/// pays the width and mode dispatch once per flush and overlaps the table
/// misses of a whole chunk instead of stalling on each record's probe.
///
/// Every record reaches `T1` in staging order exactly as
/// [`T1Writer::push_fixed`] would deliver it, so `T1`'s adaptive bypass sees
/// the same inserts and evictions. Staged records are not yet counted by
/// `T1`: callers [`Self::flush`] before dropping a batch.
#[cfg(test)]
pub(crate) struct T1FixedBatch<const W: usize> {
    /// Staged records; `recs[..len]` are not yet written.
    recs: [[u64; W]; T1_FIXED_BATCH],
    /// Staged record count.
    len: usize,
}

#[cfg(test)]
impl<const W: usize> T1FixedBatch<W> {
    /// Returns an empty batch.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            recs: [[0; W]; T1_FIXED_BATCH],
            len: 0,
        }
    }

    /// Stages `rec`, first flushing a full batch through `w`. With nothing
    /// staged (including right after a flush that turned `w` to bypass) and
    /// `w` in bypass at width `W`, there is no probe to prefetch for, so
    /// `rec` is written once straight into its partition's open pool slot
    /// instead of being copied through the batch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::flush`] does; a refused `rec`
    /// is neither staged nor written and may be retried.
    #[inline]
    pub(crate) fn push(
        &mut self,
        rec: [u64; W],
        w: &mut T1Writer<'_, '_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            w.t1.fixed_batch_calls += 1;
        }
        if self.len == T1_FIXED_BATCH {
            self.flush(w, sink)?;
        }
        if self.len == 0 && w.bypass && W == w.rw {
            return w.append_open_fixed(rec, sink);
        }
        self.recs[self.len] = rec;
        self.len += 1;
        Ok(())
    }

    /// Writes every staged record through `w` in staging order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`T1Writer::push`] does; the refused
    /// record and every later one stay staged, in order, so a retried flush
    /// delivers each record exactly once.
    pub(crate) fn flush(
        &mut self,
        w: &mut T1Writer<'_, '_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            w.t1.fixed_batch_calls += 1;
        }
        let mut done = 0;
        let res = w.push_fixed_batch(&self.recs[..self.len], &mut done, sink);
        self.recs.copy_within(done..self.len, 0);
        self.len -= done;
        res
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
    /// Returns test count of `T1FixedBatch::{push, flush}` calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn fixed_batch_calls(&self) -> usize {
        self.fixed_batch_calls
    }

    /// Returns test count of successful [`T1Writer::push_fixed`] calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn fixed_push_calls(&self) -> usize {
        self.fixed_push_calls.get()
    }

    /// Opens a [`T1Writer`] for one span of appends, hoisting record width,
    /// route width, partition bits, block geometry, and
    /// bypass state; every general push and block rollover it issues polls
    /// `cancel`.
    #[must_use]
    pub(crate) fn writer<'w>(
        &'w mut self,
        cancel: Option<&'w CancellationToken>,
    ) -> T1Writer<'w, 'a> {
        T1Writer {
            rw: self.desc.words(),
            route_words: self.desc.route_words.min(self.desc.key_words),
            pbits: u32::from(self.geo.pbits),
            bypass: self.is_bypass(),
            cancel,
            t1: self,
        }
    }

    /// Prefetches the table lines holding the home slot that
    /// [`Self::push_with_hashes`] probes first for a record whose complete
    /// key image hashes to `full`, and its wrapped successor that a first
    /// collision probes next, so a probe issued a few records later finds
    /// both cached.
    #[inline]
    pub(crate) fn prefetch_home(&self, full: KeyHash) {
        #[cfg(test)]
        self.prefetch_home_calls
            .set(self.prefetch_home_calls.get() + 1);
        let mask = self.geo.cap - 1;
        let rw = self.desc.words();
        let home = full.home(self.geo.cap.trailing_zeros(), 0);
        prefetch_slice_element(self.table_words, home * rw);
        prefetch_slice_element(self.table_words, ((home + 1) & mask) * rw);
    }

    /// Appends `record` in bypass mode into `part`'s pool chain. A block
    /// rollover (`HEAD_EMPTY` or a full open block) polls `cancel` before
    /// taking any block, then links a fresh block, or flushes every chain to
    /// `sink` and retries once when the pool is exhausted, so records reach
    /// the sink as whole partition blocks. A refused `record` is never
    /// written and may be retried.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `cancel` triggers at a rollover,
    /// flushing fails, or the pool remains unable to accept `record`.
    pub(super) fn append_with_flush(
        &mut self,
        part: u32,
        record: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let (threshold, _) = T1::head_step(record.len());
        if self.meta_words[T1_HDR_BYTES / 8 + part as usize] < threshold {
            check_opt_cancel(cancel)?;
        }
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

/// [`T1FixedBatch`] staging, flush retention, and parity with
/// [`T1Writer::push_fixed`] across `T1`'s table-to-bypass transition.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::RecordDesc;
    use crate::engine::t1::{T1BypassPolicy, T1Plan};

    /// Sink keeping every accepted record word in delivery order and refusing
    /// every block while `refuse`.
    struct ToggleSink {
        /// Accepted record words, in delivery order.
        words: Vec<u64>,
        /// Whether every block is refused.
        refuse: bool,
    }

    impl BlockSink for ToggleSink {
        /// Appends `records` unless refusing.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::ResourcesExhausted`] while `refuse`.
        fn flush_block(&mut self, _: u32, records: &[u64], _: usize) -> DataFusionResult<()> {
            if self.refuse {
                return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
            }
            self.words.extend_from_slice(records);
            Ok(())
        }
    }

    /// Six- and seven-word batches over an exhausted bypass pool write each
    /// record straight into its pool slot with nothing staged: a refused
    /// flush and a cancelled block rollover each leave the refused record
    /// unwritten with exact `T1` accounting, and retrying from it delivers
    /// the input exactly once, in order.
    ///
    /// # Panics
    ///
    /// Panics if a `check` assertion fails.
    #[test]
    fn t1_batch_bypass_writes_direct_and_refused_records_retry_once() {
        /// Runs the scenario at record width `W`.
        ///
        /// # Panics
        ///
        /// Panics if setup fails, a refusal or cancellation is not reported,
        /// a record is staged, `T1` accounting drifts, or delivery differs
        /// from the input.
        fn check<const W: usize>() {
            let desc = RecordDesc::try_new(W - 1, 1, &[], None, false).expect("desc");
            let policy = T1BypassPolicy {
                declared_bypass: true,
                ..T1BypassPolicy::default()
            };
            let plan = T1Plan {
                pinned_partition_bits: Some(3),
                policy,
                ..T1Plan::default()
            };
            let mut storage = vec![0_u64; (64 << 10) / 8];
            let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
            let geo = t1.geometry();
            let recs: Vec<[u64; W]> = (0..(geo.nblocks * geo.block_recs) as u64 + 40)
                .map(|i| {
                    let mut rec = [0; W];
                    (rec[0], rec[1], rec[W - 1]) = (7, i, 1);
                    rec
                })
                .collect();
            let mut sink = ToggleSink {
                words: Vec::new(),
                refuse: true,
            };
            let mut batch = T1FixedBatch::new();
            let mut w = t1.writer(None);
            let err = recs
                .iter()
                .position(|&r| batch.push(r, &mut w, &mut sink).is_err());
            let err = err.expect("refusal");
            assert_eq!((t1.buffered, batch.len), (err as u64, 0), "W={W}");
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            sink.refuse = false;
            let res = batch.push(recs[err], &mut t1.writer(Some(&cancelled)), &mut sink);
            assert!(matches!(res, Err(DataFusionError::Execution(_))), "{res:?}");
            assert_eq!((t1.buffered, batch.len), (err as u64, 0), "W={W}");
            assert!(sink.words.is_empty());
            let mut w = t1.writer(None);
            for &rec in &recs[err..] {
                batch.push(rec, &mut w, &mut sink).expect("healed push");
            }
            batch.flush(&mut w, &mut sink).expect("healed flush");
            t1.flush_and_drain(&mut sink).expect("drain");
            assert_eq!((t1.buffered, batch.len), (0, 0));
            assert!(t1.fixed_batch_calls() > 0, "W={W} observes T1FixedBatch");
            assert_eq!(sink.words, recs.concat(), "W={W}");
        }
        check::<6>();
        check::<7>();
    }

    /// Pushes `recs` through [`T1Writer::push_fixed`] (`batched == false`)
    /// or a flushed [`T1FixedBatch`] that stages nothing once `T1` bypasses,
    /// over a fresh table-mode `T1`, returning
    /// the index of the record that turned `T1` to bypass (scalar only), the
    /// bypass state, flush count, buffered records, and delivered words.
    ///
    /// # Panics
    ///
    /// Panics if `T1` fails to open, a push, flush, or drain fails, or a
    /// batched record is staged after `T1` turns to bypass.
    fn run_table_to_bypass(
        recs: &[[u64; 4]],
        batched: bool,
    ) -> (Option<usize>, (bool, u64, u64), Vec<u64>) {
        let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
        let plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        };
        let mut storage = vec![0_u64; (256 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
        let mut sink = ToggleSink {
            words: Vec::new(),
            refuse: false,
        };
        let (mut w, mut batch, mut turned) = (t1.writer(None), T1FixedBatch::new(), None);
        for (i, &rec) in recs.iter().enumerate() {
            if batched {
                batch.push(rec, &mut w, &mut sink).expect("batch push");
                assert!(!w.bypass || batch.len == 0, "nothing staged in bypass");
            } else {
                w.push_fixed(rec, &mut sink).expect("push");
                turned = turned.or(w.bypass.then_some(i));
            }
        }
        batch.flush(&mut w, &mut sink).expect("flush");
        let state = (t1.is_bypass(), t1.flushes(), t1.buffered);
        t1.flush_and_drain(&mut sink).expect("drain");
        (turned, state, sink.words)
    }

    /// Hot keys whose implicit counts start at `i64::MAX` wrap as they fold
    /// in table mode, then a unique flood turns `T1` to bypass partway
    /// through a [`T1_FIXED_BATCH`] chunk with records still trailing it;
    /// the batched flush delivers exactly the scalar words, mode, flushes,
    /// and buffered count.
    ///
    /// # Panics
    ///
    /// Panics if the transition lands on a chunk's last record, no count
    /// wraps, or the batched and scalar runs differ.
    #[test]
    fn t1_batch_matches_scalar_across_mid_chunk_bypass_and_count_overflow() {
        let max = i64::MAX.cast_unsigned();
        let hot = (0..64_u64).map(|i| [i % 4, 1, 2, max]);
        let flood = (0..20_000_u64).map(|i| {
            let k = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            [k, k.rotate_left(7), k.rotate_left(14), max - i % 3]
        });
        let recs: Vec<[u64; 4]> = hot.chain(flood).collect();
        let (turned, scalar, words) = run_table_to_bypass(&recs, false);
        let turned = turned.expect("the unique flood turns T1 to bypass");
        assert_ne!(turned % T1_FIXED_BATCH, T1_FIXED_BATCH - 1, "mid-chunk");
        assert!(turned + T1_FIXED_BATCH < recs.len(), "records trail it");
        assert!(scalar.0, "T1 ends in bypass");
        assert!(
            words
                .as_chunks::<4>()
                .0
                .iter()
                .any(|r| r[1..3] == [1, 2] && r[3] >> 63 == 1),
            "a hot count wraps past i64::MAX"
        );
        let (_, batched, batched_words) = run_table_to_bypass(&recs, true);
        assert_eq!(batched, scalar);
        assert_eq!(batched_words, words);
    }

    /// Builds a deterministic `W`-word record with `W - 1` key words (non-routing
    /// words strongly derived from `k`) and trailing count `1`.
    ///
    /// # Panics
    ///
    /// Panics if `W < 3` or a shift count exceeds `u32::MAX`.
    #[inline]
    fn make_stream_rec<const W: usize>(k: u64) -> [u64; W] {
        let mut rec = [1_u64; W];
        rec[0] = k;
        rec[1] = k.rotate_left(13) ^ 0x517c_c1b7_2722_0a95;
        for (j, word) in rec[2..W - 1].iter_mut().enumerate() {
            *word = k.rotate_left(7 * u32::try_from(j + 1).expect("j")) ^ ((j as u64) + 1);
        }
        rec
    }

    /// Streams `start..total` records of width `W` through real `BlockStore`
    /// checkpoints, proving exact 1-to-1 delivery via a bounded bitmap
    /// inverting `r[0]` with `0xf1de_83e1_9937_733d` (rejecting out-of-range,
    /// duplicate, and missing indices) plus full-word and routing checks.
    ///
    /// # Panics
    ///
    /// Panics if any index is out of range, duplicated, missing, misrouted,
    /// word-corrupted, or if memory leaks after dropping `BlockStore`.
    fn stream_width_checkpoints<const W: usize>(
        t1: &mut T1<'_>,
        pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
        route_words: usize,
        start: u64,
        total: u64,
    ) {
        use crate::engine::block_store::BlockStore;
        use crate::engine::owner::PartitionInput as _;
        use crate::resources::memory::TrackedReservation;
        use std::ops::ControlFlow;

        const CHUNK: u64 = 1_000_000;
        const INV_PHI: u64 = 0xf1de_83e1_9937_733d;
        let geo = t1.geometry();
        let pbits = u32::from(geo.pbits);
        let mut seen = vec![0_u64; usize::try_from(CHUNK.div_ceil(64)).expect("bitmap")];
        let mut i = start;
        while i < total {
            let end = total.min(i + CHUNK);
            let span = end - i;
            let words = usize::try_from(span.div_ceil(64)).expect("words");
            seen[..words].fill(0);
            let res = TrackedReservation::new("stream", pool);
            let mut store = BlockStore::new(geo.parts, W, res).expect("store");
            let mut w = t1.writer(None);
            for idx in i..end {
                let k = idx.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                w.push_fixed(make_stream_rec::<W>(k), &mut store)
                    .expect("stream push");
            }
            t1.flush_and_drain(&mut store).expect("checkpoint drain");
            for p in 0..u32::try_from(geo.parts).expect("parts") {
                let mut visit = |slice: &[u64]| {
                    for r in slice.as_chunks::<W>().0 {
                        assert_eq!(KeyHash::of(&r[..route_words]).partition(pbits), p);
                        assert_eq!(*r, make_stream_rec::<W>(r[0]), "W={W} word corruption");
                        assert_eq!(r[W - 1], 1, "W={W} count word");
                        let idx = r[0].wrapping_mul(INV_PHI);
                        assert!(idx >= i && idx < end, "W={W} out-of-range idx={idx}");
                        let rel = usize::try_from(idx - i).expect("rel");
                        let bit = 1_u64 << (rel % 64);
                        assert_eq!(seen[rel / 64] & bit, 0, "W={W} duplicate idx={idx}");
                        seen[rel / 64] |= bit;
                    }
                    Ok(ControlFlow::Continue(()))
                };
                store.visit_partition(p, &mut visit).expect("visit");
            }
            let full_words = usize::try_from(span / 64).expect("full");
            assert!(
                seen[..full_words].iter().all(|&w| w == u64::MAX),
                "W={W} missing index in {i}..{end}"
            );
            let rem = span % 64;
            if rem > 0 {
                assert_eq!(
                    seen[full_words],
                    (1_u64 << rem) - 1,
                    "W={W} missing tail index in {i}..{end}"
                );
            }
            drop(store);
            assert_eq!(pool.reserved(), 0, "W={W} checkpoint leaked");
            i = end;
        }
    }

    /// Drives one width `W` through an exact-record `BlockStore` parity phase
    /// (with duplicate hot keys, held-to-bypass transition, zero-alloc bypass
    /// check, and metadata-word check) followed by `total` records streamed in
    /// bounded `BlockStore` checkpoints verifying every word of every record.
    ///
    /// # Panics
    ///
    /// Panics if any routing, record-word, allocation, metadata, or leak check fails.
    fn run_stream_width<const W: usize>(total: u64, route_words: usize) {
        use crate::engine::SlotKind;
        use crate::engine::block_store::BlockStore;
        use crate::engine::owner::PartitionInput as _;
        use crate::fused::test_support::count_thread_allocations;
        use crate::resources::memory::TrackedReservation;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use std::collections::BTreeMap;
        use std::ops::ControlFlow;
        use std::sync::Arc;

        let desc = RecordDesc::try_new(W - 1, route_words, &[SlotKind::Count], Some(0), false)
            .expect("desc");
        let plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 256,
            ..T1Plan::default()
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
        let geo = t1.geometry();
        // Exactly one u64 packed head word per partition (zero extra metadata words).
        assert_eq!(
            geo.table_off,
            (T1_HDR_BYTES + 12 * geo.parts + 4 * geo.reserved_blocks + 7) & !7
        );
        let pbits = u32::from(geo.pbits);

        let mut model: BTreeMap<[u64; W], u64> = BTreeMap::new();
        let res = TrackedReservation::new("parity", &pool);
        let mut store = BlockStore::new(geo.parts, W, res).expect("store");
        let mut w = t1.writer(None);
        for i in 0..16_384_u64 {
            let k = if i < 4_096 {
                i % 32
            } else {
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            };
            let rec = make_stream_rec::<W>(k);
            let mut key = rec;
            key[W - 1] = 0;
            *model.entry(key).or_insert(0) += 1;
            w.push_fixed(rec, &mut store).expect("phase A push");
        }
        assert!(t1.is_bypass(), "W={W} transitions to bypass");
        assert!(t1.flushes() > 0, "W={W} exhausts pool");
        assert_eq!(t1.fixed_batch_calls(), 0, "W={W} never stages T1FixedBatch");
        t1.flush_and_drain(&mut store).expect("drain phase A");
        let mut got: BTreeMap<[u64; W], u64> = BTreeMap::new();
        for p in 0..u32::try_from(geo.parts).expect("parts") {
            let mut visit = |slice: &[u64]| {
                for r in slice.as_chunks::<W>().0 {
                    assert_eq!(KeyHash::of(&r[..route_words]).partition(pbits), p);
                    let mut key = *r;
                    key[W - 1] = 0;
                    *got.entry(key).or_insert(0) += r[W - 1];
                }
                Ok(ControlFlow::Continue(()))
            };
            store.visit_partition(p, &mut visit).expect("visit");
        }
        assert_eq!(got, model, "W={W} exact full-record parity");
        drop(store);
        assert_eq!(pool.reserved(), 0, "W={W} phase A leaked");

        let res = TrackedReservation::new("alloc", &pool);
        let mut store = BlockStore::new(geo.parts, W, res).expect("store");
        let (pushed, allocs) = count_thread_allocations(|| {
            let mut w = t1.writer(None);
            for i in 0..64_u64 {
                w.push_fixed(make_stream_rec::<W>(i.wrapping_add(1 << 40)), &mut store)?;
            }
            Ok::<(), DataFusionError>(())
        });
        pushed.expect("alloc push");
        assert_eq!(allocs, 0, "W={W} steady bypass must not allocate");
        t1.flush_and_drain(&mut store).expect("drain phase B");
        drop(store);
        assert_eq!(pool.reserved(), 0, "W={W} phase B leaked");

        stream_width_checkpoints::<W>(&mut t1, &pool, route_words, 16_384, total);
    }

    /// Verifies exact full/partial block decoding, failed-init non-publication,
    /// and oversized pool-offset rejection on the packed write head.
    ///
    /// # Panics
    ///
    /// Panics if any head-decode, visit, flush, or error assertion fails.
    fn verify_block_boundaries_and_failed_init() {
        use crate::engine::t1::T1View;
        use crate::engine::t1::tests::bypass_plan_8_parts;
        use std::ops::ControlFlow;

        let desc = RecordDesc::try_new(2, 1, &[], None, false).expect("desc");
        let plan = bypass_plan_8_parts();
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
        let brecs = t1.geometry().block_recs;
        let part = KeyHash::of(&[7]).partition(3);
        let cancel = CancellationToken::new();
        for want_recs in [1, brecs - 1, brecs, brecs + 1, 2 * brecs] {
            let mut st = vec![0_u64; (64 << 10) / 8];
            let mut t = T1::try_open(&mut st, &desc, plan).expect("open");
            let mut sink = ToggleSink {
                words: Vec::new(),
                refuse: false,
            };
            let mut w = t.writer(None);
            for i in 0..want_recs as u64 {
                w.push_fixed([7, i, 1], &mut sink).expect("push");
            }
            let head = t.meta_words[T1_HDR_BYTES / 8 + part as usize];
            let want_block = u32::try_from((want_recs - 1) / brecs).expect("block");
            let want_used = (want_recs - 1) % brecs + 1;
            assert_eq!(
                T1::decode_head(head, t.geometry().block_words, 3),
                (want_block, want_used),
                "decode_head want_recs={want_recs}"
            );
            let state = t.suspend();
            let view = T1View::from_state(&st, &desc, &state).expect("view");
            let mut poll = crate::engine::topk::CancelPoll::new(&cancel);
            assert_eq!(
                view.chain_records(part, &mut poll).expect("chain"),
                want_recs,
                "want_recs={want_recs}"
            );
            let mut seen = Vec::new();
            let _ = view
                .visit_chain(part, &mut || Ok(()), &mut |slice| {
                    seen.extend_from_slice(slice);
                    Ok(ControlFlow::Continue(()))
                })
                .expect("visit");
            assert_eq!(seen.len(), want_recs * 3, "visit len want_recs={want_recs}");
            let mut t = T1::resume(&mut st, &desc, state).expect("resume");
            t.flush_and_drain(&mut sink).expect("drain");
            assert_eq!(sink.words, seen, "flush matches visit for {want_recs}");
            assert_eq!(sink.words.len(), want_recs * 3);
        }

        let mut pool = t1.pool_ref();
        let err = pool.try_append_with(3, part, |slot| {
            slot.copy_from_slice(&[7, 99, 1]);
            Err(DataFusionError::Execution("init boom".to_owned()))
        });
        assert!(err.is_err());
        assert_eq!(t1.buffered, 0);
        let mut sink = ToggleSink {
            words: Vec::new(),
            refuse: false,
        };
        t1.flush_and_drain(&mut sink)
            .expect("drain after failed init");
        assert!(sink.words.is_empty(), "failed init must not publish slot");

        // Must specifically hit packed-offset validation (not backing-slice length).
        let mut bad_state = t1.suspend();
        bad_state.geo.nblocks = usize::from(u16::MAX) + 1;
        bad_state.geo.block_words = usize::from(u16::MAX) + 1;
        let Err(err) = T1::resume(&mut storage, &desc, bad_state) else {
            panic!("oversized pool must fail");
        };
        assert!(
            err.to_string().contains("32-bit packed head offset"),
            "unexpected error: {err}"
        );
    }

    /// Streams 100,000,000 records across mixed widths `3..=8` through real
    /// `BlockStore` + `TrackedReservation`, verifying full-record parity,
    /// route-prefix partitioning, zero steady-state allocations, bypass
    /// transitions, full/partial block decoding, failed-init non-publication,
    /// and 32-bit pool offset rejection.
    ///
    /// # Panics
    ///
    /// Panics if any invariant, boundary, or parity assertion fails.
    #[test]
    fn radix_direct_append_100m_mixed_widths() {
        verify_block_boundaries_and_failed_init();
        let base = 100_000_000_u64 / 6;
        let rem = 100_000_000_u64 % 6;
        run_stream_width::<3>(base + rem, 1);
        run_stream_width::<4>(base, 1);
        run_stream_width::<5>(base, 2);
        run_stream_width::<6>(base, 2);
        run_stream_width::<7>(base, 3);
        run_stream_width::<8>(base, 3);
    }

    /// Verifies `CompactCountWriter::push_all` calls `T1::prefetch_home` once
    /// per remaining held candidate (normal and resumed) and zero times in
    /// bypass mode.
    ///
    /// # Panics
    ///
    /// Panics if prefetch counts diverge from remaining held candidates.
    #[test]
    fn compact_writer_push_all_prefetches_once_per_held_candidate() {
        let desc = RecordDesc::try_new(3, 2, &[], None, false).expect("desc");
        let recs: Vec<[u64; 4]> = (0..10_u64).map(|i| [i + 1, i + 100, 1, 0]).collect();
        let mut sink = ToggleSink {
            words: Vec::new(),
            refuse: false,
        };
        let held_plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 256,
            ..T1Plan::default()
        };
        let mut st = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut st, &desc, held_plan).expect("open held");
        let mut done = 0;
        CompactCountWriter::open(&mut t1)
            .push_all(&recs, &mut done, &mut sink, None)
            .expect("push_all held");
        assert_eq!((done, t1.prefetch_home_calls()), (10, 10), "normal");

        let mut st = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut st, &desc, held_plan).expect("open resumed");
        let mut done = 4;
        CompactCountWriter::open(&mut t1)
            .push_all(&recs, &mut done, &mut sink, None)
            .expect("push_all resumed");
        assert_eq!((done, t1.prefetch_home_calls()), (10, 6), "resumed");

        let mut st = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(
            &mut st,
            &desc,
            crate::engine::t1::tests::bypass_plan_8_parts(),
        )
        .expect("open bypass");
        let mut done = 0;
        CompactCountWriter::open(&mut t1)
            .push_all(&recs, &mut done, &mut sink, None)
            .expect("push_all bypass");
        assert_eq!((done, t1.prefetch_home_calls()), (10, 0), "bypass");
    }
}
