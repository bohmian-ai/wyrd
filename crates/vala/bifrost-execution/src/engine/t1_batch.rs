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
/// words through constant-width arms for one- to four-word routes so the hash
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

    /// Reserves and writes a compile-time `W`-word record (`W == self.rw`)
    /// directly into `part`'s pool slot.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] as [`Self::reserve`] does; a refused record
    /// is never written and may be retried.
    ///
    /// # Panics
    ///
    /// Panics if `part >= self.pool.geo.parts` or `W != self.rw`.
    #[inline]
    pub(super) fn append_fixed<const W: usize>(
        &mut self,
        part: u32,
        record: &[u64; W],
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let off = self.reserve(part, sink)?;
        self.pool.pool_words[off..off + W].copy_from_slice(record);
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
    /// Leading key words hashed for partition routing.
    route_words: usize,
    /// Partition exponent (`geo.pbits`).
    pbits: u32,
}

/// Record width that no `T1` record has: a loop monomorphized at
/// [`T1Writer::push_lifted`]`::<UNLIFTED>` keeps every record on the general
/// runtime-width [`T1Writer::push`].
pub(crate) const UNLIFTED: usize = 0;

impl T1Writer<'_, '_> {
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

    /// Writes one `[fp_lo, fp_hi, count, rep]` record through the shared
    /// [`T1Writer::push_fixed`] path.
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
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        {
            self.ops += 1;
        }
        self.writer.push_fixed(rec, sink)
    }
}

impl<'a> T1<'a> {
    /// Returns test count of successful [`T1Writer::push_fixed`] calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn fixed_push_calls(&self) -> usize {
        self.fixed_push_calls.get()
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
    /// route width, partition bits, and immediately retaining a [`T1Appender`]
    /// when `self` is already in bypass mode.
    #[must_use]
    pub(crate) fn writer<'w>(&'w mut self, cancel: Option<&'w AtomicBool>) -> T1Writer<'w, 'a> {
        let rw = self.desc.words();
        let route_words = self.desc.route_words.min(self.desc.key_words);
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
        let route_words = self.desc.route_words.min(self.desc.key_words);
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

/// Direct [`T1Writer`] bypass refusal/retry and parity across `T1`'s
/// table-to-bypass transition without staging buffers.
#[cfg(test)]
pub(in crate::engine) mod tests {
    use super::*;
    use crate::engine::RecordDesc;
    use crate::engine::t1::tests::{
        VecSink, bypass_plan_8_parts, fixed_width_recs, mid_drain_4w_plans, one_partition_recs,
        push_4,
    };
    use crate::engine::t1::{T1_HDR_BYTES, T1BypassPolicy, T1CancelRegistration, T1Plan};
    use tokio_util::sync::CancellationToken;

    /// Builds `n` deterministic hashed `u64` arguments for `push_args3` tests.
    pub(in crate::engine) fn unique_args(n: u64) -> Vec<u64> {
        (0..n)
            .map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
            .collect()
    }

    /// Sink that cancels its token on the first delivered block and counts calls.
    pub(in crate::engine) struct CancelOnFlush<'a>(
        pub(in crate::engine) &'a CancellationToken,
        pub(in crate::engine) usize,
    );

    impl BlockSink for CancelOnFlush<'_> {
        fn flush_block(&mut self, _: u32, _: &[u64], _: usize) -> DataFusionResult<()> {
            self.1 += 1;
            if self.1 == 1 {
                self.0.cancel();
            }
            Ok(())
        }
    }

    /// Sink refusing its `fail_at`-th block (`0`-based) while `armed`.
    pub(in crate::engine) struct FlakySink {
        /// Sink receiving every accepted block.
        pub(in crate::engine) inner: VecSink,
        /// `0`-based index of the block refused while `armed`.
        pub(in crate::engine) fail_at: usize,
        /// Whether the refusal at `fail_at` is active.
        pub(in crate::engine) armed: bool,
    }

    impl BlockSink for FlakySink {
        /// Forwards the block to [`Self::inner`] unless the armed refusal
        /// matches the next block index, leaving the refused block undelivered.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::ResourcesExhausted`] for the `fail_at`-th
        /// block while `armed`.
        fn flush_block(
            &mut self,
            part: u32,
            records: &[u64],
            count: usize,
        ) -> DataFusionResult<()> {
            if self.armed && self.inner.flushed_blocks == self.fail_at {
                return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
            }
            self.inner.flush_block(part, records, count)
        }
    }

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
            let err = {
                let mut w = t1.writer(None);
                recs.iter()
                    .position(|&r| w.push_fixed(r, &mut sink).is_err())
                    .expect("refusal")
            };
            assert_eq!(t1.buffered, err as u64, "W={W}");
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            let cancel_reg = T1CancelRegistration::new(cancelled);
            sink.refuse = false;
            let res = t1
                .writer(Some(cancel_reg.flag()))
                .push_fixed(recs[err], &mut sink);
            assert!(matches!(res, Err(DataFusionError::Execution(_))), "{res:?}");
            assert_eq!(t1.buffered, err as u64, "W={W}");
            assert!(sink.words.is_empty());
            {
                let mut w = t1.writer(None);
                for &rec in &recs[err..] {
                    w.push_fixed(rec, &mut sink).expect("healed push");
                }
            }
            t1.flush_and_drain(&mut sink).expect("drain");
            assert_eq!(t1.buffered, 0);
            assert_eq!(t1.fixed_push_calls(), recs.len(), "W={W}");
            assert_eq!(sink.words, recs.concat(), "W={W}");
        }
        check::<6>();
        check::<7>();
    }

    /// Pushes `recs` directly through [`T1Writer::push`] (`mode == 0`),
    /// [`T1Writer::push_fixed`] (`mode == 1`), or [`T1Writer::push_lifted`]
    /// (`mode == 2`) over a fresh table-mode `T1`, returning the index of the
    /// record that turned `T1` to bypass, the `(is_bypass, flushes, buffered)`
    /// state, `fixed_push_calls`, and delivered words.
    ///
    /// # Panics
    ///
    /// Panics if `T1` fails to open or a push or drain fails.
    fn run_table_to_bypass(
        recs: &[[u64; 4]],
        mode: u8,
    ) -> (Option<usize>, (bool, u64, u64), usize, Vec<u64>) {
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
        let mut turned = None;
        {
            let mut w = t1.writer(None);
            for (i, &rec) in recs.iter().enumerate() {
                match mode {
                    0 => w.push(&rec, &mut sink),
                    1 => w.push_fixed(rec, &mut sink),
                    _ => w.push_lifted::<4>(&rec, &mut sink),
                }
                .expect("push");
                turned = turned.or(w.is_bypass().then_some(i));
            }
        }
        let state = (t1.is_bypass(), t1.flushes(), t1.buffered);
        let fixed_calls = t1.fixed_push_calls();
        t1.flush_and_drain(&mut sink).expect("drain");
        (turned, state, fixed_calls, sink.words)
    }

    /// Direct [`T1Writer`] appends (`push`, `push_fixed`, and `push_lifted`)
    /// deliver identical words, bypass mode, flushes, and buffered counts
    /// across table-mode `i64::MAX` count overflow and the adaptive bypass
    /// transition with trailing bypass records.
    ///
    /// # Panics
    ///
    /// Panics if no transition or count wrap occurs, push counters drift, or
    /// any direct writer path disagrees with `T1Writer::push`.
    #[test]
    fn direct_writer_only_parity_without_fixed_batch() {
        let max = i64::MAX.cast_unsigned();
        let hot = (0..64_u64).map(|i| [i % 4, 1, 2, max]);
        let flood = (0..20_000_u64).map(|i| {
            let k = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            [k, k.rotate_left(7), k.rotate_left(14), max - i % 3]
        });
        let recs: Vec<[u64; 4]> = hot.chain(flood).collect();
        let (turned, scalar, scalar_fixed, words) = run_table_to_bypass(&recs, 0);
        let turned = turned.expect("the unique flood turns T1 to bypass");
        assert!(turned + 16 < recs.len(), "records trail it");
        assert!(scalar.0, "T1 ends in bypass");
        assert_eq!(scalar_fixed, 0, "general push does not count fixed pushes");
        assert!(
            words
                .as_chunks::<4>()
                .0
                .iter()
                .any(|r| r[1..3] == [1, 2] && r[3] >> 63 == 1),
            "a hot count wraps past i64::MAX"
        );
        let (fixed_turned, fixed, fixed_calls, fixed_words) = run_table_to_bypass(&recs, 1);
        assert_eq!(fixed_turned, Some(turned));
        assert_eq!(fixed, scalar);
        assert_eq!(fixed_calls, recs.len());
        assert_eq!(fixed_words, words);
        let (lifted_turned, lifted, lifted_fixed, lifted_words) = run_table_to_bypass(&recs, 2);
        assert_eq!(lifted_turned, Some(turned));
        assert_eq!(lifted, scalar);
        assert_eq!(lifted_fixed, recs.len());
        assert_eq!(lifted_words, words);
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
            {
                let mut w = t1.writer(None);
                for idx in i..end {
                    let k = idx.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    w.push_fixed(make_stream_rec::<W>(k), &mut store)
                        .expect("stream push");
                }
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
        {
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
        }
        assert!(t1.is_bypass(), "W={W} transitions to bypass");
        assert!(t1.flushes() > 0, "W={W} exhausts pool");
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
            {
                let mut w = t.writer(None);
                for i in 0..want_recs as u64 {
                    w.push_fixed([7, i, 1], &mut sink).expect("push");
                }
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

    /// Appender keeps header cursor and buffered count unchanged across a
    /// spare-block rollover until `finish()`, settles once on repeated
    /// `finish()` and `Drop`, and drains exact records.
    ///
    /// # Panics
    ///
    /// Panics if any counter, cursor, or record parity assertion fails.
    #[test]
    fn appender_commits_only_at_segment_boundaries() {
        let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
        let mut storage = vec![0x0000_0001_0000_0001_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
        let recs = one_partition_recs(geo.block_recs as u64 + 1);
        let mut sink = VecSink::new(4);
        {
            let mut app = t1.appender(None);
            for rec in &recs {
                app.append_fixed(part, rec, &mut sink).expect("append");
            }
            assert_eq!((*app.pool.next_block, *app.pool.buffered), (0, 0));
            assert_eq!((app.next_block, app.appended), (2, recs.len() as u64));
            app.finish();
            assert_eq!(
                (*app.pool.next_block, *app.pool.buffered, app.appended),
                (2, recs.len() as u64, 0)
            );
            app.finish();
            assert_eq!(
                (*app.pool.next_block, *app.pool.buffered),
                (2, recs.len() as u64)
            );
        }
        assert_eq!((t1.next_block, t1.buffered), (2, recs.len() as u64));
        t1.flush_and_drain(&mut sink).expect("drain");
        assert_eq!(t1.buffered, 0);
        assert_eq!(sink.parts[&part].concat(), recs.concat());
    }

    /// Error propagation via `?` out of a retained writer settles the accepted
    /// prefix cleanly, preserves exact conservation after a mid-flush refusal,
    /// retries from the refused record, and leaves zero reservations on teardown.
    ///
    /// # Panics
    ///
    /// Panics if prefix conservation, retry output, or memory teardown fails.
    #[test]
    fn appender_error_exit_settles_accepted_prefix() {
        use crate::engine::resident::T1StorageGuard;
        use crate::resources::memory::{RegionDepot, TrackedReservation};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use std::sync::Arc;

        /// Pushes `recs` through one retained writer until `sink` refuses,
        /// exercising `?` error propagation out of the writer scope.
        ///
        /// # Errors
        ///
        /// Propagates the first `sink` refusal or pool exhaustion error.
        fn push_until_err(
            t1: &mut T1<'_>,
            recs: &[[u64; 4]],
            sink: &mut FlakySink,
        ) -> DataFusionResult<()> {
            let mut w = t1.writer(None);
            for &rec in recs {
                push_4(&mut w, rec, true, sink)?;
            }
            Ok(())
        }

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
        let region = RegionDepot::governing(&pool);
        let bytes = 64 << 10;
        let max_bytes = RegionDepot::region_bytes(bytes);
        let mut res = TrackedReservation::new("err_exit_t1", &pool);
        res.sync_exact(max_bytes).expect("admit");
        let mut buf = region
            .try_take_initialized_u64_bounded(bytes / 8, max_bytes)
            .expect("region");
        buf.truncate(bytes / 8);
        let mut guard = T1StorageGuard { buf, res, region };
        assert!(pool.reserved() >= bytes, "production storage charge active");

        let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
        let mut t1 = T1::try_open(&mut guard.buf, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        let full = geo.nblocks * geo.block_recs;
        let recs = one_partition_recs(full as u64 + 17);
        let mut sink = FlakySink {
            inner: VecSink::new(4),
            fail_at: geo.nblocks / 2,
            armed: true,
        };
        let err = push_until_err(&mut t1, &recs, &mut sink);
        assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
        assert_eq!(sink.inner.total_records as u64 + t1.buffered, full as u64);
        assert_eq!(t1.next_block as usize, geo.nblocks);

        sink.armed = false;
        push_until_err(&mut t1, &recs[full..], &mut sink).expect("retry");
        t1.flush_and_drain(&mut sink).expect("drain");
        assert_eq!(t1.buffered, 0);
        let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
        assert_eq!(sink.inner.parts[&part].concat(), recs.concat());
        let _ = t1.suspend();
        drop(guard);
        assert_eq!(pool.reserved(), 0);
    }

    /// Worker-local [`T1CancelRegistration`] publishes synchronously without
    /// yielding or sleeping across pre-cancelled, live, current-thread Tokio,
    /// callback-triggered, 16-worker rollover checkpoints, and
    /// dropped-before-cancel cases.
    ///
    /// # Panics
    ///
    /// Panics if any registration fails to publish synchronously or links an
    /// extra block after cancellation.
    #[test]
    fn appender_cancel_registration_is_synchronous() {
        use std::sync::atomic::Ordering as AtomicOrdering;

        // 1. Already-cancelled source at construction.
        let pre = CancellationToken::new();
        pre.cancel();
        let pre_reg = T1CancelRegistration::new(pre);
        assert!(pre_reg.flag().load(AtomicOrdering::Acquire));

        // 2. Live source followed by immediate cancellation (no sleep/yield).
        let live = CancellationToken::new();
        let live_reg = T1CancelRegistration::new(live.clone());
        assert!(!live_reg.flag().load(AtomicOrdering::Acquire));
        live.cancel();
        assert!(live_reg.flag().load(AtomicOrdering::Acquire));

        // 3. Current-thread Tokio runtime without yielding.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        rt.block_on(async {
            let tok = CancellationToken::new();
            let reg = T1CancelRegistration::new(tok.clone());
            assert!(!reg.flag().load(AtomicOrdering::Acquire));
            tok.cancel();
            assert!(reg.flag().load(AtomicOrdering::Acquire));
        });

        // 4. Cancellation initiated by the first successful block sink callback
        // and verified against T1 rollover/flush checkpoints (reusing CancelOnFlush).
        let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        let full = geo.nblocks * geo.block_recs;
        let recs = one_partition_recs(full as u64 + 1);
        let tok = CancellationToken::new();
        let reg = T1CancelRegistration::new(tok.clone());
        let mut cb_sink = CancelOnFlush(&tok, 0);
        let err = {
            let mut w = t1.writer(Some(reg.flag()));
            recs.iter().try_for_each(|&r| w.push_fixed(r, &mut cb_sink))
        };
        assert!(matches!(err, Err(DataFusionError::Execution(_))));
        assert_eq!(cb_sink.1, 1, "no second block after callback cancel");
        assert_eq!(t1.next_block as usize, geo.nblocks, "no extra block linked");

        // 5. Sixteen simultaneously registered workers sharing one query source,
        // each filled to a block boundary and verified at a real spare-block rollover.
        let shared = CancellationToken::new();
        let regs: Vec<_> = (0..16)
            .map(|_| T1CancelRegistration::new(shared.clone()))
            .collect();
        let mut storages: Vec<Vec<u64>> = (0..16).map(|_| vec![0_u64; (64 << 10) / 8]).collect();
        let mut workers: Vec<(T1<'_>, VecSink)> = storages
            .iter_mut()
            .map(|buf| {
                let t = T1::try_open(buf, &desc, bypass_plan_8_parts()).expect("worker open");
                (t, VecSink::new(4))
            })
            .collect();
        for ((worker_t1, sink), worker_reg) in workers.iter_mut().zip(&regs) {
            let mut w = worker_t1.writer(Some(worker_reg.flag()));
            for &rec in &recs[..geo.block_recs] {
                w.push_fixed(rec, sink).expect("fill block 0");
            }
        }
        shared.cancel();
        let rollover = recs[geo.block_recs];
        for (idx, ((worker_t1, sink), worker_reg)) in workers.iter_mut().zip(&regs).enumerate() {
            let err = worker_t1
                .writer(Some(worker_reg.flag()))
                .push_fixed(rollover, sink);
            assert!(
                matches!(err, Err(DataFusionError::Execution(_))),
                "worker {idx} must cancel at rollover"
            );
            assert_eq!(
                (worker_t1.next_block, worker_t1.buffered),
                (1, geo.block_recs as u64),
                "worker {idx} linked extra block after cancel"
            );
        }

        // 6. Worker teardown before source cancellation.
        let early = CancellationToken::new();
        let dropped_reg = T1CancelRegistration::new(early.clone());
        let live_peer = T1CancelRegistration::new(early.clone());
        drop(dropped_reg);
        early.cancel();
        assert!(live_peer.flag().load(AtomicOrdering::Acquire));
    }

    /// Verifies exactly one [`T1::appender`] opening per uninterrupted bypass
    /// segment across fixed bypass, dynamic bypass, three-word `push_args3`,
    /// compact four-word records, and held-to-bypass transitions with trailing
    /// inputs.
    ///
    /// # Panics
    ///
    /// Panics if any bypass segment opens more than one appender.
    #[test]
    fn appender_reuses_pool_borrow_across_bypass_suffix() {
        let mut storage = vec![0_u64; (256 << 10) / 8];

        // 1 & 2. Already-bypassing fixed and dynamic records.
        let desc4 = RecordDesc::try_new(3, 1, &[], None, false).expect("d4");
        for fixed in [true, false] {
            let mut t1 = T1::try_open(&mut storage, &desc4, bypass_plan_8_parts()).expect("open");
            let mut sink = VecSink::new(4);
            let recs = fixed_width_recs::<4>(2_000, true);
            {
                let mut w = t1.writer(None);
                for &rec in &recs {
                    push_4(&mut w, rec, fixed, &mut sink).expect("push");
                }
            }
            assert_eq!(t1.appender_opens(), 1, "fixed={fixed}");
        }

        // 3. Three-word integer arguments (`push_args3`, both bypass and held->bypass).
        let desc3 = RecordDesc::try_new(2, 2, &[], None, false).expect("d3");
        let args = unique_args(50_000);
        for plan in [
            bypass_plan_8_parts(),
            T1Plan {
                pinned_partition_bits: Some(3),
                groups: 512,
                ..T1Plan::default()
            },
        ] {
            let mut t1 = T1::try_open(&mut storage, &desc3, plan).expect("open3");
            let mut sink = VecSink::new(3);
            {
                let mut w = t1.writer(None);
                for chunk in args.chunks(64) {
                    w.push_args3(chunk, &mut sink).expect("args3");
                }
            }
            assert!(t1.is_bypass());
            assert_eq!(t1.appender_opens(), 1);
        }

        // 4. Compact four-word writer & 5. Held-to-bypass with >= 16 trailing inputs.
        let (desc_c, plan_mid, _) = mid_drain_4w_plans();
        let mut t1 = T1::try_open(&mut storage, &desc_c, plan_mid).expect("mid");
        let mut sink = VecSink::new(4);
        let mut trailing = 0_usize;
        {
            let mut w = CompactCountWriter::open(&mut t1, None);
            for i in 0..10_000_u64 {
                let rec = [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x5555, 1, i];
                let was_bypass = w.is_bypass();
                w.push(rec, &mut sink).expect("compact");
                if was_bypass {
                    trailing += 1;
                }
            }
        }
        assert!(trailing >= 16, "trailing={trailing}");
        assert_eq!(t1.appender_opens(), 1);
    }
}
