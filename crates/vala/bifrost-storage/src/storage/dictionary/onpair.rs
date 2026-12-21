//! Unpacked compressed `OnPair` dictionaries and zero-copy view access.
//!
//! [`CompressedOnPairDict`] is the immutable backing a cached `OnPair`
//! dictionary retains: token codes, row and token offsets, dictionary bytes,
//! and row validity, charged to the metadata reservation that keeps it
//! resident. Execution borrows it to group, compare, and decode rows.

use std::cmp::Ordering;
use std::sync::OnceLock;

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::buffer::{Buffer, ByteBuffer};
use vortex::dtype::PType;
use vortex::encodings::fastlanes::{BitPacked, BitPackedArrayExt as _, BitWidthsView};
use vortex::mask::Mask;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use crate::resources::MetadataReservation;
use crate::storage::dictionary::hash::{BYTE_HASHER_SEED, mix_u64};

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
/// Stores zero-copy `Buffer<u16>` token codes (aliased as little-endian
/// `token_bytes` on little-endian platforms), flat `Buffer<u32>` row and token
/// offsets, `ByteBuffer` dictionary bytes, and the row validity [`Mask`].
/// Shared across Phase 1/2 compressed string grouping, prefix-only URL host
/// extraction (`PrefixDelimExtract`), lazy prefix-first `MIN`/`MAX`
/// comparisons (`cmp_rows_lazy`), and lazy output decoding (`StrOutputDecoder`),
/// and cached across hot queries in [`crate::storage::DecodedOnPairCache`].
pub struct CompressedOnPairDict {
    /// Dictionary bytes blob from `OnPairData::dict_bytes()`.
    dict_bytes: ByteBuffer,
    /// Zero-copy `u32` dictionary token byte boundaries (`num_tokens + 1` entries).
    dict_offsets: Buffer<u32>,
    /// Lazily computed 64-bit fingerprint over `(dict_bytes, dict_offsets)` so
    /// consumers that never compare dictionaries (e.g. expression evaluation)
    /// pay zero hashing overhead on unpack.
    dict_fingerprint: OnceLock<u64>,
    /// Lazily computed per-token delimiter metadata (`b'/'` offset and `b'\n'`
    /// presence), computed once on first prefix-delimiter extraction and reused
    /// across workers and hot queries.
    token_delim_meta: OnceLock<Box<[TokenDelimMeta]>>,
    /// Zero-copy unpacked `u16` token codes covering all rows.
    codes: Buffer<u16>,
    /// Zero-copy little-endian byte view of [`Self::codes`] for byte-level
    /// hashing and equality (`GermanStr` compressed token references).
    token_bytes: ByteBuffer,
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
    /// Normalizes decoded `OnPair` token codes into `u16` values plus a
    /// little-endian byte buffer for direct token hashing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any code exceeds `u16::MAX` or
    /// cannot be converted from its primitive type.
    fn decode_token_codes(
        codes_prim: PrimitiveArray,
        is_little_endian: bool,
    ) -> DataFusionResult<(Buffer<u16>, ByteBuffer)> {
        if codes_prim.ptype() == PType::U16 {
            let codes_buf = codes_prim.into_buffer::<u16>();
            let tok_bytes = if is_little_endian {
                codes_buf.clone().into_byte_buffer()
            } else {
                let mut bytes = Vec::with_capacity(codes_buf.len().saturating_mul(2));
                for &c in codes_buf.as_slice() {
                    bytes.extend_from_slice(&c.to_le_bytes());
                }
                ByteBuffer::from(bytes)
            };
            return Ok((codes_buf, tok_bytes));
        }
        let mut codes_vec = Vec::with_capacity(codes_prim.len());
        let mut bytes = if is_little_endian {
            Vec::new()
        } else {
            Vec::with_capacity(codes_prim.len().saturating_mul(2))
        };
        for i in 0..codes_prim.len() {
            let c = u16::try_from(prim_usize_at_checked(&codes_prim, i)?).map_err(|_| {
                DataFusionError::Execution("OnPair token code exceeds u16::MAX".to_owned())
            })?;
            codes_vec.push(c);
            if !is_little_endian {
                bytes.extend_from_slice(&c.to_le_bytes());
            }
        }
        let codes_buf = Buffer::from(codes_vec);
        let tok_bytes = if is_little_endian {
            codes_buf.clone().into_byte_buffer()
        } else {
            ByteBuffer::from(bytes)
        };
        Ok((codes_buf, tok_bytes))
    }

    /// Attempts to build a zero-copy [`CompressedOnPairDict`] from `source` when
    /// `source` is an [`OnPair`] array, without decompressing any strings or
    /// copying token/offset buffers on the little-endian `U16`/`U32` fast path.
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
        let is_little_endian = u16::from_ne_bytes([1, 0]) == 1;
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
        let (codes, token_bytes) = Self::decode_token_codes(codes_prim, is_little_endian)?;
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
            dict_fingerprint: OnceLock::new(),
            token_delim_meta: OnceLock::new(),
            codes,
            token_bytes,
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

    /// Returns the compressed little-endian token byte slice for dictionary entry `idx`.
    ///
    /// # Panics
    ///
    /// Panics if `idx >= self.len()`.
    #[inline]
    pub fn token_bytes_at(&self, idx: usize) -> &[u8] {
        let offs = self.codes_offsets.as_slice();
        let start = (offs[idx] as usize) * 2;
        let end = (offs[idx + 1] as usize) * 2;
        &self.token_bytes.as_slice()[start..end]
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

    /// Returns `true` when entry `idx` is a valid empty string `""` (0 tokens).
    #[inline]
    pub fn is_empty_str(&self, idx: usize) -> bool {
        let offs = self.codes_offsets.as_slice();
        self.validity.value(idx) && offs[idx] == offs[idx + 1]
    }

    /// Computes and caches the 64-bit fingerprint over `(dict_bytes, dict_offsets)`
    /// on first dictionary-sharing check.
    #[inline]
    fn dict_fingerprint(&self) -> u64 {
        *self.dict_fingerprint.get_or_init(|| {
            let is_little_endian = u16::from_ne_bytes([1, 0]) == 1;
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let bytes_hash = hasher.hash_bytes(self.dict_bytes.as_slice());
            let offsets_hash = if is_little_endian {
                let off_buf = self.dict_offsets.clone().into_byte_buffer();
                hasher.hash_bytes(off_buf.as_slice())
            } else {
                let mut off_bytes = Vec::with_capacity(self.dict_offsets.len().saturating_mul(4));
                for &o in self.dict_offsets.as_slice() {
                    off_bytes.extend_from_slice(&o.to_le_bytes());
                }
                hasher.hash_bytes(&off_bytes)
            };
            mix_u64(bytes_hash ^ offsets_hash.rotate_left(23))
        })
    }

    /// Returns `true` when `self` and `other` share the exact same `OnPair`
    /// dictionary `(dict_bytes, dict_offsets)`.
    #[inline]
    pub fn shares_dictionary_with(&self, other: &Self) -> bool {
        self.dict_fingerprint() == other.dict_fingerprint()
            && self.dict_bytes.as_slice() == other.dict_bytes.as_slice()
            && self.dict_offsets.as_slice() == other.dict_offsets.as_slice()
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

    /// Returns the decoded byte length of `row` without copying token bytes.
    ///
    /// # Panics
    ///
    /// Panics if `row >= self.len()`.
    #[inline]
    pub fn decoded_row_len(&self, row: usize) -> usize {
        let offs = self.dict_offsets.as_slice();
        let mut total = 0usize;
        for &code in self.row_codes(row) {
            let idx = usize::from(code);
            total = total.saturating_add((offs[idx + 1] - offs[idx]) as usize);
        }
        total
    }

    /// Appends the full decoded bytes of `row` to `out`.
    #[inline]
    pub fn decode_row_into(&self, row: usize, out: &mut Vec<u8>) {
        for &code in self.row_codes(row) {
            out.extend_from_slice(self.dict_token(code));
        }
    }

    /// Compares two compressed rows lexicographically by their decoded bytes
    /// without allocating or materializing either full string, skipping any
    /// shared token-code prefix and returning on the first differing byte.
    #[inline]
    pub fn cmp_rows_lazy(&self, row_a: usize, row_b: usize) -> Ordering {
        let codes_a = self.row_codes(row_a);
        let codes_b = self.row_codes(row_b);
        let common = codes_a
            .iter()
            .zip(codes_b.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let rem_a = &codes_a[common..];
        let rem_b = &codes_b[common..];
        let mut idx_a = 0usize;
        let mut idx_b = 0usize;
        let mut cur_a: &[u8] = &[];
        let mut cur_b: &[u8] = &[];

        loop {
            while cur_a.is_empty() && idx_a < rem_a.len() {
                cur_a = self.dict_token(rem_a[idx_a]);
                idx_a += 1;
            }
            while cur_b.is_empty() && idx_b < rem_b.len() {
                cur_b = self.dict_token(rem_b[idx_b]);
                idx_b += 1;
            }
            match (cur_a.is_empty(), cur_b.is_empty()) {
                (true, true) => return Ordering::Equal,
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                (false, false) => {
                    let common_len = cur_a.len().min(cur_b.len());
                    match cur_a[..common_len].cmp(&cur_b[..common_len]) {
                        Ordering::Equal => {
                            cur_a = &cur_a[common_len..];
                            cur_b = &cur_b[common_len..];
                        }
                        ordering => return ordering,
                    }
                }
            }
        }
    }

    /// Decodes an inline compressed little-endian `u16` token byte slice directly
    /// from `(dict_bytes, dict_offsets)` into `out`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `token_bytes` has odd length or
    /// any token code is out of bounds.
    pub fn decode_token_bytes_into(
        &self,
        token_bytes: &[u8],
        out: &mut Vec<u8>,
    ) -> DataFusionResult<()> {
        self.visit_tokens(token_bytes, |token| out.extend_from_slice(token))
    }

    /// Traverses validated inline tokens for both sizing and decoding.
    ///
    /// # Errors
    /// Rejects incomplete codes or codes outside this dictionary.
    pub fn visit_tokens(
        &self,
        token_bytes: &[u8],
        mut visit: impl FnMut(&[u8]),
    ) -> DataFusionResult<()> {
        if !token_bytes.len().is_multiple_of(2) {
            return Err(DataFusionError::Execution(
                "inline compressed OnPair token bytes must have even length".to_owned(),
            ));
        }
        let num_entries = self.num_tokens();
        for &pair in token_bytes.as_chunks::<2>().0 {
            let code = u16::from_le_bytes(pair);
            if usize::from(code) >= num_entries {
                return Err(DataFusionError::Execution(format!(
                    "inline compressed OnPair token code {code} >= dict entries {num_entries}"
                )));
            }
            visit(self.dict_token(code));
        }
        Ok(())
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
        // On little-endian `U16`, `codes` and `token_bytes` alias the same
        // backing `ByteBuffer` (identical base pointer); count once when aliased,
        // or sum both buffers when separate (e.g. big-endian).
        let raw_codes_bytes = self.codes.len().saturating_mul(size_of::<u16>());
        let codes_bytes = if self.token_bytes.as_ptr() == self.codes.as_ptr().cast::<u8>() {
            self.token_bytes.len().max(raw_codes_bytes)
        } else {
            self.token_bytes.len().saturating_add(raw_codes_bytes)
        };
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
