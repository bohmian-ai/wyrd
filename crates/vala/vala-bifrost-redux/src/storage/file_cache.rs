//! Unified tenant-isolated, `MemoryPool`-bounded cache owner for immutable
//! warehouse files ([`ImmutableFileCache`]).
//!
//! Every cached entry is keyed by [`DataTenantId`] and [`ObjectIdentity`] so
//! two tenants never share or observe one another's cached segments, prepared
//! indexes, flat dictionaries, dictionary filter bitmaps, or granule condition
//! masks.
//!
//! # Memory and Concurrency Guarantees
//!
//! - **32-shard LRU:** Each namespace is partitioned across 32 independent LRU
//!   shards (`SHARD_COUNT = 32`) so concurrent query workers avoid a global
//!   mutex bottleneck.
//! - **Reserve before allocate:** Admission acquires a fallible
//!   [`MetadataReservation`] from [`OracleMetadataResources::try_reserve_metadata`]
//!   *before* allocating the cached payload (never an infallible `grow`). On
//!   refusal after cold eviction, callers fall back cleanly to uncached
//!   execution.
//! - **Borrower-held reservations:** Every cached value lives inside
//!   `Arc<ChargedEntry<V>>` together with its [`MetadataReservation`]. LRU
//!   eviction drops only the cache's `Arc`, so the pool charge stays accounted
//!   until the last active borrower drops its handle.
//! - **Single-flight coalescing:** Concurrent misses for the same key share
//!   one in-flight computation without holding any shard lock across IO or CPU
//!   work, and a drop guard guarantees waiters wake even if the leader fails
//!   or panics.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::{BuildHasher as _, Hash};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use datafusion::execution::memory_pool::MemoryReservation;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::{PrimitiveArray, VarBinArray};
use vortex::array::dtype::DType;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, IntoArray as _, VortexSessionExecute as _};
use vortex::buffer::{Alignment, ByteBuffer};
use wyrd_spec::DataTenantId;

use crate::resources::{MetadataReservation, OracleMetadataResources};

/// Bounded poll interval for synchronous cancellation-aware single-flight waits.
const SYNC_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Internal trait computing exact retained heap bytes for a cached value so
/// admission always charges actual retained memory rather than caller estimates.
trait RetainedBytes {
    /// Returns the retained heap byte size of this entry.
    fn retained_bytes(&self) -> usize;
}

/// Number of independent LRU shards per hot per-segment/per-dict cache namespace.
const SHARD_COUNT: usize = 32;

/// Number of LRU shards for the whole-file `prepared_indexes` namespace.
///
/// `prepared_indexes` holds whole-file metadata (dozens of files rather than
/// millions of segments), so using a single shard avoids dividing the
/// namespace budget by 32 and artificially rejecting wide multi-million-row
/// file indexes while staying strictly bounded by `prepared_indexes_bytes` and
/// the shared `MemoryPool`.
const PREPARED_INDEX_SHARD_COUNT: usize = 1;

/// Maximum cold entries evicted per admission attempt when reclaiming room
/// for a new entry.
const MAX_EVICTIONS_PER_ADMIT: usize = 64;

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

/// Key for a contiguous decoded dictionary slice ([`FlatDict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlatDictKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Column identifier within `object`.
    pub col_id: u32,
    /// Dictionary slice identifier within `col_id`.
    pub dict_slice_id: u32,
}

/// Canonical mapping key `(object, values_segment_id)` for a dictionary slice.
pub type DictSliceSegmentKey = (ObjectIdentity, u32);

/// Canonical `(col_id, dict_slice_id)` coordinate pair for a [`FlatDictKey`].
pub type DictSliceCoords = (u32, u32);

/// Key/value entry pairing a dictionary values segment with its column and
/// slice coordinates inside a validated Vortex file.
pub type DictSliceCoordEntry = (DictSliceSegmentKey, DictSliceCoords);

/// Contiguous offset+byte dictionary representation for zero-allocation
/// dictionary scans, length lookups, and SIMD substring filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatDict {
    /// `len + 1` monotonically non-decreasing byte offsets into `bytes`,
    /// stored as a reference-counted [`vortex::buffer::Buffer<u32>`] so warm
    /// hits share offsets zero-copy via `Arc` clone.
    pub offsets: vortex::buffer::Buffer<u32>,
    /// Contiguous UTF-8 / binary dictionary payload.
    pub bytes: Vec<u8>,
    /// Whether dictionary entries are strictly lexicographically sorted.
    pub is_sorted: bool,
    /// Dictionary code of the empty string `""`, if present.
    pub empty_code: Option<u32>,
    /// Whether the dictionary payload holds raw binary bytes rather than UTF-8.
    pub is_binary: bool,
}

impl FlatDict {
    /// Returns the number of dictionary entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Returns whether the dictionary contains zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the byte slice for `code`, or `None` if `code` is out of bounds.
    #[must_use]
    pub fn get_bytes(&self, code: u32) -> Option<&[u8]> {
        let idx = usize::try_from(code).ok()?;
        let start = usize::try_from(*self.offsets.get(idx)?).ok()?;
        let end = usize::try_from(*self.offsets.get(idx.checked_add(1)?)?).ok()?;
        self.bytes.get(start..end)
    }

    /// Returns the exact UTF-8 byte length of `code` in `O(1)` time without
    /// touching `bytes`, or `None` if `code` is out of bounds.
    #[must_use]
    pub fn byte_len(&self, code: u32) -> Option<usize> {
        let idx = usize::try_from(code).ok()?;
        let start = *self.offsets.get(idx)?;
        let end = *self.offsets.get(idx.checked_add(1)?)?;
        usize::try_from(end.checked_sub(start)?).ok()
    }

    /// Estimates retained heap bytes for this flat dictionary.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.offsets.len().saturating_mul(size_of::<u32>()))
            .saturating_add(self.bytes.capacity())
    }
}

/// Computes the canonical 32-byte BLAKE3 path hash used for storage provenance.
#[must_use]
pub fn path_hash_of(path: &str) -> [u8; 32] {
    *blake3::hash(path.as_bytes()).as_bytes()
}

/// Retained backing for one contiguous [`FlatDict`] dictionary slice, either
/// borrower-pinned in [`ImmutableFileCache`] or held uncached with an optional
/// query-execution [`MemoryReservation`] on cache refusal.
#[derive(Clone)]
pub enum RetainedFlatDict {
    /// Borrower-pinned entry inside [`ImmutableFileCache`] (`flat_dicts`).
    Cached(Arc<ChargedEntry<FlatDict>>),
    /// Namespace-refused uncached [`FlatDict`] governed by query memory when
    /// a `MemoryPool` was bound.
    Uncached(Arc<UncachedFlatDictReservation>),
}

impl RetainedFlatDict {
    /// Borrows the underlying [`FlatDict`].
    #[inline]
    #[must_use]
    pub fn flat(&self) -> &FlatDict {
        match self {
            Self::Cached(entry) => entry.value(),
            Self::Uncached(uncached) => &uncached.flat,
        }
    }

    /// Returns `true` when this [`FlatDict`] is already charged against either
    /// [`ImmutableFileCache`] or a query [`MemoryReservation`].
    #[inline]
    #[must_use]
    pub fn is_charged(&self) -> bool {
        match self {
            Self::Cached(_) => true,
            Self::Uncached(uncached) => uncached.reservation.is_some(),
        }
    }

    /// Returns the borrower-pinned cache entry when cache-resident.
    #[inline]
    #[must_use]
    pub fn as_cached(&self) -> Option<&Arc<ChargedEntry<FlatDict>>> {
        match self {
            Self::Cached(entry) => Some(entry),
            Self::Uncached(_) => None,
        }
    }
}

/// Uncached [`FlatDict`] paired with its optional query-execution
/// [`MemoryReservation`] on cache namespace refusal.
pub struct UncachedFlatDictReservation {
    /// Contiguous decoded flat dictionary.
    pub flat: FlatDict,
    /// Query-pool memory reservation dropped when the last borrower releases.
    pub reservation: Option<MemoryReservation>,
}

/// External byte owner exposing [`FlatDict::bytes`] zero-copy to Vortex
/// [`ByteBuffer`] and Arrow buffers without copying payload bytes.
#[derive(Clone)]
pub struct FlatDictBytesOwner(pub RetainedFlatDict);

impl AsRef<[u8]> for FlatDictBytesOwner {
    fn as_ref(&self) -> &[u8] {
        self.0.flat().bytes.as_slice()
    }
}

/// Constructs a zero-copy Vortex `VarBinArray` directly over `retained`'s
/// contiguous [`FlatDict`] (`Buffer<u32>` offsets via `Arc` clone and
/// `FlatDictBytesOwner` payload) without copying offsets or rebuilding
/// `VarBinViewArray`.
///
/// Pairs `dtype`'s nullability with matching [`Validity`] (`Validity::AllValid`
/// when nullable, `Validity::NonNullable` otherwise) because every [`FlatDict`]
/// contains all-valid entries.
#[must_use]
pub fn varbin_array_from_retained_flat_dict(
    retained: RetainedFlatDict,
    dtype: DType,
) -> VortexArrayRef {
    let offsets_buf = retained.flat().offsets.clone();
    let offsets_arr = PrimitiveArray::new(offsets_buf, Validity::NonNullable).into_array();
    let bytes_buf =
        ByteBuffer::from_external_owner(FlatDictBytesOwner(retained), Alignment::new(1));
    let validity = Validity::from(dtype.nullability());
    let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
    VarBinArray::new(offsets_arr, bytes_buf, dtype, validity, &mut ctx).into_array()
}

/// Extracts the [`RetainedFlatDict`] owner from `array` in O(1) when `array`
/// is an unsliced, all-valid `VarBin` or `VarBinView` backed by
/// [`FlatDictBytesOwner`] with `array.len() == flat.len()`.
#[must_use]
pub fn extract_retained_flat_dict(array: &VortexArrayRef) -> Option<RetainedFlatDict> {
    if let Some(vb) = array.as_opt::<vortex::array::arrays::VarBin>() {
        if !matches!(
            vb.validity().ok()?,
            Validity::NonNullable | Validity::AllValid
        ) {
            return None;
        }
        let host = vb.bytes();
        let owner = host.external_owner::<FlatDictBytesOwner>()?;
        let flat = owner.0.flat();
        if vb.len() != flat.len()
            || host.as_ptr() != flat.bytes.as_ptr()
            || host.len() != flat.bytes.len()
        {
            return None;
        }
        let offsets_prim = vb.offsets().as_opt::<vortex::array::arrays::Primitive>()?;
        if offsets_prim.ptype() != vortex::array::dtype::PType::U32
            || offsets_prim.len() != flat.offsets.len()
            || offsets_prim.as_slice::<u32>().as_ptr() != flat.offsets.as_ptr()
        {
            return None;
        }
        return Some(owner.0.clone());
    }
    if let Some(vbv) = array.as_opt::<vortex::array::arrays::VarBinView>() {
        if !matches!(
            vbv.validity().ok()?,
            Validity::NonNullable | Validity::AllValid
        ) {
            return None;
        }
        for handle in vbv.data_buffers().iter() {
            if let Some(host) = handle.as_host_opt()
                && let Some(owner) = host.external_owner::<FlatDictBytesOwner>()
            {
                let flat = owner.0.flat();
                if vbv.len() == flat.len()
                    && host.as_ptr() == flat.bytes.as_ptr()
                    && host.len() == flat.bytes.len()
                {
                    return Some(owner.0.clone());
                }
            }
        }
    }
    None
}

impl RetainedBytes for FlatDict {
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

/// Cached payload coupled with its borrower-held [`MetadataReservation`].
///
/// Evicting an entry from the LRU map drops only the cache's `Arc`; the
/// underlying [`MetadataReservation`] remains charged to the Oracle memory
/// root until every active borrower drops its `Arc<ChargedEntry<V>>`.
#[derive(Debug)]
pub struct ChargedEntry<V> {
    /// Immutable cached value.
    value: V,
    /// Exact bytes charged to the LRU budget and memory reservation.
    retained_bytes: usize,
    /// Pool reservation released only when the final `Arc` drops.
    reservation: Option<MetadataReservation>,
}

impl<V> ChargedEntry<V> {
    /// Returns a shared reference to the cached payload.
    #[must_use]
    pub const fn value(&self) -> &V {
        &self.value
    }

    /// Returns the retained byte charge owned by this entry.
    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Returns whether this entry holds an active pool reservation.
    #[must_use]
    pub const fn is_reserved(&self) -> bool {
        self.reservation.is_some()
    }
}

/// Outcome of a single-flight cache lookup/admission.
#[derive(Debug)]
pub enum CacheOutcome<V> {
    /// Served from cache (hit or newly admitted under pool reservation).
    Cached(Arc<ChargedEntry<V>>),
    /// Pool or budget refused reservation; caller runs with uncached payload.
    Uncached(V),
}

impl<V> CacheOutcome<V> {
    /// Returns a reference to the underlying value regardless of admission.
    #[must_use]
    pub fn value(&self) -> &V {
        match self {
            Self::Cached(entry) => entry.value(),
            Self::Uncached(value) => value,
        }
    }

    /// Returns `true` when the value was served from or admitted to the cache.
    #[must_use]
    pub const fn is_cached(&self) -> bool {
        matches!(self, Self::Cached(_))
    }
}

/// Outcome of a pre-allocation cache lookup or admission that returns
/// [`Self::Refused`] **before** invoking `build` when namespace admission is
/// denied.
///
/// Consumers with an execution `MemoryPool` (such as Layer-1 segment unwrap
/// and front-coded dictionary expansion) reserve execution memory on
/// [`Self::Refused`] prior to running any codec or expansion allocation.
#[derive(Debug)]
pub enum CacheAdmissionOutcome<V> {
    /// Served from cache (hit or newly admitted under namespace reservation).
    Cached(Arc<ChargedEntry<V>>),
    /// Built after pre-allocation admission, then refused during post-build
    /// size reconciliation; caller must account `V` against its execution pool.
    Uncached(V),
    /// Namespace budget or shared metadata pool refused pre-allocation
    /// admission **before** `build` ran; caller must obtain execution admission
    /// before running any allocation.
    Refused,
}

/// Counters tracking cache hits, misses, coalesced single-flight waits,
/// evictions, and pool refusals.
#[derive(Debug, Default)]
pub struct CacheStats {
    hits: AtomicU64,
    misses: AtomicU64,
    coalesced: AtomicU64,
    evictions: AtomicU64,
    refusals: AtomicU64,
}

/// Point-in-time snapshot of [`CacheStats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStatsSnapshot {
    /// Direct LRU hits.
    pub hits: u64,
    /// Leader misses that executed the builder.
    pub misses: u64,
    /// Concurrent misses coalesced onto an in-flight leader.
    pub coalesced: u64,
    /// Entries evicted by LRU pressure.
    pub evictions: u64,
    /// Admissions refused by budget or `MemoryPool::try_grow` (fell back uncached).
    pub refusals: u64,
}

impl CacheStats {
    /// Returns a relaxed snapshot of all counters.
    #[must_use]
    pub fn snapshot(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            coalesced: self.coalesced.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            refusals: self.refusals.load(Ordering::Relaxed),
        }
    }
}

/// Lightweight atomic counters tracking hot-path dictionary build, fallback,
/// and prefix-scan activity on [`ImmutableFileCache`].
#[derive(Debug, Default)]
struct DictHotPathStats {
    /// Total [`FlatDict`] constructions executed (front-coded or `VarBinView`).
    flat_dict_builds: AtomicU64,
    /// Total fallbacks to legacy `VarBinView` decoding.
    legacy_dict_fallbacks: AtomicU64,
    /// Total front-coded dictionary prefix scans performed for payload estimation.
    prefix_scans: AtomicU64,
}

/// Point-in-time snapshot of hot-path dictionary telemetry on
/// [`ImmutableFileCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DictHotPathStatsSnapshot {
    /// Total [`FlatDict`] constructions executed (front-coded or `VarBinView`).
    pub flat_dict_builds: u64,
    /// Total [`FlatDict`] cache hits served from `flat_dicts`.
    pub flat_dict_hits: u64,
    /// Total fallbacks to legacy `VarBinView` decoding (NULLs, `>4 GiB`, or
    /// missing `SegmentIdentity`).
    pub legacy_dict_fallbacks: u64,
    /// Total O(N) front-coded dictionary prefix scans performed for payload
    /// estimation.
    pub prefix_scans: u64,
}

/// Error returned by a cancellation-aware [`ImmutableFileCache`] lookup/admission.
#[derive(Debug, PartialEq, Eq)]
pub enum CacheAdmissionError<E> {
    /// The caller's [`CancellationToken`] fired before the single-flight leader
    /// settled or before the builder ran.
    Cancelled,
    /// The leader builder returned an error.
    Build(E),
}

/// Internal outcome of waiting on an [`InFlightSlot`].
enum SingleFlightWaitOutcome<V> {
    /// Leader admitted an entry into the cache.
    Cached(Arc<ChargedEntry<V>>),
    /// Leader aborted, failed, or fell back uncached.
    Aborted,
    /// Caller's cancellation token fired before the leader settled.
    Cancelled,
}

/// Shared synchronization slot for single-flight coalescing of one key.
struct InFlightSlot<V> {
    /// State protected by `state` mutex and signalled via `ready_condvar` and
    /// `ready_notify`.
    state: Mutex<InFlightState<V>>,
    /// Condition variable woken for synchronous waiters when the leader
    /// settles or aborts.
    ready_condvar: Condvar,
    /// Async notification woken for async waiters when the leader settles or
    /// aborts.
    ready_notify: Notify,
}

/// Lifecycle state of an in-flight single-flight computation.
enum InFlightState<V> {
    /// Leader is actively reserving/computing.
    Pending,
    /// Leader admitted an entry into the cache.
    Cached(Arc<ChargedEntry<V>>),
    /// Leader fell back to uncached or failed; waiter should retry or compute.
    Aborted,
}

impl<V> InFlightSlot<V> {
    /// Creates a new pending slot.
    fn new() -> Self {
        Self {
            state: Mutex::new(InFlightState::Pending),
            ready_condvar: Condvar::new(),
            ready_notify: Notify::new(),
        }
    }

    /// Resolves the slot with a cached entry and wakes all sync and async
    /// waiters.
    fn finish_cached(&self, entry: Arc<ChargedEntry<V>>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = InFlightState::Cached(entry);
        self.ready_condvar.notify_all();
        self.ready_notify.notify_waiters();
    }

    /// Marks the slot aborted (error, panic, or refusal) and wakes all sync
    /// and async waiters.
    fn finish_aborted(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*guard, InFlightState::Pending) {
            *guard = InFlightState::Aborted;
            self.ready_condvar.notify_all();
            self.ready_notify.notify_waiters();
        }
    }

    /// Waits synchronously until the leader finishes or `cancel` fires.
    ///
    /// When `cancel` is `Some`, bounds each condvar wait by
    /// [`SYNC_CANCEL_POLL_INTERVAL`] so an aborted query wakes promptly without
    /// hanging on a slow leader while still waking immediately on leader
    /// completion.
    fn wait_sync(&self, cancel: Option<&CancellationToken>) -> SingleFlightWaitOutcome<V> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            match &*guard {
                InFlightState::Pending => {
                    if let Some(token) = cancel {
                        if token.is_cancelled() {
                            return SingleFlightWaitOutcome::Cancelled;
                        }
                        let (next_guard, _) = self
                            .ready_condvar
                            .wait_timeout(guard, SYNC_CANCEL_POLL_INTERVAL)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard = next_guard;
                    } else {
                        guard = self
                            .ready_condvar
                            .wait(guard)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                InFlightState::Cached(entry) => {
                    return SingleFlightWaitOutcome::Cached(Arc::clone(entry));
                }
                InFlightState::Aborted => return SingleFlightWaitOutcome::Aborted,
            }
        }
    }

    /// Waits asynchronously until the leader finishes or `cancel` fires.
    ///
    /// Enables the [`Notify`] registration before inspecting `self.state` so
    /// no leader wakeup can be lost between state check and await.
    async fn wait_async(&self, cancel: Option<&CancellationToken>) -> SingleFlightWaitOutcome<V> {
        loop {
            let notified = self.ready_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &*guard {
                    InFlightState::Cached(entry) => {
                        return SingleFlightWaitOutcome::Cached(Arc::clone(entry));
                    }
                    InFlightState::Aborted => return SingleFlightWaitOutcome::Aborted,
                    InFlightState::Pending => {}
                }
            }
            if let Some(token) = cancel {
                if token.is_cancelled() {
                    return SingleFlightWaitOutcome::Cancelled;
                }
                tokio::select! {
                    biased;
                    () = token.cancelled() => return SingleFlightWaitOutcome::Cancelled,
                    () = notified => {}
                }
            } else {
                notified.await;
            }
        }
    }
}

/// RAII drop guard ensuring an in-flight key and its reserved `in_flight_bytes`
/// are always removed from their shard and waiters are always woken, even if
/// the leader returns `Err`, is cancelled, or panics.
struct InFlightGuard<'a, K: Eq + Hash + Clone, V> {
    shard: &'a Mutex<ShardState<K, V>>,
    key: K,
    slot: Arc<InFlightSlot<V>>,
    reserved_in_flight_bytes: usize,
    settled: bool,
}

impl<K: Eq + Hash + Clone, V> InFlightGuard<'_, K, V> {
    /// Releases any `reserved_in_flight_bytes` back to the shard immediately.
    fn release_in_flight_bytes(&mut self) {
        if self.reserved_in_flight_bytes > 0 {
            let mut state = self
                .shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_flight_bytes = state
                .in_flight_bytes
                .saturating_sub(self.reserved_in_flight_bytes);
            self.reserved_in_flight_bytes = 0;
        }
    }

    /// Marks the leader finished with a cached entry, clears `in_flight`, and
    /// releases any remaining `reserved_in_flight_bytes`.
    fn settle_cached(mut self, entry: Arc<ChargedEntry<V>>) {
        self.settled = true;
        {
            let mut state = self
                .shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_flight.remove(&self.key);
            if self.reserved_in_flight_bytes > 0 {
                state.in_flight_bytes = state
                    .in_flight_bytes
                    .saturating_sub(self.reserved_in_flight_bytes);
                self.reserved_in_flight_bytes = 0;
            }
        }
        self.slot.finish_cached(entry);
    }
}

impl<K: Eq + Hash + Clone, V> Drop for InFlightGuard<'_, K, V> {
    fn drop(&mut self) {
        if !self.settled {
            {
                let mut state = self
                    .shard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.in_flight.remove(&self.key);
                if self.reserved_in_flight_bytes > 0 {
                    state.in_flight_bytes = state
                        .in_flight_bytes
                        .saturating_sub(self.reserved_in_flight_bytes);
                    self.reserved_in_flight_bytes = 0;
                }
            }
            self.slot.finish_aborted();
        }
    }
}

/// One shard's LRU map, recency queue, byte counters, and in-flight table.
struct ShardState<K, V> {
    /// Resident entries keyed by `K`.
    entries: HashMap<K, (u64, Arc<ChargedEntry<V>>)>,
    /// Monotonic recency queue (`(key, access_stamp)`); stale stamps are
    /// skipped lazily on eviction.
    lru: VecDeque<(K, u64)>,
    /// Next recency stamp.
    clock: u64,
    /// Resident bytes currently indexed by this shard.
    resident_bytes: usize,
    /// Bytes reserved by active single-flight leaders in this shard before
    /// insertion so `resident_bytes + in_flight_bytes <= shard_cap_bytes`.
    in_flight_bytes: usize,
    /// Active single-flight computations keyed by `K`.
    in_flight: HashMap<K, Arc<InFlightSlot<V>>>,
}

impl<K, V> Default for ShardState<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
            clock: 0,
            resident_bytes: 0,
            in_flight_bytes: 0,
            in_flight: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash + Clone, V> ShardState<K, V> {
    /// Pops the coldest live entry from this shard, returning its `Arc` so the
    /// caller can drop it outside the shard lock.
    fn pop_coldest(&mut self) -> Option<Arc<ChargedEntry<V>>> {
        while let Some((key, stamp)) = self.lru.pop_front() {
            let is_live = self
                .entries
                .get(&key)
                .is_some_and(|(cur_stamp, _)| *cur_stamp == stamp);
            if is_live && let Some((_, evicted)) = self.entries.remove(&key) {
                self.resident_bytes = self.resident_bytes.saturating_sub(evicted.retained_bytes);
                return Some(evicted);
            }
        }
        None
    }

    /// Touches `key` in the recency queue, compacting `lru` if stale stamps
    /// exceed `4 * entries.len()`.
    fn touch(&mut self, key: &K) {
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        if let Some((cur_stamp, _)) = self.entries.get_mut(key) {
            *cur_stamp = stamp;
            self.lru.push_back((key.clone(), stamp));
            if self.lru.len() > self.entries.len().saturating_mul(4).max(64) {
                self.lru.retain(|(k, s)| {
                    self.entries
                        .get(k)
                        .is_some_and(|(live_stamp, _)| *live_stamp == *s)
                });
            }
        }
    }
}

/// Sharded LRU cache with reserve-before-allocate admission, borrower-held
/// reservations, and single-flight miss coalescing.
struct ShardedLru<K, V, const SHARDS: usize = SHARD_COUNT> {
    /// Independent LRU shards.
    shards: [Mutex<ShardState<K, V>>; SHARDS],
    /// Maximum resident bytes per shard.
    shard_cap_bytes: usize,
    /// Shared Oracle memory pool issuer (strictly fallible `try_reserve_metadata`).
    resources: Option<OracleMetadataResources>,
    /// Fixed hasher seed for deterministic shard routing.
    hasher_builder: std::collections::hash_map::RandomState,
    /// Cache telemetry counters.
    stats: CacheStats,
    /// Optional test-only hook pausing the single-flight leader after entering
    /// `in_flight` and signalling waiter arrival without sleeping.
    #[cfg(test)]
    flight_pause: Mutex<Option<Arc<TestFlightPause>>>,
    /// Optional test-only per-shard cap override (`usize::MAX` means inactive).
    #[cfg(test)]
    shard_cap_override_bytes: std::sync::atomic::AtomicUsize,
}

/// Deterministic test-only synchronization fixture pausing a single-flight
/// leader inside `ImmutableFileCache` and observing waiter entry.
#[cfg(test)]
pub(crate) struct TestFlightPause {
    /// Notified when the first leader enters the paused build window.
    leader_entered: Notify,
    /// Async release signal for async leaders.
    release_async: Notify,
    /// Sync release condition variable for blocking leaders.
    release_sync: Condvar,
    /// Release flag guarded by `release_mutex`.
    release_flag: Mutex<bool>,
    /// Notified when any follower enters a wait on an in-flight slot.
    waiter_entered: Notify,
    /// Total waiters that have entered a wait on an in-flight slot.
    waiters: std::sync::atomic::AtomicUsize,
    /// Whether the leader pause has already been claimed by one leader.
    leader_claimed: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl TestFlightPause {
    /// Creates a new armed pause fixture.
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            leader_entered: Notify::new(),
            release_async: Notify::new(),
            release_sync: Condvar::new(),
            release_flag: Mutex::new(false),
            waiter_entered: Notify::new(),
            waiters: std::sync::atomic::AtomicUsize::new(0),
            leader_claimed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Blocks a synchronous leader until [`Self::release`] is called.
    fn pause_leader_sync(&self) {
        if self
            .leader_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.leader_entered.notify_waiters();
        let mut released = self
            .release_flag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*released {
            released = self
                .release_sync
                .wait(released)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Suspends an async leader until [`Self::release`] is called.
    async fn pause_leader_async(&self) {
        if self
            .leader_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.leader_entered.notify_waiters();
        loop {
            let notified = self.release_async.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if *self
                .release_flag
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                return;
            }
            notified.await;
        }
    }

    /// Waits until the leader has entered its paused window.
    pub(crate) async fn wait_leader_entered(&self) {
        loop {
            let notified = self.leader_entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.leader_claimed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Records a follower entering a single-flight wait.
    fn record_waiter(&self) {
        self.waiters.fetch_add(1, Ordering::AcqRel);
        self.waiter_entered.notify_waiters();
    }

    /// Waits until at least `target` followers have entered single-flight waits.
    pub(crate) async fn wait_for_waiters(&self, target: usize) {
        loop {
            let notified = self.waiter_entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.waiters.load(Ordering::Acquire) >= target {
                return;
            }
            notified.await;
        }
    }

    /// Releases the paused leader.
    pub(crate) fn release(&self) {
        *self
            .release_flag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.release_sync.notify_all();
        self.release_async.notify_waiters();
    }
}

impl<K: Eq + Hash + Clone, V, const SHARDS: usize> std::fmt::Debug for ShardedLru<K, V, SHARDS> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardedLru")
            .field("shard_cap_bytes", &self.shard_cap_bytes)
            .field("stats", &self.stats.snapshot())
            .finish_non_exhaustive()
    }
}

/// Result of reserving shard + pool headroom before allocating a cached value.
enum ReserveOutcome {
    /// Admission approved (with pool reservation when a pool is attached).
    Admitted(Option<MetadataReservation>),
    /// Admission refused by shard budget or pool cap; caller falls back uncached.
    Refused,
}

impl<K: Eq + Hash + Clone, V: RetainedBytes, const SHARDS: usize> ShardedLru<K, V, SHARDS> {
    /// Builds a `SHARDS`-shard LRU bounded by `total_budget_bytes` and `resources`.
    fn new(total_budget_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        const {
            assert!(
                SHARDS.is_power_of_two(),
                "shard count must be a power of two"
            );
        }
        let shard_cap_bytes = if total_budget_bytes == 0 {
            0
        } else {
            (total_budget_bytes / SHARDS).max(1)
        };
        Self {
            shards: std::array::from_fn(|_| Mutex::new(ShardState::default())),
            shard_cap_bytes,
            resources,
            hasher_builder: std::collections::hash_map::RandomState::new(),
            stats: CacheStats::default(),
            #[cfg(test)]
            flight_pause: Mutex::new(None),
            #[cfg(test)]
            shard_cap_override_bytes: std::sync::atomic::AtomicUsize::new(usize::MAX),
        }
    }

    /// Returns the active per-shard cap, respecting any test-only override.
    fn effective_shard_cap_bytes(&self) -> usize {
        #[cfg(test)]
        {
            let override_bytes = self.shard_cap_override_bytes.load(Ordering::Acquire);
            if override_bytes != usize::MAX {
                return override_bytes;
            }
        }
        self.shard_cap_bytes
    }

    /// Overrides the per-shard capacity ceiling for tests (`None` restores normal cap).
    #[cfg(test)]
    fn set_shard_cap_bytes_for_test(&self, cap: Option<usize>) {
        self.shard_cap_override_bytes
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
    }

    /// Installs or clears the test-only [`TestFlightPause`] hook.
    #[cfg(test)]
    fn set_flight_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self
            .flight_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Returns the currently installed test-only [`TestFlightPause`] hook.
    #[cfg(test)]
    fn flight_pause(&self) -> Option<Arc<TestFlightPause>> {
        self.flight_pause
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Selects the shard index for `key`.
    fn shard_index(&self, key: &K) -> usize {
        if SHARDS == 1 {
            return 0;
        }
        usize::try_from(self.hasher_builder.hash_one(key) & ((SHARDS - 1) as u64)).unwrap_or(0)
    }

    /// Looks up `key` without triggering computation.
    fn get(&self, key: &K) -> Option<Arc<ChargedEntry<V>>> {
        let idx = self.shard_index(key);
        let mut state = self.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = state.entries.get(key).map(|(_, e)| Arc::clone(e))?;
        state.touch(key);
        self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Some(entry)
    }

    /// Attempts to reserve `bytes` from the shared pool, evicting cold entries
    /// from `shard_idx` if needed to free pool headroom.
    fn try_reserve_pool_with_eviction(&self, shard_idx: usize, bytes: usize) -> ReserveOutcome {
        let Some(resources) = &self.resources else {
            return ReserveOutcome::Admitted(None);
        };
        if let Ok(reservation) = resources.try_reserve_metadata(bytes) {
            return ReserveOutcome::Admitted(Some(reservation));
        }
        // Pool refused: evict cold entries from this shard to free pool room
        // and retry strictly via fallible `try_reserve_metadata`.
        for _ in 0..MAX_EVICTIONS_PER_ADMIT {
            let evicted = {
                let mut state = self.shards[shard_idx]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.pop_coldest()
            };
            let Some(evicted) = evicted else {
                break;
            };
            self.stats.evictions.fetch_add(1, Ordering::Relaxed);
            drop(evicted);
            if let Ok(reservation) = resources.try_reserve_metadata(bytes) {
                return ReserveOutcome::Admitted(Some(reservation));
            }
        }
        ReserveOutcome::Refused
    }

    /// Attempts to reserve `bytes` in `shard_idx` (atomically accounting for
    /// `resident_bytes + in_flight_bytes <= shard_cap_bytes`) and from the
    /// shared pool before allocation, evicting cold LRU entries if needed.
    fn try_reserve_before_alloc(
        &self,
        shard_idx: usize,
        bytes: usize,
        guard: &mut InFlightGuard<'_, K, V>,
    ) -> ReserveOutcome {
        let cap = self.effective_shard_cap_bytes();
        if cap == 0 || bytes > cap {
            return ReserveOutcome::Refused;
        }
        // 1. Evict cold entries if needed and atomically claim `in_flight_bytes`
        //    under the shard lock so concurrent distinct keys cannot exceed
        //    `shard_cap_bytes`.
        let mut evicted_batch = Vec::new();
        {
            let mut state = self.shards[shard_idx]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut evictions = 0_usize;
            while state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(bytes)
                > cap
                && evictions < MAX_EVICTIONS_PER_ADMIT
            {
                let Some(evicted) = state.pop_coldest() else {
                    break;
                };
                evicted_batch.push(evicted);
                evictions += 1;
            }
            if state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(bytes)
                > cap
            {
                drop(state);
                drop(evicted_batch);
                return ReserveOutcome::Refused;
            }
            state.in_flight_bytes = state.in_flight_bytes.saturating_add(bytes);
            guard.reserved_in_flight_bytes = bytes;
        }
        if !evicted_batch.is_empty() {
            self.stats
                .evictions
                .fetch_add(evicted_batch.len() as u64, Ordering::Relaxed);
            drop(evicted_batch);
        }

        // 2. Reserve against the shared Oracle MemoryPool BEFORE allocation.
        match self.try_reserve_pool_with_eviction(shard_idx, bytes) {
            ReserveOutcome::Admitted(res) => ReserveOutcome::Admitted(res),
            ReserveOutcome::Refused => {
                guard.release_in_flight_bytes();
                ReserveOutcome::Refused
            }
        }
    }

    /// Reconciles the built `value`'s actual retained bytes against both the
    /// shard ceiling (`resident_bytes + in_flight_bytes <= shard_cap_bytes`)
    /// and the shared `MemoryPool`, admitting the entry on success or falling
    /// back to [`CacheOutcome::Uncached`] on refusal.
    fn commit_entry(
        &self,
        idx: usize,
        key: K,
        estimated_charge: usize,
        mut reservation: Option<MetadataReservation>,
        value: V,
        mut guard: InFlightGuard<'_, K, V>,
    ) -> CacheOutcome<V> {
        let cap = self.effective_shard_cap_bytes();
        let actual_bytes = value.retained_bytes().max(1);
        if cap == 0 || actual_bytes > cap {
            drop(reservation);
            self.stats.refusals.fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return CacheOutcome::Uncached(value);
        }

        // Reconcile the pool reservation when actual retained size differs from
        // the pre-build estimate so the Oracle ledger reflects exact retained
        // memory.
        if actual_bytes != estimated_charge && self.resources.is_some() {
            drop(reservation.take());
            match self.try_reserve_pool_with_eviction(idx, actual_bytes) {
                ReserveOutcome::Admitted(exact_res) => reservation = exact_res,
                ReserveOutcome::Refused => {
                    self.stats.refusals.fetch_add(1, Ordering::Relaxed);
                    drop(guard);
                    return CacheOutcome::Uncached(value);
                }
            }
        }

        let mut evicted_batch = Vec::new();
        let entry = Arc::new(ChargedEntry {
            value,
            retained_bytes: actual_bytes,
            reservation,
        });
        let admitted = {
            let mut state = self.shards[idx]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Release this leader's pre-build in-flight reservation before
            // checking whether `actual_bytes` fits.
            if guard.reserved_in_flight_bytes > 0 {
                state.in_flight_bytes = state
                    .in_flight_bytes
                    .saturating_sub(guard.reserved_in_flight_bytes);
                guard.reserved_in_flight_bytes = 0;
            }
            let existing_bytes = state
                .entries
                .get(&key)
                .map_or(0, |(_, existing)| existing.retained_bytes);
            let mut evictions = 0_usize;
            while state
                .resident_bytes
                .saturating_sub(existing_bytes)
                .saturating_add(state.in_flight_bytes)
                .saturating_add(actual_bytes)
                > cap
                && evictions < MAX_EVICTIONS_PER_ADMIT
            {
                let Some(evicted) = state.pop_coldest() else {
                    break;
                };
                evicted_batch.push(evicted);
                evictions += 1;
            }
            let existing_bytes_after = state
                .entries
                .get(&key)
                .map_or(0, |(_, existing)| existing.retained_bytes);
            if state
                .resident_bytes
                .saturating_sub(existing_bytes_after)
                .saturating_add(state.in_flight_bytes)
                .saturating_add(actual_bytes)
                > cap
            {
                None
            } else {
                state.clock = state.clock.wrapping_add(1);
                let stamp = state.clock;
                let prev = state
                    .entries
                    .insert(key.clone(), (stamp, Arc::clone(&entry)));
                state.lru.push_back((key, stamp));
                state.resident_bytes = state.resident_bytes.saturating_add(actual_bytes);
                if let Some((_, old)) = prev {
                    state.resident_bytes = state.resident_bytes.saturating_sub(old.retained_bytes);
                    evicted_batch.push(old);
                }
                Some(Arc::clone(&entry))
            }
        };
        if !evicted_batch.is_empty() {
            self.stats
                .evictions
                .fetch_add(evicted_batch.len() as u64, Ordering::Relaxed);
            drop(evicted_batch);
        }
        if let Some(cached) = admitted {
            guard.settle_cached(Arc::clone(&cached));
            CacheOutcome::Cached(cached)
        } else {
            self.stats.refusals.fetch_add(1, Ordering::Relaxed);
            drop(guard);
            // `entry` is uniquely owned here because it was never inserted into
            // the shard map; unwrap it cleanly to return `Uncached(value)`.
            match Arc::try_unwrap(entry) {
                Ok(charged) => CacheOutcome::Uncached(charged.value),
                Err(shared) => CacheOutcome::Cached(shared),
            }
        }
    }

    /// Looks up `key` or coalesces concurrent misses onto a single leader with
    /// optional cancellation support, returning
    /// [`CacheAdmissionOutcome::Refused`] **before** invoking `build` when
    /// namespace pre-allocation admission fails.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    fn try_get_or_insert_cancellable<E>(
        &self,
        key: K,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheAdmissionOutcome<V>, CacheAdmissionError<E>> {
        let idx = self.shard_index(&key);
        let mut guard = loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CacheAdmissionError::Cancelled);
            }
            let wait_slot = {
                let mut state = self.shards[idx]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some((_, existing)) = state.entries.get(&key) {
                    let entry = Arc::clone(existing);
                    state.touch(&key);
                    self.stats.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(CacheAdmissionOutcome::Cached(entry));
                }
                if let Some(slot) = state.in_flight.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(key.clone(), Arc::clone(&slot));
                    break InFlightGuard {
                        shard: &self.shards[idx],
                        key: key.clone(),
                        slot,
                        reserved_in_flight_bytes: 0,
                        settled: false,
                    };
                }
            };
            if let Some(slot) = wait_slot {
                self.stats.coalesced.fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                if let Some(hook) = self.flight_pause() {
                    hook.record_waiter();
                }
                match slot.wait_sync(cancel) {
                    SingleFlightWaitOutcome::Cached(entry) => {
                        return Ok(CacheAdmissionOutcome::Cached(entry));
                    }
                    SingleFlightWaitOutcome::Aborted => {
                        // Leader aborted or fell back uncached: loop to re-check or lead.
                    }
                    SingleFlightWaitOutcome::Cancelled => {
                        return Err(CacheAdmissionError::Cancelled);
                    }
                }
            }
        };

        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        let charge = estimated_bytes.max(1);
        let ReserveOutcome::Admitted(reservation) =
            self.try_reserve_before_alloc(idx, charge, &mut guard)
        else {
            self.stats.refusals.fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return Ok(CacheAdmissionOutcome::Refused);
        };

        #[cfg(test)]
        if let Some(hook) = self.flight_pause() {
            hook.pause_leader_sync();
        }
        let value = build().map_err(CacheAdmissionError::Build)?;
        match self.commit_entry(idx, key, charge, reservation, value, guard) {
            CacheOutcome::Cached(entry) => Ok(CacheAdmissionOutcome::Cached(entry)),
            CacheOutcome::Uncached(val) => Ok(CacheAdmissionOutcome::Uncached(val)),
        }
    }

    /// Looks up `key` or coalesces concurrent misses onto a single leader with
    /// optional cancellation support.
    ///
    /// `estimated_bytes` is reserved against both `in_flight_bytes` and the
    /// shared `MemoryPool` **before** `build` is invoked, then reconciled
    /// against `value.retained_bytes()` on insert. On pre-allocation refusal,
    /// invokes `build` directly and returns [`CacheOutcome::Uncached`].
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    fn get_or_try_insert_cancellable<E>(
        &self,
        key: K,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheOutcome<V>, CacheAdmissionError<E>> {
        let mut build_opt = Some(build);
        match self.try_get_or_insert_cancellable(key, estimated_bytes, cancel, || {
            let f = build_opt
                .take()
                .expect("build closure invoked at most once");
            f()
        })? {
            CacheAdmissionOutcome::Cached(entry) => Ok(CacheOutcome::Cached(entry)),
            CacheAdmissionOutcome::Uncached(val) => Ok(CacheOutcome::Uncached(val)),
            CacheAdmissionOutcome::Refused => {
                let f = build_opt
                    .take()
                    .expect("build closure unused on pre-allocation refusal");
                let value = f().map_err(CacheAdmissionError::Build)?;
                Ok(CacheOutcome::Uncached(value))
            }
        }
    }

    /// Async counterpart to [`Self::try_get_or_insert_cancellable`] that uses
    /// [`tokio::sync::Notify`] + `tokio::select!` so waiters never block a
    /// worker thread and returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when namespace admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    async fn try_get_or_insert_async<E, Fut>(
        &self,
        key: K,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<V>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<V, E>>,
    {
        let idx = self.shard_index(&key);
        let mut guard = loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CacheAdmissionError::Cancelled);
            }
            let wait_slot = {
                let mut state = self.shards[idx]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some((_, existing)) = state.entries.get(&key) {
                    let entry = Arc::clone(existing);
                    state.touch(&key);
                    self.stats.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(CacheAdmissionOutcome::Cached(entry));
                }
                if let Some(slot) = state.in_flight.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(key.clone(), Arc::clone(&slot));
                    break InFlightGuard {
                        shard: &self.shards[idx],
                        key: key.clone(),
                        slot,
                        reserved_in_flight_bytes: 0,
                        settled: false,
                    };
                }
            };
            if let Some(slot) = wait_slot {
                self.stats.coalesced.fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                if let Some(hook) = self.flight_pause() {
                    hook.record_waiter();
                }
                match slot.wait_async(cancel).await {
                    SingleFlightWaitOutcome::Cached(entry) => {
                        return Ok(CacheAdmissionOutcome::Cached(entry));
                    }
                    SingleFlightWaitOutcome::Aborted => {}
                    SingleFlightWaitOutcome::Cancelled => {
                        return Err(CacheAdmissionError::Cancelled);
                    }
                }
            }
        };

        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        let charge = estimated_bytes.max(1);
        let ReserveOutcome::Admitted(reservation) =
            self.try_reserve_before_alloc(idx, charge, &mut guard)
        else {
            self.stats.refusals.fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return Ok(CacheAdmissionOutcome::Refused);
        };

        #[cfg(test)]
        if let Some(hook) = self.flight_pause() {
            hook.pause_leader_async().await;
        }
        let value = build().await.map_err(CacheAdmissionError::Build)?;
        match self.commit_entry(idx, key, charge, reservation, value, guard) {
            CacheOutcome::Cached(entry) => Ok(CacheAdmissionOutcome::Cached(entry)),
            CacheOutcome::Uncached(val) => Ok(CacheAdmissionOutcome::Uncached(val)),
        }
    }

    /// Async counterpart to [`Self::get_or_try_insert_cancellable`] that uses
    /// [`tokio::sync::Notify`] + `tokio::select!` so waiters never block a
    /// worker thread and wake immediately on cancellation or leader completion.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    async fn get_or_try_insert_async<E, Fut>(
        &self,
        key: K,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheOutcome<V>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<V, E>>,
    {
        let mut build_opt = Some(build);
        match self
            .try_get_or_insert_async(key, estimated_bytes, cancel, || {
                let f = build_opt
                    .take()
                    .expect("build closure invoked at most once");
                f()
            })
            .await?
        {
            CacheAdmissionOutcome::Cached(entry) => Ok(CacheOutcome::Cached(entry)),
            CacheAdmissionOutcome::Uncached(val) => Ok(CacheOutcome::Uncached(val)),
            CacheAdmissionOutcome::Refused => {
                let f = build_opt
                    .take()
                    .expect("build closure unused on pre-allocation refusal");
                let value = f().await.map_err(CacheAdmissionError::Build)?;
                Ok(CacheOutcome::Uncached(value))
            }
        }
    }

    /// Convenience non-cancellable synchronous lookup/admission wrapper.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    fn get_or_try_insert<E>(
        &self,
        key: K,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheOutcome<V>, E> {
        match self.get_or_try_insert_cancellable(key, estimated_bytes, None, build) {
            Ok(outcome) => Ok(outcome),
            Err(CacheAdmissionError::Build(err)) => Err(err),
            Err(CacheAdmissionError::Cancelled) => {
                unreachable!("None cancellation token never yields Cancelled")
            }
        }
    }

    /// Returns `(total_resident_bytes, total_in_flight_bytes)` across all 32
    /// shards for test assertions.
    #[cfg(test)]
    fn accounted_bytes(&self) -> (usize, usize) {
        let mut resident = 0_usize;
        let mut in_flight = 0_usize;
        for shard in &self.shards {
            let state = shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            resident = resident.saturating_add(state.resident_bytes);
            in_flight = in_flight.saturating_add(state.in_flight_bytes);
        }
        (resident, in_flight)
    }

    /// Drops every resident entry across all 32 shards.
    fn clear(&self) {
        for shard in &self.shards {
            let drained: Vec<Arc<ChargedEntry<V>>> = {
                let mut state = shard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.lru.clear();
                state.resident_bytes = 0;
                state.entries.drain().map(|(_, (_, entry))| entry).collect()
            };
            drop(drained);
        }
    }

    /// Returns a snapshot of this namespace's telemetry counters.
    #[must_use]
    fn stats(&self) -> CacheStatsSnapshot {
        self.stats.snapshot()
    }
}

/// Budget split across the five namespaces of [`ImmutableFileCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImmutableFileCacheBudgets {
    /// Budget for Layer-1 post-Zstd-unwrap segments.
    pub unwrapped_segments_bytes: usize,
    /// Budget for prepared file/granule statistics indexes.
    pub prepared_indexes_bytes: usize,
    /// Budget for contiguous `FlatDict` caches.
    pub flat_dicts_bytes: usize,
    /// Budget for `dict_filter_cache` bitsets and transform tables.
    pub dict_filters_bytes: usize,
    /// Budget for `condition_cache` per-file granule match entries.
    pub conditions_bytes: usize,
}

impl ImmutableFileCacheBudgets {
    /// Derives default namespace ceilings from one total immutable-file cache
    /// budget (`~60%` unwrapped segments, `~22%` flat dicts, `~8%` prepared
    /// indexes, `~5%` dict filters, `~5%` condition masks).
    #[must_use]
    pub const fn from_total(total_bytes: usize) -> Self {
        let unwrapped_segments_bytes = total_bytes.saturating_mul(60) / 100;
        let flat_dicts_bytes = total_bytes.saturating_mul(22) / 100;
        let prepared_indexes_bytes = total_bytes.saturating_mul(8) / 100;
        let dict_filters_bytes = total_bytes.saturating_mul(5) / 100;
        let conditions_bytes = total_bytes.saturating_sub(
            unwrapped_segments_bytes
                .saturating_add(flat_dicts_bytes)
                .saturating_add(prepared_indexes_bytes)
                .saturating_add(dict_filters_bytes),
        );
        Self {
            unwrapped_segments_bytes,
            prepared_indexes_bytes,
            flat_dicts_bytes,
            dict_filters_bytes,
            conditions_bytes,
        }
    }
}

/// Unified tenant-isolated, `MemoryPool`-bounded cache owner for immutable
/// warehouse files.
///
/// Owns five LRU namespaces under one [`OracleMetadataResources`] issuer
/// (32 shards for hot per-segment/per-dictionary namespaces, 1 shard for
/// whole-file `prepared_indexes`):
/// 1. Layer-1 unwrapped Vortex segments ([`UnwrappedSegment`])
/// 2. Prepared footer & `8,192`-row granule stats ([`PreparedFileIndex`])
/// 3. Contiguous flat string dictionaries ([`FlatDict`])
/// 4. Infallible dictionary predicate bitsets/transforms ([`DictEvalEntry`])
/// 5. Per-file granule condition masks ([`ConditionEntry`])
#[derive(Debug)]
pub struct ImmutableFileCache {
    unwrapped_segments: ShardedLru<UnwrappedSegmentKey, UnwrappedSegment>,
    /// Layer-2 prepared footer and `8,192`-row granule index cache.
    prepared_indexes: ShardedLru<PreparedIndexKey, PreparedFileIndex, PREPARED_INDEX_SHARD_COUNT>,
    flat_dicts: ShardedLru<FlatDictKey, FlatDict>,
    dict_filters: ShardedLru<DictFilterKey, DictEvalEntry>,
    conditions: ShardedLru<ConditionKey, ConditionEntry>,
    /// Atomic counters tracking hot-path dictionary build, fallback, and prefix-scan activity.
    dict_hot_path_stats: DictHotPathStats,
}

impl ImmutableFileCache {
    /// Builds an [`ImmutableFileCache`] with explicit per-namespace ceilings
    /// and an optional shared [`OracleMetadataResources`] pool issuer.
    #[must_use]
    pub fn with_budgets(
        budgets: ImmutableFileCacheBudgets,
        resources: Option<OracleMetadataResources>,
    ) -> Self {
        Self {
            unwrapped_segments: ShardedLru::new(
                budgets.unwrapped_segments_bytes,
                resources.clone(),
            ),
            prepared_indexes: ShardedLru::new(budgets.prepared_indexes_bytes, resources.clone()),
            flat_dicts: ShardedLru::new(budgets.flat_dicts_bytes, resources.clone()),
            dict_filters: ShardedLru::new(budgets.dict_filters_bytes, resources.clone()),
            conditions: ShardedLru::new(budgets.conditions_bytes, resources),
            dict_hot_path_stats: DictHotPathStats::default(),
        }
    }

    /// Builds an [`ImmutableFileCache`] splitting `total_bytes` across all
    /// five namespaces.
    #[must_use]
    pub fn new(total_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        Self::with_budgets(
            ImmutableFileCacheBudgets::from_total(total_bytes),
            resources,
        )
    }

    /// Looks up a Layer-1 unwrapped segment if resident.
    #[must_use]
    pub fn get_unwrapped_segment(
        &self,
        key: &UnwrappedSegmentKey,
    ) -> Option<Arc<ChargedEntry<UnwrappedSegment>>> {
        self.unwrapped_segments.get(key)
    }

    /// Looks up or admits a Layer-1 unwrapped segment, reserving
    /// `estimated_bytes` before calling `build` and coalescing concurrent
    /// misses for `key`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_unwrapped_segment<E>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<UnwrappedSegment, E>,
    ) -> Result<CacheOutcome<UnwrappedSegment>, E> {
        self.unwrapped_segments
            .get_or_try_insert(key, estimated_bytes, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a Layer-1 unwrapped
    /// segment.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn get_or_insert_unwrapped_segment_cancellable<E>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        cancel: &CancellationToken,
        build: impl FnOnce() -> Result<UnwrappedSegment, E>,
    ) -> Result<CacheOutcome<UnwrappedSegment>, CacheAdmissionError<E>> {
        self.unwrapped_segments.get_or_try_insert_cancellable(
            key,
            estimated_bytes,
            Some(cancel),
            build,
        )
    }

    /// Cancellation-aware synchronous lookup/admission for a Layer-1 unwrapped
    /// segment that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when namespace pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn try_get_or_insert_unwrapped_segment_cancellable<E>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        cancel: &CancellationToken,
        build: impl FnOnce() -> Result<UnwrappedSegment, E>,
    ) -> Result<CacheAdmissionOutcome<UnwrappedSegment>, CacheAdmissionError<E>> {
        self.unwrapped_segments.try_get_or_insert_cancellable(
            key,
            estimated_bytes,
            Some(cancel),
            build,
        )
    }

    /// Cancellation-aware async lookup/admission for a Layer-1 unwrapped
    /// segment that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when namespace pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_unwrapped_segment_async<E, Fut>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<UnwrappedSegment>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<UnwrappedSegment, E>>,
    {
        self.unwrapped_segments
            .try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Cancellation-aware async lookup/admission for a Layer-1 unwrapped
    /// segment.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn get_or_insert_unwrapped_segment_async<E, Fut>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheOutcome<UnwrappedSegment>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<UnwrappedSegment, E>>,
    {
        self.unwrapped_segments
            .get_or_try_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a prepared file/granule stats index if resident.
    #[must_use]
    pub fn get_prepared_index(
        &self,
        key: &PreparedIndexKey,
    ) -> Option<Arc<ChargedEntry<PreparedFileIndex>>> {
        self.prepared_indexes.get(key)
    }

    /// Looks up or admits a prepared file/granule stats index.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_prepared_index<E>(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<PreparedFileIndex, E>,
    ) -> Result<CacheOutcome<PreparedFileIndex>, E> {
        self.prepared_indexes
            .get_or_try_insert(key, estimated_bytes, build)
    }

    /// Looks up or admits a prepared file/granule stats index, cancelling a
    /// waiting follower promptly if `cancel` fires while a leader is computing.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_prepared_index_cancellable<E>(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<PreparedFileIndex, E>,
    ) -> Result<CacheOutcome<PreparedFileIndex>, CacheAdmissionError<E>> {
        self.prepared_indexes
            .get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Async single-flight lookup or admission for a prepared file/granule
    /// stats index, awaiting leader completion without blocking a Tokio worker
    /// thread and honouring `cancel`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build` or returns
    /// [`CacheAdmissionError::Cancelled`] when `cancel` fires.
    pub async fn get_or_insert_prepared_index_async<E, Fut>(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheOutcome<PreparedFileIndex>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<PreparedFileIndex, E>>,
    {
        self.prepared_indexes
            .get_or_try_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Cancellation-aware async lookup/admission for a prepared file/granule
    /// stats index that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when namespace pre-allocation admission is denied.
    ///
    /// Callers that discard uncached prepared indexes must use this method so
    /// namespace refusal never triggers wasted metadata segment reads or CPU
    /// work.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_prepared_index_async<E, Fut>(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<PreparedFileIndex>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<PreparedFileIndex, E>>,
    {
        self.prepared_indexes
            .try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a contiguous [`FlatDict`] if resident.
    #[must_use]
    pub fn get_flat_dict(&self, key: &FlatDictKey) -> Option<Arc<ChargedEntry<FlatDict>>> {
        self.flat_dicts.get(key)
    }

    /// Looks up or admits a contiguous [`FlatDict`].
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_flat_dict<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<FlatDict, E>,
    ) -> Result<CacheOutcome<FlatDict>, E> {
        self.flat_dicts
            .get_or_try_insert(key, estimated_bytes, build)
    }

    /// Looks up or admits a contiguous [`FlatDict`], cancelling a waiting
    /// follower promptly if `cancel` fires while a leader is computing.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<FlatDict, E>,
    ) -> Result<CacheOutcome<FlatDict>, CacheAdmissionError<E>> {
        self.flat_dicts
            .get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a contiguous
    /// [`FlatDict`] that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when namespace pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn try_get_or_insert_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<FlatDict, E>,
    ) -> Result<CacheAdmissionOutcome<FlatDict>, CacheAdmissionError<E>> {
        self.flat_dicts
            .try_get_or_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware async lookup/admission for a contiguous [`FlatDict`]
    /// that returns [`CacheAdmissionOutcome::Refused`] **before** invoking
    /// `build` when namespace pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_flat_dict_async<E, Fut>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<FlatDict>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<FlatDict, E>>,
    {
        self.flat_dicts
            .try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Async single-flight lookup or admission for a contiguous [`FlatDict`],
    /// awaiting leader completion without blocking a Tokio worker thread and
    /// honouring `cancel`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build` or returns
    /// [`CacheAdmissionError::Cancelled`] when `cancel` fires.
    pub async fn get_or_insert_flat_dict_async<E, Fut>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheOutcome<FlatDict>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<FlatDict, E>>,
    {
        self.flat_dicts
            .get_or_try_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a cached dictionary filter/transform entry if resident.
    #[must_use]
    pub fn get_dict_filter(&self, key: &DictFilterKey) -> Option<Arc<ChargedEntry<DictEvalEntry>>> {
        self.dict_filters.get(key)
    }

    /// Looks up or admits a dictionary filter/transform entry.
    ///
    /// Fallible expressions ([`ExprFallibility::Fallible`]) are rejected
    /// without invoking `build` or touching the cache, returning `Ok(None)` so
    /// callers evaluate them row-by-row with exact SQL error semantics.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_dict_filter<E>(
        &self,
        key: DictFilterKey,
        fallibility: ExprFallibility,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<DictEvalEntry, E>,
    ) -> Result<Option<CacheOutcome<DictEvalEntry>>, E> {
        if fallibility == ExprFallibility::Fallible {
            return Ok(None);
        }
        self.dict_filters
            .get_or_try_insert(key, estimated_bytes, build)
            .map(Some)
    }

    /// Looks up a cached per-file condition entry if resident.
    #[must_use]
    pub fn get_condition(&self, key: &ConditionKey) -> Option<Arc<ChargedEntry<ConditionEntry>>> {
        self.conditions.get(key)
    }

    /// Looks up or admits a per-file condition entry (including all-zero
    /// entries populated on Bloom misses).
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_condition<E>(
        &self,
        key: ConditionKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<ConditionEntry, E>,
    ) -> Result<CacheOutcome<ConditionEntry>, E> {
        self.conditions
            .get_or_try_insert(key, estimated_bytes, build)
    }

    /// Returns telemetry snapshots for `(segments, indexes, flat_dicts, dict_filters, conditions)`.
    #[must_use]
    pub fn stats(&self) -> [CacheStatsSnapshot; 5] {
        [
            self.unwrapped_segments.stats(),
            self.prepared_indexes.stats(),
            self.flat_dicts.stats(),
            self.dict_filters.stats(),
            self.conditions.stats(),
        ]
    }

    /// Records one [`FlatDict`] construction (front-coded or `VarBinView`).
    pub fn record_flat_dict_build(&self) {
        self.dict_hot_path_stats
            .flat_dict_builds
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one fallback from [`FlatDict`] caching to legacy `VarBinView`
    /// decoding.
    pub fn record_legacy_dict_fallback(&self) {
        self.dict_hot_path_stats
            .legacy_dict_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one O(N) front-coded dictionary prefix scan performed for
    /// payload size estimation.
    pub fn record_prefix_scan(&self) {
        self.dict_hot_path_stats
            .prefix_scans
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Returns a relaxed snapshot of hot-path dictionary telemetry counters.
    #[must_use]
    pub fn dict_hot_path_stats(&self) -> DictHotPathStatsSnapshot {
        DictHotPathStatsSnapshot {
            flat_dict_builds: self
                .dict_hot_path_stats
                .flat_dict_builds
                .load(Ordering::Relaxed),
            flat_dict_hits: self.flat_dicts.stats().hits,
            legacy_dict_fallbacks: self
                .dict_hot_path_stats
                .legacy_dict_fallbacks
                .load(Ordering::Relaxed),
            prefix_scans: self
                .dict_hot_path_stats
                .prefix_scans
                .load(Ordering::Relaxed),
        }
    }

    /// Drops every cached entry across all five namespaces.
    pub fn clear(&self) {
        self.unwrapped_segments.clear();
        self.prepared_indexes.clear();
        self.flat_dicts.clear();
        self.dict_filters.clear();
        self.conditions.clear();
    }

    /// Installs a test-only [`TestFlightPause`] hook on `unwrapped_segments`.
    #[cfg(test)]
    pub(crate) fn set_unwrapped_segment_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        self.unwrapped_segments.set_flight_pause(hook);
    }

    /// Installs a test-only [`TestFlightPause`] hook on `prepared_indexes`.
    #[cfg(test)]
    pub(crate) fn set_prepared_index_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        self.prepared_indexes.set_flight_pause(hook);
    }

    /// Installs a test-only [`TestFlightPause`] hook on `flat_dicts`.
    #[cfg(test)]
    pub(crate) fn set_flat_dict_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        self.flat_dicts.set_flight_pause(hook);
    }

    /// Returns `(resident_bytes, in_flight_bytes)` accounted in
    /// `unwrapped_segments` for test assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn unwrapped_segments_accounted_bytes(&self) -> (usize, usize) {
        self.unwrapped_segments.accounted_bytes()
    }

    /// Returns `(resident_bytes, in_flight_bytes)` accounted in `flat_dicts` for
    /// test assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn flat_dicts_accounted_bytes(&self) -> (usize, usize) {
        self.flat_dicts.accounted_bytes()
    }

    /// Overrides the `unwrapped_segments` per-shard capacity ceiling for tests.
    #[cfg(test)]
    pub(crate) fn set_unwrapped_segments_cap_for_test(&self, cap: Option<usize>) {
        self.unwrapped_segments.set_shard_cap_bytes_for_test(cap);
    }

    /// Overrides the `prepared_indexes` per-shard capacity ceiling for tests.
    #[cfg(test)]
    pub(crate) fn set_prepared_indexes_cap_for_test(&self, cap: Option<usize>) {
        self.prepared_indexes.set_shard_cap_bytes_for_test(cap);
    }

    /// Overrides the `flat_dicts` per-shard capacity ceiling for tests.
    #[cfg(test)]
    pub(crate) fn set_flat_dicts_cap_for_test(&self, cap: Option<usize>) {
        self.flat_dicts.set_shard_cap_bytes_for_test(cap);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use uuid::Uuid;
    use wyrd_spec::DataTenantId;

    use super::{
        CacheOutcome, ConditionEntry, ConditionKey, DictEvalEntry, DictFilterKey, ExprFallibility,
        FlatDict, FlatDictKey, GranuleMatch, GranuleStats, ImmutableFileCache,
        ImmutableFileCacheBudgets, ObjectIdentity, PreparedColumnStats, PreparedFileIndex,
        PreparedIndexKey, StatScalar, UnwrappedSegment, UnwrappedSegmentKey,
    };

    fn tenant(_n: u128) -> DataTenantId {
        DataTenantId::new(Uuid::now_v7()).expect("valid tenant id")
    }

    /// Verifies that two tenants with identical object identities, segment ids,
    /// column ids, expression hashes, and predicate hashes never share or see
    /// one another's cached entries across all five namespaces.
    #[test]
    fn two_tenant_cache_isolation_across_all_five_namespaces() {
        let oracle = crate::resources::OracleResources::for_test();
        let cache = ImmutableFileCache::new(8 << 20, Some(oracle.metadata()));
        let tenant_a = tenant(0xA001);
        let tenant_b = tenant(0xB002);
        let obj = ObjectIdentity::from_path("warehouse/hits/part-000.vortex", Some("v1"));
        let expr_hash = *blake3::hash(b"like:%google%").as_bytes();

        // 1. Layer-1 unwrapped segment
        let seg_a = cache
            .get_or_insert_unwrapped_segment(
                UnwrappedSegmentKey {
                    tenant_id: tenant_a,
                    object: obj,
                    segment_id: 7,
                },
                64,
                || -> Result<_, ()> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"tenant-a-segment"),
                    })
                },
            )
            .expect("admit a");
        assert!(seg_a.is_cached());
        assert!(
            cache
                .get_unwrapped_segment(&UnwrappedSegmentKey {
                    tenant_id: tenant_b,
                    object: obj,
                    segment_id: 7,
                })
                .is_none(),
            "tenant B must never observe tenant A's unwrapped segment"
        );

        // 2. Prepared index
        let idx_a = cache
            .get_or_insert_prepared_index(
                PreparedIndexKey {
                    tenant_id: tenant_a,
                    object: obj,
                },
                256,
                || -> Result<_, ()> {
                    Ok(PreparedFileIndex {
                        row_count: 8_192,
                        granule_rows: 8_192,
                        columns: vec![PreparedColumnStats {
                            col_id: 0,
                            file_stats: GranuleStats {
                                row_range: (0, 8_192),
                                min: Some(StatScalar::I64(1)),
                                max: Some(StatScalar::I64(100)),
                                non_null: Some(8_192),
                                null_count: Some(0),
                                nan_count: Some(0),
                                sum_i128: Some(42_000),
                                sum_overflow: false,
                                dict_code_range: None,
                                exact: true,
                            },
                            granules: Vec::new(),
                        }],
                    })
                },
            )
            .expect("idx a");
        assert!(idx_a.is_cached());
        assert!(
            cache
                .get_prepared_index(&PreparedIndexKey {
                    tenant_id: tenant_b,
                    object: obj,
                })
                .is_none(),
            "tenant B must never observe tenant A's prepared index"
        );

        // 3. FlatDict
        let dict_a = cache
            .get_or_insert_flat_dict(
                FlatDictKey {
                    tenant_id: tenant_a,
                    object: obj,
                    col_id: 3,
                    dict_slice_id: 0,
                },
                128,
                || -> Result<_, ()> {
                    Ok(FlatDict {
                        offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 0, 5]),
                        bytes: b"alpha".to_vec(),
                        is_sorted: true,
                        empty_code: Some(0),
                        is_binary: false,
                    })
                },
            )
            .expect("dict a");
        assert!(dict_a.is_cached());
        assert_eq!(dict_a.value().get_bytes(1), Some(b"alpha".as_slice()));
        assert_eq!(dict_a.value().byte_len(1), Some(5));
        assert!(
            cache
                .get_flat_dict(&FlatDictKey {
                    tenant_id: tenant_b,
                    object: obj,
                    col_id: 3,
                    dict_slice_id: 0,
                })
                .is_none(),
            "tenant B must never observe tenant A's FlatDict"
        );

        // 4. dict_filter_cache
        let filter_a = cache
            .get_or_insert_dict_filter(
                DictFilterKey {
                    tenant_id: tenant_a,
                    object: obj,
                    col_id: 3,
                    dict_slice_id: 0,
                    expr_hash,
                },
                ExprFallibility::Infallible,
                64,
                || -> Result<_, ()> {
                    Ok(DictEvalEntry::BitVec {
                        words: vec![0b10],
                        len: 2,
                    })
                },
            )
            .expect("filter a")
            .expect("infallible admitted");
        assert!(filter_a.is_cached());
        assert!(
            cache
                .get_dict_filter(&DictFilterKey {
                    tenant_id: tenant_b,
                    object: obj,
                    col_id: 3,
                    dict_slice_id: 0,
                    expr_hash,
                })
                .is_none(),
            "tenant B must never observe tenant A's dict filter"
        );

        // 5. condition_cache
        let cond_a = cache
            .get_or_insert_condition(
                ConditionKey {
                    tenant_id: tenant_a,
                    object: obj,
                    predicate_hash: expr_hash,
                    visibility_epoch: 1,
                },
                128,
                || -> Result<_, ()> {
                    Ok(ConditionEntry::new(vec![
                        GranuleMatch::All(8_192),
                        GranuleMatch::None,
                    ]))
                },
            )
            .expect("cond a");
        assert!(cond_a.is_cached());
        assert_eq!(cond_a.value().part_total(), 8_192);
        assert!(
            cache
                .get_condition(&ConditionKey {
                    tenant_id: tenant_b,
                    object: obj,
                    predicate_hash: expr_hash,
                    visibility_epoch: 1,
                })
                .is_none(),
            "tenant B must never observe tenant A's condition entry"
        );

        cache.clear();
    }

    /// Verifies reserve-before-allocate OOM refusal falls back cleanly to
    /// uncached execution, borrower-held reservations stay charged across LRU
    /// eviction, and pool reserved bytes return strictly to idle (`0` delta)
    /// once cleared and all borrowers drop.
    #[test]
    fn oom_refusal_falls_back_uncached_and_returns_pool_reserved_to_zero() {
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();

        // Give unwrapped segments a tight budget (`32 * 1024 = 32 KiB`, i.e., `1 KiB` per shard).
        let cache = ImmutableFileCache::with_budgets(
            ImmutableFileCacheBudgets {
                unwrapped_segments_bytes: 32 * 1024,
                prepared_indexes_bytes: 32 * 1024,
                flat_dicts_bytes: 32 * 1024,
                dict_filters_bytes: 32 * 1024,
                conditions_bytes: 32 * 1024,
            },
            Some(oracle.metadata()),
        );
        let t = tenant(0xC003);
        let obj = ObjectIdentity::from_path("warehouse/oom/part-000.vortex", None);

        // 1. Entry larger than per-shard ceiling is refused and falls back uncached
        //    without leaking any pool reservation.
        let oversized = cache
            .get_or_insert_unwrapped_segment(
                UnwrappedSegmentKey {
                    tenant_id: t,
                    object: obj,
                    segment_id: 1,
                },
                4_096,
                || -> Result<_, ()> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"oversized"),
                    })
                },
            )
            .expect("uncached fallback succeeds");
        assert!(
            matches!(oversized, CacheOutcome::Uncached(_)),
            "oversized entry must fall back to Uncached"
        );
        assert_eq!(used(), idle, "refused admission must reserve 0 bytes");

        // 2. Admit a 512-byte entry and hold a borrower reference across clear().
        let admitted = cache
            .get_or_insert_unwrapped_segment(
                UnwrappedSegmentKey {
                    tenant_id: t,
                    object: obj,
                    segment_id: 2,
                },
                512,
                || -> Result<_, ()> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"resident"),
                    })
                },
            )
            .expect("admitted");
        let borrower = match admitted {
            CacheOutcome::Cached(entry) => entry,
            CacheOutcome::Uncached(_) => panic!("512B entry must be cached"),
        };
        let actual_charge = borrower.retained_bytes();
        assert_eq!(
            actual_charge,
            borrower.value().retained_bytes(),
            "charged bytes must equal exact retained bytes of the built segment"
        );
        assert_eq!(used(), idle + actual_charge);

        // Clearing the cache removes the map's Arc, but the borrower still holds
        // the MetadataReservation so the pool stays charged until drop(borrower).
        cache.clear();
        assert_eq!(
            used(),
            idle + actual_charge,
            "borrower-held reservation must remain charged after eviction"
        );
        drop(borrower);
        assert_eq!(
            used(),
            idle,
            "pool reserved bytes must return to idle (0 delta) after last borrower drops"
        );

        // 3. Exhaust the underlying MemoryPool directly and verify cache refuses
        //    gracefully with Uncached fallback and zero leak.
        let mut drain = Vec::new();
        while let Ok(lease) = oracle.metadata().try_reserve_metadata(1 << 20) {
            drain.push(lease);
        }
        while let Ok(lease) = oracle.metadata().try_reserve_metadata(4_096) {
            drain.push(lease);
        }
        while let Ok(lease) = oracle.metadata().try_reserve_metadata(256) {
            drain.push(lease);
        }
        let oom_fallback = cache
            .get_or_insert_unwrapped_segment(
                UnwrappedSegmentKey {
                    tenant_id: t,
                    object: obj,
                    segment_id: 3,
                },
                512,
                || -> Result<_, ()> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"oom-fallback"),
                    })
                },
            )
            .expect("oom fallback succeeds");
        assert!(
            matches!(oom_fallback, CacheOutcome::Uncached(_)),
            "exhausted MemoryPool must fall back to Uncached"
        );
        assert!(cache.stats()[0].refusals >= 2);
        drop(drain);
        assert_eq!(
            used(),
            idle,
            "pool reserved bytes must return to 0 delta after releasing all reservations"
        );
    }

    /// Verifies that 8 concurrent threads missing the same key coalesce onto
    /// a single leader computation (`build_calls == 1`) and receive the exact
    /// same `Arc<ChargedEntry>`, and that a leader error wakes waiters cleanly
    /// without deadlocking.
    #[test]
    fn concurrent_single_flight_coalesces_misses_and_recovers_on_error() {
        let oracle = crate::resources::OracleResources::for_test();
        let cache = Arc::new(ImmutableFileCache::new(8 << 20, Some(oracle.metadata())));
        let t = tenant(0xD004);
        let obj = ObjectIdentity::from_path("warehouse/sf/part-000.vortex", None);
        let key = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 42,
        };

        let threads = 8_usize;
        let start = Arc::new(Barrier::new(threads));
        let build_calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(threads);

        for _ in 0..threads {
            let cache = Arc::clone(&cache);
            let start = Arc::clone(&start);
            let build_calls = Arc::clone(&build_calls);
            handles.push(thread::spawn(move || {
                start.wait();
                cache
                    .get_or_insert_unwrapped_segment(key, 256, || -> Result<_, &'static str> {
                        build_calls.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(std::time::Duration::from_millis(25));
                        Ok(UnwrappedSegment {
                            bytes: vortex::buffer::ByteBuffer::copy_from(b"single-flight-ok"),
                        })
                    })
                    .expect("single-flight succeeds")
            }));
        }

        let mut first_ptr: Option<*const super::ChargedEntry<UnwrappedSegment>> = None;
        for handle in handles {
            let outcome = handle.join().expect("thread joined");
            let entry = match outcome {
                CacheOutcome::Cached(entry) => entry,
                CacheOutcome::Uncached(_) => panic!("single-flight entry must be cached"),
            };
            let ptr = Arc::as_ptr(&entry);
            match first_ptr {
                None => first_ptr = Some(ptr),
                Some(expected) => assert_eq!(ptr, expected, "all waiters must share leader Arc"),
            }
        }
        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            1,
            "single-flight must execute builder exactly once across {threads} concurrent misses"
        );
        let stats = cache.stats()[0];
        assert_eq!(stats.misses, 1);
        assert!(stats.coalesced + stats.hits >= (threads - 1) as u64);

        // Leader failure recovery: erroring leader cleans up in-flight slot so
        // a subsequent call succeeds cleanly.
        let err_key = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 99,
        };
        let failed: Result<CacheOutcome<UnwrappedSegment>, &'static str> =
            cache.get_or_insert_unwrapped_segment(err_key, 128, || Err("transient io failure"));
        assert_eq!(failed.unwrap_err(), "transient io failure");
        let recovered = cache
            .get_or_insert_unwrapped_segment(err_key, 128, || -> Result<_, &'static str> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"recovered"),
                })
            })
            .expect("retry after leader error must succeed");
        assert!(recovered.is_cached());
    }

    /// Verifies `dict_filter_cache` rejects fallible expressions without
    /// caching, and `condition_cache` populates all-none entries on Bloom
    /// misses with `part_total() == 0`.
    #[test]
    fn dict_filter_rejects_fallible_and_condition_cache_tracks_bloom_misses() {
        let cache = ImmutableFileCache::new(4 << 20, None);
        let t = tenant(0xE005);
        let obj = ObjectIdentity::from_path("warehouse/cond/part-000.vortex", None);
        let expr_hash = *blake3::hash(b"cast_int_div").as_bytes();
        let mut called = false;
        let res = cache
            .get_or_insert_dict_filter(
                DictFilterKey {
                    tenant_id: t,
                    object: obj,
                    col_id: 1,
                    dict_slice_id: 0,
                    expr_hash,
                },
                ExprFallibility::Fallible,
                64,
                || -> Result<_, ()> {
                    called = true;
                    Ok(DictEvalEntry::Transform(vec![1, 2, 3]))
                },
            )
            .expect("fallible check succeeds");
        assert!(res.is_none(), "fallible expressions must be rejected");
        assert!(!called, "builder must not be invoked for fallible expr");

        // Bloom miss populates ConditionEntry::all_none with part_total == 0.
        let bloom_key = ConditionKey {
            tenant_id: t,
            object: obj,
            predicate_hash: *blake3::hash(b"userid=12345").as_bytes(),
            visibility_epoch: 0,
        };
        let bloom_entry = cache
            .get_or_insert_condition(bloom_key, 128, || -> Result<_, ()> {
                Ok(ConditionEntry::all_none(16))
            })
            .expect("bloom miss admitted");
        assert!(bloom_entry.is_cached());
        assert_eq!(bloom_entry.value().part_total(), 0);
        assert_eq!(bloom_entry.value().granules.len(), 16);
        assert!(cache.get_condition(&bloom_key).is_some());
    }

    /// Proves that concurrent distinct keys landing on the same shard cannot
    /// exceed the shard/namespace ceiling because `in_flight_bytes +
    /// resident_bytes` is reserved atomically before starting each build and
    /// decremented via RAII on completion or failure.
    #[test]
    fn concurrent_distinct_keys_never_exceed_namespace_ceiling() {
        let oracle = crate::resources::OracleResources::for_test();
        // 32 shards * 1024 B = 32 KiB namespace ceiling (`1024 B` per shard).
        let shard_cap = 1_024_usize;
        let namespace_cap = shard_cap * super::SHARD_COUNT;
        let cache = Arc::new(ImmutableFileCache::with_budgets(
            ImmutableFileCacheBudgets {
                unwrapped_segments_bytes: namespace_cap,
                prepared_indexes_bytes: namespace_cap,
                flat_dicts_bytes: namespace_cap,
                dict_filters_bytes: namespace_cap,
                conditions_bytes: namespace_cap,
            },
            Some(oracle.metadata()),
        ));
        let t = tenant(0xF006);
        let obj = ObjectIdentity::from_path("warehouse/inflight/part-000.vortex", None);

        // Find 6 distinct keys that hash to the exact same shard.
        let target_shard = cache.unwrapped_segments.shard_index(&UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 0,
        });
        let mut keys = Vec::new();
        for seg in 0_u32..10_000 {
            let key = UnwrappedSegmentKey {
                tenant_id: t,
                object: obj,
                segment_id: seg,
            };
            if cache.unwrapped_segments.shard_index(&key) == target_shard {
                keys.push(key);
                if keys.len() == 6 {
                    break;
                }
            }
        }
        assert_eq!(keys.len(), 6, "must find 6 keys sharing one shard");

        // Each key estimates 600 B (> half of 1024 B shard cap), so at most 1
        // concurrent leader can be admitted into the shard at a time.
        let barrier = Arc::new(Barrier::new(keys.len()));
        let max_observed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(keys.len());
        for key in keys {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            let max_observed = Arc::clone(&max_observed);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let outcome = cache
                    .get_or_insert_unwrapped_segment(key, 600, || -> Result<_, ()> {
                        let (resident, in_flight) = cache.unwrapped_segments.accounted_bytes();
                        max_observed.fetch_max(resident + in_flight, Ordering::SeqCst);
                        thread::sleep(std::time::Duration::from_millis(15));
                        Ok(UnwrappedSegment {
                            bytes: vortex::buffer::ByteBuffer::copy_from(vec![0xAB_u8; 560]),
                        })
                    })
                    .expect("admission or fallback succeeds");
                outcome.is_cached()
            }));
        }

        let mut cached_count = 0_usize;
        let mut uncached_count = 0_usize;
        for handle in handles {
            if handle.join().expect("worker joined") {
                cached_count += 1;
            } else {
                uncached_count += 1;
            }
        }
        assert!(cached_count >= 1, "at least one leader must be admitted");
        assert!(
            uncached_count >= 1,
            "concurrent distinct keys exceeding shard cap must fall back uncached"
        );
        assert!(
            max_observed.load(Ordering::SeqCst) <= shard_cap,
            "in_flight + resident ({}) must never exceed shard ceiling ({shard_cap})",
            max_observed.load(Ordering::SeqCst)
        );
        let (resident_after, in_flight_after) = cache.unwrapped_segments.accounted_bytes();
        assert_eq!(in_flight_after, 0, "in_flight_bytes must return to 0");
        assert!(resident_after <= shard_cap);
    }

    /// Proves that actual retained bytes are reconciled on insert: under-estimated
    /// payloads are charged at their true retained size, and payloads whose actual
    /// size exceeds the shard ceiling are refused cleanly with zero pool leak.
    #[test]
    fn actual_retained_bytes_reconciled_on_insert_and_oversized_refused() {
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let shard_cap = 1_024_usize;
        let cache = ImmutableFileCache::with_budgets(
            ImmutableFileCacheBudgets {
                unwrapped_segments_bytes: shard_cap * super::SHARD_COUNT,
                prepared_indexes_bytes: shard_cap * super::SHARD_COUNT,
                flat_dicts_bytes: shard_cap * super::SHARD_COUNT,
                dict_filters_bytes: shard_cap * super::SHARD_COUNT,
                conditions_bytes: shard_cap * super::SHARD_COUNT,
            },
            Some(oracle.metadata()),
        );
        let t = tenant(0xF007);
        let obj = ObjectIdentity::from_path("warehouse/reconcile/part-000.vortex", None);

        // 1. Estimate 64 B, actually build 400 B payload -> charged exact retained_bytes().
        let key1 = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 1,
        };
        let outcome = cache
            .get_or_insert_unwrapped_segment(key1, 64, || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(vec![7_u8; 400]),
                })
            })
            .expect("admitted");
        let entry = match outcome {
            CacheOutcome::Cached(e) => e,
            CacheOutcome::Uncached(_) => panic!("400B segment must fit 1024B shard"),
        };
        let expected_actual = entry.value().retained_bytes();
        assert!(expected_actual >= 400);
        assert_eq!(entry.retained_bytes(), expected_actual);
        assert_eq!(used(), idle + expected_actual);
        let (resident, in_flight) = cache.unwrapped_segments.accounted_bytes();
        assert_eq!(resident, expected_actual);
        assert_eq!(in_flight, 0);

        // 2. Estimate 64 B, actually build 2048 B (> 1024 B shard cap) -> refused uncached!
        let key2 = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 2,
        };
        let oversized = cache
            .get_or_insert_unwrapped_segment(key2, 64, || -> Result<_, ()> {
                Ok(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(vec![9_u8; 2_048]),
                })
            })
            .expect("uncached fallback succeeds");
        assert!(
            matches!(oversized, CacheOutcome::Uncached(_)),
            "actual size exceeding shard cap must be refused uncached"
        );
        assert_eq!(used(), idle + expected_actual);

        cache.clear();
        drop(entry);
        assert_eq!(used(), idle);
    }

    /// Proves that both synchronous and async single-flight waiters wake and
    /// return [`super::CacheAdmissionError::Cancelled`] promptly when their
    /// [`tokio_util::sync::CancellationToken`] fires while a slow leader is
    /// still blocked.
    #[tokio::test]
    async fn cancelled_waiter_wakes_promptly_sync_and_async() {
        use tokio_util::sync::CancellationToken;

        let cache = Arc::new(ImmutableFileCache::new(4 << 20, None));
        let t = tenant(0xF008);
        let obj = ObjectIdentity::from_path("warehouse/cancel/part-000.vortex", None);
        let key = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 77,
        };

        // Start a leader that blocks until `release_leader` is signalled.
        let leader_entered = Arc::new(tokio::sync::Notify::new());
        let release_leader = Arc::new(tokio::sync::Notify::new());
        let leader_cache = Arc::clone(&cache);
        let entered_clone = Arc::clone(&leader_entered);
        let release_clone = Arc::clone(&release_leader);
        let leader_task = tokio::spawn(async move {
            leader_cache
                .get_or_insert_unwrapped_segment_async(key, 128, None, || async move {
                    entered_clone.notify_one();
                    release_clone.notified().await;
                    Ok::<_, ()>(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"slow-leader"),
                    })
                })
                .await
        });

        leader_entered.notified().await;

        // 1. Async waiter cancels promptly while leader is still blocked.
        let async_cancel = CancellationToken::new();
        let cancel_trigger = async_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            cancel_trigger.cancel();
        });
        let started = std::time::Instant::now();
        let async_res = cache
            .get_or_insert_unwrapped_segment_async(key, 128, Some(&async_cancel), || async {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: vortex::buffer::ByteBuffer::copy_from(b"should-not-run"),
                })
            })
            .await;
        assert_eq!(
            async_res.unwrap_err(),
            super::CacheAdmissionError::Cancelled
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "async waiter must wake promptly on cancellation"
        );

        // 2. Sync waiter cancels promptly while leader is still blocked.
        let sync_cancel = CancellationToken::new();
        let sync_trigger = sync_cancel.clone();
        let sync_cache = Arc::clone(&cache);
        let sync_handle = thread::spawn(move || {
            let sync_started = std::time::Instant::now();
            let res = sync_cache.get_or_insert_unwrapped_segment_cancellable(
                key,
                128,
                &sync_cancel,
                || -> Result<_, ()> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(b"should-not-run"),
                    })
                },
            );
            (res, sync_started.elapsed())
        });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        sync_trigger.cancel();
        let (sync_res, sync_elapsed) = sync_handle.join().expect("sync waiter thread joined");
        assert_eq!(sync_res.unwrap_err(), super::CacheAdmissionError::Cancelled);
        assert!(
            sync_elapsed < std::time::Duration::from_secs(1),
            "sync waiter must wake promptly on cancellation"
        );

        // Release the leader and confirm it still completes cleanly.
        release_leader.notify_one();
        let leader_res = leader_task
            .await
            .expect("leader joined")
            .expect("leader ok");
        assert!(leader_res.is_cached());
    }

    /// Verifies `varbin_array_from_retained_flat_dict` pairs non-nullable and
    /// nullable `DType::Utf8` targets with matching validity (`NonNullable` vs
    /// `AllValid`) instead of panicking on `utf8?`.
    #[test]
    fn varbin_array_from_retained_flat_dict_matches_dtype_nullability() {
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::array::dtype::{DType, Nullability};

        let retained =
            super::RetainedFlatDict::Uncached(Arc::new(super::UncachedFlatDictReservation {
                flat: FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 5, 9]),
                    bytes: b"alphabeta".to_vec(),
                    is_sorted: true,
                    empty_code: None,
                    is_binary: false,
                },
                reservation: None,
            }));
        let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
        for nullability in [Nullability::NonNullable, Nullability::Nullable] {
            let dtype = DType::Utf8(nullability);
            let arr = super::varbin_array_from_retained_flat_dict(retained.clone(), dtype.clone());
            assert_eq!(arr.dtype(), &dtype);
            let vbv = arr
                .execute::<VarBinViewArray>(&mut ctx)
                .expect("execute VarBinViewArray");
            assert_eq!(vbv.len(), 2);
            assert_eq!(vbv.bytes_at(0).as_slice(), b"alpha");
            assert_eq!(vbv.bytes_at(1).as_slice(), b"beta");
        }
    }

    /// Verifies `varbin_array_from_retained_flat_dict` shares both payload bytes
    /// and `Buffer<u32>` offsets zero-copy, and `extract_retained_flat_dict`
    /// accepts only unsliced, all-valid `VarBin`/`VarBinView` arrays matching
    /// `flat.len()`.
    #[test]
    fn extract_retained_flat_dict_enforces_unsliced_all_valid_and_zero_copy() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, VarBin, VarBinArray, VarBinViewArray};
        use vortex::array::dtype::{DType, Nullability};
        use vortex::array::validity::Validity;

        let retained =
            super::RetainedFlatDict::Uncached(Arc::new(super::UncachedFlatDictReservation {
                flat: FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 15, 31]),
                    bytes: b"long-alpha-val!long-beta-value!".to_vec(),
                    is_sorted: true,
                    empty_code: None,
                    is_binary: false,
                },
                reservation: None,
            }));
        let flat_bytes_ptr = retained.flat().bytes.as_ptr();
        let flat_offsets_ptr = retained.flat().offsets.as_ptr();

        let arr = super::varbin_array_from_retained_flat_dict(
            retained.clone(),
            DType::Utf8(Nullability::NonNullable),
        );
        // Zero-copy pointer identity on both bytes and Buffer<u32> offsets.
        let vb = arr.as_opt::<VarBin>().expect("VarBin array");
        assert_eq!(
            vb.bytes().as_ptr(),
            flat_bytes_ptr,
            "VarBin bytes must share FlatDict::bytes zero-copy"
        );
        let offsets_prim = vb
            .offsets()
            .as_opt::<Primitive>()
            .expect("Primitive offsets");
        assert_eq!(
            offsets_prim.as_slice::<u32>().as_ptr(),
            flat_offsets_ptr,
            "VarBin offsets must share FlatDict::offsets Buffer<u32> zero-copy"
        );
        assert!(
            super::extract_retained_flat_dict(&arr).is_some(),
            "unsliced all-valid VarBin must extract RetainedFlatDict"
        );

        // Sliced VarBin (len < flat.len()) must be rejected.
        let sliced_vb = arr.slice(0..1).expect("slice VarBin");
        assert!(
            super::extract_retained_flat_dict(&sliced_vb).is_none(),
            "sliced VarBin sharing FlatDictBytesOwner must not return full FlatDict"
        );

        // Canonicalized unsliced VarBinView with out-of-line views (>12 bytes)
        // must extract, while a sliced VarBinView must be rejected.
        let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
        let vbv = arr
            .clone()
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute VarBinViewArray")
            .into_array();
        assert!(
            super::extract_retained_flat_dict(&vbv).is_some(),
            "unsliced all-valid VarBinView sharing FlatDictBytesOwner must extract"
        );
        let sliced_vbv = vbv.slice(0..1).expect("slice VarBinView");
        assert!(
            super::extract_retained_flat_dict(&sliced_vbv).is_none(),
            "sliced VarBinView must not return full FlatDict"
        );

        // Masked VarBin with a NULL entry sharing FlatDictBytesOwner must be rejected.
        let masked_vb = VarBinArray::new(
            vb.offsets().clone(),
            vb.bytes().clone(),
            DType::Utf8(Nullability::Nullable),
            Validity::from_iter([true, false]),
            &mut ctx,
        )
        .into_array();
        assert!(
            super::extract_retained_flat_dict(&masked_vb).is_none(),
            "masked VarBin with NULLs must not extract all-valid FlatDict"
        );
    }

    /// Proves that `prepared_indexes` admits a wide-file `PreparedFileIndex`
    /// larger than `prepared_indexes_bytes / 32` while strictly refusing
    /// entries exceeding `prepared_indexes_bytes` without invoking `build`.
    #[tokio::test]
    async fn prepared_indexes_admits_wide_file_within_namespace_and_refuses_without_building() {
        let budgets = ImmutableFileCacheBudgets {
            unwrapped_segments_bytes: 1 << 20,
            prepared_indexes_bytes: 64 << 20,
            flat_dicts_bytes: 1 << 20,
            dict_filters_bytes: 1 << 20,
            conditions_bytes: 1 << 20,
        };
        let cache = ImmutableFileCache::with_budgets(budgets, None);
        let t = tenant(0xF099);

        // 32 MiB estimate exceeds `64 MiB / 32 = 2 MiB` but fits the
        // `prepared_indexes` namespace ceiling (`64 MiB`).
        let fits_key = PreparedIndexKey {
            tenant_id: t,
            object: ObjectIdentity::from_path("warehouse/hits/wide-000.vortex", None),
        };
        let built = Arc::new(AtomicUsize::new(0));
        let built_fit = Arc::clone(&built);
        let outcome = cache
            .try_get_or_insert_prepared_index_async(fits_key, 32 << 20, None, || async move {
                built_fit.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(PreparedFileIndex {
                    row_count: 14_285_714,
                    granule_rows: 8_192,
                    columns: Vec::new(),
                })
            })
            .await
            .expect("wide file within prepared_indexes_bytes must not error");
        assert!(
            matches!(outcome, super::CacheAdmissionOutcome::Cached(_)),
            "32 MiB prepared index must be admitted into 64 MiB prepared_indexes namespace"
        );
        assert_eq!(built.load(Ordering::SeqCst), 1);

        // 65 MiB estimate exceeds `prepared_indexes_bytes` (64 MiB): must
        // return `Refused` without invoking `build`.
        let oversized_key = PreparedIndexKey {
            tenant_id: t,
            object: ObjectIdentity::from_path("warehouse/hits/oversized.vortex", None),
        };
        let built_refused = Arc::clone(&built);
        let refused = cache
            .try_get_or_insert_prepared_index_async(oversized_key, 65 << 20, None, || async move {
                built_refused.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(PreparedFileIndex {
                    row_count: 1,
                    granule_rows: 8_192,
                    columns: Vec::new(),
                })
            })
            .await
            .expect("refusal must return Ok(Refused)");
        assert!(
            matches!(refused, super::CacheAdmissionOutcome::Refused),
            "entry exceeding prepared_indexes_bytes must be refused"
        );
        assert_eq!(
            built.load(Ordering::SeqCst),
            1,
            "refused prepared index must never invoke build"
        );
        assert!(cache.stats()[1].refusals >= 1);
    }
}
