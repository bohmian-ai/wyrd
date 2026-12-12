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
//! - **Single unified CLOCK cache:** All five immutable-file entry classes
//!   share one byte budget (`managed_memory_bytes / 2` by default) with zero
//!   static percentage splits and zero per-shard byte walls, so large `68 MiB`
//!   dictionaries, `30 MiB` prepared indexes, and `100 KiB` unwrapped segments
//!   share the full ceiling seamlessly. Warm hits take a shared `RwLock` read
//!   lock and flip an atomic reference bit without write-lock contention.
//! - **Reserve before allocate:** Admission acquires a fallible
//!   [`MetadataReservation`] from [`OracleMetadataResources::try_reserve_metadata`]
//!   *before* allocating the cached payload (never an infallible `grow`). On
//!   refusal after cold eviction, callers fall back cleanly to uncached
//!   execution.
//! - **Borrower-held reservations:** Every cached value lives inside
//!   `Arc<ChargedEntry<V>>` together with its [`MetadataReservation`]. Cache
//!   eviction drops only the cache's `Arc`, so the pool charge stays accounted
//!   until the last active borrower (including any zero-copy `VarBinArray` or
//!   Arrow buffer view) drops its handle.
//! - **Single-flight coalescing:** Concurrent misses for the same key share
//!   one in-flight computation without holding any cache lock across IO or CPU
//!   work, and a drop guard guarantees waiters wake even if the leader fails
//!   or panics.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
#[cfg(test)]
use std::sync::{Condvar, Mutex};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
#[cfg(test)]
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::{PrimitiveArray, VarBinArray};
use vortex::array::dtype::{DType, Nullability};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, IntoArray as _, VortexSessionExecute as _};
use vortex::buffer::{Alignment, ByteBuffer};
use wyrd_spec::DataTenantId;

use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::single_flight::{SingleFlightCancelled, SingleFlightGate};

/// Maximum eviction rounds attempted when retrying `MemoryPool::try_reserve_metadata`
/// against an exhausted shared pool.
const MAX_POOL_EVICTION_ROUNDS: usize = 4;

/// Monotonic entry identity counter so secondary table admission and rollback
/// always match the exact [`ChargedEntryCore`] instance rather than key alone.
static NEXT_CACHE_ENTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Number of logical entry classes tracked in [`ImmutableFileCache`].
const CACHE_KIND_COUNT: usize = 5;

/// Test-only counter tracking how many times [`build_varbin_array_from_retained`]
/// runs `VarBinArray::new` validation (UTF-8 + monotonic offsets).
#[cfg(test)]
static VARBIN_ARRAY_BUILD_COUNT: AtomicU64 = AtomicU64::new(0);

/// Test-only counter tracking how many times a [`FlatDict`] or
/// [`NullableFlatDict`] `Fp128` fingerprint table is built.
#[cfg(test)]
static FLAT_DICT_FP128_BUILD_COUNT: AtomicU64 = AtomicU64::new(0);

/// Returns the cumulative number of [`FlatDict`] / [`NullableFlatDict`]
/// `Fp128` fingerprint tables built in this process (test-only telemetry).
#[cfg(test)]
#[must_use]
pub fn flat_dict_fp128_builds() -> u64 {
    FLAT_DICT_FP128_BUILD_COUNT.load(Ordering::Relaxed)
}

/// Internal trait computing exact retained heap bytes for a cached value so
/// admission always charges actual retained memory rather than caller estimates.
trait RetainedBytes {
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

    /// Computes per-entry 64-bit hashes using the canonical fused byte hasher
    /// (`LocalByteHasher::with_seed(BYTE_HASHER_SEED)`).
    ///
    /// # Panics
    ///
    /// Panics if [`Self::len`] exceeds `u32::MAX` (unreachable because offsets
    /// are indexed by `u32`).
    #[must_use]
    pub fn compute_entry_hashes(&self) -> Box<[u64]> {
        let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
            crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
        );
        let len = self.len();
        let mut hashes = Vec::with_capacity(len);
        for idx in 0..len {
            let code = u32::try_from(idx).expect("FlatDict entry index fits in u32");
            let bytes = self.get_bytes(code).unwrap_or(&[]);
            hashes.push(hasher.hash_bytes(bytes));
        }
        hashes.into_boxed_slice()
    }

    /// Estimates retained heap bytes for this flat dictionary.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.offsets.len().saturating_mul(size_of::<u32>()))
            .saturating_add(self.bytes.capacity())
    }
}

/// Contiguous decoded dictionary paired with a compact validity bitmask for
/// dictionaries that contain SQL `NULL` entries.
///
/// NULL slots occupy zero payload bytes (`offsets[i] == offsets[i + 1]`) and
/// are guarded by `validity` so NULL codes never dereference string bytes and
/// always hash as `STR_NULL_HASH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NullableFlatDict {
    /// Underlying contiguous offsets and payload bytes (`is_sorted == false`
    /// whenever any entry is NULL).
    pub flat: FlatDict,
    /// Compact 1-bit-per-entry validity bitmask (`bits.len() == flat.len()`).
    /// `None` indicates all entries are valid.
    pub validity: Option<vortex::buffer::BitBuffer>,
}

impl NullableFlatDict {
    /// Returns the number of dictionary entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.flat.len()
    }

    /// Returns whether the dictionary contains zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flat.is_empty()
    }

    /// Returns `true` when this dictionary carries a NULL validity bitmask.
    #[inline]
    #[must_use]
    pub const fn has_nulls(&self) -> bool {
        self.validity.is_some()
    }

    /// Returns `true` when `code` is in bounds and non-null.
    #[inline]
    #[must_use]
    pub fn is_valid(&self, code: u32) -> bool {
        let Ok(idx) = usize::try_from(code) else {
            return false;
        };
        if idx >= self.flat.len() {
            return false;
        }
        self.validity.as_ref().is_none_or(|bits| bits.value(idx))
    }

    /// Returns the byte slice for `code`, or `None` if `code` is NULL or out of bounds.
    #[inline]
    #[must_use]
    pub fn get_bytes(&self, code: u32) -> Option<&[u8]> {
        if !self.is_valid(code) {
            return None;
        }
        self.flat.get_bytes(code)
    }

    /// Returns the exact UTF-8 byte length of `code`, or `None` if `code` is
    /// NULL or out of bounds.
    #[inline]
    #[must_use]
    pub fn byte_len(&self, code: u32) -> Option<usize> {
        if !self.is_valid(code) {
            return None;
        }
        self.flat.byte_len(code)
    }

    /// Returns a zero-copy Vortex [`vortex::mask::Mask`] for this dictionary's entries.
    #[must_use]
    pub fn validity_mask(&self) -> vortex::mask::Mask {
        match &self.validity {
            None => vortex::mask::Mask::AllTrue(self.flat.len()),
            Some(bits) => vortex::mask::Mask::from_buffer(bits.clone()),
        }
    }

    /// Computes per-entry 64-bit hashes using the canonical fused byte hasher
    /// (`LocalByteHasher::with_seed(BYTE_HASHER_SEED)`), storing `STR_NULL_HASH`
    /// for NULL slots without dereferencing payload bytes.
    ///
    /// # Panics
    ///
    /// Panics if [`Self::len`] exceeds `u32::MAX` (unreachable because offsets
    /// are indexed by `u32`).
    #[must_use]
    pub fn compute_entry_hashes(&self) -> Box<[u64]> {
        let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
            crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
        );
        let len = self.flat.len();
        let mut hashes = Vec::with_capacity(len);
        for idx in 0..len {
            let code = u32::try_from(idx).expect("NullableFlatDict entry index fits in u32");
            let hash = match self.get_bytes(code) {
                Some(bytes) => hasher.hash_bytes(bytes),
                None => crate::oracle::vortex_engine::german_str::STR_NULL_HASH,
            };
            hashes.push(hash);
        }
        hashes.into_boxed_slice()
    }

    /// Estimates retained heap bytes for this nullable flat dictionary,
    /// including the compact validity bitmask buffer and pre-admitted per-code
    /// `entry_hashes` table (`len * size_of::<u64>()`).
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let flat_heap = self
            .flat
            .offsets
            .len()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.flat.bytes.capacity());
        let validity_heap = self.validity.as_ref().map_or(0, |b| b.inner().len());
        let entry_hashes_heap = self.flat.len().saturating_mul(size_of::<u64>());
        std::mem::size_of::<Self>()
            .saturating_add(flat_heap)
            .saturating_add(validity_heap)
            .saturating_add(entry_hashes_heap)
    }
}

/// Compact per-code 128-bit fingerprint table built directly from front-coded
/// dictionary bytes without materializing an expanded string payload image.
///
/// Stores exactly 16 bytes per entry (`[lo, hi]` where `lo` is the canonical
/// 64-bit `LocalByteHasher(BYTE_HASHER_SEED)` partition hash matching
/// [`FlatDict::compute_entry_hashes`] / [`NullableFlatDict::compute_entry_hashes`]
/// and `hi` is an independent 64-bit secondary fingerprint; `[0, 0]` for NULL
/// entries) plus an optional 1-bit-per-entry validity mask. Callers needing a
/// 64-bit partition hash read `fp[0]` via [`Self::hash64`] without allocating a
/// separate 8-byte-per-code hash array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictFingerprintTable {
    /// Per-code 128-bit fingerprints (`[lo, hi]`, 16 bytes/code).
    pub fingerprints: Box<[[u64; 2]]>,
    /// Optional 1-bit-per-entry validity bitmask (`None` when all valid).
    pub validity: Option<vortex::buffer::BitBuffer>,
}

impl DictFingerprintTable {
    /// Returns the number of dictionary entries covered by this table.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.fingerprints.len()
    }

    /// Returns whether the table contains zero dictionary entries.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fingerprints.is_empty()
    }

    /// Returns `true` when `code` is in bounds and non-null.
    #[inline]
    #[must_use]
    pub fn is_valid(&self, code: u32) -> bool {
        let Ok(idx) = usize::try_from(code) else {
            return false;
        };
        if idx >= self.fingerprints.len() {
            return false;
        }
        self.validity.as_ref().is_none_or(|bits| bits.value(idx))
    }

    /// Returns the 128-bit fingerprint `[lo, hi]` for `code`, or `None` if
    /// `code` is out of bounds or NULL.
    #[inline]
    #[must_use]
    pub fn fp128(&self, code: u32) -> Option<[u64; 2]> {
        if !self.is_valid(code) {
            return None;
        }
        let idx = usize::try_from(code).ok()?;
        self.fingerprints.get(idx).copied()
    }

    /// Returns a 64-bit hash for `code` derived directly from its 128-bit
    /// fingerprint (`fp[0]`), or `STR_NULL_HASH` for NULL codes, or `None` if
    /// `code` is out of bounds.
    #[inline]
    #[must_use]
    pub fn hash64(&self, code: u32) -> Option<u64> {
        let idx = usize::try_from(code).ok()?;
        let fp = *self.fingerprints.get(idx)?;
        if self.validity.as_ref().is_some_and(|bits| !bits.value(idx)) {
            Some(crate::oracle::vortex_engine::german_str::STR_NULL_HASH)
        } else {
            Some(fp[0])
        }
    }

    /// Borrows the per-code 128-bit fingerprint slice (16 bytes/code).
    #[inline]
    #[must_use]
    pub fn fingerprints(&self) -> &[[u64; 2]] {
        &self.fingerprints
    }

    /// Returns the retained heap footprint in bytes for this table
    /// (`size_of::<Self>() + len * 16 + validity_bytes`).
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let fp_bytes = self
            .fingerprints
            .len()
            .saturating_mul(size_of::<[u64; 2]>());
        let validity_bytes = self.validity.as_ref().map_or(0, |b| b.inner().len());
        std::mem::size_of::<Self>()
            .saturating_add(fp_bytes)
            .saturating_add(validity_bytes)
    }
}

/// Computes the canonical 32-byte BLAKE3 path hash used for storage provenance.
#[must_use]
pub fn path_hash_of(path: &str) -> [u8; 32] {
    *blake3::hash(path.as_bytes()).as_bytes()
}

/// Governing pool reservation owned directly inside a [`FlatDictFp128Table`].
///
/// Storing the reservation inside the shared `Arc<FlatDictFp128Table>` ensures
/// the reservation can never drop while any caller still holds a reference to
/// the fingerprint table, even if the owning [`ImmutableFileCache`] entry is
/// evicted or cleared.
#[derive(Debug)]
enum Fp128TableReservation {
    /// Unpooled table (cache constructed without [`OracleMetadataResources`]).
    None,
    /// Cache-resident metadata pool reservation.
    Metadata {
        /// Retained metadata reservation dropped with the table.
        _reservation: MetadataReservation,
    },
    /// Uncached query-execution [`MemoryPool`] reservation.
    Query {
        /// Retained query-pool reservation dropped with the table.
        _reservation: MemoryReservation,
    },
}

/// Memory-governed, immutable per-code keyed 128-bit fingerprint table
/// (`[lo, hi]` per dictionary code, allocated once via `try_reserve_exact` —
/// zero 2× conversion copy peak).
///
/// Couples its governing memory reservation directly inside the shared `Arc`
/// allocation so the reservation remains held until the last borrower drops.
#[derive(Debug)]
pub struct FlatDictFp128Table {
    /// Exact-capacity keyed 128-bit fingerprints (`[lo, hi]` per code).
    fps: Vec<[u64; 2]>,
    /// Exact byte charge (`len * 16 + size_of::<Vec<[u64; 2]>>()`).
    charged_bytes: usize,
    /// Governing pool reservation released only when the final `Arc` drops.
    _reservation: Fp128TableReservation,
}

impl FlatDictFp128Table {
    /// Constructs a query-pool-governed [`FlatDictFp128Table`] from an
    /// exact-capacity `fps` vector and its [`MemoryReservation`].
    #[must_use]
    pub(crate) fn from_query_pool(
        fps: Vec<[u64; 2]>,
        charged_bytes: usize,
        reservation: MemoryReservation,
    ) -> Self {
        Self {
            fps,
            charged_bytes,
            _reservation: Fp128TableReservation::Query {
                _reservation: reservation,
            },
        }
    }

    /// Borrows the underlying `[lo, hi]` fingerprint slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[[u64; 2]] {
        &self.fps
    }

    /// Returns the number of dictionary entries covered by this table.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.fps.len()
    }

    /// Returns whether the table contains zero entries.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fps.is_empty()
    }

    /// Returns the allocated element capacity of the backing vector.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.fps.capacity()
    }

    /// Returns the exact byte footprint charged to the governing pool.
    #[inline]
    #[must_use]
    pub const fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }
}

impl std::ops::Deref for FlatDictFp128Table {
    type Target = [[u64; 2]];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.fps
    }
}

/// Retained backing for one contiguous [`FlatDict`] or [`NullableFlatDict`]
/// dictionary slice, either borrower-pinned in [`ImmutableFileCache`] or held
/// uncached with an optional query-execution [`MemoryReservation`] on cache
/// refusal.
#[derive(Clone)]
pub enum RetainedFlatDict {
    /// Borrower-pinned all-valid entry inside [`ImmutableFileCache`].
    Cached(Arc<ChargedEntry<FlatDict>>),
    /// Borrower-pinned nullable entry inside [`ImmutableFileCache`].
    CachedNullable(Arc<ChargedEntry<NullableFlatDict>>),
    /// Cache-refused uncached all-valid [`FlatDict`] governed by query memory
    /// when a `MemoryPool` was bound.
    Uncached(Arc<UncachedFlatDictReservation>),
    /// Cache-refused uncached nullable [`NullableFlatDict`] governed by query
    /// memory when a `MemoryPool` was bound.
    UncachedNullable(Arc<UncachedNullableFlatDictReservation>),
}

impl RetainedFlatDict {
    /// Borrows the underlying [`FlatDict`].
    #[inline]
    #[must_use]
    pub fn flat(&self) -> &FlatDict {
        match self {
            Self::Cached(entry) => entry.value(),
            Self::CachedNullable(entry) => &entry.value().flat,
            Self::Uncached(uncached) => &uncached.flat,
            Self::UncachedNullable(uncached) => &uncached.dict.flat,
        }
    }

    /// Borrows the compact validity bitmask when this dictionary contains NULLs.
    #[inline]
    #[must_use]
    pub fn validity(&self) -> Option<&vortex::buffer::BitBuffer> {
        match self {
            Self::Cached(_) | Self::Uncached(_) => None,
            Self::CachedNullable(entry) => entry.value().validity.as_ref(),
            Self::UncachedNullable(uncached) => uncached.dict.validity.as_ref(),
        }
    }

    /// Returns `true` when this dictionary contains NULL entries.
    #[inline]
    #[must_use]
    pub fn has_nulls(&self) -> bool {
        self.validity().is_some()
    }

    /// Returns `true` when `code` is in bounds and non-null.
    #[inline]
    #[must_use]
    pub fn is_valid(&self, code: u32) -> bool {
        let Ok(idx) = usize::try_from(code) else {
            return false;
        };
        if idx >= self.flat().len() {
            return false;
        }
        self.validity().is_none_or(|bits| bits.value(idx))
    }

    /// Returns the byte slice for `code`, or `None` if `code` is NULL or out of
    /// bounds.
    #[inline]
    #[must_use]
    pub fn get_bytes(&self, code: u32) -> Option<&[u8]> {
        if !self.is_valid(code) {
            return None;
        }
        self.flat().get_bytes(code)
    }

    /// Returns a zero-copy Vortex [`vortex::mask::Mask`] for this dictionary's
    /// entries.
    #[must_use]
    pub fn validity_mask(&self) -> vortex::mask::Mask {
        match self.validity() {
            None => vortex::mask::Mask::AllTrue(self.flat().len()),
            Some(bits) => vortex::mask::Mask::from_buffer(bits.clone()),
        }
    }

    /// Returns `true` when this dictionary is already charged against either
    /// [`ImmutableFileCache`] or a query [`MemoryReservation`].
    #[inline]
    #[must_use]
    pub fn is_charged(&self) -> bool {
        match self {
            Self::Cached(_) | Self::CachedNullable(_) => true,
            Self::Uncached(uncached) => uncached.reservation.is_some(),
            Self::UncachedNullable(uncached) => uncached.reservation.is_some(),
        }
    }

    /// Returns the borrower-pinned all-valid cache entry when cache-resident.
    #[inline]
    #[must_use]
    pub fn as_cached(&self) -> Option<&Arc<ChargedEntry<FlatDict>>> {
        match self {
            Self::Cached(entry) => Some(entry),
            Self::CachedNullable(_) | Self::Uncached(_) | Self::UncachedNullable(_) => None,
        }
    }

    /// Returns `true` when this dictionary is cache-resident inside
    /// [`ImmutableFileCache`] (either all-valid or nullable).
    #[inline]
    #[must_use]
    pub const fn is_cached(&self) -> bool {
        matches!(self, Self::Cached(_) | Self::CachedNullable(_))
    }

    /// Returns the lazily cached per-entry 64-bit hash slice when this
    /// dictionary is cache-resident in [`ImmutableFileCache`], or `None` when
    /// uncached.
    #[inline]
    #[must_use]
    pub fn entry_hashes(&self) -> Option<&[u64]> {
        match self {
            Self::Cached(entry) => Some(entry.entry_hashes()),
            Self::CachedNullable(entry) => Some(entry.entry_hashes()),
            Self::Uncached(_) | Self::UncachedNullable(_) => None,
        }
    }

    /// Returns the heap bytes currently retained by lazily computed
    /// `entry_hashes` (`0` when uncached or before first access).
    #[inline]
    #[must_use]
    pub fn entry_hashes_bytes(&self) -> usize {
        match self {
            Self::Cached(entry) => entry.entry_hashes_bytes(),
            Self::CachedNullable(entry) => entry.entry_hashes_bytes(),
            Self::Uncached(_) | Self::UncachedNullable(_) => 0,
        }
    }

    /// Returns the memory-governed per-entry keyed 128-bit fingerprint table
    /// (`Arc<FlatDictFp128Table>`) for this dictionary.
    ///
    /// For [`Self::Cached`] and [`Self::CachedNullable`], the table is built
    /// lazily once via single-flight coordination on the cache entry, admitted
    /// against [`ImmutableFileCache`]'s unified byte ceiling (running CLOCK
    /// eviction if needed) and [`OracleMetadataResources`], and reused across
    /// queries until eviction or clear. For [`Self::Uncached`] and
    /// [`Self::UncachedNullable`], the table is charged to `pool` and coupled
    /// with its [`MemoryReservation`] inside the returned `Arc`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving or
    /// allocating the fingerprint buffer exceeds the cache ceiling or
    /// governing pool, or [`DataFusionError::Execution`] if cancelled or
    /// lock-poisoned.
    pub fn entry_fp128(
        &self,
        pool: &Arc<dyn MemoryPool>,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        match self {
            Self::Cached(entry) => entry.entry_fp128(cancellation),
            Self::CachedNullable(entry) => entry.entry_fp128(cancellation),
            Self::Uncached(uncached) => {
                build_uncached_flat_dict_fp128(&uncached.flat, pool, cancellation)
            }
            Self::UncachedNullable(uncached) => {
                build_uncached_flat_dict_fp128(&uncached.dict.flat, pool, cancellation)
            }
        }
    }

    /// Returns the heap bytes currently retained by the cached `Fp128` table
    /// (`0` when uncached or before first access).
    #[inline]
    #[must_use]
    pub fn entry_fp128_bytes(&self) -> usize {
        match self {
            Self::Cached(entry) => entry.entry_fp128_bytes(),
            Self::CachedNullable(entry) => entry.entry_fp128_bytes(),
            Self::Uncached(_) | Self::UncachedNullable(_) => 0,
        }
    }

    /// Returns retained heap bytes for this dictionary backing (including
    /// validity bitmask bytes when nullable).
    #[inline]
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        match self {
            Self::Cached(entry) => entry.retained_bytes(),
            Self::CachedNullable(entry) => entry.retained_bytes(),
            Self::Uncached(uncached) => uncached.flat.retained_bytes(),
            Self::UncachedNullable(uncached) => uncached.dict.retained_bytes(),
        }
    }
}

/// Uncached [`FlatDict`] paired with its optional query-execution
/// [`MemoryReservation`] on cache admission refusal.
pub struct UncachedFlatDictReservation {
    /// Contiguous decoded flat dictionary.
    pub flat: FlatDict,
    /// Query-pool memory reservation dropped when the last borrower releases.
    pub reservation: Option<MemoryReservation>,
}

/// Uncached [`NullableFlatDict`] paired with its optional query-execution
/// [`MemoryReservation`] on cache admission refusal.
pub struct UncachedNullableFlatDictReservation {
    /// Contiguous decoded nullable flat dictionary.
    pub dict: NullableFlatDict,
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

/// Builds and validates one zero-copy Vortex `VarBinArray` over `retained`.
fn build_varbin_array_from_retained(retained: RetainedFlatDict, dtype: DType) -> VortexArrayRef {
    #[cfg(test)]
    VARBIN_ARRAY_BUILD_COUNT.fetch_add(1, Ordering::Relaxed);
    let offsets_buf = retained.flat().offsets.clone();
    let offsets_arr = PrimitiveArray::new(offsets_buf, Validity::NonNullable).into_array();
    let (effective_dtype, validity) = if let Some(bits) = retained.validity() {
        (dtype.as_nullable(), Validity::from(bits.clone()))
    } else {
        let validity = Validity::from(dtype.nullability());
        (dtype, validity)
    };
    let bytes_buf =
        ByteBuffer::from_external_owner(FlatDictBytesOwner(retained), Alignment::new(1));
    let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
    VarBinArray::new(offsets_arr, bytes_buf, effective_dtype, validity, &mut ctx).into_array()
}

/// Returns a zero-copy Vortex `VarBinArray` directly over `retained`'s
/// contiguous [`FlatDict`] or [`NullableFlatDict`] (`Buffer<u32>` offsets via
/// `Arc` clone and [`FlatDictBytesOwner`] payload) without copying offsets or
/// rebuilding `VarBinViewArray`.
///
/// For cache-resident [`RetainedFlatDict::Cached`] and
/// [`RetainedFlatDict::CachedNullable`] entries whose [`DType`] matches
/// [`FlatDict::is_binary`], validated `VarBinArray` views are built once per
/// entry and reused via cheap `Arc` clone on warm hits — avoiding
/// `VortexSession::empty()`, `simdutf8`, and monotonic-offset re-validation on
/// every hit while keeping the underlying [`MetadataReservation`] alive for as
/// long as any borrower holds the array.
#[must_use]
pub fn varbin_array_from_retained_flat_dict(
    retained: RetainedFlatDict,
    dtype: DType,
) -> VortexArrayRef {
    match retained {
        RetainedFlatDict::Cached(ref entry) => {
            let flat = entry.value();
            let dtype_matches = matches!(
                (&dtype, flat.is_binary),
                (DType::Binary(_), true) | (DType::Utf8(_), false)
            );
            if dtype_matches {
                let slot = match dtype.nullability() {
                    Nullability::NonNullable => &entry.flat_dict_views.non_nullable,
                    Nullability::Nullable => &entry.flat_dict_views.nullable,
                };
                return slot
                    .get_or_init(|| {
                        let leaf_owner = Arc::new(ChargedEntry {
                            core: Arc::clone(&entry.core),
                            flat_dict_views: FlatDictVarBinViews::default(),
                        });
                        build_varbin_array_from_retained(
                            RetainedFlatDict::Cached(leaf_owner),
                            dtype,
                        )
                    })
                    .clone();
            }
        }
        RetainedFlatDict::CachedNullable(ref entry) => {
            let flat = &entry.value().flat;
            let dtype_matches = matches!(
                (&dtype, flat.is_binary),
                (DType::Binary(_), true) | (DType::Utf8(_), false)
            );
            if dtype_matches {
                let effective_dtype = if entry.value().has_nulls() {
                    dtype.as_nullable()
                } else {
                    dtype
                };
                let slot = match effective_dtype.nullability() {
                    Nullability::NonNullable => &entry.flat_dict_views.non_nullable,
                    Nullability::Nullable => &entry.flat_dict_views.nullable,
                };
                return slot
                    .get_or_init(|| {
                        let leaf_owner = Arc::new(ChargedEntry {
                            core: Arc::clone(&entry.core),
                            flat_dict_views: FlatDictVarBinViews::default(),
                        });
                        build_varbin_array_from_retained(
                            RetainedFlatDict::CachedNullable(leaf_owner),
                            effective_dtype,
                        )
                    })
                    .clone();
            }
        }
        RetainedFlatDict::Uncached(_) | RetainedFlatDict::UncachedNullable(_) => {}
    }
    build_varbin_array_from_retained(retained, dtype)
}

/// Returns `true` when `validity` matches `retained`'s validity bitmask
/// (rejecting externally re-masked arrays).
fn validity_matches_retained_flat_dict(validity: &Validity, retained: &RetainedFlatDict) -> bool {
    match retained.validity() {
        None => matches!(validity, Validity::NonNullable | Validity::AllValid),
        Some(flat_bits) => match validity {
            Validity::AllInvalid => flat_bits.true_count() == 0,
            Validity::Array(arr) => {
                let Some(bool_arr) = arr.as_opt::<vortex::array::arrays::Bool>() else {
                    return false;
                };
                let arr_bits = bool_arr.to_bit_buffer();
                arr_bits.inner().as_ptr() == flat_bits.inner().as_ptr()
                    && arr_bits.offset() == flat_bits.offset()
                    && arr_bits.len() == flat_bits.len()
            }
            Validity::NonNullable | Validity::AllValid => false,
        },
    }
}

/// Extracts the [`RetainedFlatDict`] owner from `array` in O(1) when `array`
/// is an unsliced `VarBin` or `VarBinView` backed by [`FlatDictBytesOwner`]
/// with `array.len() == flat.len()` and matching validity (supporting both
/// all-valid and nullable cached dictionaries).
#[must_use]
pub fn extract_retained_flat_dict_any(array: &VortexArrayRef) -> Option<RetainedFlatDict> {
    if let Some(vb) = array.as_opt::<vortex::array::arrays::VarBin>() {
        let host = vb.bytes();
        let owner = host.external_owner::<FlatDictBytesOwner>()?;
        let validity = vb.validity().ok()?;
        if !validity_matches_retained_flat_dict(&validity, &owner.0) {
            return None;
        }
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
        let validity = vbv.validity().ok()?;
        for handle in vbv.data_buffers().iter() {
            if let Some(host) = handle.as_host_opt()
                && let Some(owner) = host.external_owner::<FlatDictBytesOwner>()
            {
                if !validity_matches_retained_flat_dict(&validity, &owner.0) {
                    continue;
                }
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

/// Extracts the [`RetainedFlatDict`] owner from `array` in O(1) when `array`
/// is an unsliced, all-valid `VarBin` or `VarBinView` backed by
/// [`FlatDictBytesOwner`] with `array.len() == flat.len()`.
#[must_use]
pub fn extract_retained_flat_dict(array: &VortexArrayRef) -> Option<RetainedFlatDict> {
    let retained = extract_retained_flat_dict_any(array)?;
    (!retained.has_nulls()).then_some(retained)
}

impl RetainedBytes for FlatDict {
    fn retained_bytes(&self) -> usize {
        Self::retained_bytes(self)
    }
}

impl RetainedBytes for NullableFlatDict {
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

/// Lazily validated zero-copy `VarBinArray` views cached on a [`ChargedEntry`].
#[derive(Debug, Default)]
struct FlatDictVarBinViews {
    /// Pre-validated non-nullable `VarBinArray` (`Utf8` or `Binary`).
    non_nullable: OnceLock<VortexArrayRef>,
    /// Pre-validated nullable `VarBinArray` (`Utf8?` or `Binary?`).
    nullable: OnceLock<VortexArrayRef>,
}

/// Computes the exact retained byte footprint of a `Vec<[u64; 2]>` holding
/// `len` keyed 128-bit fingerprints (`len * 16 + size_of::<Vec<[u64; 2]>>()`).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on arithmetic overflow.
fn fp128_table_bytes(len: usize) -> DataFusionResult<usize> {
    len.checked_mul(size_of::<[u64; 2]>())
        .and_then(|b| b.checked_add(size_of::<Vec<[u64; 2]>>()))
        .ok_or_else(|| {
            DataFusionError::Execution("dictionary fp128 buffer size overflow".to_owned())
        })
}

/// Allocates and populates one exact-capacity `Vec<[u64; 2]>` of keyed
/// 128-bit fingerprints over `flat` (zero 2× conversion copy peak), checking
/// `cancellation` periodically.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `try_reserve_exact` fails
/// or [`DataFusionError::Execution`] if `cancellation` fires mid-build.
fn build_flat_dict_fp128_vec(
    flat: &FlatDict,
    cancellation: Option<&CancellationToken>,
) -> DataFusionResult<Vec<[u64; 2]>> {
    let len = flat.len();
    let mut buf: Vec<[u64; 2]> = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| {
        DataFusionError::ResourcesExhausted("failed to allocate dictionary fp128 buffer".to_owned())
    })?;
    #[cfg(test)]
    FLAT_DICT_FP128_BUILD_COUNT.fetch_add(1, Ordering::Relaxed);
    for idx in 0..len {
        if idx.trailing_zeros() >= 12 && cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution(
                "dictionary fp128 computation cancelled".to_owned(),
            ));
        }
        let code = u32::try_from(idx).expect("FlatDict entry index fits in u32");
        let bytes = flat.get_bytes(code).unwrap_or(&[]);
        buf.push(crate::oracle::vortex_scan::fp128_bytes(bytes));
    }
    Ok(buf)
}

/// Reserves `fp128_table_bytes(flat.len())` on the query `pool` and builds an
/// uncached [`FlatDictFp128Table`] whose [`MemoryReservation`] is owned inside
/// the returned `Arc`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving or allocating
/// exceeds `pool`, or [`DataFusionError::Execution`] on overflow or cancellation.
fn build_uncached_flat_dict_fp128(
    flat: &FlatDict,
    pool: &Arc<dyn MemoryPool>,
    cancellation: Option<&CancellationToken>,
) -> DataFusionResult<Arc<FlatDictFp128Table>> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution(
            "dictionary fp128 computation cancelled".to_owned(),
        ));
    }
    let fp_bytes = fp128_table_bytes(flat.len())?;
    let fp_res = MemoryConsumer::new("VortexAggregateExec[dict_entry_fp128]").register(pool);
    fp_res.try_grow(fp_bytes)?;
    let fps = build_flat_dict_fp128_vec(flat, cancellation)?;
    Ok(Arc::new(FlatDictFp128Table::from_query_pool(
        fps, fp_bytes, fp_res,
    )))
}

/// Shared handle allowing lazily-built secondary tables (such as `Fp128`) on a
/// cached [`ChargedEntry`] to charge [`ImmutableFileCache`]'s unified byte
/// ceiling, trigger CLOCK eviction when needed, and reserve from
/// [`OracleMetadataResources`] without creating any `Arc` reference cycle.
struct SecondaryCacheOwner {
    /// Unified CLOCK cache state shared with [`ImmutableFileCache`].
    state: Arc<RwLock<UnifiedCacheState>>,
    /// Single shared byte budget across all entry classes.
    budget_bytes: usize,
    /// Shared Oracle memory pool issuer (strictly fallible `try_reserve_metadata`).
    resources: Option<OracleMetadataResources>,
    /// Per-class telemetry counters shared with [`ImmutableFileCache`].
    stats: Arc<[CacheStats; CACHE_KIND_COUNT]>,
    /// Optional test-only per-class capacity overrides shared with [`ImmutableFileCache`].
    #[cfg(test)]
    kind_cap_override_bytes: Arc<[std::sync::atomic::AtomicUsize; CACHE_KIND_COUNT]>,
}

impl std::fmt::Debug for SecondaryCacheOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecondaryCacheOwner")
            .field("budget_bytes", &self.budget_bytes)
            .finish_non_exhaustive()
    }
}

/// RAII rollback guard for secondary bytes added to a resident cache entry
/// before the secondary table finishes constructing.
struct SecondaryBytesGuard<'a> {
    /// Owning cache accounting handle.
    owner: &'a SecondaryCacheOwner,
    /// Resident entry key whose `retained_bytes` was incremented.
    key: UnifiedCacheKey,
    /// Unique monotonic identity of the resident entry that was charged.
    entry_id: u64,
    /// Bytes added to `resident_bytes` / `kind_resident_bytes` / `entry.retained_bytes`.
    added_bytes: usize,
    /// Whether the secondary table build succeeded and committed.
    committed: bool,
}

impl SecondaryBytesGuard<'_> {
    /// Marks the secondary byte addition permanently attached to the entry.
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for SecondaryBytesGuard<'_> {
    fn drop(&mut self) {
        if !self.committed && self.added_bytes > 0 {
            let mut state = self
                .owner
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(&self.key)
                && entry.entry_id == self.entry_id
            {
                let rollback = self.added_bytes.min(entry.retained_bytes);
                entry.retained_bytes = entry.retained_bytes.saturating_sub(rollback);
                state.resident_bytes = state.resident_bytes.saturating_sub(rollback);
                let kind_idx = self.key.kind().index();
                state.kind_resident_bytes[kind_idx] =
                    state.kind_resident_bytes[kind_idx].saturating_sub(rollback);
            }
        }
    }
}

impl SecondaryCacheOwner {
    /// Evicts cold entries other than `skip_key` via the CLOCK hand until at
    /// least `target_bytes` are reclaimed, dropping evicted values outside the
    /// write lock.
    fn evict_bytes_except(&self, skip_key: UnifiedCacheKey, target_bytes: usize) -> usize {
        if target_bytes == 0 {
            return 0;
        }
        let mut evicted_batch = Vec::new();
        let mut freed = 0_usize;
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while freed < target_bytes {
                let Some((kind, bytes, value)) = state.pop_coldest_except(skip_key) else {
                    break;
                };
                self.stats[kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                freed = freed.saturating_add(bytes);
                evicted_batch.push(value);
            }
        }
        drop(evicted_batch);
        freed
    }

    /// Admits `secondary_bytes` for a secondary table attached to `key`:
    /// enforces the unified `budget_bytes` (and any test per-kind override)
    /// with CLOCK eviction, increments resident weight when `key` is still
    /// resident, and acquires a [`MetadataReservation`] (retrying with CLOCK
    /// eviction on pool pressure).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the cache ceiling or
    /// metadata pool cannot cover `secondary_bytes`, leaving cache weight and
    /// pool reservations unchanged.
    fn admit_secondary_bytes(
        &self,
        key: UnifiedCacheKey,
        entry_id: u64,
        secondary_bytes: usize,
    ) -> DataFusionResult<(Option<MetadataReservation>, SecondaryBytesGuard<'_>)> {
        let kind = key.kind();
        let kind_idx = kind.index();
        #[cfg(test)]
        let kind_override = {
            let cap = self.kind_cap_override_bytes[kind_idx].load(Ordering::Acquire);
            (cap != usize::MAX).then_some(cap)
        };
        #[cfg(test)]
        let exceeds_kind = kind_override.is_some_and(|cap| cap == 0 || secondary_bytes > cap);
        #[cfg(not(test))]
        let exceeds_kind = false;

        if self.budget_bytes == 0 || secondary_bytes > self.budget_bytes || exceeds_kind {
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            return Err(DataFusionError::ResourcesExhausted(format!(
                "dictionary fp128 cache ceiling refused ({secondary_bytes} bytes > {} budget)",
                self.budget_bytes
            )));
        }

        let mut evicted_batch = Vec::new();
        let added_bytes = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let is_resident = state
                .entries
                .get(&key)
                .is_some_and(|entry| entry.entry_id == entry_id);
            if is_resident {
                #[cfg(test)]
                if let Some(cap) = kind_override {
                    while state.kind_resident_bytes[kind_idx]
                        .saturating_add(state.kind_in_flight_bytes[kind_idx])
                        .saturating_add(secondary_bytes)
                        > cap
                    {
                        let Some((ev_kind, _, evicted)) =
                            state.pop_coldest_of_kind_except(kind, key)
                        else {
                            break;
                        };
                        self.stats[ev_kind.index()]
                            .evictions
                            .fetch_add(1, Ordering::Relaxed);
                        evicted_batch.push(evicted);
                    }
                }
                while state
                    .resident_bytes
                    .saturating_add(state.in_flight_bytes)
                    .saturating_add(secondary_bytes)
                    > self.budget_bytes
                {
                    let Some((ev_kind, _, evicted)) = state.pop_coldest_except(key) else {
                        break;
                    };
                    self.stats[ev_kind.index()]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(evicted);
                }

                let fits_total = state
                    .resident_bytes
                    .saturating_add(state.in_flight_bytes)
                    .saturating_add(secondary_bytes)
                    <= self.budget_bytes;
                #[cfg(test)]
                let fits_kind = kind_override.is_none_or(|cap| {
                    state.kind_resident_bytes[kind_idx]
                        .saturating_add(state.kind_in_flight_bytes[kind_idx])
                        .saturating_add(secondary_bytes)
                        <= cap
                });
                #[cfg(not(test))]
                let fits_kind = true;

                if !fits_total || !fits_kind {
                    drop(state);
                    drop(evicted_batch);
                    self.stats[kind_idx]
                        .refusals
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(DataFusionError::ResourcesExhausted(format!(
                        "dictionary fp128 cache ceiling refused ({secondary_bytes} bytes)"
                    )));
                }
                if let Some(entry) = state.entries.get_mut(&key)
                    && entry.entry_id == entry_id
                {
                    entry.retained_bytes = entry.retained_bytes.saturating_add(secondary_bytes);
                    state.resident_bytes = state.resident_bytes.saturating_add(secondary_bytes);
                    state.kind_resident_bytes[kind_idx] =
                        state.kind_resident_bytes[kind_idx].saturating_add(secondary_bytes);
                    secondary_bytes
                } else {
                    0
                }
            } else {
                0
            }
        };
        drop(evicted_batch);

        let guard = SecondaryBytesGuard {
            owner: self,
            key,
            entry_id,
            added_bytes,
            committed: false,
        };

        let reservation = if let Some(res) = &self.resources {
            if let Ok(r) = res.try_reserve_metadata(secondary_bytes) {
                Some(r)
            } else {
                let mut acquired = None;
                for _ in 0..MAX_POOL_EVICTION_ROUNDS {
                    let freed = self.evict_bytes_except(key, secondary_bytes);
                    if freed == 0 {
                        break;
                    }
                    if let Ok(r) = res.try_reserve_metadata(secondary_bytes) {
                        acquired = Some(r);
                        break;
                    }
                }
                if let Some(r) = acquired {
                    Some(r)
                } else {
                    self.stats[kind_idx]
                        .refusals
                        .fetch_add(1, Ordering::Relaxed);
                    drop(guard);
                    return Err(DataFusionError::ResourcesExhausted(format!(
                        "dictionary fp128 metadata reservation refused ({secondary_bytes} bytes)"
                    )));
                }
            }
        } else {
            None
        };

        Ok((reservation, guard))
    }
}

/// Mutable single-flight coordination state inside [`LazyFp128Slot`].
#[derive(Default)]
struct Fp128SlotState {
    /// Populated cached `Fp128` table (which owns its own reservation inside
    /// the `Arc`).
    cached: Option<Arc<FlatDictFp128Table>>,
    /// Active single-flight leader gate while the table is being built.
    in_flight: Option<Arc<SingleFlightGate>>,
}

/// Drop guard clearing [`Fp128SlotState::in_flight`] and waking all waiting
/// followers even if the leader errors, cancels, or panics.
struct Fp128SlotFlightGuard<'a> {
    /// Owning slot mutex.
    state: &'a std::sync::Mutex<Fp128SlotState>,
    /// Completion gate signalled on drop.
    gate: Arc<SingleFlightGate>,
}

impl Drop for Fp128SlotFlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight = None;
        }
        self.gate.resolve(());
    }
}

/// Lazily initialized, single-flight, memory-governed `Fp128` table slot owned
/// by a [`ChargedEntryCore`].
///
/// Warm hits read [`Self::ready`] lock-free with a single `Arc::clone`; cold
/// misses coalesce concurrent workers onto one leader without holding any lock
/// across CPU hashing, admit exact bytes against [`ImmutableFileCache`]'s
/// unified ceiling + CLOCK eviction and [`OracleMetadataResources`] before
/// allocating, and couple the [`MetadataReservation`] directly inside the
/// returned `Arc<FlatDictFp128Table>` so no caller can ever outlive its
/// reservation.
#[derive(Default)]
struct LazyFp128Slot {
    /// Lock-free warm-hit cache once populated.
    ready: OnceLock<Arc<FlatDictFp128Table>>,
    /// Single-flight leader state.
    state: std::sync::Mutex<Fp128SlotState>,
}

impl std::fmt::Debug for LazyFp128Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyFp128Slot")
            .field("initialized", &self.ready.get().is_some())
            .field("cached_bytes", &self.cached_bytes())
            .finish_non_exhaustive()
    }
}

impl LazyFp128Slot {
    /// Returns the cached [`FlatDictFp128Table`] for `flat`, building and
    /// charging it once under single-flight coordination on first access.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot
    /// mutex is poisoned.
    fn get_or_init(
        &self,
        flat: &FlatDict,
        cache_owner: Option<&Weak<SecondaryCacheOwner>>,
        cache_key: Option<UnifiedCacheKey>,
        entry_id: u64,
        resources: Option<&OracleMetadataResources>,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        if let Some(fps) = self.ready.get() {
            return Ok(Arc::clone(fps));
        }
        loop {
            /// Single-flight coordination role for lazy `Fp128` table
            /// construction on one cache entry.
            enum FlightRole {
                /// Table is already initialized and ready for immediate reuse.
                Hit(Arc<FlatDictFp128Table>),
                /// Another thread is building the table; wait on its gate.
                Wait(Arc<SingleFlightGate>),
                /// This thread leads the build and resolves the gate on drop.
                Lead(Arc<SingleFlightGate>),
            }
            let role = {
                let mut guard = self.state.lock().map_err(|_| {
                    DataFusionError::Execution("FlatDict Fp128 slot lock poisoned".to_owned())
                })?;
                if let Some(existing) = &guard.cached {
                    FlightRole::Hit(Arc::clone(existing))
                } else if let Some(existing_gate) = &guard.in_flight {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if cancellation.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        ));
                    }
                    let gate = Arc::new(SingleFlightGate::new());
                    guard.in_flight = Some(Arc::clone(&gate));
                    FlightRole::Lead(gate)
                }
            };
            match role {
                FlightRole::Hit(fps) => return Ok(fps),
                FlightRole::Wait(gate) => {
                    gate.wait(cancellation).map_err(|_| {
                        DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        )
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = Fp128SlotFlightGuard {
                        state: &self.state,
                        gate,
                    };
                    let fp_bytes = fp128_table_bytes(flat.len())?;
                    let upgraded_owner = cache_owner.and_then(Weak::upgrade);
                    let (reservation, secondary_guard) = if let (Some(owner), Some(key)) =
                        (upgraded_owner.as_ref(), cache_key)
                    {
                        let (res, guard) = owner.admit_secondary_bytes(key, entry_id, fp_bytes)?;
                        (res, Some(guard))
                    } else {
                        let res = match resources {
                                Some(r) => Some(r.try_reserve_metadata(fp_bytes).map_err(
                                    |err| {
                                        DataFusionError::ResourcesExhausted(format!(
                                            "dictionary fp128 metadata reservation refused ({fp_bytes} bytes): {err}"
                                        ))
                                    },
                                )?),
                                None => None,
                            };
                        (res, None)
                    };
                    let fps_vec = build_flat_dict_fp128_vec(flat, cancellation)?;
                    let table = Arc::new(FlatDictFp128Table {
                        fps: fps_vec,
                        charged_bytes: fp_bytes,
                        _reservation: match reservation {
                            Some(res) => Fp128TableReservation::Metadata { _reservation: res },
                            None => Fp128TableReservation::None,
                        },
                    });
                    let mut guard = self.state.lock().map_err(|_| {
                        DataFusionError::Execution("FlatDict Fp128 slot lock poisoned".to_owned())
                    })?;
                    if let Some(existing) = &guard.cached {
                        return Ok(Arc::clone(existing));
                    }
                    let _ = self.ready.set(Arc::clone(&table));
                    guard.cached = Some(Arc::clone(&table));
                    if let Some(sec_guard) = secondary_guard {
                        sec_guard.commit();
                    }
                    return Ok(table);
                }
            }
        }
    }

    /// Returns the heap bytes currently retained by the initialized `Fp128`
    /// table (`0` before first access).
    #[inline]
    #[must_use]
    fn cached_bytes(&self) -> usize {
        self.ready.get().map_or(0, |table| table.charged_bytes())
    }
}

/// Immutable payload and borrower-held [`MetadataReservation`] shared between
/// a [`ChargedEntry`] and any zero-copy cached views derived from it.
#[derive(Debug)]
struct ChargedEntryCore<V> {
    /// Immutable cached value.
    value: V,
    /// Exact bytes charged to the cache budget and memory reservation.
    retained_bytes: usize,
    /// Pool reservation released only when the final `Arc` drops.
    reservation: Option<MetadataReservation>,
    /// Shared Oracle metadata-memory issuer fallback when `cache_owner` is dropped.
    resources: Option<OracleMetadataResources>,
    /// Weak reference back to the owning [`ImmutableFileCache`] accounting
    /// handle so lazily-built secondary tables charge the cache ceiling and
    /// trigger CLOCK eviction without forming a reference cycle.
    cache_owner: Option<Weak<SecondaryCacheOwner>>,
    /// Cache key of this entry in the owning [`ImmutableFileCache`].
    cache_key: Option<UnifiedCacheKey>,
    /// Unique monotonic identity of this cache entry instance.
    entry_id: u64,
    /// Lazily computed per-entry 64-bit hashes for [`FlatDict`] entries,
    /// shared across all borrowers and zero-copy leaf views.
    entry_hashes: OnceLock<Box<[u64]>>,
    /// Lazily computed, single-flight, memory-governed per-entry keyed 128-bit
    /// fingerprint table for [`FlatDict`] and [`NullableFlatDict`] entries,
    /// shared across queries until this entry is evicted or cleared.
    entry_fp128: LazyFp128Slot,
}

/// Cached payload coupled with its borrower-held [`MetadataReservation`].
///
/// Evicting an entry from the cache drops only the cache's `Arc`; the
/// underlying [`MetadataReservation`] remains charged to the Oracle memory
/// root until every active borrower (including any zero-copy `VarBinArray` or
/// Arrow buffer view) drops its handle.
#[derive(Debug)]
pub struct ChargedEntry<V> {
    /// Shared immutable value and pool reservation.
    core: Arc<ChargedEntryCore<V>>,
    /// Lazily populated zero-copy validated `VarBinArray` views for
    /// [`FlatDict`] entries.
    ///
    /// Views hold a leaf `Arc<ChargedEntry<V>>` with an empty `flat_dict_views`
    /// pointing to `core`, forming a strict DAG with zero reference cycles.
    flat_dict_views: FlatDictVarBinViews,
}

impl<V> ChargedEntry<V> {
    /// Creates a new [`ChargedEntry`] owning `value`, its optional
    /// [`MetadataReservation`], its optional [`OracleMetadataResources`]
    /// issuer, and a weak handle to its owning cache for secondary table
    /// accounting.
    fn new(
        value: V,
        retained_bytes: usize,
        reservation: Option<MetadataReservation>,
        resources: Option<OracleMetadataResources>,
        cache_owner: Option<Weak<SecondaryCacheOwner>>,
        cache_key: Option<UnifiedCacheKey>,
    ) -> Self {
        Self {
            core: Arc::new(ChargedEntryCore {
                value,
                retained_bytes,
                reservation,
                resources,
                cache_owner,
                cache_key,
                entry_id: NEXT_CACHE_ENTRY_ID.fetch_add(1, Ordering::Relaxed),
                entry_hashes: OnceLock::new(),
                entry_fp128: LazyFp128Slot::default(),
            }),
            flat_dict_views: FlatDictVarBinViews::default(),
        }
    }

    /// Returns a shared reference to the cached payload.
    #[must_use]
    pub fn value(&self) -> &V {
        &self.core.value
    }

    /// Returns the retained byte charge owned by this entry.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.core.retained_bytes
    }

    /// Returns the unique monotonic identity of this cache entry instance.
    #[must_use]
    fn entry_id(&self) -> u64 {
        self.core.entry_id
    }

    /// Returns whether this entry holds an active pool reservation.
    #[must_use]
    pub fn is_reserved(&self) -> bool {
        self.core.reservation.is_some()
    }
}

impl ChargedEntry<FlatDict> {
    /// Returns the lazily computed per-entry 64-bit hashes for this cached
    /// [`FlatDict`], initializing them once per cache entry using
    /// [`FlatDict::compute_entry_hashes`].
    #[inline]
    #[must_use]
    pub fn entry_hashes(&self) -> &[u64] {
        self.core
            .entry_hashes
            .get_or_init(|| self.core.value.compute_entry_hashes())
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_hashes`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_hashes_bytes(&self) -> usize {
        self.core
            .entry_hashes
            .get()
            .map_or(0, |h| h.len().saturating_mul(size_of::<u64>()))
    }

    /// Returns the lazily cached, single-flight, memory-governed per-entry
    /// keyed 128-bit fingerprint table (`Arc<FlatDictFp128Table>`) for this
    /// [`FlatDict`], charging [`ImmutableFileCache`] (unified ceiling + CLOCK
    /// eviction) and [`OracleMetadataResources`] once on first access and
    /// reusing the table across queries until eviction or clear.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot lock
    /// is poisoned.
    #[inline]
    pub fn entry_fp128(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        self.core.entry_fp128.get_or_init(
            &self.core.value,
            self.core.cache_owner.as_ref(),
            self.core.cache_key,
            self.core.entry_id,
            self.core.resources.as_ref(),
            cancellation,
        )
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_fp128`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_fp128_bytes(&self) -> usize {
        self.core.entry_fp128.cached_bytes()
    }
}

impl ChargedEntry<NullableFlatDict> {
    /// Returns the lazily computed per-entry 64-bit hashes for this cached
    /// [`NullableFlatDict`], initializing them once per cache entry using
    /// [`NullableFlatDict::compute_entry_hashes`] (storing `STR_NULL_HASH` for
    /// NULL entries without dereferencing payload bytes).
    #[inline]
    #[must_use]
    pub fn entry_hashes(&self) -> &[u64] {
        self.core
            .entry_hashes
            .get_or_init(|| self.core.value.compute_entry_hashes())
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_hashes`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_hashes_bytes(&self) -> usize {
        self.core
            .entry_hashes
            .get()
            .map_or(0, |h| h.len().saturating_mul(size_of::<u64>()))
    }

    /// Returns the lazily cached, single-flight, memory-governed per-entry
    /// keyed 128-bit fingerprint table (`Arc<FlatDictFp128Table>`) for this
    /// [`NullableFlatDict`], charging [`ImmutableFileCache`] (unified ceiling
    /// and CLOCK eviction) and [`OracleMetadataResources`] once on first access
    /// and reusing the table across queries until eviction or clear.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot lock
    /// is poisoned.
    #[inline]
    pub fn entry_fp128(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        self.core.entry_fp128.get_or_init(
            &self.core.value.flat,
            self.core.cache_owner.as_ref(),
            self.core.cache_key,
            self.core.entry_id,
            self.core.resources.as_ref(),
            cancellation,
        )
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_fp128`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_fp128_bytes(&self) -> usize {
        self.core.entry_fp128.cached_bytes()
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
/// [`Self::Refused`] **before** invoking `build` when cache admission is
/// denied.
///
/// Consumers with an execution `MemoryPool` (such as Layer-1 segment unwrap
/// and front-coded dictionary expansion) reserve execution memory on
/// [`Self::Refused`] prior to running any codec or expansion allocation.
#[derive(Debug)]
pub enum CacheAdmissionOutcome<V> {
    /// Served from cache (hit or newly admitted under pool reservation).
    Cached(Arc<ChargedEntry<V>>),
    /// Built after pre-allocation admission, then refused during post-build
    /// size reconciliation; caller must account `V` against its execution pool.
    Uncached(V),
    /// Unified cache budget or shared metadata pool refused pre-allocation
    /// admission **before** `build` ran; caller must obtain execution admission
    /// before running any allocation.
    Refused,
}

/// Counters tracking cache hits, misses, coalesced single-flight waits,
/// evictions, and pool refusals.
#[derive(Debug, Default)]
pub struct CacheStats {
    /// Direct cache hits.
    hits: AtomicU64,
    /// Leader misses that executed the builder.
    misses: AtomicU64,
    /// Concurrent misses coalesced onto an in-flight leader.
    coalesced: AtomicU64,
    /// Entries evicted by CLOCK pressure or explicit `evict_bytes`.
    evictions: AtomicU64,
    /// Admissions refused by budget or `MemoryPool::try_grow` (fell back uncached).
    refusals: AtomicU64,
}

/// Point-in-time snapshot of [`CacheStats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStatsSnapshot {
    /// Direct cache hits.
    pub hits: u64,
    /// Leader misses that executed the builder.
    pub misses: u64,
    /// Concurrent misses coalesced onto an in-flight leader.
    pub coalesced: u64,
    /// Entries evicted by CLOCK pressure or explicit `evict_bytes`.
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
/// direct-decode byte, staging, fingerprint-only, and prefix-scan activity on
/// [`ImmutableFileCache`].
#[derive(Debug, Default)]
struct DictHotPathStats {
    /// Total [`FlatDict`] constructions executed (front-coded or `VarBinView`).
    flat_dict_builds: AtomicU64,
    /// Total cold dictionary builds executed on cache misses.
    cold_dictionary_builds: AtomicU64,
    /// Total unexpected warm dictionary rebuilds for already-resident identities.
    warm_dictionary_builds: AtomicU64,
    /// Cumulative expanded payload bytes written directly by single-pass
    /// front-coded decoding into final [`FlatDict::bytes`] buffers.
    direct_decode_payload_bytes: AtomicU64,
    /// Cumulative offset bytes (`(entries + 1) * size_of::<u32>()`) written
    /// directly by front-coded decoding into final [`FlatDict::offsets`] buffers.
    direct_decode_offset_bytes: AtomicU64,
    /// Total canonical `VarBinViewArray` staging copies materialized for
    /// compressed front-coded leaves.
    staged_varbinview_copies: AtomicU64,
    /// Total compact [`DictFingerprintTable`] builds performed directly from
    /// front-coded bytes without expanding full string payloads.
    fingerprint_only_builds: AtomicU64,
    /// Total fallbacks to legacy `VarBinView` decoding.
    legacy_dict_fallbacks: AtomicU64,
    /// Total front-coded dictionary prefix scans performed for payload estimation.
    prefix_scans: AtomicU64,
    /// Distinct [`FlatDictKey`] identities previously built in this cache
    /// (test-only so production retains zero unbounded telemetry state).
    #[cfg(test)]
    seen_dict_keys: std::sync::Mutex<std::collections::HashSet<FlatDictKey>>,
}

/// Point-in-time snapshot of hot-path dictionary telemetry on
/// [`ImmutableFileCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DictHotPathStatsSnapshot {
    /// Total [`FlatDict`] constructions executed (front-coded or `VarBinView`).
    pub flat_dict_builds: u64,
    /// Total cold dictionary builds executed on cache misses.
    pub cold_dictionary_builds: u64,
    /// Total unexpected warm dictionary rebuilds for already-resident identities.
    pub warm_dictionary_builds: u64,
    /// Cumulative expanded payload bytes written directly by front-coded
    /// decoding into final [`FlatDict::bytes`] buffers.
    pub direct_decode_payload_bytes: u64,
    /// Cumulative offset bytes (`(entries + 1) * size_of::<u32>()`) written
    /// directly by front-coded decoding into final [`FlatDict::offsets`] buffers.
    pub direct_decode_offset_bytes: u64,
    /// Total canonical `VarBinViewArray` staging copies materialized for
    /// compressed front-coded leaves.
    pub staged_varbinview_copies: u64,
    /// Total compact [`DictFingerprintTable`] builds performed directly from
    /// front-coded bytes without expanding full string payloads.
    pub fingerprint_only_builds: u64,
    /// Total [`FlatDict`] cache hits served from the unified cache.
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

/// Discriminant identifying which logical entry class a [`UnifiedCacheKey`]
/// or [`UnifiedCacheValue`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
enum CacheKind {
    /// Layer-1 post-Zstd-unwrap logically-encoded Vortex segment.
    UnwrappedSegment = 0,
    /// Decoded per-file footer and `8,192`-row granule statistics index.
    PreparedIndex = 1,
    /// Contiguous decoded string/binary dictionary slice.
    FlatDict = 2,
    /// Infallible dictionary predicate bitset or code transform table.
    DictFilter = 3,
    /// Per-file granule predicate match mask.
    Condition = 4,
}

impl CacheKind {
    /// Returns the `[0..5)` stats/accounting array index for this entry class.
    const fn index(self) -> usize {
        self as usize
    }
}

/// Unified tenant-scoped key across all five immutable-file entry classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UnifiedCacheKey {
    /// Layer-1 unwrapped segment key.
    UnwrappedSegment(UnwrappedSegmentKey),
    /// Prepared file/granule stats index key.
    PreparedIndex(PreparedIndexKey),
    /// Contiguous flat dictionary key.
    FlatDict(FlatDictKey),
    /// Dictionary filter/transform key.
    DictFilter(DictFilterKey),
    /// Per-file granule condition key.
    Condition(ConditionKey),
}

impl UnifiedCacheKey {
    /// Returns the [`CacheKind`] of this key.
    const fn kind(self) -> CacheKind {
        match self {
            Self::UnwrappedSegment(_) => CacheKind::UnwrappedSegment,
            Self::PreparedIndex(_) => CacheKind::PreparedIndex,
            Self::FlatDict(_) => CacheKind::FlatDict,
            Self::DictFilter(_) => CacheKind::DictFilter,
            Self::Condition(_) => CacheKind::Condition,
        }
    }
}

/// Unified type-safe resident value stored inside [`ImmutableFileCache`].
#[derive(Debug, Clone)]
enum UnifiedCacheValue {
    /// Layer-1 unwrapped segment entry.
    UnwrappedSegment(Arc<ChargedEntry<UnwrappedSegment>>),
    /// Prepared file/granule stats index entry.
    PreparedIndex(Arc<ChargedEntry<PreparedFileIndex>>),
    /// Contiguous all-valid flat dictionary entry.
    FlatDict(Arc<ChargedEntry<FlatDict>>),
    /// Contiguous nullable flat dictionary entry with validity bitmask.
    NullableFlatDict(Arc<ChargedEntry<NullableFlatDict>>),
    /// Dictionary filter/transform entry.
    DictFilter(Arc<ChargedEntry<DictEvalEntry>>),
    /// Per-file granule condition entry.
    Condition(Arc<ChargedEntry<ConditionEntry>>),
}

/// Internal trait mapping each strongly-typed cached value to its
/// [`UnifiedCacheKey`] and [`UnifiedCacheValue`] variants.
trait CacheEntryValue: RetainedBytes + Sized {
    /// Strongly-typed key for this value class.
    type Key: Copy + Eq + Hash;
    /// Logical entry class discriminant.
    const KIND: CacheKind;

    /// Wraps a typed key into [`UnifiedCacheKey`].
    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey;

    /// Wraps a charged entry into [`UnifiedCacheValue`].
    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue;

    /// Extracts a typed charged entry from [`UnifiedCacheValue`].
    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>>;
}

impl CacheEntryValue for UnwrappedSegment {
    type Key = UnwrappedSegmentKey;
    const KIND: CacheKind = CacheKind::UnwrappedSegment;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::UnwrappedSegment(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::UnwrappedSegment(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::UnwrappedSegment(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for PreparedFileIndex {
    type Key = PreparedIndexKey;
    const KIND: CacheKind = CacheKind::PreparedIndex;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::PreparedIndex(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::PreparedIndex(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::PreparedIndex(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for FlatDict {
    type Key = FlatDictKey;
    const KIND: CacheKind = CacheKind::FlatDict;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::FlatDict(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::FlatDict(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::FlatDict(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for NullableFlatDict {
    type Key = FlatDictKey;
    const KIND: CacheKind = CacheKind::FlatDict;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::FlatDict(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::NullableFlatDict(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::NullableFlatDict(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for DictEvalEntry {
    type Key = DictFilterKey;
    const KIND: CacheKind = CacheKind::DictFilter;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::DictFilter(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::DictFilter(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::DictFilter(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for ConditionEntry {
    type Key = ConditionKey;
    const KIND: CacheKind = CacheKind::Condition;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::Condition(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::Condition(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::Condition(entry) => Some(entry),
            _ => None,
        }
    }
}

/// Shared synchronization slot for single-flight coalescing of one key.
///
/// Resolves to `Some(entry)` when the leader admits an entry into the cache, or
/// `None` when the leader aborts, fails, or falls back uncached.
type InFlightSlot = SingleFlightGate<Option<UnifiedCacheValue>>;

/// RAII drop guard ensuring an in-flight key and its reserved `in_flight_bytes`
/// are always removed from the unified cache and waiters are always woken, even
/// if the leader returns `Err`, is cancelled, or panics.
struct InFlightGuard<'a> {
    /// Unified cache state lock.
    state: &'a RwLock<UnifiedCacheState>,
    /// Key owned by this single-flight leader.
    key: UnifiedCacheKey,
    /// Shared synchronization slot for followers.
    slot: Arc<InFlightSlot>,
    /// Pre-build byte reservation currently counted in `in_flight_bytes`.
    reserved_in_flight_bytes: usize,
    /// Whether `settle_cached` has already resolved this leader.
    settled: bool,
}

impl InFlightGuard<'_> {
    /// Releases any `reserved_in_flight_bytes` back to the cache immediately.
    fn release_in_flight_bytes(&mut self) {
        if self.reserved_in_flight_bytes > 0 {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let kind_idx = self.key.kind().index();
            state.in_flight_bytes = state
                .in_flight_bytes
                .saturating_sub(self.reserved_in_flight_bytes);
            state.kind_in_flight_bytes[kind_idx] =
                state.kind_in_flight_bytes[kind_idx].saturating_sub(self.reserved_in_flight_bytes);
            self.reserved_in_flight_bytes = 0;
        }
    }

    /// Marks the leader finished with a cached entry, clears `in_flight`, and
    /// releases any remaining `reserved_in_flight_bytes`.
    fn settle_cached(mut self, entry: UnifiedCacheValue) {
        self.settled = true;
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_flight.remove(&self.key);
            if self.reserved_in_flight_bytes > 0 {
                let kind_idx = self.key.kind().index();
                state.in_flight_bytes = state
                    .in_flight_bytes
                    .saturating_sub(self.reserved_in_flight_bytes);
                state.kind_in_flight_bytes[kind_idx] = state.kind_in_flight_bytes[kind_idx]
                    .saturating_sub(self.reserved_in_flight_bytes);
                self.reserved_in_flight_bytes = 0;
            }
        }
        self.slot.resolve(Some(entry));
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.in_flight.remove(&self.key);
                if self.reserved_in_flight_bytes > 0 {
                    let kind_idx = self.key.kind().index();
                    state.in_flight_bytes = state
                        .in_flight_bytes
                        .saturating_sub(self.reserved_in_flight_bytes);
                    state.kind_in_flight_bytes[kind_idx] = state.kind_in_flight_bytes[kind_idx]
                        .saturating_sub(self.reserved_in_flight_bytes);
                    self.reserved_in_flight_bytes = 0;
                }
            }
            self.slot.resolve(None);
        }
    }
}

/// One resident entry in the unified CLOCK cache.
struct UnifiedResidentEntry {
    /// Typed `Arc<ChargedEntry<T>>` payload.
    value: UnifiedCacheValue,
    /// Unique monotonic identity of the resident [`ChargedEntryCore`] instance.
    entry_id: u64,
    /// Exact retained byte charge accounted in `resident_bytes`.
    retained_bytes: usize,
    /// CLOCK second-chance reference bit set atomically on shared-read hits.
    referenced: AtomicBool,
    /// Current index in [`UnifiedCacheState::ring`] for O(1) swap-remove.
    ring_index: usize,
}

/// Mutable state of the unified single-budget CLOCK cache.
#[derive(Default)]
struct UnifiedCacheState {
    /// Resident entries across all five classes, keyed by tenant-scoped key.
    entries: HashMap<UnifiedCacheKey, UnifiedResidentEntry>,
    /// Compact CLOCK ring of resident keys (`ring.len() == entries.len()`).
    ring: Vec<UnifiedCacheKey>,
    /// Current CLOCK hand cursor into `ring`.
    clock_hand: usize,
    /// Total resident bytes across all entry classes.
    resident_bytes: usize,
    /// Total bytes reserved by active single-flight leaders across all classes.
    in_flight_bytes: usize,
    /// Per-kind resident bytes (`[segments, indexes, flat_dicts, filters, conditions]`).
    kind_resident_bytes: [usize; CACHE_KIND_COUNT],
    /// Per-kind in-flight bytes (`[segments, indexes, flat_dicts, filters, conditions]`).
    kind_in_flight_bytes: [usize; CACHE_KIND_COUNT],
    /// Active single-flight computations keyed by [`UnifiedCacheKey`].
    in_flight: HashMap<UnifiedCacheKey, Arc<InFlightSlot>>,
}

impl UnifiedCacheState {
    /// Removes the entry at `ring_idx` in O(1) using swap-remove and returns
    /// `(kind, retained_bytes, value)`.
    fn remove_at_ring_index(
        &mut self,
        ring_idx: usize,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        if ring_idx >= self.ring.len() {
            return None;
        }
        let removed_key = self.ring.swap_remove(ring_idx);
        if ring_idx < self.ring.len() {
            let moved_key = self.ring[ring_idx];
            if let Some(moved) = self.entries.get_mut(&moved_key) {
                moved.ring_index = ring_idx;
            }
        }
        if self.clock_hand >= self.ring.len() {
            self.clock_hand = 0;
        }
        let removed = self.entries.remove(&removed_key)?;
        let kind = removed_key.kind();
        let kind_idx = kind.index();
        self.resident_bytes = self.resident_bytes.saturating_sub(removed.retained_bytes);
        self.kind_resident_bytes[kind_idx] =
            self.kind_resident_bytes[kind_idx].saturating_sub(removed.retained_bytes);
        Some((kind, removed.retained_bytes, removed.value))
    }

    /// Evicts one cold entry via the CLOCK second-chance sweep, returning its
    /// `(kind, retained_bytes, value)` so the caller can drop the `Arc` outside
    /// the write lock.
    fn pop_coldest(&mut self) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        // At most `2 * len` steps: pass 1 clears all `referenced = true` bits,
        // pass 2 evicts the first unreferenced entry.
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        self.remove_at_ring_index(0)
    }

    /// Evicts one cold entry other than `skip_key` via the CLOCK second-chance
    /// sweep so secondary table admission never evicts the entry being grown.
    fn pop_coldest_except(
        &mut self,
        skip_key: UnifiedCacheKey,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            if key == skip_key {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
                continue;
            }
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        None
    }

    /// Test-only helper evicting one cold entry of `target_kind` other than
    /// `skip_key`.
    #[cfg(test)]
    fn pop_coldest_of_kind_except(
        &mut self,
        target_kind: CacheKind,
        skip_key: UnifiedCacheKey,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            if key.kind() != target_kind || key == skip_key {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
                continue;
            }
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        None
    }

    /// Test-only helper evicting one cold entry belonging to `target_kind`
    /// when a per-kind test cap override is active.
    #[cfg(test)]
    fn pop_coldest_of_kind(
        &mut self,
        target_kind: CacheKind,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            if key.kind() != target_kind {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
                continue;
            }
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        None
    }

    /// Inserts or replaces `key` with `value` and updates resident byte
    /// accounting, returning any replaced previous entry to drop outside the
    /// lock.
    fn insert_entry(
        &mut self,
        key: UnifiedCacheKey,
        value: UnifiedCacheValue,
        entry_id: u64,
        retained_bytes: usize,
    ) -> Option<UnifiedCacheValue> {
        let kind_idx = key.kind().index();
        if let Some(existing) = self.entries.get_mut(&key) {
            let old_bytes = existing.retained_bytes;
            let old_value = std::mem::replace(&mut existing.value, value);
            existing.entry_id = entry_id;
            existing.retained_bytes = retained_bytes;
            existing.referenced.store(true, Ordering::Relaxed);
            self.resident_bytes = self
                .resident_bytes
                .saturating_sub(old_bytes)
                .saturating_add(retained_bytes);
            self.kind_resident_bytes[kind_idx] = self.kind_resident_bytes[kind_idx]
                .saturating_sub(old_bytes)
                .saturating_add(retained_bytes);
            Some(old_value)
        } else {
            let ring_index = self.ring.len();
            self.ring.push(key);
            self.entries.insert(
                key,
                UnifiedResidentEntry {
                    value,
                    entry_id,
                    retained_bytes,
                    referenced: AtomicBool::new(true),
                    ring_index,
                },
            );
            self.resident_bytes = self.resident_bytes.saturating_add(retained_bytes);
            self.kind_resident_bytes[kind_idx] =
                self.kind_resident_bytes[kind_idx].saturating_add(retained_bytes);
            None
        }
    }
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
    /// Release flag guarded by `release_flag`.
    release_flag: Mutex<bool>,
    /// Notified when any follower enters a wait on an in-flight slot.
    waiter_entered: Notify,
    /// Total waiters that have entered a wait on an in-flight slot.
    waiters: std::sync::atomic::AtomicUsize,
    /// Whether the leader pause has already been claimed by one leader.
    leader_claimed: AtomicBool,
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
            leader_claimed: AtomicBool::new(false),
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

/// Result of reserving cache + pool headroom before allocating a cached value.
enum ReserveOutcome {
    /// Admission approved (with pool reservation when a pool is attached).
    Admitted(Option<MetadataReservation>),
    /// Admission refused by budget or pool cap; caller falls back uncached.
    Refused,
}

/// Unified tenant-isolated, `MemoryPool`-bounded cache owner for immutable
/// warehouse files.
///
/// Stores all five immutable-file entry classes inside one shared CLOCK table
/// governed by one unified byte ceiling (`budget_bytes`) and one optional
/// [`OracleMetadataResources`] pool issuer — with zero static percentage splits
/// and zero per-shard byte caps:
/// 1. Layer-1 unwrapped Vortex segments ([`UnwrappedSegment`])
/// 2. Prepared footer & `8,192`-row granule stats ([`PreparedFileIndex`])
/// 3. Contiguous flat string/binary dictionaries ([`FlatDict`])
/// 4. Infallible dictionary predicate bitsets/transforms ([`DictEvalEntry`])
/// 5. Per-file granule condition masks ([`ConditionEntry`])
pub struct ImmutableFileCache {
    /// Unified CLOCK cache state (`RwLock` allows concurrent lock-free warm hits).
    state: Arc<RwLock<UnifiedCacheState>>,
    /// Single shared byte budget across all five entry classes.
    budget_bytes: usize,
    /// Shared Oracle memory pool issuer (strictly fallible `try_reserve_metadata`).
    resources: Option<OracleMetadataResources>,
    /// Per-class telemetry counters (`[segments, indexes, flat_dicts, filters, conditions]`).
    stats: Arc<[CacheStats; CACHE_KIND_COUNT]>,
    /// Shared accounting handle referenced weakly by cached entries for
    /// secondary table admission (e.g. lazy `Fp128` tables).
    secondary_owner: Arc<SecondaryCacheOwner>,
    /// Atomic counters tracking hot-path dictionary build, fallback, and prefix-scan activity.
    dict_hot_path_stats: DictHotPathStats,
    /// Per-owner ledger-governed cross-query store of 16-byte-per-code
    /// front-coded dictionary fingerprint tables.
    front_coded_fingerprints: crate::oracle::vortex_scan::FrontCodedFingerprintsStore,
    /// Optional test-only per-class pause hooks for deterministic single-flight tests.
    #[cfg(test)]
    flight_pause: [Mutex<Option<Arc<TestFlightPause>>>; CACHE_KIND_COUNT],
    /// Optional test-only per-class capacity overrides (`usize::MAX` means inactive).
    #[cfg(test)]
    kind_cap_override_bytes: Arc<[std::sync::atomic::AtomicUsize; CACHE_KIND_COUNT]>,
}

impl std::fmt::Debug for ImmutableFileCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImmutableFileCache")
            .field("budget_bytes", &self.budget_bytes)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl ImmutableFileCache {
    /// Builds a unified [`ImmutableFileCache`] bounded by a single shared
    /// `budget_bytes` ceiling and an optional [`OracleMetadataResources`] pool
    /// issuer.
    #[must_use]
    pub fn new(budget_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        let state = Arc::new(RwLock::new(UnifiedCacheState::default()));
        let stats = Arc::new(std::array::from_fn(|_| CacheStats::default()));
        #[cfg(test)]
        let kind_cap_override_bytes = Arc::new(std::array::from_fn(|_| {
            std::sync::atomic::AtomicUsize::new(usize::MAX)
        }));
        let secondary_owner = Arc::new(SecondaryCacheOwner {
            state: Arc::clone(&state),
            budget_bytes,
            resources: resources.clone(),
            stats: Arc::clone(&stats),
            #[cfg(test)]
            kind_cap_override_bytes: Arc::clone(&kind_cap_override_bytes),
        });
        Self {
            state,
            budget_bytes,
            resources,
            stats,
            secondary_owner,
            dict_hot_path_stats: DictHotPathStats::default(),
            front_coded_fingerprints: crate::oracle::vortex_scan::FrontCodedFingerprintsStore::new(
            ),
            #[cfg(test)]
            flight_pause: std::array::from_fn(|_| Mutex::new(None)),
            #[cfg(test)]
            kind_cap_override_bytes,
        }
    }

    /// Returns the unified byte ceiling configured for this cache.
    #[must_use]
    pub const fn limit_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Evicts cold entries via the unified CLOCK hand until at least
    /// `target_bytes` have been reclaimed (or the cache is empty), dropping
    /// evicted entries outside the write lock, and returns the exact byte count
    /// evicted.
    pub fn evict_bytes(&self, target_bytes: usize) -> usize {
        if target_bytes == 0 {
            return 0;
        }
        let mut evicted_batch = Vec::new();
        let mut freed = 0_usize;
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while freed < target_bytes {
                let Some((kind, bytes, value)) = state.pop_coldest() else {
                    break;
                };
                self.stats[kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                freed = freed.saturating_add(bytes);
                evicted_batch.push(value);
            }
        }
        drop(evicted_batch);
        freed
    }

    /// Returns the test-only per-class capacity override for `kind`, if active.
    #[cfg(test)]
    fn kind_cap_override(&self, kind: CacheKind) -> Option<usize> {
        let cap = self.kind_cap_override_bytes[kind.index()].load(Ordering::Acquire);
        (cap != usize::MAX).then_some(cap)
    }

    /// Returns the test-only [`TestFlightPause`] hook for `kind`, if installed.
    #[cfg(test)]
    fn flight_pause(&self, kind: CacheKind) -> Option<Arc<TestFlightPause>> {
        self.flight_pause[kind.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Looks up a strongly-typed key using a shared read lock without
    /// triggering computation.
    fn get_typed<V: CacheEntryValue>(&self, key: V::Key) -> Option<Arc<ChargedEntry<V>>> {
        let unified_key = V::into_unified_key(key);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resident = state.entries.get(&unified_key)?;
        let typed = V::from_unified_value(resident.value.clone())?;
        if !resident.referenced.load(Ordering::Relaxed) {
            resident.referenced.store(true, Ordering::Relaxed);
        }
        self.stats[V::KIND.index()]
            .hits
            .fetch_add(1, Ordering::Relaxed);
        Some(typed)
    }

    /// Attempts to reserve `bytes` from the shared pool, evicting cold entries
    /// from the unified CLOCK ring if needed to free pool headroom.
    fn try_reserve_pool_with_eviction(&self, bytes: usize) -> ReserveOutcome {
        let Some(resources) = &self.resources else {
            return ReserveOutcome::Admitted(None);
        };
        if let Ok(reservation) = resources.try_reserve_metadata(bytes) {
            return ReserveOutcome::Admitted(Some(reservation));
        }
        for _ in 0..MAX_POOL_EVICTION_ROUNDS {
            let freed = self.evict_bytes(bytes);
            if freed == 0 {
                break;
            }
            if let Ok(reservation) = resources.try_reserve_metadata(bytes) {
                return ReserveOutcome::Admitted(Some(reservation));
            }
        }
        ReserveOutcome::Refused
    }

    /// Attempts to reserve `bytes` against the unified budget
    /// (`resident_bytes + in_flight_bytes <= budget_bytes`) and shared
    /// `MemoryPool` before allocation, evicting cold CLOCK entries if needed.
    fn try_reserve_before_alloc(
        &self,
        kind: CacheKind,
        bytes: usize,
        guard: &mut InFlightGuard<'_>,
    ) -> ReserveOutcome {
        if self.budget_bytes == 0 || bytes > self.budget_bytes {
            return ReserveOutcome::Refused;
        }
        #[cfg(test)]
        let kind_override = self.kind_cap_override(kind);
        #[cfg(test)]
        if let Some(cap) = kind_override
            && (cap == 0 || bytes > cap)
        {
            return ReserveOutcome::Refused;
        }

        let mut evicted_batch = Vec::new();
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let kind_idx = kind.index();

            #[cfg(test)]
            if let Some(cap) = kind_override {
                while state.kind_resident_bytes[kind_idx]
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(bytes)
                    > cap
                {
                    let Some((ev_kind, _, evicted)) = state.pop_coldest_of_kind(kind) else {
                        break;
                    };
                    self.stats[ev_kind.index()]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(evicted);
                }
                if state.kind_resident_bytes[kind_idx]
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(bytes)
                    > cap
                {
                    drop(state);
                    drop(evicted_batch);
                    return ReserveOutcome::Refused;
                }
            }

            while state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(bytes)
                > self.budget_bytes
            {
                let Some((ev_kind, _, evicted)) = state.pop_coldest() else {
                    break;
                };
                self.stats[ev_kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                evicted_batch.push(evicted);
            }
            if state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(bytes)
                > self.budget_bytes
            {
                drop(state);
                drop(evicted_batch);
                return ReserveOutcome::Refused;
            }
            state.in_flight_bytes = state.in_flight_bytes.saturating_add(bytes);
            state.kind_in_flight_bytes[kind_idx] =
                state.kind_in_flight_bytes[kind_idx].saturating_add(bytes);
            guard.reserved_in_flight_bytes = bytes;
        }
        drop(evicted_batch);

        match self.try_reserve_pool_with_eviction(bytes) {
            ReserveOutcome::Admitted(res) => ReserveOutcome::Admitted(res),
            ReserveOutcome::Refused => {
                guard.release_in_flight_bytes();
                ReserveOutcome::Refused
            }
        }
    }

    /// Reconciles `value`'s actual retained bytes against both the unified
    /// budget and the shared `MemoryPool`, admitting the entry on success or
    /// falling back to [`CacheOutcome::Uncached`] on refusal.
    fn commit_entry<V: CacheEntryValue>(
        &self,
        key: UnifiedCacheKey,
        estimated_charge: usize,
        mut reservation: Option<MetadataReservation>,
        value: V,
        mut guard: InFlightGuard<'_>,
    ) -> CacheOutcome<V> {
        let kind = V::KIND;
        let kind_idx = kind.index();
        let actual_bytes = value.retained_bytes().max(1);
        #[cfg(test)]
        let kind_override = self.kind_cap_override(kind);
        #[cfg(test)]
        let kind_exceeds = kind_override.is_some_and(|cap| cap == 0 || actual_bytes > cap);
        #[cfg(not(test))]
        let kind_exceeds = false;

        if self.budget_bytes == 0 || actual_bytes > self.budget_bytes || kind_exceeds {
            drop(reservation);
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return CacheOutcome::Uncached(value);
        }

        if actual_bytes != estimated_charge && self.resources.is_some() {
            drop(reservation.take());
            match self.try_reserve_pool_with_eviction(actual_bytes) {
                ReserveOutcome::Admitted(exact_res) => reservation = exact_res,
                ReserveOutcome::Refused => {
                    self.stats[kind_idx]
                        .refusals
                        .fetch_add(1, Ordering::Relaxed);
                    drop(guard);
                    return CacheOutcome::Uncached(value);
                }
            }
        }

        let mut evicted_batch = Vec::new();
        let entry = Arc::new(ChargedEntry::new(
            value,
            actual_bytes,
            reservation,
            self.resources.clone(),
            Some(Arc::downgrade(&self.secondary_owner)),
            Some(key),
        ));
        let unified_value = V::into_unified_value(Arc::clone(&entry));
        let admitted = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.reserved_in_flight_bytes > 0 {
                state.in_flight_bytes = state
                    .in_flight_bytes
                    .saturating_sub(guard.reserved_in_flight_bytes);
                state.kind_in_flight_bytes[kind_idx] = state.kind_in_flight_bytes[kind_idx]
                    .saturating_sub(guard.reserved_in_flight_bytes);
                guard.reserved_in_flight_bytes = 0;
            }

            #[cfg(test)]
            if let Some(cap) = kind_override {
                let existing_bytes = state.entries.get(&key).map_or(0, |e| e.retained_bytes);
                while state.kind_resident_bytes[kind_idx]
                    .saturating_sub(existing_bytes)
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(actual_bytes)
                    > cap
                {
                    let Some((ev_kind, _, evicted)) = state.pop_coldest_of_kind(kind) else {
                        break;
                    };
                    self.stats[ev_kind.index()]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(evicted);
                }
            }

            let existing_bytes = state.entries.get(&key).map_or(0, |e| e.retained_bytes);
            while state
                .resident_bytes
                .saturating_sub(existing_bytes)
                .saturating_add(state.in_flight_bytes)
                .saturating_add(actual_bytes)
                > self.budget_bytes
            {
                let Some((ev_kind, _, evicted)) = state.pop_coldest() else {
                    break;
                };
                self.stats[ev_kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                evicted_batch.push(evicted);
            }

            let existing_after = state.entries.get(&key).map_or(0, |e| e.retained_bytes);
            let fits_total = state
                .resident_bytes
                .saturating_sub(existing_after)
                .saturating_add(state.in_flight_bytes)
                .saturating_add(actual_bytes)
                <= self.budget_bytes;
            #[cfg(test)]
            let fits_kind = kind_override.is_none_or(|cap| {
                state.kind_resident_bytes[kind_idx]
                    .saturating_sub(existing_after)
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(actual_bytes)
                    <= cap
            });
            #[cfg(not(test))]
            let fits_kind = true;

            if fits_total && fits_kind {
                if let Some(replaced) =
                    state.insert_entry(key, unified_value.clone(), entry.entry_id(), actual_bytes)
                {
                    self.stats[kind_idx]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(replaced);
                }
                true
            } else {
                false
            }
        };
        drop(evicted_batch);

        if admitted {
            guard.settle_cached(unified_value);
            CacheOutcome::Cached(entry)
        } else {
            drop(unified_value);
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            drop(guard);
            match Arc::try_unwrap(entry) {
                Ok(charged) => match Arc::try_unwrap(charged.core) {
                    Ok(core) => CacheOutcome::Uncached(core.value),
                    Err(core) => CacheOutcome::Cached(Arc::new(ChargedEntry {
                        core,
                        flat_dict_views: FlatDictVarBinViews::default(),
                    })),
                },
                Err(shared) => CacheOutcome::Cached(shared),
            }
        }
    }

    /// Looks up `key` or coalesces concurrent misses onto a single leader with
    /// optional cancellation support, returning
    /// [`CacheAdmissionOutcome::Refused`] **before** invoking `build` when
    /// pre-allocation admission fails.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    fn try_get_or_insert_cancellable<V: CacheEntryValue, E>(
        &self,
        key: V::Key,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheAdmissionOutcome<V>, CacheAdmissionError<E>> {
        let unified_key = V::into_unified_key(key);
        let kind = V::KIND;
        let kind_idx = kind.index();

        let mut guard = loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CacheAdmissionError::Cancelled);
            }
            // Fast path: shared read lock for warm hits.
            if let Some(hit) = self.get_typed::<V>(key) {
                return Ok(CacheAdmissionOutcome::Cached(hit));
            }
            let wait_slot = {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(resident) = state.entries.get(&unified_key)
                    && let Some(typed) = V::from_unified_value(resident.value.clone())
                {
                    if !resident.referenced.load(Ordering::Relaxed) {
                        resident.referenced.store(true, Ordering::Relaxed);
                    }
                    self.stats[kind_idx].hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(CacheAdmissionOutcome::Cached(typed));
                }
                if let Some(slot) = state.in_flight.get(&unified_key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(unified_key, Arc::clone(&slot));
                    break InFlightGuard {
                        state: &self.state,
                        key: unified_key,
                        slot,
                        reserved_in_flight_bytes: 0,
                        settled: false,
                    };
                }
            };
            if let Some(slot) = wait_slot {
                self.stats[kind_idx]
                    .coalesced
                    .fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                if let Some(hook) = self.flight_pause(kind) {
                    hook.record_waiter();
                }
                match slot.wait(cancel) {
                    Ok(Some(val)) => {
                        if let Some(typed) = V::from_unified_value(val) {
                            return Ok(CacheAdmissionOutcome::Cached(typed));
                        }
                    }
                    Ok(None) => {}
                    Err(SingleFlightCancelled) => {
                        return Err(CacheAdmissionError::Cancelled);
                    }
                }
            }
        };

        self.stats[kind_idx].misses.fetch_add(1, Ordering::Relaxed);
        let charge = estimated_bytes.max(1);
        let ReserveOutcome::Admitted(reservation) =
            self.try_reserve_before_alloc(kind, charge, &mut guard)
        else {
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return Ok(CacheAdmissionOutcome::Refused);
        };

        #[cfg(test)]
        if let Some(hook) = self.flight_pause(kind) {
            hook.pause_leader_sync();
        }
        let value = build().map_err(CacheAdmissionError::Build)?;
        match self.commit_entry(unified_key, charge, reservation, value, guard) {
            CacheOutcome::Cached(entry) => Ok(CacheAdmissionOutcome::Cached(entry)),
            CacheOutcome::Uncached(val) => Ok(CacheAdmissionOutcome::Uncached(val)),
        }
    }

    /// Looks up `key` or coalesces concurrent misses onto a single leader with
    /// optional cancellation support, falling back to `build` uncached on
    /// pre-allocation refusal.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    fn get_or_try_insert_cancellable<V: CacheEntryValue, E>(
        &self,
        key: V::Key,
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

    /// Async counterpart to [`Self::try_get_or_insert_cancellable`] using
    /// [`tokio::sync::Notify`] + `tokio::select!`.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    async fn try_get_or_insert_async<V: CacheEntryValue, E, Fut>(
        &self,
        key: V::Key,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<V>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<V, E>>,
    {
        let unified_key = V::into_unified_key(key);
        let kind = V::KIND;
        let kind_idx = kind.index();

        let mut guard = loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CacheAdmissionError::Cancelled);
            }
            if let Some(hit) = self.get_typed::<V>(key) {
                return Ok(CacheAdmissionOutcome::Cached(hit));
            }
            let wait_slot = {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(resident) = state.entries.get(&unified_key)
                    && let Some(typed) = V::from_unified_value(resident.value.clone())
                {
                    if !resident.referenced.load(Ordering::Relaxed) {
                        resident.referenced.store(true, Ordering::Relaxed);
                    }
                    self.stats[kind_idx].hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(CacheAdmissionOutcome::Cached(typed));
                }
                if let Some(slot) = state.in_flight.get(&unified_key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(unified_key, Arc::clone(&slot));
                    break InFlightGuard {
                        state: &self.state,
                        key: unified_key,
                        slot,
                        reserved_in_flight_bytes: 0,
                        settled: false,
                    };
                }
            };
            if let Some(slot) = wait_slot {
                self.stats[kind_idx]
                    .coalesced
                    .fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                if let Some(hook) = self.flight_pause(kind) {
                    hook.record_waiter();
                }
                match slot.wait_async(cancel).await {
                    Ok(Some(val)) => {
                        if let Some(typed) = V::from_unified_value(val) {
                            return Ok(CacheAdmissionOutcome::Cached(typed));
                        }
                    }
                    Ok(None) => {}
                    Err(SingleFlightCancelled) => {
                        return Err(CacheAdmissionError::Cancelled);
                    }
                }
            }
        };

        self.stats[kind_idx].misses.fetch_add(1, Ordering::Relaxed);
        let charge = estimated_bytes.max(1);
        let ReserveOutcome::Admitted(reservation) =
            self.try_reserve_before_alloc(kind, charge, &mut guard)
        else {
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            drop(guard);
            return Ok(CacheAdmissionOutcome::Refused);
        };

        #[cfg(test)]
        if let Some(hook) = self.flight_pause(kind) {
            hook.pause_leader_async().await;
        }
        let value = build().await.map_err(CacheAdmissionError::Build)?;
        match self.commit_entry(unified_key, charge, reservation, value, guard) {
            CacheOutcome::Cached(entry) => Ok(CacheAdmissionOutcome::Cached(entry)),
            CacheOutcome::Uncached(val) => Ok(CacheAdmissionOutcome::Uncached(val)),
        }
    }

    /// Async counterpart to [`Self::get_or_try_insert_cancellable`].
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    async fn get_or_try_insert_async<V: CacheEntryValue, E, Fut>(
        &self,
        key: V::Key,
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
    fn get_or_try_insert<V: CacheEntryValue, E>(
        &self,
        key: V::Key,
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

    /// Looks up a Layer-1 unwrapped segment if resident.
    #[must_use]
    pub fn get_unwrapped_segment(
        &self,
        key: &UnwrappedSegmentKey,
    ) -> Option<Arc<ChargedEntry<UnwrappedSegment>>> {
        self.get_typed::<UnwrappedSegment>(*key)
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
        self.get_or_try_insert(key, estimated_bytes, build)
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
        self.get_or_try_insert_cancellable(key, estimated_bytes, Some(cancel), build)
    }

    /// Cancellation-aware synchronous lookup/admission for a Layer-1 unwrapped
    /// segment that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when cache pre-allocation admission is denied.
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
        self.try_get_or_insert_cancellable(key, estimated_bytes, Some(cancel), build)
    }

    /// Cancellation-aware async lookup/admission for a Layer-1 unwrapped
    /// segment that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when cache pre-allocation admission is denied.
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
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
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
        self.get_or_try_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a prepared file/granule stats index if resident.
    #[must_use]
    pub fn get_prepared_index(
        &self,
        key: &PreparedIndexKey,
    ) -> Option<Arc<ChargedEntry<PreparedFileIndex>>> {
        self.get_typed::<PreparedFileIndex>(*key)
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
        self.get_or_try_insert(key, estimated_bytes, build)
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
        self.get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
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
        self.get_or_try_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Cancellation-aware async lookup/admission for a prepared file/granule
    /// stats index that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when pre-allocation admission is denied.
    ///
    /// Callers that discard uncached prepared indexes must use this method so
    /// refusal never triggers wasted metadata segment reads or CPU work.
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
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a contiguous all-valid [`FlatDict`] if resident.
    #[must_use]
    pub fn get_flat_dict(&self, key: &FlatDictKey) -> Option<Arc<ChargedEntry<FlatDict>>> {
        self.get_typed::<FlatDict>(*key)
    }

    /// Looks up either an all-valid [`FlatDict`] or a [`NullableFlatDict`]
    /// resident under `key`.
    #[must_use]
    pub fn get_flat_dict_any(&self, key: &FlatDictKey) -> Option<RetainedFlatDict> {
        let unified_key = UnifiedCacheKey::FlatDict(*key);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resident = state.entries.get(&unified_key)?;
        let retained = match &resident.value {
            UnifiedCacheValue::FlatDict(entry) => RetainedFlatDict::Cached(Arc::clone(entry)),
            UnifiedCacheValue::NullableFlatDict(entry) => {
                RetainedFlatDict::CachedNullable(Arc::clone(entry))
            }
            _ => return None,
        };
        if !resident.referenced.load(Ordering::Relaxed) {
            resident.referenced.store(true, Ordering::Relaxed);
        }
        self.stats[CacheKind::FlatDict.index()]
            .hits
            .fetch_add(1, Ordering::Relaxed);
        Some(retained)
    }

    /// Looks up or admits a contiguous [`NullableFlatDict`], cancelling a
    /// waiting follower promptly if `cancel` fires while a leader is computing.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build` or returns
    /// [`CacheAdmissionError::Cancelled`] when `cancel` fires.
    pub fn get_or_insert_nullable_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<NullableFlatDict, E>,
    ) -> Result<CacheOutcome<NullableFlatDict>, CacheAdmissionError<E>> {
        self.get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a contiguous
    /// [`NullableFlatDict`] that returns [`CacheAdmissionOutcome::Refused`]
    /// **before** invoking `build` when pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn try_get_or_insert_nullable_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<NullableFlatDict, E>,
    ) -> Result<CacheAdmissionOutcome<NullableFlatDict>, CacheAdmissionError<E>> {
        self.try_get_or_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware async lookup/admission for a contiguous
    /// [`NullableFlatDict`] that returns [`CacheAdmissionOutcome::Refused`]
    /// **before** invoking `build` when pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_nullable_flat_dict_async<E, Fut>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<NullableFlatDict>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<NullableFlatDict, E>>,
    {
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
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
        self.get_or_try_insert(key, estimated_bytes, build)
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
        self.get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a contiguous
    /// [`FlatDict`] that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when pre-allocation admission is denied.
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
        self.try_get_or_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware async lookup/admission for a contiguous [`FlatDict`]
    /// that returns [`CacheAdmissionOutcome::Refused`] **before** invoking
    /// `build` when pre-allocation admission is denied.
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
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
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
        self.get_or_try_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a cached dictionary filter/transform entry if resident.
    #[must_use]
    pub fn get_dict_filter(&self, key: &DictFilterKey) -> Option<Arc<ChargedEntry<DictEvalEntry>>> {
        self.get_typed::<DictEvalEntry>(*key)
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
        self.get_or_try_insert(key, estimated_bytes, build)
            .map(Some)
    }

    /// Looks up a cached per-file condition entry if resident.
    #[must_use]
    pub fn get_condition(&self, key: &ConditionKey) -> Option<Arc<ChargedEntry<ConditionEntry>>> {
        self.get_typed::<ConditionEntry>(*key)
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
        self.get_or_try_insert(key, estimated_bytes, build)
    }

    /// Returns telemetry snapshots for `(segments, indexes, flat_dicts, dict_filters, conditions)`.
    #[must_use]
    pub fn stats(&self) -> [CacheStatsSnapshot; CACHE_KIND_COUNT] {
        std::array::from_fn(|idx| self.stats[idx].snapshot())
    }

    /// Records one [`FlatDict`] construction (front-coded or `VarBinView`).
    pub fn record_flat_dict_build(&self) {
        self.dict_hot_path_stats
            .flat_dict_builds
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one dictionary build for `key`, incrementing
    /// `cold_dictionary_builds` on the first build of `key` and (under
    /// `cfg(test)`) `warm_dictionary_builds` if `key` is rebuilt after
    /// eviction or refusal.
    pub fn record_dictionary_build_for_key(&self, key: FlatDictKey) {
        #[cfg(test)]
        {
            let is_first = self
                .dict_hot_path_stats
                .seen_dict_keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key);
            if is_first {
                self.dict_hot_path_stats
                    .cold_dictionary_builds
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                self.dict_hot_path_stats
                    .warm_dictionary_builds
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        #[cfg(not(test))]
        {
            let _ = key;
            self.dict_hot_path_stats
                .cold_dictionary_builds
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records exact expanded payload and offset bytes written directly into
    /// final [`FlatDict`] buffers by front-coded decoding.
    pub fn record_direct_decode_bytes(&self, payload_bytes: usize, offset_bytes: usize) {
        self.dict_hot_path_stats
            .direct_decode_payload_bytes
            .fetch_add(
                u64::try_from(payload_bytes).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        self.dict_hot_path_stats
            .direct_decode_offset_bytes
            .fetch_add(
                u64::try_from(offset_bytes).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
    }

    /// Records one canonical `VarBinViewArray` staging copy materialized from
    /// a compressed front-coded leaf.
    pub fn record_staged_varbinview_copy(&self) {
        self.dict_hot_path_stats
            .staged_varbinview_copies
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one compact [`DictFingerprintTable`] build performed directly
    /// from front-coded bytes without expanding full string payloads.
    pub fn record_fingerprint_only_build(&self) {
        self.dict_hot_path_stats
            .fingerprint_only_builds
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
            cold_dictionary_builds: self
                .dict_hot_path_stats
                .cold_dictionary_builds
                .load(Ordering::Relaxed),
            warm_dictionary_builds: self
                .dict_hot_path_stats
                .warm_dictionary_builds
                .load(Ordering::Relaxed),
            direct_decode_payload_bytes: self
                .dict_hot_path_stats
                .direct_decode_payload_bytes
                .load(Ordering::Relaxed),
            direct_decode_offset_bytes: self
                .dict_hot_path_stats
                .direct_decode_offset_bytes
                .load(Ordering::Relaxed),
            staged_varbinview_copies: self
                .dict_hot_path_stats
                .staged_varbinview_copies
                .load(Ordering::Relaxed),
            fingerprint_only_builds: self
                .dict_hot_path_stats
                .fingerprint_only_builds
                .load(Ordering::Relaxed),
            flat_dict_hits: self.stats[CacheKind::FlatDict.index()].snapshot().hits,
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

    /// Drops every cached entry across all entry classes.
    pub fn clear(&self) {
        #[cfg(test)]
        self.dict_hot_path_stats
            .seen_dict_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let drained: Vec<UnifiedCacheValue> = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.ring.clear();
            state.clock_hand = 0;
            state.resident_bytes = 0;
            state.kind_resident_bytes = [0; CACHE_KIND_COUNT];
            state
                .entries
                .drain()
                .map(|(_, resident)| resident.value)
                .collect()
        };
        drop(drained);
        self.front_coded_fingerprints.clear();
    }

    /// Returns this cache's ledger-governed cross-query store of
    /// 16-byte-per-code front-coded dictionary fingerprint tables.
    #[must_use]
    pub(crate) const fn front_coded_fingerprints(
        &self,
    ) -> &crate::oracle::vortex_scan::FrontCodedFingerprintsStore {
        &self.front_coded_fingerprints
    }

    /// Installs a test-only [`TestFlightPause`] hook for `UnwrappedSegment`.
    #[cfg(test)]
    pub(crate) fn set_unwrapped_segment_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self.flight_pause[CacheKind::UnwrappedSegment.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Installs a test-only [`TestFlightPause`] hook for `PreparedFileIndex`.
    #[cfg(test)]
    pub(crate) fn set_prepared_index_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self.flight_pause[CacheKind::PreparedIndex.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Installs a test-only [`TestFlightPause`] hook for `FlatDict`.
    #[cfg(test)]
    pub(crate) fn set_flat_dict_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self.flight_pause[CacheKind::FlatDict.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Returns `(total_resident_bytes, total_in_flight_bytes)` across all
    /// entry classes for test assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn accounted_bytes(&self) -> (usize, usize) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.resident_bytes, state.in_flight_bytes)
    }

    /// Returns `(resident_bytes, in_flight_bytes)` accounted for
    /// `UnwrappedSegment` entries for test assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn unwrapped_segments_accounted_bytes(&self) -> (usize, usize) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = CacheKind::UnwrappedSegment.index();
        (
            state.kind_resident_bytes[idx],
            state.kind_in_flight_bytes[idx],
        )
    }

    /// Returns `(resident_bytes, in_flight_bytes)` accounted for `FlatDict`
    /// entries for test assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn flat_dicts_accounted_bytes(&self) -> (usize, usize) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = CacheKind::FlatDict.index();
        (
            state.kind_resident_bytes[idx],
            state.kind_in_flight_bytes[idx],
        )
    }

    /// Overrides the `UnwrappedSegment` admission ceiling for targeted refusal
    /// tests (`None` restores the unified ceiling).
    #[cfg(test)]
    pub(crate) fn set_unwrapped_segments_cap_for_test(&self, cap: Option<usize>) {
        self.kind_cap_override_bytes[CacheKind::UnwrappedSegment.index()]
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
    }

    /// Overrides the `PreparedFileIndex` admission ceiling for targeted refusal
    /// tests (`None` restores the unified ceiling).
    #[cfg(test)]
    pub(crate) fn set_prepared_indexes_cap_for_test(&self, cap: Option<usize>) {
        self.kind_cap_override_bytes[CacheKind::PreparedIndex.index()]
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
    }

    /// Overrides the `FlatDict` admission ceiling for targeted refusal tests
    /// (`None` restores the unified ceiling).
    #[cfg(test)]
    pub(crate) fn set_flat_dicts_cap_for_test(&self, cap: Option<usize>) {
        self.kind_cap_override_bytes[CacheKind::FlatDict.index()]
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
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
        CacheAdmissionOutcome, CacheOutcome, ConditionEntry, ConditionKey, DictEvalEntry,
        DictFilterKey, ExprFallibility, FlatDict, FlatDictKey, GranuleMatch, GranuleStats,
        ImmutableFileCache, ObjectIdentity, PreparedColumnStats, PreparedFileIndex,
        PreparedIndexKey, StatScalar, UnwrappedSegment, UnwrappedSegmentKey,
        VARBIN_ARRAY_BUILD_COUNT,
    };

    /// Creates a fresh synthetic tenant identifier for unit tests.
    fn tenant() -> DataTenantId {
        DataTenantId::new(Uuid::now_v7()).expect("valid tenant id")
    }

    /// Verifies that two tenants with identical object identities, segment ids,
    /// column ids, expression hashes, and predicate hashes never share or see
    /// one another's cached entries across all five entry classes.
    #[test]
    fn two_tenant_cache_isolation_across_all_five_entry_classes() {
        let oracle = crate::resources::OracleResources::for_test();
        let cache = ImmutableFileCache::new(8 << 20, Some(oracle.metadata()));
        let tenant_a = tenant();
        let tenant_b = tenant();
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
    /// uncached execution, borrower-held reservations stay charged across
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

        let cache = ImmutableFileCache::new(1_024, Some(oracle.metadata()));
        let t = tenant();
        let obj = ObjectIdentity::from_path("warehouse/oom/part-000.vortex", None);

        // 1. Entry larger than unified budget is refused and falls back uncached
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
        let t = tenant();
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
        let t = tenant();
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

    /// Proves that concurrent distinct keys cannot exceed the unified cache
    /// ceiling because `in_flight_bytes + resident_bytes` is reserved
    /// atomically before starting each build and decremented via RAII on
    /// completion or failure.
    #[test]
    fn concurrent_distinct_keys_never_exceed_unified_ceiling() {
        let oracle = crate::resources::OracleResources::for_test();
        let budget_cap = 1_024_usize;
        let cache = Arc::new(ImmutableFileCache::new(budget_cap, Some(oracle.metadata())));
        let t = tenant();
        let obj = ObjectIdentity::from_path("warehouse/inflight/part-000.vortex", None);

        let keys: Vec<UnwrappedSegmentKey> = (0_u32..6)
            .map(|seg| UnwrappedSegmentKey {
                tenant_id: t,
                object: obj,
                segment_id: seg,
            })
            .collect();

        // Each key estimates 600 B (> half of 1024 B budget), so at most 1
        // concurrent leader can be admitted into the cache at a time.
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
                        let (resident, in_flight) = cache.accounted_bytes();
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
            "concurrent distinct keys exceeding budget must fall back uncached"
        );
        assert!(
            max_observed.load(Ordering::SeqCst) <= budget_cap,
            "in_flight + resident ({}) must never exceed unified ceiling ({budget_cap})",
            max_observed.load(Ordering::SeqCst)
        );
        let (resident_after, in_flight_after) = cache.accounted_bytes();
        assert_eq!(in_flight_after, 0, "in_flight_bytes must return to 0");
        assert!(resident_after <= budget_cap);
    }

    /// Proves that actual retained bytes are reconciled on insert: under-estimated
    /// payloads are charged at their true retained size, and payloads whose actual
    /// size exceeds the unified ceiling are refused cleanly with zero pool leak.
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
        let budget_cap = 1_024_usize;
        let cache = ImmutableFileCache::new(budget_cap, Some(oracle.metadata()));
        let t = tenant();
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
            CacheOutcome::Uncached(_) => panic!("400B segment must fit 1024B budget"),
        };
        let expected_actual = entry.value().retained_bytes();
        assert!(expected_actual >= 400);
        assert_eq!(entry.retained_bytes(), expected_actual);
        assert_eq!(used(), idle + expected_actual);
        let (resident, in_flight) = cache.accounted_bytes();
        assert_eq!(resident, expected_actual);
        assert_eq!(in_flight, 0);

        // 2. Estimate 64 B, actually build 2048 B (> 1024 B budget) -> refused uncached.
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
            "actual size exceeding unified budget must be refused uncached"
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
        let t = tenant();
        let obj = ObjectIdentity::from_path("warehouse/cancel/part-000.vortex", None);
        let key = UnwrappedSegmentKey {
            tenant_id: t,
            object: obj,
            segment_id: 77,
        };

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

        let sliced_vb = arr.slice(0..1).expect("slice VarBin");
        assert!(
            super::extract_retained_flat_dict(&sliced_vb).is_none(),
            "sliced VarBin sharing FlatDictBytesOwner must not return full FlatDict"
        );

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

    /// Proves that `varbin_array_from_retained_flat_dict` returns identical
    /// zero-copy buffer pointers across nullable and non-nullable `Utf8` and
    /// `Binary` warm hits without re-validating UTF-8 or monotonic offsets, and
    /// holds the `MetadataReservation` cleanly without any `Arc` reference cycle.
    #[test]
    fn flat_dict_varbin_views_reuse_buffers_without_revalidation_or_cycles() {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, VarBin};
        use vortex::array::dtype::{DType, Nullability};

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = ImmutableFileCache::new(4 << 20, Some(oracle.metadata()));
        let t = tenant();
        let obj = ObjectIdentity::from_path("warehouse/flat-views/part-000.vortex", None);

        for (col_id, is_binary, non_null_dt, null_dt) in [
            (
                1_u32,
                false,
                DType::Utf8(Nullability::NonNullable),
                DType::Utf8(Nullability::Nullable),
            ),
            (
                2_u32,
                true,
                DType::Binary(Nullability::NonNullable),
                DType::Binary(Nullability::Nullable),
            ),
        ] {
            let key = FlatDictKey {
                tenant_id: t,
                object: obj,
                col_id,
                dict_slice_id: 0,
            };
            let CacheOutcome::Cached(entry) = cache
                .get_or_insert_flat_dict(key, 256, || -> Result<_, ()> {
                    Ok(FlatDict {
                        offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 5, 11]),
                        bytes: b"hello_world".to_vec(),
                        is_sorted: true,
                        empty_code: None,
                        is_binary,
                    })
                })
                .expect("admit flat dict")
            else {
                panic!("flat dict must be cached");
            };
            let expected_bytes_ptr = entry.value().bytes.as_ptr();
            let expected_offsets_ptr = entry.value().offsets.as_ptr();

            let before_first = VARBIN_ARRAY_BUILD_COUNT.load(Ordering::Relaxed);
            let nn1 = super::varbin_array_from_retained_flat_dict(
                super::RetainedFlatDict::Cached(Arc::clone(&entry)),
                non_null_dt.clone(),
            );
            let nu1 = super::varbin_array_from_retained_flat_dict(
                super::RetainedFlatDict::Cached(Arc::clone(&entry)),
                null_dt.clone(),
            );
            let after_first = VARBIN_ARRAY_BUILD_COUNT.load(Ordering::Relaxed);
            assert!(
                after_first >= before_first + 2,
                "cold non-nullable and nullable views must validate once each"
            );

            // Repeated warm hits must NOT invoke `VarBinArray::new` validation.
            let nn2 = super::varbin_array_from_retained_flat_dict(
                super::RetainedFlatDict::Cached(Arc::clone(&entry)),
                non_null_dt.clone(),
            );
            let nu2 = super::varbin_array_from_retained_flat_dict(
                super::RetainedFlatDict::Cached(Arc::clone(&entry)),
                null_dt.clone(),
            );
            let after_warm = VARBIN_ARRAY_BUILD_COUNT.load(Ordering::Relaxed);
            assert_eq!(
                after_warm, after_first,
                "warm hits must reuse cached validated VarBinArray without re-validating"
            );

            for (arr, expected_dt) in [
                (&nn1, &non_null_dt),
                (&nn2, &non_null_dt),
                (&nu1, &null_dt),
                (&nu2, &null_dt),
            ] {
                assert_eq!(arr.dtype(), expected_dt);
                let vb = arr.as_opt::<VarBin>().expect("VarBin array");
                assert_eq!(vb.bytes().as_ptr(), expected_bytes_ptr);
                let offsets = vb
                    .offsets()
                    .as_opt::<Primitive>()
                    .expect("Primitive offsets");
                assert_eq!(offsets.as_slice::<u32>().as_ptr(), expected_offsets_ptr);
                assert!(super::extract_retained_flat_dict(arr).is_some());
            }

            // Dropping cache + entry while holding only `nn2` keeps the reservation alive;
            // dropping `nn2` (and siblings) releases the reservation completely (zero Arc cycle).
            let charge = entry.retained_bytes();
            cache.clear();
            drop(entry);
            drop(nn1);
            drop(nu1);
            drop(nu2);
            assert!(
                used() >= idle + charge,
                "cached VarBinArray view must keep borrower-held reservation alive after eviction"
            );
            drop(nn2);
            assert_eq!(
                used(),
                idle,
                "dropping final cached VarBinArray view must release pool reservation with zero cycle"
            );
        }
    }

    /// Proves that segments, `68 MiB`-class dictionaries, and `30 MiB`-class
    /// prepared indexes share one unified budget seamlessly with zero per-shard
    /// wall, that oversized entries are refused without invoking `build`, and
    /// that `evict_bytes` reclaims resident memory cleanly.
    #[tokio::test]
    async fn unified_budget_shares_large_dicts_indexes_and_segments_without_shard_wall() {
        let budget = 128 << 20; // 128 MiB unified budget (no 1/32 = 4 MiB shard wall!)
        let cache = ImmutableFileCache::new(budget, None);
        assert_eq!(cache.limit_bytes(), budget);
        let t = tenant();
        let obj = ObjectIdentity::from_path("warehouse/hits/unified-000.vortex", None);

        // 1. Admit 68 MiB-class FlatDict (> 128 MiB / 32 = 4 MiB, > 22% static split = 28 MiB).
        let dict_key = FlatDictKey {
            tenant_id: t,
            object: obj,
            col_id: 10,
            dict_slice_id: 0,
        };
        let dict_bytes = 68 << 20;
        let dict_outcome = cache
            .try_get_or_insert_flat_dict_cancellable(dict_key, dict_bytes, None, || {
                Ok::<_, ()>(FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(vec![0, 4]),
                    bytes: b"dict".to_vec(),
                    is_sorted: true,
                    empty_code: None,
                    is_binary: false,
                })
            })
            .expect("68 MiB-class dict must not error");
        assert!(
            matches!(dict_outcome, CacheAdmissionOutcome::Cached(_)),
            "68 MiB-class dict must admit into 128 MiB unified cache without shard wall or static split"
        );

        // 2. Admit 30 MiB-class PreparedFileIndex (> 8% static split = 10 MiB).
        let idx_key = PreparedIndexKey {
            tenant_id: t,
            object: obj,
        };
        let idx_built = Arc::new(AtomicUsize::new(0));
        let idx_built_fit = Arc::clone(&idx_built);
        let idx_outcome = cache
            .try_get_or_insert_prepared_index_async(idx_key, 30 << 20, None, || async move {
                idx_built_fit.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(PreparedFileIndex {
                    row_count: 14_285_714,
                    granule_rows: 8_192,
                    columns: Vec::new(),
                })
            })
            .await
            .expect("30 MiB-class index must not error");
        assert!(
            matches!(idx_outcome, CacheAdmissionOutcome::Cached(_)),
            "30 MiB-class prepared index must admit into 128 MiB unified cache"
        );
        assert_eq!(idx_built.load(Ordering::SeqCst), 1);

        // 3. Admit 100 KiB UnwrappedSegments alongside both.
        for seg_id in 0_u32..4 {
            let seg_key = UnwrappedSegmentKey {
                tenant_id: t,
                object: obj,
                segment_id: seg_id,
            };
            let seg_outcome = cache
                .get_or_insert_unwrapped_segment(seg_key, 100 << 10, || -> Result<_, ()> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::copy_from(vec![0x5A_u8; 100 << 10]),
                    })
                })
                .expect("100 KiB segment");
            assert!(seg_outcome.is_cached());
        }
        assert!(cache.get_flat_dict(&dict_key).is_some());
        assert!(cache.get_prepared_index(&idx_key).is_some());

        // 4. Oversized PreparedFileIndex (> 128 MiB unified budget) refuses BEFORE invoking build.
        let oversized_key = PreparedIndexKey {
            tenant_id: t,
            object: ObjectIdentity::from_path("warehouse/hits/oversized.vortex", None),
        };
        let idx_built_refused = Arc::clone(&idx_built);
        let refused = cache
            .try_get_or_insert_prepared_index_async(
                oversized_key,
                budget + 1,
                None,
                || async move {
                    idx_built_refused.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, ()>(PreparedFileIndex {
                        row_count: 1,
                        granule_rows: 8_192,
                        columns: Vec::new(),
                    })
                },
            )
            .await
            .expect("refusal must return Ok(Refused)");
        assert!(
            matches!(refused, CacheAdmissionOutcome::Refused),
            "entry exceeding unified budget must be refused"
        );
        assert_eq!(
            idx_built.load(Ordering::SeqCst),
            1,
            "refused prepared index must never invoke build"
        );
        assert!(cache.stats()[1].refusals >= 1);

        // 5. `evict_bytes` reclaims cold resident bytes cleanly.
        let (resident_before, _) = cache.accounted_bytes();
        assert!(resident_before > 400 << 10);
        let freed = cache.evict_bytes(200 << 10);
        assert!(freed >= 200 << 10);
        let (resident_after, _) = cache.accounted_bytes();
        assert_eq!(resident_after, resident_before - freed);
    }

    /// Verifies [`ChargedEntry<FlatDict>::entry_hashes`] lazily computes exact
    /// canonical 64-bit hashes once, shares the same slice across clones and
    /// zero-copy `VarBinArray` leaf views, and reports its retained byte size.
    #[test]
    fn flat_dict_entry_hashes_cached_and_shared_across_views() {
        use super::{
            DType, Nullability, RetainedFlatDict, extract_retained_flat_dict,
            varbin_array_from_retained_flat_dict,
        };

        let cache = ImmutableFileCache::new(1 << 20, None);
        let key = FlatDictKey {
            tenant_id: tenant(),
            object: ObjectIdentity::from_path("warehouse/hits/hash_cache.vortex", None),
            col_id: 11,
            dict_slice_id: 0,
        };
        let entries = ["", "https://example.com/a", "https://example.com/b"];
        let mut offsets = vec![0_u32];
        let mut bytes = Vec::new();
        for s in &entries {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
        }
        let outcome = cache
            .get_or_insert_flat_dict_cancellable(key, 512, None, || {
                Ok::<_, ()>(FlatDict {
                    offsets: vortex::buffer::Buffer::from(offsets),
                    bytes,
                    is_sorted: true,
                    empty_code: Some(0),
                    is_binary: false,
                })
            })
            .expect("insert flat dict");
        let CacheOutcome::Cached(entry) = outcome else {
            panic!("expected cached FlatDict");
        };
        assert_eq!(
            entry.entry_hashes_bytes(),
            0,
            "entry_hashes must remain uninitialized until first access"
        );

        let hashes = entry.entry_hashes();
        assert_eq!(hashes.len(), entries.len());
        assert_eq!(
            entry.entry_hashes_bytes(),
            entries.len() * size_of::<u64>(),
            "entry_hashes_bytes must account for initialized hash slice"
        );
        let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
            crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
        );
        for (idx, s) in entries.iter().enumerate() {
            assert_eq!(hashes[idx], hasher.hash_bytes(s.as_bytes()));
        }

        // Zero-copy VarBinArray leaf views extracted via `extract_retained_flat_dict`
        // must share the exact same `entry_hashes` slice pointer without recomputing.
        let retained = RetainedFlatDict::Cached(Arc::clone(&entry));
        let vb =
            varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable));
        let extracted = extract_retained_flat_dict(&vb).expect("extract retained flat dict");
        let extracted_hashes = extracted
            .entry_hashes()
            .expect("cached extracted view must expose entry_hashes");
        assert_eq!(
            hashes.as_ptr(),
            extracted_hashes.as_ptr(),
            "cached leaf view must share exact entry_hashes allocation"
        );
    }
}
