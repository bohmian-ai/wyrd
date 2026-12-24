//! Tenant-isolated entry keys and payload types stored in [`super::ImmutableFileCache`].

use std::sync::{Arc, OnceLock};

use wyrd_spec::DataTenantId;

use super::charged_entry::ChargedEntry;

/// Internal trait computing exact retained heap bytes for a cached value so
/// admission always charges actual retained memory rather than caller estimates.
pub(super) trait RetainedBytes {
    /// Returns the retained heap byte size of this entry.
    fn retained_bytes(&self) -> usize;
}

/// Immutable 32-byte identity of one warehouse object (BLAKE3 digest of its
/// canonical path and optional version/ETag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectIdentity([u8; 32]);

impl ObjectIdentity {
    /// Derives an [`ObjectIdentity`] from an object path and optional version
    /// or ETag string.
    #[must_use]
    pub fn from_path(path: &str, version: Option<&str>) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(path.as_bytes());
        if let Some(ver) = version {
            hasher.update(b"\x1f");
            hasher.update(ver.as_bytes());
        }
        Self(*hasher.finalize().as_bytes())
    }

    /// Wraps a precomputed 32-byte digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the underlying 32-byte object identity digest.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 32] {
        self.0
    }
}

/// Key for Layer-1 post-Zstd-unwrap logically-encoded Vortex segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnwrappedSegmentKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Vortex segment identifier within `object`.
    pub segment_id: u32,
}

/// Post-Zstd-unwrap logically-encoded Vortex segment held in Layer-1 RAM.
#[derive(Debug, Clone)]
pub struct UnwrappedSegment {
    /// Unwrapped logical bytes (e.g., FastLanes `BitPacked` / `FOR` / `Dict`
    /// payload ready for direct tile decoding without touching Zstd).
    pub bytes: vortex::buffer::ByteBuffer,
}

impl UnwrappedSegment {
    /// Returns the retained heap byte size of this segment.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.bytes.len().saturating_add(std::mem::size_of::<Self>())
    }
}

impl RetainedBytes for UnwrappedSegment {
    fn retained_bytes(&self) -> usize {
        Self::retained_bytes(self)
    }
}

/// Key for the footer-level facts of one immutable file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreparedIndexKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
}

/// Key for the decoded granule statistics of one top-level field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreparedColumnKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Physical top-level field position within the file.
    pub field: u32,
}

/// Optional per-field metadata a file stores in its own segments, each
/// requested only by the consumer that needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetadataKind {
    /// Zone-map statistics of the field's values or dictionary codes.
    Zones,
    /// Equality Bloom filters (`wyrd.auto_bloom.v1` and `wyrd.bloom.v2`).
    Bloom,
    /// HLL-10 distinct-count registers (`wyrd.ndv.v1`).
    Ndv,
}

/// Identity of one in-flight metadata segment read.
///
/// `field` and `kind` name what the segment describes; `segment` separates the
/// segments of a field whose layout is chunked, so they are read in parallel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FieldMetadataKey {
    /// Owning tenant isolating every flight.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Physical top-level field position within the file.
    pub field: u32,
    /// Metadata the segment holds.
    pub kind: MetadataKind,
    /// Vortex segment identifier within `object`.
    pub segment: u32,
}

/// Comparable scalar bound stored in [`GranuleStats`].
#[derive(Debug, Clone, PartialEq)]
pub enum StatScalar {
    /// Signed 64-bit integer bound.
    I64(i64),
    /// Unsigned 64-bit integer bound.
    U64(u64),
    /// IEEE-754 float64 bound.
    F64(f64),
    /// UTF-8 / binary byte bound.
    Bytes(Vec<u8>),
    /// Boolean bound.
    Bool(bool),
}

impl StatScalar {
    /// Estimates heap bytes owned by this scalar.
    #[must_use]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.capacity(),
            _ => 0,
        }
    }
}

/// Decoded statistics for one `8,192`-row granule (or file aggregate).
#[derive(Debug, Clone, PartialEq)]
pub struct GranuleStats {
    /// Half-open parent-row range `[start, end)` covered by this granule or file.
    pub row_range: (u64, u64),
    /// Minimum non-null value in the granule, when known.
    pub min: Option<StatScalar>,
    /// Maximum non-null value in the granule, when known.
    pub max: Option<StatScalar>,
    /// Count of non-null rows in the granule, or `None` when unknown.
    pub non_null: Option<u32>,
    /// Count of null rows in the granule, or `None` when absent/unknown.
    pub null_count: Option<u32>,
    /// Count of IEEE-754 NaN values in the granule (floating-point columns),
    /// or `None` when absent/unknown.
    pub nan_count: Option<u32>,
    /// Exact `i128` sum for integer columns when `sum_overflow == false`.
    pub sum_i128: Option<i128>,
    /// Whether integer `SumI128`/`SumV2` overflowed in this granule.
    pub sum_overflow: bool,
    /// Inclusive `[min_code, max_code]` dictionary code range, when applicable.
    pub dict_code_range: Option<(u32, u32)>,
    /// Whether the statistics are exact (no over-approximation).
    pub exact: bool,
}

impl GranuleStats {
    /// Estimates retained heap bytes for this stats record.
    #[must_use]
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.min.as_ref().map_or(0, StatScalar::heap_bytes))
            .saturating_add(self.max.as_ref().map_or(0, StatScalar::heap_bytes))
    }
}

/// Decoded granule statistics of one top-level field, cached and charged
/// independently of the file's facts and of every other field.
#[derive(Debug, Clone)]
pub struct PreparedColumnGranules(pub Vec<GranuleStats>);

impl RetainedBytes for PreparedColumnGranules {
    fn retained_bytes(&self) -> usize {
        self.0
            .iter()
            .map(GranuleStats::retained_bytes)
            .fold(std::mem::size_of::<Self>(), usize::saturating_add)
    }
}

/// A field's granule statistics, empty until a consumer demands the field.
///
/// Dereferences to the granules in row order. The slot shares the field's
/// [`PreparedColumnGranules`] cache entry, whose own reservation covers it, so
/// a demand made through one handle is visible to every plan and scan holding
/// the same file facts.
#[derive(Debug, Clone, Default)]
pub struct DemandedGranules(OnceLock<Arc<ChargedEntry<PreparedColumnGranules>>>);

impl DemandedGranules {
    /// Returns `true` once the field's granule statistics were attached.
    #[must_use]
    pub fn is_resident(&self) -> bool {
        self.0.get().is_some()
    }

    /// Attaches the field's cached granule statistics; a later call for the
    /// same immutable file keeps the first entry.
    pub fn attach(&self, granules: Arc<ChargedEntry<PreparedColumnGranules>>) {
        let _ = self.0.set(granules);
    }
}

impl std::ops::Deref for DemandedGranules {
    type Target = [GranuleStats];

    fn deref(&self) -> &Self::Target {
        self.0.get().map_or(&[], |entry| entry.value().0.as_slice())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl From<Vec<GranuleStats>> for DemandedGranules {
    /// Wraps fixture statistics as already demanded, without a reservation.
    fn from(granules: Vec<GranuleStats>) -> Self {
        let value = PreparedColumnGranules(granules);
        let bytes = value.retained_bytes();
        let slot = Self::default();
        slot.attach(Arc::new(ChargedEntry::new(
            value, bytes, None, None, None, None,
        )));
        slot
    }
}

/// Per-column facts inside [`PreparedFileIndex`].
#[derive(Debug, Clone)]
pub struct PreparedColumnStats {
    /// Column index or field id.
    pub col_id: u32,
    /// File-level rolled-up statistics.
    pub file_stats: GranuleStats,
    /// Per-granule (`8,192`-row) statistics in granule order, once demanded.
    pub granules: DemandedGranules,
}

impl PreparedColumnStats {
    /// Estimates retained heap bytes for this column's facts, excluding its
    /// granules, which carry their own charge.
    #[must_use]
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.file_stats.retained_bytes())
    }
}

/// Footer-level facts of one immutable file, with a slot per column for the
/// granule statistics consumers demand later.
#[derive(Debug, Clone)]
pub struct PreparedFileIndex {
    /// Total rows in the file.
    pub row_count: u64,
    /// Nominal rows per granule (`8,192`).
    pub granule_rows: u32,
    /// Per-column facts in physical field order.
    pub columns: Vec<PreparedColumnStats>,
}

impl PreparedFileIndex {
    /// Estimates retained heap bytes for this prepared index.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let col_bytes: usize = self
            .columns
            .iter()
            .map(PreparedColumnStats::retained_bytes)
            .sum();
        std::mem::size_of::<Self>().saturating_add(col_bytes)
    }
}

impl RetainedBytes for PreparedFileIndex {
    fn retained_bytes(&self) -> usize {
        Self::retained_bytes(self)
    }
}
