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

/// Worker-retained dense code frequency table `(cnt, touched)` with a
/// duplicate-free touched-code list and `NULL` counter.
///
/// Counts accumulate across consecutive spans sharing the same dictionary
/// identity and are flushed into [`super::countwalk::DictGroupAccumulator`]
/// only when the dictionary changes, a `u32` count could overflow, or the
/// worker finishes. On flush, [`Self::clear_touched`] zeroes ONLY touched
/// slots so `cnt` is reused across dictionaries without full-array zeroing.
#[derive(Default)]
pub(crate) struct SliceCodeCounter {
    /// Reusable dense per-code `u32` counts; every slot not in `touched` is
    /// guaranteed to be `0`.
    cnt: Vec<u32>,
    /// Logical entry count of the currently bound dictionary (`<= cnt.len()`).
    active_dict_len: usize,
    /// Distinct local codes with `cnt[code] > 0` in first-seen order.
    touched: Vec<u32>,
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
            self.touched.is_empty(),
            "clear_touched must be called before binding a new dictionary"
        );
        if dict_len > self.cnt.len() {
            self.cnt.resize(dict_len, 0);
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
        }
        self.active_dict_len = dict_len;
    }

    /// Zeroes ONLY the slots recorded in `touched` and resets `touched`,
    /// `null_count`, and `selected_rows`, retaining the `cnt` allocation.
    pub(crate) fn clear_touched(&mut self) {
        for &code in &self.touched {
            self.cnt[code as usize] = 0;
        }
        self.touched.clear();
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

    /// Returns `true` when this counter holds unflushed touched codes or
    /// `NULL` rows.
    #[inline]
    #[must_use]
    pub(crate) fn has_pending(&self) -> bool {
        !self.touched.is_empty() || self.null_count > 0
    }

    /// Estimates heap bytes required by `cnt` and `touched` if grown to cover
    /// `dict_len` entries and up to `extra_touched` newly touched codes.
    #[inline]
    #[must_use]
    pub(crate) fn required_bytes_for_dict(&self, dict_len: usize, extra_touched: usize) -> usize {
        let cnt_bytes = dict_len
            .max(self.cnt.capacity())
            .saturating_mul(size_of::<u32>());
        let touched_bytes = self
            .touched
            .len()
            .saturating_add(extra_touched)
            .min(dict_len)
            .max(self.touched.capacity())
            .saturating_mul(size_of::<u32>());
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
                        self.touched.push(code);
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
                            self.touched.push(code);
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
