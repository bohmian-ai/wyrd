// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

//! `wyrd.bloom.v1`: per-zone split-block Bloom filters over one column.
//!
//! The layout wraps the column's ordinary data layout as its only child. Its metadata is the
//! directory: the column's field ID and physical type, the false-positive probability, the
//! algorithm version, and one entry per row zone with the zone's start, row count, non-null value
//! count, filter length and filter segment. Zones hold at most [`MAX_ZONE_ROWS`] rows and cover
//! the column exactly once, in order. A zone with no non-null values has no filter.
//!
//! Each filter is the raw little-endian bitset of Parquet's split-block Bloom filter (algorithm
//! version 1: XXH64 with seed zero) over the [value bytes](BloomValue) of every non-null value in
//! its zone. The reader uses the filters only to prove that equality and `IN` predicates cannot
//! match a zone; every other predicate passes through to the data child.
//!
//! A directory that does not decode or does not validate leaves the column without Bloom
//! filters, as Parquet skips a Bloom header it cannot read: the file still opens and every
//! predicate is evaluated by the data child.

mod reader;
pub mod writer;

use std::sync::Arc;

use parquet::bloom_filter::BITSET_MAX_LENGTH;
use parquet::bloom_filter::BITSET_MIN_LENGTH;
use prost::Message;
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
use vortex::session::VortexSession;
use vortex::session::registry::CachedId;

use crate::vortex::bloom::reader::BloomReader;

/// The most rows one Bloom zone covers.
pub const MAX_ZONE_ROWS: usize = 8192;

/// The only Bloom algorithm version: Parquet's split-block filter with XXH64, seed zero.
pub const ALGORITHM_V1: u32 = 1;

/// The physical type families a `wyrd.bloom.v1` filter indexes.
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
#[derive(Debug)]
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
        reason = "a zone holds at most 8192 values, which f64 represents exactly"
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

/// One Bloom zone: a run of rows and its filter.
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
pub struct BloomData {
    field_id: i32,
    kind: BloomType,
    fpp: f64,
    zones: Arc<[BloomZone]>,
}

impl BloomData {
    /// The column's field ID.
    pub fn field_id(&self) -> i32 {
        self.field_id
    }

    /// The column's physical type family.
    pub fn kind(&self) -> BloomType {
        self.kind
    }

    /// The false-positive probability every filter was sized for.
    pub fn fpp(&self) -> f64 {
        self.fpp
    }

    /// The zones, in row order.
    pub fn zones(&self) -> &[BloomZone] {
        &self.zones
    }
}

/// The `wyrd.bloom.v1` layout vtable.
#[derive(Clone, Debug)]
pub struct WyrdBloom;

/// A column with per-zone Bloom filters over its data child.
pub type WyrdBloomLayout = Layout<WyrdBloom>;

impl VTable for WyrdBloom {
    /// The validated directory, or `None` when the column has no readable Bloom filters.
    type LayoutData = Option<BloomData>;
    type Metadata = BloomMetadata;

    fn id(&self) -> LayoutId {
        static ID: CachedId = CachedId::new("wyrd.bloom.v1");
        *ID
    }

    fn metadata(layout: &Layout<Self>) -> Self::Metadata {
        // A column read without a directory writes an empty one, which again reads as no Bloom.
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
        Ok(Arc::new(BloomReader::try_new(
            layout.clone(),
            name,
            segment_source,
            session,
            ctx,
        )?))
    }
}

/// Whether `layout`'s zone filters may contain the value hashed as `value`, through the same
/// probe [`BloomReader`] prunes an equality literal with.
///
/// # Errors
///
/// Returns an error when the directory does not validate or a filter cannot be read.
#[cfg(feature = "test-support")]
pub(crate) async fn may_contain(
    layout: &WyrdBloomLayout,
    segment_source: Arc<dyn SegmentSource>,
    session: &VortexSession,
    value: &[u8],
) -> VortexResult<bool> {
    BloomReader::try_new(
        layout.clone(),
        Arc::from("bloom probe"),
        segment_source,
        session,
        &LayoutReaderContext::default(),
    )?
    .may_contain(value)
    .await
}

/// The serialized directory of the `wyrd.bloom.v1` layout.
///
/// Decoding never fails the layout: bytes that are not a directory reach
/// [`WyrdBloom::deserialize`] as an error, which reads the column as having no Bloom filters.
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

/// Serialized directory entry for one Bloom zone.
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
    /// Validate the directory against the column `dtype`, its `row_count` and the layout's
    /// `segments`, before any filter is read.
    fn validate(
        &self,
        dtype: &DType,
        row_count: u64,
        segments: &[SegmentId],
    ) -> VortexResult<BloomData> {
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
        Ok(BloomData {
            field_id: self.field_id,
            kind,
            fpp: self.fpp,
            zones: zones.into(),
        })
    }
}

#[cfg(test)]
mod tests;
