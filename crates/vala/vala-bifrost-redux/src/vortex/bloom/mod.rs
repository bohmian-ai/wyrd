// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! `wyrd.bloom.v2` (and backwards-compatible `wyrd.bloom.v1`): split-block Bloom filters over one
//! column.
//!
//! [`WyrdBloom`] (`wyrd.bloom.v2`) is the default layout written by [`writer::WyrdBloomStrategy`].
//! It wraps the column's ordinary data layout as its only child and stores **at most one packed
//! segment** per column containing:
//! - a 16-byte header (`magic = "WBL2"`, `algorithm`, `summary_len`, `block_count`),
//! - a file-level summary Parquet split-block Bloom filter (`Sbbf`) over every non-null value in
//!   the column, and
//! - coarse sub-block `Sbbf` bitsets covering at most [`BLOOM_V2_BLOCK_ROWS`] rows each (omitted
//!   when the column fits in a single block, where the summary filter *is* the block filter, or
//!   when a very large column would exceed [`BLOOM_V2_MAX_PACKED_BYTES`]).
//!
//! Because every filter for the column lives in one segment, probing a file costs strictly **1**
//! segment/cache lookup even for multi-gigabyte compacted files, and non-matching files are
//! rejected by the file-level summary filter without touching any sub-block.
//!
//! [`WyrdBloomV1`] (`wyrd.bloom.v1`) remains registered so previously written per-zone Bloom files
//! continue to decode and prune identically.
//!
//! A directory that does not decode or does not validate leaves the column without Bloom filters,
//! as Parquet skips a Bloom header it cannot read: the file still opens and every predicate is
//! evaluated by the data child.

mod plan;
mod reader;
pub mod writer;

use std::sync::Arc;

use parquet::bloom_filter::BITSET_MAX_LENGTH;
use parquet::bloom_filter::BITSET_MIN_LENGTH;
use prost::Message;
use twox_hash::XxHash64;
use vortex::array::DeserializeMetadata;
use vortex::array::SerializeMetadata;
use vortex::array::dtype::DType;
use vortex::array::dtype::Nullability;
use vortex::array::dtype::PType;
use vortex::array::scalar::Scalar;
use vortex::error::VortexResult;
use vortex::error::vortex_bail;
use vortex::error::vortex_ensure;
use vortex::error::vortex_ensure_eq;
use vortex::error::vortex_err;
use vortex::layout::Layout;
use vortex::layout::LayoutChildType;
use vortex::layout::LayoutDeserializeArgs;
use vortex::layout::LayoutId;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutReaderRef;
use vortex::layout::VTable;
use vortex::layout::segments::SegmentId;
use vortex::layout::segments::SegmentSource;
use vortex::scan::plan::PlanRef;
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

use crate::vortex::bloom::reader::BloomV1Reader;
use crate::vortex::bloom::reader::BloomV2Reader;

/// The most rows one `wyrd.bloom.v1` Bloom zone covers.
pub const MAX_ZONE_ROWS: usize = 8192;

/// The most rows one `wyrd.bloom.v2` coarse Bloom sub-block covers (256K rows).
pub const BLOOM_V2_BLOCK_ROWS: usize = 262_144;

/// Initial size in bytes of the `wyrd.bloom.v2` file-level summary filter before folding to the
/// target false-positive probability at EOF (2 MiB).
pub(crate) const BLOOM_V2_SUMMARY_INITIAL_BYTES: usize = 2 * 1024 * 1024;

/// Maximum packed segment size in bytes for one `wyrd.bloom.v2` column (4 MiB, matching
/// `RangeCache::MAX_CACHED_RANGE_BYTES` so every Bloom segment stays cacheable).
pub(crate) const BLOOM_V2_MAX_PACKED_BYTES: usize = 4 * 1024 * 1024;

/// Magic header prefix of a `wyrd.bloom.v2` packed segment.
pub(crate) const PACKED_MAGIC: [u8; 4] = *b"WBL2";

/// Fixed byte length of the `wyrd.bloom.v2` packed segment header:
/// `magic (4) + algorithm (4) + summary_len (4) + block_count (4)`.
pub(crate) const PACKED_HEADER_BYTES: usize = 16;

/// The only Bloom algorithm version: Parquet's split-block filter with XXH64, seed zero.
pub const ALGORITHM_V1: u32 = 1;

/// The physical type families a `wyrd.bloom.v1` / `wyrd.bloom.v2` filter indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BloomType {
    /// Non-nullable or nullable `i32`.
    Int32,
    /// Non-nullable or nullable `i64`.
    Int64,
    /// UTF-8 strings.
    Utf8,
    /// Variable-length binary.
    Binary,
    /// Fixed-width binary: a fixed-size list of non-nullable `u8`, optionally as extension
    /// storage, such as a UUID.
    FixedSizeBinary(u32),
}

impl BloomType {
    /// The family of `dtype`, or `None` if Bloom filters do not index it.
    pub fn for_dtype(dtype: &DType) -> Option<Self> {
        match dtype {
            DType::Primitive(PType::I32, _) => Some(Self::Int32),
            DType::Primitive(PType::I64, _) => Some(Self::Int64),
            DType::Utf8(_) => Some(Self::Utf8),
            DType::Binary(_) => Some(Self::Binary),
            DType::FixedSizeList(element, width, _)
                if **element == DType::Primitive(PType::U8, Nullability::NonNullable) =>
            {
                Some(Self::FixedSizeBinary(*width))
            }
            DType::Extension(ext) => Self::for_dtype(ext.storage_dtype())
                .filter(|kind| matches!(kind, Self::FixedSizeBinary(_))),
            _ => None,
        }
    }

    /// The `(code, fixed width)` this family is serialized as.
    fn to_code(self) -> (i32, u32) {
        match self {
            Self::Int32 => (1, 0),
            Self::Int64 => (2, 0),
            Self::Utf8 => (3, 0),
            Self::Binary => (4, 0),
            Self::FixedSizeBinary(width) => (5, width),
        }
    }

    fn from_code(code: i32, width: u32) -> VortexResult<Self> {
        Ok(match (code, width) {
            (1, 0) => Self::Int32,
            (2, 0) => Self::Int64,
            (3, 0) => Self::Utf8,
            (4, 0) => Self::Binary,
            (5, width) => Self::FixedSizeBinary(width),
            _ => vortex_bail!("Unknown Bloom physical type {code} with width {width}"),
        })
    }

    /// The Bloom value of a predicate literal, or `None` when the literal is null or not exactly
    /// a value of this column type, in which case it proves nothing.
    fn literal_value(self, column: &DType, literal: &Scalar) -> Option<BloomValue<'static>> {
        if literal.is_null() || !literal.dtype().eq_ignore_nullability(column) {
            return None;
        }
        match self {
            Self::Int32 => literal
                .as_primitive()
                .typed_value::<i32>()
                .map(BloomValue::Int32),
            Self::Int64 => literal
                .as_primitive()
                .typed_value::<i64>()
                .map(BloomValue::Int64),
            Self::Utf8 => literal
                .as_utf8()
                .value()
                .map(|value| BloomValue::Owned(value.as_bytes().to_vec())),
            Self::Binary => literal
                .as_binary()
                .value()
                .map(|value| BloomValue::Owned(value.to_vec())),
            Self::FixedSizeBinary(_) => {
                let storage = match literal.dtype() {
                    DType::Extension(_) => literal.as_extension().to_storage_scalar(),
                    _ => literal.clone(),
                };
                storage
                    .as_list()
                    .elements()?
                    .iter()
                    .map(|byte| byte.as_primitive().typed_value::<u8>())
                    .collect::<Option<Vec<u8>>>()
                    .map(BloomValue::Owned)
            }
        }
    }
}

/// One value as the Bloom filter sees it.
///
/// Both the writer and the predicate lookup hash a value through [`BloomValue::with_bytes`], so a
/// value inserted by the writer is always found by a lookup for the same value.
#[derive(Clone, Debug)]
pub enum BloomValue<'a> {
    /// An `i32`, hashed as little-endian two's-complement bytes.
    Int32(i32),
    /// An `i64`, hashed as little-endian two's-complement bytes.
    Int64(i64),
    /// UTF-8 or binary value bytes, hashed exactly.
    Bytes(&'a [u8]),
    /// Owned UTF-8 or binary value bytes, hashed exactly.
    Owned(Vec<u8>),
}

impl BloomValue<'_> {
    /// Call `f` with the bytes this value is hashed as.
    pub fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        match self {
            Self::Int32(value) => f(&value.to_le_bytes()),
            Self::Int64(value) => f(&value.to_le_bytes()),
            Self::Bytes(bytes) => f(bytes),
            Self::Owned(bytes) => f(bytes),
        }
    }
}

/// The filter length for `values` distinct values at false-positive probability `fpp`.
///
/// This is the size Parquet's split-block filter chooses, except that a filter longer than
/// Parquet's maximum is an error instead of being clamped to a shorter filter whose
/// false-positive rate would exceed `fpp`.
///
/// # Errors
///
/// Returns an error if `fpp` is not strictly between zero and one, or the filter would exceed
/// the maximum length.
pub fn filter_bytes(values: u64, fpp: f64) -> VortexResult<usize> {
    vortex_ensure!(
        fpp > 0.0 && fpp < 1.0,
        "Bloom false-positive probability must be in (0, 1), got {fpp}"
    );
    #[expect(
        clippy::cast_precision_loss,
        reason = "values counts rows in a single Bloom block or file, well within f64 exact range"
    )]
    let bits = -8.0 * values as f64 / (1.0 - fpp.powf(1.0 / 8.0)).ln();
    let max = BITSET_MAX_LENGTH as f64;
    vortex_ensure!(
        bits.is_finite() && bits / 8.0 <= max,
        "Bloom filter for {values} values at fpp {fpp} exceeds {BITSET_MAX_LENGTH} bytes"
    );
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bits is finite, non-negative and at most 8 * BITSET_MAX_LENGTH"
    )]
    let bytes = (bits / 8.0) as usize;
    let bytes = bytes.max(BITSET_MIN_LENGTH).next_power_of_two();
    vortex_ensure!(
        bytes <= BITSET_MAX_LENGTH,
        "Bloom filter for {values} values at fpp {fpp} exceeds {BITSET_MAX_LENGTH} bytes"
    );
    Ok(bytes)
}

/// Returns whether `len` is a valid Parquet split-block Bloom filter bitset length.
pub(crate) fn is_valid_bitset_length(len: usize) -> bool {
    (BITSET_MIN_LENGTH..=BITSET_MAX_LENGTH).contains(&len) && len.is_power_of_two()
}

/// Byte width of one Parquet split-block Bloom filter (`Sbbf`) 256-bit block.
pub(crate) const SBBF_BLOCK_BYTES: usize = 32;

/// Parquet SBBF xxHash64 seed.
const SBBF_SEED: u64 = 0;
/// Parquet SBBF word-bit selection salts.
const SBBF_SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

/// Computes the Parquet SBBF 64-bit xxHash64 digest for `value` without allocation.
#[must_use]
pub(crate) fn sbbf_hash_value(value: &BloomValue<'_>) -> u64 {
    value.with_bytes(|bytes| XxHash64::oneshot(SBBF_SEED, bytes))
}

/// Maps `hash` to its 32-byte block index inside an SBBF filter of `num_blocks` blocks.
#[must_use]
pub(crate) fn sbbf_block_index(num_blocks: usize, hash: u64) -> usize {
    let blocks = u64::try_from(num_blocks).unwrap_or(u64::MAX);
    let idx = ((hash >> 32).saturating_mul(blocks)) >> 32;
    usize::try_from(idx).unwrap_or(0)
}

/// Probes one borrowed 32-byte SBBF block slice for `hash` without heap allocation.
#[must_use]
pub(crate) fn sbbf_check_block(block: &[u8; SBBF_BLOCK_BYTES], hash: u64) -> bool {
    let hash_low = u32::try_from(hash & 0xffff_ffff).unwrap_or(0);
    for (word_idx, salt) in SBBF_SALT.iter().enumerate() {
        let off = word_idx * 4;
        let word = u32::from_le_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        let bit = 1_u32 << (hash_low.wrapping_mul(*salt) >> 27);
        if (word & bit) == 0 {
            return false;
        }
    }
    true
}

// ============================================================================
// wyrd.bloom.v2 — Packed single-segment multi-block Bloom layout (default)
// ============================================================================

/// One coarse sub-block inside a `wyrd.bloom.v2` packed segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomBlock {
    /// The first row of the block.
    pub start: u64,
    /// The number of rows in the block.
    pub count: u64,
    /// The number of non-null values in the block.
    pub values: u64,
    /// Byte offset of this block's `Sbbf` bitset inside the packed segment, or zero when
    /// `bitset_length == 0`.
    pub bitset_offset: usize,
    /// Byte length of this block's `Sbbf` bitset, or zero when the block has no values or relies
    /// on the file-level summary filter alone.
    pub bitset_length: usize,
}

/// The validated directory of a `wyrd.bloom.v2` layout.
#[derive(Clone, Debug)]
pub struct BloomData {
    field_id: i32,
    kind: BloomType,
    fpp: f64,
    total_values: u64,
    summary_bitset_length: usize,
    packed_segment_length: usize,
    segment: Option<SegmentId>,
    blocks: Arc<[BloomBlock]>,
}

impl BloomData {
    /// The column's field ID.
    #[must_use]
    pub fn field_id(&self) -> i32 {
        self.field_id
    }

    /// The column's physical type family.
    #[must_use]
    pub fn kind(&self) -> BloomType {
        self.kind
    }

    /// The false-positive probability every filter was sized for.
    #[must_use]
    pub fn fpp(&self) -> f64 {
        self.fpp
    }

    /// Total non-null values indexed by the file-level summary filter.
    #[must_use]
    pub fn total_values(&self) -> u64 {
        self.total_values
    }

    /// Byte length of the file-level summary `Sbbf` bitset, zero iff `total_values == 0`.
    #[must_use]
    pub fn summary_bitset_length(&self) -> usize {
        self.summary_bitset_length
    }

    /// Total byte length of the single packed segment, zero iff `total_values == 0`.
    #[must_use]
    pub fn packed_segment_length(&self) -> usize {
        self.packed_segment_length
    }

    /// The single packed segment holding the summary and sub-block filters, present iff
    /// `total_values > 0`.
    #[must_use]
    pub fn segment(&self) -> Option<SegmentId> {
        self.segment
    }

    /// The coarse sub-blocks, in row order.
    #[must_use]
    pub fn blocks(&self) -> &[BloomBlock] {
        &self.blocks
    }
}

/// The `wyrd.bloom.v2` layout vtable (single packed segment: header + summary + coarse blocks).
#[derive(Clone, Debug)]
pub struct WyrdBloom;

/// A column with a packed single-segment `wyrd.bloom.v2` Bloom filter over its data child.
pub type WyrdBloomLayout = Layout<WyrdBloom>;

impl VTable for WyrdBloom {
    /// The validated directory, or `None` when the column has no readable Bloom filters.
    type LayoutData = Option<BloomData>;
    type Metadata = BloomV2Metadata;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.bloom.v2");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        let Some(layout) = Option::as_ref(layout) else {
            return BloomV2Metadata(BloomV2LayoutMetadata::default());
        };
        let (physical_type, fixed_width) = layout.kind.to_code();
        let blocks = layout
            .blocks
            .iter()
            .map(|block| BloomBlockMetadata {
                row_start: block.start,
                row_count: block.count,
                value_count: block.values,
                bitset_offset: block.bitset_offset as u64,
                bitset_length: block.bitset_length as u64,
            })
            .collect();
        BloomV2Metadata(BloomV2LayoutMetadata {
            field_id: layout.field_id,
            physical_type,
            fixed_width,
            fpp: layout.fpp,
            algorithm: ALGORITHM_V1,
            total_values: layout.total_values,
            summary_bitset_length: layout.summary_bitset_length as u64,
            packed_segment_length: layout.packed_segment_length as u64,
            blocks,
        })
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        metadata: &VortexResult<BloomV2LayoutMetadata>,
    ) -> VortexResult<Self::LayoutData> {
        let directory = match metadata {
            Ok(metadata) => metadata.validate(args.dtype, args.row_count, &args.segment_ids),
            Err(error) => Err(vortex_err!("Bloom v2 directory does not decode: {error}")),
        };
        let data = match directory {
            Ok(directory) => Some(directory),
            Err(error) => {
                tracing::debug!(%error, "reading a column with a malformed Bloom v2 directory as unindexed");
                None
            }
        };
        vortex_ensure_eq!(
            args.children.nchildren(),
            1,
            "Bloom v2 layout must have exactly one data child"
        );
        let child = args.children.child(0, args.dtype)?;
        vortex_ensure_eq!(
            child.row_count(),
            args.row_count,
            "Bloom v2 data child row count does not match parent"
        );
        Ok(data)
    }

    fn child_dtype(layout: &Layout<Self>, _slot: usize) -> VortexResult<DType> {
        Ok(layout.dtype().clone())
    }

    fn child_type(_layout: &Layout<Self>, _slot: usize) -> LayoutChildType {
        LayoutChildType::Transparent("data".into())
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        Ok(Arc::new(BloomV2Reader::try_new(
            layout.clone(),
            name,
            segment_source,
            session,
            ctx,
        )?))
    }

    fn new_plan(layout: &Layout<Self>) -> VortexResult<PlanRef> {
        plan::bloom_v2_plan(layout)
    }
}

/// Whether `layout`'s Bloom filter may contain the value hashed as `value`, through the same
/// probe [`BloomV2Reader`] prunes an equality literal with.
///
/// # Errors
///
/// Returns an error when the directory does not validate or the packed filter cannot be read.
#[cfg(feature = "test-support")]
pub(crate) async fn may_contain(
    layout: &WyrdBloomLayout,
    segment_source: Arc<dyn SegmentSource>,
    session: &VortexSession,
    value: &[u8],
) -> VortexResult<bool> {
    BloomV2Reader::try_new(
        layout.clone(),
        Arc::from("bloom probe"),
        segment_source,
        session,
        &LayoutReaderContext::default(),
    )?
    .may_contain(value)
    .await
}

/// The serialized directory of the `wyrd.bloom.v2` layout.
///
/// Decoding never fails the layout: bytes that are not a directory reach
/// [`WyrdBloom::deserialize`] as an error, which reads the column as having no Bloom filters.
#[derive(Debug)]
pub struct BloomV2Metadata(pub BloomV2LayoutMetadata);

impl SerializeMetadata for BloomV2Metadata {
    fn serialize(self) -> Vec<u8> {
        self.0.encode_to_vec()
    }
}

impl DeserializeMetadata for BloomV2Metadata {
    type Output = VortexResult<BloomV2LayoutMetadata>;

    fn deserialize(metadata: &[u8]) -> VortexResult<Self::Output> {
        Ok(BloomV2LayoutMetadata::decode(metadata).map_err(Into::into))
    }
}

/// Serialized directory of the `wyrd.bloom.v2` layout.
#[derive(Clone, prost::Message)]
pub struct BloomV2LayoutMetadata {
    /// The column's field ID.
    #[prost(int32, tag = "1")]
    field_id: i32,
    /// The physical type family code.
    #[prost(int32, tag = "2")]
    physical_type: i32,
    /// The value width of a fixed-width binary family, otherwise zero.
    #[prost(uint32, tag = "3")]
    fixed_width: u32,
    /// The false-positive probability every filter was sized for.
    #[prost(double, tag = "4")]
    fpp: f64,
    /// The Bloom algorithm version.
    #[prost(uint32, tag = "5")]
    algorithm: u32,
    /// Total non-null values indexed in the column.
    #[prost(uint64, tag = "6")]
    total_values: u64,
    /// Byte length of the file-level summary bitset, zero iff `total_values == 0`.
    #[prost(uint64, tag = "7")]
    summary_bitset_length: u64,
    /// Byte length of the packed segment, zero iff `total_values == 0`.
    #[prost(uint64, tag = "8")]
    packed_segment_length: u64,
    /// The coarse sub-blocks, in row order.
    #[prost(message, repeated, tag = "9")]
    blocks: Vec<BloomBlockMetadata>,
}

/// Serialized directory entry for one `wyrd.bloom.v2` coarse sub-block.
#[derive(Clone, prost::Message)]
pub struct BloomBlockMetadata {
    #[prost(uint64, tag = "1")]
    row_start: u64,
    #[prost(uint64, tag = "2")]
    row_count: u64,
    #[prost(uint64, tag = "3")]
    value_count: u64,
    #[prost(uint64, tag = "4")]
    bitset_offset: u64,
    #[prost(uint64, tag = "5")]
    bitset_length: u64,
}

impl BloomV2LayoutMetadata {
    /// Validate the `wyrd.bloom.v2` directory against `dtype`, `row_count`, and `segments` before
    /// any segment is read.
    fn validate(
        &self,
        dtype: &DType,
        row_count: u64,
        segments: &[SegmentId],
    ) -> VortexResult<BloomData> {
        let kind = BloomType::from_code(self.physical_type, self.fixed_width)?;
        vortex_ensure!(
            BloomType::for_dtype(dtype) == Some(kind),
            "Bloom v2 physical type {kind:?} does not index column type {dtype}"
        );
        vortex_ensure_eq!(
            self.algorithm,
            ALGORITHM_V1,
            "Unsupported Bloom algorithm version"
        );
        filter_bytes(0, self.fpp)?;

        let summary_bitset_length = usize::try_from(self.summary_bitset_length)?;
        let packed_segment_length = usize::try_from(self.packed_segment_length)?;

        let segment = if self.total_values == 0 {
            vortex_ensure!(
                summary_bitset_length == 0 && packed_segment_length == 0 && segments.is_empty(),
                "Bloom v2 column with no values must not carry a packed segment"
            );
            None
        } else {
            vortex_ensure_eq!(
                segments.len(),
                1,
                "Bloom v2 column with values must carry exactly one packed segment"
            );
            vortex_ensure!(
                is_valid_bitset_length(summary_bitset_length),
                "Bloom v2 summary bitset length {summary_bitset_length} is invalid"
            );
            let min_packed = PACKED_HEADER_BYTES
                .checked_add(summary_bitset_length)
                .ok_or_else(|| vortex_err!("Bloom v2 packed length overflow"))?;
            vortex_ensure!(
                packed_segment_length >= min_packed,
                "Bloom v2 packed segment length {packed_segment_length} is smaller than header + summary ({min_packed})"
            );
            Some(segments[0])
        };

        let mut blocks = Vec::with_capacity(self.blocks.len());
        let mut next_row = 0u64;
        let mut total_values = 0u64;
        for (idx, block) in self.blocks.iter().enumerate() {
            vortex_ensure!(
                block.row_start == next_row,
                "Bloom v2 block {idx} starts at row {} instead of {next_row}",
                block.row_start
            );
            vortex_ensure!(
                block.row_count > 0 && block.row_count <= BLOOM_V2_BLOCK_ROWS as u64,
                "Bloom v2 block {idx} has {} rows, outside 1..={BLOOM_V2_BLOCK_ROWS}",
                block.row_count
            );
            vortex_ensure!(
                block.value_count <= block.row_count,
                "Bloom v2 block {idx} has more values than rows"
            );
            let bitset_offset = usize::try_from(block.bitset_offset)?;
            let bitset_length = usize::try_from(block.bitset_length)?;
            if block.value_count == 0 {
                vortex_ensure!(
                    bitset_offset == 0 && bitset_length == 0,
                    "Bloom v2 block {idx} has no values but declares a bitset"
                );
            } else if bitset_length == 0 {
                vortex_ensure!(
                    bitset_offset == 0,
                    "Bloom v2 block {idx} has zero bitset_length with non-zero offset"
                );
            } else {
                vortex_ensure!(
                    is_valid_bitset_length(bitset_length),
                    "Bloom v2 block {idx} bitset length {bitset_length} is invalid"
                );
                let end = bitset_offset
                    .checked_add(bitset_length)
                    .ok_or_else(|| vortex_err!("Bloom v2 block {idx} bitset offset overflow"))?;
                vortex_ensure!(
                    bitset_offset >= PACKED_HEADER_BYTES && end <= packed_segment_length,
                    "Bloom v2 block {idx} bitset range {bitset_offset}..{end} exceeds packed segment length {packed_segment_length}"
                );
            }
            blocks.push(BloomBlock {
                start: block.row_start,
                count: block.row_count,
                values: block.value_count,
                bitset_offset,
                bitset_length,
            });
            next_row = next_row
                .checked_add(block.row_count)
                .ok_or_else(|| vortex_err!("Bloom v2 block rows overflow"))?;
            total_values = total_values
                .checked_add(block.value_count)
                .ok_or_else(|| vortex_err!("Bloom v2 value count overflow"))?;
        }
        vortex_ensure_eq!(
            next_row,
            row_count,
            "Bloom v2 blocks do not cover the column rows"
        );
        vortex_ensure_eq!(
            total_values,
            self.total_values,
            "Bloom v2 total_values does not match sum of block values"
        );

        Ok(BloomData {
            field_id: self.field_id,
            kind,
            fpp: self.fpp,
            total_values: self.total_values,
            summary_bitset_length,
            packed_segment_length,
            segment,
            blocks: blocks.into(),
        })
    }
}

// ============================================================================
// wyrd.bloom.v1 — Backwards-compatible per-zone Bloom layout (read support)
// ============================================================================

/// One `wyrd.bloom.v1` Bloom zone: a run of rows and its filter.
#[derive(Clone, Debug)]
pub struct BloomZone {
    /// The first row of the zone.
    pub start: u64,
    /// The number of rows in the zone.
    pub count: u64,
    /// The number of non-null values in the zone.
    pub values: u64,
    /// The filter bitset length in bytes, zero exactly when the zone has no values.
    pub bitset_length: usize,
    /// The filter segment, present exactly when the zone has values.
    pub segment: Option<SegmentId>,
}

/// The validated directory of a `wyrd.bloom.v1` layout.
#[derive(Clone, Debug)]
pub struct BloomV1Data {
    field_id: i32,
    kind: BloomType,
    fpp: f64,
    zones: Arc<[BloomZone]>,
}

impl BloomV1Data {
    /// The column's field ID.
    #[must_use]
    pub fn field_id(&self) -> i32 {
        self.field_id
    }

    /// The column's physical type family.
    #[must_use]
    pub fn kind(&self) -> BloomType {
        self.kind
    }

    /// The false-positive probability every filter was sized for.
    #[must_use]
    pub fn fpp(&self) -> f64 {
        self.fpp
    }

    /// The zones, in row order.
    #[must_use]
    pub fn zones(&self) -> &[BloomZone] {
        &self.zones
    }
}

/// The backwards-compatible `wyrd.bloom.v1` layout vtable.
#[derive(Clone, Debug)]
pub struct WyrdBloomV1;

/// A column with legacy per-zone `wyrd.bloom.v1` Bloom filters over its data child.
pub type WyrdBloomV1Layout = Layout<WyrdBloomV1>;

impl VTable for WyrdBloomV1 {
    /// The validated directory, or `None` when the column has no readable Bloom filters.
    type LayoutData = Option<BloomV1Data>;
    type Metadata = BloomMetadata;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.bloom.v1");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        let Some(layout) = Option::as_ref(layout) else {
            return BloomMetadata(BloomLayoutMetadata::default());
        };
        let (physical_type, fixed_width) = layout.kind.to_code();
        let mut segment = 0;
        let zones = layout
            .zones
            .iter()
            .map(|zone| BloomZoneMetadata {
                row_start: zone.start,
                row_count: zone.count,
                value_count: zone.values,
                bitset_length: zone.bitset_length as u64,
                segment: zone.segment.map(|_| {
                    segment += 1;
                    segment - 1
                }),
            })
            .collect();
        BloomMetadata(BloomLayoutMetadata {
            field_id: layout.field_id,
            physical_type,
            fixed_width,
            fpp: layout.fpp,
            algorithm: ALGORITHM_V1,
            zones,
        })
    }

    fn deserialize(
        &self,
        args: &LayoutDeserializeArgs<'_>,
        metadata: &VortexResult<BloomLayoutMetadata>,
    ) -> VortexResult<Self::LayoutData> {
        let directory = match metadata {
            Ok(metadata) => metadata.validate(args.dtype, args.row_count, &args.segment_ids),
            Err(error) => Err(vortex_err!("Bloom directory does not decode: {error}")),
        };
        let data = match directory {
            Ok(directory) => Some(directory),
            Err(error) => {
                tracing::debug!(%error, "reading a column with a malformed Bloom directory as unindexed");
                None
            }
        };
        vortex_ensure_eq!(
            args.children.nchildren(),
            1,
            "Bloom layout must have exactly one data child"
        );
        let child = args.children.child(0, args.dtype)?;
        vortex_ensure_eq!(
            child.row_count(),
            args.row_count,
            "Bloom data child row count does not match parent"
        );
        Ok(data)
    }

    fn child_dtype(layout: &Layout<Self>, _slot: usize) -> VortexResult<DType> {
        Ok(layout.dtype().clone())
    }

    fn child_type(_layout: &Layout<Self>, _slot: usize) -> LayoutChildType {
        LayoutChildType::Transparent("data".into())
    }

    fn new_reader(
        layout: &Layout<Self>,
        name: Arc<str>,
        segment_source: Arc<dyn SegmentSource>,
        session: &VortexSession,
        ctx: &LayoutReaderContext,
    ) -> VortexResult<LayoutReaderRef> {
        Ok(Arc::new(BloomV1Reader::try_new(
            layout.clone(),
            name,
            segment_source,
            session,
            ctx,
        )?))
    }

    fn new_plan(layout: &Layout<Self>) -> VortexResult<PlanRef> {
        let data = layout
            .slot(0)?
            .ok_or_else(|| vortex_err!("Bloom v1 layout has no data child"))?;
        data.new_plan()
    }
}

/// The serialized directory of the `wyrd.bloom.v1` layout.
///
/// Decoding never fails the layout: bytes that are not a directory reach
/// [`WyrdBloomV1::deserialize`] as an error, which reads the column as having no Bloom filters.
#[derive(Debug)]
pub struct BloomMetadata(pub BloomLayoutMetadata);

impl SerializeMetadata for BloomMetadata {
    fn serialize(self) -> Vec<u8> {
        self.0.encode_to_vec()
    }
}

impl DeserializeMetadata for BloomMetadata {
    type Output = VortexResult<BloomLayoutMetadata>;

    fn deserialize(metadata: &[u8]) -> VortexResult<Self::Output> {
        Ok(BloomLayoutMetadata::decode(metadata).map_err(Into::into))
    }
}

/// Serialized directory of the `wyrd.bloom.v1` layout.
#[derive(Clone, prost::Message)]
pub struct BloomLayoutMetadata {
    /// The column's field ID.
    #[prost(int32, tag = "1")]
    field_id: i32,
    /// The physical type family code.
    #[prost(int32, tag = "2")]
    physical_type: i32,
    /// The value width of a fixed-width binary family, otherwise zero.
    #[prost(uint32, tag = "3")]
    fixed_width: u32,
    /// The false-positive probability every filter was sized for.
    #[prost(double, tag = "4")]
    fpp: f64,
    /// The Bloom algorithm version.
    #[prost(uint32, tag = "5")]
    algorithm: u32,
    /// The zones, in row order.
    #[prost(message, repeated, tag = "6")]
    zones: Vec<BloomZoneMetadata>,
}

/// Serialized directory entry for one `wyrd.bloom.v1` Bloom zone.
#[derive(Clone, prost::Message)]
pub struct BloomZoneMetadata {
    #[prost(uint64, tag = "1")]
    row_start: u64,
    #[prost(uint64, tag = "2")]
    row_count: u64,
    #[prost(uint64, tag = "3")]
    value_count: u64,
    #[prost(uint64, tag = "4")]
    bitset_length: u64,
    /// The index of the zone's filter among the layout's segments.
    #[prost(uint32, optional, tag = "5")]
    segment: Option<u32>,
}

impl BloomLayoutMetadata {
    /// Validate the `wyrd.bloom.v1` directory against the column `dtype`, its `row_count` and
    /// the layout's `segments`, before any filter is read.
    fn validate(
        &self,
        dtype: &DType,
        row_count: u64,
        segments: &[SegmentId],
    ) -> VortexResult<BloomV1Data> {
        let kind = BloomType::from_code(self.physical_type, self.fixed_width)?;
        vortex_ensure!(
            BloomType::for_dtype(dtype) == Some(kind),
            "Bloom physical type {kind:?} does not index column type {dtype}"
        );
        vortex_ensure_eq!(
            self.algorithm,
            ALGORITHM_V1,
            "Unsupported Bloom algorithm version"
        );
        filter_bytes(0, self.fpp)?;

        let mut zones = Vec::with_capacity(self.zones.len());
        let mut next_row = 0u64;
        let mut next_segment = 0u32;
        for (idx, zone) in self.zones.iter().enumerate() {
            vortex_ensure!(
                zone.row_start == next_row,
                "Bloom zone {idx} starts at row {} instead of {next_row}",
                zone.row_start
            );
            vortex_ensure!(
                zone.row_count > 0 && zone.row_count <= MAX_ZONE_ROWS as u64,
                "Bloom zone {idx} has {} rows, outside 1..={MAX_ZONE_ROWS}",
                zone.row_count
            );
            vortex_ensure!(
                zone.value_count <= zone.row_count,
                "Bloom zone {idx} has more values than rows"
            );
            let segment = if zone.value_count == 0 {
                vortex_ensure!(
                    zone.bitset_length == 0 && zone.segment.is_none(),
                    "Bloom zone {idx} has no values but has a filter"
                );
                None
            } else {
                let expected = filter_bytes(zone.value_count, self.fpp)?;
                vortex_ensure!(
                    zone.bitset_length == expected as u64,
                    "Bloom zone {idx} filter is {} bytes, expected {expected}",
                    zone.bitset_length
                );
                vortex_ensure!(
                    zone.segment == Some(next_segment),
                    "Bloom zone {idx} filter segment {:?} is not segment {next_segment}",
                    zone.segment
                );
                let segment = segments
                    .get(next_segment as usize)
                    .copied()
                    .ok_or_else(|| vortex_err!("Bloom zone {idx} filter segment is missing"))?;
                next_segment += 1;
                Some(segment)
            };
            zones.push(BloomZone {
                start: zone.row_start,
                count: zone.row_count,
                values: zone.value_count,
                bitset_length: usize::try_from(zone.bitset_length)?,
                segment,
            });
            next_row = next_row
                .checked_add(zone.row_count)
                .ok_or_else(|| vortex_err!("Bloom zone rows overflow"))?;
        }
        vortex_ensure_eq!(
            next_row,
            row_count,
            "Bloom zones do not cover the column rows"
        );
        vortex_ensure_eq!(
            next_segment as usize,
            segments.len(),
            "Bloom layout has segments no zone uses"
        );
        Ok(BloomV1Data {
            field_id: self.field_id,
            kind,
            fpp: self.fpp,
            zones: zones.into(),
        })
    }
}

#[cfg(test)]
mod tests;
