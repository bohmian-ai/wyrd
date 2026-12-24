//! Mergeable dense HyperLogLog (precision 10, 1,024 1-byte registers) NDV
//! sketches persisted in independently addressable per-field Zstd-3 `wyrd.ndv.v1`
//! layout segments (`WHL2`) alongside the compact eagerly-loaded directory
//! (`wyrd.col_stats_dir.v2` / `WCD2`).
//!
//! Each file stores one compact eagerly-loaded directory under
//! [`KEY_COL_STATS_DIR`] containing per-column point NDV, heavy-hitter skew
//! (`top_q16`), exact row counts, and identity tags (`field_id`, `type_tag`,
//! `hash_id`). Full dense HLL-10 register segments are fetched strictly on
//! demand from the column's `wyrd.ndv.v1` layout node so boot priming, seal
//! validation, projection-only access, and unrelated column scans never read
//! optional NDV payloads.

use std::collections::HashSet;

use arrow::datatypes::DataType;
use num_traits::ToPrimitive;
use vortex::array::buffer::BufferHandle;
use vortex::buffer::ByteBuffer;
use vortex::layout::layouts::flat::{zstd_unwrap_segment, zstd_wrap_segment};

use super::VortexFormatError;
use super::col_stats::ColumnSketchSummary;

/// Metadata key storing the compact eagerly-loaded per-column statistics
/// directory for the successor edition.
pub const KEY_COL_STATS_DIR: &str = "wyrd.col_stats_dir.v2";

/// Dense HLL precision (`2^10 = 1,024` 1-byte registers).
pub const HLL_PRECISION: u8 = 10;

/// Number of 1-byte registers in [`Hll10`].
pub const HLL_REGISTERS: usize = 1 << HLL_PRECISION;

/// Maximum valid rank value for precision-10 HLL over 64-bit hashes (`64 - 10 + 1 = 55`).
pub const HLL_MAX_RANK: u8 = 64 - HLL_PRECISION + 1;

/// Algorithm tag for dense HyperLogLog registers.
pub const HLL_ALGO_DENSE: u8 = 1;

/// Canonical value-hashing version (`XxHash64(seed = 0)` over canonical scalar
/// bytes, shared directly with Parquet split-block Bloom filters so automatic
/// Equality Blooms and HLL-10 NDV sketches run in one hash pass).
pub const HLL_HASH_XXH64_V1: u8 = 2;

/// Canonicalizes `f32` (`-0.0` -> `+0.0`, all NaNs -> canonical NaN bits) into
/// 4 little-endian bytes for equality-consistent NDV hashing.
#[inline]
#[must_use]
pub(crate) fn canonical_f32_bytes(value: f32) -> [u8; 4] {
    let bits = if value == 0.0 {
        0.0_f32.to_bits()
    } else if value.is_nan() {
        f32::NAN.to_bits()
    } else {
        value.to_bits()
    };
    bits.to_le_bytes()
}

/// Canonicalizes `f64` (`-0.0` -> `+0.0`, all NaNs -> canonical NaN bits) into
/// 8 little-endian bytes for equality-consistent NDV hashing.
#[inline]
#[must_use]
pub(crate) fn canonical_f64_bytes(value: f64) -> [u8; 8] {
    let bits = if value == 0.0 {
        0.0_f64.to_bits()
    } else if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    };
    bits.to_le_bytes()
}

/// Binary magic header for the compact statistics directory (`wyrd.col_stats_dir.v2`).
const STATS_DIR_MAGIC: [u8; 4] = *b"WCD2";

/// Binary magic header for one per-field HLL-10 register segment (`wyrd.ndv.v1`).
const FIELD_HLL_MAGIC: [u8; 4] = *b"WHL2";

/// Fixed uncompressed header bytes of a `WHL2` field HLL segment:
/// `magic(4) + algo(1) + precision(1) + hash_id(1) + type_tag(1) + field_id(4)
///  + non_null_rows(8) + total_rows(8) + reg_len(4) = 32`.
const FIELD_HLL_HEADER_BYTES: usize = 32;

/// Returns `2^-r` directly from its IEEE-754 exponent bits (`r <= 55`).
#[inline]
fn inv_pow2(r: u8) -> f64 {
    f64::from_bits((1023_u64.saturating_sub(u64::from(r))) << 52)
}

/// Stable canonical type tag recorded in `WCD2` directory entries and `WHL2`
/// per-field register headers so incompatible cross-file register merges are
/// rejected deterministically.
#[must_use]
pub fn hll_type_tag(dt: &DataType) -> u8 {
    match dt {
        DataType::Dictionary(_, val) => hll_type_tag(val),
        DataType::Boolean => 1,
        DataType::Int8 => 2,
        DataType::Int16 => 3,
        DataType::Int32 => 4,
        DataType::Int64 => 5,
        DataType::UInt8 => 6,
        DataType::UInt16 => 7,
        DataType::UInt32 => 8,
        DataType::UInt64 => 9,
        DataType::Float32 => 10,
        DataType::Float64 => 11,
        DataType::Date32 => 12,
        DataType::Date64 => 13,
        DataType::Time32(_) => 14,
        DataType::Time64(_) => 15,
        DataType::Timestamp(_, _) => 16,
        DataType::Duration(_) => 17,
        DataType::Decimal128(_, _) => 18,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => 19,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => 20,
        DataType::FixedSizeBinary(_) => 21,
        _ => 0,
    }
}

/// Dense HyperLogLog sketch with precision 10 (`1,024` 1-byte registers).
///
/// Registers merge by element-wise maximum (commutative, associative,
/// idempotent), enabling exact cross-file cardinality union without summing
/// per-file NDV point estimates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hll10 {
    regs: [u8; HLL_REGISTERS],
}

impl Default for Hll10 {
    fn default() -> Self {
        Self::new()
    }
}

impl Hll10 {
    /// Creates an empty dense HLL-10 sketch (all 1,024 registers zeroed).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            regs: [0_u8; HLL_REGISTERS],
        }
    }

    /// Reconstructs an [`Hll10`] from a 1,024-byte register array, returning
    /// `None` if any register exceeds [`HLL_MAX_RANK`] (`55`).
    #[must_use]
    pub fn try_from_registers(regs: [u8; HLL_REGISTERS]) -> Option<Self> {
        regs.iter()
            .all(|&r| r <= HLL_MAX_RANK)
            .then_some(Self { regs })
    }

    /// Returns the raw 1,024 1-byte registers.
    #[inline]
    #[must_use]
    pub const fn registers(&self) -> &[u8; HLL_REGISTERS] {
        &self.regs
    }

    /// Observes a precomputed 64-bit canonical value hash.
    #[inline]
    pub fn observe_hash(&mut self, h: u64) {
        let p = u32::from(HLL_PRECISION);
        let idx = usize::try_from(h >> (64 - p)).unwrap_or(0);
        let w = h << p;
        let rank = if w == 0 {
            u8::try_from(64 - p + 1).unwrap_or(55)
        } else {
            u8::try_from(w.leading_zeros() + 1).unwrap_or(55)
        };
        if self.regs[idx] < rank {
            self.regs[idx] = rank;
        }
    }

    /// Merges `other` into `self` by register-wise maximum.
    pub fn merge(&mut self, other: &Self) {
        for (a, &b) in self.regs.iter_mut().zip(other.regs.iter()) {
            if *a < b {
                *a = b;
            }
        }
    }

    /// Computes the dense-HLL point estimate with small-range linear-counting
    /// correction.
    #[must_use]
    pub fn estimate(&self) -> u64 {
        let m = HLL_REGISTERS as f64;
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let mut sum = 0.0_f64;
        let mut zeros = 0_u32;
        for &r in &self.regs {
            sum += inv_pow2(r);
            zeros += u32::from(r == 0);
        }
        if zeros == u32::try_from(HLL_REGISTERS).unwrap_or(u32::MAX) {
            return 0;
        }
        let raw = alpha * m * m / sum;
        let est = if raw <= 2.5 * m && zeros > 0 {
            m * (m / f64::from(zeros)).ln()
        } else {
            raw
        };
        est.floor().to_u64().unwrap_or(u64::MAX).max(1)
    }

    /// Resets all 1,024 registers to zero for reuse across granules.
    #[inline]
    pub fn clear(&mut self) {
        self.regs.fill(0);
    }
}

/// Metadata identity header of one per-field `WHL2` HLL-10 register segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldHllIdentity {
    /// Algorithm tag (must be [`HLL_ALGO_DENSE`]).
    pub algo: u8,
    /// HLL precision (must be [`HLL_PRECISION`]).
    pub precision: u8,
    /// Hash version identity (must be [`HLL_HASH_XXH64_V1`]).
    pub hash_id: u8,
    /// Canonical logical scalar type tag ([`hll_type_tag`]).
    pub type_tag: u8,
    /// Iceberg / Parquet field ID (`0` when absent from schema metadata).
    pub field_id: i32,
}

impl FieldHllIdentity {
    /// Returns `true` iff `self` and `other` are register-merge compatible.
    #[must_use]
    pub const fn is_compatible_with(&self, other: &Self) -> bool {
        self.algo == other.algo
            && self.precision == other.precision
            && self.hash_id == other.hash_id
            && self.type_tag == other.type_tag
            && self.field_id == other.field_id
    }
}

/// Validated decoded per-field `WHL2` register segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFieldHll {
    /// Verified identity tags.
    pub identity: FieldHllIdentity,
    /// Exact non-null row count observed in this file.
    pub non_null_rows: u64,
    /// Exact total row count observed in this file.
    pub total_rows: u64,
    /// Dense HLL-10 registers.
    pub hll: Hll10,
}

/// One column's entry in the compact eagerly-loaded [`KEY_COL_STATS_DIR`]
/// (`WCD2`) directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnStatsDirEntry {
    /// Compact point summary (`name`, `ndv`, `top_q16`, `non_null_rows`, `total_rows`).
    pub summary: ColumnSketchSummary,
    /// Verified identity tags shared with the per-field `WHL2` register segment.
    pub identity: FieldHllIdentity,
}

/// Encodes one column's `WHL2` HLL-10 register segment, independently
/// Zstd-3-wrapping it only when complete stored bytes save at least 20%.
///
/// Returns `(segment_bytes, zstd_uncompressed_len)` where
/// `zstd_uncompressed_len == 0` means the segment is stored raw.
///
/// # Errors
///
/// Returns [`VortexFormatError::Seal`] if Zstd compression fails.
pub fn encode_field_hll_segment(
    identity: &FieldHllIdentity,
    non_null_rows: u64,
    total_rows: u64,
    hll: &Hll10,
) -> Result<(ByteBuffer, u32), VortexFormatError> {
    let mut raw = Vec::with_capacity(FIELD_HLL_HEADER_BYTES + HLL_REGISTERS);
    raw.extend_from_slice(&FIELD_HLL_MAGIC);
    raw.push(identity.algo);
    raw.push(identity.precision);
    raw.push(identity.hash_id);
    raw.push(identity.type_tag);
    raw.extend_from_slice(&identity.field_id.to_le_bytes());
    raw.extend_from_slice(&non_null_rows.to_le_bytes());
    raw.extend_from_slice(&total_rows.to_le_bytes());
    let reg_len = u32::try_from(HLL_REGISTERS)
        .map_err(|_| VortexFormatError::Seal("HLL_REGISTERS overflows u32".to_owned()))?;
    raw.extend_from_slice(&reg_len.to_le_bytes());
    raw.extend_from_slice(hll.registers());

    let raw_buf = ByteBuffer::from(raw);
    if let Some((wrapped, unc_len)) = zstd_wrap_segment(std::slice::from_ref(&raw_buf), None)
        .map_err(|err| VortexFormatError::Seal(format!("failed to wrap HLL segment: {err}")))?
        && let Ok(unc_u32) = u32::try_from(unc_len)
    {
        return Ok((wrapped, unc_u32));
    }
    Ok((raw_buf, 0))
}

/// Typed marker error returned by cache-only and metadata-only Vortex
/// [`SegmentSource`](vortex::file::SegmentSource) implementations when an
/// optional segment is not resident locally and remote I/O is disallowed.
///
/// Consumers of optional per-field segments (such as `wyrd.ndv.v1` HLL
/// unions) downcast [`std::error::Error::source`] against this type so a
/// local cache miss degrades gracefully without masking genuine storage,
/// resource, or corruption failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionalSegmentUnavailable {
    /// Segment identifier that was requested without remote I/O permission.
    pub segment_id: u32,
    /// Static reason explaining why remote I/O was not attempted.
    pub reason: &'static str,
}

impl OptionalSegmentUnavailable {
    /// Constructs a marker error for a `RangeCache` / `ImmutableFileCache` miss.
    #[must_use]
    pub const fn not_cached(segment_id: u32) -> Self {
        Self {
            segment_id,
            reason: "not cached in RangeCache",
        }
    }

    /// Constructs a marker error for a segment whose governed acquisition was
    /// refused or failed.
    #[must_use]
    pub const fn not_acquired(segment_id: u32) -> Self {
        Self {
            segment_id,
            reason: "acquisition was refused or failed",
        }
    }

    /// Constructs a marker error for a metadata-only sizing handle.
    #[must_use]
    pub const fn metadata_only(segment_id: u32) -> Self {
        Self {
            segment_id,
            reason: "unavailable on metadata-only sizing handle",
        }
    }
}

impl std::fmt::Display for OptionalSegmentUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "segment {} {}", self.segment_id, self.reason)
    }
}

impl std::error::Error for OptionalSegmentUnavailable {}

/// Returns `true` when `err` wraps [`OptionalSegmentUnavailable`] anywhere in
/// its [`std::error::Error::source`] chain.
#[must_use]
pub fn is_optional_segment_unavailable(err: &vortex::error::VortexError) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(source) = cur {
        if source
            .downcast_ref::<OptionalSegmentUnavailable>()
            .is_some()
        {
            return true;
        }
        cur = source.source();
    }
    false
}

/// Outcome of decoding an optional per-field `WHL2` HLL-10 segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldHllDecodeOutcome {
    /// Valid, version-compatible `WHL2` HLL-10 payload.
    Decoded(Box<DecodedFieldHll>),
    /// Well-formed `WHL2` frame whose `(algo, precision, hash_id)` is unknown
    /// to this reader and must degrade gracefully to directory NDV.
    Incompatible,
}

/// Decodes and validates a per-field `WHL2` HLL-10 segment (unwrapping Zstd-3
/// when `zstd_uncompressed_len > 0`), distinguishing unknown-version
/// incompatibility ([`FieldHllDecodeOutcome::Incompatible`]) from payload
/// corruption (returned as [`Err`]).
///
/// # Errors
///
/// Returns [`VortexFormatError::Vortex`] if Zstd decompression fails, the
/// payload length/magic/register count is invalid, `non_null_rows > total_rows`,
/// or any HLL register exceeds the valid maximum.
pub fn try_decode_field_hll_segment(
    bytes: &[u8],
    zstd_uncompressed_len: u32,
) -> Result<FieldHllDecodeOutcome, VortexFormatError> {
    let owned_raw;
    let payload: &[u8] = if zstd_uncompressed_len > 0 {
        let unwrapped = zstd_unwrap_segment(
            BufferHandle::new_host(ByteBuffer::copy_from(bytes)),
            u64::from(zstd_uncompressed_len),
        )
        .map_err(|err| {
            VortexFormatError::Vortex(err.with_context("corrupt Zstd-wrapped WHL2 HLL segment"))
        })?;
        owned_raw = unwrapped.to_host_sync();
        owned_raw.as_slice()
    } else {
        bytes
    };

    if payload.len() < FIELD_HLL_HEADER_BYTES {
        return Err(VortexFormatError::Vortex(vortex::error::vortex_err!(
            "truncated WHL2 HLL segment: {} bytes",
            payload.len()
        )));
    }
    if payload[..4] != FIELD_HLL_MAGIC {
        return Err(VortexFormatError::Vortex(vortex::error::vortex_err!(
            "invalid WHL2 HLL magic"
        )));
    }
    let algo = payload[4];
    let precision = payload[5];
    let hash_id = payload[6];
    let type_tag = payload[7];
    if algo != HLL_ALGO_DENSE || precision != HLL_PRECISION || hash_id != HLL_HASH_XXH64_V1 {
        return Ok(FieldHllDecodeOutcome::Incompatible);
    }
    if payload.len() != FIELD_HLL_HEADER_BYTES + HLL_REGISTERS {
        return Err(VortexFormatError::Vortex(vortex::error::vortex_err!(
            "corrupt WHL2 HLL segment length: expected {}, got {}",
            FIELD_HLL_HEADER_BYTES + HLL_REGISTERS,
            payload.len()
        )));
    }
    let field_id = i32::from_le_bytes(payload[8..12].try_into().map_err(|_| {
        VortexFormatError::Vortex(vortex::error::vortex_err!("invalid WHL2 field_id"))
    })?);
    let non_null_rows = u64::from_le_bytes(payload[12..20].try_into().map_err(|_| {
        VortexFormatError::Vortex(vortex::error::vortex_err!("invalid WHL2 non_null_rows"))
    })?);
    let total_rows = u64::from_le_bytes(payload[20..28].try_into().map_err(|_| {
        VortexFormatError::Vortex(vortex::error::vortex_err!("invalid WHL2 total_rows"))
    })?);
    let reg_len = u32::from_le_bytes(payload[28..32].try_into().map_err(|_| {
        VortexFormatError::Vortex(vortex::error::vortex_err!("invalid WHL2 reg_len"))
    })?) as usize;
    if reg_len != HLL_REGISTERS || non_null_rows > total_rows {
        return Err(VortexFormatError::Vortex(vortex::error::vortex_err!(
            "corrupt WHL2 HLL header: reg_len={reg_len}, non_null_rows={non_null_rows}, total_rows={total_rows}"
        )));
    }
    let mut regs = [0_u8; HLL_REGISTERS];
    regs.copy_from_slice(&payload[32..32 + HLL_REGISTERS]);
    let Some(hll) = Hll10::try_from_registers(regs) else {
        return Err(VortexFormatError::Vortex(vortex::error::vortex_err!(
            "corrupt WHL2 HLL register out of range"
        )));
    };
    Ok(FieldHllDecodeOutcome::Decoded(Box::new(DecodedFieldHll {
        identity: FieldHllIdentity {
            algo,
            precision,
            hash_id,
            type_tag,
            field_id,
        },
        non_null_rows,
        total_rows,
        hll,
    })))
}

/// Decodes and validates a per-field `WHL2` HLL-10 segment (unwrapping Zstd-3
/// when `zstd_uncompressed_len > 0`), returning `None` on any corruption,
/// unknown algorithm/precision/hash, count violation, or trailing bytes.
#[must_use]
pub fn decode_field_hll_segment(
    bytes: &[u8],
    zstd_uncompressed_len: u32,
) -> Option<DecodedFieldHll> {
    match try_decode_field_hll_segment(bytes, zstd_uncompressed_len) {
        Ok(FieldHllDecodeOutcome::Decoded(decoded)) => Some(*decoded),
        Ok(FieldHllDecodeOutcome::Incompatible) | Err(_) => None,
    }
}

/// Merges compatible per-file [`DecodedFieldHll`] records by register-wise
/// maximum, returning `None` if `parts` is empty or any file has an
/// incompatible `(algo, precision, hash_id, type_tag, field_id)` identity.
#[must_use]
pub fn merge_decoded_field_hlls(parts: &[DecodedFieldHll]) -> Option<Hll10> {
    let first = parts.first()?;
    let mut union = first.hll.clone();
    for part in &parts[1..] {
        if !first.identity.is_compatible_with(&part.identity) {
            return None;
        }
        union.merge(&part.hll);
    }
    Some(union)
}

/// Encodes the compact eagerly-loaded [`KEY_COL_STATS_DIR`] (`WCD2`) directory.
///
/// # Errors
///
/// Returns [`VortexFormatError::Seal`] if entry count or key lengths overflow
/// wire integer bounds.
pub fn encode_stats_dir_v2(
    entries: &[ColumnStatsDirEntry],
) -> Result<ByteBuffer, VortexFormatError> {
    let count = u32::try_from(entries.len())
        .map_err(|_| VortexFormatError::Seal("too many WCD2 directory entries".to_owned()))?;
    let mut buf = Vec::with_capacity(8 + entries.len().saturating_mul(64));
    buf.extend_from_slice(&STATS_DIR_MAGIC);
    buf.extend_from_slice(&count.to_le_bytes());
    for entry in entries {
        let name_bytes = entry.summary.name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).map_err(|_| {
            VortexFormatError::Seal(format!("column name {} exceeds u16", entry.summary.name))
        })?;
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(name_bytes);
        buf.extend_from_slice(&entry.identity.field_id.to_le_bytes());
        buf.push(entry.identity.algo);
        buf.push(entry.identity.precision);
        buf.push(entry.identity.hash_id);
        buf.push(entry.identity.type_tag);
        buf.extend_from_slice(&entry.summary.ndv.to_le_bytes());
        buf.extend_from_slice(&entry.summary.top_q16.to_le_bytes());
        buf.extend_from_slice(&entry.summary.non_null_rows.to_le_bytes());
        buf.extend_from_slice(&entry.summary.total_rows.to_le_bytes());
    }
    Ok(ByteBuffer::from(buf))
}

/// Decodes and validates a [`KEY_COL_STATS_DIR`] (`WCD2`) directory payload.
#[must_use]
pub fn decode_stats_dir_v2(bytes: &[u8]) -> Option<Vec<ColumnStatsDirEntry>> {
    if bytes.len() < 8 || bytes.get(..4)? != STATS_DIR_MAGIC {
        return None;
    }
    let count = usize::try_from(u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?)).ok()?;
    let mut cursor = 8_usize;
    let mut out = Vec::with_capacity(count.min(1024));
    let mut seen_names = HashSet::with_capacity(count.min(1024));
    for _ in 0..count {
        let name_len = usize::from(u16::from_le_bytes(
            bytes.get(cursor..cursor.checked_add(2)?)?.try_into().ok()?,
        ));
        cursor += 2;
        let name_end = cursor.checked_add(name_len)?;
        let name = std::str::from_utf8(bytes.get(cursor..name_end)?)
            .ok()?
            .to_owned();
        if !seen_names.insert(name.clone()) {
            return None;
        }
        cursor = name_end;
        let field_id =
            i32::from_le_bytes(bytes.get(cursor..cursor.checked_add(4)?)?.try_into().ok()?);
        cursor += 4;
        let algo = *bytes.get(cursor)?;
        let precision = *bytes.get(cursor + 1)?;
        let hash_id = *bytes.get(cursor + 2)?;
        let type_tag = *bytes.get(cursor + 3)?;
        cursor += 4;
        if algo != HLL_ALGO_DENSE || precision != HLL_PRECISION || hash_id != HLL_HASH_XXH64_V1 {
            return None;
        }
        let ndv = u64::from_le_bytes(bytes.get(cursor..cursor.checked_add(8)?)?.try_into().ok()?);
        cursor += 8;
        let top_q16 =
            u16::from_le_bytes(bytes.get(cursor..cursor.checked_add(2)?)?.try_into().ok()?);
        cursor += 2;
        let non_null_rows =
            u64::from_le_bytes(bytes.get(cursor..cursor.checked_add(8)?)?.try_into().ok()?);
        cursor += 8;
        let total_rows =
            u64::from_le_bytes(bytes.get(cursor..cursor.checked_add(8)?)?.try_into().ok()?);
        cursor += 8;

        if non_null_rows > total_rows
            || ndv > non_null_rows
            || (non_null_rows == 0 && (ndv != 0 || top_q16 != 0))
        {
            return None;
        }
        out.push(ColumnStatsDirEntry {
            summary: ColumnSketchSummary {
                name,
                ndv,
                top_q16,
                non_null_rows,
                total_rows,
            },
            identity: FieldHllIdentity {
                algo,
                precision,
                hash_id,
                type_tag,
                field_id,
            },
        });
    }
    (cursor == bytes.len()).then_some(out)
}
