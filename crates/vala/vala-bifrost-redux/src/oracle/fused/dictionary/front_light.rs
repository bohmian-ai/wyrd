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
pub(crate) const DENSE_WALK_DENSITY_DENOM: usize = 4;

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
pub(crate) struct SliceCodeCounter {
    /// Reusable dense per-code `u32` counts; every inactive slot is guaranteed
    /// to be `0`.
    cnt: Vec<u32>,
    /// Logical entry count of the currently bound dictionary (`<= cnt.len()`).
    active_dict_len: usize,
    /// Distinct local codes with `cnt[code] > 0` in first-seen order while
    /// operating in sparse mode (`!self.is_dense()`).
    touched: Vec<u32>,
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
    pub(crate) fn prepare_for_dict(&mut self, dict_len: usize) {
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
    pub(crate) fn is_dense(&self) -> bool {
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
    pub(crate) const fn live_code_count(&self) -> usize {
        self.live_code_count
    }

    /// Borrows the dense per-code `u32` count slice `0..active_dict_len` for
    /// sequential dense Pass-2 traversal.
    #[inline]
    #[must_use]
    pub(crate) fn counts(&self) -> &[u32] {
        &self.cnt[..self.active_dict_len]
    }

    /// Zeroes active count slots (vectorized fill in dense mode; touched-slot
    /// scatter in sparse mode) and resets counters while retaining the `cnt`
    /// allocation.
    pub(crate) fn clear_touched(&mut self) {
        if self.is_dense() {
            self.cnt[..self.active_dict_len].fill(0);
        } else {
            for &code in &self.touched {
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
        let touched_cap = Self::next_doubling_cap(self.touched.capacity(), needed_touched);
        let touched_bytes = touched_cap.saturating_mul(size_of::<u32>());
        cnt_bytes.saturating_add(touched_bytes)
    }

    /// Estimates heap bytes currently allocated by `cnt` and `touched`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.cnt
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.touched.capacity().saturating_mul(size_of::<u32>()))
    }

    /// Consumes one prepared unsigned code tile into this counter.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a decoded dictionary code is
    /// out of bounds for the active dictionary or overflows `u32`.
    pub(crate) fn consume_tile<T: Copy + Into<u32>>(
        &mut self,
        tile: PrimitiveTile<'_, T>,
    ) -> DataFusionResult<()> {
        let len = tile.values.len();
        if len == 0 {
            return Ok(());
        }
        let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
        self.selected_rows = self.selected_rows.saturating_add(len_u64);
        let active_len = self.active_dict_len;
        let cnt = &mut self.cnt[..active_len];
        match tile.validity {
            TileValidity::AllNull => {
                self.null_count = self.null_count.saturating_add(len_u64);
            }
            TileValidity::AllValid => {
                for &raw_code in tile.values {
                    let code: u32 = raw_code.into();
                    let slot = cnt.get_mut(code as usize).ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "dictionary code {code} out of bounds for dict_len={active_len}"
                        ))
                    })?;
                    let prev = *slot;
                    *slot = prev.checked_add(1).ok_or_else(|| {
                        DataFusionError::Internal("u32 slice code counter overflow".to_owned())
                    })?;
                    if prev == 0 {
                        self.live_code_count = self.live_code_count.saturating_add(1);
                        if self
                            .live_code_count
                            .saturating_mul(DENSE_WALK_DENSITY_DENOM)
                            < active_len
                        {
                            self.touched.push(code);
                        }
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (&raw_code, &is_valid) in tile.values.iter().zip(mask.iter()) {
                    if is_valid {
                        let code: u32 = raw_code.into();
                        let slot = cnt.get_mut(code as usize).ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "dictionary code {code} out of bounds for dict_len={active_len}"
                            ))
                        })?;
                        let prev = *slot;
                        *slot = prev.checked_add(1).ok_or_else(|| {
                            DataFusionError::Internal("u32 slice code counter overflow".to_owned())
                        })?;
                        if prev == 0 {
                            self.live_code_count = self.live_code_count.saturating_add(1);
                            if self
                                .live_code_count
                                .saturating_mul(DENSE_WALK_DENSITY_DENOM)
                                < active_len
                            {
                                self.touched.push(code);
                            }
                        }
                    } else {
                        self.null_count = self.null_count.saturating_add(1);
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the duplicate-free list of live codes (`count > 0`) accumulated
    /// since the last flush.
    #[inline]
    #[must_use]
    pub(crate) fn touched(&self) -> &[u32] {
        &self.touched
    }

    /// Returns the widened `u64` count for `code`.
    #[inline]
    #[must_use]
    pub(crate) fn count_of(&self, code: u32) -> u64 {
        u64::from(self.cnt[code as usize])
    }

    /// Returns the count of selected `NULL` rows accumulated since the last flush.
    #[inline]
    #[must_use]
    pub(crate) const fn null_count(&self) -> u64 {
        self.null_count
    }

    /// Returns the total selected rows counted since the last flush.
    #[inline]
    #[must_use]
    pub(crate) const fn selected_rows(&self) -> u64 {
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
    #[must_use]
    pub(crate) fn new_u32() -> Self {
        Self {
            u32: Some(Box::default()),
            u16: None,
            u8: None,
        }
    }

    /// Returns total heap bytes reserved for code tile scratch buffers.
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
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
        bytes.max(super::super::scan::MIN_SCRATCH_RESERVATION_BYTES)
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
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        counter.consume_tile(tile)?;
        row = end;
    }
    Ok(true)
}
