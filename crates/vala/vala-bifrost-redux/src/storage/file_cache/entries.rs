//! Tenant-isolated entry keys and payload types stored in [`super::ImmutableFileCache`].

use wyrd_spec::DataTenantId;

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

/// Key for decoded per-file footer and `8,192`-row granule statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreparedIndexKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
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
    /// Count of non-null rows in the granule, or `None` when absent in legacy
    /// or metadata-less files.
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

/// Decoded per-column file and granule statistics inside [`PreparedFileIndex`].
#[derive(Debug, Clone)]
pub struct PreparedColumnStats {
    /// Column index or field id.
    pub col_id: u32,
    /// File-level rolled-up statistics.
    pub file_stats: GranuleStats,
    /// Per-granule (`8,192`-row) statistics in granule order.
    pub granules: Vec<GranuleStats>,
}

impl PreparedColumnStats {
    /// Estimates retained heap bytes for this column's statistics.
    #[must_use]
    fn retained_bytes(&self) -> usize {
        let granule_bytes: usize = self.granules.iter().map(GranuleStats::retained_bytes).sum();
        std::mem::size_of::<Self>()
            .saturating_add(self.file_stats.retained_bytes())
            .saturating_add(granule_bytes)
    }
}

/// Prepared footer and per-granule statistics index for one immutable file.
#[derive(Debug, Clone)]
pub struct PreparedFileIndex {
    /// Total rows in the file.
    pub row_count: u64,
    /// Nominal rows per granule (`8,192`).
    pub granule_rows: u32,
    /// Per-column file and granule statistics.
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

/// Fallibility classification for dictionary-lifted expressions.
///
/// Fallible expressions (e.g., checked casts or divisions that can error on an
/// unused dictionary entry) must never be cached in `dict_filter_cache`
/// (matching `dict/reader.rs:150`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprFallibility {
    /// Expression is total and cannot fail on any dictionary entry.
    Infallible,
    /// Expression may fail on some dictionary entries and must not be cached.
    Fallible,
}

/// Key for `dict_filter_cache` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DictFilterKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Column identifier within `object`.
    pub col_id: u32,
    /// Dictionary slice identifier within `col_id`.
    pub dict_slice_id: u32,
    /// Canonical BLAKE3 hash of the normalized predicate or transform expr.
    pub expr_hash: [u8; 32],
}

/// Cached per-dictionary predicate bitset or code transform table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictEvalEntry {
    /// Compact 64-bit word bitset over dictionary codes for infallible predicates.
    BitVec {
        /// Packed match bits (`1` = matching code).
        words: Vec<u64>,
        /// Number of dictionary entries covered.
        len: usize,
    },
    /// Per-code remapped integer / target-code table.
    Transform(Vec<u32>),
}

impl DictEvalEntry {
    /// Estimates retained heap bytes for this entry.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let payload = match self {
            Self::BitVec { words, .. } => words.capacity().saturating_mul(size_of::<u64>()),
            Self::Transform(codes) => codes.capacity().saturating_mul(size_of::<u32>()),
        };
        std::mem::size_of::<Self>().saturating_add(payload)
    }
}

impl RetainedBytes for DictEvalEntry {
    fn retained_bytes(&self) -> usize {
        Self::retained_bytes(self)
    }
}

/// Key for `condition_cache` per-file predicate evaluation results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConditionKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Canonical BLAKE3 hash of the normalized predicate.
    pub predicate_hash: [u8; 32],
    /// Delete/visibility epoch invalidating stale row masks when deletes change.
    pub visibility_epoch: u64,
}

/// Per-granule match summary stored inside [`ConditionEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GranuleMatch {
    /// Zero rows in this granule match (including Bloom misses).
    None,
    /// Every row in this granule (`row_count` rows) matches.
    All(u32),
    /// Partial match storing both dense bitmap and sparse `u16` row indices.
    Mixed {
        /// Dense 64-bit word bitmap over `[0..granule_rows)`.
        bitmap: Vec<u64>,
        /// Sorted matching row offsets within the granule.
        sparse: Vec<u16>,
        /// Exact count of matching rows in this granule.
        count: u32,
    },
}

impl GranuleMatch {
    /// Returns the number of matching rows in this granule.
    #[must_use]
    pub const fn match_count(&self) -> u32 {
        match self {
            Self::None => 0,
            Self::All(rows) | Self::Mixed { count: rows, .. } => *rows,
        }
    }

    /// Estimates heap bytes owned by this granule match.
    #[must_use]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::None | Self::All(_) => 0,
            Self::Mixed { bitmap, sparse, .. } => bitmap
                .capacity()
                .saturating_mul(size_of::<u64>())
                .saturating_add(sparse.capacity().saturating_mul(size_of::<u16>())),
        }
    }
}

/// Cached per-file predicate match state across all granules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionEntry {
    /// Per-granule match classification in granule order.
    pub granules: Vec<GranuleMatch>,
    /// Precomputed total matching rows across the entire file/part.
    total_rows: u64,
}

impl ConditionEntry {
    /// Constructs a [`ConditionEntry`] from per-granule match results.
    #[must_use]
    pub fn new(granules: Vec<GranuleMatch>) -> Self {
        let total_rows = granules
            .iter()
            .map(|granule| u64::from(granule.match_count()))
            .sum();
        Self {
            granules,
            total_rows,
        }
    }

    /// Constructs an all-zero [`ConditionEntry`] (e.g., on a Bloom miss).
    #[must_use]
    pub fn all_none(granule_count: usize) -> Self {
        Self {
            granules: vec![GranuleMatch::None; granule_count],
            total_rows: 0,
        }
    }

    /// Returns the total matching rows across the file/part.
    #[must_use]
    pub const fn part_total(&self) -> u64 {
        self.total_rows
    }

    /// Estimates retained heap bytes for this condition entry.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let vec_bytes = self
            .granules
            .capacity()
            .saturating_mul(size_of::<GranuleMatch>());
        let inner_bytes: usize = self.granules.iter().map(GranuleMatch::heap_bytes).sum();
        std::mem::size_of::<Self>()
            .saturating_add(vec_bytes)
            .saturating_add(inner_bytes)
    }
}

impl RetainedBytes for ConditionEntry {
    fn retained_bytes(&self) -> usize {
        Self::retained_bytes(self)
    }
}
