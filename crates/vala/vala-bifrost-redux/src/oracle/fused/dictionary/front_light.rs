//! Pass-1 front-light worker-retained dictionary code counting over prepared
//! `<= 1,024`-code tiles.
//!
//! [`SliceCodeCounter`] retains `(cnt: Vec<u32>, touched: Vec<u32>)` per worker
//! across consecutive spans sharing the same dictionary identity, recording
//! each live code on its `0 -> 1` transition so Pass 2 touches ONLY live
//! dictionary entries and resets ONLY touched slots (`cnt[c] = 0`) on flush
//! without reallocating or zeroing a full dictionary-sized array per span.

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTile, PrimitiveTileScratch,
    TileValidity,
};

/// Minimum touched-code density denominator (`touched * 4 >= active_dict_len`,
/// i.e., `>= 25%` of dictionary codes live) at which Pass 2 and
/// [`SliceCodeCounter::clear_touched`] switch from sparse `touched`-list
/// traversal to sequential dictionary-order (`0..active_dict_len`) scan.
///
/// Sequential dictionary-order traversal improves hardware prefetching, clears
/// `cnt` with a single vectorized fill, and visits sorted dictionary codes in
/// ascending lexicographical order so adjacent equal derived keys collapse.
pub const DENSE_WALK_DENSITY_DENOM: usize = 4;

/// Maximum number of sparse touched dictionary codes stored inline inside
/// [`SliceCodeCounter`] without heap allocation.
const INLINE_TOUCHED_CAP: usize = 64;

/// Inline-or-heap list of touched dictionary codes for sparse Pass-2 traversal
/// and clearing.
struct TouchedCodes {
    /// Inline touched code slots used while `heap.is_empty()`; indices
    /// `0..inline_len` are active.
    inline_buf: [u32; INLINE_TOUCHED_CAP],
    /// Number of active inline touched codes (`<= INLINE_TOUCHED_CAP`).
    inline_len: usize,
    /// Heap-backed storage used once sparse live codes exceed
    /// [`INLINE_TOUCHED_CAP`].
    heap: Vec<u32>,
}

impl Default for TouchedCodes {
    fn default() -> Self {
        Self {
            inline_buf: [0; INLINE_TOUCHED_CAP],
            inline_len: 0,
            heap: Vec::new(),
        }
    }
}

impl TouchedCodes {
    /// Appends one newly live code, spilling to heap only after
    /// [`INLINE_TOUCHED_CAP`] entries.
    #[inline]
    fn push(&mut self, code: u32) {
        if self.heap.capacity() > 0 {
            self.heap.push(code);
        } else if self.inline_len < INLINE_TOUCHED_CAP {
            self.inline_buf[self.inline_len] = code;
            self.inline_len += 1;
        } else {
            self.heap.reserve(INLINE_TOUCHED_CAP * 2);
            self.heap.extend_from_slice(&self.inline_buf);
            self.heap.push(code);
            self.inline_len = 0;
        }
    }

    /// Clears all recorded codes while retaining any allocated backing buffer.
    #[inline]
    fn clear(&mut self) {
        self.inline_len = 0;
        self.heap.clear();
    }

    /// Returns the active slice of touched codes.
    #[inline]
    fn as_slice(&self) -> &[u32] {
        if self.heap.capacity() > 0 {
            self.heap.as_slice()
        } else {
            &self.inline_buf[..self.inline_len]
        }
    }

    /// Returns the number of currently recorded touched codes.
    #[inline]
    fn len(&self) -> usize {
        if self.heap.capacity() > 0 {
            self.heap.len()
        } else {
            self.inline_len
        }
    }

    /// Returns `true` when no touched codes are recorded.
    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the heap capacity in elements (zero when inline).
    #[inline]
    fn heap_capacity(&self) -> usize {
        self.heap.capacity()
    }
}

/// Worker-retained dense code frequency table `(cnt, touched)` with adaptive
/// sparse vs dense ordered traversal and a `NULL` counter.
///
/// Counts accumulate across consecutive spans sharing the same dictionary
/// identity and are flushed into [`super::countwalk::DictGroupAccumulator`]
/// only when the dictionary changes, a `u32` count could overflow, or the
/// worker finishes. While live density stays below `1 / DENSE_WALK_DENSITY_DENOM`,
/// first-touch codes are recorded in `touched` and [`Self::clear_touched`]
/// zeroes ONLY touched slots; once live density reaches the threshold,
/// `touched` stops growing and both Pass 2 and clearing run sequentially over
/// `0..active_dict_len`.
#[derive(Default)]
pub struct SliceCodeCounter {
    /// Reusable dense per-code `u32` counts; every inactive slot is guaranteed
    /// to be `0`.
    cnt: Vec<u32>,
    /// Logical entry count of the currently bound dictionary (`<= cnt.len()`).
    active_dict_len: usize,
    /// Distinct local codes with `cnt[code] > 0` in first-seen order while
    /// operating in sparse mode (`!self.is_dense()`).
    touched: TouchedCodes,
    /// Exact count of distinct live codes (`cnt[code] > 0`) since the last
    /// [`Self::clear_touched`], maintained in both sparse and dense modes.
    live_code_count: usize,
    /// Count of selected rows whose code (or ancestor struct row) was `NULL`.
    null_count: u64,
    /// Total selected rows counted since the last [`Self::clear_touched`].
    selected_rows: u64,
    /// Diagnostic count of `cnt` buffer growth allocations (for unit tests
    /// verifying single allocation and reuse across consecutive spans).
    #[cfg(test)]
    alloc_count: usize,
}

impl SliceCodeCounter {
    /// Prepares the retained `cnt` buffer for a dictionary with `dict_len`
    /// entries, growing `cnt` with zeroes only when `dict_len > cnt.len()`.
    ///
    /// Callers must call [`Self::clear_touched`] before switching to a new
    /// dictionary so all existing slots in `cnt` are zero.
    pub fn prepare_for_dict(&mut self, dict_len: usize) {
        debug_assert!(
            self.live_code_count == 0 && self.touched.is_empty(),
            "clear_touched must be called before binding a new dictionary"
        );
        if dict_len > self.cnt.len() {
            if dict_len > self.cnt.capacity() {
                self.cnt.reserve_exact(dict_len - self.cnt.len());
            }
            self.cnt.resize(dict_len, 0);
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
        }
        self.active_dict_len = dict_len;
    }

    /// Returns `true` when touched-code density has reached the dense-walk
    /// threshold (`live_code_count * DENSE_WALK_DENSITY_DENOM >= active_dict_len`)
    /// so Pass 2 and clearing should scan `0..active_dict_len` sequentially.
    #[inline]
    #[must_use]
    pub fn is_dense(&self) -> bool {
        self.active_dict_len > 0
            && self
                .live_code_count
                .saturating_mul(DENSE_WALK_DENSITY_DENOM)
                >= self.active_dict_len
    }

    /// Returns the logical entry count of the currently bound dictionary.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn active_dict_len(&self) -> usize {
        self.active_dict_len
    }

    /// Returns the exact number of distinct live codes (`cnt[code] > 0`)
    /// accumulated since the last [`Self::clear_touched`].
    #[inline]
    #[must_use]
    pub const fn live_code_count(&self) -> usize {
        self.live_code_count
    }

    /// Borrows the dense per-code `u32` count slice `0..active_dict_len` for
    /// sequential dense Pass-2 traversal.
    #[inline]
    #[must_use]
    pub fn counts(&self) -> &[u32] {
        &self.cnt[..self.active_dict_len]
    }

    /// Zeroes active count slots (vectorized fill in dense mode; touched-slot
    /// scatter in sparse mode) and resets counters while retaining the `cnt`
    /// allocation.
    pub fn clear_touched(&mut self) {
        if self.is_dense() {
            self.cnt[..self.active_dict_len].fill(0);
        } else {
            for &code in self.touched.as_slice() {
                self.cnt[code as usize] = 0;
            }
        }
        self.touched.clear();
        self.live_code_count = 0;
        self.null_count = 0;
        self.selected_rows = 0;
    }

    /// Returns `true` when adding `span_len` rows could exceed `u32::MAX` in a
    /// single code counter slot, signaling the caller to flush first.
    #[inline]
    #[must_use]
    pub(crate) fn would_overflow_span(&self, span_len: usize) -> bool {
        let span_u64 = u64::try_from(span_len).unwrap_or(u64::MAX);
        self.selected_rows.saturating_add(span_u64) > u64::from(u32::MAX)
    }

    /// Returns `true` when this counter holds unflushed live codes or
    /// `NULL` rows.
    #[inline]
    #[must_use]
    pub(crate) fn has_pending(&self) -> bool {
        self.live_code_count > 0 || self.null_count > 0
    }

    /// Computes the worst-case [`Vec<u32>`] capacity after growing from
    /// `current_cap` to hold `needed` elements under Rust's amortized doubling
    /// strategy (`max(4, current_cap * 2)` repeated until `>= needed`).
    #[inline]
    #[must_use]
    fn next_doubling_cap(current_cap: usize, needed: usize) -> usize {
        if needed <= current_cap {
            return current_cap;
        }
        let mut cap = current_cap.max(4);
        while cap < needed {
            let doubled = cap.saturating_mul(2);
            if doubled == cap {
                return needed;
            }
            cap = doubled;
        }
        cap
    }

    /// Estimates heap bytes required by `cnt` and `touched` if grown to cover
    /// `dict_len` entries and up to `extra_touched` newly touched codes.
    ///
    /// Matches [`Self::prepare_for_dict`]'s exact `reserve_exact` sizing for
    /// `cnt` and Rust [`Vec::push`]'s exact doubling capacity for `touched`.
    #[inline]
    #[must_use]
    pub(crate) fn required_bytes_for_dict(&self, dict_len: usize, extra_touched: usize) -> usize {
        let cnt_bytes = dict_len
            .max(self.cnt.capacity())
            .saturating_mul(size_of::<u32>());
        let max_sparse_touched = dict_len.div_ceil(DENSE_WALK_DENSITY_DENOM);
        let needed_touched = self
            .touched
            .len()
            .saturating_add(extra_touched)
            .min(max_sparse_touched);
        let touched_cap =
            if needed_touched <= INLINE_TOUCHED_CAP && self.touched.heap_capacity() == 0 {
                0
            } else {
                Self::next_doubling_cap(
                    self.touched.heap_capacity().max(INLINE_TOUCHED_CAP),
                    needed_touched,
                )
            };
        let touched_bytes = touched_cap.saturating_mul(size_of::<u32>());
        cnt_bytes.saturating_add(touched_bytes)
    }

    /// Estimates heap bytes currently allocated by `cnt` and `touched`.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.cnt
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(
                self.touched
                    .heap_capacity()
                    .saturating_mul(size_of::<u32>()),
            )
    }

    /// Maximum dictionary length for the tiny 4-lane stack accumulator
    /// (`4 * 256 * 4 = 4 KiB` stack, L1-resident).
    const SMALL_DICT_4LANE_TINY_MAX: usize = 256;

    /// Minimum tile length to invoke the tiny 4-lane stack accumulator so zeroing
    /// and merging overhead is amortized over repeated codes.
    const SMALL_DICT_4LANE_TINY_MIN_TILE: usize = 32;

    /// Maximum dictionary length for the medium 4-lane stack accumulator
    /// (`4 * 2_048 * 4 = 32 KiB` stack, L1-resident).
    const SMALL_DICT_4LANE_MAX: usize = 2_048;

    /// Minimum tile length to invoke the medium 4-lane stack accumulator so zeroing
    /// and merging overhead is amortized over repeated codes.
    const SMALL_DICT_4LANE_MIN_TILE: usize = 128;

    /// Accumulates an all-valid, bounds-verified, overflow-safe code tile into
    /// `cnt[..active_len]` using four independent L1-resident stack counter lanes.
    ///
    /// Splitting every 4 consecutive rows across four separate `[u32; N]` arrays
    /// breaks store-to-load forwarding stalls on skewed/repeated dictionary codes,
    /// while masking with `N - 1` (exact when `max_code < active_len <= N` and `N`
    /// is a power of two) elides per-element bounds checks in safe Rust.
    fn accumulate_4lane<const N: usize, T: Copy + Into<u32>>(
        values: &[T],
        cnt: &mut [u32],
        touched: &mut TouchedCodes,
        live_code_count: &mut usize,
        active_len: usize,
    ) {
        debug_assert!(N.is_power_of_two() && active_len <= N && active_len <= cnt.len());
        let mask = N - 1;
        let mut lane0 = [0_u32; N];
        let mut lane1 = [0_u32; N];
        let mut lane2 = [0_u32; N];
        let mut lane3 = [0_u32; N];

        let (chunks, remainder) = values.as_chunks::<4>();
        for &[r0, r1, r2, r3] in chunks {
            let c0 = (r0.into() as usize) & mask;
            let c1 = (r1.into() as usize) & mask;
            let c2 = (r2.into() as usize) & mask;
            let c3 = (r3.into() as usize) & mask;
            lane0[c0] = lane0[c0].wrapping_add(1);
            lane1[c1] = lane1[c1].wrapping_add(1);
            lane2[c2] = lane2[c2].wrapping_add(1);
            lane3[c3] = lane3[c3].wrapping_add(1);
        }
        for &raw_code in remainder {
            let c = (raw_code.into() as usize) & mask;
            lane0[c] = lane0[c].wrapping_add(1);
        }

        let mut live = *live_code_count;
        for i in 0..active_len {
            let delta = lane0[i]
                .wrapping_add(lane1[i])
                .wrapping_add(lane2[i])
                .wrapping_add(lane3[i]);
            if delta != 0 {
                let prev = cnt[i];
                cnt[i] = prev.wrapping_add(delta);
                if prev == 0 {
                    live = live.saturating_add(1);
                    if live.saturating_mul(DENSE_WALK_DENSITY_DENOM) < active_len {
                        touched.push(u32::try_from(i).expect("L1 dict code fits in u32"));
                    }
                }
            }
        }
        *live_code_count = live;
    }

    /// Records a newly live dictionary code in `live_code_count` and appends
    /// it to `touched` while the counter remains below the dense-walk
    /// threshold.
    #[inline]
    fn record_newly_live(&mut self, code: u32, active_len: usize) {
        self.live_code_count = self.live_code_count.saturating_add(1);
        if self
            .live_code_count
            .saturating_mul(DENSE_WALK_DENSITY_DENOM)
            < active_len
        {
            self.touched.push(code);
        }
    }

    /// Validates that every code in `values` is strictly less than
    /// `active_len`.
    ///
    /// Uses a single vectorizable max-code pass before returning the first
    /// offending code on error.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] when any code in `values` is out
    /// of bounds for `active_len`.
    #[inline]
    fn validate_tile_bounds<T: Copy + Into<u32>>(
        values: &[T],
        active_len: usize,
    ) -> DataFusionResult<()> {
        let mut max_code = 0_u32;
        for &raw_code in values {
            max_code = max_code.max(raw_code.into());
        }
        if (max_code as usize) >= active_len {
            let bad_code = values
                .iter()
                .map(|&raw_code| raw_code.into())
                .find(|&code| (code as usize) >= active_len)
                .unwrap_or(max_code);
            return Err(DataFusionError::Internal(format!(
                "dictionary code {bad_code} out of bounds for dict_len={active_len}"
            )));
        }
        Ok(())
    }

    /// Consumes an all-valid tile using checked `u32` additions when
    /// `selected_rows` can no longer guarantee overflow freedom.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a dictionary code count
    /// overflows `u32`.
    fn consume_all_valid_checked<T: Copy + Into<u32>>(
        &mut self,
        values: &[T],
        active_len: usize,
    ) -> DataFusionResult<()> {
        for &raw_code in values {
            let code: u32 = raw_code.into();
            let slot = &mut self.cnt[code as usize];
            let prev = *slot;
            *slot = prev.checked_add(1).ok_or_else(|| {
                DataFusionError::Internal("u32 slice code counter overflow".to_owned())
            })?;
            if prev == 0 {
                self.record_newly_live(code, active_len);
            }
        }
        Ok(())
    }

    /// Consumes a pre-validated, overflow-free all-valid tile in dense mode
    /// without pushing onto `touched`.
    #[inline]
    fn consume_all_valid_dense<T: Copy + Into<u32>>(&mut self, values: &[T], active_len: usize) {
        let cnt = &mut self.cnt[..active_len];
        let max_idx = active_len - 1;
        let mut newly_live = 0_usize;
        let (chunks, remainder) = values.as_chunks::<4>();
        for &[r0, r1, r2, r3] in chunks {
            let c0 = (r0.into() as usize).min(max_idx);
            let c1 = (r1.into() as usize).min(max_idx);
            let c2 = (r2.into() as usize).min(max_idx);
            let c3 = (r3.into() as usize).min(max_idx);

            let p0 = cnt[c0];
            cnt[c0] = p0.wrapping_add(1);
            newly_live += usize::from(p0 == 0);

            let p1 = cnt[c1];
            cnt[c1] = p1.wrapping_add(1);
            newly_live += usize::from(p1 == 0);

            let p2 = cnt[c2];
            cnt[c2] = p2.wrapping_add(1);
            newly_live += usize::from(p2 == 0);

            let p3 = cnt[c3];
            cnt[c3] = p3.wrapping_add(1);
            newly_live += usize::from(p3 == 0);
        }
        for &raw_code in remainder {
            let c = (raw_code.into() as usize).min(max_idx);
            let p = cnt[c];
            cnt[c] = p.wrapping_add(1);
            newly_live += usize::from(p == 0);
        }
        self.live_code_count = self.live_code_count.saturating_add(newly_live);
    }

    /// Consumes a pre-validated, overflow-free all-valid tile in sparse mode,
    /// recording newly live codes in `touched`.
    #[inline]
    fn consume_all_valid_sparse<T: Copy + Into<u32>>(&mut self, values: &[T], active_len: usize) {
        let max_idx = active_len - 1;
        let (chunks, remainder) = values.as_chunks::<4>();
        for &[r0, r1, r2, r3] in chunks {
            for code in [r0.into(), r1.into(), r2.into(), r3.into()] {
                let idx = (code as usize).min(max_idx);
                let prev = self.cnt[idx];
                self.cnt[idx] = prev.wrapping_add(1);
                if prev == 0 {
                    self.record_newly_live(code, active_len);
                }
            }
        }
        for &raw_code in remainder {
            let code: u32 = raw_code.into();
            let idx = (code as usize).min(max_idx);
            let prev = self.cnt[idx];
            self.cnt[idx] = prev.wrapping_add(1);
            if prev == 0 {
                self.record_newly_live(code, active_len);
            }
        }
    }

    /// Consumes an all-valid prepared code tile using the fastest valid kernel
    /// for the active dictionary size, density, and overflow state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a code is out of bounds or
    /// overflows `u32`.
    fn consume_all_valid_tile<T: Copy + Into<u32>>(
        &mut self,
        values: &[T],
        no_overflow: bool,
        active_len: usize,
        dense: bool,
    ) -> DataFusionResult<()> {
        Self::validate_tile_bounds(values, active_len)?;
        if !no_overflow {
            return self.consume_all_valid_checked(values, active_len);
        }
        let len = values.len();
        if active_len <= Self::SMALL_DICT_4LANE_TINY_MAX
            && len >= Self::SMALL_DICT_4LANE_TINY_MIN_TILE
        {
            Self::accumulate_4lane::<{ Self::SMALL_DICT_4LANE_TINY_MAX }, T>(
                values,
                &mut self.cnt[..active_len],
                &mut self.touched,
                &mut self.live_code_count,
                active_len,
            );
        } else if active_len <= Self::SMALL_DICT_4LANE_MAX && len >= Self::SMALL_DICT_4LANE_MIN_TILE
        {
            Self::accumulate_4lane::<{ Self::SMALL_DICT_4LANE_MAX }, T>(
                values,
                &mut self.cnt[..active_len],
                &mut self.touched,
                &mut self.live_code_count,
                active_len,
            );
        } else if dense {
            self.consume_all_valid_dense(values, active_len);
        } else {
            self.consume_all_valid_sparse(values, active_len);
        }
        Ok(())
    }

    /// Consumes a masked prepared code tile, incrementing `null_count` for
    /// invalid rows and checking bounds/overflow on valid rows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a valid code is out of bounds
    /// or overflows `u32`.
    fn consume_masked_tile<T: Copy + Into<u32>>(
        &mut self,
        values: &[T],
        mask: &[bool],
        active_len: usize,
    ) -> DataFusionResult<()> {
        for (&raw_code, &is_valid) in values.iter().zip(mask.iter()) {
            if is_valid {
                let code: u32 = raw_code.into();
                let slot = self.cnt[..active_len]
                    .get_mut(code as usize)
                    .ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "dictionary code {code} out of bounds for dict_len={active_len}"
                        ))
                    })?;
                let prev = *slot;
                *slot = prev.checked_add(1).ok_or_else(|| {
                    DataFusionError::Internal("u32 slice code counter overflow".to_owned())
                })?;
                if prev == 0 {
                    self.record_newly_live(code, active_len);
                }
            } else {
                self.null_count = self.null_count.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Consumes one prepared unsigned code tile into this counter.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a decoded dictionary code is
    /// out of bounds for the active dictionary or overflows `u32`.
    pub fn consume_tile<T: Copy + Into<u32>>(
        &mut self,
        tile: PrimitiveTile<'_, T>,
    ) -> DataFusionResult<()> {
        let len = tile.values.len();
        if len == 0 {
            return Ok(());
        }
        let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
        self.selected_rows = self.selected_rows.saturating_add(len_u64);
        let no_overflow = u32::try_from(self.selected_rows).is_ok();
        let active_len = self.active_dict_len;
        let dense = self.is_dense();
        match tile.validity {
            TileValidity::AllNull => {
                self.null_count = self.null_count.saturating_add(len_u64);
                Ok(())
            }
            TileValidity::AllValid => {
                self.consume_all_valid_tile(tile.values, no_overflow, active_len, dense)
            }
            TileValidity::Mask(mask) => self.consume_masked_tile(tile.values, mask, active_len),
        }
    }

    /// Returns the duplicate-free list of live codes (`count > 0`) accumulated
    /// since the last flush.
    #[inline]
    #[must_use]
    pub fn touched(&self) -> &[u32] {
        self.touched.as_slice()
    }

    /// Returns the widened `u64` count for `code`.
    #[inline]
    #[must_use]
    pub fn count_of(&self, code: u32) -> u64 {
        u64::from(self.cnt[code as usize])
    }

    /// Returns the count of selected `NULL` rows accumulated since the last flush.
    #[inline]
    #[must_use]
    pub const fn null_count(&self) -> u64 {
        self.null_count
    }

    /// Returns the total selected rows counted since the last flush.
    #[inline]
    #[must_use]
    pub const fn selected_rows(&self) -> u64 {
        self.selected_rows
    }

    /// Returns the current capacity of the retained `cnt` buffer (for testing
    /// buffer reuse across dictionary switches).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cnt_capacity(&self) -> usize {
        self.cnt.capacity()
    }

    /// Returns the number of times `cnt` was allocated/resized (for testing
    /// cross-span and cross-dictionary buffer reuse).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn alloc_count(&self) -> usize {
        self.alloc_count
    }
}

/// Reusable `<= 1,024`-code scratch buffers for decoding dictionary code tiles
/// without per-tile heap allocation.
#[derive(Default)]
pub(crate) struct CodeTileScratch {
    /// Scratch buffer for `u32` dictionary codes (standard `WYRD_2026_12_0` width).
    u32: Option<Box<PrimitiveTileScratch<u32>>>,
    /// Scratch buffer for narrow `u16` dictionary codes.
    u16: Option<Box<PrimitiveTileScratch<u16>>>,
    /// Scratch buffer for narrow `u8` dictionary codes.
    u8: Option<Box<PrimitiveTileScratch<u8>>>,
}

impl CodeTileScratch {
    /// Pre-allocates the standard `u32` dictionary code tile scratch buffer.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_u32() -> Self {
        Self {
            u32: Some(Box::default()),
            u16: None,
            u8: None,
        }
    }

    /// Returns exact live heap bytes allocated for currently populated width
    /// scratch buffers without applying the minimum scratch floor.
    #[must_use]
    fn live_allocated_bytes(&self) -> usize {
        let mut bytes = 0_usize;
        if self.u32.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
        }
        if self.u16.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
        }
        if self.u8.is_some() {
            bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
        }
        bytes
    }

    /// Returns total heap bytes reserved for code tile scratch buffers.
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.live_allocated_bytes()
            .max(super::super::scan::MIN_SCRATCH_RESERVATION_BYTES)
    }

    /// Returns prospective retained scratch bytes after lazily allocating the
    /// width buffer for `codes_dtype` if not already populated.
    #[must_use]
    pub(crate) fn prospective_reserved_bytes(&self, codes_dtype: &DType) -> usize {
        let mut bytes = self.live_allocated_bytes();
        match codes_dtype {
            DType::Primitive(PType::U32, _) if self.u32.is_none() => {
                bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
            }
            DType::Primitive(PType::U16, _) if self.u16.is_none() => {
                bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
            }
            DType::Primitive(PType::U8, _) if self.u8.is_none() => {
                bytes = bytes.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
            }
            _ => {}
        }
        bytes.max(super::super::scan::MIN_SCRATCH_RESERVATION_BYTES)
    }

    /// Returns additional retained scratch bytes required beyond
    /// [`Self::reserved_bytes`] to lazily allocate the missing width buffer for
    /// `codes_dtype`, or `0` if already allocated or unsupported.
    #[must_use]
    pub(crate) fn missing_width_delta_bytes(&self, codes_dtype: &DType) -> usize {
        self.prospective_reserved_bytes(codes_dtype)
            .saturating_sub(self.reserved_bytes())
    }
}

/// Decodes `codes` via [`PreparedPrimitive`] in `<= 1,024`-code tiles while
/// conjoining `ancestor_validity`, populating `counter`.
///
/// Returns `Ok(true)` if `codes` was consumed in the prepared code domain, or
/// `Ok(false)` when the codes encoding or primitive width is unsupported and
/// requires generic Arrow fallback.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, or a Vortex/internal
/// error if tile preparation, decoding, or bounds checking fails.
pub(crate) fn count_prepared_dict_codes(
    codes: &VortexArrayRef,
    ancestor_validity: &Validity,
    counter: &mut SliceCodeCounter,
    scratch: &mut CodeTileScratch,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    match codes.dtype() {
        DType::Primitive(PType::U32, _) => {
            let buf = scratch.u32.get_or_insert_with(Box::default);
            count_prepared_typed::<u32>(codes, ancestor_validity, counter, buf, ctx, cancel)
        }
        DType::Primitive(PType::U16, _) => {
            let buf = scratch.u16.get_or_insert_with(Box::default);
            count_prepared_typed::<u16>(codes, ancestor_validity, counter, buf, ctx, cancel)
        }
        DType::Primitive(PType::U8, _) => {
            let buf = scratch.u8.get_or_insert_with(Box::default);
            count_prepared_typed::<u8>(codes, ancestor_validity, counter, buf, ctx, cancel)
        }
        _ => Ok(false),
    }
}

/// Typed prepared-tile code counting loop for unsigned code width `T`.
///
/// Tries [`PreparedPrimitive::try_new`] directly first (zero-allocation fast
/// path for `Primitive`, `BitPacked`, `FoR`, `RLE`, `Constant`, and `Slice`).
/// When a predicate or mask wraps the integer codes in a composite array such
/// as `Filter`, `Masked`, or `RunEnd`, executes only the integer codes array
/// to a canonical [`PrimitiveArray`] (never decoding dictionary strings) and
/// counts its tiles through [`PreparedPrimitive`].
fn count_prepared_typed<T: FastLanesChunkUnpack + Into<u32>>(
    codes: &VortexArrayRef,
    ancestor_validity: &Validity,
    counter: &mut SliceCodeCounter,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor_validity);
    let prepared = if let Some(p) = PreparedPrimitive::<T>::try_new(codes.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    {
        p
    } else {
        let prim = codes
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let Some(p) = PreparedPrimitive::<T>::try_new(prim.into_array(), ancestors, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
        else {
            return Ok(false);
        };
        p
    };
    let len = prepared.len();
    let mut row = 0_usize;
    while row < len {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let end = (row + FL_CHUNK_SIZE).min(len);
        let run_tile = || -> DataFusionResult<()> {
            let tile = prepared
                .decode_tile(row..end, scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            counter.consume_tile(tile)
        };
        #[cfg(any(test, feature = "test-support"))]
        crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(run_tile)?;
        #[cfg(not(any(test, feature = "test-support")))]
        {
            let mut run_tile = run_tile;
            run_tile()?;
        }
        row = end;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Reference scalar counter for asserting bit-for-bit parity against the
    /// 4-lane and 4-way unrolled [`SliceCodeCounter::consume_tile`] paths.
    fn scalar_reference_counts<T: Copy + Into<u32>>(dict_len: usize, tiles: &[&[T]]) -> Vec<u32> {
        let mut expected = vec![0_u32; dict_len];
        for tile in tiles {
            for &raw in *tile {
                expected[raw.into() as usize] += 1;
            }
        }
        expected
    }

    fn assert_matches_scalar<T: Copy + Into<u32>>(dict_len: usize, tiles: &[&[T]]) {
        let expected = scalar_reference_counts(dict_len, tiles);
        let expected_live = expected.iter().filter(|&&c| c > 0).count();
        let expected_rows: u64 = tiles.iter().map(|t| t.len() as u64).sum();

        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(dict_len);
        for tile in tiles {
            counter
                .consume_tile(PrimitiveTile {
                    values: tile,
                    validity: TileValidity::AllValid,
                })
                .expect("valid tile must succeed");
        }

        assert_eq!(counter.counts(), expected.as_slice());
        assert_eq!(counter.live_code_count(), expected_live);
        assert_eq!(counter.selected_rows(), expected_rows);
        assert_eq!(counter.null_count(), 0);

        if !counter.is_dense() {
            let touched_set: HashSet<u32> = counter.touched().iter().copied().collect();
            assert_eq!(
                touched_set.len(),
                counter.touched().len(),
                "sparse touched list must be duplicate-free"
            );
            assert_eq!(touched_set.len(), expected_live);
            for (code, &cnt) in expected.iter().enumerate() {
                let code_u32 = u32::try_from(code).expect("fits u32");
                assert_eq!(touched_set.contains(&code_u32), cnt > 0);
                assert_eq!(counter.count_of(code_u32), u64::from(cnt));
            }
        }

        counter.clear_touched();
        assert_eq!(counter.live_code_count(), 0);
        assert!(counter.touched().is_empty());
        assert!(counter.counts().iter().all(|&c| c == 0));
    }

    #[test]
    fn unrolled_and_4lane_code_count_matches_scalar_on_repeated_skewed_and_boundary_inputs() {
        // 1. Tiny L1 4-lane path (dict_len <= 256, len >= 32): all-same code,
        //    alternating boundary codes (0 and dict_len - 1), and non-multiple-of-4 tail.
        let tiny_same = vec![7_u8; 515];
        let tiny_skewed: Vec<u8> = (0..1023)
            .map(|i| match i % 7 {
                0..=3 => 0,
                4..=5 => 255,
                _ => u8::try_from(i % 256).expect("fits u8"),
            })
            .collect();
        assert_matches_scalar(256, &[&tiny_same, &tiny_skewed]);

        // Sparse tiny dict staying below 25% density across multiple tiles.
        let tiny_sparse: Vec<u16> = (0..131)
            .map(|i| u16::try_from((i % 5) * 3).unwrap())
            .collect();
        assert_matches_scalar(200, &[&tiny_sparse, &tiny_sparse[..33]]);

        // 2. Medium L1 4-lane path (256 < dict_len <= 2_048, len >= 128):
        //    skewed + boundary codes (0, 2047) + odd tail length.
        let med_skewed: Vec<u16> = (0..1021)
            .map(|i| {
                if i % 4 == 0 {
                    2047
                } else if i % 4 == 1 {
                    0
                } else {
                    u16::try_from((i * 17) % 2048).expect("fits u16")
                }
            })
            .collect();
        assert_matches_scalar(2_048, &[&med_skewed, &med_skewed[..129]]);

        // 3. Large dictionary (> 2_048): exercises BOTH sparse 4-way unrolled
        //    and dense 4-way unrolled paths as density crosses 25%.
        let dict_len = 4_096_usize;
        let sparse_tile: Vec<u32> = (0..515_u32)
            .map(|i| {
                if i % 3 == 0 {
                    0
                } else if i % 3 == 1 {
                    4_095
                } else {
                    i % 64
                }
            })
            .collect();
        let make_dense_tile: Vec<u32> = (0..1_200_u32).collect();
        let dense_skewed_tile: Vec<u32> = (0..1_023_u32)
            .map(|i| match i % 5 {
                0..=2 => 4_095,
                3 => 0,
                _ => (i * 31) % 4_096,
            })
            .collect();
        assert_matches_scalar(
            dict_len,
            &[&sparse_tile, &make_dense_tile, &dense_skewed_tile],
        );

        // 4. Short tail-only tiles (len = 1, 2, 3, 5).
        let short1 = [0_u32];
        let short2 = [4_095_u32, 4_095];
        let short3 = [0_u32, 1, 4_095];
        let short5 = [7_u32, 7, 7, 7, 7];
        assert_matches_scalar(dict_len, &[&short1, &short2, &short3, &short5]);
    }

    #[test]
    fn consume_tile_rejects_out_of_bounds_codes_across_all_dict_sizes() {
        for &(dict_len, bad_code) in &[(0_usize, 0_u32), (64, 64), (2_048, 2_048), (4_096, 5_000)] {
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(dict_len);
            let mut values = vec![0_u32; 130];
            values[99] = bad_code;
            let err = counter
                .consume_tile(PrimitiveTile {
                    values: &values,
                    validity: TileValidity::AllValid,
                })
                .expect_err("out-of-bounds code must return error");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("dictionary code {bad_code} out of bounds")),
                "unexpected error message: {msg}"
            );
        }
    }
}
