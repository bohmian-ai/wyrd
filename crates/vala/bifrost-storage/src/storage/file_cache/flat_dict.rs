//! Contiguous flat dictionary representations, fingerprint tables, and zero-copy Vortex array views.

use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicU64, Ordering};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::{PrimitiveArray, VarBinArray};
use vortex::array::dtype::{DType, Nullability};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, IntoArray as _, VortexSessionExecute as _};
use vortex::buffer::{Alignment, ByteBuffer};
use wyrd_spec::DataTenantId;

use super::charged_entry::{ChargedEntry, FlatDictVarBinViews};
use super::entries::{ObjectIdentity, RetainedBytes};
use crate::resources::MetadataReservation;

/// Test-only counter tracking how many times [`build_varbin_array_from_retained`]
/// runs `VarBinArray::new` validation (UTF-8 + monotonic offsets).
#[cfg(any(test, feature = "test-support"))]
pub static VARBIN_ARRAY_BUILD_COUNT: AtomicU64 = AtomicU64::new(0);

/// Test-only counter tracking how many times a [`FlatDict`] or
/// [`NullableFlatDict`] `Fp128` fingerprint table is built.
#[cfg(any(test, feature = "test-support"))]
pub static FLAT_DICT_FP128_BUILD_COUNT: AtomicU64 = AtomicU64::new(0);

/// Returns the cumulative number of [`FlatDict`] / [`NullableFlatDict`]
/// `Fp128` fingerprint tables built in this process (test-only telemetry).
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn flat_dict_fp128_builds() -> u64 {
    FLAT_DICT_FP128_BUILD_COUNT.load(Ordering::Relaxed)
}

/// Disjoint coordinate namespace inside [`FlatDictKey`] so an unmapped
/// physical-segment fallback can never alias a mapped logical
/// `(col_id, dict_slice_id)` dictionary in the same object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlatDictKeyKind {
    /// Mapped logical `(col_id, dict_slice_id)` coordinates from the file layout.
    Logical,
    /// Unmapped fallback keyed solely by physical `segment_id`.
    UnmappedSegment,
}

/// Key for a contiguous decoded dictionary slice ([`FlatDict`]).
///
/// Construct via [`Self::logical`] for layout-mapped `(col_id, dict_slice_id)`
/// coordinates or [`Self::unmapped_segment`] when no segment-to-slice mapping
/// is available; the two namespaces are strictly disjoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlatDictKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Column identifier within `object` (or `segment_id` for
    /// [`FlatDictKeyKind::UnmappedSegment`]).
    pub col_id: u32,
    /// Dictionary slice identifier within `col_id` (or `segment_id` for
    /// [`FlatDictKeyKind::UnmappedSegment`]).
    pub dict_slice_id: u32,
    /// Disjoint key namespace preventing unmapped fallback collisions.
    kind: FlatDictKeyKind,
}

impl FlatDictKey {
    /// Builds a key for a layout-mapped logical `(col_id, dict_slice_id)`
    /// dictionary slice.
    #[must_use]
    pub const fn logical(
        tenant_id: DataTenantId,
        object: ObjectIdentity,
        col_id: u32,
        dict_slice_id: u32,
    ) -> Self {
        Self {
            tenant_id,
            object,
            col_id,
            dict_slice_id,
            kind: FlatDictKeyKind::Logical,
        }
    }

    /// Builds a disjoint key for an unmapped physical dictionary segment when
    /// no layout mapping is present.
    #[must_use]
    pub const fn unmapped_segment(
        tenant_id: DataTenantId,
        object: ObjectIdentity,
        segment_id: u32,
    ) -> Self {
        Self {
            tenant_id,
            object,
            col_id: segment_id,
            dict_slice_id: segment_id,
            kind: FlatDictKeyKind::UnmappedSegment,
        }
    }

    /// Returns this key's coordinate namespace ([`FlatDictKeyKind`]).
    #[must_use]
    pub const fn kind(&self) -> FlatDictKeyKind {
        self.kind
    }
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
            crate::storage::dictionary::hash::BYTE_HASHER_SEED,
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
            crate::storage::dictionary::hash::BYTE_HASHER_SEED,
        );
        let len = self.flat.len();
        let mut hashes = Vec::with_capacity(len);
        for idx in 0..len {
            let code = u32::try_from(idx).expect("NullableFlatDict entry index fits in u32");
            let hash = match self.get_bytes(code) {
                Some(bytes) => hasher.hash_bytes(bytes),
                None => crate::storage::dictionary::hash::STR_NULL_HASH,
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

/// Key of a whole-column [`ColumnDict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColumnDictKey {
    /// Owning tenant isolating every lookup.
    pub tenant_id: DataTenantId,
    /// Immutable warehouse object identity.
    pub object: ObjectIdentity,
    /// Position of the column in the object's own schema.
    pub column: u32,
}

/// Whole-file code table of one string or binary column that its file stores
/// without a dictionary: one code per file row over the column's distinct
/// values.
///
/// Values are strictly ascending, so codes of one table compare as their
/// values do. It is one cache entry, unlike the per-slice [`FlatDict`] a
/// file's own dictionary decodes into, because codes built here mean nothing
/// without the values they index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDict {
    /// Distinct non-NULL values, strictly ascending in byte order.
    pub flat: FlatDict,
    /// One code into `flat` per file row, meaningless at NULL rows.
    pub codes: vortex::buffer::Buffer<u32>,
    /// One bit per file row, unset at NULL rows; `None` when no row is NULL.
    pub validity: Option<vortex::buffer::BitBuffer>,
}

impl ColumnDict {
    /// Returns the bytes a table of `rows` codes over `entries` values of
    /// `payload` total bytes retains, so a builder reserves exactly what
    /// [`Self::retained_bytes`] later reports.
    #[must_use]
    pub fn bytes_for(rows: usize, entries: usize, payload: usize, has_nulls: bool) -> usize {
        let validity = if has_nulls { rows.div_ceil(8) } else { 0 };
        std::mem::size_of::<Self>()
            .saturating_add(rows.saturating_mul(size_of::<u32>()))
            .saturating_add(entries.saturating_add(1).saturating_mul(size_of::<u32>()))
            .saturating_add(payload)
            .saturating_add(validity)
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
pub(super) enum Fp128TableReservation {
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
    pub(super) fps: Vec<[u64; 2]>,
    /// Exact byte charge (`len * 16 + size_of::<Vec<[u64; 2]>>()`).
    pub(super) charged_bytes: usize,
    /// Governing pool reservation released only when the final `Arc` drops.
    pub(super) _reservation: Fp128TableReservation,
}

impl FlatDictFp128Table {
    /// Constructs a query-pool-governed [`FlatDictFp128Table`] from an
    /// exact-capacity `fps` vector and its [`MemoryReservation`].
    #[must_use]
    pub fn from_query_pool(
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
    /// Borrower-pinned whole-column [`ColumnDict`] inside
    /// [`ImmutableFileCache`], read through its all-valid values.
    Column(Arc<ChargedEntry<ColumnDict>>),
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
            Self::Column(entry) => &entry.value().flat,
            Self::Uncached(uncached) => &uncached.flat,
            Self::UncachedNullable(uncached) => &uncached.dict.flat,
        }
    }

    /// Borrows the compact validity bitmask when this dictionary contains NULLs.
    #[inline]
    #[must_use]
    pub fn validity(&self) -> Option<&vortex::buffer::BitBuffer> {
        match self {
            Self::Cached(_) | Self::Column(_) | Self::Uncached(_) => None,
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
            Self::Cached(_) | Self::CachedNullable(_) | Self::Column(_) => true,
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
            Self::CachedNullable(_)
            | Self::Column(_)
            | Self::Uncached(_)
            | Self::UncachedNullable(_) => None,
        }
    }

    /// Returns `true` when this dictionary is cache-resident inside
    /// [`ImmutableFileCache`] (all-valid, nullable, or whole-column).
    #[inline]
    #[must_use]
    pub const fn is_cached(&self) -> bool {
        matches!(
            self,
            Self::Cached(_) | Self::CachedNullable(_) | Self::Column(_)
        )
    }

    /// Returns the lazily cached per-entry 64-bit hash slice when this
    /// dictionary is cache-resident in [`ImmutableFileCache`], or `None` when
    /// uncached or whole-column, which carries only 128-bit fingerprints.
    #[inline]
    #[must_use]
    pub fn entry_hashes(&self) -> Option<&[u64]> {
        match self {
            Self::Cached(entry) => Some(entry.entry_hashes()),
            Self::CachedNullable(entry) => Some(entry.entry_hashes()),
            Self::Column(_) | Self::Uncached(_) | Self::UncachedNullable(_) => None,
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
            Self::Column(_) | Self::Uncached(_) | Self::UncachedNullable(_) => 0,
        }
    }

    /// Returns the memory-governed per-entry keyed 128-bit fingerprint table
    /// (`Arc<FlatDictFp128Table>`) for this dictionary.
    ///
    /// For [`Self::Cached`], [`Self::CachedNullable`], and [`Self::Column`], the table is built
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
            Self::Column(entry) => entry.entry_fp128(cancellation),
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
            Self::Column(entry) => entry.entry_fp128_bytes(),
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
            Self::Column(entry) => entry.retained_bytes(),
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
    #[cfg(any(test, feature = "test-support"))]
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
    let mut ctx = crate::vortex::bifrost_process_session().create_execution_ctx();
    VarBinArray::new(offsets_arr, bytes_buf, effective_dtype, validity, &mut ctx).into_array()
}

/// Returns a zero-copy Vortex `VarBinArray` directly over `retained`'s
/// contiguous [`FlatDict`] or [`NullableFlatDict`] (`Buffer<u32>` offsets via
/// `Arc` clone and [`FlatDictBytesOwner`] payload) without copying offsets or
/// rebuilding `VarBinViewArray`.
///
/// For cache-resident [`RetainedFlatDict::Cached`],
/// [`RetainedFlatDict::CachedNullable`], and [`RetainedFlatDict::Column`]
/// entries whose [`DType`] matches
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
        RetainedFlatDict::Column(ref entry) => {
            let dtype_matches = matches!(
                (&dtype, entry.value().flat.is_binary),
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
                            RetainedFlatDict::Column(leaf_owner),
                            dtype,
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

impl RetainedBytes for ColumnDict {
    fn retained_bytes(&self) -> usize {
        Self::bytes_for(
            self.codes.len(),
            self.flat.len(),
            self.flat.bytes.capacity(),
            self.validity.is_some(),
        )
    }
}

/// Computes the exact retained byte footprint of a `Vec<[u64; 2]>` holding
/// `len` keyed 128-bit fingerprints (`len * 16 + size_of::<Vec<[u64; 2]>>()`).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on arithmetic overflow.
pub(super) fn fp128_table_bytes(len: usize) -> DataFusionResult<usize> {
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
pub(super) fn build_flat_dict_fp128_vec(
    flat: &FlatDict,
    cancellation: Option<&CancellationToken>,
) -> DataFusionResult<Vec<[u64; 2]>> {
    let len = flat.len();
    let mut buf: Vec<[u64; 2]> = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| {
        DataFusionError::ResourcesExhausted("failed to allocate dictionary fp128 buffer".to_owned())
    })?;
    #[cfg(any(test, feature = "test-support"))]
    FLAT_DICT_FP128_BUILD_COUNT.fetch_add(1, Ordering::Relaxed);
    for idx in 0..len {
        if idx.trailing_zeros() >= 12 && cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution(
                "dictionary fp128 computation cancelled".to_owned(),
            ));
        }
        let code = u32::try_from(idx).expect("FlatDict entry index fits in u32");
        let bytes = flat.get_bytes(code).unwrap_or(&[]);
        buf.push(crate::storage::dictionary::key::fp128_bytes(bytes));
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
