//! Unpacked compressed `OnPair` dictionaries and zero-copy view access.
//!
//! [`CompressedOnPairDict`] is the immutable backing a cached `OnPair`
//! dictionary retains: token codes, row and token offsets, dictionary bytes,
//! and row validity, charged to the metadata reservation that keeps it
//! resident. Execution borrows it to group, compare, and decode rows.

use std::sync::OnceLock;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::buffer::{Buffer, ByteBuffer};
use vortex::dtype::PType;
use vortex::encodings::fastlanes::{BitPacked, BitPackedArrayExt as _, BitWidthsView};
use vortex::mask::Mask;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use crate::resources::MetadataReservation;

/// Returns the zero-copy byte slice at `index` inside a [`VarBinViewArray`]
/// without cloning any `ByteBuffer` handle.
#[inline]
pub fn varbinview_bytes_at(array: &VarBinViewArray, index: usize) -> &[u8] {
    let view = &array.views()[index];
    if view.is_inlined() {
        view.as_inlined().value()
    } else {
        let view_ref = view.as_view();
        &array.buffer(view_ref.buffer_index as usize).as_slice()[view_ref.as_range()]
    }
}

/// Compact 2-byte per-token delimiter classification for [`CompressedOnPairDict`].
///
/// Bit 15 records whether the token contains `b'\n'`; bits `0..15` store either
/// the exact byte offset of the first `b'/'` (`0..0x7FFE`), a fallback sentinel
/// (`0x7FFE`) for tokens whose first `b'/'` lies at offset `>= 0x7FFE`, or
/// `0x7FFF` when the token contains no `b'/'`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenDelimMeta(u16);

impl TokenDelimMeta {
    /// High bit indicating that this token contains `b'\n'`.
    const HAS_NEWLINE_BIT: u16 = 1u16 << 15;
    /// Low 15 bits storing the first `b'/'` offset or a sentinel.
    const SLASH_OFFSET_MASK: u16 = 0x7FFF;
    /// Sentinel indicating that this token contains no `b'/'`.
    const NO_SLASH: u16 = 0x7FFF;
    /// Sentinel indicating that this token contains `b'/'` at offset `>= 0x7FFE`.
    const LONG_SLASH_FALLBACK: u16 = 0x7FFE;

    /// Classifies a single dictionary token's byte slice once.
    ///
    /// # Panics
    ///
    /// Never panics: a slash offset is only narrowed below
    /// `LONG_SLASH_FALLBACK`, which fits in `u16`.
    #[inline]
    #[must_use]
    pub fn from_token_bytes(bytes: &[u8]) -> Self {
        let mut bits = match bytes.iter().position(|&b| b == b'/') {
            None => Self::NO_SLASH,
            Some(pos) if pos < usize::from(Self::LONG_SLASH_FALLBACK) => {
                u16::try_from(pos).expect("bounded slash offset fits in u16")
            }
            Some(_) => Self::LONG_SLASH_FALLBACK,
        };
        if bytes.contains(&b'\n') {
            bits |= Self::HAS_NEWLINE_BIT;
        }
        Self(bits)
    }

    /// Returns `true` when this token contains at least one `b'\n'` byte.
    #[inline]
    #[must_use]
    pub const fn has_newline(self) -> bool {
        (self.0 & Self::HAS_NEWLINE_BIT) != 0
    }

    /// Returns `true` when this token contains at least one `b'/'` byte.
    #[inline]
    #[must_use]
    pub const fn has_slash(self) -> bool {
        (self.0 & Self::SLASH_OFFSET_MASK) != Self::NO_SLASH
    }

    /// Returns the byte offset of the first `b'/'` within `token_bytes`, or
    /// `None` when this token contains no `b'/'`.
    #[inline]
    #[must_use]
    pub fn first_slash_offset(self, token_bytes: &[u8]) -> Option<usize> {
        let raw = self.0 & Self::SLASH_OFFSET_MASK;
        if raw == Self::NO_SLASH {
            None
        } else if raw == Self::LONG_SLASH_FALLBACK {
            token_bytes.iter().position(|&b| b == b'/')
        } else {
            Some(usize::from(raw))
        }
    }
}

/// Owned, immutable, zero-copy unpacked view over one `OnPair`-encoded string
/// dictionary.
///
/// Stores zero-copy `Buffer<u16>` token codes, flat `Buffer<u32>` row and token
/// offsets, `ByteBuffer` dictionary bytes, and the row validity [`Mask`].
/// Shared across Phase 1/2 compressed string grouping, prefix-only URL host
/// extraction (`PrefixDelimExtract`), and lazy output decoding (`StrOutputDecoder`),
/// and cached across hot queries in [`crate::storage::DecodedOnPairCache`].
pub struct CompressedOnPairDict {
    /// Dictionary bytes blob from `OnPairData::dict_bytes()`.
    dict_bytes: ByteBuffer,
    /// Zero-copy `u32` dictionary token byte boundaries (`num_tokens + 1` entries).
    dict_offsets: Buffer<u32>,
    /// Lazily computed per-token delimiter metadata (`b'/'` offset and `b'\n'`
    /// presence), computed once on first prefix-delimiter extraction and reused
    /// across workers and hot queries.
    token_delim_meta: OnceLock<Box<[TokenDelimMeta]>>,
    /// Zero-copy unpacked `u16` token codes covering all rows.
    codes: Buffer<u16>,
    /// Flat `u32` per-row token code offsets (`len + 1` entries into `codes`),
    /// zero-copy when the source `OnPair` stores `PType::U32` offsets.
    codes_offsets: Buffer<u32>,
    /// Row validity mask aligned with `0..len`.
    validity: Mask,
    /// Optional Oracle memory-ledger reservation owned by [`crate::storage::DecodedOnPairCache`],
    /// kept alive until the final `Arc<CompressedOnPairDict>` drops even if
    /// evicted from the cache while a query still references it.
    cache_reservation: Option<MetadataReservation>,
}

impl CompressedOnPairDict {
    /// Normalizes decoded `OnPair` token codes into `u16` values.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any code exceeds `u16::MAX` or
    /// cannot be converted from its primitive type.
    fn decode_token_codes(codes: PrimitiveArray) -> DataFusionResult<Buffer<u16>> {
        if codes.ptype() == PType::U16 {
            return Ok(codes.into_buffer::<u16>());
        }
        (0..codes.len())
            .map(|i| {
                u16::try_from(prim_usize_at_checked(&codes, i)?).map_err(|_| {
                    DataFusionError::Execution("OnPair token code exceeds u16::MAX".to_owned())
                })
            })
            .collect::<DataFusionResult<Vec<_>>>()
            .map(Buffer::from)
    }

    /// Attempts to build a zero-copy [`CompressedOnPairDict`] from `source` when
    /// `source` is an [`OnPair`] array, without decompressing any strings or
    /// copying token/offset buffers on the `U16`/`U32` fast path.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading `OnPair` codes, offsets, or
    /// validity fails, or if any token code or offset is out of bounds.
    pub fn try_new(
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Self>> {
        let Some(onpair_view) = source.as_opt::<OnPair>() else {
            return Ok(None);
        };
        let dict_bytes = onpair_view.dict_bytes().clone();
        let dict_offsets_prim = onpair_view
            .dict_offsets()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let dict_offsets = validate_and_flatten_offsets(dict_offsets_prim, dict_bytes.len())?;

        let codes_prim = onpair_view
            .codes()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let codes = Self::decode_token_codes(codes_prim)?;
        let codes_offsets_prim = onpair_view
            .codes_offsets()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if codes_offsets_prim.len() != onpair_view.len().saturating_add(1) {
            return Err(DataFusionError::Execution(format!(
                "OnPair codes_offsets length {} != rows + 1 ({})",
                codes_offsets_prim.len(),
                onpair_view.len().saturating_add(1),
            )));
        }
        let num_codes = codes.len();
        let codes_offsets = validate_and_flatten_offsets(codes_offsets_prim, num_codes)?;
        let num_tokens = dict_offsets.len().saturating_sub(1);
        let codes_in_bounds_by_construction = num_tokens > usize::from(u16::MAX)
            || onpair_view.codes().as_opt::<BitPacked>().is_some_and(|bp| {
                bp.patches().is_none()
                    && bp.dtype().as_ptype().is_unsigned_int()
                    && matches!(
                        bp.bit_widths(),
                        BitWidthsView::Global(bw) if bw <= 16 && (1usize << bw) <= num_tokens
                    )
            });
        if !codes_in_bounds_by_construction
            && let Some(&bad_code) = codes
                .as_slice()
                .iter()
                .find(|&&c| usize::from(c) >= num_tokens)
        {
            return Err(DataFusionError::Execution(format!(
                "OnPair token code {bad_code} >= dict entries {num_tokens}"
            )));
        }
        let validity = onpair_view
            .array()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(onpair_view.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;

        Ok(Some(Self {
            dict_bytes,
            dict_offsets,
            token_delim_meta: OnceLock::new(),
            codes,
            codes_offsets,
            validity,
            cache_reservation: None,
        }))
    }

    /// Attaches a shared Oracle memory-ledger [`MetadataReservation`] owned by
    /// [`crate::storage::DecodedOnPairCache`] so the reservation persists until the final
    /// `Arc<CompressedOnPairDict>` drops.
    pub fn attach_cache_reservation(&mut self, reservation: MetadataReservation) {
        self.cache_reservation = Some(reservation);
    }

    /// Returns `true` when this dictionary already carries a shared
    /// [`crate::storage::DecodedOnPairCache`] [`MetadataReservation`], so query-scoped
    /// registries do not double-charge the same shared allocation.
    #[inline]
    #[must_use]
    pub const fn is_cache_charged(&self) -> bool {
        self.cache_reservation.is_some()
    }

    /// Returns the unpacked `u16` token code slice for `row`.
    ///
    /// # Panics
    ///
    /// Panics if `row >= self.len()`.
    #[inline]
    pub fn row_codes(&self, row: usize) -> &[u16] {
        let offs = self.codes_offsets.as_slice();
        let start = offs[row] as usize;
        let end = offs[row + 1] as usize;
        &self.codes.as_slice()[start..end]
    }

    /// Returns the number of tokens in this dictionary.
    #[inline]
    pub fn num_tokens(&self) -> usize {
        self.dict_offsets.len().saturating_sub(1)
    }

    /// Returns the decoded byte slice for token `code`.
    ///
    /// # Panics
    ///
    /// Panics if `usize::from(code) >= self.num_tokens()`.
    #[inline]
    pub fn dict_token(&self, code: u16) -> &[u8] {
        let idx = usize::from(code);
        let offs = self.dict_offsets.as_slice();
        let start = offs[idx] as usize;
        let end = offs[idx + 1] as usize;
        &self.dict_bytes.as_slice()[start..end]
    }

    /// Returns the number of rows in this dictionary.
    #[inline]
    pub fn len(&self) -> usize {
        self.validity.len()
    }

    /// Reports whether this dictionary holds no rows.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the validity mask of this dictionary.
    #[inline]
    pub fn validity(&self) -> &Mask {
        &self.validity
    }

    /// Returns `true` when every row is valid (non-null).
    #[inline]
    pub fn all_valid(&self) -> bool {
        self.validity.all_true()
    }

    /// Returns `true` when `row` is valid (non-null).
    #[inline]
    pub fn is_valid(&self, row: usize) -> bool {
        self.validity.value(row)
    }

    /// Returns the lazily computed per-token delimiter metadata slice indexed
    /// by `u16` token code (`0..self.num_tokens()`).
    ///
    /// Computed once per immutable [`CompressedOnPairDict`] and reused across
    /// workers and hot queries. Its byte budget is pre-charged in
    /// [`Self::allocated_bytes`].
    ///
    /// # Panics
    ///
    /// Never panics: OnPair dictionaries hold at most `u16::MAX + 1` tokens.
    #[inline]
    pub fn token_delim_meta(&self) -> &[TokenDelimMeta] {
        self.token_delim_meta.get_or_init(|| {
            let num_tokens = self.num_tokens();
            let mut meta = Vec::with_capacity(num_tokens);
            for id in 0..num_tokens {
                let code = u16::try_from(id).expect("OnPair token ID fits in u16");
                meta.push(TokenDelimMeta::from_token_bytes(self.dict_token(code)));
            }
            meta.into_boxed_slice()
        })
    }

    /// Appends the full decoded bytes of `row` to `out`.
    #[inline]
    pub fn decode_row_into(&self, row: usize, out: &mut Vec<u8>) {
        for &code in self.row_codes(row) {
            out.extend_from_slice(self.dict_token(code));
        }
    }

    /// Estimates heap bytes retained by this unpacked dictionary view, including
    /// any materialized validity bit-buffer and the bounded budget for lazily
    /// initialized per-token delimiter metadata.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        let mask_bytes = match &self.validity {
            Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
            Mask::Values(v) => v.bit_buffer().len().div_ceil(8),
        };
        let codes_bytes = self.codes.len().saturating_mul(size_of::<u16>());
        let token_delim_bytes = self
            .num_tokens()
            .saturating_mul(size_of::<TokenDelimMeta>());
        codes_bytes
            .saturating_add(self.codes_offsets.len().saturating_mul(size_of::<u32>()))
            .saturating_add(self.dict_offsets.len().saturating_mul(size_of::<u32>()))
            .saturating_add(self.dict_bytes.len())
            .saturating_add(mask_bytes)
            .saturating_add(token_delim_bytes)
    }
}

/// Validates that `offsets` contains monotonically non-decreasing integer
/// token offsets bounded by `max_tokens` and returns a flat [`Buffer<u32>`]
/// (zero-copy when `offsets.ptype() == PType::U32`).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if any offset is negative, non-monotonic,
/// unsupported, exceeds `u32::MAX`, or exceeds `max_tokens`.
fn validate_and_flatten_offsets(
    offsets: PrimitiveArray,
    max_tokens: usize,
) -> DataFusionResult<Buffer<u32>> {
    if offsets.is_empty() {
        return Ok(Buffer::empty());
    }
    if offsets.ptype() == PType::U32 {
        let slice = offsets.as_slice::<u32>();
        let mut prev = 0u32;
        for &cur in slice {
            if cur < prev {
                return Err(DataFusionError::Execution(format!(
                    "OnPair codes_offsets not monotonic: {cur} < {prev}"
                )));
            }
            prev = cur;
        }
        let last = usize::try_from(prev).map_err(|_| {
            DataFusionError::Execution("OnPair codes_offsets last value overflows usize".to_owned())
        })?;
        if last > max_tokens {
            return Err(DataFusionError::Execution(format!(
                "OnPair end token offset {last} exceeds token count {max_tokens}"
            )));
        }
        return Ok(offsets.into_buffer::<u32>());
    }
    let mut flat = Vec::with_capacity(offsets.len());
    let mut prev = 0usize;
    for i in 0..offsets.len() {
        let cur = prim_usize_at_checked(&offsets, i)?;
        if cur < prev {
            return Err(DataFusionError::Execution(format!(
                "OnPair codes_offsets not monotonic: {cur} < {prev}"
            )));
        }
        let cur32 = u32::try_from(cur).map_err(|_| {
            DataFusionError::Execution("OnPair codes_offsets element exceeds u32::MAX".to_owned())
        })?;
        flat.push(cur32);
        prev = cur;
    }
    if prev > max_tokens {
        return Err(DataFusionError::Execution(format!(
            "OnPair end token offset {prev} exceeds token count {max_tokens}"
        )));
    }
    Ok(Buffer::from(flat))
}

/// Reads an integer element at `idx` from a canonical [`PrimitiveArray`] as
/// `usize` with exhaustive checked conversion across all integer `PType`s.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on negative values, overflow, or
/// non-integer [`PType`].
///
/// # Panics
/// Panics if `idx` is outside the metadata child.
#[inline]
pub fn prim_usize_at_checked(arr: &PrimitiveArray, idx: usize) -> DataFusionResult<usize> {
    let err = || {
        DataFusionError::Execution(format!(
            "Dictionary integer element out of usize range for ptype {:?}",
            arr.ptype()
        ))
    };
    match arr.ptype() {
        PType::U8 => Ok(usize::from(arr.as_slice::<u8>()[idx])),
        PType::U16 => Ok(usize::from(arr.as_slice::<u16>()[idx])),
        PType::U32 => usize::try_from(arr.as_slice::<u32>()[idx]).map_err(|_| err()),
        PType::U64 => usize::try_from(arr.as_slice::<u64>()[idx]).map_err(|_| err()),
        PType::I8 => usize::try_from(arr.as_slice::<i8>()[idx]).map_err(|_| err()),
        PType::I16 => usize::try_from(arr.as_slice::<i16>()[idx]).map_err(|_| err()),
        PType::I32 => usize::try_from(arr.as_slice::<i32>()[idx]).map_err(|_| err()),
        PType::I64 => usize::try_from(arr.as_slice::<i64>()[idx]).map_err(|_| err()),
        _ => Err(err()),
    }
}
