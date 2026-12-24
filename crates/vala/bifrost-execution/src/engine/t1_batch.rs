//! Batch and fixed-width helpers for [`T1`], separated to keep `t1.rs` compact.

use std::sync::atomic::AtomicBool;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use super::fold_record;
use super::t1::{BlockSink, T1, T1PoolRef, check_opt_cancel};
use crate::storage::dictionary::key::{KeyHash, route_and_full};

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

/// Returns the partition `rec` routes to by hashing its leading `route_words`
/// words through constant-width arms for one- to five-word routes so the hash
/// inlines into each bypass append.
///
/// # Panics
///
/// Panics if `rec` holds fewer than `route_words` words.
#[inline]
fn route_part_with(route_words: usize, pbits: u32, rec: &[u64]) -> u32 {
    let hash = match route_words {
        1 => KeyHash::of(&rec[..1]),
        2 => KeyHash::of(&rec[..2]),
        3 => KeyHash::of(&rec[..3]),
        4 => KeyHash::of(&rec[..4]),
        5 => KeyHash::of(&rec[..5]),
        n => KeyHash::of(&rec[..n]),
    };
    hash.partition(pbits)
}

impl T1PoolRef<'_> {
    /// Reserves and publishes one infallible `rw`-word slot in `part`'s chain,
    /// polling atomic `cancel` and linking a fresh block via [`Self::take_block`]
    /// when needed; returns `Ok(None)` if the pool is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is set before a
    /// spare block is linked.
    #[inline]
    fn reserve_infallible(
        &mut self,
        part: u32,
        rw: usize,
        cancel: Option<&AtomicBool>,
    ) -> DataFusionResult<Option<usize>> {
        let head = self.heads[part as usize];
        let (advanced, off) = if let Some(slot) = T1::advance_head(head, rw) {
            slot
        } else {
            let Some((fresh, next_nb)) = self.take_block(
                part,
                head,
                *self.next_block,
                self.geo.nblocks,
                self.geo.block_words,
                cancel,
            )?
            else {
                return Ok(None);
            };
            *self.next_block = next_nb;
            let Some(slot) = T1::advance_head(fresh, rw) else {
                return Ok(None);
            };
            slot
        };
        self.heads[part as usize] = advanced;
        *self.buffered += 1;
        Ok(Some(off))
    }

    /// Appends `src` (`N` compile-time-constant words) to `part`'s block chain
    /// as a constant-length copy, polling atomic `cancel` before linking any
    /// spare block.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` triggers at rollover.
    ///
    /// # Panics
    ///
    /// Panics if `src` holds fewer than `N` words.
    #[inline]
    fn try_append_fixed<const N: usize>(
        &mut self,
        part: u32,
        src: &[u64],
        cancel: Option<&AtomicBool>,
    ) -> DataFusionResult<bool> {
        let Some(off) = self.reserve_infallible(part, N, cancel)? else {
            return Ok(false);
        };
        self.pool_words[off..off + N].copy_from_slice(&src[..N]);
        Ok(true)
    }

    /// Appends `src` (`rw` runtime words) to `part`'s block chain, polling
    /// atomic `cancel` before linking any spare block.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` triggers at rollover.
    #[inline]
    fn try_append_dyn(
        &mut self,
        rw: usize,
        part: u32,
        src: &[u64],
        cancel: Option<&AtomicBool>,
    ) -> DataFusionResult<bool> {
        let Some(off) = self.reserve_infallible(part, rw, cancel)? else {
            return Ok(false);
        };
        copy_t1_words(&mut self.pool_words[off..off + rw], &src[..rw]);
        Ok(true)
    }

    /// Appends `src` (`rw` words) to `part`'s block chain; returns `Ok(false)`
    /// if the pool is full or `Err` if atomic `cancel` triggers at rollover.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` triggers at rollover.
    #[inline]
    pub(super) fn try_append(
        &mut self,
        rw: usize,
        part: u32,
        src: &[u64],
        cancel: Option<&AtomicBool>,
    ) -> DataFusionResult<bool> {
        match rw {
            2 => self.try_append_fixed::<2>(part, src, cancel),
            3 => self.try_append_fixed::<3>(part, src, cancel),
            4 => self.try_append_fixed::<4>(part, src, cancel),
            5 => self.try_append_fixed::<5>(part, src, cancel),
            6 => self.try_append_fixed::<6>(part, src, cancel),
            7 => self.try_append_fixed::<7>(part, src, cancel),
            8 => self.try_append_fixed::<8>(part, src, cancel),
            _ => self.try_append_dyn(rw, part, src, cancel),
        }
    }

    /// Initializes and appends one distinct accumulator directly into `part`'s
    /// pool slot, publishing head, links, cursor, and count only after `init`
    /// succeeds; returns `Ok(false)` if the pool is full.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if initializing the distinct accumulator
    /// fails.
    pub(super) fn try_append_with(
        &mut self,
        rw: usize,
        part: u32,
        init: impl FnOnce(&mut [u64]) -> DataFusionResult<()>,
    ) -> DataFusionResult<bool> {
        let head = self.heads[part as usize];
        if let Some((advanced, off)) = T1::advance_head(head, rw) {
            init(&mut self.pool_words[off..off + rw])?;
            self.heads[part as usize] = advanced;
            *self.buffered += 1;
            return Ok(true);
        }
        let nb = *self.next_block;
        let nb_usize = nb as usize;
        if nb_usize >= self.geo.nblocks {
            return Ok(false);
        }
        let off = nb_usize * self.geo.block_words;
        init(&mut self.pool_words[off..off + rw])?;
        let Some((fresh, next_nb)) =
            self.take_block(part, head, nb, self.geo.nblocks, self.geo.block_words, None)?
        else {
            return Ok(false);
        };
        let Some((advanced, _)) = T1::advance_head(fresh, rw) else {
            return Ok(false);
        };
        *self.next_block = next_nb;
        self.heads[part as usize] = advanced;
        *self.buffered += 1;
        Ok(true)
    }
}

/// Loop-scoped, width-independent bypass appender borrowing [`T1`]'s partition
/// pool state once and settling local block-cursor and record-count updates at
/// flush boundaries and scope exit.
///
/// Fast reservations check the packed head against the hoisted `threshold`,
/// advance the head by `delta`, increment `appended`, and return the
/// pool-relative word offset for an immediate infallible destination write.
/// Block acquisition, cancellation polling, and pool flushes stay out of line
/// in cold paths.
pub(super) struct T1Appender<'w> {
    /// Borrowed disjoint view of `T1`'s heads, links, pool storage, and counters.
    pub(super) pool: T1PoolRef<'w>,
    /// Packed-head minimum (`rw << 32`) required for a fast reservation hit.
    threshold: u64,
    /// Packed-head wrapping step (`rw - (rw << 32)`) applied on each hit.
    delta: u64,
    /// Accepted records buffered since the last settlement into `pool.buffered`.
    appended: u64,
    /// Record width in `u64` words (`desc.words()`).
    rw: usize,
    /// Words per pool block (`geo.block_words`).
    block_words: usize,
    /// Admitted pool block capacity (`geo.nblocks`).
    nblocks: usize,
    /// Local unlinked block cursor settled into `pool.next_block` by [`Self::finish`].
    next_block: u32,
    /// Borrowed worker-local atomic cancellation flag polled on cold rollovers/flushes.
    cancel: Option<&'w AtomicBool>,
}

impl T1Appender<'_> {
    /// Reserves one `rw`-word slot in `part`'s currently open pool block,
    /// returning its pool-relative word offset; returns `None` without
    /// mutating any state when the partition head is empty or full.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts`.
    #[inline]
    fn reserve_fast(&mut self, part: u32) -> Option<usize> {
        let head = &mut self.pool.heads[part as usize];
        let h = *head;
        if h < self.threshold {
            return None;
        }
        let off = T1::head_offset(h);
        *head = h.wrapping_add(self.delta);
        self.appended += 1;
        Some(off)
    }

    /// Cold block-acquisition path: polls atomic cancellation, returns
    /// `Ok(true)` if `part` already has room or a spare block was linked, or
    /// `Ok(false)` when the physical block pool is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `self.cancel` is set.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts`.
    #[cold]
    #[inline(never)]
    fn ensure(&mut self, part: u32) -> DataFusionResult<bool> {
        check_opt_cancel(self.cancel)?;
        let h = self.pool.heads[part as usize];
        if h >= self.threshold {
            return Ok(true);
        }
        let Some((fresh, next_nb)) = self.pool.take_block(
            part,
            h,
            self.next_block,
            self.nblocks,
            self.block_words,
            self.cancel,
        )?
        else {
            return Ok(false);
        };
        self.pool.heads[part as usize] = fresh;
        self.next_block = next_nb;
        Ok(true)
    }

    /// Cold reservation miss path: links a spare block via [`Self::ensure`],
    /// or settles local counters, flushes the pool to `sink` once, refreshes
    /// the local block cursor before propagating any error, and retries block
    /// acquisition once.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, sink failure, or a pool
    /// still exhausted after flushing.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts`.
    #[cold]
    #[inline(never)]
    fn reserve_cold(&mut self, part: u32, sink: &mut impl BlockSink) -> DataFusionResult<usize> {
        if !self.ensure(part)? {
            self.finish();
            let flush_res = self.pool.flush_pool(self.rw, sink, self.cancel);
            self.next_block = *self.pool.next_block;
            flush_res?;
            if !self.ensure(part)? {
                return Err(DataFusionError::ResourcesExhausted(
                    "T1 block pool exhausted even after flush".to_owned(),
                ));
            }
        }
        self.reserve_fast(part).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "T1 block pool exhausted even after flush".to_owned(),
            )
        })
    }

    /// Reserves one `rw`-word slot in `part`, returning its pool-relative word
    /// offset for an immediate infallible destination write.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, sink failure, or a pool
    /// still exhausted after one flush.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts`.
    #[inline]
    pub(super) fn reserve(
        &mut self,
        part: u32,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<usize> {
        match self.reserve_fast(part) {
            Some(off) => Ok(off),
            None => self.reserve_cold(part, sink),
        }
    }

    /// Reserves one compile-time `RW`-word slot (`RW == self.rw`) in `part`'s
    /// pool chain and returns an exclusive mutable reference to the
    /// destination words without clearing or copying them.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `RW != self.rw` (before reservation) or
    /// as [`Self::reserve`] does; a refused reservation never advances the
    /// head or returns a destination borrow.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts`.
    #[inline]
    fn open_slot_fixed<const RW: usize>(
        &mut self,
        part: u32,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<&mut [u64; RW]> {
        if RW != self.rw {
            return Err(T1::wrong_record_len_err(RW, self.rw));
        }
        let off = self.reserve(part, sink)?;
        let slot: &mut [u64; RW] = (&mut self.pool.pool_words[off..off + RW])
            .try_into()
            .expect("reserved pool slice has exact length RW");
        Ok(slot)
    }

    /// Reserves and writes a compile-time `W`-word record (`W == self.rw`)
    /// into `part`'s pool slot through [`Self::open_slot_fixed`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `W != self.rw` or as [`Self::reserve`]
    /// does; a refused record is never written and may be retried.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts`.
    #[inline]
    pub(super) fn append_fixed<const W: usize>(
        &mut self,
        part: u32,
        record: &[u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let dst = self.open_slot_fixed::<W>(part, sink)?;
        dst.copy_from_slice(record);
        Ok(())
    }

    /// Reserves and writes a runtime-width `record` (`record.len() == self.rw`)
    /// directly into `part`'s pool slot via [`copy_t1_words`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::reserve`] does; a refused record
    /// is never written and may be retried.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts` or `record.len() != self.rw`.
    #[inline]
    pub(super) fn append(
        &mut self,
        part: u32,
        record: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let off = self.reserve(part, sink)?;
        copy_t1_words(&mut self.pool.pool_words[off..off + self.rw], record);
        Ok(())
    }

    /// Commits the local block cursor and accepted record count into the
    /// borrowed `T1` header counters and clears `self.appended`. Idempotent.
    #[inline]
    pub(super) fn finish(&mut self) {
        *self.pool.next_block = self.next_block;
        *self.pool.buffered += self.appended;
        #[cfg(test)]
        self.pool
            .appender_records
            .set(self.pool.appender_records.get() + self.appended);
        self.appended = 0;
    }
}

/// Settles local block cursor and accepted count into `T1` on every scope exit
/// (normal return, early return, or `?` error propagation).
impl Drop for T1Appender<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Route a [`T1Writer`] takes into [`T1`].
enum T1Route<'w, 'a> {
    /// `T1` still probes; records go through held-table lookup/folding until
    /// adaptive bypass triggers.
    Held(&'w mut T1<'a>),
    /// `T1` is in append-only bypass mode; records write straight through the
    /// retained [`T1Appender`].
    Bypass(T1Appender<'w>),
}

/// Span-scoped writer over one [`T1`] ([`T1::writer`]) owning the single
/// held-to-bypass route transition and retained [`T1Appender`].
///
/// While held, records probe and fold inside `T1`; once `T1` enters bypass
/// (either at open or mid-loop), the writer retains one [`T1Appender`] for the
/// remainder of the span, avoiding per-record pool-view construction and
/// header counter updates. Dropping the writer settles all locally buffered
/// bypass counters into `T1`.
pub(crate) struct T1Writer<'w, 'a> {
    /// Active `T1` route; `None` only transiently inside the infallible
    /// held-to-bypass handoff.
    route: Option<T1Route<'w, 'a>>,
    /// Worker-local atomic cancellation flag polled on cold rollovers, drains,
    /// and flushes.
    cancel: Option<&'w AtomicBool>,
    /// Record width in words (`desc.words()`).
    rw: usize,
    /// Complete canonical key width in words (`desc.key_words`), including any
    /// separate string-null word.
    key_words: usize,
    /// Leading key words hashed for partition routing.
    route_words: usize,
    /// Partition exponent (`geo.pbits`).
    pbits: u32,
}

/// Record width that no `T1` record has: a loop monomorphized at
/// [`T1Writer::push_lifted`]`::<UNLIFTED>` keeps every record on the general
/// runtime-width [`T1Writer::push`].
pub(crate) const UNLIFTED: usize = 0;

impl<'w, 'a> T1Writer<'w, 'a> {
    /// Moves a held `&mut T1` route into a retained [`T1Appender`] once `T1`
    /// has transitioned to bypass mode.
    #[cold]
    #[inline(never)]
    fn transition_to_bypass(&mut self) {
        if let Some(T1Route::Held(t1)) = self.route.take() {
            self.route = Some(T1Route::Bypass(t1.appender(self.cancel)));
        }
    }

    /// Returns whether this writer is currently appending through the retained
    /// [`T1Appender`].
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_bypass(&self) -> bool {
        matches!(self.route, Some(T1Route::Bypass(_)))
    }

    /// Returns `T1`'s currently committed `(next_block, buffered)` header
    /// counters before this writer settles its active bypass segment.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn committed_counters(&self) -> (u32, u64) {
        match self.route.as_ref() {
            Some(T1Route::Held(t1)) => (t1.next_block, t1.buffered),
            Some(T1Route::Bypass(app)) => (*app.pool.next_block, *app.pool.buffered),
            None => (0, 0),
        }
    }

    /// Records one successful [`Self::push_fixed`] call in test builds.
    #[cfg(test)]
    #[inline]
    fn note_fixed_push(&self) {
        match self.route.as_ref() {
            Some(T1Route::Held(t1)) => t1.fixed_push_calls.set(t1.fixed_push_calls.get() + 1),
            Some(T1Route::Bypass(app)) => app
                .pool
                .fixed_push_calls
                .set(app.pool.fixed_push_calls.get() + 1),
            None => {}
        }
    }

    /// Pushes one `rec` exactly as [`T1::push_cancellable`] would.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on a width mismatch, cancellation, fold
    /// overflow, `sink` failure, or a pool still full after flushing; a
    /// refused record is not written and may be retried.
    #[inline]
    pub(crate) fn push(&mut self, rec: &[u64], sink: &mut impl BlockSink) -> DataFusionResult<()> {
        if rec.len() != self.rw {
            return Err(T1::wrong_record_len_err(rec.len(), self.rw));
        }
        match self.route.as_mut() {
            Some(T1Route::Bypass(app)) => {
                let part = route_part_with(self.route_words, self.pbits, rec);
                app.append(part, rec, sink)
            }
            Some(T1Route::Held(_)) => self.push_held_dyn(rec, sink),
            None => Err(DataFusionError::Internal(
                "T1 writer has no active route".to_owned(),
            )),
        }
    }

    /// Shared held-route push: inserts or folds `rec` in the table, or
    /// transitions `self.route` to the retained [`T1Appender`] on adaptive
    /// bypass and returns `Ok(Some(part))` so the caller appends `rec` once.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
    #[inline(never)]
    fn push_held_or_transition(
        &mut self,
        rec: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<Option<u32>> {
        let Some(T1Route::Held(t1)) = self.route.as_mut() else {
            return Err(DataFusionError::Internal(
                "T1 writer has no active route".to_owned(),
            ));
        };
        let (route_hash, full_hash) =
            route_and_full(&rec[..t1.desc.key_words], t1.desc.route_words);
        let transitioned =
            t1.push_held_with_hashes(rec, route_hash, full_hash, sink, self.cancel)?;
        if transitioned.is_some() {
            self.transition_to_bypass();
        }
        Ok(transitioned)
    }

    /// Held-route runtime-width push; switches to the retained [`T1Appender`]
    /// immediately on adaptive bypass transition and appends the triggering
    /// record once through it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
    #[inline(never)]
    fn push_held_dyn(&mut self, rec: &[u64], sink: &mut impl BlockSink) -> DataFusionResult<()> {
        if let Some(part) = self.push_held_or_transition(rec, sink)?
            && let Some(T1Route::Bypass(app)) = self.route.as_mut()
        {
            return app.append(part, rec, sink);
        }
        Ok(())
    }

    /// Pushes `[arg, 0, 1]` for every `args` word: direct slot writes through
    /// the retained [`T1Appender`] in 3-word bypass mode, otherwise
    /// [`T1::push_fixed_3_held`]'s hoisted probe, transitioning any remaining
    /// argument suffix directly onto the retained appender.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
    pub(crate) fn push_args3(
        &mut self,
        args: &[u64],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if args.is_empty() {
            return Ok(());
        }
        let mut tail = args;
        if let Some(T1Route::Held(t1)) = self.route.as_mut() {
            let consumed = t1.push_fixed_3_held(args, sink, self.cancel)?;
            if consumed == args.len() {
                return Ok(());
            }
            self.transition_to_bypass();
            tail = &args[consumed..];
        }
        if self.rw == 3
            && let Some(T1Route::Bypass(app)) = self.route.as_mut()
        {
            let route_words = self.route_words;
            let pbits = self.pbits;
            for &arg in tail {
                let rec = [arg, 0, 1];
                let part = route_part_with(route_words, pbits, &rec);
                app.append_fixed(part, &rec, sink)?;
                #[cfg(test)]
                app.pool
                    .fixed_push_calls
                    .set(app.pool.fixed_push_calls.get() + 1);
            }
            return Ok(());
        }
        for &arg in tail {
            self.push(&[arg, 0, 1], sink)?;
        }
        Ok(())
    }

    /// Returns the leading key-word count hashed for partition routing.
    #[inline]
    #[must_use]
    pub(crate) const fn route_words(&self) -> usize {
        self.route_words
    }

    /// Validates compile-time `(RW, KW)` against this writer's descriptor
    /// before any slot reservation or mutation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `RW != self.rw`, `KW != self.key_words`,
    /// `KW < self.route_words`, or `KW > RW`.
    #[inline]
    fn validate_fixed_widths<const RW: usize, const KW: usize>(&self) -> DataFusionResult<()> {
        if RW != self.rw {
            return Err(T1::wrong_record_len_err(RW, self.rw));
        }
        if KW != self.key_words || KW < self.route_words || KW > RW {
            return Err(DataFusionError::Internal(format!(
                "T1 emit_fixed key width {KW} incompatible with descriptor \
                 key_words={} route_words={} record_words={}",
                self.key_words, self.route_words, self.rw
            )));
        }
        Ok(())
    }

    /// Validates the closed counted-emitter width contract `(5, 3) | (6, 4) | (7, 5)`,
    /// descriptor `(RW, KW, ROUTE_WORDS)` equality, and active route once before a
    /// tile loop, returning a loop-scoped [`FixedLayoutEmitter`] borrowing `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] before any reservation or mutation if
    /// `(RW, KW)` is not one of `(5, 3)`, `(6, 4)`, or `(7, 5)`, or if
    /// `RW != self.rw`, `KW != self.key_words`, `ROUTE_WORDS != self.route_words`,
    /// `ROUTE_WORDS > KW`, `KW > RW`, or the writer has no active route.
    #[inline]
    pub(crate) fn open_fixed_emitter<const RW: usize, const KW: usize, const ROUTE_WORDS: usize>(
        &mut self,
    ) -> DataFusionResult<FixedLayoutEmitter<'_, 'w, 'a, RW, KW, ROUTE_WORDS>> {
        if !matches!((RW, KW), (5, 3) | (6, 4) | (7, 5)) {
            return Err(DataFusionError::Internal(format!(
                "unsupported T1 counted emitter widths RW={RW} KW={KW}"
            )));
        }
        self.validate_fixed_widths::<RW, KW>()?;
        if ROUTE_WORDS != self.route_words {
            return Err(DataFusionError::Internal(format!(
                "T1 fixed emitter route_words {ROUTE_WORDS} does not match descriptor route_words={}",
                self.route_words
            )));
        }
        if self.route.is_none() {
            return Err(DataFusionError::Internal(
                "T1 writer has no active route".to_owned(),
            ));
        }
        Ok(FixedLayoutEmitter { writer: self })
    }

    /// Emits one `RW`-word record whose `KW`-word canonical key is `key`,
    /// writing key and tail words directly into the reserved destination slot
    /// in bypass mode without materializing a complete `[u64; RW]` source
    /// record.
    ///
    /// While `T1` still probes in held mode, delegates out of line to
    /// [`Self::emit_held_fixed`]. In bypass mode, validates widths before
    /// reserving, routes by the leading `self.route_words` words of `key`,
    /// reserves the slot via [`T1Appender::open_slot_fixed`], writes `key`
    /// into `dst[..KW]`, and invokes `write_tail(&mut dst[KW..])` once.
    ///
    /// Callers must finish all fallible work before invoking `emit_fixed`;
    /// `write_tail` must be infallible, non-panicking, and write every word of
    /// `dst[KW..]`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] before reservation if `RW != self.rw`,
    /// `KW != self.key_words`, `!(self.route_words <= KW && KW <= RW)`, or
    /// the writer has no active route; otherwise propagates cancellation,
    /// fold overflow, `sink` failure, or unrecoverable pool exhaustion. On
    /// bypass reservation failure `write_tail` is never invoked.
    #[inline]
    pub(crate) fn emit_fixed<const RW: usize, const KW: usize>(
        &mut self,
        key: &[u64; KW],
        sink: &mut impl BlockSink,
        write_tail: impl FnOnce(&mut [u64]),
    ) -> DataFusionResult<()> {
        self.validate_fixed_widths::<RW, KW>()?;
        match self.route.as_mut() {
            Some(T1Route::Bypass(app)) => {
                let part = route_part_with(self.route_words, self.pbits, key);
                let dst = app.open_slot_fixed::<RW>(part, sink)?;
                copy_t1_words(&mut dst[..KW], key);
                write_tail(&mut dst[KW..]);
                #[cfg(test)]
                app.pool
                    .direct_slot_bypass_calls
                    .set(app.pool.direct_slot_bypass_calls.get() + 1);
                Ok(())
            }
            Some(T1Route::Held(_)) => self.emit_held_fixed::<RW, KW>(key, sink, write_tail),
            None => Err(DataFusionError::Internal(
                "T1 writer has no active route".to_owned(),
            )),
        }
    }

    /// Out-of-line held-route helper for [`Self::emit_fixed`]: materializes
    /// one `[u64; RW]` locally, initializes its key and tail, and delegates to
    /// [`Self::push_held_fixed`] so its stack record never contaminates the
    /// bypass loop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
    #[inline(never)]
    fn emit_held_fixed<const RW: usize, const KW: usize>(
        &mut self,
        key: &[u64; KW],
        sink: &mut impl BlockSink,
        write_tail: impl FnOnce(&mut [u64]),
    ) -> DataFusionResult<()> {
        let mut rec = [0_u64; RW];
        copy_t1_words(&mut rec[..KW], key);
        write_tail(&mut rec[KW..]);
        self.push_held_fixed(rec, sink)
    }

    /// Pushes one `W`-word record assembled by value: in bypass mode each word
    /// is stored once directly into its reserved pool slot through the
    /// retained [`T1Appender`]; held mode and wrong widths stay out of line.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does; a refused record is
    /// not written and may be retried.
    #[inline]
    pub(crate) fn push_fixed<const W: usize>(
        &mut self,
        rec: [u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let res = if W == self.rw {
            match self.route.as_mut() {
                Some(T1Route::Bypass(app)) => {
                    let part = route_part_with(self.route_words, self.pbits, &rec);
                    app.append_fixed(part, &rec, sink)
                }
                Some(T1Route::Held(_)) => self.push_held_fixed(rec, sink),
                None => Err(DataFusionError::Internal(
                    "T1 writer has no active route".to_owned(),
                )),
            }
        } else {
            Err(T1::wrong_record_len_err(W, self.rw))
        };
        #[cfg(test)]
        if res.is_ok() {
            self.note_fixed_push();
        }
        res
    }

    /// Held-route fixed-width push taking `rec` by value out of line so the
    /// bypass fast path never materializes it for held probes; switches to the
    /// retained [`T1Appender`] on adaptive transition.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
    #[inline(never)]
    fn push_held_fixed<const W: usize>(
        &mut self,
        rec: [u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        if let Some(part) = self.push_held_or_transition(&rec, sink)?
            && let Some(T1Route::Bypass(app)) = self.route.as_mut()
        {
            return app.append_fixed(part, &rec, sink);
        }
        Ok(())
    }

    /// Pushes `rec` through [`Self::push_fixed`] when it holds exactly `W`
    /// words, otherwise through [`Self::push`]; callers lift a runtime record
    /// width to `W` once per tile (or pass [`UNLIFTED`]) instead of
    /// dispatching on it per record.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::push`] does.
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
    /// straight into its routed partition's open pool block through the
    /// retained [`T1Appender`] opened by [`T1::identity_writer`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when the writer is not in
    /// bypass/identity mode, and otherwise returns [`DataFusionError`] on
    /// cancellation, sink failure, or unrecoverable pool exhaustion; a refused
    /// record is not written and may be retried.
    #[inline]
    pub(crate) fn append_identity(
        &mut self,
        [lo, hi]: [u64; 2],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        debug_assert_eq!((self.rw, self.route_words), (3, 2));
        let Some(T1Route::Bypass(app)) = self.route.as_mut() else {
            return Err(DataFusionError::Internal(
                "identity append requires an identity/bypass T1Writer".to_owned(),
            ));
        };
        let part = KeyHash::of(&[lo, hi]).partition(self.pbits);
        app.append_fixed(part, &[lo, hi, 1], sink)
    }

    /// Prefetches the `T1` home slot of the record whose complete key image
    /// hashes to what `full` yields, calling `full` only while `T1` still
    /// probes: bypass appends never probe, so a bypass writer skips both the
    /// key hash and the home prefetch.
    #[inline]
    pub(crate) fn prefetch_home(&self, full: impl FnOnce() -> Option<KeyHash>) {
        if let Some(T1Route::Held(t1)) = self.route.as_ref()
            && !t1.is_bypass()
            && let Some(full) = full()
        {
            t1.prefetch_home(full);
        }
    }
}

/// Pre-validated, loop-scoped fixed-layout emitter borrowing one [`T1Writer`]
/// for a constant record width `RW`, canonical key width `KW`, and compile-time
/// partition route prefix `ROUTE_WORDS`.
///
/// Descriptor width and route invariants are checked once in
/// [`T1Writer::open_fixed_emitter`]. Each [`Self::emit_counted`] call checks
/// the writer's active route at emission: in bypass mode it hashes the exact
/// `ROUTE_WORDS` prefix inline, reserves a slot through the retained
/// [`T1Appender`]'s packed-head fast path, and writes every word directly at
/// constant offsets; held-mode probing and the single irreversible
/// held-to-bypass transition stay out of line.
pub(crate) struct FixedLayoutEmitter<
    't,
    'w,
    'a,
    const RW: usize,
    const KW: usize,
    const ROUTE_WORDS: usize,
> {
    /// Borrowed parent writer owning the active route and retained appender.
    writer: &'t mut T1Writer<'w, 'a>,
}

/// Stores `key` (`KW` words) followed by `[count, rep]` into `dst` (`RW == KW + 2`
/// words) using direct constant-offset register writes for the closed mixed-key
/// counted-emitter width set (`(5, 3)`, `(6, 4)`, `(7, 5)`).
///
/// # Panics
///
/// Panics if `(RW, KW)` is not one of `(5, 3)`, `(6, 4)`, or `(7, 5)` (enforced
/// at [`T1Writer::open_fixed_emitter`]).
#[inline]
fn store_counted_slot<const RW: usize, const KW: usize>(
    dst: &mut [u64; RW],
    key: [u64; KW],
    count: u64,
    rep: u64,
) {
    debug_assert_eq!(RW, KW + 2);
    match (dst.as_mut_slice(), key.as_slice()) {
        ([d0, d1, d2, d3, d4], [k0, k1, k2]) => {
            *d0 = *k0;
            *d1 = *k1;
            *d2 = *k2;
            *d3 = count;
            *d4 = rep;
        }
        ([d0, d1, d2, d3, d4, d5], [k0, k1, k2, k3]) => {
            *d0 = *k0;
            *d1 = *k1;
            *d2 = *k2;
            *d3 = *k3;
            *d4 = count;
            *d5 = rep;
        }
        ([d0, d1, d2, d3, d4, d5, d6], [k0, k1, k2, k3, k4]) => {
            *d0 = *k0;
            *d1 = *k1;
            *d2 = *k2;
            *d3 = *k3;
            *d4 = *k4;
            *d5 = count;
            *d6 = rep;
        }
        _ => unreachable!("counted emitter widths validated at open"),
    }
}

impl<const RW: usize, const KW: usize, const ROUTE_WORDS: usize>
    FixedLayoutEmitter<'_, '_, '_, RW, KW, ROUTE_WORDS>
{
    /// Returns whether the borrowed writer is currently appending through its
    /// retained bypass [`T1Appender`].
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_bypass(&self) -> bool {
        self.writer.is_bypass()
    }

    /// Emits one `RW`-word counted record (`RW == KW + 2`) with canonical
    /// `key`, explicit `count`, and minimum representative `rep`.
    ///
    /// In bypass mode: hashes `&key[..ROUTE_WORDS]` inline at compile-time
    /// width `ROUTE_WORDS`, reserves a slot via the retained [`T1Appender`]'s
    /// packed-head fast path (keeping block acquisition, cancellation polling,
    /// and pool flushes out of line in [`T1Appender::reserve_cold`]), and
    /// initializes every word of the reserved destination slot directly.
    ///
    /// In held mode: delegates out of line to [`Self::emit_held`], preserving
    /// probing, folding, and the single irreversible held-to-bypass transition
    /// (`None` = consumed, `Some(part)` = one triggering append through the
    /// newly retained appender).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, fold overflow, `sink`
    /// failure, unrecoverable pool exhaustion, or missing active route; a
    /// refused record is never written into destination storage.
    #[inline]
    pub(crate) fn emit_counted(
        &mut self,
        key: [u64; KW],
        count: u64,
        rep: u64,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        debug_assert_eq!(RW, KW + 2);
        match self.writer.route.as_mut() {
            Some(T1Route::Bypass(app)) => {
                let part = KeyHash::of(&key[..ROUTE_WORDS]).partition(self.writer.pbits);
                let off = match app.reserve_fast(part) {
                    Some(off) => off,
                    None => app.reserve_cold(part, sink)?,
                };
                let dst: &mut [u64; RW] = (&mut app.pool.pool_words[off..off + RW])
                    .try_into()
                    .expect("reserved pool slice has exact length RW");
                store_counted_slot(dst, key, count, rep);
                #[cfg(test)]
                app.pool
                    .direct_slot_bypass_calls
                    .set(app.pool.direct_slot_bypass_calls.get() + 1);
                Ok(())
            }
            Some(T1Route::Held(_)) => self.emit_held(key, count, rep, sink),
            None => Err(DataFusionError::Internal(
                "T1 writer has no active route".to_owned(),
            )),
        }
    }

    /// Out-of-line held-route emission for [`Self::emit_counted`]: materializes
    /// the `[u64; RW]` record locally on the cold path, probes/folds or
    /// transitions to the retained [`T1Appender`], and appends the triggering
    /// record once when [`T1::push_held_with_hashes`] returns `Some(part)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::emit_counted`] does.
    #[cold]
    #[inline(never)]
    fn emit_held(
        &mut self,
        key: [u64; KW],
        count: u64,
        rep: u64,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let mut rec = [0_u64; RW];
        store_counted_slot(&mut rec, key, count, rep);
        if let Some(part) = self.writer.push_held_or_transition(&rec, sink)?
            && let Some(T1Route::Bypass(app)) = self.writer.route.as_mut()
        {
            return app.append_fixed(part, &rec, sink);
        }
        Ok(())
    }
}

/// Counted single-key record writer for the compact
/// `[fp_lo, fp_hi, count, rep]` layout
/// ([`FrontPlan::is_compact_counted`](super::front_light::FrontPlan::is_compact_counted)),
/// delegating directly to the shared [`T1Writer`] owner.
pub(crate) struct CompactCountWriter<'w, 'a> {
    /// Shared held-to-bypass writer.
    writer: T1Writer<'w, 'a>,
    /// [`Self::push`] calls, so tests prove direct emission issues one writer
    /// operation per valid occupied code.
    #[cfg(test)]
    ops: usize,
}

impl<'w, 'a> CompactCountWriter<'w, 'a> {
    /// Opens a compact 4-word writer over `t1` polling atomic `cancel` on
    /// drains, rollovers, and pool flushes.
    #[must_use]
    pub(crate) fn open(t1: &'w mut T1<'a>, cancel: Option<&'w AtomicBool>) -> Self {
        Self {
            writer: t1.writer(cancel),
            #[cfg(test)]
            ops: 0,
        }
    }

    /// Returns how many [`Self::push`] calls this writer served.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn ops(&self) -> usize {
        self.ops
    }

    /// Returns whether records are currently appended through the retained
    /// bypass appender.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_bypass(&self) -> bool {
        self.writer.is_bypass()
    }

    /// Prefetches the `T1` home slot of `full` only while `T1` still probes.
    #[inline]
    pub(crate) fn prefetch_home(&self, full: impl FnOnce() -> Option<KeyHash>) {
        self.writer.prefetch_home(full);
    }

    /// Writes one `[fp_lo, fp_hi, count, rep]` record directly into its
    /// destination slot through [`T1Writer::emit_fixed`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, fold overflow, `sink`
    /// failure, or a pool still full after flushing; a refused record is not
    /// written and may be retried.
    #[inline]
    pub(crate) fn push(
        &mut self,
        fp: [u64; 2],
        count: u64,
        rep: u64,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            self.ops += 1;
        }
        self.writer.emit_fixed::<4, 2>(&fp, sink, |tail| {
            tail[0] = count;
            tail[1] = rep;
        })
    }
}

impl<'a> T1<'a> {
    /// Returns test count of successful [`T1Writer::push_fixed`] calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn fixed_push_calls(&self) -> usize {
        self.fixed_push_calls.get()
    }

    /// Returns test count of successful bypass [`T1Writer::emit_fixed`] calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn direct_slot_bypass_calls(&self) -> usize {
        self.direct_slot_bypass_calls.get()
    }

    /// Returns test count of [`Self::appender`] openings on this table.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn appender_opens(&self) -> usize {
        self.appender_opens.get()
    }

    /// Returns test count of records settled through [`T1Appender`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn appender_records(&self) -> u64 {
        self.appender_records.get()
    }

    /// Opens one loop-scoped [`T1Appender`] borrowing this table's partition
    /// pool view once and hoisting geometry and packed-head stepping constants.
    #[must_use]
    pub(super) fn appender<'w>(&'w mut self, cancel: Option<&'w AtomicBool>) -> T1Appender<'w> {
        #[cfg(test)]
        self.appender_opens.set(self.appender_opens.get() + 1);
        let rw = self.desc.words();
        let (threshold, delta) = Self::head_step(rw);
        let block_words = self.geo.block_words;
        let nblocks = self.geo.nblocks;
        let next_block = self.next_block;
        let pool = self.pool_ref();
        T1Appender {
            pool,
            threshold,
            delta,
            appended: 0,
            rw,
            block_words,
            nblocks,
            next_block,
            cancel,
        }
    }

    /// Opens a [`T1Writer`] for one span of appends, hoisting record width,
    /// canonical key width, route width, partition bits, and immediately
    /// retaining a [`T1Appender`] when `self` is already in bypass mode.
    #[must_use]
    pub(crate) fn writer<'w>(&'w mut self, cancel: Option<&'w AtomicBool>) -> T1Writer<'w, 'a> {
        let rw = self.desc.words();
        let key_words = self.desc.key_words;
        let route_words = self.desc.route_words.min(key_words);
        let pbits = u32::from(self.geo.pbits);
        let route = if self.is_bypass() {
            T1Route::Bypass(self.appender(cancel))
        } else {
            T1Route::Held(self)
        };
        T1Writer {
            route: Some(route),
            cancel,
            rw,
            key_words,
            route_words,
            pbits,
        }
    }

    /// Opens a [`T1Writer`] backed directly by one retained [`T1Appender`] for
    /// a dictionary-domain identity loop (`[lo, hi, 1]`, `rw == 3`,
    /// `route_words == 2`) without probing the table or setting bypass mode.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when the table descriptor is not
    /// a 3-word identity record routed by 2 words.
    pub(crate) fn identity_writer<'w>(
        &'w mut self,
        cancel: Option<&'w AtomicBool>,
    ) -> DataFusionResult<T1Writer<'w, 'a>> {
        let rw = self.desc.words();
        let key_words = self.desc.key_words;
        let route_words = self.desc.route_words.min(key_words);
        if rw != 3 || route_words != 2 {
            return Err(DataFusionError::Internal(format!(
                "direct identity append needs a 3-word record routed by 2 words, not {rw}/{route_words}"
            )));
        }
        let pbits = u32::from(self.geo.pbits);
        Ok(T1Writer {
            route: Some(T1Route::Bypass(self.appender(cancel))),
            cancel,
            rw,
            key_words,
            route_words,
            pbits,
        })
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

    /// Appends one `record` into `part`'s pool chain through the shared
    /// [`T1Appender`] rollover/flush owner.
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
        cancel: Option<&AtomicBool>,
    ) -> DataFusionResult<()> {
        self.appender(cancel).append(part, record, sink)
    }

    /// Pushes a batch of non-null `[arg, 0, 1]` 3-word distinct pair records
    /// while `self` stays in held table mode (`key_words == 2`, `desc.words() == 3`),
    /// returning the index of the first remaining argument once `self` enters
    /// bypass mode (or `args.len()` if the table stayed held throughout).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, `sink` failure, or
    /// unrecoverable pool exhaustion.
    pub(super) fn push_fixed_3_held(
        &mut self,
        args: &[u64],
        sink: &mut impl BlockSink,
        cancel: Option<&AtomicBool>,
    ) -> DataFusionResult<usize> {
        if self.desc.words() != 3 || self.desc.key_words != 2 {
            for &arg in args {
                self.push_cancellable(&[arg, 0, 1], sink, cancel)?;
            }
            return Ok(args.len());
        }
        let no_slots = self.desc.slots.is_empty();
        for (idx, &arg) in args.iter().enumerate() {
            if self.is_bypass() {
                return Ok(idx);
            }
            let rec = [arg, 0, 1];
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
            if self
                .push_held_with_hashes(&rec, route_hash, full_hash, sink, cancel)?
                .is_some()
            {
                return Ok(idx);
            }
        }
        Ok(args.len())
    }
}

/// Direct [`T1Writer`] bypass refusal/retry, direct-slot emission, and
/// parity tests across `T1`'s held-to-bypass transition.
#[cfg(test)]
pub(in crate::engine) mod tests {
    use super::*;
    use crate::engine::RecordDesc;
    use crate::engine::t1::tests::{VecSink, bypass_plan_8_parts};
    use crate::engine::t1::{T1_HDR_BYTES, T1CancelRegistration, T1Plan};
    use tokio_util::sync::CancellationToken;

    mod existing;

    pub(in crate::engine) use existing::{CancelOnFlush, FlakySink, unique_args};

    /// Builds a valid [`RecordDesc`] matching migrated `(RW, KW)` layouts with
    /// explicit `route_words`.
    ///
    /// # Panics
    ///
    /// Panics if the `(rw, kw, route_words)` tuple is unsupported.
    fn migrated_desc(rw: usize, kw: usize, route_words: usize) -> RecordDesc {
        use crate::engine::SlotKind;
        match (rw, kw) {
            (4, 2) | (5, 3) | (6, 4) | (7, 5) => RecordDesc::try_new(
                kw,
                route_words,
                &[SlotKind::Count, SlotKind::MinCode],
                Some(0),
                false,
            ),
            (6, 1) | (7, 2) => RecordDesc::try_new(
                kw,
                route_words,
                &[SlotKind::Count, SlotKind::SumI64, SlotKind::AvgF64],
                Some(0),
                true,
            ),
            (6, 3) => RecordDesc::try_new(
                kw,
                route_words,
                &[SlotKind::Count, SlotKind::MinCode],
                Some(0),
                true,
            ),
            (7, 3) => RecordDesc::try_new(
                kw,
                route_words,
                &[SlotKind::Count, SlotKind::MinCode, SlotKind::Count],
                Some(0),
                true,
            ),
            _ => panic!("unsupported migrated layout ({rw}, {kw})"),
        }
        .expect("migrated desc")
    }

    /// Compares `T1Writer::emit_fixed` partition-by-partition against runtime
    /// `T1Writer::push` across all eight migrated `(RW, KW)` layouts, including
    /// shorter route prefixes (`route_words < KW`), verifying direct-slot
    /// bypass counters and zero `push_fixed` usage.
    ///
    /// # Panics
    ///
    /// Panics if any partition's words or emission counter diverges.
    #[test]
    fn emit_fixed_matches_push_for_all_migrated_layouts() {
        /// Checks `(RW, KW)` for every `route_words` in `routes`.
        ///
        /// # Panics
        ///
        /// Panics if partition-by-partition output or counters differ.
        fn check<const RW: usize, const KW: usize>(routes: &[usize]) {
            for &route_words in routes {
                let desc = migrated_desc(RW, KW, route_words);
                assert_eq!((desc.words(), desc.key_words), (RW, KW));
                let recs: Vec<[u64; RW]> = (0..1_200_u64)
                    .map(|i| {
                        let mut r = [0_u64; RW];
                        for (j, w) in r.iter_mut().enumerate() {
                            *w =
                                i.wrapping_mul(0x9e37_79b9_7f4a_7c15 ^ (j as u64 + 1)) ^ (j as u64);
                        }
                        r[KW] = (i % 7) + 1;
                        r
                    })
                    .collect();
                let mut st_emit = vec![0xDEAD_BEEF_u64; (64 << 10) / 8];
                let mut st_push = vec![0_u64; (64 << 10) / 8];
                let mut t_emit =
                    T1::try_open(&mut st_emit, &desc, bypass_plan_8_parts()).expect("open emit");
                let mut t_push =
                    T1::try_open(&mut st_push, &desc, bypass_plan_8_parts()).expect("open push");
                let (mut s_emit, mut s_push) = (VecSink::new(RW), VecSink::new(RW));
                {
                    let (mut we, mut wp) = (t_emit.writer(None), t_push.writer(None));
                    for r in &recs {
                        let key: [u64; KW] = r[..KW].try_into().expect("key");
                        we.emit_fixed::<RW, KW>(&key, &mut s_emit, |tail| {
                            for (dst, &src) in tail.iter_mut().zip(&r[KW..]) {
                                *dst = src;
                            }
                        })
                        .expect("emit_fixed");
                        wp.push(r, &mut s_push).expect("push");
                    }
                }
                assert_eq!(t_emit.direct_slot_bypass_calls(), recs.len());
                assert_eq!(t_emit.fixed_push_calls(), 0);
                t_emit.flush_and_drain(&mut s_emit).expect("drain emit");
                t_push.flush_and_drain(&mut s_push).expect("drain push");
                assert_eq!(
                    s_emit.parts, s_push.parts,
                    "partition parity RW={RW} KW={KW} route_words={route_words}"
                );
            }
        }
        check::<4, 2>(&[1, 2]);
        check::<5, 3>(&[1, 2, 3]);
        check::<6, 4>(&[1, 2, 4]);
        check::<7, 5>(&[1, 2, 5]);
        check::<6, 1>(&[1]);
        check::<7, 2>(&[1, 2]);
        check::<6, 3>(&[1, 2, 3]);
        check::<7, 3>(&[1, 2, 3]);
    }

    /// Exact rollover counts (`block_recs - 1`, `block_recs`, `block_recs + 1`,
    /// `nblocks * block_recs + 1`) invoke `write_tail` once per accepted record,
    /// settle exact block cursor and buffered counts, and preserve exact order.
    ///
    /// # Panics
    ///
    /// Panics if cursor, buffered count, initializer count, or sequence differs.
    #[test]
    fn emit_fixed_rollover_writes_each_slot_once() {
        let desc = migrated_desc(6, 4, 1);
        let mut probe_st = vec![0_u64; (64 << 10) / 8];
        let geo = T1::try_open(&mut probe_st, &desc, bypass_plan_8_parts())
            .expect("geo")
            .geometry();
        let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
        for n in [
            geo.block_recs - 1,
            geo.block_recs,
            geo.block_recs + 1,
            geo.nblocks * geo.block_recs + 1,
        ] {
            let mut st = vec![0xBEEF_u64; (64 << 10) / 8];
            let mut t1 = T1::try_open(&mut st, &desc, bypass_plan_8_parts()).expect("open");
            let mut sink = VecSink::new(6);
            let mut init_calls = 0_usize;
            let mut want = Vec::with_capacity(n * 6);
            {
                let mut w = t1.writer(None);
                for i in 0..n as u64 {
                    let key = [7, i, i ^ 0xAA, 0];
                    w.emit_fixed::<6, 4>(&key, &mut sink, |tail| {
                        init_calls += 1;
                        tail[0] = i + 1;
                        tail[1] = i * 3;
                    })
                    .expect("emit");
                    want.extend_from_slice(&[7, i, i ^ 0xAA, 0, i + 1, i * 3]);
                }
            }
            assert_eq!(init_calls, n, "n={n}");
            assert_eq!(t1.direct_slot_bypass_calls(), n, "n={n}");
            assert_eq!(
                sink.total_records as u64 + t1.buffered,
                n as u64,
                "conservation n={n}"
            );
            if n <= geo.nblocks * geo.block_recs {
                let want_blocks = u32::try_from(n.div_ceil(geo.block_recs)).expect("blocks");
                assert_eq!(t1.next_block, want_blocks, "cursor n={n}");
            } else {
                assert_eq!(t1.next_block, 1, "post-flush cursor n={n}");
            }
            t1.flush_and_drain(&mut sink).expect("drain");
            assert_eq!(sink.parts[&part].concat(), want, "sequence n={n}");
        }
    }

    /// Cancelling a live [`T1CancelRegistration`] right before a spare-block
    /// rollover returns `Execution`, leaves head/cursor/buffered unchanged, and
    /// invokes `write_tail` zero times for the refused record.
    ///
    /// # Panics
    ///
    /// Panics if cancellation is not reported, state mutates, or `write_tail` runs.
    #[test]
    fn emit_fixed_cancelled_rollover_never_initializes_slot() {
        let desc = migrated_desc(6, 4, 1);
        let mut st = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut st, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        assert!(geo.nblocks >= 2, "need spare block for rollover");
        let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
        let tok = CancellationToken::new();
        let reg = T1CancelRegistration::new(tok.clone());
        let mut sink = VecSink::new(6);
        {
            let mut w = t1.writer(Some(reg.flag()));
            for i in 0..geo.block_recs as u64 {
                w.emit_fixed::<6, 4>(&[7, i, 0, 0], &mut sink, |tail| {
                    tail[0] = 1;
                    tail[1] = i;
                })
                .expect("fill block 0");
            }
        }
        let head_before = t1.meta_words[T1_HDR_BYTES / 8 + part as usize];
        let state_before = (t1.next_block, t1.buffered, t1.direct_slot_bypass_calls());
        tok.cancel();
        let mut init_calls = 0_usize;
        let res =
            t1.writer(Some(reg.flag()))
                .emit_fixed::<6, 4>(&[7, 999, 0, 0], &mut sink, |tail| {
                    init_calls += 1;
                    tail[0] = 1;
                    tail[1] = 999;
                });
        assert!(matches!(res, Err(DataFusionError::Execution(_))), "{res:?}");
        assert_eq!(
            init_calls, 0,
            "refused rollover must never invoke write_tail"
        );
        assert_eq!(t1.meta_words[T1_HDR_BYTES / 8 + part as usize], head_before);
        assert_eq!(
            (t1.next_block, t1.buffered, t1.direct_slot_bypass_calls()),
            state_before
        );
    }

    /// Allowing the first flushed block through and refusing the second
    /// preserves the accepted prefix with zero initializer calls on the refused
    /// record; healing the sink and retrying delivers the complete sequence
    /// exactly once per partition.
    ///
    /// # Panics
    ///
    /// Panics if prefix conservation, retry sequence, or init counts differ.
    #[test]
    fn emit_fixed_partial_flush_retries_exactly_once() {
        let desc = migrated_desc(7, 5, 1);
        let mut st = vec![0xA5A5_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut st, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        let full = geo.nblocks * geo.block_recs;
        let total = full + 25;
        let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
        let mut sink = FlakySink {
            inner: VecSink::new(7),
            fail_at: 1,
            armed: true,
        };
        let mut init_calls = 0_usize;
        let err_idx = {
            let mut w = t1.writer(None);
            (0..total as u64)
                .position(|i| {
                    w.emit_fixed::<7, 5>(&[7, i, i ^ 1, i ^ 2, 0], &mut sink, |tail| {
                        init_calls += 1;
                        tail[0] = i + 1;
                        tail[1] = i + 2;
                    })
                    .is_err()
                })
                .expect("expected refusal on second flushed block")
        };
        assert_eq!(err_idx, full);
        assert_eq!(init_calls, full, "refused record must not run write_tail");
        assert_eq!(sink.inner.flushed_blocks, 1, "first block delivered");
        assert_eq!(sink.inner.total_records as u64 + t1.buffered, full as u64);

        sink.armed = false;
        {
            let mut w = t1.writer(None);
            for i in err_idx as u64..total as u64 {
                w.emit_fixed::<7, 5>(&[7, i, i ^ 1, i ^ 2, 0], &mut sink, |tail| {
                    init_calls += 1;
                    tail[0] = i + 1;
                    tail[1] = i + 2;
                })
                .expect("healed emit");
            }
        }
        assert_eq!(init_calls, total);
        assert_eq!(t1.direct_slot_bypass_calls(), total);
        t1.flush_and_drain(&mut sink).expect("drain");
        let want: Vec<u64> = (0..total as u64)
            .flat_map(|i| [7, i, i ^ 1, i ^ 2, 0, i + 1, i + 2])
            .collect();
        assert_eq!(sink.inner.parts[&part].concat(), want);
    }

    /// Test fixture for a held->bypass transition whose triggering append
    /// flushes the pool.
    pub(super) struct FlushingTransitionFixture {
        /// Storage length in `u64` words sized so `drain_all` fills the pool.
        pub(super) storage_words: usize,
        /// Held-mode records preceding the transition trigger.
        pub(super) prefix: Vec<[u64; 6]>,
        /// Triggering record routed to an untouched partition.
        pub(super) trigger: [u64; 6],
        /// Post-transition bypass records.
        pub(super) trailing: Vec<[u64; 6]>,
        /// Total flushed blocks immediately after the triggering emission succeeds.
        pub(super) flushes_at_transition: usize,
    }

    /// Finds one `key[0]` value hashing to each partition `0..parts`.
    ///
    /// # Panics
    ///
    /// Panics if any partition is not covered within `10_000` candidates.
    fn one_key0_per_partition(parts: usize, pbits: u32) -> Vec<u64> {
        let mut out = vec![None; parts];
        for cand in 0_u64..10_000 {
            let p = KeyHash::of(&[cand]).partition(pbits) as usize;
            if out[p].is_none() {
                out[p] = Some(cand);
                if out.iter().all(Option::is_some) {
                    break;
                }
            }
        }
        out.into_iter().map(|k| k.expect("part key0")).collect()
    }

    /// Builds a [`FlushingTransitionFixture`] where `trigger` routes to an
    /// untouched partition and its post-drain bypass append flushes the pool
    /// (observed via `t.next_block == 1` immediately after the triggering call).
    ///
    /// # Panics
    ///
    /// Panics if no flushing transition trigger is found.
    pub(super) fn build_flushing_transition_fixture(
        desc: &RecordDesc,
        plan: T1Plan,
    ) -> FlushingTransitionFixture {
        let base_words = (40 << 10) / 8;
        let mut probe_st = vec![0_u64; base_words];
        let base_geo = T1::try_open(&mut probe_st, desc, plan)
            .expect("geo")
            .geometry();
        let part_key0 = one_key0_per_partition(base_geo.parts, u32::from(base_geo.pbits));
        let active_k0 = &part_key0[..base_geo.parts - 1];
        let empty_k0 = part_key0[base_geo.parts - 1];
        let make_rec = |k0: u64, i: u64| -> [u64; 6] {
            let k = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            [
                k0,
                k ^ 0x55,
                k.rotate_left(9),
                0,
                (i % 5) + 1,
                50_000_u64.wrapping_sub(i),
            ]
        };

        let (storage_words, prefix, trigger, flushes_at_transition) = (0..48_usize)
            .find_map(|extra_blocks| {
                let sw = base_words + extra_blocks * base_geo.block_words;
                let mut st = vec![0_u64; sw];
                let mut t = T1::try_open(&mut st, desc, plan).expect("open");
                let mut s = VecSink::new(6);
                let mut pfx = Vec::new();
                {
                    let mut w = t.writer(None);
                    for i in 0..10_000_u64 {
                        let k0 = active_k0[usize::try_from(i).expect("i") % active_k0.len()];
                        let r = make_rec(k0, i);
                        w.emit_fixed::<6, 4>(&[r[0], r[1], r[2], r[3]], &mut s, |tail| {
                            tail[0] = r[4];
                            tail[1] = r[5];
                        })
                        .expect("probe");
                        if w.is_bypass() {
                            break;
                        }
                        pfx.push(r);
                    }
                }
                if !t.is_bypass() {
                    return None;
                }
                for salt in 0..64_u64 {
                    let trig = make_rec(empty_k0, 100_000 + salt);
                    let mut st2 = vec![0_u64; sw];
                    let mut t2 = T1::try_open(&mut st2, desc, plan).expect("open2");
                    let mut s2 = VecSink::new(6);
                    let before_flushes;
                    {
                        let mut w = t2.writer(None);
                        for r in &pfx {
                            w.emit_fixed::<6, 4>(&[r[0], r[1], r[2], r[3]], &mut s2, |tail| {
                                tail[0] = r[4];
                                tail[1] = r[5];
                            })
                            .expect("pfx");
                        }
                        before_flushes = s2.flushed_blocks;
                        w.emit_fixed::<6, 4>(
                            &[trig[0], trig[1], trig[2], trig[3]],
                            &mut s2,
                            |tail| {
                                tail[0] = trig[4];
                                tail[1] = trig[5];
                            },
                        )
                        .expect("trig");
                    }
                    if t2.is_bypass() && t2.next_block == 1 && s2.flushed_blocks > before_flushes {
                        return Some((sw, pfx, trig, s2.flushed_blocks));
                    }
                }
                None
            })
            .expect("geometry where transition append flushes pool");

        let trailing = (0..64_u64)
            .map(|j| {
                let k0 = active_k0[usize::try_from(j).expect("j") % active_k0.len()];
                make_rec(k0, 200_000 + j)
            })
            .collect();
        FlushingTransitionFixture {
            storage_words,
            prefix,
            trigger,
            trailing,
            flushes_at_transition,
        }
    }

    /// Verifies a sink refusal specifically on the held->bypass transition
    /// append: writer is `Held` immediately before the triggering `emit_fixed`,
    /// `emit_fixed` returns `ResourcesExhausted`, writer is `Bypass` immediately
    /// after (proving transition already occurred and drained held rows), and
    /// retrying from the triggering record matches `T1Writer::push` word-for-word.
    ///
    /// # Panics
    ///
    /// Panics if the transition refusal does not occur on the exact held->bypass
    /// transition or if retried output differs from `T1Writer::push`.
    fn verify_held_transition_refusal_retries_once() {
        let desc = migrated_desc(6, 4, 1);
        let plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 256,
            ..T1Plan::default()
        };
        let FlushingTransitionFixture {
            storage_words,
            prefix,
            trigger,
            trailing,
            flushes_at_transition,
        } = build_flushing_transition_fixture(&desc, plan);

        let mut st_ref = vec![0_u64; storage_words];
        let mut t_ref = T1::try_open(&mut st_ref, &desc, plan).expect("open ref");
        let mut s_ref = VecSink::new(6);
        {
            let mut wp = t_ref.writer(None);
            for r in prefix
                .iter()
                .chain(std::iter::once(&trigger))
                .chain(&trailing)
            {
                wp.push(r, &mut s_ref).expect("ref push");
            }
        }
        t_ref.flush_and_drain(&mut s_ref).expect("drain ref");

        let mut st_r = vec![0xBEEF_u64; storage_words];
        let mut t_r = T1::try_open(&mut st_r, &desc, plan).expect("open retry");
        let mut flaky = FlakySink {
            inner: VecSink::new(6),
            fail_at: flushes_at_transition - 1,
            armed: true,
        };
        {
            let mut w = t_r.writer(None);
            for r in &prefix {
                w.emit_fixed::<6, 4>(&[r[0], r[1], r[2], r[3]], &mut flaky, |tail| {
                    tail[0] = r[4];
                    tail[1] = r[5];
                })
                .expect("held prefix must succeed before transition");
            }
            assert!(
                !w.is_bypass(),
                "writer must be in Held route immediately before triggering emission"
            );
            let err = w.emit_fixed::<6, 4>(
                &[trigger[0], trigger[1], trigger[2], trigger[3]],
                &mut flaky,
                |tail| {
                    tail[0] = trigger[4];
                    tail[1] = trigger[5];
                },
            );
            assert!(
                matches!(err, Err(DataFusionError::ResourcesExhausted(_))),
                "expected refusal on transition append: {err:?}"
            );
            assert!(
                w.is_bypass(),
                "writer must be in Bypass route immediately after transition refusal"
            );
        }

        flaky.armed = false;
        {
            let mut w = t_r.writer(None);
            assert!(w.is_bypass(), "reopened writer stays in Bypass route");
            for r in std::iter::once(&trigger).chain(&trailing) {
                w.emit_fixed::<6, 4>(&[r[0], r[1], r[2], r[3]], &mut flaky, |tail| {
                    tail[0] = r[4];
                    tail[1] = r[5];
                })
                .expect("healed post-transition emit");
            }
        }
        assert_eq!(t_r.direct_slot_bypass_calls(), 1 + trailing.len());
        t_r.flush_and_drain(&mut flaky).expect("drain retry");
        assert_eq!(
            flaky.inner.parts, s_ref.parts,
            "transition retry must match T1Writer::push partition-by-partition"
        );
    }

    /// Starting held, folding duplicates, forcing adaptive transition, and
    /// continuing through bypass via `emit_fixed` matches `T1Writer::push`
    /// partition-by-partition, and a sink refusal during the transition append
    /// retries the refused record cleanly without replaying drained held rows.
    ///
    /// # Panics
    ///
    /// Panics if held folding, transition parity, or transition retry diverges.
    #[test]
    fn emit_fixed_held_transition_matches_push() {
        let desc = migrated_desc(6, 4, 2);
        let plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 256,
            ..T1Plan::default()
        };
        let recs: Vec<[u64; 6]> = (0..12_000_u64)
            .map(|i| {
                let k = if i < 2_000 {
                    i % 32
                } else {
                    i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                };
                [k, k ^ 0x55, k.rotate_left(9), 0, (i % 5) + 1, 50_000 - i]
            })
            .collect();

        let (mut st_e, mut st_p) = (
            vec![0xDEAD_u64; (128 << 10) / 8],
            vec![0_u64; (128 << 10) / 8],
        );
        let mut t_e = T1::try_open(&mut st_e, &desc, plan).expect("open emit");
        let mut t_p = T1::try_open(&mut st_p, &desc, plan).expect("open push");
        let (mut s_e, mut s_p) = (VecSink::new(6), VecSink::new(6));
        let mut trailing_bypass = 0_usize;
        {
            let (mut we, mut wp) = (t_e.writer(None), t_p.writer(None));
            for r in &recs {
                let was_bypass = we.is_bypass();
                let key = [r[0], r[1], r[2], r[3]];
                we.emit_fixed::<6, 4>(&key, &mut s_e, |tail| {
                    tail[0] = r[4];
                    tail[1] = r[5];
                })
                .expect("emit");
                wp.push(r, &mut s_p).expect("push");
                if was_bypass {
                    trailing_bypass += 1;
                }
            }
        }
        assert!(t_e.is_bypass() && trailing_bypass >= 16);
        assert_eq!(t_e.appender_opens(), 1);
        assert_eq!(t_e.direct_slot_bypass_calls(), trailing_bypass);
        assert_eq!(t_e.fixed_push_calls(), 0);
        t_e.flush_and_drain(&mut s_e).expect("drain emit");
        t_p.flush_and_drain(&mut s_p).expect("drain push");
        assert_eq!(s_e.parts, s_p.parts, "held->bypass partition parity");

        verify_held_transition_refusal_retries_once();
    }

    /// Wrong `RW` or `KW` (including `KW < route_words` or `KW > RW`) fails
    /// before reservation in both bypass and held modes with zero initializer
    /// invocations, zero mutations, and zero sink calls.
    ///
    /// # Panics
    ///
    /// Panics if an invalid width succeeds, mutates state, or invokes `write_tail`.
    #[test]
    fn emit_fixed_rejects_invalid_width_before_reservation() {
        let desc = migrated_desc(6, 4, 2);
        let held_plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 256,
            ..T1Plan::default()
        };
        for plan in [bypass_plan_8_parts(), held_plan] {
            let mut st = vec![0_u64; (64 << 10) / 8];
            let mut t1 = T1::try_open(&mut st, &desc, plan).expect("open");
            let mut sink = VecSink::new(6);
            let mut init_calls = 0_usize;
            {
                let mut w = t1.writer(None);
                let bad_rw = w.emit_fixed::<5, 4>(&[1, 2, 3, 4], &mut sink, |_| init_calls += 1);
                assert!(bad_rw.is_err());
                let bad_kw_short = w.emit_fixed::<6, 1>(&[1], &mut sink, |_| init_calls += 1);
                assert!(matches!(bad_kw_short, Err(DataFusionError::Internal(_))));
                let bad_kw_wrong = w.emit_fixed::<6, 3>(&[1, 2, 3], &mut sink, |_| init_calls += 1);
                assert!(matches!(bad_kw_wrong, Err(DataFusionError::Internal(_))));
                let bad_kw_gt_rw =
                    w.emit_fixed::<6, 7>(&[1, 2, 3, 4, 5, 6, 7], &mut sink, |_| init_calls += 1);
                assert!(matches!(bad_kw_gt_rw, Err(DataFusionError::Internal(_))));
            }
            assert_eq!(init_calls, 0);
            assert_eq!((t1.next_block, t1.buffered, sink.flushed_blocks), (0, 0, 0));
            assert_eq!(t1.direct_slot_bypass_calls(), 0);
        }
    }

    /// Prefilling pool storage with nonzero poison proves `emit_fixed` writes
    /// every destination word (including all-zero key and tail words) without
    /// leaking poison or disturbing adjacent slots across all migrated widths.
    ///
    /// # Panics
    ///
    /// Panics if any emitted word retains poison or differs from input.
    #[test]
    fn emit_fixed_overwrites_dirty_destination() {
        /// Emits zero-bearing and nonzero adjacent records at `(RW, KW)` over
        /// poison-filled storage.
        ///
        /// # Panics
        ///
        /// Panics if any drained word disagrees.
        fn check<const RW: usize, const KW: usize>() {
            const POISON: u64 = 0xDEAD_BEEF_CAFE_BABE;
            let desc = migrated_desc(RW, KW, 1);
            let mut st = vec![POISON; (64 << 10) / 8];
            let mut t1 = T1::try_open(&mut st, &desc, bypass_plan_8_parts()).expect("open");
            let mut sink = VecSink::new(RW);
            let mut recs = Vec::new();
            {
                let mut w = t1.writer(None);
                for i in 0..32_u64 {
                    let mut key = [0_u64; KW];
                    if i % 2 == 1 {
                        key[0] = i;
                    }
                    let mut full = [0_u64; RW];
                    full[..KW].copy_from_slice(&key);
                    if i % 3 == 0 {
                        full[KW] = 0;
                    } else {
                        full[KW] = i + 1;
                        full[RW - 1] = i ^ 0xFF;
                    }
                    w.emit_fixed::<RW, KW>(&key, &mut sink, |tail| {
                        for (d, &s) in tail.iter_mut().zip(&full[KW..]) {
                            *d = s;
                        }
                    })
                    .expect("emit");
                    recs.push(full);
                }
            }
            t1.flush_and_drain(&mut sink).expect("drain");
            let mut got: Vec<[u64; RW]> = sink
                .parts
                .values()
                .flat_map(|b| b.iter().flat_map(|s| s.as_chunks::<RW>().0.iter().copied()))
                .collect();
            got.sort_unstable();
            recs.sort_unstable();
            assert_eq!(got, recs, "RW={RW} KW={KW}");
            assert!(got.iter().flatten().all(|&w| w != POISON));
        }
        check::<4, 2>();
        check::<5, 3>();
        check::<6, 4>();
        check::<7, 5>();
        check::<6, 1>();
        check::<7, 2>();
        check::<6, 3>();
        check::<7, 3>();
    }

    /// [`BlockSink`] forwarding blocks to a tracked [`BlockStore`], refusing
    /// the `fail_at`-th block (`0`-based) while `armed`.
    pub(in crate::engine) struct FlakyStore {
        /// Tracked backing store receiving every accepted block.
        pub(in crate::engine) store: crate::engine::block_store::BlockStore,
        /// Blocks accepted so far.
        pub(in crate::engine) blocks: usize,
        /// `0`-based index of the block refused while `armed`.
        pub(in crate::engine) fail_at: usize,
        /// Whether the refusal at `fail_at` is active.
        pub(in crate::engine) armed: bool,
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

    /// Runs the refusal/retry lifecycle over a real [`BlockStore`] for
    /// [`emit_fixed_memory_settlement_zeroes_across_lifecycle_paths`].
    ///
    /// # Panics
    ///
    /// Panics if refusal, healed retry, or drain fails.
    fn exercise_emit_refusal_retry(
        t1: &mut T1<'_>,
        store: crate::engine::block_store::BlockStore,
        full: usize,
    ) -> crate::engine::block_store::BlockStore {
        let mut rs = FlakyStore {
            store,
            blocks: 0,
            fail_at: 1,
            armed: true,
        };
        let err_at = {
            let mut w = t1.writer(None);
            (0..(full + 8) as u64)
                .position(|i| {
                    w.emit_fixed::<6, 4>(&[7, i, 0, 0], &mut rs, |tail| {
                        tail[0] = 1;
                        tail[1] = i;
                    })
                    .is_err()
                })
                .expect("refusal")
        };
        assert_eq!(err_at, full);
        rs.armed = false;
        {
            let mut w = t1.writer(None);
            for i in err_at as u64..(full + 8) as u64 {
                w.emit_fixed::<6, 4>(&[7, i, 0, 0], &mut rs, |tail| {
                    tail[0] = 1;
                    tail[1] = i;
                })
                .expect("retry");
            }
        }
        t1.flush_and_drain(&mut rs).expect("drain");
        rs.store
    }

    /// Verifies tracked memory settlement to `0 B` using real [`BlockStore`]
    /// and [`T1StorageGuard`] across success, cancellation, refusal/retry, and
    /// early-drop paths of [`T1Writer::emit_fixed`].
    ///
    /// # Panics
    ///
    /// Panics if nonzero reservation is not observed while active or if
    /// `pool.reserved()` is nonzero after teardown.
    #[test]
    fn emit_fixed_memory_settlement_zeroes_across_lifecycle_paths() {
        use crate::engine::block_store::BlockStore;
        use crate::engine::resident::T1StorageGuard;
        use crate::resources::memory::{RegionDepot, TrackedReservation};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use std::sync::Arc;

        let desc = migrated_desc(6, 4, 1);
        for case in ["success", "cancel", "refusal_retry", "early_drop"] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
            assert_eq!(pool.reserved(), 0, "{case}: isolated start");
            let region = RegionDepot::governing(&pool);
            let bytes = 64 << 10;
            let max_bytes = RegionDepot::region_bytes(bytes);
            let mut res = TrackedReservation::new("t1_emit_settle", &pool);
            res.sync_exact(max_bytes).expect("admit");
            let mut buf = region
                .try_take_initialized_u64_bounded(bytes / 8, max_bytes)
                .expect("region");
            buf.truncate(bytes / 8);
            let mut guard = T1StorageGuard { buf, res, region };
            let mut t1 = T1::try_open(&mut guard.buf, &desc, bypass_plan_8_parts()).expect("open");
            let geo = t1.geometry();
            let mut store = BlockStore::new(
                geo.parts,
                6,
                TrackedReservation::new("store_emit_settle", &pool),
            )
            .expect("store");
            assert!(pool.reserved() >= bytes, "{case}: active charge required");
            let full = geo.nblocks * geo.block_recs;
            match case {
                "success" => {
                    {
                        let mut w = t1.writer(None);
                        for i in 0..(full + 10) as u64 {
                            w.emit_fixed::<6, 4>(&[7, i, 0, 0], &mut store, |tail| {
                                tail[0] = 1;
                                tail[1] = i;
                            })
                            .expect("emit");
                        }
                    }
                    t1.flush_and_drain(&mut store).expect("drain");
                }
                "cancel" => {
                    let tok = CancellationToken::new();
                    let reg = T1CancelRegistration::new(tok.clone());
                    {
                        let mut w = t1.writer(Some(reg.flag()));
                        for i in 0..geo.block_recs as u64 {
                            w.emit_fixed::<6, 4>(&[7, i, 0, 0], &mut store, |tail| {
                                tail[0] = 1;
                                tail[1] = i;
                            })
                            .expect("fill");
                        }
                    }
                    tok.cancel();
                    let err = t1.writer(Some(reg.flag())).emit_fixed::<6, 4>(
                        &[7, 1, 0, 0],
                        &mut store,
                        |tail| {
                            tail[0] = 1;
                            tail[1] = 1;
                        },
                    );
                    assert!(matches!(err, Err(DataFusionError::Execution(_))));
                }
                "refusal_retry" => store = exercise_emit_refusal_retry(&mut t1, store, full),
                "early_drop" => {
                    let mut w = t1.writer(None);
                    for i in 0..8_u64 {
                        w.emit_fixed::<6, 4>(&[7, i, 0, 0], &mut store, |tail| {
                            tail[0] = 1;
                            tail[1] = i;
                        })
                        .expect("emit");
                    }
                }
                _ => unreachable!(),
            }
            let _ = t1.suspend();
            drop(store);
            drop(guard);
            assert_eq!(pool.reserved(), 0, "{case}: leaked memory");
        }
    }
}
