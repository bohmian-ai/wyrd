//! Pass-1 front-light slice-local dictionary code counting over prepared
//! `<= 1,024`-code tiles.
//!
//! [`SliceCodeCounter`] sizes its dense per-code counter vector to the current
//! slice's row scope (`u16` up to `65,535` rows, `u32` up to `u32::MAX`, else
//! `u64`) and records each live code on its `0 -> 1` transition in a compact
//! `touched` list so Pass 2 touches ONLY live dictionary entries.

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

/// Backing storage for [`SliceCodeCounter`], sized to the slice's row count
/// and widened losslessly to `u64` when merging across slices.
enum DenseCounts {
    /// Used when `slice_rows <= u16::MAX` (2 bytes per dictionary entry).
    U16(Vec<u16>),
    /// Used when `u16::MAX < slice_rows <= u32::MAX` (4 bytes per entry).
    U32(Vec<u32>),
    /// Used when `slice_rows > u32::MAX` (8 bytes per entry).
    U64(Vec<u64>),
}

impl DenseCounts {
    /// Allocates zero-initialized dense counters for `dict_len` entries sized
    /// to hold up to `max_rows` increments without overflow.
    fn new(dict_len: usize, max_rows: usize) -> Self {
        if u16::try_from(max_rows).is_ok() {
            Self::U16(vec![0u16; dict_len])
        } else if u32::try_from(max_rows).is_ok() {
            Self::U32(vec![0u32; dict_len])
        } else {
            Self::U64(vec![0u64; dict_len])
        }
    }

    /// Increments the counter at `code` and returns `true` if this was the
    /// first occurrence (`0 -> 1` transition).
    #[inline]
    fn increment(&mut self, code: usize) -> DataFusionResult<bool> {
        match self {
            Self::U16(counts) => {
                let len = counts.len();
                let slot = counts.get_mut(code).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={len}"
                    ))
                })?;
                let first = *slot == 0;
                *slot = slot.checked_add(1).ok_or_else(|| {
                    DataFusionError::Internal("u16 slice code counter overflow".to_owned())
                })?;
                Ok(first)
            }
            Self::U32(counts) => {
                let len = counts.len();
                let slot = counts.get_mut(code).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={len}"
                    ))
                })?;
                let first = *slot == 0;
                *slot = slot.checked_add(1).ok_or_else(|| {
                    DataFusionError::Internal("u32 slice code counter overflow".to_owned())
                })?;
                Ok(first)
            }
            Self::U64(counts) => {
                let len = counts.len();
                let slot = counts.get_mut(code).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={len}"
                    ))
                })?;
                let first = *slot == 0;
                *slot = slot.saturating_add(1);
                Ok(first)
            }
        }
    }

    /// Returns the widened `u64` count for `code`.
    #[inline]
    #[must_use]
    fn get_u64(&self, code: usize) -> u64 {
        match self {
            Self::U16(counts) => u64::from(counts[code]),
            Self::U32(counts) => u64::from(counts[code]),
            Self::U64(counts) => counts[code],
        }
    }
}

/// Slice-local dense code frequency table with a duplicate-free touched-code
/// list and `NULL` counter.
pub(crate) struct SliceCodeCounter {
    /// Dense per-code counts sized to this slice's row bound.
    counts: DenseCounts,
    /// Distinct local codes with `count > 0` in first-seen order.
    touched: Vec<u32>,
    /// Count of selected rows whose code (or ancestor struct row) was `NULL`.
    null_count: u64,
    /// Total selected rows processed in the dictionary code domain.
    selected_rows: u64,
}

impl SliceCodeCounter {
    /// Creates a zero-initialized [`SliceCodeCounter`] for a dictionary of
    /// `dict_len` entries over a slice of at most `max_rows` rows.
    #[must_use]
    pub(crate) fn new(dict_len: usize, max_rows: usize) -> Self {
        Self {
            counts: DenseCounts::new(dict_len, max_rows),
            touched: Vec::new(),
            null_count: 0,
            selected_rows: 0,
        }
    }

    /// Consumes one prepared unsigned code tile into this counter.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a decoded dictionary code is
    /// out of bounds for the slice dictionary.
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
        match tile.validity {
            TileValidity::AllNull => {
                self.null_count = self.null_count.saturating_add(len_u64);
            }
            TileValidity::AllValid => {
                for &raw_code in tile.values {
                    let code: u32 = raw_code.into();
                    if self.counts.increment(code as usize)? {
                        self.touched.push(code);
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (&raw_code, &is_valid) in tile.values.iter().zip(mask.iter()) {
                    if is_valid {
                        let code: u32 = raw_code.into();
                        if self.counts.increment(code as usize)? {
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

    /// Returns the duplicate-free list of live codes (`count > 0`) in this
    /// slice.
    #[inline]
    #[must_use]
    pub(crate) fn touched(&self) -> &[u32] {
        &self.touched
    }

    /// Returns the widened `u64` count for `code`.
    #[inline]
    #[must_use]
    pub(crate) fn count_of(&self, code: u32) -> u64 {
        self.counts.get_u64(code as usize)
    }

    /// Returns the count of selected `NULL` rows in this slice.
    #[inline]
    #[must_use]
    pub(crate) const fn null_count(&self) -> u64 {
        self.null_count
    }

    /// Returns the total selected rows counted in this slice.
    #[inline]
    #[must_use]
    pub(crate) const fn selected_rows(&self) -> u64 {
        self.selected_rows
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
