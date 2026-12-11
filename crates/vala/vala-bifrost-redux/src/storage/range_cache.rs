//! The node's warehouse byte cache: Parquet byte ranges and Vortex segments.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash as _, Hasher as _};
#[cfg(test)]
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use arrow::array::ArrayRef as ArrowArrayRef;
use arrow::datatypes::{DataType, Field};
use bytes::{Bytes, BytesMut};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use lru::LruCache;
#[cfg(test)]
use object_store::path::Path;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::dict::DictArrayExt as _;
use vortex::array::arrays::runend::RunEndArrayExt as _;
use vortex::array::arrays::{
    Bool, Constant, Dict, Masked, Primitive, RunEnd, Slice, VarBin, VarBinView, VarBinViewArray,
};
use vortex::array::buffer::BufferHandle;
use vortex::array::dtype::{DType, Nullability};
use vortex::array::validity::Validity;
use vortex::array::vtable::VTable;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::buffer::ByteBuffer;
use vortex::encodings::bytebool::ByteBool;
use vortex::encodings::elias_fano::{EliasFano, EliasFanoArrayExt as _};
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt as _, Delta, DeltaArrayExt as _, FoR, FoRArrayExt as _, RLE,
};
use vortex::encodings::fsst::FSST;
use vortex::encodings::sequence::Sequence;
use vortex::encodings::sparse::{Sparse, SparseExt as _};
use vortex::encodings::zigzag::ZigZag;
use vortex::mask::Mask;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use crate::oracle::vortex_engine::german_str::CompressedOnPairDict;
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::file_cache::{
    CacheAdmissionError, CacheOutcome, ChargedEntry, DictSliceCoordEntry, DictSliceCoords,
    DictSliceSegmentKey, FlatDict, FlatDictBytesOwner, FlatDictKey, ImmutableFileCache,
    NullableFlatDict, ObjectIdentity, RetainedFlatDict, UncachedFlatDictReservation,
    UncachedNullableFlatDictReservation, UnwrappedSegment, extract_retained_flat_dict_any,
    varbin_array_from_retained_flat_dict,
};
use wyrd_spec::DataTenantId;

/// Maximum single byte range or Vortex segment admitted to [`RangeCache`] (`32 MiB`).
///
/// Covers large shared string dictionaries (such as `URL` `OnPair` dictionary
/// segments > 4 MiB) so hot queries avoid repeated `pread64` syscalls, while
/// [`RangeCache::max_entry_bytes`] also bounds single entries to `limit / 4`
/// on larger caches so one segment never evicts the entire cache.
pub(crate) const MAX_CACHED_RANGE_BYTES: usize = 32 * 1024 * 1024;

/// Number of independent LRU shards in [`RangeCache`] for production-sized
/// caches to eliminate lock contention across parallel scan workers.
const RANGE_CACHE_SHARDS: usize = 32;

/// Minimum cache byte ceiling (`2 MiB`) at which [`RangeCache`] fans out across
/// all [`RANGE_CACHE_SHARDS`] shards; smaller ceilings route all keys to shard
/// `0` so small caps behave deterministically as a single LRU.
const RANGE_CACHE_SHARDING_THRESHOLD_BYTES: usize = RANGE_CACHE_SHARDS * 64 * 1024;

/// Cache key identifying one cached byte range or Vortex segment by object path
/// and span.
type RangeKey = (Arc<str>, Span);

/// One lock-independent LRU shard of [`RangeCache`] with its own retained-byte
/// accounting.
struct RangeShard {
    /// Per-shard unbounded LRU table bounded by byte ceilings.
    lru: LruCache<RangeKey, Entry>,
    /// Retained backing bytes currently resident in this shard.
    used_bytes: usize,
}

/// Bytes Oracle scans read from warehouse objects, served again without a
/// store read.
///
/// Warehouse objects are written once under unique names and never
/// rewritten, so bytes read from one stay correct for as long as they are
/// cached. Each Parquet entry is one exact range a scan asked for: repeated
/// queries read the same column chunks and pages, so the same ranges recur.
/// Each Vortex entry is one segment, the unit a Vortex scan requests before
/// it coalesces reads, so a segment recurs however its reads were merged.
/// Entries are weighed by their actual retained backing bytes against a byte
/// limit, a ceiling rather than a reservation. Each entry's allocation carries
/// its own charge on the Oracle memory root, so the cache withholds nothing
/// while empty and an evicted range a scan still holds stays charged until its
/// last reference drops. Lookups and inserts use independent per-shard LRU
/// tables, so concurrent scans scale across shards and newly scanned columns
/// are always admitted by evicting the least-recently-used entries synchronously.
pub(crate) struct RangeCache {
    /// Independent LRU shards indexed by [`Self::shard_index`].
    shards: Box<[Mutex<RangeShard>; RANGE_CACHE_SHARDS]>,
    /// Bitmask applied to key hashes (`0` for single-shard small caps,
    /// `RANGE_CACHE_SHARDS - 1` for 32-way sharded caches).
    shard_mask: usize,
    /// Independent per-shard byte ceiling enforced under each shard's mutex.
    shard_limit: usize,
    /// Configured byte ceiling for this cache.
    limit: u64,
    /// Current total retained backing bytes across all shards.
    total_bytes: AtomicUsize,
    /// The Oracle memory root every cached allocation is charged to.
    resources: OracleMetadataResources,
    /// Monotonic identifier distinguishing this cache instance so staged
    /// [`ChargedSegmentBacking`] buffers are only adopted zero-copy by the
    /// cache whose memory root owns their reservation.
    cache_id: u64,
    /// Test-only counter tracking how many times [`Self::insert_aligned_copy`]
    /// allocated and copied a segment buffer.
    #[cfg(test)]
    aligned_copy_count: AtomicUsize,
}

/// What one entry holds of its object.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Span {
    /// An exact byte range of a Parquet object, read only by the Parquet
    /// reference scan tests.
    #[cfg(test)]
    Range(Range<u64>),
    /// One segment of a Vortex object, by its footer segment ID.
    Segment(u32),
}

/// Immutable warehouse storage provenance for a host [`ByteBuffer`] backing
/// allocation.
///
/// Captures the BLAKE3 hash of the warehouse object path, the byte offset of
/// the backing allocation's start within that object, and the backing
/// allocation's base address and byte length so zero-copy sub-slices can derive
/// their exact `(path_hash, file_offset)` in O(1) via [`buffer_storage_origin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StorageOrigin {
    /// BLAKE3 digest of the immutable warehouse object path.
    pub(crate) path_hash: [u8; 32],
    /// Byte offset of `base_ptr` within the warehouse object.
    pub(crate) file_offset: u64,
    /// Starting memory address of the underlying backing slice.
    pub(crate) base_ptr: usize,
    /// Byte length of the underlying backing slice.
    pub(crate) base_len: usize,
}

/// Stable tenant-scoped identity of one immutable warehouse Vortex segment.
///
/// Keying decoded dictionaries and segments by `(tenant_id, object, segment_id)`
/// avoids recursive array-tree hashing and enables caching of any Layer-1
/// unwrapped encoding (including `Pco`, `Zstd`, `FSST`, and `OnPair`) with
/// strict tenant isolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SegmentIdentity {
    /// Owning tenant isolating every cache lookup.
    pub(crate) tenant_id: DataTenantId,
    /// Immutable warehouse object identity (32-byte BLAKE3 digest).
    pub(crate) object: ObjectIdentity,
    /// Vortex segment identifier within `object`.
    pub(crate) segment_id: u32,
}

/// Underlying byte storage held by a [`SegmentExternalOwner`].
enum SegmentExternalBacking {
    /// Shared bytes served from [`RangeCache`].
    Bytes(Bytes),
    /// Host buffer returned by an uncached, coalesced, or bulk Vortex read.
    ByteBuffer(ByteBuffer),
    /// Borrower-pinned Layer-1 post-Zstd-unwrap segment entry from
    /// [`ImmutableFileCache`], keeping its [`MetadataReservation`] alive until
    /// the last borrower drops even after LRU eviction.
    ChargedUnwrapped(Arc<ChargedEntry<UnwrappedSegment>>),
}

/// External [`ByteBuffer`] owner pairing immutable segment bytes with their
/// warehouse [`StorageOrigin`] and optional stable [`SegmentIdentity`].
///
/// Attached via [`ByteBuffer::from_external_owner`] so zero-copy clones,
/// slices, and typed Vortex buffer conversions preserve exact storage
/// provenance without copying or pinning extra metadata tables.
pub(crate) struct SegmentExternalOwner {
    /// Backing byte storage kept alive for the lifetime of the [`ByteBuffer`].
    backing: SegmentExternalBacking,
    /// Immutable warehouse provenance of `backing`.
    origin: StorageOrigin,
    /// Optional stable `(DataTenantId, ObjectIdentity, SegmentId)` identity
    /// for O(1) cache keying without recursive array-tree hashing.
    identity: Option<SegmentIdentity>,
    /// Exact backing allocation capacity in bytes when `backing` was
    /// constructed from a [`SharedChargedSegment`] (offset-0 staged read) or
    /// inherited from an inner [`SegmentExternalOwner`], enabling zero-copy
    /// adoption into [`RangeCache`] with full backing-allocation accounting.
    backing_capacity: Option<usize>,
}

/// Probes a [`ByteBuffer`] without copying to capture its exact full backing
/// allocation capacity only when a trusted owner ([`SharedChargedSegment`] or
/// an inner [`SegmentExternalOwner`]) guarantees zero hidden leading offset.
fn inspect_byte_buffer_backing(buffer: &ByteBuffer) -> Option<usize> {
    if let Some(shared) = buffer.external_owner::<SharedChargedSegment>() {
        return Some(shared.0.charged_bytes);
    }
    if let Some(owner) = buffer.external_owner::<SegmentExternalOwner>() {
        return owner.backing_capacity;
    }
    None
}

/// Walks through nested [`SegmentExternalOwner`] wrappers on `buf` to locate an
/// underlying [`SharedChargedSegment`] staged by [`RangeCache::prepare_segment_read`].
fn find_charged_segment_backing(mut buf: &ByteBuffer) -> Option<&Arc<ChargedSegmentBacking>> {
    for _ in 0..8 {
        if let Some(shared) = buf.external_owner::<SharedChargedSegment>() {
            return Some(&shared.0);
        }
        let seg_owner = buf.external_owner::<SegmentExternalOwner>()?;
        match &seg_owner.backing {
            SegmentExternalBacking::ByteBuffer(inner) => buf = inner,
            SegmentExternalBacking::Bytes(_) | SegmentExternalBacking::ChargedUnwrapped(_) => {
                return None;
            }
        }
    }
    None
}

impl SegmentExternalOwner {
    /// Wraps a cached [`Bytes`] segment with its warehouse [`StorageOrigin`].
    #[must_use]
    pub(crate) const fn from_bytes(bytes: Bytes, origin: StorageOrigin) -> Self {
        Self {
            backing: SegmentExternalBacking::Bytes(bytes),
            origin,
            identity: None,
            backing_capacity: None,
        }
    }

    /// Wraps a cached [`Bytes`] segment with its warehouse [`StorageOrigin`]
    /// and stable [`SegmentIdentity`].
    #[must_use]
    pub(crate) const fn from_bytes_with_identity(
        bytes: Bytes,
        origin: StorageOrigin,
        identity: SegmentIdentity,
    ) -> Self {
        Self {
            backing: SegmentExternalBacking::Bytes(bytes),
            origin,
            identity: Some(identity),
            backing_capacity: None,
        }
    }

    /// Wraps a host [`ByteBuffer`] read with its warehouse [`StorageOrigin`],
    /// preserving its exact backing allocation capacity for zero-copy
    /// [`RangeCache`] adoption when already backed by a staged
    /// [`SharedChargedSegment`] or inner [`SegmentExternalOwner`].
    #[must_use]
    pub(crate) fn from_byte_buffer(buffer: ByteBuffer, origin: StorageOrigin) -> Self {
        let backing_capacity = inspect_byte_buffer_backing(&buffer);
        Self {
            backing: SegmentExternalBacking::ByteBuffer(buffer),
            origin,
            identity: None,
            backing_capacity,
        }
    }

    /// Wraps a host [`ByteBuffer`] with its warehouse [`StorageOrigin`] and
    /// stable [`SegmentIdentity`], preserving its exact backing allocation
    /// capacity for zero-copy [`RangeCache`] adoption when already backed by a
    /// staged [`SharedChargedSegment`] or inner [`SegmentExternalOwner`].
    #[must_use]
    pub(crate) fn from_byte_buffer_with_identity(
        buffer: ByteBuffer,
        origin: StorageOrigin,
        identity: SegmentIdentity,
    ) -> Self {
        let backing_capacity = inspect_byte_buffer_backing(&buffer);
        Self {
            backing: SegmentExternalBacking::ByteBuffer(buffer),
            origin,
            identity: Some(identity),
            backing_capacity,
        }
    }

    /// Wraps a borrower-pinned [`ChargedEntry<UnwrappedSegment>`] with its
    /// warehouse [`StorageOrigin`] and stable [`SegmentIdentity`], retaining
    /// the cache entry's [`MetadataReservation`] until the last `ByteBuffer`
    /// view drops even after LRU eviction.
    #[must_use]
    pub(crate) const fn from_charged_unwrapped(
        entry: Arc<ChargedEntry<UnwrappedSegment>>,
        origin: StorageOrigin,
        identity: SegmentIdentity,
    ) -> Self {
        Self {
            backing: SegmentExternalBacking::ChargedUnwrapped(entry),
            origin,
            identity: Some(identity),
            backing_capacity: None,
        }
    }

    /// Attaches canonical warehouse [`SegmentIdentity`] to `buffer` in O(1)
    /// without copying bytes, preserving any existing [`StorageOrigin`] and any
    /// underlying reservation owner already attached to `buffer`.
    #[must_use]
    pub(crate) fn tag_buffer(
        buffer: ByteBuffer,
        identity: SegmentIdentity,
        fallback_path_hash: [u8; 32],
    ) -> ByteBuffer {
        if let Some((existing, _)) = buffer_segment_identity(&buffer)
            && existing == identity
        {
            return buffer;
        }
        let align = buffer.alignment();
        let origin = if let Some((path_hash, file_offset)) = buffer_storage_origin(&buffer) {
            StorageOrigin {
                path_hash,
                file_offset,
                base_ptr: buffer.as_ptr().addr(),
                base_len: buffer.len(),
            }
        } else {
            StorageOrigin {
                path_hash: fallback_path_hash,
                file_offset: 0,
                base_ptr: buffer.as_ptr().addr(),
                base_len: buffer.len(),
            }
        };
        ByteBuffer::from_external_owner(
            Self::from_byte_buffer_with_identity(buffer, origin, identity),
            align,
        )
    }
}

impl AsRef<[u8]> for SegmentExternalOwner {
    /// Borrows the immutable backing segment bytes without copying while
    /// preserving the owner allocation and storage provenance.
    fn as_ref(&self) -> &[u8] {
        match &self.backing {
            SegmentExternalBacking::Bytes(bytes) => bytes.as_ref(),
            SegmentExternalBacking::ByteBuffer(buffer) => buffer.as_slice(),
            SegmentExternalBacking::ChargedUnwrapped(entry) => entry.value().bytes.as_slice(),
        }
    }
}

/// Resolved warehouse provenance `(path_hash, file_offset)` for one host
/// buffer slice.
pub(crate) type SegmentOrigin = ([u8; 32], u64);

/// Derives the exact `(SegmentIdentity, relative_offset)` of `buf` in O(1)
/// when `buf` is backed by a [`SegmentExternalOwner`] carrying a
/// [`SegmentIdentity`].
#[must_use]
pub(crate) fn buffer_segment_identity(buf: &ByteBuffer) -> Option<(SegmentIdentity, u64)> {
    let owner = buf.external_owner::<SegmentExternalOwner>()?;
    let identity = owner.identity?;
    let rel = buf.as_ptr().addr().checked_sub(owner.origin.base_ptr)?;
    if rel.checked_add(buf.len())? > owner.origin.base_len {
        return None;
    }
    Some((identity, u64::try_from(rel).ok()?))
}

/// Derives the exact `(path_hash, file_offset)` of `buf` in O(1) when `buf` is
/// backed by a [`SegmentExternalOwner`].
///
/// Returns `None` when `buf` has no [`SegmentExternalOwner`] backing (for
/// example synthetic buffers or buffers copied for realignment) or when `buf`'s
/// address range falls outside the owner's recorded `[base_ptr, base_ptr + base_len]`
/// span.
#[must_use]
pub(crate) fn buffer_storage_origin(buf: &ByteBuffer) -> Option<SegmentOrigin> {
    let owner = buf.external_owner::<SegmentExternalOwner>()?;
    let rel = buf.as_ptr().addr().checked_sub(owner.origin.base_ptr)?;
    if rel.checked_add(buf.len())? > owner.origin.base_len {
        return None;
    }
    let file_offset = owner
        .origin
        .file_offset
        .checked_add(u64::try_from(rel).ok()?)?;
    Some((owner.origin.path_hash, file_offset))
}

/// One cached entry: its bytes, the alignment their start meets, the
/// exact retained backing allocation size charged to the memory ledger,
/// and optional warehouse storage provenance for O(1) downstream keying.
#[derive(Clone)]
struct Entry {
    /// The cached bytes, backed by a charged owner.
    bytes: Bytes,
    /// The byte alignment `bytes` was stored at.
    alignment: usize,
    /// Actual retained backing allocation bytes charged to the memory ledger.
    charged_bytes: usize,
    /// Optional `(path_hash, file_offset)` provenance preserved from the
    /// original warehouse read.
    origin: Option<SegmentOrigin>,
}

/// One cached range backed by a uniquely owned [`BytesMut`] and its charge.
struct ChargedBytesMut {
    /// The cached range bytes.
    bytes: BytesMut,
    /// Ownership of `bytes` on the Oracle memory root.
    _reservation: MetadataReservation,
}

impl AsRef<[u8]> for ChargedBytesMut {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// One cached aligned copy backed by a `Vec<u8>` and its charge.
struct ChargedAlignedVec {
    /// The copied range with optional leading alignment padding.
    bytes: Vec<u8>,
    /// Ownership of `bytes` on the Oracle memory root.
    _reservation: MetadataReservation,
}

impl AsRef<[u8]> for ChargedAlignedVec {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// One aligned Vortex segment buffer paired with its Oracle memory-ledger
/// reservation so active execution and [`RangeCache`] share the same backing
/// allocation and charge lifetime without copying.
struct ChargedSegmentBacking {
    /// The aligned Vortex segment buffer.
    bytes: ByteBuffer,
    /// Actual retained backing allocation bytes charged to the memory ledger.
    charged_bytes: usize,
    /// Owning [`RangeCache`] instance identifier so staged reservations are
    /// only adopted zero-copy by the cache that opened them.
    cache_id: u64,
    /// Ownership of `bytes` on the Oracle memory root.
    _reservation: MetadataReservation,
}

/// Shared owner adapter allowing `Arc<ChargedSegmentBacking>` to back
/// [`bytes::Bytes`] via [`Bytes::from_owner`] and [`ByteBuffer`] via
/// [`ByteBuffer::from_external_owner`].
struct SharedChargedSegment(Arc<ChargedSegmentBacking>);

impl AsRef<[u8]> for SharedChargedSegment {
    fn as_ref(&self) -> &[u8] {
        self.0.bytes.as_slice()
    }
}

/// Global counter assigning unique identifiers to [`RangeCache`] instances.
static NEXT_RANGE_CACHE_ID: AtomicU64 = AtomicU64::new(1);

impl RangeCache {
    /// Builds an empty cache holding at most `limit` bytes of ranges, each
    /// charged to `resources` while it is retained.
    ///
    /// Caches below [`RANGE_CACHE_SHARDING_THRESHOLD_BYTES`] (`2 MiB`) route
    /// all keys to a single LRU shard so small caps evict deterministically;
    /// larger caches fan out across [`RANGE_CACHE_SHARDS`] (`32`) independent
    /// LRU shards.
    pub(crate) fn new(limit: usize, resources: OracleMetadataResources) -> Self {
        let (shard_mask, shard_limit) = if limit < RANGE_CACHE_SHARDING_THRESHOLD_BYTES {
            (0, limit)
        } else {
            (RANGE_CACHE_SHARDS - 1, limit / RANGE_CACHE_SHARDS)
        };
        let shards = Box::new(std::array::from_fn(|_| {
            Mutex::new(RangeShard {
                lru: LruCache::unbounded(),
                used_bytes: 0,
            })
        }));
        Self {
            shards,
            shard_mask,
            shard_limit,
            limit: u64::try_from(limit).unwrap_or(u64::MAX),
            total_bytes: AtomicUsize::new(0),
            resources,
            cache_id: NEXT_RANGE_CACHE_ID.fetch_add(1, AtomicOrdering::Relaxed),
            #[cfg(test)]
            aligned_copy_count: AtomicUsize::new(0),
        }
    }

    /// Returns this cache's configured byte ceiling.
    #[must_use]
    pub(crate) const fn limit_bytes(&self) -> u64 {
        self.limit
    }

    /// Drops every cached range/segment entry synchronously so a test read
    /// barrier observes a real object-store ranged read instead of a warm-cache
    /// hit.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_for_test(&self) {
        let active_shards = self.shard_mask + 1;
        for shard in &self.shards[..active_shards] {
            if let Ok(mut guard) = shard.lock() {
                while let Some((_, entry)) = guard.lru.pop_lru() {
                    guard.used_bytes = guard.used_bytes.saturating_sub(entry.charged_bytes);
                    self.total_bytes
                        .fetch_sub(entry.charged_bytes, AtomicOrdering::AcqRel);
                }
                guard.used_bytes = 0;
            }
        }
    }

    /// Computes the owning shard index for `(path, span)`.
    #[inline]
    fn shard_index(&self, path: &str, span: &Span) -> usize {
        if self.shard_mask == 0 {
            return 0;
        }
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        span.hash(&mut hasher);
        let mask = u64::try_from(self.shard_mask).unwrap_or(0);
        usize::try_from(hasher.finish() & mask).unwrap_or(0)
    }

    /// Looks up `(path, span)` in its owning shard, promoting its LRU recency
    /// on hit.
    fn get_entry(&self, path: &Arc<str>, span: Span) -> Option<Entry> {
        let idx = self.shard_index(path, &span);
        let mut guard = self.shards[idx].lock().ok()?;
        guard.lru.get(&(Arc::clone(path), span)).cloned()
    }

    /// Looks up `(path, span)` in its owning shard without altering LRU
    /// recency.
    fn peek_entry(&self, path: &Arc<str>, span: Span) -> Option<Entry> {
        let idx = self.shard_index(path, &span);
        let guard = self.shards[idx].lock().ok()?;
        guard.lru.peek(&(Arc::clone(path), span)).cloned()
    }

    /// Inserts `(path, span) -> entry` into its owning shard, synchronously
    /// evicting least-recently-used entries to stay within the shard and global
    /// byte ceilings.
    fn insert_entry(&self, path: Arc<str>, span: Span, entry: Entry) {
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let charged_bytes = entry.charged_bytes;
        if limit == 0 || charged_bytes > self.max_entry_bytes() || charged_bytes > limit {
            return;
        }
        let idx = self.shard_index(&path, &span);
        let key = (path, span);
        {
            let Ok(mut guard) = self.shards[idx].lock() else {
                return;
            };
            if let Some(previous) = guard.lru.pop(&key) {
                guard.used_bytes = guard.used_bytes.saturating_sub(previous.charged_bytes);
                self.total_bytes
                    .fetch_sub(previous.charged_bytes, AtomicOrdering::AcqRel);
            }
            while guard.used_bytes.saturating_add(charged_bytes) > self.shard_limit {
                let Some((_, evicted)) = guard.lru.pop_lru() else {
                    break;
                };
                guard.used_bytes = guard.used_bytes.saturating_sub(evicted.charged_bytes);
                self.total_bytes
                    .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
            }
            guard.lru.put(key, entry);
            guard.used_bytes = guard.used_bytes.saturating_add(charged_bytes);
            self.total_bytes
                .fetch_add(charged_bytes, AtomicOrdering::AcqRel);
        }
        if self.shard_mask != 0 && self.total_bytes.load(AtomicOrdering::Acquire) > limit {
            self.evict_other_shards_to_limit(idx, limit);
        }
    }

    /// Evicts least-recently-used entries from shards other than `skip_idx`
    /// (locking one shard at a time) until total retained bytes fit within
    /// `limit` or no other shard has entries left.
    fn evict_other_shards_to_limit(&self, skip_idx: usize, limit: usize) {
        let mut offset = 1usize;
        while self.total_bytes.load(AtomicOrdering::Acquire) > limit {
            let mut evicted_any = false;
            for step in 0..RANGE_CACHE_SHARDS - 1 {
                if self.total_bytes.load(AtomicOrdering::Acquire) <= limit {
                    return;
                }
                let idx = (skip_idx + offset + step) & self.shard_mask;
                if idx == skip_idx {
                    continue;
                }
                if let Ok(mut guard) = self.shards[idx].lock()
                    && let Some((_, evicted)) = guard.lru.pop_lru()
                {
                    guard.used_bytes = guard.used_bytes.saturating_sub(evicted.charged_bytes);
                    self.total_bytes
                        .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
                    evicted_any = true;
                }
            }
            if !evicted_any {
                break;
            }
            offset = (offset + 1) & self.shard_mask;
            if offset == 0 {
                offset = 1;
            }
        }
    }

    /// Returns the total number of cached entries across all active shards.
    #[cfg(test)]
    #[must_use]
    fn entry_count(&self) -> usize {
        let active_shards = self.shard_mask + 1;
        self.shards[..active_shards]
            .iter()
            .map(|shard| shard.lock().map_or(0, |guard| guard.lru.len()))
            .sum()
    }

    /// Returns the total retained backing bytes currently cached across all
    /// shards.
    #[cfg(test)]
    #[must_use]
    fn total_bytes(&self) -> usize {
        self.total_bytes.load(AtomicOrdering::Acquire)
    }

    /// Returns the number of aligned copies performed by
    /// [`Self::insert_aligned_copy`] on this cache.
    #[cfg(test)]
    #[must_use]
    fn aligned_copy_count(&self) -> usize {
        self.aligned_copy_count.load(AtomicOrdering::Acquire)
    }

    /// Synchronously evicts one specific `(path, span)` entry for tests.
    #[cfg(test)]
    fn invalidate_for_test(&self, path: &Path, span: Span) {
        let key: Arc<str> = Arc::from(path.as_ref());
        let idx = self.shard_index(&key, &span);
        if let Ok(mut guard) = self.shards[idx].lock()
            && let Some(evicted) = guard.lru.pop(&(key, span))
        {
            guard.used_bytes = guard.used_bytes.saturating_sub(evicted.charged_bytes);
            self.total_bytes
                .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
        }
    }

    /// Returns the cached bytes of `range` in `path`.
    ///
    /// Each lookup counts in `bifrost_range_cache_hits_total` or
    /// `bifrost_range_cache_misses_total`.
    #[cfg(test)]
    pub(crate) fn get(&self, path: &Path, range: &Range<u64>) -> Option<Bytes> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.lookup(&key, Span::Range(range.clone()))
            .map(|entry| entry.bytes)
    }

    /// Returns the cached bytes of `range` in `path` without recording a cache
    /// hit or miss counter.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn peek(&self, path: &Path, range: &Range<u64>) -> Option<Bytes> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.peek_entry(&key, Span::Range(range.clone()))
            .map(|entry| entry.bytes)
    }

    /// Test convenience wrapper around [`Self::get_segment_arc`] accepting a
    /// [`Path`].
    #[cfg(test)]
    pub(crate) fn get_segment(&self, path: &Path, segment: u32) -> Option<(Bytes, usize)> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.get_segment_arc(&key, segment)
            .map(|(bytes, alignment, _)| (bytes, alignment))
    }

    /// Returns the cached bytes of Vortex segment `segment` in `path`, the
    /// byte alignment they were stored at, and any preserved warehouse
    /// `(path_hash, file_offset)` provenance, counted as a hit or miss in
    /// `bifrost_range_cache_hits_total` / `bifrost_range_cache_misses_total`.
    ///
    /// Accepts a pre-shared `Arc<str>` path so per-segment lookups avoid
    /// allocating a `String` on every hit.
    pub(crate) fn get_segment_arc(
        &self,
        path: &Arc<str>,
        segment: u32,
    ) -> Option<(Bytes, usize, Option<SegmentOrigin>)> {
        self.lookup(path, Span::Segment(segment))
            .map(|entry| (entry.bytes, entry.alignment, entry.origin))
    }

    /// Test convenience wrapper around [`Self::peek_segment_arc`] accepting a
    /// [`Path`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn peek_segment(&self, path: &Path, segment: u32) -> Option<(Bytes, usize)> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.peek_segment_arc(&key, segment)
    }

    /// Returns the cached bytes and alignment of Vortex segment `segment` in
    /// `path` without recording a cache hit or miss counter.
    ///
    /// Used by speculative cache-only probes (such as Bloom filter sizing) that
    /// never fall back to object-store IO on a miss. Accepts a pre-shared
    /// `Arc<str>` path so speculative per-segment probes avoid allocating a
    /// `String`.
    #[must_use]
    pub(crate) fn peek_segment_arc(&self, path: &Arc<str>, segment: u32) -> Option<(Bytes, usize)> {
        self.peek_entry(path, Span::Segment(segment))
            .map(|entry| (entry.bytes, entry.alignment))
    }

    /// Maximum byte size of a single entry admitted to this cache.
    ///
    /// Caps entries at [`MAX_CACHED_RANGE_BYTES`] (`32 MiB`) and, for caches
    /// larger than `4 MiB`, at `limit / 4` so a single multi-megabyte segment
    /// never evicts the entire cache.
    #[inline]
    fn max_entry_bytes(&self) -> usize {
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let proportional = if limit > 4 * 1024 * 1024 {
            limit / 4
        } else {
            limit
        };
        MAX_CACHED_RANGE_BYTES.min(proportional)
    }

    /// Wraps a newly read, uniquely owned Vortex [`ByteBuffer`] in a shared
    /// ledger-charged external owner ([`SharedChargedSegment`]) so the active
    /// scan, any nested [`SegmentExternalOwner`] provenance wrappers, and
    /// [`Self::put_segment_buffer_arc`] can share the exact allocation
    /// zero-copy without a side-table lock.
    ///
    /// Returns `buffer` unchanged when it is empty, exceeds
    /// [`Self::max_entry_bytes`], is already shared,
    /// has oversized spare capacity (`capacity > 2 * len`), is not aligned to
    /// its declared alignment, or cannot be covered by the Oracle memory root.
    #[must_use]
    pub(crate) fn prepare_segment_read(&self, buffer: ByteBuffer) -> ByteBuffer {
        let len = buffer.len();
        let max_entry = self.max_entry_bytes();
        if len == 0 || len > max_entry {
            return buffer;
        }
        let alignment = buffer.alignment();
        let align_bytes = usize::from(alignment).max(1);
        match buffer.try_into_mut() {
            Ok(mut_buf)
                if mut_buf.as_ptr().align_offset(align_bytes) == 0
                    && mut_buf.capacity() <= len.saturating_mul(2)
                    && mut_buf.capacity() <= max_entry =>
            {
                let charge = mut_buf.capacity();
                let Ok(reservation) = self.resources.try_reserve_metadata(charge) else {
                    return mut_buf.freeze();
                };
                let frozen = mut_buf.freeze();
                let owner = Arc::new(ChargedSegmentBacking {
                    bytes: frozen,
                    charged_bytes: charge,
                    cache_id: self.cache_id,
                    _reservation: reservation,
                });
                ByteBuffer::from_external_owner(SharedChargedSegment(owner), alignment)
            }
            Ok(mut_buf) => mut_buf.freeze(),
            Err(shared) => shared,
        }
    }

    /// Returns `true` when `(path, segment)` is already resident with matching
    /// byte length and alignment at least `alignment`, opportunistically
    /// backfilling missing [`SegmentOrigin`] provenance in place so duplicate
    /// segment insertions never copy or churn reservations.
    fn has_compatible_segment_entry(
        &self,
        path: &Arc<str>,
        segment: u32,
        len: usize,
        alignment: usize,
        origin: Option<SegmentOrigin>,
    ) -> bool {
        let span = Span::Segment(segment);
        let idx = self.shard_index(path, &span);
        let Ok(mut guard) = self.shards[idx].lock() else {
            return false;
        };
        if let Some(existing) = guard.lru.get_mut(&(Arc::clone(path), span))
            && existing.bytes.len() == len
            && existing.alignment >= alignment
            && existing.bytes.as_ptr().align_offset(alignment) == 0
        {
            if existing.origin.is_none() && origin.is_some() {
                existing.origin = origin;
            }
            return true;
        }
        false
    }

    /// Caches `buffer` as Vortex segment `segment` of `path`, transferring
    /// ownership without copying when `buffer` was staged by
    /// [`Self::prepare_segment_read`] or is uniquely owned (including when
    /// wrapped in [`SegmentExternalOwner`]), aligned to its declared alignment,
    /// and its backing capacity is within `2 * len`, [`MAX_CACHED_RANGE_BYTES`],
    /// and [`Self::limit_bytes`].
    ///
    /// Shared slices with oversized parent backing or incompatible alignment
    /// are copied at most once into an exact-sized aligned allocation so a
    /// small segment never pins a larger read. Segments above
    /// [`MAX_CACHED_RANGE_BYTES`] or [`Self::limit_bytes`] are skipped without
    /// allocating; memory refusals count in
    /// `bifrost_range_cache_refusals_total`.
    #[cfg(test)]
    pub(crate) fn put_segment_buffer(&self, path: &Path, segment: u32, buffer: ByteBuffer) {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.put_segment_buffer_arc(&key, segment, buffer);
    }

    /// Like `put_segment_buffer`, accepting a pre-shared `Arc<str>` path so
    /// segment admission avoids cloning `Path` per segment.
    pub(crate) fn put_segment_buffer_arc(&self, path: &Arc<str>, segment: u32, buffer: ByteBuffer) {
        let alignment = usize::from(buffer.alignment()).max(1);
        self.put_segment_buffer_with_alignment(path, segment, buffer, alignment);
    }

    /// Admits `buffer` as Vortex segment `segment` of `path` requiring at least
    /// `alignment`-byte pointer alignment, adopting zero-copy whenever
    /// ownership, backing capacity, and alignment allow, and falling back to at
    /// most one [`Self::insert_aligned_copy`] otherwise.
    fn put_segment_buffer_with_alignment(
        &self,
        path: &Arc<str>,
        segment: u32,
        buffer: ByteBuffer,
        alignment: usize,
    ) {
        let len = buffer.len();
        let max_entry = self.max_entry_bytes();
        if len > max_entry {
            return;
        }
        let seg_origin = buffer_storage_origin(&buffer);
        let alignment = alignment.max(1);
        if self.has_compatible_segment_entry(path, segment, len, alignment, seg_origin) {
            return;
        }
        if let Some(owner) = find_charged_segment_backing(&buffer)
            && owner.cache_id == self.cache_id
            && let Some(rel) = buffer
                .as_ptr()
                .addr()
                .checked_sub(owner.bytes.as_ptr().addr())
            && rel
                .checked_add(len)
                .is_some_and(|end| end <= owner.bytes.len())
            && buffer.as_ptr().align_offset(alignment) == 0
            && owner.charged_bytes <= len.saturating_mul(2)
            && owner.charged_bytes <= max_entry
        {
            let charged_bytes = owner.charged_bytes;
            let cached =
                Bytes::from_owner(SharedChargedSegment(Arc::clone(owner))).slice(rel..rel + len);
            self.insert_entry(
                Arc::clone(path),
                Span::Segment(segment),
                Entry {
                    bytes: cached,
                    alignment,
                    charged_bytes,
                    origin: seg_origin,
                },
            );
            return;
        }
        if let Some(seg_owner) = buffer.external_owner::<SegmentExternalOwner>()
            && let Some(charge) = seg_owner.backing_capacity
            && charge >= len
            && charge <= len.saturating_mul(2)
            && charge <= max_entry
            && buffer.as_ptr().align_offset(alignment) == 0
        {
            let Ok(reservation) = self.resources.try_reserve_metadata(charge) else {
                metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
                return;
            };
            let owner = Arc::new(ChargedSegmentBacking {
                bytes: buffer,
                charged_bytes: charge,
                cache_id: self.cache_id,
                _reservation: reservation,
            });
            let cached = Bytes::from_owner(SharedChargedSegment(owner));
            self.insert_entry(
                Arc::clone(path),
                Span::Segment(segment),
                Entry {
                    bytes: cached,
                    alignment,
                    charged_bytes: charge,
                    origin: seg_origin,
                },
            );
            return;
        }
        match buffer.try_into_mut() {
            Ok(mut_buf)
                if mut_buf.as_ptr().align_offset(alignment) == 0
                    && mut_buf.capacity() <= len.saturating_mul(2)
                    && mut_buf.capacity() <= max_entry =>
            {
                let charge = mut_buf.capacity();
                let Ok(reservation) = self.resources.try_reserve_metadata(charge) else {
                    metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
                    return;
                };
                let frozen = mut_buf.freeze();
                let owner = Arc::new(ChargedSegmentBacking {
                    bytes: frozen,
                    charged_bytes: charge,
                    cache_id: self.cache_id,
                    _reservation: reservation,
                });
                let cached = Bytes::from_owner(SharedChargedSegment(owner));
                self.insert_entry(
                    Arc::clone(path),
                    Span::Segment(segment),
                    Entry {
                        bytes: cached,
                        alignment,
                        charged_bytes: charge,
                        origin: seg_origin,
                    },
                );
            }
            Ok(mut_buf) => {
                self.insert_aligned_copy(
                    path,
                    Span::Segment(segment),
                    mut_buf.as_slice(),
                    alignment,
                    seg_origin,
                );
            }
            Err(shared_buf) => {
                let bytes = shared_buf.into_bytes();
                match bytes.try_into_mut() {
                    Ok(mut_bytes)
                        if mut_bytes.as_ptr().align_offset(alignment) == 0
                            && mut_bytes.capacity() <= len.saturating_mul(2)
                            && mut_bytes.capacity() <= max_entry =>
                    {
                        let charge = mut_bytes.capacity();
                        let Ok(reservation) = self.resources.try_reserve_metadata(charge) else {
                            metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
                            return;
                        };
                        let cached = Bytes::from_owner(ChargedBytesMut {
                            bytes: mut_bytes,
                            _reservation: reservation,
                        });
                        self.insert_entry(
                            Arc::clone(path),
                            Span::Segment(segment),
                            Entry {
                                bytes: cached,
                                alignment,
                                charged_bytes: charge,
                                origin: seg_origin,
                            },
                        );
                    }
                    Ok(mut_bytes) => {
                        self.insert_aligned_copy(
                            path,
                            Span::Segment(segment),
                            mut_bytes.as_ref(),
                            alignment,
                            seg_origin,
                        );
                    }
                    Err(shared_bytes) => {
                        self.insert_aligned_copy(
                            path,
                            Span::Segment(segment),
                            shared_bytes.as_ref(),
                            alignment,
                            seg_origin,
                        );
                    }
                }
            }
        }
    }

    /// Caches a charged copy of `bytes` as Vortex segment `segment` of
    /// `path`, its start aligned to `alignment` bytes so a hit is served
    /// without another copy.
    #[cfg(test)]
    pub(crate) fn put_segment(&self, path: &Path, segment: u32, bytes: &[u8], alignment: usize) {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.insert_aligned_copy(&key, Span::Segment(segment), bytes, alignment, None);
    }

    /// Looks up one entry, counting the hit or miss.
    fn lookup(&self, path: &Arc<str>, span: Span) -> Option<Entry> {
        let entry = self.get_entry(path, span);
        let counter = if entry.is_some() {
            "bifrost_range_cache_hits_total"
        } else {
            "bifrost_range_cache_misses_total"
        };
        metrics::counter!(counter).increment(1);
        entry
    }

    /// Caches `bytes` as `range` of `path` and returns the shared handle.
    #[cfg(test)]
    pub(crate) fn put(&self, path: &Path, range: Range<u64>, bytes: Bytes) -> Bytes {
        let max_entry = self.max_entry_bytes();
        if bytes.len() > max_entry {
            return bytes;
        }
        let (backing, reservation) = match bytes.try_into_mut() {
            Ok(mut_bytes)
                if mut_bytes.capacity() <= mut_bytes.len().saturating_mul(2)
                    && mut_bytes.capacity() <= max_entry =>
            {
                let charge = mut_bytes.capacity();
                let Ok(reservation) = self.resources.try_reserve_metadata(charge) else {
                    metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
                    return mut_bytes.freeze();
                };
                (mut_bytes, reservation)
            }
            Ok(mut_bytes) => {
                let exact = BytesMut::from(mut_bytes.as_ref());
                let Ok(reservation) = self.resources.try_reserve_metadata(exact.capacity()) else {
                    metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
                    return mut_bytes.freeze();
                };
                (exact, reservation)
            }
            Err(shared) => {
                let exact = BytesMut::from(shared.as_ref());
                let Ok(reservation) = self.resources.try_reserve_metadata(exact.capacity()) else {
                    metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
                    return shared;
                };
                (exact, reservation)
            }
        };
        let charged_bytes = backing.capacity();
        let charged = ChargedBytesMut {
            bytes: backing,
            _reservation: reservation,
        };
        let cached = Bytes::from_owner(charged);
        self.insert_entry(
            Arc::from(path.as_ref()),
            Span::Range(range),
            Entry {
                bytes: cached.clone(),
                alignment: 1,
                charged_bytes,
                origin: None,
            },
        );
        cached
    }

    /// Caches a charged copy of `bytes` starting at an `alignment`-byte
    /// boundary; the padding that alignment needs is charged with it.
    fn insert_aligned_copy(
        &self,
        path: &Arc<str>,
        span: Span,
        bytes: &[u8],
        alignment: usize,
        origin: Option<SegmentOrigin>,
    ) {
        let max_entry = self.max_entry_bytes();
        if bytes.len() > max_entry {
            return;
        }
        let alignment = alignment.max(1);
        let padded = bytes.len().saturating_add(alignment.saturating_sub(1));
        if padded > max_entry {
            return;
        }
        let Ok(reservation) = self.resources.try_reserve_metadata(padded) else {
            metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
            return;
        };
        #[cfg(test)]
        self.aligned_copy_count.fetch_add(1, AtomicOrdering::AcqRel);
        let mut copy: Vec<u8> = Vec::with_capacity(padded);
        let start = copy.as_ptr().align_offset(alignment);
        copy.resize(start, 0);
        copy.extend_from_slice(bytes);
        let charged_bytes = copy.capacity();
        let charged = ChargedAlignedVec {
            bytes: copy,
            _reservation: reservation,
        };
        let bytes = Bytes::from_owner(charged).slice(start..start + bytes.len());
        self.insert_entry(
            Arc::clone(path),
            span,
            Entry {
                bytes,
                alignment,
                charged_bytes,
                origin,
            },
        );
    }
}

impl std::fmt::Debug for RangeCache {
    /// Shows the cache's size and byte ceiling, never its bytes.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active_shards = self.shard_mask + 1;
        let entries: usize = self.shards[..active_shards]
            .iter()
            .map(|shard| shard.lock().map_or(0, |guard| guard.lru.len()))
            .sum();
        formatter
            .debug_struct("RangeCache")
            .field("entries", &entries)
            .field("bytes", &self.total_bytes.load(AtomicOrdering::Relaxed))
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

/// Default upper bound for [`DecodedOnPairCache`] (`4.5 GiB` on large pods).
///
/// Actual cache ceiling is `min(managed_memory_bytes / 6, MAX_DECODED_ONPAIR_CACHE_BYTES)`
/// (when `data_cache_bytes > 0`) so a 32 GiB pod (`managed = 31 GiB`) reaches the
/// full `4.5 GiB` ceiling without being clamped by `data_cache_bytes` (`3.875 GiB`),
/// smaller pods scale proportionally, and every cached entry stays dynamically
/// charged to [`OracleMetadataResources`].
pub(crate) const MAX_DECODED_ONPAIR_CACHE_BYTES: usize = 9 * 512 * 1024 * 1024;

/// Number of independent LRU shards in [`DecodedOnPairCache`] to eliminate lock
/// contention across parallel scan/ingest workers.
const DECODED_ONPAIR_SHARDS: usize = 32;

/// Maximum Vortex array tree nodes inspected when building a [`DecodedOnPairKey`].
const MAX_ONPAIR_KEY_NODES: usize = 64;

/// Maximum host buffer handles hashed by one [`DecodedOnPairKey`].
const MAX_ONPAIR_KEY_BUFFERS: usize = 32;

/// Explicit representation discriminator stored in [`DecodedOnPairKey`] so
/// compressed [`CompressedOnPairDict`] entries and canonical decoded
/// [`VarBinViewArray`] entries for the same source array never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
enum DecodedDictRepr {
    /// Unpacked compressed [`CompressedOnPairDict`] (for token-domain `OnPair`
    /// evaluation such as `Q28` `Referer` prefix extraction, `LIKE`, and
    /// `SingleCompressed`).
    Compressed = 1,
    /// Canonical decoded [`VarBinViewArray`] (for heterogeneous `OnPair`/`FSST`
    /// dictionaries in `GROUP BY`, `COUNT(DISTINCT)`, and `MIN`/`MAX`).
    Decoded = 2,
}

/// Content- and storage-provenance-addressed key identifying an immutable
/// host-resident string dictionary array and its cached representation.
///
/// The 32-byte BLAKE3 digest encodes the canonical tree structure, audited
/// encoding metadata, and either O(1) tenant-isolated warehouse [`StorageOrigin`]
/// `(path_hash, file_offset, len)` or raw buffer bytes. Pairing the digest with
/// [`DecodedDictRepr`] guarantees compressed and decoded entries never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DecodedOnPairKey {
    /// 32-byte BLAKE3 digest over the source Vortex array's identity.
    digest: [u8; 32],
    /// Explicit representation discriminator (`Compressed = 1`, `Decoded = 2`).
    repr: DecodedDictRepr,
}

/// Estimated per-entry `LruCache` node overhead (linked-list pointers + map bucket).
const LRU_NODE_OVERHEAD_BYTES: usize = 64;

/// Cache-owned structural overhead (excluding payload bytes) for one
/// [`DecodedOnPairEntry`].
const ENTRY_STRUCTURAL_BYTES: usize =
    size_of::<DecodedOnPairKey>() + size_of::<DecodedOnPairEntry>() + LRU_NODE_OVERHEAD_BYTES;

/// Records a retained host allocation span `(ptr, size)` into `seen_allocs`,
/// deduplicating identical or subsumed spans so shared backing buffers or
/// overlapping slices are neither double-counted nor undercounted.
fn record_retained_span(seen_allocs: &mut Vec<(usize, usize)>, ptr: usize, size: usize) {
    if size == 0 {
        return;
    }
    let end = ptr.saturating_add(size);
    for &(existing_ptr, existing_size) in seen_allocs.iter() {
        let existing_end = existing_ptr.saturating_add(existing_size);
        if existing_ptr <= ptr && end <= existing_end {
            return;
        }
    }
    seen_allocs.retain(|&(existing_ptr, existing_size)| {
        let existing_end = existing_ptr.saturating_add(existing_size);
        !(ptr <= existing_ptr && existing_end <= end)
    });
    seen_allocs.push((ptr, size));
}

/// Compacts a host [`ByteBuffer`] into a tight allocation of exact known size
/// (unless it is backed by a [`SegmentExternalOwner`], which stays zero-copy
/// with its full `(base_ptr, base_len)` recorded), recording its exact retained
/// backing span into `seen_allocs`.
///
/// Compacting non-segment host buffers drops hidden parent slices, nonzero
/// slice prefixes, shared-buffer retention, and decoder trailing padding so the
/// recorded byte count is guaranteed to equal actual retained host memory.
fn compact_and_record_byte_buffer(
    buf: ByteBuffer,
    seen_allocs: &mut Vec<(usize, usize)>,
) -> ByteBuffer {
    if let Some(owner) = buf.external_owner::<SegmentExternalOwner>() {
        record_retained_span(seen_allocs, owner.origin.base_ptr, owner.origin.base_len);
        return buf;
    }
    let alignment = buf.alignment();
    if buf.is_empty() {
        return ByteBuffer::empty_aligned(alignment);
    }
    let mut mut_buf = vortex::buffer::ByteBufferMut::with_capacity_aligned(buf.len(), alignment);
    mut_buf.extend_from_slice(buf.as_slice());
    let ptr = mut_buf.as_ptr().addr();
    let cap = mut_buf.capacity();
    let compacted = mut_buf.freeze();
    record_retained_span(seen_allocs, ptr, cap);
    compacted
}

/// Compacts and measures one [`BufferHandle`], returning the resulting handle
/// and any non-host byte count.
fn compact_and_record_buffer_handle(
    handle: BufferHandle,
    seen_allocs: &mut Vec<(usize, usize)>,
) -> (BufferHandle, usize) {
    if !handle.is_on_host() {
        let len = handle.len();
        return (handle, len);
    }
    let compacted = compact_and_record_byte_buffer(handle.unwrap_host(), seen_allocs);
    (BufferHandle::new_host(compacted), 0)
}

/// Compacts non-segment host buffers of `values` into tight allocations of
/// exact known size and measures the full retained backing-allocation memory in
/// bytes.
///
/// Accounts for:
/// - `views` backing allocation (compacted to exact tight size, or full
///   [`SegmentExternalOwner`] backing when segment-backed);
/// - every deduplicated data payload buffer's exact retained allocation (plus
///   the `Arc<[BufferHandle]>` handle slice);
/// - validity buffer backing allocation when present (compacted when not
///   segment-backed); and
/// - fixed [`VarBinViewArray`] struct overhead.
#[must_use]
pub(crate) fn measure_varbinview_retained_bytes(
    values: VarBinViewArray,
) -> (VarBinViewArray, usize) {
    let row_count = values.len();
    let mut parts = values.into_data_parts();
    let mut seen_allocs: Vec<(usize, usize)> = Vec::with_capacity(parts.buffers.len() + 2);
    let (views, mut non_host_bytes) =
        compact_and_record_buffer_handle(parts.views, &mut seen_allocs);
    parts.views = views;

    let handle_slice_bytes = parts
        .buffers
        .len()
        .saturating_mul(size_of::<BufferHandle>());
    if let Some(slice) = Arc::get_mut(&mut parts.buffers) {
        for handle in slice.iter_mut() {
            let placeholder = BufferHandle::new_host(ByteBuffer::empty());
            let owned = std::mem::replace(handle, placeholder);
            let (compacted, non_host) = compact_and_record_buffer_handle(owned, &mut seen_allocs);
            *handle = compacted;
            non_host_bytes = non_host_bytes.saturating_add(non_host);
        }
    } else {
        let mut compacted_handles = Vec::with_capacity(parts.buffers.len());
        for handle in parts.buffers.iter() {
            let (compacted, non_host) =
                compact_and_record_buffer_handle(handle.clone(), &mut seen_allocs);
            compacted_handles.push(compacted);
            non_host_bytes = non_host_bytes.saturating_add(non_host);
        }
        parts.buffers = Arc::from(compacted_handles);
    }

    let extra_validity_bytes = match parts.validity {
        Validity::NonNullable | Validity::AllValid | Validity::AllInvalid => 0,
        Validity::Array(arr) => {
            if let Some(bool_arr) = arr.as_opt::<Bool>() {
                let (bit_offset, bit_len, raw_buf) = bool_arr.to_bit_buffer().into_inner();
                let compacted_buf = compact_and_record_byte_buffer(raw_buf, &mut seen_allocs);
                let compacted_bits =
                    vortex::buffer::BitBuffer::new_with_offset(compacted_buf, bit_len, bit_offset);
                let rebuilt_bool =
                    vortex::array::arrays::BoolArray::new(compacted_bits, Validity::NonNullable);
                parts.validity =
                    Validity::Array(vortex::array::IntoArray::into_array(rebuilt_bool));
                0
            } else {
                let min_bitmap = row_count.div_ceil(8);
                let bytes = usize::try_from(arr.nbytes())
                    .unwrap_or(min_bitmap)
                    .max(min_bitmap);
                parts.validity = Validity::Array(arr);
                bytes
            }
        }
    };

    let host_bytes: usize = seen_allocs
        .iter()
        .map(|&(_, size)| size)
        .fold(0usize, usize::saturating_add);
    let total = size_of::<VarBinViewArray>()
        .saturating_add(host_bytes)
        .saturating_add(non_host_bytes)
        .saturating_add(handle_slice_bytes)
        .saturating_add(extra_validity_bytes);

    let rebuilt =
        VarBinViewArray::new_handle(parts.views, parts.buffers, parts.dtype, parts.validity);
    (rebuilt, total)
}

/// Internal dictionary representation stored in [`CachedDecodedVarBinView`].
enum DecodedDictBacking {
    /// Legacy canonical `VarBinViewArray` decoded from `OnPair`/`FSST` or test data.
    VarBinView(VarBinViewArray),
    /// Direct contiguous [`FlatDict`] (cache-resident or query-charged),
    /// lazily viewed as `VarBinViewArray` only for fallback/legacy callers.
    Flat {
        flat: RetainedFlatDict,
        lazy_vbv: OnceLock<VarBinViewArray>,
    },
}

/// Lazily computed canonical per-entry 64-bit hashes for a cache-resident
/// `VarBinView` dictionary, paired with its optional Oracle metadata-memory
/// reservation.
struct CachedVarBinViewHashes {
    /// Canonical `LocalByteHasher::with_seed(BYTE_HASHER_SEED)` hash per entry.
    hashes: Box<[u64]>,
    /// Optional Oracle metadata-memory reservation released when the owning
    /// [`CachedDecodedVarBinView`] drops.
    _reservation: Option<MetadataReservation>,
}

/// Computes canonical per-entry 64-bit hashes for a [`VarBinViewArray`] using
/// `LocalByteHasher::with_seed(BYTE_HASHER_SEED)` without per-entry
/// `ByteBuffer` clones.
///
/// Consults `validity` before dereferencing any view so `NULL` slots never
/// touch potentially uninitialized or out-of-range buffer references (storing
/// positional `0_u64` entries instead). Uses checked buffer/range indexing for
/// valid entries, returning `None` if any valid view is out of bounds.
///
/// Returns `Some((hashes, valid_hashed_count))` on success.
#[must_use]
fn compute_varbinview_entry_hashes(
    array: &VarBinViewArray,
    validity: &Mask,
) -> Option<(Box<[u64]>, usize)> {
    let views = array.views();
    if matches!(validity, Mask::AllFalse(_)) {
        return Some((vec![0_u64; views.len()].into_boxed_slice(), 0));
    }
    let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
    );
    let all_valid = matches!(validity, Mask::AllTrue(_));
    let buffers: Vec<&[u8]> = (0..array.data_buffers().len())
        .map(|idx| array.buffer(idx).as_slice())
        .collect();
    let mut hashes = Vec::with_capacity(views.len());
    let mut computed_valid = 0_usize;
    for (idx, view) in views.iter().enumerate() {
        if !all_valid && !validity.value(idx) {
            hashes.push(0_u64);
            continue;
        }
        let slice: &[u8] = if view.is_inlined() {
            view.as_inlined().value()
        } else {
            let vref = view.as_view();
            let buf = buffers.get(vref.buffer_index as usize)?;
            buf.get(vref.as_range())?
        };
        hashes.push(hasher.hash_bytes(slice));
        computed_valid = computed_valid.saturating_add(1);
    }
    Some((hashes.into_boxed_slice(), computed_valid))
}

/// Owned, immutable canonical decoded dictionary paired with its full
/// retained-memory byte size and optional [`DecodedOnPairCache`]
/// [`MetadataReservation`] or borrower-pinned [`FlatDict`] reservation.
pub(crate) struct CachedDecodedVarBinView {
    /// Underlying decoded storage (`VarBinViewArray` or `FlatDict`).
    backing: DecodedDictBacking,
    /// Full retained backing-allocation bytes of this dictionary.
    retained_bytes: usize,
    /// Optional Oracle metadata-memory reservation owned by this `Arc`.
    cache_reservation: Option<MetadataReservation>,
    /// Cache key in [`DecodedOnPairCache`] when this `VarBinView` entry is
    /// cache-resident, used to charge lazy [`Self::vbv_entry_hashes`] against
    /// the owning shard's byte budget and eviction accounting.
    cache_key: Option<DecodedOnPairKey>,
    /// Lazily computed per-entry 64-bit hashes for cache-resident
    /// `DecodedDictBacking::VarBinView` entries.
    vbv_entry_hashes: OnceLock<CachedVarBinViewHashes>,
}

impl CachedDecodedVarBinView {
    /// Wraps an uncached [`VarBinViewArray`], measuring its full retained
    /// backing-allocation bytes.
    #[must_use]
    pub(crate) fn new_uncached(array: VarBinViewArray) -> Self {
        let (array, retained_bytes) = measure_varbinview_retained_bytes(array);
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation: None,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Wraps an uncached [`VarBinViewArray`] with an explicit byte estimate
    /// (used only by unit tests exercising custom decode closures).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new_uncached_with_bytes(
        array: VarBinViewArray,
        retained_bytes: usize,
    ) -> Self {
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation: None,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Wraps a measured [`VarBinViewArray`] with an optional cache reservation
    /// for an uncached/refused entry.
    #[must_use]
    const fn with_reservation(
        array: VarBinViewArray,
        retained_bytes: usize,
        cache_reservation: Option<MetadataReservation>,
    ) -> Self {
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Wraps a measured [`VarBinViewArray`] admitted to [`DecodedOnPairCache`]
    /// under `cache_key` so lazy per-entry hashes are accounted against the
    /// owning shard's byte ceiling, `total_bytes`, and eviction budget.
    #[must_use]
    const fn with_cache_entry(
        array: VarBinViewArray,
        retained_bytes: usize,
        cache_reservation: Option<MetadataReservation>,
        cache_key: DecodedOnPairKey,
    ) -> Self {
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation,
            cache_key: Some(cache_key),
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Constructs a [`CachedDecodedVarBinView`] backed directly by a
    /// borrower-pinned [`ChargedEntry<FlatDict>`] from [`ImmutableFileCache`]
    /// with zero `VarBinViewArray::from_iter_str` copies.
    #[must_use]
    fn from_charged_flat_dict(entry: Arc<ChargedEntry<FlatDict>>) -> Self {
        Self::from_retained_flat_dict(RetainedFlatDict::Cached(entry))
    }

    /// Constructs a [`CachedDecodedVarBinView`] directly over a
    /// [`RetainedFlatDict`] (cached or refused, all-valid or nullable) without
    /// rebuilding `VarBinViewArray`.
    #[must_use]
    pub(crate) fn from_retained_flat_dict(flat: RetainedFlatDict) -> Self {
        let retained_bytes = flat.retained_bytes();
        Self {
            backing: DecodedDictBacking::Flat {
                flat,
                lazy_vbv: OnceLock::new(),
            },
            retained_bytes,
            cache_reservation: None,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Returns the number of dictionary entries.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => arr.len(),
            DecodedDictBacking::Flat { flat, .. } => flat.flat().len(),
        }
    }

    /// Returns the raw UTF-8/binary bytes for dictionary entry `idx` without
    /// allocating or copying. NULL entries return an empty slice without
    /// dereferencing payload bytes.
    ///
    /// # Panics
    ///
    /// Panics if `idx` is out of bounds for the underlying dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn bytes_at(&self, idx: usize) -> &[u8] {
        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => {
                crate::oracle::vortex_engine::german_str::varbinview_bytes_at(arr, idx)
            }
            DecodedDictBacking::Flat { flat, .. } => {
                assert!(
                    idx < flat.flat().len(),
                    "dictionary index {idx} out of FlatDict bounds ({})",
                    flat.flat().len()
                );
                let code = u32::try_from(idx).expect("dictionary index fits in u32");
                flat.get_bytes(code).unwrap_or(&[])
            }
        }
    }

    /// Resolves the Vortex [`Mask`] validity for all entries in this dictionary.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading validity fails.
    pub(crate) fn validity_mask(&self, ctx: &mut ExecutionCtx) -> DataFusionResult<Mask> {
        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => arr
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .execute_mask(arr.len(), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e))),
            DecodedDictBacking::Flat { flat, .. } => Ok(flat.validity_mask()),
        }
    }

    /// Estimates the newly allocated Arrow buffer bytes required by
    /// [`Self::to_arrow_array`] for `expected_dt` (excluding shared [`FlatDict`]
    /// payload/offsets already charged at [`ImmutableFileCache`]).
    ///
    /// - Zero-copy `Utf8`/`Binary` over a `FlatDict` whose offsets fit `i32`
    ///   allocates `0` new bytes.
    /// - `Utf8View`/`BinaryView` over a `FlatDict` delegates to Vortex
    ///   `varbin_to_canonical`, allocating one 16-byte `BinaryView` descriptor
    ///   per dictionary entry (`len * 16`) while borrowing the underlying
    ///   string payload.
    /// - Other target types require an Arrow cast allocating the full output.
    #[must_use]
    pub(crate) fn arrow_allocation_bytes(&self, expected_dt: &DataType) -> usize {
        match &self.backing {
            DecodedDictBacking::Flat { flat, .. } => {
                let f = flat.flat();
                if matches!(expected_dt, DataType::Utf8 | DataType::Binary)
                    && i32::try_from(f.offsets.last().copied().unwrap_or(0)).is_ok()
                {
                    0
                } else if matches!(expected_dt, DataType::Utf8View | DataType::BinaryView) {
                    f.len().saturating_mul(std::mem::size_of::<u128>())
                } else {
                    f.retained_bytes()
                }
            }
            DecodedDictBacking::VarBinView(arr) => {
                if matches!(expected_dt, DataType::Utf8View | DataType::BinaryView) {
                    0
                } else {
                    usize::try_from(arr.nbytes()).unwrap_or(0)
                }
            }
        }
    }

    /// Exports this dictionary to an Arrow array matching `expected_dt`, sharing
    /// [`FlatDict`] offsets/bytes zero-copy when `expected_dt` is `Utf8` or
    /// `Binary` (`did_cast = false` when zero-copy over charged `FlatDict`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Arrow conversion or casting fails.
    pub(crate) fn to_arrow_array(
        &self,
        expected_dt: &DataType,
        expected_field: &Field,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(ArrowArrayRef, bool)> {
        match &self.backing {
            DecodedDictBacking::Flat { flat, .. } => {
                let f = flat.flat();
                if matches!(expected_dt, DataType::Utf8 | DataType::Binary)
                    && i32::try_from(f.offsets.last().copied().unwrap_or(0)).is_ok()
                {
                    let offsets_raw = arrow::buffer::Buffer::from(Bytes::from_owner(
                        f.offsets.clone().into_byte_buffer(),
                    ));
                    let offsets_scalar =
                        arrow::buffer::ScalarBuffer::<i32>::new(offsets_raw, 0, f.offsets.len());
                    let offsets = arrow::buffer::OffsetBuffer::new(offsets_scalar);
                    let values_buf = arrow::buffer::Buffer::from(Bytes::from_owner(
                        FlatDictBytesOwner(flat.clone()),
                    ));
                    let nulls = flat.validity().map(|bits| {
                        let raw =
                            arrow::buffer::Buffer::from(Bytes::from_owner(bits.inner().clone()));
                        arrow::buffer::NullBuffer::new(arrow::buffer::BooleanBuffer::new(
                            raw,
                            bits.offset(),
                            bits.len(),
                        ))
                    });
                    let arr: ArrowArrayRef = match expected_dt {
                        DataType::Utf8 => {
                            Arc::new(arrow::array::StringArray::new(offsets, values_buf, nulls))
                        }
                        DataType::Binary => {
                            Arc::new(arrow::array::BinaryArray::new(offsets, values_buf, nulls))
                        }
                        _ => unreachable!(),
                    };
                    return Ok((arr, false));
                }
                let nullability = if expected_field.is_nullable() || flat.has_nulls() {
                    Nullability::Nullable
                } else {
                    Nullability::NonNullable
                };
                let is_binary = f.is_binary
                    || matches!(
                        expected_dt,
                        DataType::Binary | DataType::BinaryView | DataType::LargeBinary
                    );
                let vx_dtype = if is_binary {
                    DType::Binary(nullability)
                } else {
                    DType::Utf8(nullability)
                };
                let vx_arr = varbin_array_from_retained_flat_dict(flat.clone(), vx_dtype);
                let arr = vx_arr
                    .execute_arrow(Some(expected_field), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if arr.data_type() == expected_dt {
                    Ok((arr, false))
                } else {
                    let casted = arrow::compute::cast(&arr, expected_dt)
                        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
                    Ok((casted, true))
                }
            }
            DecodedDictBacking::VarBinView(arr) => {
                let arrow_vals = arr
                    .clone()
                    .into_array()
                    .execute_arrow(Some(expected_field), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if arrow_vals.data_type() == expected_dt {
                    Ok((arrow_vals, false))
                } else {
                    let casted = arrow::compute::cast(&arrow_vals, expected_dt)
                        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
                    Ok((casted, true))
                }
            }
        }
    }

    /// Returns a [`VarBinViewArray`] view, materializing zero-copy views over
    /// `bytes` once if this dictionary is backed directly by [`FlatDict`].
    ///
    /// # Panics
    ///
    /// Panics if `VarBinArray` canonicalization fails on an already-validated
    /// [`FlatDict`], which cannot happen.
    #[must_use]
    pub(crate) fn array(&self) -> &VarBinViewArray {
        use vortex::array::VortexSessionExecute as _;

        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => arr,
            DecodedDictBacking::Flat { flat, lazy_vbv } => lazy_vbv.get_or_init(|| {
                let nullability = if flat.has_nulls() {
                    Nullability::Nullable
                } else {
                    Nullability::NonNullable
                };
                let vx_dtype = if flat.flat().is_binary {
                    DType::Binary(nullability)
                } else {
                    DType::Utf8(nullability)
                };
                let vx_arr = varbin_array_from_retained_flat_dict(flat.clone(), vx_dtype);
                let session = vortex::session::VortexSession::empty();
                let mut ctx = session.create_execution_ctx();
                vx_arr
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("VarBinArray from validated FlatDict canonicalizes cleanly")
            }),
        }
    }

    /// Returns the borrower-pinned [`FlatDict`] cache entry when backed by
    /// [`ImmutableFileCache`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn flat_dict(&self) -> Option<&Arc<ChargedEntry<FlatDict>>> {
        match &self.backing {
            DecodedDictBacking::VarBinView(_) => None,
            DecodedDictBacking::Flat { flat, .. } => flat.as_cached(),
        }
    }

    /// Returns the underlying [`RetainedFlatDict`] (cached or refused), if any.
    #[inline]
    #[must_use]
    pub(crate) const fn retained_flat_dict(&self) -> Option<&RetainedFlatDict> {
        match &self.backing {
            DecodedDictBacking::VarBinView(_) => None,
            DecodedDictBacking::Flat { flat, .. } => Some(flat),
        }
    }

    /// Returns the full retained backing-allocation bytes of this dictionary.
    #[inline]
    #[must_use]
    pub(crate) const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Returns the heap bytes currently retained by lazily computed
    /// `entry_hashes` on this dictionary (`0` before first access).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn entry_hashes_bytes(&self) -> usize {
        match &self.backing {
            DecodedDictBacking::Flat { flat, .. } => flat.entry_hashes_bytes(),
            DecodedDictBacking::VarBinView(_) => self
                .vbv_entry_hashes
                .get()
                .map_or(0, |c| c.hashes.len().saturating_mul(size_of::<u64>())),
        }
    }

    /// Returns `true` when this decoded dictionary is already charged against
    /// [`OracleMetadataResources`] or a pre-bound execution reservation.
    #[inline]
    #[must_use]
    pub(crate) fn is_cache_charged(&self) -> bool {
        if self.cache_reservation.is_some() {
            return true;
        }
        match &self.backing {
            DecodedDictBacking::VarBinView(_) => false,
            DecodedDictBacking::Flat { flat, .. } => flat.is_charged(),
        }
    }

    /// Returns the tenant-qualified 32-byte BLAKE3 cache digest when this
    /// decoded dictionary was admitted into [`DecodedOnPairCache`], or `None`
    /// for uncached/origin-free dictionaries.
    #[inline]
    #[must_use]
    pub(crate) fn cache_key_digest(&self) -> Option<[u8; 32]> {
        self.cache_key.map(|k| k.digest)
    }
}

impl std::ops::Deref for CachedDecodedVarBinView {
    type Target = VarBinViewArray;

    /// Borrows the canonical [`VarBinViewArray`] (materializing zero-copy views
    /// lazily when backed directly by [`FlatDict`]).
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.array()
    }
}

/// Cached dictionary payload stored inside a [`DecodedOnPairEntry`].
enum CachedDictValue {
    /// Shared immutable zero-copy unpacked `OnPair` dictionary (carrying its
    /// own [`MetadataReservation`] until the final `Arc` drops).
    Compressed(Arc<CompressedOnPairDict>),
    /// Shared immutable canonical decoded [`VarBinViewArray`] (carrying its
    /// own [`MetadataReservation`] until the final `Arc` drops).
    Decoded(Arc<CachedDecodedVarBinView>),
}

/// One cached dictionary entry inside a [`DecodedOnPairShard`].
struct DecodedOnPairEntry {
    /// Cached compressed or decoded dictionary payload.
    value: CachedDictValue,
    /// Exact retained byte charge (`payload_bytes + ENTRY_STRUCTURAL_BYTES`)
    /// accounted against the owning shard's byte ceiling.
    charged_bytes: usize,
    /// Optional Oracle memory-root reservation for this cache entry's structural
    /// overhead (key, entry, LRU node), released when evicted from the cache.
    _structural_reservation: Option<MetadataReservation>,
}

/// One lock-independent shard of [`DecodedOnPairCache`] with its own byte budget.
struct DecodedOnPairShard {
    /// Per-shard LRU table.
    lru: LruCache<DecodedOnPairKey, DecodedOnPairEntry>,
    /// Retained bytes currently resident in this shard.
    bytes: usize,
}

/// Snapshot of [`DecodedOnPairCache`] hit, miss, and eviction counters.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedOnPairCacheStats {
    /// Hits for [`DecodedDictRepr::Compressed`] lookups.
    pub(crate) compressed_hits: u64,
    /// Misses for [`DecodedDictRepr::Compressed`] lookups.
    pub(crate) compressed_misses: u64,
    /// Hits for [`DecodedDictRepr::Decoded`] lookups.
    pub(crate) decoded_hits: u64,
    /// Misses for [`DecodedDictRepr::Decoded`] lookups.
    pub(crate) decoded_misses: u64,
    /// Total LRU evictions across all shards.
    pub(crate) evictions: u64,
}

/// Bounded, sharded, ledger-charged LRU cache of immutable string dictionaries
/// in both unpacked compressed ([`CompressedOnPairDict`]) and canonical decoded
/// ([`VarBinViewArray`]) representations.
///
/// Eliminates repeated FastLanes BitPacked unpacks and `OnPair`/`FSST`
/// dictionary decompressions across cold and hot queries by keying each source
/// array on its tenant-isolated warehouse [`StorageOrigin`] (falling back to
/// BLAKE3 content hashing for synthetic buffers) paired with an explicit
/// [`DecodedDictRepr`] discriminator.
pub(crate) struct DecodedOnPairCache {
    /// Independent LRU shards indexed by `(key.digest[0] ^ key.repr as u8) & (SHARDS - 1)`.
    shards: [Mutex<DecodedOnPairShard>; DECODED_ONPAIR_SHARDS],
    /// Configured global byte ceiling across all shards combined.
    limit_bytes: usize,
    /// Independent byte ceiling enforced strictly within each shard's mutex.
    shard_limit: usize,
    /// Current retained byte total across all shards.
    total_bytes: AtomicUsize,
    /// Optional Oracle metadata-memory root charging every cached entry.
    resources: Option<OracleMetadataResources>,
    /// Optional unified [`ImmutableFileCache`] receiving contiguous [`FlatDict`]
    /// entries for tenant-scoped warehouse dictionaries.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Bounded, resource-charged cache of prepared bucket-ordered dictionary
    /// owner runs for global `COUNT(DISTINCT bytes)`.
    owner_run_cache: Arc<crate::oracle::fused::merge::owner_runs::DictOwnerRunCache>,
    /// Bounded `(object, segment_id) -> (col_id, dict_slice_id)` index
    /// populated by file validation so legacy dictionary decoders also resolve
    /// canonical field and slice coordinates for [`FlatDictKey`].
    dict_slice_map: RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>,
    /// Total hits for compressed `OnPair` dictionary lookups.
    compressed_hits: AtomicU64,
    /// Total misses for compressed `OnPair` dictionary lookups.
    compressed_misses: AtomicU64,
    /// Total hits for canonical decoded `VarBinViewArray` dictionary lookups.
    decoded_hits: AtomicU64,
    /// Total misses for canonical decoded `VarBinViewArray` dictionary lookups.
    decoded_misses: AtomicU64,
    /// Total LRU evictions across all shards.
    evictions: AtomicU64,
}

impl DecodedOnPairCache {
    /// Builds an empty [`DecodedOnPairCache`] capped at `limit_bytes`, dividing
    /// the budget evenly across independent LRU shards and charging every cached
    /// entry to `resources` when present.
    #[must_use]
    pub(crate) fn new(limit_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        let shard_limit = if limit_bytes == 0 {
            0
        } else {
            (limit_bytes / DECODED_ONPAIR_SHARDS).max(1)
        };
        let owner_run_cache = Arc::new(
            crate::oracle::fused::merge::owner_runs::DictOwnerRunCache::new(
                limit_bytes,
                resources.clone(),
            ),
        );
        Self {
            shards: std::array::from_fn(|_| {
                Mutex::new(DecodedOnPairShard {
                    lru: LruCache::unbounded(),
                    bytes: 0,
                })
            }),
            limit_bytes,
            shard_limit,
            total_bytes: AtomicUsize::new(0),
            resources,
            immutable_file_cache: None,
            owner_run_cache,
            dict_slice_map: RwLock::new(HashMap::new()),
            compressed_hits: AtomicU64::new(0),
            compressed_misses: AtomicU64::new(0),
            decoded_hits: AtomicU64::new(0),
            decoded_misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Attaches the node-wide [`ImmutableFileCache`] so decoded warehouse
    /// string dictionaries also populate the tenant-isolated [`FlatDict`]
    /// namespace.
    #[must_use]
    pub(crate) fn with_immutable_file_cache(
        mut self,
        immutable_file_cache: Arc<ImmutableFileCache>,
    ) -> Self {
        self.immutable_file_cache = Some(immutable_file_cache);
        self
    }

    /// Registers `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// mappings discovered from validated Vortex file footers.
    pub(crate) fn register_dict_slices(&self, entries: &[DictSliceCoordEntry]) {
        if entries.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.dict_slice_map.write() {
            if guard.len() > 65_536 {
                guard.clear();
            }
            for &(key, coords) in entries {
                guard.insert(key, coords);
            }
        }
    }

    /// Looks up `(col_id, dict_slice_id)` for `(object, values_segment_id)` if
    /// registered during file validation.
    #[must_use]
    pub(crate) fn lookup_dict_slice(
        &self,
        object: ObjectIdentity,
        segment_id: u32,
    ) -> Option<(u32, u32)> {
        self.dict_slice_map
            .read()
            .ok()
            .and_then(|guard| guard.get(&(object, segment_id)).copied())
    }

    /// Returns the configured global byte ceiling across all shards combined.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn limit_bytes(&self) -> usize {
        self.limit_bytes
    }

    /// Returns the total retained bytes currently cached across all shards.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes.load(AtomicOrdering::Acquire)
    }

    /// Returns the total number of cached entries across all shards.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn entry_count(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().map_or(0, |guard| guard.lru.len()))
            .sum()
    }

    /// Returns a snapshot of atomic hit, miss, and eviction counters.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn stats(&self) -> DecodedOnPairCacheStats {
        DecodedOnPairCacheStats {
            compressed_hits: self.compressed_hits.load(AtomicOrdering::Relaxed),
            compressed_misses: self.compressed_misses.load(AtomicOrdering::Relaxed),
            decoded_hits: self.decoded_hits.load(AtomicOrdering::Relaxed),
            decoded_misses: self.decoded_misses.load(AtomicOrdering::Relaxed),
            evictions: self.evictions.load(AtomicOrdering::Relaxed),
        }
    }

    /// Returns the shared [`DictOwnerRunCache`] bound to this cache's budget
    /// and [`OracleMetadataResources`] owner.
    #[inline]
    #[must_use]
    pub(crate) const fn owner_run_cache(
        &self,
    ) -> &Arc<crate::oracle::fused::merge::owner_runs::DictOwnerRunCache> {
        &self.owner_run_cache
    }

    /// Drops every cached dictionary entry and releases all associated
    /// memory-ledger reservations.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn clear(&self) {
        self.owner_run_cache.clear();
        for shard in &self.shards {
            if let Ok(mut guard) = shard.lock() {
                while let Some((_, entry)) = guard.lru.pop_lru() {
                    guard.bytes = guard.bytes.saturating_sub(entry.charged_bytes);
                    self.total_bytes
                        .fetch_sub(entry.charged_bytes, AtomicOrdering::AcqRel);
                }
            }
        }
    }

    /// Computes the shard index for `key` directly from its uniform BLAKE3 digest
    /// and representation tag.
    #[inline]
    fn shard_index(key: DecodedOnPairKey) -> usize {
        usize::from(key.digest[0] ^ (key.repr as u8)) & (DECODED_ONPAIR_SHARDS - 1)
    }

    /// Looks up a compressed `OnPair` entry in its owning shard, promoting its
    /// LRU recency on hit.
    fn get_compressed(&self, key: DecodedOnPairKey) -> Option<Arc<CompressedOnPairDict>> {
        let idx = Self::shard_index(key);
        let mut guard = self.shards[idx].lock().ok()?;
        let entry = guard.lru.get(&key)?;
        match &entry.value {
            CachedDictValue::Compressed(dict) => Some(Arc::clone(dict)),
            CachedDictValue::Decoded { .. } => None,
        }
    }

    /// Looks up a canonical decoded [`CachedDecodedVarBinView`] entry in its
    /// owning shard, promoting its LRU recency on hit.
    fn get_decoded(&self, key: DecodedOnPairKey) -> Option<Arc<CachedDecodedVarBinView>> {
        let idx = Self::shard_index(key);
        let mut guard = self.shards[idx].lock().ok()?;
        let entry = guard.lru.get(&key)?;
        match &entry.value {
            CachedDictValue::Decoded(decoded) => Some(Arc::clone(decoded)),
            CachedDictValue::Compressed(_) => None,
        }
    }

    /// Fast O(1) non-mutating check for whether a canonical decoded
    /// [`VarBinViewArray`] entry for `source` is already resident in the cache.
    ///
    /// Allows [`crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry`]
    /// to skip speculative compressed registration and avoid retroactive
    /// `redecode_dirty_workers` passes on hot heterogeneous queries.
    #[must_use]
    pub(crate) fn peek_decoded(&self, source: &VortexArrayRef) -> bool {
        if self.shard_limit == 0 {
            return false;
        }
        let Some(key) = extract_decoded_dict_key(source) else {
            return false;
        };
        let idx = Self::shard_index(key);
        let Ok(guard) = self.shards[idx].lock() else {
            return false;
        };
        guard.lru.contains(&key)
    }

    /// Evicts the single oldest LRU entry strictly within shard `idx`.
    ///
    /// Never locks any other shard. Returns `true` if an entry was evicted.
    fn evict_one_in_shard(&self, idx: usize) -> bool {
        if let Ok(mut guard) = self.shards[idx].lock()
            && let Some((_, evicted)) = guard.lru.pop_lru()
        {
            guard.bytes = guard.bytes.saturating_sub(evicted.charged_bytes);
            self.total_bytes
                .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
            metrics::counter!("bifrost_decoded_dict_cache_evictions_total").increment(1);
            return true;
        }
        false
    }

    /// Evicts one least-recently-used entry from shard `idx` other than
    /// `protect_key`, returning `false` when no peer entries remain.
    fn evict_one_in_shard_except(&self, idx: usize, protect_key: DecodedOnPairKey) -> bool {
        let Ok(mut guard) = self.shards[idx].lock() else {
            return false;
        };
        if guard.lru.peek(&protect_key).is_some() {
            if guard.lru.len() <= 1 {
                return false;
            }
            guard.lru.promote(&protect_key);
        }
        if let Some((_, evicted)) = guard.lru.pop_lru() {
            guard.bytes = guard.bytes.saturating_sub(evicted.charged_bytes);
            self.total_bytes
                .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
            metrics::counter!("bifrost_decoded_dict_cache_evictions_total").increment(1);
            return true;
        }
        false
    }

    /// Inserts `(key, dict)` into its owning shard if it fits within
    /// `shard_limit` and the Oracle memory ledger, evicting strictly within
    /// that shard's mutex and returning the canonical `Arc<CompressedOnPairDict>`.
    ///
    /// When `resources` is configured, the dictionary's own [`MetadataReservation`]
    /// is attached directly to [`CompressedOnPairDict`] so it stays charged until
    /// the final `Arc` drops (even if evicted while a query still borrows it),
    /// while structural cache overhead is charged on [`DecodedOnPairEntry`].
    fn insert_or_get_compressed(
        &self,
        key: DecodedOnPairKey,
        mut dict: CompressedOnPairDict,
    ) -> Arc<CompressedOnPairDict> {
        let dict_bytes = dict.allocated_bytes();
        let structural_bytes = ENTRY_STRUCTURAL_BYTES;
        let charged_bytes = dict_bytes.saturating_add(structural_bytes);
        if self.shard_limit == 0 || dict_bytes == 0 || charged_bytes > self.shard_limit {
            return Arc::new(dict);
        }
        let idx = Self::shard_index(key);
        // Fast check before reserving metadata bytes in case a peer already inserted.
        if let Ok(mut guard) = self.shards[idx].lock()
            && let Some(existing) = guard.lru.get(&key)
            && let CachedDictValue::Compressed(existing_dict) = &existing.value
        {
            return Arc::clone(existing_dict);
        }
        let (dict_reservation, structural_reservation) = if let Some(resources) = &self.resources {
            let dict_res = loop {
                match resources.try_reserve_metadata(dict_bytes) {
                    Ok(res) => break res,
                    Err(_) => {
                        if !self.evict_one_in_shard(idx) {
                            return Arc::new(dict);
                        }
                    }
                }
            };
            let struct_res = loop {
                match resources.try_reserve_metadata(structural_bytes) {
                    Ok(res) => break res,
                    Err(_) => {
                        if !self.evict_one_in_shard(idx) {
                            drop(dict_res);
                            return Arc::new(dict);
                        }
                    }
                }
            };
            (Some(dict_res), Some(struct_res))
        } else {
            (None, None)
        };
        if let Some(res) = dict_reservation {
            dict.attach_cache_reservation(res);
        }
        let arc = Arc::new(dict);
        let Ok(mut guard) = self.shards[idx].lock() else {
            return arc;
        };
        if let Some(existing) = guard.lru.get(&key)
            && let CachedDictValue::Compressed(existing_dict) = &existing.value
        {
            return Arc::clone(existing_dict);
        }
        while guard.bytes.saturating_add(charged_bytes) > self.shard_limit {
            if let Some((_, evicted)) = guard.lru.pop_lru() {
                guard.bytes = guard.bytes.saturating_sub(evicted.charged_bytes);
                self.total_bytes
                    .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
                self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                metrics::counter!("bifrost_decoded_dict_cache_evictions_total").increment(1);
            } else {
                break;
            }
        }
        guard.lru.put(
            key,
            DecodedOnPairEntry {
                value: CachedDictValue::Compressed(Arc::clone(&arc)),
                charged_bytes,
                _structural_reservation: structural_reservation,
            },
        );
        guard.bytes = guard.bytes.saturating_add(charged_bytes);
        self.total_bytes
            .fetch_add(charged_bytes, AtomicOrdering::AcqRel);
        arc
    }

    /// Inserts `(key, decoded)` into its owning shard if its full retained size
    /// fits within `shard_limit` and the Oracle memory ledger, evicting strictly
    /// within that shard's mutex and returning the canonical
    /// `Arc<CachedDecodedVarBinView>`.
    ///
    /// When `resources` is configured, the payload [`MetadataReservation`] is
    /// attached directly to [`CachedDecodedVarBinView`] so it stays charged
    /// until the final `Arc` drops (even if evicted while a query still borrows
    /// it), while structural cache overhead is charged on [`DecodedOnPairEntry`].
    fn insert_or_get_decoded(
        &self,
        key: DecodedOnPairKey,
        decoded: VarBinViewArray,
        payload_bytes: usize,
    ) -> Arc<CachedDecodedVarBinView> {
        let structural_bytes = ENTRY_STRUCTURAL_BYTES;
        let charged_bytes = payload_bytes.saturating_add(structural_bytes);
        if self.shard_limit == 0 || payload_bytes == 0 || charged_bytes > self.shard_limit {
            return Arc::new(CachedDecodedVarBinView::with_reservation(
                decoded,
                payload_bytes,
                None,
            ));
        }
        let idx = Self::shard_index(key);
        // Fast check before reserving metadata bytes in case a peer already inserted.
        if let Ok(mut guard) = self.shards[idx].lock()
            && let Some(existing) = guard.lru.get(&key)
            && let CachedDictValue::Decoded(existing_decoded) = &existing.value
        {
            return Arc::clone(existing_decoded);
        }
        let (payload_reservation, structural_reservation) = if let Some(resources) = &self.resources
        {
            let payload_res = loop {
                match resources.try_reserve_metadata(payload_bytes) {
                    Ok(res) => break res,
                    Err(_) => {
                        if !self.evict_one_in_shard(idx) {
                            return Arc::new(CachedDecodedVarBinView::with_reservation(
                                decoded,
                                payload_bytes,
                                None,
                            ));
                        }
                    }
                }
            };
            let struct_res = loop {
                match resources.try_reserve_metadata(structural_bytes) {
                    Ok(res) => break res,
                    Err(_) => {
                        if !self.evict_one_in_shard(idx) {
                            drop(payload_res);
                            return Arc::new(CachedDecodedVarBinView::with_reservation(
                                decoded,
                                payload_bytes,
                                None,
                            ));
                        }
                    }
                }
            };
            (Some(payload_res), Some(struct_res))
        } else {
            (None, None)
        };
        let arc = Arc::new(CachedDecodedVarBinView::with_cache_entry(
            decoded,
            payload_bytes,
            payload_reservation,
            key,
        ));
        let Ok(mut guard) = self.shards[idx].lock() else {
            return arc;
        };
        if let Some(existing) = guard.lru.get(&key)
            && let CachedDictValue::Decoded(existing_decoded) = &existing.value
        {
            return Arc::clone(existing_decoded);
        }
        while guard.bytes.saturating_add(charged_bytes) > self.shard_limit {
            if let Some((_, evicted)) = guard.lru.pop_lru() {
                guard.bytes = guard.bytes.saturating_sub(evicted.charged_bytes);
                self.total_bytes
                    .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
                self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                metrics::counter!("bifrost_decoded_dict_cache_evictions_total").increment(1);
            } else {
                break;
            }
        }
        guard.lru.put(
            key,
            DecodedOnPairEntry {
                value: CachedDictValue::Decoded(Arc::clone(&arc)),
                charged_bytes,
                _structural_reservation: structural_reservation,
            },
        );
        guard.bytes = guard.bytes.saturating_add(charged_bytes);
        self.total_bytes
            .fetch_add(charged_bytes, AtomicOrdering::AcqRel);
        arc
    }

    /// Looks up or unpacks `source` into an immutable [`CompressedOnPairDict`].
    ///
    /// Returns `Ok(None)` when `source` is not an [`OnPair`] array. Host-resident
    /// `OnPair` arrays with audited child encodings are cached by their BLAKE3
    /// content/storage-origin digest under [`DecodedDictRepr::Compressed`];
    /// non-host, unaudited, or oversized arrays bypass caching and unpack
    /// directly.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if unpacking `OnPair` buffers fails.
    pub(crate) fn get_or_try_build(
        &self,
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Arc<CompressedOnPairDict>>> {
        if source.as_opt::<OnPair>().is_none() {
            return Ok(None);
        }
        let key_opt = if self.shard_limit > 0 {
            extract_onpair_key(source)
        } else {
            None
        };
        if let Some(key) = key_opt
            && let Some(hit) = self.get_compressed(key)
        {
            self.compressed_hits.fetch_add(1, AtomicOrdering::Relaxed);
            metrics::counter!("bifrost_decoded_dict_cache_hits_total", "repr" => "compressed")
                .increment(1);
            return Ok(Some(hit));
        }
        self.compressed_misses.fetch_add(1, AtomicOrdering::Relaxed);
        metrics::counter!("bifrost_decoded_dict_cache_misses_total", "repr" => "compressed")
            .increment(1);
        let Some(dict) = CompressedOnPairDict::try_new(source, ctx)? else {
            return Ok(None);
        };
        if let Some(key) = key_opt {
            return Ok(Some(self.insert_or_get_compressed(key, dict)));
        }
        Ok(Some(Arc::new(dict)))
    }

    /// Looks up or decodes `source` into a [`CachedDecodedVarBinView`].
    ///
    /// Already-decoded [`VarBinView`] arrays are returned directly without
    /// occupying cache space. Compressed `OnPair` and `FSST` dictionaries are
    /// cached under [`DecodedDictRepr::Decoded`] ONLY when every non-empty
    /// payload buffer carries tenant-isolated warehouse [`StorageOrigin`]
    /// provenance; origin-free dictionaries bypass caching so distinct tenants
    /// can never alias a cache entry.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex decoding to `VarBinViewArray` fails.
    #[cfg(test)]
    pub(crate) fn get_or_decode_varbinview(
        &self,
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Arc<CachedDecodedVarBinView>> {
        self.get_or_decode_varbinview_with_context(source, ctx, None, None)
    }

    /// Looks up or decodes `source` into a [`CachedDecodedVarBinView`], using
    /// `col_id` (falling back to the segment's slice identity when unset) and
    /// `cancel` when admitting a [`FlatDict`] into [`ImmutableFileCache`].
    ///
    /// When [`ImmutableFileCache`] is attached and `source` carries stable
    /// `(DataTenantId, ObjectIdentity, SegmentId)` provenance, admits offsets
    /// and payload into `ImmutableFileCache` *before* constructing `FlatDict`
    /// and returns a view pinned to that single `ChargedEntry<FlatDict>`
    /// without duplicating ownership in the legacy shard.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding fails or `cancel` fires while
    /// waiting on an in-flight leader.
    pub(crate) fn get_or_decode_varbinview_with_context(
        &self,
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        col_id: Option<u32>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> DataFusionResult<Arc<CachedDecodedVarBinView>> {
        if let Some(retained) = extract_retained_flat_dict_any(source) {
            self.decoded_hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                retained,
            )));
        }
        if let Some(vbv) = source.as_opt::<VarBinView>() {
            if self.shard_limit > 0
                && let Some((key, _)) =
                    extract_stable_segment_dict_key(source, DecodedDictRepr::Decoded)
            {
                if let Some(hit) = self.get_decoded(key) {
                    self.decoded_hits.fetch_add(1, AtomicOrdering::Relaxed);
                    metrics::counter!(
                        "bifrost_decoded_dict_cache_hits_total",
                        "repr" => "decoded"
                    )
                    .increment(1);
                    return Ok(hit);
                }
                self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
                metrics::counter!(
                    "bifrost_decoded_dict_cache_misses_total",
                    "repr" => "decoded"
                )
                .increment(1);
                let (decoded, payload_bytes) = measure_varbinview_retained_bytes(vbv.into_owned());
                return Ok(self.insert_or_get_decoded(key, decoded, payload_bytes));
            }
            return Ok(Arc::new(CachedDecodedVarBinView::new_uncached(
                vbv.into_owned(),
            )));
        }
        let stable_identity = if self.shard_limit > 0 {
            extract_stable_segment_dict_key(source, DecodedDictRepr::Decoded)
                .map(|(_, identity)| identity)
        } else {
            None
        };

        // Preferred path: single-owner `FlatDict` in `ImmutableFileCache` with
        // pre-construction admission, real field/slice identity, and attempt
        // cancellation propagation.
        if let (Some(file_cache), Some(identity)) = (&self.immutable_file_cache, stable_identity) {
            let mapped = self.lookup_dict_slice(identity.object, identity.segment_id);
            let flat_key = FlatDictKey {
                tenant_id: identity.tenant_id,
                object: identity.object,
                col_id: col_id
                    .or_else(|| mapped.map(|(c, _)| c))
                    .unwrap_or(identity.segment_id),
                dict_slice_id: mapped.map_or(identity.segment_id, |(_, s)| s),
            };
            if let Some(retained) = file_cache.get_flat_dict_any(&flat_key) {
                self.decoded_hits.fetch_add(1, AtomicOrdering::Relaxed);
                metrics::counter!("bifrost_decoded_dict_cache_hits_total", "repr" => "decoded")
                    .increment(1);
                return Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                    retained,
                )));
            }
            let estimated_bytes = std::mem::size_of::<FlatDict>()
                .saturating_add(
                    source
                        .len()
                        .saturating_add(1)
                        .saturating_mul(size_of::<u32>()),
                )
                .saturating_add(usize::try_from(source.nbytes()).unwrap_or(0));
            let outcome = match file_cache.get_or_insert_flat_dict_cancellable(
                flat_key,
                estimated_bytes,
                cancel,
                || -> Result<FlatDict, FlatDictBuildErr> {
                    let decoded = source
                        .clone()
                        .execute::<VarBinViewArray>(ctx)
                        .map_err(|e| {
                            FlatDictBuildErr::Error(DataFusionError::External(Box::new(e)))
                        })?;
                    match build_flat_dict_from_varbinview(&decoded, ctx) {
                        Ok(Some(BuiltVarBinFlatDict::AllValid(flat))) => {
                            file_cache.record_flat_dict_build();
                            Ok(flat)
                        }
                        Ok(Some(BuiltVarBinFlatDict::Nullable(nullable))) => {
                            Err(FlatDictBuildErr::Nullable(nullable))
                        }
                        Ok(None) => Err(FlatDictBuildErr::Fallback(decoded)),
                        Err(err) => Err(FlatDictBuildErr::Error(err)),
                    }
                },
            ) {
                Ok(outcome) => outcome,
                Err(CacheAdmissionError::Cancelled) => {
                    return Err(DataFusionError::Execution(
                        "dictionary preparation cancelled".to_owned(),
                    ));
                }
                Err(CacheAdmissionError::Build(FlatDictBuildErr::Error(err))) => return Err(err),
                Err(CacheAdmissionError::Build(FlatDictBuildErr::Nullable(nullable))) => {
                    let est = nullable.retained_bytes();
                    let mut nullable_opt = Some(nullable);
                    let null_outcome = file_cache
                        .get_or_insert_nullable_flat_dict_cancellable(
                            flat_key,
                            est,
                            cancel,
                            || -> Result<NullableFlatDict, std::convert::Infallible> {
                                file_cache.record_flat_dict_build();
                                Ok(nullable_opt.take().expect("nullable flat dict moved once"))
                            },
                        )
                        .map_err(|err| match err {
                            CacheAdmissionError::Cancelled => DataFusionError::Execution(
                                "dictionary preparation cancelled".to_owned(),
                            ),
                            CacheAdmissionError::Build(never) => match never {},
                        })?;
                    return match null_outcome {
                        CacheOutcome::Cached(entry) => {
                            self.decoded_hits.fetch_add(1, AtomicOrdering::Relaxed);
                            metrics::counter!(
                                "bifrost_decoded_dict_cache_hits_total",
                                "repr" => "decoded"
                            )
                            .increment(1);
                            Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                                RetainedFlatDict::CachedNullable(entry),
                            )))
                        }
                        CacheOutcome::Uncached(dict) => {
                            self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
                            Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                                RetainedFlatDict::UncachedNullable(Arc::new(
                                    UncachedNullableFlatDictReservation {
                                        dict,
                                        reservation: None,
                                    },
                                )),
                            )))
                        }
                    };
                }
                Err(CacheAdmissionError::Build(FlatDictBuildErr::Fallback(decoded))) => {
                    file_cache.record_legacy_dict_fallback();
                    self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
                    metrics::counter!("bifrost_decoded_dict_cache_misses_total", "repr" => "decoded")
                        .increment(1);
                    let (decoded, payload_bytes) = measure_varbinview_retained_bytes(decoded);
                    if self.shard_limit > 0
                        && let Some(key) = extract_decoded_dict_key(source)
                    {
                        return Ok(self.insert_or_get_decoded(key, decoded, payload_bytes));
                    }
                    return Ok(Arc::new(CachedDecodedVarBinView::with_reservation(
                        decoded,
                        payload_bytes,
                        None,
                    )));
                }
            };
            match outcome {
                CacheOutcome::Cached(entry) => {
                    self.decoded_hits.fetch_add(1, AtomicOrdering::Relaxed);
                    metrics::counter!("bifrost_decoded_dict_cache_hits_total", "repr" => "decoded")
                        .increment(1);
                    return Ok(Arc::new(CachedDecodedVarBinView::from_charged_flat_dict(
                        entry,
                    )));
                }
                CacheOutcome::Uncached(flat) => {
                    self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
                    return Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                        RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                            flat,
                            reservation: None,
                        })),
                    )));
                }
            }
        }

        if let Some(file_cache) = &self.immutable_file_cache {
            file_cache.record_legacy_dict_fallback();
        }

        let key_opt = if self.shard_limit > 0 {
            extract_decoded_dict_key(source)
        } else {
            None
        };
        if let Some(key) = key_opt
            && let Some(hit) = self.get_decoded(key)
        {
            self.decoded_hits.fetch_add(1, AtomicOrdering::Relaxed);
            metrics::counter!("bifrost_decoded_dict_cache_hits_total", "repr" => "decoded")
                .increment(1);
            return Ok(hit);
        }
        self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
        metrics::counter!("bifrost_decoded_dict_cache_misses_total", "repr" => "decoded")
            .increment(1);
        let decoded = source
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let (decoded, payload_bytes) = measure_varbinview_retained_bytes(decoded);
        if let Some(key) = key_opt {
            return Ok(self.insert_or_get_decoded(key, decoded, payload_bytes));
        }
        Ok(Arc::new(CachedDecodedVarBinView::with_reservation(
            decoded,
            payload_bytes,
            None,
        )))
    }

    /// Returns `(entry_hashes, computed_now)` for `cached`, lazily computing
    /// and charging per-entry 64-bit hashes against both
    /// [`OracleMetadataResources`] and this cache's shard byte budget /
    /// eviction accounting on first access.
    ///
    /// - Consults `validity` before dereferencing any `VarBinView` entry so
    ///   `NULL` slots store positional `0_u64` without touching view buffers.
    /// - Returns `(Some(hashes), 0)` lock-free on warm hits when hashes are
    ///   already populated.
    /// - Returns `(Some(hashes), valid_hashed_count)` on the cold call that
    ///   populates the hash table, updating `entry.charged_bytes`, shard
    ///   `bytes`, and `total_bytes` (evicting other LRU entries in the shard
    ///   when needed to respect `shard_limit`).
    /// - Returns `(None, 0)` when `cached` is uncached, already evicted,
    ///   corrupt, exceeds `shard_limit`, or [`OracleMetadataResources`]
    ///   refuses the reservation, ensuring zero uncharged cache growth.
    #[inline]
    #[must_use]
    pub(crate) fn entry_hashes_or_init<'a>(
        &self,
        cached: &'a CachedDecodedVarBinView,
        validity: &Mask,
    ) -> (Option<&'a [u64]>, usize) {
        match &cached.backing {
            DecodedDictBacking::Flat { flat, .. } => {
                if let Some(entry) = flat.as_cached() {
                    let was_init = entry.entry_hashes_bytes() > 0;
                    let hashes = entry.entry_hashes();
                    let computed = if was_init { 0 } else { hashes.len() };
                    (Some(hashes), computed)
                } else {
                    (None, 0)
                }
            }
            DecodedDictBacking::VarBinView(arr) => {
                if let Some(existing) = cached.vbv_entry_hashes.get() {
                    return (Some(&existing.hashes), 0);
                }
                if arr.is_empty() {
                    return (Some(&[]), 0);
                }
                let Some(key) = cached.cache_key else {
                    return (None, 0);
                };
                let hash_bytes = arr.len().saturating_mul(size_of::<u64>());
                if self.shard_limit == 0 || hash_bytes > self.shard_limit {
                    return (None, 0);
                }
                let idx = Self::shard_index(key);
                let reservation = if let Some(resources) = &self.resources {
                    loop {
                        match resources.try_reserve_metadata(hash_bytes) {
                            Ok(res) => break Some(res),
                            Err(_) => {
                                if !self.evict_one_in_shard_except(idx, key) {
                                    return (None, 0);
                                }
                            }
                        }
                    }
                } else {
                    None
                };
                let Some((hashes, computed)) = compute_varbinview_entry_hashes(arr, validity)
                else {
                    return (None, 0);
                };
                let Ok(mut guard) = self.shards[idx].lock() else {
                    return (None, 0);
                };
                if let Some(existing) = cached.vbv_entry_hashes.get() {
                    return (Some(&existing.hashes), 0);
                }
                let Some(existing_entry) = guard.lru.get(&key) else {
                    return (None, 0);
                };
                let matches_self = matches!(
                    &existing_entry.value,
                    CachedDictValue::Decoded(existing_arc) if std::ptr::eq(Arc::as_ptr(existing_arc), cached)
                );
                if !matches_self
                    || existing_entry.charged_bytes.saturating_add(hash_bytes) > self.shard_limit
                {
                    return (None, 0);
                }
                // `guard.lru.get(&key)` above promoted `key` to MRU, so evicting
                // from the LRU end while `len() > 1` never evicts `key` itself.
                while guard.lru.len() > 1
                    && guard.bytes.saturating_add(hash_bytes) > self.shard_limit
                {
                    if let Some((_, evicted)) = guard.lru.pop_lru() {
                        guard.bytes = guard.bytes.saturating_sub(evicted.charged_bytes);
                        self.total_bytes
                            .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
                        self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                        metrics::counter!("bifrost_decoded_dict_cache_evictions_total")
                            .increment(1);
                    } else {
                        break;
                    }
                }
                if guard.bytes.saturating_add(hash_bytes) > self.shard_limit {
                    return (None, 0);
                }
                if cached
                    .vbv_entry_hashes
                    .set(CachedVarBinViewHashes {
                        hashes,
                        _reservation: reservation,
                    })
                    .is_ok()
                {
                    if let Some(entry_mut) = guard.lru.get_mut(&key) {
                        entry_mut.charged_bytes =
                            entry_mut.charged_bytes.saturating_add(hash_bytes);
                    }
                    guard.bytes = guard.bytes.saturating_add(hash_bytes);
                    self.total_bytes
                        .fetch_add(hash_bytes, AtomicOrdering::AcqRel);
                }
                (
                    cached.vbv_entry_hashes.get().map(|c| c.hashes.as_ref()),
                    computed,
                )
            }
        }
    }
}

impl std::fmt::Debug for DecodedOnPairCache {
    /// Shows the cache's byte usage, ceiling, and telemetry counters, never its
    /// dictionary contents.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DecodedOnPairCache")
            .field("limit_bytes", &self.limit_bytes)
            .field("shard_limit", &self.shard_limit)
            .field(
                "total_bytes",
                &self.total_bytes.load(AtomicOrdering::Relaxed),
            )
            .field(
                "compressed_hits",
                &self.compressed_hits.load(AtomicOrdering::Relaxed),
            )
            .field(
                "compressed_misses",
                &self.compressed_misses.load(AtomicOrdering::Relaxed),
            )
            .field(
                "decoded_hits",
                &self.decoded_hits.load(AtomicOrdering::Relaxed),
            )
            .field(
                "decoded_misses",
                &self.decoded_misses.load(AtomicOrdering::Relaxed),
            )
            .field("evictions", &self.evictions.load(AtomicOrdering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Zero-allocation adapter streaming `fmt::Write` and `hash::Hasher` bytes
/// directly into a stack-allocated [`blake3::Hasher`] while tracking the exact
/// byte count for unambiguous length-prefixed framing.
struct Blake3WriteHasher<'a> {
    /// Target BLAKE3 hasher receiving streamed bytes.
    hasher: &'a mut blake3::Hasher,
    /// Cumulative byte count written through this adapter.
    bytes_written: usize,
}

impl<'a> Blake3WriteHasher<'a> {
    /// Creates a new zero-allocation framing adapter over `hasher`.
    #[inline]
    fn new(hasher: &'a mut blake3::Hasher) -> Self {
        Self {
            hasher,
            bytes_written: 0,
        }
    }

    /// Finalizes the current framed section by hashing its exact byte count
    /// followed by `trailing_tag`.
    #[inline]
    fn finish_frame(self, trailing_tag: &[u8]) {
        self.hasher
            .update(&(self.bytes_written as u64).to_le_bytes());
        self.hasher.update(trailing_tag);
    }
}

impl std::fmt::Write for Blake3WriteHasher<'_> {
    /// Streams formatted UTF-8 bytes directly into the underlying BLAKE3 hasher.
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        self.hasher.update(bytes);
        self.bytes_written = self.bytes_written.saturating_add(bytes.len());
        Ok(())
    }
}

impl std::hash::Hasher for Blake3WriteHasher<'_> {
    /// Unused by BLAKE3 streaming; final digest is read directly from `blake3::Hasher`.
    #[inline]
    fn finish(&self) -> u64 {
        0
    }

    /// Streams raw hashed bytes directly into the underlying BLAKE3 hasher.
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.bytes_written = self.bytes_written.saturating_add(bytes.len());
    }
}

/// Display adapter forwarding [`VortexArrayRef::metadata_fmt`] into `write!`.
struct NodeMetaDisplay<'a>(&'a VortexArrayRef);

impl std::fmt::Display for NodeMetaDisplay<'_> {
    /// Formats the wrapped Vortex array's encoding metadata into `f`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.metadata_fmt(f)
    }
}

/// Hashes one host [`ByteBuffer`] into `hasher` and increments `buf_count`.
///
/// When `buf` is non-empty and carries warehouse [`StorageOrigin`] provenance,
/// hashes only its 48-byte `(path_hash, file_offset, len)` identity in O(1)
/// without scanning raw buffer bytes. When `require_origin` is `true`, any
/// non-empty buffer lacking [`StorageOrigin`] returns `false` so origin-free
/// dictionaries bypass caching and preserve structural tenant isolation.
/// Otherwise falls back to length-framed BLAKE3 content hashing over
/// `buf.as_slice()`.
///
/// Returns `false` if `buf_count` has reached [`MAX_ONPAIR_KEY_BUFFERS`].
#[inline]
fn hash_host_buffer(
    buf: &ByteBuffer,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    if *buf_count >= MAX_ONPAIR_KEY_BUFFERS {
        return false;
    }
    *buf_count += 1;
    if !buf.is_empty()
        && let Some((path_hash, file_offset)) = buffer_storage_origin(buf)
    {
        hasher.update(b"\x1dori:");
        hasher.update(&path_hash);
        hasher.update(&file_offset.to_le_bytes());
        hasher.update(&(buf.len() as u64).to_le_bytes());
    } else if require_origin && !buf.is_empty() {
        return false;
    } else {
        hasher.update(b"\x1dbuf:");
        hasher.update(&(buf.len() as u64).to_le_bytes());
        hasher.update(buf.as_slice());
    }
    true
}

/// Hashes one host-resident [`BufferHandle`] without allocating, returning
/// `false` if the buffer is non-host, lacks required [`StorageOrigin`], or
/// `buf_count` exceeds the cap.
#[inline]
fn hash_buffer_handle(
    handle: &BufferHandle,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    let Some(host) = handle.as_host_opt() else {
        return false;
    };
    hash_host_buffer(host, hasher, buf_count, require_origin)
}

/// Hashes explicit semantic metadata and host buffer bytes (zero-allocation)
/// for every audited Vortex encoding allowed inside a cached dictionary
/// subtree (including `vortex.pco` and `vortex.zstd`), returning `false`
/// (fail-closed) for any unknown, non-host, or origin-free (when
/// `require_origin` is `true`) encoding.
fn hash_audited_node_metadata_and_buffers(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    if let Some(onpair) = node.as_opt::<OnPair>() {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fonpair:{}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        hash_host_buffer(onpair.dict_bytes(), hasher, buf_count, require_origin)
    } else if let Some(prim) = node.as_opt::<Primitive>() {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fprim:{:?}", prim.ptype());
        w.finish_frame(b"\x1cmeta");
        hash_buffer_handle(prim.buffer_handle(), hasher, buf_count, require_origin)
    } else if let Some(bp) = node.as_opt::<BitPacked>() {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1fbp:off={},meta={}",
            bp.offset(),
            NodeMetaDisplay(node),
        );
        if let Some(patches) = bp.patches() {
            let _ = write!(
                w,
                ",patches=(off={},len={},chunk_off={:?})",
                patches.offset(),
                patches.array_len(),
                patches.offset_within_chunk(),
            );
        }
        w.finish_frame(b"\x1cmeta");
        hash_buffer_handle(bp.packed(), hasher, buf_count, require_origin)
    } else if let Some(for_arr) = node.as_opt::<FoR>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1ffor:off={},refs={:?},meta={}",
            for_arr.offset(),
            for_arr.references(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(delta) = node.as_opt::<Delta>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1fdelta:off={},meta={}",
            delta.offset(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        true
    } else if node.as_opt::<RLE>().is_some() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1frle:meta={}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(runend) = node.as_opt::<RunEnd>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1frunend:off={},meta={}",
            runend.offset(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(dict) = node.as_opt::<Dict>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1fdict:all_ref={},meta={}",
            dict.has_all_values_referenced(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(sparse) = node.as_opt::<Sparse>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let patches = sparse.patches();
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1fsparse:fill={:?},off={},len={},chunk_off={:?},meta={}",
            sparse.fill_scalar(),
            patches.offset(),
            patches.array_len(),
            patches.offset_within_chunk(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        true
    } else if node.as_opt::<Sequence>().is_some() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fseq:meta={}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        true
    } else if node.as_opt::<ZigZag>().is_some() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fzigzag:meta={}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(ef) = node.as_opt::<EliasFano>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1fef:low={},meta={}",
            ef.lower_bits(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(bool_arr) = node.as_opt::<Bool>() {
        let handle = <Bool as VTable>::buffer(bool_arr, 0);
        let Some(host) = handle.as_host_opt() else {
            return false;
        };
        let bit_view = bool_arr.bit_buffer_view();
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1fbool:off={},meta={}",
            bit_view.offset(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        hash_host_buffer(host, hasher, buf_count, require_origin)
    } else if let Some(bytebool) = node.as_opt::<ByteBool>() {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fbytebool:meta={}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        hash_buffer_handle(bytebool.buffer(), hasher, buf_count, require_origin)
    } else if let Some(constant) = node.as_opt::<Constant>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fconst:{:?}", constant.scalar());
        w.finish_frame(b"\x1cmeta");
        true
    } else if node.as_opt::<Masked>().is_some() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fmasked:meta={}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        true
    } else if node.encoding_id().as_ref() == "vortex.shared" {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fshared");
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(slice) = node.as_opt::<Slice>() {
        if node.nbuffers() != 0 {
            return false;
        }
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fslice:{:?}", slice.slice_range());
        w.finish_frame(b"\x1cmeta");
        true
    } else if let Some(fsst) = node.as_opt::<FSST>() {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1ffsst:nsym={},meta={}",
            fsst.n_symbols(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        hasher.update(b"\x1dsym:");
        for sym in fsst.symbols() {
            hasher.update(&sym.to_u64().to_le_bytes());
        }
        hasher.update(b"\x1dsymlen:");
        hasher.update(fsst.symbol_lengths());
        hash_buffer_handle(fsst.codes_bytes_handle(), hasher, buf_count, require_origin)
    } else if let Some(varbin) = node.as_opt::<VarBin>() {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(w, "\x1fvarbin:meta={}", NodeMetaDisplay(node));
        w.finish_frame(b"\x1cmeta");
        hash_buffer_handle(varbin.bytes_handle(), hasher, buf_count, require_origin)
    } else if matches!(node.encoding_id().as_ref(), "vortex.zstd" | "vortex.pco") {
        let mut w = Blake3WriteHasher::new(hasher);
        let _ = write!(
            w,
            "\x1f{}:nbuf={},meta={}",
            node.encoding_id().as_ref(),
            node.nbuffers(),
            NodeMetaDisplay(node),
        );
        w.finish_frame(b"\x1cmeta");
        for handle in node.buffer_handles() {
            if !hash_buffer_handle(&handle, hasher, buf_count, require_origin) {
                return false;
            }
        }
        true
    } else {
        false
    }
}

/// Recursively hashes a Vortex child subtree's canonical structure, complete
/// [`vortex::dtype::DType`], audited encoding metadata, and exact host buffer
/// bytes (or O(1) [`StorageOrigin`] provenance) into `hasher` with zero heap
/// allocations.
///
/// Returns `false` if any node is unaudited, any buffer is non-host, any
/// non-empty payload buffer lacks [`StorageOrigin`] when `require_origin` is
/// `true`, or the bounded node/buffer cap is exceeded.
fn hash_audited_subtree(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    node_count: &mut usize,
    buf_count: &mut usize,
    require_origin: bool,
) -> bool {
    if *node_count >= MAX_ONPAIR_KEY_NODES {
        return false;
    }
    *node_count += 1;

    let id = node.encoding_id();
    let id_bytes = id.as_ref().as_bytes();
    let mut slot_mask = 0u32;
    let slots = node.slots();
    for (i, slot) in slots.iter().enumerate() {
        if i < 32 && slot.is_some() {
            slot_mask |= 1u32 << i;
        }
    }
    hasher.update(b"\x1enode:");
    hasher.update(&(id_bytes.len() as u64).to_le_bytes());
    hasher.update(id_bytes);
    hasher.update(&(node.len() as u64).to_le_bytes());
    hasher.update(b"\x1ddtype:");
    {
        let mut w = Blake3WriteHasher::new(hasher);
        node.dtype().hash(&mut w);
        w.finish_frame(b"\x1cdtype");
    }
    hasher.update(&(slots.len() as u64).to_le_bytes());
    hasher.update(&slot_mask.to_le_bytes());
    hasher.update(&(node.nbuffers() as u64).to_le_bytes());

    if !hash_audited_node_metadata_and_buffers(node, hasher, buf_count, require_origin) {
        return false;
    }

    for child in slots.iter().flatten() {
        if !hash_audited_subtree(child, hasher, node_count, buf_count, require_origin) {
            return false;
        }
    }
    true
}

/// Computes a zero-allocation 32-byte BLAKE3 digest from an [`OnPair`] array.
///
/// When `include_decoded_fields` is `false` (for [`DecodedDictRepr::Compressed`]),
/// traverses only the children read by [`CompressedOnPairDict::try_new`]
/// (`dict_bytes`, `dict_offsets`, `codes`, `codes_offsets`, and optional
/// `validity`), skipping unused `uncompressed_lengths` (slot 3).
///
/// When `include_decoded_fields` is `true` (for [`DecodedDictRepr::Decoded`]),
/// additionally hashes the source [`vortex::dtype::DType`] (`Utf8` vs `Binary`
/// and nullability) and `uncompressed_lengths` (slot 3), and enforces
/// `require_origin = true` on every non-empty payload buffer for strict
/// structural tenant isolation.
fn extract_onpair_digest(
    source: &VortexArrayRef,
    include_decoded_fields: bool,
    require_origin: bool,
) -> Option<[u8; 32]> {
    let onpair = source.as_opt::<OnPair>()?;
    let (validity_tag, validity_child) = match onpair.array().validity().ok()? {
        Validity::NonNullable => (0u8, None),
        Validity::AllValid => (1u8, None),
        Validity::AllInvalid => (2u8, None),
        Validity::Array(arr) => (3u8, Some(arr)),
    };

    let mut hasher = blake3::Hasher::new();
    if include_decoded_fields {
        hasher.update(b"wyrd.decoded_dict_onpair.v1\0");
        hasher.update(b"\x1ddtype:");
        {
            let mut w = Blake3WriteHasher::new(&mut hasher);
            onpair.dtype().hash(&mut w);
            w.finish_frame(b"\x1cdtype");
        }
    } else {
        hasher.update(b"wyrd.decoded_onpair.v2\0");
    }
    hasher.update(&(onpair.len() as u64).to_le_bytes());
    hasher.update(&[validity_tag]);

    let mut node_count = 1usize;
    let mut buf_count = 0usize;

    if !hash_host_buffer(
        onpair.dict_bytes(),
        &mut hasher,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }

    hasher.update(b"\x1ddict_offsets\0");
    if !hash_audited_subtree(
        onpair.dict_offsets(),
        &mut hasher,
        &mut node_count,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }
    hasher.update(b"\x1dcodes\0");
    if !hash_audited_subtree(
        onpair.codes(),
        &mut hasher,
        &mut node_count,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }
    hasher.update(b"\x1dcodes_offsets\0");
    if !hash_audited_subtree(
        onpair.codes_offsets(),
        &mut hasher,
        &mut node_count,
        &mut buf_count,
        require_origin,
    ) {
        return None;
    }
    if include_decoded_fields {
        hasher.update(b"\x1duncompressed_lengths\0");
        if !hash_audited_subtree(
            onpair.uncompressed_lengths(),
            &mut hasher,
            &mut node_count,
            &mut buf_count,
            require_origin,
        ) {
            return None;
        }
    }
    if let Some(validity_arr) = &validity_child {
        hasher.update(b"\x1dvalidity\0");
        if !hash_audited_subtree(
            validity_arr,
            &mut hasher,
            &mut node_count,
            &mut buf_count,
            require_origin,
        ) {
            return None;
        }
    }

    Some(*hasher.finalize().as_bytes())
}

/// Built flat dictionary classification from a decoded [`VarBinViewArray`].
enum BuiltVarBinFlatDict {
    /// All dictionary entries are non-null.
    AllValid(FlatDict),
    /// At least one dictionary entry is NULL; carries compact validity bitmask.
    Nullable(NullableFlatDict),
}

/// Internal outcome for building a [`FlatDict`] from a decoded
/// [`VarBinViewArray`], distinguishing nullable dictionaries and `u32::MAX`
/// overflow fallbacks from fatal decode errors.
enum FlatDictBuildErr {
    /// Dictionary contains NULL entries and was built as a [`NullableFlatDict`].
    Nullable(NullableFlatDict),
    /// Dictionary exceeds `u32::MAX` byte offsets; caller falls back cleanly to
    /// `DecodedDictBacking::VarBinView`.
    Fallback(VarBinViewArray),
    /// Fatal decoding error.
    Error(DataFusionError),
}

/// Builds a contiguous [`FlatDict`] (or [`NullableFlatDict`] when NULLs are
/// present) from a decoded [`VarBinViewArray`] when total byte length fits in
/// `u32`.
///
/// Returns `Ok(None)` if total byte length exceeds `u32::MAX` so callers fall
/// back cleanly to `DecodedDictBacking::VarBinView`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading validity fails.
fn build_flat_dict_from_varbinview(
    array: &VarBinViewArray,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<BuiltVarBinFlatDict>> {
    let n = array.len();
    let mask = array
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let all_valid = mask.all_true();
    let mut offsets = Vec::with_capacity(n.saturating_add(1));
    offsets.push(0_u32);
    let mut bytes = Vec::new();
    let mut is_sorted = all_valid;
    let mut empty_code = None;
    let mut prev_start = 0_usize;
    let mut prev_end = 0_usize;
    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            let cur_end = bytes.len();
            let Ok(offset) = u32::try_from(cur_end) else {
                return Ok(None);
            };
            offsets.push(offset);
            prev_start = cur_end;
            prev_end = cur_end;
            continue;
        }
        let slice = array.bytes_at(idx);
        if idx > 0 && is_sorted && bytes[prev_start..prev_end] >= *slice.as_slice() {
            is_sorted = false;
        }
        if slice.is_empty() && empty_code.is_none() {
            empty_code = u32::try_from(idx).ok();
        }
        prev_start = bytes.len();
        bytes.extend_from_slice(slice.as_slice());
        prev_end = bytes.len();
        let Ok(offset) = u32::try_from(prev_end) else {
            return Ok(None);
        };
        offsets.push(offset);
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::<u32>::from(offsets),
        bytes,
        is_sorted,
        empty_code,
        is_binary: matches!(array.dtype(), DType::Binary(_)),
    };
    if all_valid {
        Ok(Some(BuiltVarBinFlatDict::AllValid(flat)))
    } else {
        Ok(Some(BuiltVarBinFlatDict::Nullable(NullableFlatDict {
            flat,
            validity: Some(mask.to_bit_buffer()),
        })))
    }
}

/// Collects stable `(DataTenantId, ObjectIdentity, SegmentId, rel_offset, len)`
/// buffer identities across `node`'s host buffers without formatting encoding
/// metadata or excluding `Pco`/`Zstd` encodings.
///
/// Returns `None` if any non-empty host buffer lacks a [`SegmentIdentity`],
/// if any buffer is non-host, or if the bounded node/buffer cap is exceeded.
fn collect_stable_segment_identities(
    node: &VortexArrayRef,
    hasher: &mut blake3::Hasher,
    primary: &mut Option<SegmentIdentity>,
    node_count: &mut usize,
    buf_count: &mut usize,
) -> bool {
    if *node_count >= MAX_ONPAIR_KEY_NODES {
        return false;
    }
    *node_count += 1;
    for handle in node.buffer_handles() {
        let Some(host) = handle.as_host_opt() else {
            return false;
        };
        if *buf_count >= MAX_ONPAIR_KEY_BUFFERS {
            return false;
        }
        *buf_count += 1;
        if host.is_empty() {
            continue;
        }
        let Some((identity, rel_offset)) = buffer_segment_identity(host) else {
            return false;
        };
        if let Some(first) = *primary {
            if first.tenant_id != identity.tenant_id {
                return false;
            }
        } else {
            *primary = Some(identity);
        }
        hasher.update(b"\x1dseg:");
        hasher.update(identity.tenant_id.as_uuid().as_bytes());
        hasher.update(&identity.object.to_bytes());
        hasher.update(&identity.segment_id.to_le_bytes());
        hasher.update(&rel_offset.to_le_bytes());
        hasher.update(&(host.len() as u64).to_le_bytes());
    }
    for child in node.slots().iter().flatten() {
        if !collect_stable_segment_identities(child, hasher, primary, node_count, buf_count) {
            return false;
        }
    }
    true
}

/// Derives a [`DecodedOnPairKey`] directly from stable warehouse
/// `(DataTenantId, ObjectIdentity, SegmentId)` provenance without recursive
/// array-tree metadata formatting or encoding allow-list rejections.
///
/// Works uniformly for `OnPair`, `FSST`, `Zstd`, `Pco`, and any Layer-1
/// unwrapped dictionary encoding carrying [`SegmentIdentity`].
fn extract_stable_segment_dict_key(
    source: &VortexArrayRef,
    repr: DecodedDictRepr,
) -> Option<(DecodedOnPairKey, SegmentIdentity)> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"wyrd.stable_seg_dict.v1\0");
    hasher.update(&[repr as u8]);
    let enc_id = source.encoding_id();
    hasher.update(&(enc_id.as_ref().len() as u64).to_le_bytes());
    hasher.update(enc_id.as_ref().as_bytes());
    hasher.update(&(source.len() as u64).to_le_bytes());
    hasher.update(b"\x1ddtype:");
    {
        let mut w = Blake3WriteHasher::new(&mut hasher);
        source.dtype().hash(&mut w);
        w.finish_frame(b"\x1cdtype");
    }
    let mut primary = None;
    let mut node_count = 0_usize;
    let mut buf_count = 0_usize;
    if !collect_stable_segment_identities(
        source,
        &mut hasher,
        &mut primary,
        &mut node_count,
        &mut buf_count,
    ) {
        return None;
    }
    let identity = primary?;
    Some((
        DecodedOnPairKey {
            digest: *hasher.finalize().as_bytes(),
            repr,
        },
        identity,
    ))
}

/// Computes a [`DecodedOnPairKey`] for an [`OnPair`] array in
/// [`DecodedDictRepr::Compressed`] representation.
fn extract_onpair_key(source: &VortexArrayRef) -> Option<DecodedOnPairKey> {
    if let Some((key, _)) = extract_stable_segment_dict_key(source, DecodedDictRepr::Compressed) {
        return Some(key);
    }
    let digest = extract_onpair_digest(source, false, false)?;
    Some(DecodedOnPairKey {
        digest,
        repr: DecodedDictRepr::Compressed,
    })
}

/// Computes a [`DecodedOnPairKey`] for a compressed string dictionary array
/// (`OnPair`, `FSST`, `Zstd`, `Pco`, or any segment-identified Layer-1
/// unwrapped encoding) in [`DecodedDictRepr::Decoded`] representation.
///
/// Prefers O(1) stable `(DataTenantId, ObjectIdentity, SegmentId)` keying when
/// present; falls back to [`StorageOrigin`] provenance for synthetic test
/// arrays (returning `None` for origin-free arrays so distinct tenants can
/// never alias a cache entry).
fn extract_decoded_dict_key(source: &VortexArrayRef) -> Option<DecodedOnPairKey> {
    if let Some((key, _)) = extract_stable_segment_dict_key(source, DecodedDictRepr::Decoded) {
        return Some(key);
    }
    if source.as_opt::<OnPair>().is_some() {
        let digest = extract_onpair_digest(source, true, true)?;
        return Some(DecodedOnPairKey {
            digest,
            repr: DecodedDictRepr::Decoded,
        });
    }
    if source.as_opt::<FSST>().is_some()
        || matches!(source.encoding_id().as_ref(), "vortex.zstd" | "vortex.pco")
    {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"wyrd.decoded_dict_encoded.v1\0");
        let mut node_count = 0usize;
        let mut buf_count = 0usize;
        if !hash_audited_subtree(source, &mut hasher, &mut node_count, &mut buf_count, true) {
            return None;
        }
        return Some(DecodedOnPairKey {
            digest: *hasher.finalize().as_bytes(),
            repr: DecodedDictRepr::Decoded,
        });
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Proves a cached range is served back as written and other ranges or
    /// objects miss.
    ///
    /// # Panics
    ///
    /// Panics when a cached range is not returned or a different key hits.
    #[test]
    fn range_cache_serves_exactly_the_cached_range() {
        let cache = RangeCache::new(
            1 << 20,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path = Path::from("tenant/spans/a.parquet");
        let returned = cache.put(&path, 4..8, Bytes::from_static(b"abcd"));
        assert_eq!(returned.as_ref(), b"abcd");
        assert_eq!(cache.get(&path, &(4..8)).as_deref(), Some(&b"abcd"[..]));
        assert_eq!(cache.get(&path, &(4..9)), None);
        assert_eq!(
            cache.get(&Path::from("tenant/spans/b.parquet"), &(4..8)),
            None
        );
    }

    /// Proves unique exact-sized buffers are cached without copying and share
    /// the same backing memory with the caller, while shared slices copy into
    /// an exact-sized allocation.
    ///
    /// # Panics
    ///
    /// Panics when a unique buffer is copied or a shared slice is not isolated.
    #[test]
    fn range_cache_zero_copy_for_unique_and_isolates_shared_slices() {
        let cache = RangeCache::new(
            1 << 20,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path = Path::from("tenant/spans/zero.parquet");
        let owned = Bytes::from(vec![7_u8; 256]);
        let orig_ptr = owned.as_ptr();
        let returned = cache.put(&path, 0..256, owned);
        assert_eq!(
            returned.as_ptr(),
            orig_ptr,
            "unique exact buffer must not copy"
        );
        let fetched = cache.peek(&path, &(0..256)).expect("range is cached");
        assert_eq!(
            fetched.as_ptr(),
            orig_ptr,
            "caller and cache share one buffer"
        );

        let coalesced = Bytes::from(vec![9_u8; 4096]);
        let slice = coalesced.slice(100..200);
        let slice_ptr = slice.as_ptr();
        let cached_slice = cache.put(&path, 100..200, slice);
        assert_ne!(
            cached_slice.as_ptr(),
            slice_ptr,
            "shared coalesced slice must copy to avoid pinning the parent buffer"
        );
        assert_eq!(cached_slice.as_ref(), &coalesced[100..200]);
    }

    /// Proves a cached Vortex segment is served back as written, starting at
    /// its alignment, and keyed apart from ranges and other segments.
    ///
    /// # Panics
    ///
    /// Panics when the segment is not returned aligned or another key hits.
    #[test]
    fn range_cache_serves_an_aligned_segment_by_its_id() {
        let cache = RangeCache::new(
            1 << 20,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path = Path::from("tenant/spans/a.vortex");
        cache.put_segment(&path, 3, b"abcd", 64);
        let (hit, alignment) = cache.get_segment(&path, 3).expect("the segment is cached");
        assert_eq!(&hit[..], b"abcd");
        assert_eq!(alignment, 64);
        assert_eq!(hit.as_ptr().align_offset(64), 0);
        assert_eq!(cache.get_segment(&path, 4), None);
        assert_eq!(cache.get(&path, &(3..4)), None);
    }

    /// Proves uniquely owned aligned Vortex `ByteBuffer`s are admitted
    /// zero-copy, oversized segments (> 4 MiB) are rejected without evicting
    /// hot segments, and `peek_segment` never inserts or evicts entries.
    ///
    /// # Panics
    ///
    /// Panics when zero-copy admission copies, an oversized segment enters the
    /// cache, or `peek_segment` alters cache state.
    #[test]
    fn range_cache_segment_zero_copy_cap_and_peek() {
        use vortex::buffer::{Alignment, BufferMut};

        let cache = RangeCache::new(
            8 * 1024 * 1024,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path = Path::from("tenant/spans/seg.vortex");

        // Uniquely owned aligned ByteBuffer is admitted zero-copy.
        let mut owned = BufferMut::<u8>::with_capacity_aligned(256, Alignment::new(64));
        owned.extend_from_slice(&[3_u8; 256]);
        let buffer = owned.freeze();
        let orig_ptr = buffer.as_ptr();
        cache.put_segment_buffer(&path, 1, buffer);
        let (hit, alignment) = cache
            .peek_segment(&path, 1)
            .expect("unique aligned segment is cached");
        assert_eq!(
            hit.as_ptr(),
            orig_ptr,
            "unique aligned ByteBuffer must not copy"
        );
        assert_eq!(alignment, 64);
        assert_eq!(hit.as_ref(), &[3_u8; 256]);

        // Peek on missing segment returns None and does not insert.
        assert!(cache.peek_segment(&path, 99).is_none());
        assert_eq!(cache.entry_count(), 1);

        // Oversized segment (> MAX_CACHED_RANGE_BYTES) is not admitted and does not evict hot segment 1.
        let oversized = ByteBuffer::copy_from(vec![8_u8; MAX_CACHED_RANGE_BYTES + 1]);
        cache.put_segment_buffer(&path, 2, oversized);
        assert!(
            cache.peek_segment(&path, 2).is_none(),
            "segments above MAX_CACHED_RANGE_BYTES must not be admitted"
        );
        assert!(
            cache.peek_segment(&path, 1).is_some(),
            "hot segment must survive rejected oversized write"
        );
    }

    /// Proves the cache holds no more than its byte limit.
    ///
    /// # Panics
    ///
    /// Panics when the cached bytes exceed the limit after eviction runs.
    #[test]
    fn range_cache_evicts_past_its_byte_limit() {
        let cache = RangeCache::new(
            1_024,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path = Path::from("tenant/spans/a.parquet");
        for start in 0..8_u64 {
            let _ = cache.put(
                &path,
                start * 512..(start + 1) * 512,
                Bytes::from(vec![0; 512]),
            );
        }
        assert!(cache.total_bytes() <= 1_024);
    }

    /// An evicted range a scan still holds stays charged until its last
    /// reference drops, and a range the root cannot cover is not cached.
    ///
    /// # Panics
    ///
    /// Panics when eviction returns referenced bytes, the last reference
    /// keeps them, or an uncovered range is cached.
    #[test]
    fn range_cache_charges_retained_bytes_until_released() {
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = RangeCache::new(1 << 20, oracle.metadata());
        let path = Path::from("tenant/spans/a.parquet");
        let _ = cache.put(&path, 0..4_096, Bytes::from(vec![1; 4_096]));
        assert_eq!(used(), idle + 4_096);
        let held = cache.get(&path, &(0..4_096)).expect("the range is cached");
        cache.invalidate_for_test(&path, Span::Range(0..4_096));
        assert_eq!(used(), idle + 4_096, "a held evicted range stays charged");
        drop(held);
        assert_eq!(used(), idle, "the last reference returns the bytes");

        let _ = cache.put(&path, 0..2, Bytes::from(vec![0; 2 << 30]));
        assert!(
            cache.get(&path, &(0..2)).is_none(),
            "an uncovered range is not cached"
        );
        assert_eq!(used(), idle);
    }

    /// Unique buffers with spare capacity must charge and weigh their full
    /// retained backing allocation, refuse caching when the ledger cannot cover
    /// it, and hold the charge until the last borrower drops after eviction.
    ///
    /// # Panics
    ///
    /// Panics if pointer identity, ledger accounting, eviction retention, or
    /// over-budget refusal fails.
    #[test]
    fn range_cache_charges_full_backing_capacity_for_unique_spare_capacity_buffer() {
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = RangeCache::new(1 << 20, oracle.metadata());
        let path = Path::from("tenant/spans/spare.parquet");

        let mut buf = BytesMut::with_capacity(4_096);
        buf.extend_from_slice(&[5_u8; 2_048]);
        let spare_cap = buf.capacity();
        assert!(spare_cap >= 4_096);
        let bytes = buf.freeze();
        let orig_ptr = bytes.as_ptr();

        let held = cache.put(&path, 0..2_048, bytes);
        assert_eq!(held.as_ptr(), orig_ptr, "zero-copy transfer preserved");
        assert_eq!(
            used(),
            idle + spare_cap,
            "ledger must charge full retained backing capacity, not just len"
        );
        assert_eq!(
            cache.total_bytes(),
            spare_cap,
            "cache weight must match retained backing capacity"
        );

        cache.invalidate_for_test(&path, Span::Range(0..2_048));
        assert_eq!(
            used(),
            idle + spare_cap,
            "eviction must not release charge while borrower holds handle"
        );
        drop(held);
        assert_eq!(used(), idle, "final owner drop releases full charge");

        // Insufficient ledger room for spare capacity leaves the read valid and uncached.
        let cap = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes;
        let fill = oracle
            .metadata()
            .try_reserve_metadata(cap.saturating_sub(idle).saturating_sub(3_000))
            .expect("fill ledger to leave less than 4096 bytes");
        let mut tight_buf = BytesMut::with_capacity(4_096);
        tight_buf.extend_from_slice(&[6_u8; 2_048]);
        let refused = cache.put(&path, 4_096..6_144, tight_buf.freeze());
        assert_eq!(refused.as_ref(), &[6_u8; 2_048]);
        assert!(
            cache.peek(&path, &(4_096..6_144)).is_none(),
            "insufficient room for backing capacity must refuse caching"
        );
        drop(fill);
        assert_eq!(used(), idle);
    }

    /// Proves `prepare_segment_read` lets `put_segment_buffer` adopt an active
    /// scan buffer zero-copy even while the caller holds a clone, shares one
    /// ledger reservation across eviction until the final owner drops, and
    /// copies sub-slices of coalesced reads so small segments never pin larger
    /// parent allocations.
    ///
    /// # Panics
    ///
    /// Panics if pointer identity, single-charge accounting, eviction
    /// retention, or coalesced sub-slice isolation fails.
    #[test]
    fn range_cache_prepare_segment_read_zero_copy_shared_lifetime_and_subslice_isolation() {
        use vortex::buffer::{Alignment, BufferMut};

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = RangeCache::new(1 << 20, oracle.metadata());
        let path = Path::from("tenant/spans/staged.vortex");

        // Exact segment read staged by prepare_segment_read: caller keeps `held`
        // while passing `held.clone()` to put_segment_buffer (the exact
        // SegmentCacheSourceAdapter ownership pattern).
        let mut owned = BufferMut::<u8>::with_capacity_aligned(512, Alignment::new(64));
        let cap = owned.capacity();
        owned.extend_from_slice(&[0xAB_u8; 512]);
        let raw = owned.freeze();
        let orig_ptr = raw.as_ptr();

        let held = cache.prepare_segment_read(raw);
        assert_eq!(
            held.as_ptr(),
            orig_ptr,
            "prepare_segment_read must be zero-copy"
        );
        assert_eq!(used(), idle + cap, "staged read charges backing capacity");

        cache.put_segment_buffer(&path, 7, held.clone());
        assert_eq!(
            used(),
            idle + cap,
            "admitting staged segment must share the reservation, never double-charge"
        );
        let (cached, alignment) = cache.peek_segment(&path, 7).expect("segment cached");
        assert_eq!(
            cached.as_ptr(),
            orig_ptr,
            "cached entry must share exact pointer identity with active scan buffer"
        );
        assert_eq!(alignment, 64);

        // Evict from cache while active scan (`held`) and borrower (`cached`) still live.
        cache.invalidate_for_test(&path, Span::Segment(7));
        assert_eq!(
            used(),
            idle + cap,
            "eviction must not release charge while scan still holds buffer"
        );
        drop(cached);
        assert_eq!(
            used(),
            idle + cap,
            "charge must remain until the original scan handle also drops"
        );
        drop(held);
        assert_eq!(used(), idle, "final owner drop returns full charge");

        // Coalesced read sub-slice must copy into an exact allocation so it
        // never pins the parent read after the scan drops it.
        let mut coalesced = BufferMut::<u8>::with_capacity_aligned(4_096, Alignment::new(64));
        coalesced.extend_from_slice(&[0xCD_u8; 4_096]);
        let staged_parent = cache.prepare_segment_read(coalesced.freeze());
        let subslice = staged_parent.slice(64..192);
        let subslice_ptr = subslice.as_ptr();
        cache.put_segment_buffer(&path, 8, subslice);
        let (cached_sub, _) = cache.peek_segment(&path, 8).expect("subslice cached");
        assert_ne!(
            cached_sub.as_ptr(),
            subslice_ptr,
            "sub-slice of coalesced read must copy instead of pinning parent read"
        );
        drop(staged_parent);
        drop(cached_sub);
        cache.clear_for_test();
        assert_eq!(used(), idle);
    }

    /// Verifies that [`RangeCache::put_segment`] preserves exact byte payloads
    /// and requested power-of-two alignments without zero-filling the body.
    #[test]
    fn insert_aligned_copy_preserves_alignment_and_bytes_without_zero_fill() {
        let oracle = crate::resources::OracleResources::for_test();
        let cache = RangeCache::new(1 << 20, oracle.metadata());
        let path = Path::from("tenant/spans/aligned-copy-test.vortex");

        for (seg_idx, alignment) in [1usize, 8, 16, 64, 256].into_iter().enumerate() {
            let payload: Vec<u8> = (0..1_037)
                .map(|i| u8::try_from((i * 13 + seg_idx) & 0xFF).expect("u8"))
                .collect();
            let seg_id = u32::try_from(seg_idx).expect("u32");
            cache.put_segment(&path, seg_id, &payload, alignment);
            let (cached, cached_align) = cache.peek_segment(&path, seg_id).expect("cached");
            assert_eq!(cached_align, alignment);
            assert_eq!(
                (cached.as_ptr() as usize) % alignment,
                0,
                "cached slice must be {alignment}-byte aligned"
            );
            assert_eq!(cached.as_ref(), payload.as_slice());
        }
    }

    /// Verifies Wave L1: segments larger than 4 MiB (e.g. 5 MiB `URL` `OnPair`
    /// dictionary segments) are cached when `limit / 4` permits, while entries
    /// exceeding the per-entry cap (`limit / 4` or `MAX_CACHED_RANGE_BYTES`) are skipped.
    #[test]
    fn large_dictionary_segment_admitted_up_to_per_entry_cap() {
        let oracle = crate::resources::OracleResources::for_test();
        // 24 MiB cache -> per-entry cap = 6 MiB (> 4 MiB old cap).
        let cache = RangeCache::new(24 * 1024 * 1024, oracle.metadata());
        let path = Path::from("tenant/spans/large-dict.vortex");

        let five_mib = 5 * 1024 * 1024;
        let seven_mib = 7 * 1024 * 1024;
        cache.put_segment_buffer(&path, 1, ByteBuffer::copy_from(vec![0x5A_u8; five_mib]));
        let (hit, _) = cache
            .peek_segment(&path, 1)
            .expect("5 MiB segment must be cached when per-entry cap is 6 MiB");
        assert_eq!(hit.len(), five_mib);

        cache.put_segment_buffer(&path, 2, ByteBuffer::copy_from(vec![0x7B_u8; seven_mib]));
        assert!(
            cache.peek_segment(&path, 2).is_none(),
            "7 MiB segment exceeding per-entry cap (6 MiB) must be skipped"
        );
    }

    /// Proves that high-frequency hot entries never cause a newly inserted
    /// entry to be rejected on admission when the cache is full: strict LRU
    /// evicts the oldest entry and admits the new entry immediately.
    ///
    /// # Panics
    ///
    /// Panics if the new entry is rejected, the MRU entry is evicted, or the
    /// LRU entry is not evicted.
    #[test]
    fn range_cache_admits_new_entry_under_lru_despite_high_frequency_hot_keys() {
        let cache = RangeCache::new(
            1_024,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path = Path::from("tenant/spans/lru-admission.vortex");

        cache.put_segment(&path, 0, &[0xAA_u8; 512], 1);
        cache.put_segment(&path, 1, &[0xBB_u8; 512], 1);

        // Give both resident entries high historical hit counts, finishing on
        // segment 0 so segment 1 is the least-recently-used victim.
        for _ in 0..100 {
            assert!(cache.get_segment(&path, 1).is_some());
            assert!(cache.get_segment(&path, 0).is_some());
        }

        // Inserting a brand-new segment must admit it immediately and evict
        // the LRU victim (segment 1) rather than rejecting admission.
        cache.put_segment(&path, 2, &[0xCC_u8; 512], 1);
        assert!(
            cache.peek_segment(&path, 2).is_some(),
            "newly inserted entry must be admitted despite high-frequency hot keys"
        );
        assert!(
            cache.peek_segment(&path, 0).is_some(),
            "most-recently-used entry must survive LRU eviction"
        );
        assert!(
            cache.peek_segment(&path, 1).is_none(),
            "least-recently-used entry must be evicted synchronously"
        );
        assert!(cache.total_bytes() <= 1_024);

        // Also verify the 32-shard production path (>= 2 MiB) within one shard.
        let sharded = RangeCache::new(
            RANGE_CACHE_SHARDING_THRESHOLD_BYTES,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let shard_path: Arc<str> = Arc::from(path.as_ref());
        let mut same_shard_segs = Vec::new();
        let target_shard = sharded.shard_index(&shard_path, &Span::Segment(0));
        for seg_id in 0..1_024_u32 {
            if sharded.shard_index(&shard_path, &Span::Segment(seg_id)) == target_shard {
                same_shard_segs.push(seg_id);
                if same_shard_segs.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(
            same_shard_segs.len(),
            3,
            "must find 3 segments routing to the same shard"
        );
        let (seg_a, seg_b, seg_c) = (same_shard_segs[0], same_shard_segs[1], same_shard_segs[2]);
        let half_shard = 32 * 1024;
        sharded.put_segment(&path, seg_a, &vec![0x11_u8; half_shard], 1);
        sharded.put_segment(&path, seg_b, &vec![0x22_u8; half_shard], 1);
        for _ in 0..100 {
            assert!(sharded.get_segment(&path, seg_b).is_some());
            assert!(sharded.get_segment(&path, seg_a).is_some());
        }
        sharded.put_segment(&path, seg_c, &vec![0x33_u8; half_shard], 1);
        assert!(
            sharded.peek_segment(&path, seg_c).is_some(),
            "new segment must be admitted into full shard despite 100-hit hot keys"
        );
        assert!(
            sharded.peek_segment(&path, seg_a).is_some(),
            "MRU segment must survive per-shard LRU eviction"
        );
        assert!(
            sharded.peek_segment(&path, seg_b).is_none(),
            "LRU segment must be evicted synchronously from full shard"
        );
        assert_eq!(sharded.total_bytes(), 64 * 1024);
    }

    /// Proves that a 32-shard [`RangeCache`] (`4 MiB` ceiling, `128 KiB`
    /// per-shard ceiling) enforces its global byte ceiling via cross-shard
    /// eviction when entries exceed `shard_limit`, maintains exact per-shard
    /// and global byte accounting under concurrent multi-threaded inserts and
    /// reads, and returns `OracleMetadataResources` to idle after borrowers
    /// drop and `clear_for_test()` runs.
    ///
    /// # Panics
    ///
    /// Panics if cross-shard eviction fails to bound global bytes, per-shard
    /// byte sums diverge from `total_bytes`, payloads corrupt under
    /// concurrency, or metadata ledger charges leak after clear and drop.
    #[test]
    fn range_cache_multi_shard_cross_shard_eviction_concurrency_and_ledger_accounting() {
        use std::collections::HashSet;
        use std::sync::Barrier;

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();

        let limit = 4 * 1024 * 1024;
        let cache = Arc::new(RangeCache::new(limit, oracle.metadata()));
        let path = Path::from("tenant/spans/multi-shard.vortex");
        let path_arc: Arc<str> = Arc::from(path.as_ref());

        // Helper summing per-shard `used_bytes` directly under each shard lock.
        let sum_shard_bytes = |c: &RangeCache| -> usize {
            c.shards
                .iter()
                .map(|s| s.lock().expect("shard lock").used_bytes)
                .sum()
        };

        // Part A: Insert 12 entries of 512 KiB (> 128 KiB shard_limit) across
        // 12 distinct shards (6 MiB total > 4 MiB global limit) to force
        // cross-shard global-limit eviction.
        let mut distinct_shard_segs = Vec::new();
        let mut seen_shards = HashSet::new();
        for seg_id in 0..1_024_u32 {
            let shard = cache.shard_index(&path_arc, &Span::Segment(seg_id));
            if seen_shards.insert(shard) {
                distinct_shard_segs.push(seg_id);
                if distinct_shard_segs.len() == 12 {
                    break;
                }
            }
        }
        assert_eq!(
            distinct_shard_segs.len(),
            12,
            "must find 12 segments routing to distinct shards"
        );

        let oversized_len = 512 * 1024;
        for (i, &seg_id) in distinct_shard_segs.iter().enumerate() {
            let fill = u8::try_from(i + 1).expect("u8");
            cache.put_segment(&path, seg_id, &vec![fill; oversized_len], 1);
            assert!(
                cache.peek_segment(&path, seg_id).is_some(),
                "just-inserted oversized segment {seg_id} must remain resident"
            );
            assert!(
                cache.total_bytes() <= limit,
                "total_bytes {} must never exceed global limit {limit}",
                cache.total_bytes()
            );
            assert_eq!(
                sum_shard_bytes(&cache),
                cache.total_bytes(),
                "per-shard used_bytes sum must equal total_bytes"
            );
            assert_eq!(
                used(),
                idle + cache.total_bytes(),
                "Oracle metadata ledger must match cache total_bytes"
            );
        }
        assert!(
            cache.entry_count() < distinct_shard_segs.len(),
            "cross-shard eviction must have evicted older entries when 6 MiB exceeded 4 MiB limit"
        );
        assert_eq!(cache.total_bytes(), limit);

        // Hold a borrower handle across clear_for_test() and verify the ledger
        // returns to idle once the final borrower drops.
        let last_seg = *distinct_shard_segs.last().expect("non-empty");
        let held = cache
            .get_segment(&path, last_seg)
            .expect("last inserted segment must be resident");
        cache.clear_for_test();
        assert_eq!(cache.total_bytes(), 0);
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(sum_shard_bytes(&cache), 0);
        assert_eq!(
            used(),
            idle + oversized_len,
            "held borrower must keep its reservation charged after clear_for_test"
        );
        drop(held);
        assert_eq!(
            used(),
            idle,
            "Oracle metadata ledger must return to idle once borrower drops"
        );

        // Part B: Concurrent multi-threaded inserts and reads mixing normal
        // (64 KiB <= shard_limit) and oversized-for-shard (256 KiB > shard_limit)
        // segments across all 32 shards.
        let n_threads = 8usize;
        let barrier = Arc::new(Barrier::new(n_threads));
        let mut handles = Vec::with_capacity(n_threads);
        for tid in 0..n_threads {
            let cache = Arc::clone(&cache);
            let bar = Arc::clone(&barrier);
            let worker_path = path.clone();
            handles.push(std::thread::spawn(move || {
                bar.wait();
                for iter in 0..24_u32 {
                    let seg_id = u32::try_from(tid * 16).expect("u32") + iter;
                    let fill = u8::try_from((seg_id % 251) + 1).expect("u8");
                    let size = if seg_id.is_multiple_of(3) {
                        256 * 1024
                    } else {
                        64 * 1024
                    };
                    cache.put_segment(&worker_path, seg_id, &vec![fill; size], 1);
                    if let Some((bytes, align)) = cache.get_segment(&worker_path, seg_id) {
                        assert_eq!(align, 1);
                        assert_eq!(bytes.len(), size);
                        assert_eq!(bytes[0], fill);
                        assert_eq!(bytes[bytes.len() - 1], fill);
                    }
                    // Also probe a peer thread's segment range concurrently.
                    let peer_seg = iter;
                    let peer_fill = u8::try_from((peer_seg % 251) + 1).expect("u8");
                    let peer_size = if peer_seg.is_multiple_of(3) {
                        256 * 1024
                    } else {
                        64 * 1024
                    };
                    if let Some((bytes, align)) = cache.peek_segment(&worker_path, peer_seg) {
                        assert_eq!(align, 1);
                        assert_eq!(bytes.len(), peer_size);
                        assert_eq!(bytes[0], peer_fill);
                        assert_eq!(bytes[bytes.len() - 1], peer_fill);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread panicked");
        }

        assert!(
            cache.total_bytes() <= limit,
            "post-concurrency total_bytes {} must stay within global limit {limit}",
            cache.total_bytes()
        );
        assert_eq!(
            sum_shard_bytes(&cache),
            cache.total_bytes(),
            "per-shard used_bytes sum must equal total_bytes after concurrent load"
        );
        assert_eq!(
            used(),
            idle + cache.total_bytes(),
            "Oracle metadata ledger must match cache total_bytes after concurrent load"
        );

        cache.clear_for_test();
        assert_eq!(cache.total_bytes(), 0);
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(sum_shard_bytes(&cache), 0);
        assert_eq!(
            used(),
            idle,
            "Oracle metadata ledger must return to idle after clear_for_test"
        );
    }

    /// Helper building a host-resident `OnPair`-compressed Vortex array for
    /// [`DecodedOnPairCache`] tests.
    fn make_test_onpair(
        seed: usize,
        rows: usize,
        nullable: bool,
        ctx: &mut ExecutionCtx,
    ) -> VortexArrayRef {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinViewArray;

        let vals: Vec<Option<String>> = (0..rows)
            .map(|i| {
                if nullable && i % 11 == 0 {
                    None
                } else {
                    Some(format!(
                        "https://www.domain-{seed:02}-{:02}.example.org/articles/{seed}/{i:05}?ref=home",
                        i % 19
                    ))
                }
            })
            .collect();
        let vbv = if nullable {
            VarBinViewArray::from_iter_nullable_str(vals.iter().map(|s| s.as_deref())).into_array()
        } else {
            VarBinViewArray::from_iter_str(vals.iter().map(|s| s.as_deref().unwrap_or("")))
                .into_array()
        };
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), ctx)
            .expect("onpair compress")
    }

    /// Verifies [`DecodedOnPairCache`] returns `Arc::ptr_eq` hits with zero
    /// re-unpack, distinguishes different slices and nullable masks, enforces
    /// global LRU byte-budget eviction under a tight cap, releases memory-root
    /// reservations on eviction/clear, and scales cleanly across concurrent
    /// multi-threaded shard accesses.
    #[test]
    fn decoded_onpair_cache_hit_lru_eviction_concurrency_and_nullable_parity() {
        use std::sync::Barrier;

        use vortex::array::VortexSessionExecute as _;
        use vortex::array::optimizer::ArrayOptimizer as _;

        let session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();
        let oracle = crate::resources::OracleResources::for_test();

        let arr0 = make_test_onpair(0, 512, false, &mut ctx);
        let arr1 = make_test_onpair(1, 512, true, &mut ctx);
        let arr2 = make_test_onpair(2, 512, false, &mut ctx);

        // Measure exact total_bytes (dict + structural overhead) of each entry.
        let probe = DecodedOnPairCache::new(64 * 1024 * 1024, Some(oracle.metadata()));
        let d0 = probe
            .get_or_try_build(&arr0, &mut ctx)
            .expect("build 0")
            .expect("is onpair");
        let b0 = probe.total_bytes();
        assert!(
            b0 > d0.allocated_bytes(),
            "cache total_bytes ({b0}) must include structural overhead above dict bytes ({})",
            d0.allocated_bytes()
        );
        assert!(
            d0.is_cache_charged(),
            "cached dict must carry its own MetadataReservation"
        );
        let d0_hit = probe
            .get_or_try_build(&arr0, &mut ctx)
            .expect("hit 0")
            .expect("is onpair");
        assert!(
            Arc::ptr_eq(&d0, &d0_hit),
            "cache hit must return the exact same Arc<CompressedOnPairDict>"
        );

        // Nullable OnPair parity: decoded rows and validity match source exactly.
        let d1 = probe
            .get_or_try_build(&arr1, &mut ctx)
            .expect("build 1")
            .expect("is onpair");
        let d1_hit = probe
            .get_or_try_build(&arr1, &mut ctx)
            .expect("hit 1")
            .expect("is onpair");
        assert!(Arc::ptr_eq(&d1, &d1_hit));
        assert!(!d1.all_valid());
        let mut scratch = Vec::new();
        for row in 0..512 {
            if row % 11 == 0 {
                assert!(!d1.is_valid(row), "row {row} must be null");
            } else {
                assert!(d1.is_valid(row), "row {row} must be valid");
                scratch.clear();
                d1.decode_row_into(row, &mut scratch);
                let expected = format!(
                    "https://www.domain-01-{:02}.example.org/articles/1/{row:05}?ref=home",
                    row % 19
                );
                assert_eq!(scratch.as_slice(), expected.as_bytes());
            }
        }

        // Distinct slices of the same OnPair array must never alias in the cache.
        let slice_a = arr0
            .slice(0..64)
            .expect("slice a")
            .optimize_ctx(&ctx)
            .expect("opt slice a");
        let slice_b = arr0
            .slice(64..128)
            .expect("slice b")
            .optimize_ctx(&ctx)
            .expect("opt slice b");
        let da = probe
            .get_or_try_build(&slice_a, &mut ctx)
            .expect("slice a")
            .expect("onpair");
        let db = probe
            .get_or_try_build(&slice_b, &mut ctx)
            .expect("slice b")
            .expect("onpair");
        assert!(!Arc::ptr_eq(&da, &db), "distinct slices must not alias");
        let mut buf_a = Vec::new();
        let mut buf_b = Vec::new();
        da.decode_row_into(0, &mut buf_a);
        db.decode_row_into(0, &mut buf_b);
        assert_ne!(buf_a, buf_b, "row 0 of slice 0..64 vs 64..128 must differ");

        let d2 = probe
            .get_or_try_build(&arr2, &mut ctx)
            .expect("build 2")
            .expect("is onpair");
        probe.clear();
        assert_eq!(probe.total_bytes(), 0);
        assert_eq!(probe.entry_count(), 0);
        drop((d0, d0_hit, d1, d1_hit, da, db, d2));

        // Tight per-shard byte budget: find 3 distinct OnPair arrays that hash
        // to the exact same shard so independent per-shard LRU eviction is
        // exercised deterministically without cross-shard locking.
        let mut same_shard_arrs: Vec<(VortexArrayRef, usize)> = Vec::new();
        let mut target_shard: Option<usize> = None;
        for seed in 10..2_000usize {
            let candidate = make_test_onpair(seed, 512, false, &mut ctx);
            let key = extract_onpair_key(&candidate).expect("key");
            let shard = DecodedOnPairCache::shard_index(key);
            if *target_shard.get_or_insert(shard) == shard {
                let d = probe
                    .get_or_try_build(&candidate, &mut ctx)
                    .expect("probe")
                    .expect("onpair");
                let entry_bytes = d.allocated_bytes() + ENTRY_STRUCTURAL_BYTES;
                same_shard_arrs.push((candidate, entry_bytes));
                if same_shard_arrs.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(same_shard_arrs.len(), 3, "must find 3 same-shard arrays");
        probe.clear();

        let idle_mem = oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes;
        let (ref s_arr0, sb0) = same_shard_arrs[0];
        let (ref s_arr1, sb1) = same_shard_arrs[1];
        let (ref s_arr2, sb2) = same_shard_arrs[2];
        // Per-shard ceiling fits s_arr0 + s_arr1, inserting s_arr2 must evict LRU (s_arr1).
        let tight_shard_limit = sb0 + sb1 + sb2.saturating_sub(1);
        let tight_limit = tight_shard_limit * DECODED_ONPAIR_SHARDS;
        let tight = DecodedOnPairCache::new(tight_limit, Some(oracle.metadata()));
        let t0 = tight
            .get_or_try_build(s_arr0, &mut ctx)
            .expect("t0")
            .expect("onpair");
        let t1 = tight
            .get_or_try_build(s_arr1, &mut ctx)
            .expect("t1")
            .expect("onpair");
        // Touch s_arr0 so s_arr1 becomes the oldest LRU victim in this shard.
        let t0_again = tight
            .get_or_try_build(s_arr0, &mut ctx)
            .expect("t0 again")
            .expect("onpair");
        assert!(Arc::ptr_eq(&t0, &t0_again));
        let t2 = tight
            .get_or_try_build(s_arr2, &mut ctx)
            .expect("t2")
            .expect("onpair");
        assert!(
            tight.total_bytes() <= tight_shard_limit,
            "single-shard total_bytes {} must stay within shard cap {tight_shard_limit}",
            tight.total_bytes()
        );
        // s_arr0 and s_arr2 must remain resident; s_arr1 was evicted.
        let t0_after = tight
            .get_or_try_build(s_arr0, &mut ctx)
            .expect("t0 after")
            .expect("onpair");
        assert!(
            Arc::ptr_eq(&t0, &t0_after),
            "recently touched s_arr0 must survive per-shard eviction"
        );
        let t1_rebuilt = tight
            .get_or_try_build(s_arr1, &mut ctx)
            .expect("t1 rebuilt")
            .expect("onpair");
        assert!(
            !Arc::ptr_eq(&t1, &t1_rebuilt),
            "evicted LRU entry s_arr1 must have been rebuilt"
        );
        tight.clear();
        assert_eq!(tight.total_bytes(), 0);
        drop((t0, t0_again, t0_after, t1, t1_rebuilt, t2));
        assert_eq!(
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes,
            idle_mem,
            "OracleMetadataResources reservation must return to idle on clear + drop"
        );

        // Concurrent multi-thread access across shards: all 8 threads receive
        // identical Arc::ptr_eq instances for every cached OnPair array.
        let shared = Arc::new(DecodedOnPairCache::new(
            64 * 1024 * 1024,
            Some(oracle.metadata()),
        ));
        let inputs = Arc::new(vec![arr0, arr1, arr2]);
        let n_threads = 8usize;
        let barrier = Arc::new(Barrier::new(n_threads));
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            let cache = Arc::clone(&shared);
            let arrs = Arc::clone(&inputs);
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let sess = vortex::session::VortexSession::empty();
                let mut local_ctx = sess.create_execution_ctx();
                bar.wait();
                arrs.iter()
                    .map(|a| {
                        cache
                            .get_or_try_build(a, &mut local_ctx)
                            .expect("concurrent get_or_try_build")
                            .expect("onpair")
                    })
                    .collect::<Vec<_>>()
            }));
        }
        let per_thread: Vec<Vec<Arc<CompressedOnPairDict>>> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();
        for (slot, first_arc) in per_thread[0].iter().enumerate() {
            for (t, thread_arcs) in per_thread.iter().enumerate().skip(1) {
                assert!(
                    Arc::ptr_eq(first_arc, &thread_arcs[slot]),
                    "thread {t} must share the same cached Arc for array {slot}"
                );
            }
        }
        assert_eq!(shared.entry_count(), inputs.len());
    }

    /// Proves that two patched `BitPacked` `OnPair` arrays sharing the exact
    /// same backing buffers (packed codes, patch indices, patch values,
    /// `dict_bytes`, `dict_offsets`, `codes_offsets`) with different
    /// `Patches::offset()` values produce distinct [`DecodedOnPairCache`] keys
    /// and decode to their exact distinct strings.
    #[test]
    fn decoded_onpair_cache_distinguishes_bitpacked_patch_offsets() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::buffer::BufferHandle;
        use vortex::array::patches::Patches;
        use vortex::buffer::Buffer;
        use vortex::dtype::{DType, Nullability, PType};
        use vortex::encodings::fastlanes::BitPackedData;
        use vortex_onpair::OnPairArraySlotsExt as _;

        let session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        // Build a base OnPair array to obtain a valid dictionary with >= 256 tokens.
        let base_rows: Vec<&str> = (0..16)
            .map(|i| {
                if i % 2 == 0 {
                    "alpha_token"
                } else {
                    "beta_token"
                }
            })
            .collect();
        let base_vbv = VarBinViewArray::from_iter_str(base_rows).into_array();
        let base_onpair =
            vortex_onpair::onpair_compress(&base_vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("base onpair");
        let base_view = base_onpair.as_opt::<OnPair>().expect("onpair");
        let dict_bytes = BufferHandle::new_host(base_view.dict_bytes().clone());
        let dict_offsets = base_view.dict_offsets().clone();

        // 4 single-token rows; pack at bit_width=4 so code 65 ('A') must live in Patches.
        // Shared packed buffer has all-zero codes (4 rows of 1 token each).
        let base_codes = PrimitiveArray::new(Buffer::from(vec![0u16; 4]), Validity::NonNullable);
        let packed_base =
            BitPackedData::encode(&base_codes.into_array(), 4, &mut ctx).expect("bitpack");
        let packed_handle = packed_base.packed().clone();

        // Shared patch buffers: patch index = [2], patch value = [65u16] ('A' > 15).
        // With Patches::offset = 0 -> patches row 2; with Patches::offset = 1 -> patches row 1!
        let patch_indices =
            PrimitiveArray::new(Buffer::from(vec![2u32]), Validity::NonNullable).into_array();
        let patch_values =
            PrimitiveArray::new(Buffer::from(vec![65u16]), Validity::NonNullable).into_array();

        let patches_a = Patches::new(
            4,
            0,
            patch_indices.clone(),
            patch_values.clone(),
            None,
            &mut ctx,
        )
        .expect("patches_a");
        let patches_b =
            Patches::new(4, 1, patch_indices, patch_values, None, &mut ctx).expect("patches_b");

        let bp_a = BitPacked::try_new(
            packed_handle.clone(),
            PType::U16,
            Validity::NonNullable,
            Some(patches_a),
            4,
            4,
            0,
        )
        .expect("bp_a")
        .into_array();
        let bp_b = BitPacked::try_new(
            packed_handle,
            PType::U16,
            Validity::NonNullable,
            Some(patches_b),
            4,
            4,
            0,
        )
        .expect("bp_b")
        .into_array();

        let codes_offsets =
            PrimitiveArray::new(Buffer::from(vec![0u32, 1, 2, 3, 4]), Validity::NonNullable)
                .into_array();
        let uncomp_lens =
            PrimitiveArray::new(Buffer::from(vec![1u32; 4]), Validity::NonNullable).into_array();
        let dtype = DType::Utf8(Nullability::NonNullable);

        let onpair_a = OnPair::try_new(
            dtype.clone(),
            dict_bytes.clone(),
            dict_offsets.clone(),
            bp_a,
            codes_offsets.clone(),
            uncomp_lens.clone(),
            Validity::NonNullable,
        )
        .expect("onpair_a")
        .into_array();
        let onpair_b = OnPair::try_new(
            dtype,
            dict_bytes,
            dict_offsets,
            bp_b,
            codes_offsets,
            uncomp_lens,
            Validity::NonNullable,
        )
        .expect("onpair_b")
        .into_array();

        let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
        let da = cache
            .get_or_try_build(&onpair_a, &mut ctx)
            .expect("build a")
            .expect("is onpair");
        let db = cache
            .get_or_try_build(&onpair_b, &mut ctx)
            .expect("build b")
            .expect("is onpair");

        assert!(
            !Arc::ptr_eq(&da, &db),
            "patched BitPacked OnPair arrays with different Patches::offset must not collide"
        );
        assert_eq!(cache.entry_count(), 2);
        assert_eq!(da.row_codes(2), &[65u16]);
        assert_eq!(da.row_codes(1), &[0u16]);
        assert_eq!(db.row_codes(1), &[65u16]);
        assert_eq!(db.row_codes(2), &[0u16]);
    }

    /// Proves that two `OnPair` arrays backed by **distinct buffer allocations**
    /// containing identical bytes hit the same cached `Arc<CompressedOnPairDict>`
    /// (Cold→Hot1 hit when `P1 != P2`), and that differing unused slot 3
    /// (`uncompressed_lengths`) still hits the exact same cache entry.
    #[test]
    fn decoded_onpair_cache_content_hit_across_allocations_and_skips_uncompressed_lengths() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::PrimitiveArray;
        use vortex::array::buffer::BufferHandle;
        use vortex::buffer::Buffer;
        use vortex::dtype::{DType, Nullability};

        let session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();
        let oracle = crate::resources::OracleResources::for_test();
        let idle = oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes;

        // Build two completely independent OnPair allocations with identical contents.
        let cold_arr = make_test_onpair(42, 256, false, &mut ctx);
        let hot1_arr = make_test_onpair(42, 256, false, &mut ctx);
        let cold_view = cold_arr.as_opt::<OnPair>().expect("cold onpair");
        let hot1_view = hot1_arr.as_opt::<OnPair>().expect("hot1 onpair");
        assert_ne!(
            cold_view.dict_bytes().as_ptr(),
            hot1_view.dict_bytes().as_ptr(),
            "Cold and Hot1 inputs must occupy distinct heap allocations"
        );

        let cache = DecodedOnPairCache::new(64 * 1024 * 1024, Some(oracle.metadata()));
        let d_cold = cache
            .get_or_try_build(&cold_arr, &mut ctx)
            .expect("cold build")
            .expect("onpair");
        let d_hot1 = cache
            .get_or_try_build(&hot1_arr, &mut ctx)
            .expect("hot1 lookup")
            .expect("onpair");
        assert!(
            Arc::ptr_eq(&d_cold, &d_hot1),
            "distinct buffer allocations with identical bytes must hit in DecodedOnPairCache"
        );
        assert_eq!(cache.entry_count(), 1);

        // Rebuild an OnPair array with identical dict_bytes, dict_offsets, codes,
        // and codes_offsets, but a completely different slot 3 (`uncompressed_lengths`).
        let alt_uncomp_lens =
            PrimitiveArray::new(Buffer::from(vec![999u32; 256]), Validity::NonNullable)
                .into_array();
        let alt_slot3 = OnPair::try_new(
            DType::Utf8(Nullability::NonNullable),
            BufferHandle::new_host(ByteBuffer::copy_from(cold_view.dict_bytes().as_slice())),
            cold_view.dict_offsets().clone(),
            cold_view.codes().clone(),
            cold_view.codes_offsets().clone(),
            alt_uncomp_lens,
            Validity::NonNullable,
        )
        .expect("alt slot3 onpair")
        .into_array();
        let d_alt = cache
            .get_or_try_build(&alt_slot3, &mut ctx)
            .expect("alt slot3 lookup")
            .expect("onpair");
        assert!(
            Arc::ptr_eq(&d_cold, &d_alt),
            "differing unused slot 3 (uncompressed_lengths) must still hit the same cache entry"
        );
        assert_eq!(cache.entry_count(), 1);

        cache.clear();
        drop((d_cold, d_hot1, d_alt));
        assert_eq!(
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes,
            idle,
            "all OracleMetadataResources charges must return to idle on clear + drop"
        );
    }

    /// Proves that two `OnPair` arrays whose `BitPacked` `codes` child has
    /// identical length (1024), bit width (1), offset (0), no patches, and
    /// identical packed bytes — differing ONLY in `DType` (`U16` vs `U32`) —
    /// produce distinct [`DecodedOnPairCache`] keys and decode to their own
    /// distinct FastLanes-transposed code sequences.
    #[test]
    fn decoded_onpair_cache_distinguishes_bitpacked_u16_vs_u32_identical_bytes() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
        use vortex::array::buffer::BufferHandle;
        use vortex::buffer::Buffer;
        use vortex::dtype::{DType, Nullability, PType};

        let session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        let base_vbv = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();
        let base_onpair =
            vortex_onpair::onpair_compress(&base_vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("base onpair");
        let base_view = base_onpair.as_opt::<OnPair>().expect("onpair");
        let dict_bytes = BufferHandle::new_host(base_view.dict_bytes().clone());
        let dict_offsets = base_view.dict_offsets().clone();

        // 1024 codes at bit_width = 1 require exactly 128 bytes for both U16 and U32,
        // but FastLanes transposes U16 (64 lanes) vs U32 (32 lanes) differently.
        let packed_bytes: Vec<u8> = (0..128u8)
            .map(|i| if i % 4 == 0 { 0x0F } else { 0x00 })
            .collect();
        let packed_handle = BufferHandle::new_host(ByteBuffer::copy_from(packed_bytes));

        let bp_u16 = BitPacked::try_new(
            packed_handle.clone(),
            PType::U16,
            Validity::NonNullable,
            None,
            1,
            1024,
            0,
        )
        .expect("bp_u16")
        .into_array();
        let bp_u32 = BitPacked::try_new(
            packed_handle,
            PType::U32,
            Validity::NonNullable,
            None,
            1,
            1024,
            0,
        )
        .expect("bp_u32")
        .into_array();

        let codes_offsets = PrimitiveArray::new(
            Buffer::from((0u32..=1024u32).collect::<Vec<_>>()),
            Validity::NonNullable,
        )
        .into_array();
        let uncomp_lens =
            PrimitiveArray::new(Buffer::from(vec![1u32; 1024]), Validity::NonNullable).into_array();
        let dtype = DType::Utf8(Nullability::NonNullable);

        let onpair_u16 = OnPair::try_new(
            dtype.clone(),
            dict_bytes.clone(),
            dict_offsets.clone(),
            bp_u16,
            codes_offsets.clone(),
            uncomp_lens.clone(),
            Validity::NonNullable,
        )
        .expect("onpair_u16")
        .into_array();
        let onpair_u32 = OnPair::try_new(
            dtype,
            dict_bytes,
            dict_offsets,
            bp_u32,
            codes_offsets,
            uncomp_lens,
            Validity::NonNullable,
        )
        .expect("onpair_u32")
        .into_array();

        let key_u16 = extract_onpair_key(&onpair_u16).expect("key_u16");
        let key_u32 = extract_onpair_key(&onpair_u32).expect("key_u32");
        assert_ne!(
            key_u16, key_u32,
            "U16 vs U32 BitPacked children with identical packed bytes must produce distinct keys"
        );

        let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
        let d_u16 = cache
            .get_or_try_build(&onpair_u16, &mut ctx)
            .expect("build u16")
            .expect("onpair");
        let d_u32 = cache
            .get_or_try_build(&onpair_u32, &mut ctx)
            .expect("build u32")
            .expect("onpair");
        assert!(
            !Arc::ptr_eq(&d_u16, &d_u32),
            "U16 and U32 BitPacked OnPair arrays must not alias in DecodedOnPairCache"
        );
        assert_eq!(cache.entry_count(), 2);
        let codes_u16: Vec<u16> = (0..1024).map(|r| d_u16.row_codes(r)[0]).collect();
        let codes_u32: Vec<u16> = (0..1024).map(|r| d_u32.row_codes(r)[0]).collect();
        assert_ne!(
            codes_u16, codes_u32,
            "FastLanes U16 vs U32 unpacking of identical packed bytes must differ"
        );
    }

    /// Proves [`buffer_storage_origin`] tracks exact `(path_hash, file_offset)`
    /// across zero-copy `slice()` calls and survives [`RangeCache`] admission
    /// through both the staged zero-copy path and the coalesced sub-slice
    /// `insert_aligned_copy` path.
    ///
    /// # Panics
    ///
    /// Panics if provenance is lost, offset math drifts, or zero-copy staging
    /// breaks when wrapped in [`SegmentExternalOwner`].
    #[test]
    fn range_cache_preserves_storage_origin_across_slices_staging_and_coalesced_copies() {
        use vortex::buffer::{Alignment, BufferMut};

        let cache = RangeCache::new(
            8 * 1024 * 1024,
            crate::resources::OracleResources::for_test().metadata(),
        );
        let path: Arc<str> = Arc::from("tenant/spans/origin.vortex");
        let path_hash = *blake3::hash(path.as_bytes()).as_bytes();

        // 1. Staged zero-copy path: prepare_segment_read followed by
        //    ByteBuffer::from_external_owner must preserve exact pointer for
        //    zero-copy adoption AND preserve (path_hash, file_offset).
        let mut raw = BufferMut::<u8>::with_capacity_aligned(256, Alignment::new(64));
        raw.extend_from_slice(&[0x5Au8; 256]);
        let staged = cache.prepare_segment_read(raw.freeze());
        let staged_ptr = staged.as_ptr();
        let staged_tagged = ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(
                staged,
                StorageOrigin {
                    path_hash,
                    file_offset: 4096,
                    base_ptr: staged_ptr.addr(),
                    base_len: 256,
                },
            ),
            Alignment::new(64),
        );
        assert_eq!(staged_tagged.as_ptr(), staged_ptr);
        assert_eq!(
            buffer_storage_origin(&staged_tagged),
            Some((path_hash, 4096))
        );

        // Zero-copy slice shifts file_offset by the exact relative byte offset.
        let sub_slice = staged_tagged.slice_unaligned(32..96);
        assert_eq!(
            buffer_storage_origin(&sub_slice),
            Some((path_hash, 4096 + 32))
        );
        drop(sub_slice);

        cache.put_segment_buffer_arc(&path, 1, staged_tagged);
        let (hit_bytes, hit_align, hit_origin) = cache
            .get_segment_arc(&path, 1)
            .expect("staged segment must be cached");
        assert_eq!(
            hit_bytes.as_ptr(),
            staged_ptr,
            "staged segment wrapped in SegmentExternalOwner must adopt zero-copy"
        );
        assert_eq!(hit_align, 64);
        assert_eq!(hit_origin, Some((path_hash, 4096)));

        // 2. Coalesced sub-slice path: slicing a larger tagged read buffer
        //    falls through to insert_aligned_copy and must preserve the
        //    sub-slice's exact shifted (path_hash, file_offset).
        let mut coalesced_raw = BufferMut::<u8>::with_capacity_aligned(1024, Alignment::new(64));
        coalesced_raw.extend_from_slice(
            &(0usize..1024)
                .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
                .collect::<Vec<_>>(),
        );
        let coalesced_buf = coalesced_raw.freeze();
        let coalesced_ptr = coalesced_buf.as_ptr();
        let coalesced_tagged = ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(
                coalesced_buf,
                StorageOrigin {
                    path_hash,
                    file_offset: 8192,
                    base_ptr: coalesced_ptr.addr(),
                    base_len: 1024,
                },
            ),
            Alignment::new(64),
        );
        let seg_slice = coalesced_tagged.slice_unaligned(128..384);
        let seg_slice_ptr = seg_slice.as_ptr();
        assert_eq!(
            buffer_storage_origin(&seg_slice),
            Some((path_hash, 8192 + 128))
        );
        cache.put_segment_buffer_arc(&path, 2, seg_slice);
        let (copied_bytes, copied_align, copied_origin) = cache
            .get_segment_arc(&path, 2)
            .expect("coalesced sub-slice must be cached");
        assert_ne!(
            copied_bytes.as_ptr(),
            seg_slice_ptr,
            "shared coalesced sub-slice must copy into an isolated aligned buffer"
        );
        assert_eq!(copied_align, 1);
        assert_eq!(copied_origin, Some((path_hash, 8192 + 128)));
        assert_eq!(
            copied_bytes.as_ref(),
            &coalesced_tagged.as_slice()[128..384]
        );

        // 3. Synthetic untagged buffer returns None from buffer_storage_origin.
        let untagged = ByteBuffer::copy_from([1u8, 2, 3, 4]);
        assert_eq!(buffer_storage_origin(&untagged), None);
    }

    /// Proves [`DecodedOnPairCache`] keys tagged buffers in O(1) via
    /// [`StorageOrigin`]: two distinct buffer allocations carrying matching
    /// `(path_hash, file_offset, len)` hit the same cached entry, distinct
    /// `file_offset` or `path_hash` produce distinct keys even for identical
    /// bytes, and untagged synthetic buffers continue to hit via the BLAKE3
    /// content-hash fallback.
    ///
    /// # Panics
    ///
    /// Panics if `StorageOrigin` keying misses across distinct allocations,
    /// aliases distinct origins, or breaks synthetic BLAKE3 fallback hits.
    #[test]
    fn decoded_onpair_cache_storage_origin_keying_and_content_fallback() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::buffer::BufferHandle;
        use vortex::dtype::{DType, Nullability};

        let session = vortex::session::VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        let base = make_test_onpair(77, 128, false, &mut ctx);
        let base_view = base.as_opt::<OnPair>().expect("onpair");
        let raw_dict = base_view.dict_bytes().as_slice().to_vec();

        let build_with_dict = |dict_buf: ByteBuffer| -> VortexArrayRef {
            OnPair::try_new(
                DType::Utf8(Nullability::NonNullable),
                BufferHandle::new_host(dict_buf),
                base_view.dict_offsets().clone(),
                base_view.codes().clone(),
                base_view.codes_offsets().clone(),
                base_view.uncompressed_lengths().clone(),
                Validity::NonNullable,
            )
            .expect("onpair")
            .into_array()
        };

        let tag_buf = |bytes: &[u8], path_hash: [u8; 32], file_offset: u64| -> ByteBuffer {
            let owned = ByteBuffer::copy_from(bytes);
            let alignment = owned.alignment();
            let base_ptr = owned.as_ptr().addr();
            let base_len = owned.len();
            ByteBuffer::from_external_owner(
                SegmentExternalOwner::from_byte_buffer(
                    owned,
                    StorageOrigin {
                        path_hash,
                        file_offset,
                        base_ptr,
                        base_len,
                    },
                ),
                alignment,
            )
        };

        let path_a = *blake3::hash(b"tenant/a.vortex").as_bytes();
        let path_b = *blake3::hash(b"tenant/b.vortex").as_bytes();

        // Two distinct allocations with identical (path_hash, file_offset, len)
        // simulate Cold read -> Hot 1 RangeCache hit.
        let dict_cold = tag_buf(&raw_dict, path_a, 16_384);
        let dict_hot1 = tag_buf(&raw_dict, path_a, 16_384);
        assert_ne!(
            dict_cold.as_ptr(),
            dict_hot1.as_ptr(),
            "Cold and Hot 1 buffers must be distinct allocations"
        );
        let arr_cold = build_with_dict(dict_cold);
        let arr_hot1 = build_with_dict(dict_hot1);

        // Distinct file_offset and distinct path_hash with identical bytes must
        // produce distinct keys, proving StorageOrigin (not raw bytes) is hashed.
        let arr_other_offset = build_with_dict(tag_buf(&raw_dict, path_a, 32_768));
        let arr_other_path = build_with_dict(tag_buf(&raw_dict, path_b, 16_384));

        // Synthetic untagged buffers with identical bytes hit via BLAKE3 fallback.
        let arr_synth_1 = build_with_dict(ByteBuffer::copy_from(raw_dict.as_slice()));
        let arr_synth_2 = build_with_dict(ByteBuffer::copy_from(raw_dict.as_slice()));

        let key_cold = extract_onpair_key(&arr_cold).expect("key cold");
        let key_hot1 = extract_onpair_key(&arr_hot1).expect("key hot1");
        let key_other_offset = extract_onpair_key(&arr_other_offset).expect("key other offset");
        let key_other_path = extract_onpair_key(&arr_other_path).expect("key other path");
        let key_synth_1 = extract_onpair_key(&arr_synth_1).expect("key synth 1");
        let key_synth_2 = extract_onpair_key(&arr_synth_2).expect("key synth 2");

        assert_eq!(key_cold, key_hot1);
        assert_ne!(key_cold, key_other_offset);
        assert_ne!(key_cold, key_other_path);
        assert_ne!(key_other_offset, key_other_path);
        assert_eq!(key_synth_1, key_synth_2);
        assert_ne!(key_cold, key_synth_1);

        let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
        let d_cold = cache
            .get_or_try_build(&arr_cold, &mut ctx)
            .expect("cold")
            .expect("onpair");
        let d_hot1 = cache
            .get_or_try_build(&arr_hot1, &mut ctx)
            .expect("hot1")
            .expect("onpair");
        assert!(
            Arc::ptr_eq(&d_cold, &d_hot1),
            "Cold -> Hot 1 must hit via StorageOrigin across distinct allocations"
        );

        let d_other_offset = cache
            .get_or_try_build(&arr_other_offset, &mut ctx)
            .expect("other offset")
            .expect("onpair");
        assert!(!Arc::ptr_eq(&d_cold, &d_other_offset));

        let d_other_path = cache
            .get_or_try_build(&arr_other_path, &mut ctx)
            .expect("other path")
            .expect("onpair");
        assert!(!Arc::ptr_eq(&d_cold, &d_other_path));

        let d_synth_1 = cache
            .get_or_try_build(&arr_synth_1, &mut ctx)
            .expect("synth 1")
            .expect("onpair");
        let d_synth_2 = cache
            .get_or_try_build(&arr_synth_2, &mut ctx)
            .expect("synth 2")
            .expect("onpair");
        assert!(
            Arc::ptr_eq(&d_synth_1, &d_synth_2),
            "untagged synthetic buffers must still hit via BLAKE3 content fallback"
        );
        assert_eq!(cache.entry_count(), 4);
    }

    /// Tags a raw byte slice with a [`SegmentExternalOwner`] carrying
    /// [`StorageOrigin`] provenance `(path_hash, file_offset)`.
    fn tag_bytes_with_origin(bytes: &[u8], path_hash: [u8; 32], file_offset: u64) -> ByteBuffer {
        let owned = ByteBuffer::copy_from(bytes);
        let alignment = owned.alignment();
        let base_ptr = owned.as_ptr().addr();
        let base_len = owned.len();
        ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(
                owned,
                StorageOrigin {
                    path_hash,
                    file_offset,
                    base_ptr,
                    base_len,
                },
            ),
            alignment,
        )
    }

    /// Rebuilds every non-empty payload buffer of an [`OnPair`] array
    /// (`dict_bytes`, `dict_offsets`, `codes`, `codes_offsets`,
    /// `uncompressed_lengths`, and optional `validity` array) backed by
    /// [`SegmentExternalOwner`] provenance under `(path_hash, base_offset)`.
    ///
    /// # Panics
    ///
    /// Panics if executing child arrays to canonical form or rebuilding the
    /// `OnPair` array fails.
    pub(crate) fn tag_onpair_with_origin(
        source: &VortexArrayRef,
        path_hash: [u8; 32],
        base_offset: u64,
        ctx: &mut ExecutionCtx,
    ) -> VortexArrayRef {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{BoolArray, PrimitiveArray};
        use vortex::buffer::BitBuffer;

        let view = source.as_opt::<OnPair>().expect("onpair");
        let mut cursor = base_offset;
        let mut next_tagged = |bytes: &[u8]| -> ByteBuffer {
            let off = cursor;
            cursor = cursor.saturating_add(bytes.len() as u64 + 64);
            tag_bytes_with_origin(bytes, path_hash, off)
        };
        let dict_bytes = BufferHandle::new_host(next_tagged(view.dict_bytes().as_slice()));
        let mut tag_prim = |child: &VortexArrayRef| -> VortexArrayRef {
            let prim = child
                .clone()
                .execute::<PrimitiveArray>(ctx)
                .expect("execute primitive child");
            let tagged = next_tagged(prim.buffer_handle().as_host().as_slice());
            PrimitiveArray::from_byte_buffer(tagged, prim.ptype(), Validity::NonNullable)
                .into_array()
        };

        let dict_offsets = tag_prim(view.dict_offsets());
        let codes = tag_prim(view.codes());
        let codes_offsets = tag_prim(view.codes_offsets());
        let uncompressed_lengths = tag_prim(view.uncompressed_lengths());
        let validity = match view.array().validity().expect("validity") {
            Validity::Array(arr) => {
                let bool_arr = arr.execute::<BoolArray>(ctx).expect("execute validity");
                let bit_buf = bool_arr.to_bit_buffer();
                let raw = bit_buf.inner().as_slice();
                let tagged = next_tagged(raw);
                let bits = BitBuffer::new(tagged, bool_arr.len());
                Validity::Array(BoolArray::new(bits, Validity::NonNullable).into_array())
            }
            other => other,
        };
        OnPair::try_new(
            view.dtype().clone(),
            dict_bytes,
            dict_offsets,
            codes,
            codes_offsets,
            uncompressed_lengths,
            validity,
        )
        .expect("rebuild tagged onpair")
        .into_array()
    }

    /// Verifies [`DecodedOnPairCache::get_or_decode_varbinview`] hit/miss
    /// behavior, [`DecodedOnPairCache::peek_decoded`], single-charge concurrent
    /// borrowing, LRU eviction while a live borrower holds an `Arc`, OOM
    /// refusal, and final-drop ledger release against a real
    /// [`OracleMetadataResources`] ledger.
    ///
    /// # Panics
    ///
    /// Panics if `OnPair` compression, decoding, byte accounting, ledger
    /// tracking, or LRU eviction fails.
    #[test]
    fn decoded_onpair_cache_varbinview_hit_miss_accounting_and_lru_eviction() {
        use vortex::array::VortexSessionExecute as _;
        use vortex::session::VortexSession;

        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = DecodedOnPairCache::new(16 * 1024 * 1024, Some(oracle.metadata()));
        let tenant = *blake3::hash(b"tenants/t1/hits/00001.vortex").as_bytes();

        let raw0 = make_test_onpair(0, 96, false, &mut ctx);
        let arr0 = tag_onpair_with_origin(&raw0, tenant, 4096, &mut ctx);
        assert!(!cache.peek_decoded(&arr0), "cold array must not peek-hit");

        let dec0_a = cache
            .get_or_decode_varbinview(&arr0, &mut ctx)
            .expect("first decode");
        assert!(
            dec0_a.is_cache_charged(),
            "cached entry must carry reservation"
        );
        assert!(cache.peek_decoded(&arr0), "cached array must peek-hit");
        let bytes0 = dec0_a.retained_bytes();
        let min_views = 96 * 16;
        let data_sum: usize = dec0_a.data_buffers().iter().map(BufferHandle::len).sum();
        assert!(
            bytes0 >= min_views + data_sum + size_of::<VarBinViewArray>(),
            "retained bytes ({bytes0}) must never undercount views + data + struct"
        );
        assert_eq!(
            cache.total_bytes(),
            bytes0 + ENTRY_STRUCTURAL_BYTES,
            "cache total_bytes must equal retained payload + structural overhead"
        );
        assert_eq!(
            used(),
            idle + bytes0 + ENTRY_STRUCTURAL_BYTES,
            "Oracle ledger must reflect exact single payload + structural charge"
        );
        let st1 = cache.stats();
        assert_eq!(st1.decoded_misses, 1);
        assert_eq!(st1.decoded_hits, 0);

        // Repeat/concurrent borrow returns Arc::clone with ZERO additional ledger charge.
        let dec0_b = cache
            .get_or_decode_varbinview(&arr0, &mut ctx)
            .expect("second decode");
        assert!(
            Arc::ptr_eq(&dec0_a, &dec0_b),
            "repeat get_or_decode_varbinview must return Arc::clone hit"
        );
        assert_eq!(
            used(),
            idle + bytes0 + ENTRY_STRUCTURAL_BYTES,
            "second borrower must not duplicate ledger charge"
        );
        let st2 = cache.stats();
        assert_eq!(st2.decoded_hits, 1);
        assert_eq!(st2.decoded_misses, 1);
        drop(dec0_b);

        // Evict from cache while `dec0_a` is still borrowed: structural charge
        // drops immediately, while payload reservation stays held until `dec0_a` drops!
        cache.clear();
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(
            used(),
            idle + bytes0,
            "evicted entry with live borrower must keep payload charged until final Arc drops"
        );
        drop(dec0_a);
        assert_eq!(
            used(),
            idle,
            "final Arc drop must release payload reservation back to idle"
        );

        // Nullable array must also charge its validity bitmap.
        let raw_null = make_test_onpair(1, 96, true, &mut ctx);
        let arr_null = tag_onpair_with_origin(&raw_null, tenant, 65_536, &mut ctx);
        let dec_null = cache
            .get_or_decode_varbinview(&arr_null, &mut ctx)
            .expect("nullable decode");
        let null_data_sum: usize = dec_null.data_buffers().iter().map(BufferHandle::len).sum();
        assert!(
            dec_null.retained_bytes()
                >= 96 * 16 + null_data_sum + 96usize.div_ceil(8) + size_of::<VarBinViewArray>(),
            "nullable retained bytes ({}) must include validity bitmap",
            dec_null.retained_bytes()
        );
        drop(dec_null);
        cache.clear();
        assert_eq!(used(), idle);

        // OOM refusal: exhaust Oracle metadata budget so caching is refused
        // cleanly while decoding still succeeds uncached (`is_cache_charged() == false`).
        {
            let snap = oracle.snapshot().expect("snapshot");
            let remaining = snap
                .plan
                .managed_memory_bytes
                .saturating_sub(snap.oracle_memory_used_bytes);
            let _exhaust = oracle
                .metadata()
                .try_reserve_metadata(remaining)
                .expect("reserve remaining budget");
            let uncached = cache
                .get_or_decode_varbinview(&arr0, &mut ctx)
                .expect("OOM decode still succeeds uncached");
            assert!(
                !uncached.is_cache_charged(),
                "OOM refusal must return uncached entry"
            );
            assert_eq!(
                cache.entry_count(),
                0,
                "OOM refusal must not insert into cache"
            );
        }
        assert_eq!(used(), idle);

        // Find 3 distinct origin-tagged arrays landing in the exact same shard and test LRU eviction.
        let mut same_shard: Vec<VortexArrayRef> = Vec::new();
        let mut target_shard: Option<usize> = None;
        for seed in 10..2000 {
            let raw = make_test_onpair(seed, 96, false, &mut ctx);
            let candidate = tag_onpair_with_origin(
                &raw,
                tenant,
                u64::try_from(seed).expect("fits u64") * 1_000_000,
                &mut ctx,
            );
            let key = extract_decoded_dict_key(&candidate).expect("decoded key");
            let shard = DecodedOnPairCache::shard_index(key);
            if target_shard.is_none() {
                target_shard = Some(shard);
            }
            if target_shard == Some(shard) {
                same_shard.push(candidate);
                if same_shard.len() == 3 {
                    break;
                }
            }
        }
        assert_eq!(same_shard.len(), 3, "must find 3 arrays in the same shard");

        let single_entry_bytes = {
            let probe = DecodedOnPairCache::new(16 * 1024 * 1024, None);
            let d = probe
                .get_or_decode_varbinview(&same_shard[0], &mut ctx)
                .expect("probe");
            d.retained_bytes() + ENTRY_STRUCTURAL_BYTES
        };
        // Per-shard ceiling fits 2 entries, not 3.
        let tight_shard_limit = single_entry_bytes * 2 + single_entry_bytes / 2;
        let tight_cache = DecodedOnPairCache::new(
            tight_shard_limit * DECODED_ONPAIR_SHARDS,
            Some(oracle.metadata()),
        );

        let a0 = tight_cache
            .get_or_decode_varbinview(&same_shard[0], &mut ctx)
            .expect("insert 0");
        let a1 = tight_cache
            .get_or_decode_varbinview(&same_shard[1], &mut ctx)
            .expect("insert 1");
        // Touch a0 so a1 becomes LRU.
        let a0_hit = tight_cache
            .get_or_decode_varbinview(&same_shard[0], &mut ctx)
            .expect("touch 0");
        assert!(Arc::ptr_eq(&a0, &a0_hit));

        // Inserting a2 must evict a1 (LRU), keeping a0 and a2.
        let a2 = tight_cache
            .get_or_decode_varbinview(&same_shard[2], &mut ctx)
            .expect("insert 2");
        assert!(
            tight_cache.peek_decoded(&same_shard[0]),
            "MRU entry a0 must remain"
        );
        assert!(
            !tight_cache.peek_decoded(&same_shard[1]),
            "LRU entry a1 must be evicted"
        );
        assert!(
            tight_cache.peek_decoded(&same_shard[2]),
            "new entry a2 must be resident"
        );
        assert_eq!(tight_cache.entry_count(), 2);
        assert!(tight_cache.stats().evictions >= 1);
        // Evicted a1 still held by borrower keeps its payload charged on the ledger!
        assert_eq!(
            used(),
            idle + a0.retained_bytes()
                + a1.retained_bytes()
                + a2.retained_bytes()
                + 2 * ENTRY_STRUCTURAL_BYTES
        );
        drop(a1);
        assert_eq!(
            used(),
            idle + a0.retained_bytes() + a2.retained_bytes() + 2 * ENTRY_STRUCTURAL_BYTES
        );
        drop(a0_hit);
        drop(a0);
        drop(a2);
        tight_cache.clear();
        assert_eq!(used(), idle);
    }

    /// Verifies that:
    /// 1. [`DecodedDictRepr::Compressed`] and [`DecodedDictRepr::Decoded`]
    ///    never collide;
    /// 2. Distinct tenant [`StorageOrigin`] paths remain structurally isolated;
    /// 3. Origin-free (synthetic) arrays bypass [`DecodedOnPairCache`] for
    ///    decoded entries so distinct tenants can never alias;
    /// 4. Varying `uncompressed_lengths` and varying source `DType` (`Utf8` vs
    ///    `Binary`, `NonNullable` vs `Nullable`) independently produce distinct
    ///    decoded cache keys.
    ///
    /// # Panics
    ///
    /// Panics if keys collide, origin-free arrays are cached, or tenant
    /// isolation fails.
    #[test]
    fn decoded_onpair_cache_repr_origin_dtype_lengths_and_tenant_isolation() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::PrimitiveArray;
        use vortex::dtype::{DType, Nullability};
        use vortex::session::VortexSession;

        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();
        let base_untagged = make_test_onpair(88, 64, false, &mut ctx);

        // 1. Origin-free arrays MUST bypass Decoded caching completely.
        assert!(
            extract_decoded_dict_key(&base_untagged).is_none(),
            "origin-free OnPair array must not produce a Decoded cache key"
        );
        let cache = DecodedOnPairCache::new(16 * 1024 * 1024, None);
        let uncached_1 = cache
            .get_or_decode_varbinview(&base_untagged, &mut ctx)
            .expect("uncached 1");
        let uncached_2 = cache
            .get_or_decode_varbinview(&base_untagged, &mut ctx)
            .expect("uncached 2");
        assert!(
            !Arc::ptr_eq(&uncached_1, &uncached_2),
            "origin-free arrays must bypass cache and return distinct Arcs"
        );
        assert!(!cache.peek_decoded(&base_untagged));
        assert_eq!(cache.entry_count(), 0);

        // 2. Same tenant StorageOrigin across distinct allocations hits; distinct
        //    tenant StorageOrigin paths stay isolated; Compressed vs Decoded stay isolated.
        let tenant_a = *blake3::hash(b"tenants/tenant-a/hits/00001.vortex").as_bytes();
        let tenant_b = *blake3::hash(b"tenants/tenant-b/hits/00001.vortex").as_bytes();
        let arr_a1 = tag_onpair_with_origin(&base_untagged, tenant_a, 4096, &mut ctx);
        let arr_a2 = tag_onpair_with_origin(&base_untagged, tenant_a, 4096, &mut ctx);
        let arr_b = tag_onpair_with_origin(&base_untagged, tenant_b, 4096, &mut ctx);

        let k_a_comp = extract_onpair_key(&arr_a1).expect("comp key a");
        let k_a_dec = extract_decoded_dict_key(&arr_a1).expect("dec key a");
        let k_b_dec = extract_decoded_dict_key(&arr_b).expect("dec key b");
        assert_ne!(k_a_comp, k_a_dec);
        assert_ne!(k_a_dec, k_b_dec);

        let comp_a = cache
            .get_or_try_build(&arr_a1, &mut ctx)
            .expect("comp a")
            .expect("onpair");
        let dec_a1 = cache
            .get_or_decode_varbinview(&arr_a1, &mut ctx)
            .expect("dec a1");
        let dec_a2 = cache
            .get_or_decode_varbinview(&arr_a2, &mut ctx)
            .expect("dec a2");
        let dec_b = cache
            .get_or_decode_varbinview(&arr_b, &mut ctx)
            .expect("dec b");

        assert!(Arc::ptr_eq(&dec_a1, &dec_a2));
        assert!(!Arc::ptr_eq(&dec_a1, &dec_b));
        let comp_a2 = cache
            .get_or_try_build(&arr_a2, &mut ctx)
            .expect("comp a2")
            .expect("onpair");
        assert!(Arc::ptr_eq(&comp_a, &comp_a2));
        assert_eq!(cache.entry_count(), 3);

        // 3. Varying source DType (Utf8 vs Binary, NonNullable vs Nullable)
        //    with identical buffers/origins must produce distinct Decoded keys.
        let a1_view = arr_a1.as_opt::<OnPair>().expect("onpair");
        let arr_binary = OnPair::try_new(
            DType::Binary(Nullability::NonNullable),
            BufferHandle::new_host(a1_view.dict_bytes().clone()),
            a1_view.dict_offsets().clone(),
            a1_view.codes().clone(),
            a1_view.codes_offsets().clone(),
            a1_view.uncompressed_lengths().clone(),
            Validity::NonNullable,
        )
        .expect("binary onpair")
        .into_array();
        let arr_nullable_utf8 = OnPair::try_new(
            DType::Utf8(Nullability::Nullable),
            BufferHandle::new_host(a1_view.dict_bytes().clone()),
            a1_view.dict_offsets().clone(),
            a1_view.codes().clone(),
            a1_view.codes_offsets().clone(),
            a1_view.uncompressed_lengths().clone(),
            Validity::AllValid,
        )
        .expect("nullable utf8 onpair")
        .into_array();
        let k_bin = extract_decoded_dict_key(&arr_binary).expect("binary key");
        let k_null_utf8 = extract_decoded_dict_key(&arr_nullable_utf8).expect("nullable utf8 key");
        assert_ne!(
            k_a_dec, k_bin,
            "Binary vs Utf8 must produce distinct Decoded keys"
        );
        assert_ne!(
            k_a_dec, k_null_utf8,
            "Nullable vs NonNullable must produce distinct Decoded keys"
        );
        assert_ne!(k_bin, k_null_utf8);

        // 4. Varying uncompressed_lengths independently must produce a distinct Decoded key.
        let orig_lengths = a1_view
            .uncompressed_lengths()
            .clone()
            .execute::<PrimitiveArray>(&mut ctx)
            .expect("lengths prim");
        let alt_lengths_buf = tag_bytes_with_origin(
            orig_lengths.buffer_handle().as_host().as_slice(),
            tenant_a,
            999_999,
        );
        let alt_lengths = PrimitiveArray::from_byte_buffer(
            alt_lengths_buf,
            orig_lengths.ptype(),
            Validity::NonNullable,
        )
        .into_array();
        let arr_alt_lengths = OnPair::try_new(
            DType::Utf8(Nullability::NonNullable),
            BufferHandle::new_host(a1_view.dict_bytes().clone()),
            a1_view.dict_offsets().clone(),
            a1_view.codes().clone(),
            a1_view.codes_offsets().clone(),
            alt_lengths,
            Validity::NonNullable,
        )
        .expect("alt lengths onpair")
        .into_array();
        let k_alt_len = extract_decoded_dict_key(&arr_alt_lengths).expect("alt lengths key");
        assert_ne!(
            k_a_dec, k_alt_len,
            "distinct uncompressed_lengths must produce distinct Decoded keys"
        );
    }

    /// Verifies that [`measure_varbinview_retained_bytes`] accurately accounts
    /// for trailing spare capacity on uniquely owned buffers, sliced
    /// [`VarBinViewArray`] allocations, and shared backing buffers without
    /// undercounting or double-counting.
    ///
    /// # Panics
    ///
    /// Panics if constructing test arrays or byte accounting assertions fail.
    #[test]
    fn measure_varbinview_retained_bytes_accounts_for_spare_capacity_slices_and_shared_buffers() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::varbinview::BinaryView;
        use vortex::buffer::ByteBufferMut;
        use vortex::dtype::{DType, Nullability};
        use vortex::session::VortexSession;

        // 1. Buffer with large trailing spare capacity (64 KiB allocated, 64 B used),
        //    both uniquely owned AND shared with an external clone, is compacted to
        //    its exact tight allocation so the 64 KiB backing is released and exact
        //    retained bytes match payload + views + overhead.
        let mut spare_buf = ByteBufferMut::with_capacity(64 * 1024);
        let payload = b"https://spare-capacity.wyrd.example/resource/long-path-segment-01";
        spare_buf.extend_from_slice(payload);
        let frozen_data = spare_buf.freeze();
        let _shared_clone = frozen_data.clone();
        assert_eq!(frozen_data.len(), payload.len());
        let view = BinaryView::make_view(payload, 0, 0);
        let views_buf = vortex::buffer::Buffer::from_iter([view]).into_byte_buffer();
        let vbv_spare = VarBinViewArray::new_handle(
            BufferHandle::new_host(views_buf),
            Arc::from([BufferHandle::new_host(frozen_data)]),
            DType::Utf8(Nullability::NonNullable),
            Validity::NonNullable,
        );
        let (compacted_spare, spare_bytes) = measure_varbinview_retained_bytes(vbv_spare);
        // Verify the compacted buffers dropped the 64 KiB parent allocation and
        // recorded exact backing capacities (including Vortex allocator rounding).
        let compacted_parts = compacted_spare.into_data_parts();
        let compacted_views = compacted_parts.views.unwrap_host();
        let compacted_data = compacted_parts.buffers[0].as_host().clone();
        drop(compacted_parts.buffers);
        let views_cap = compacted_views
            .try_into_mut()
            .expect("uniquely owned views")
            .capacity();
        let data_cap = compacted_data
            .try_into_mut()
            .expect("uniquely owned data")
            .capacity();
        assert!(
            data_cap < 1024,
            "compacted buffer must drop 64 KiB parent allocation, got capacity {data_cap}"
        );
        let expected_spare =
            size_of::<VarBinViewArray>() + size_of::<BufferHandle>() + views_cap + data_cap;
        assert_eq!(
            spare_bytes, expected_spare,
            "compacted spare/shared buffer must retain exact backing capacity"
        );

        // 2. Nonzero-offset sliced VarBinViewArray compacts its views to drop the
        //    retained 4-element prefix so retained bytes equal exact backing capacities.
        let session = VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let rows: Vec<String> = (0..64)
            .map(|i| format!("https://sliced-array.wyrd.example/v1/items/{i:04}/payload-body"))
            .collect();
        let full = VarBinViewArray::from_iter_str(rows.iter().map(String::as_str));
        let sliced = full
            .into_array()
            .slice(4..12)
            .expect("slice")
            .execute::<VarBinViewArray>(&mut ctx)
            .expect("execute sliced vbv");
        let (compacted_sliced, sliced_bytes) = measure_varbinview_retained_bytes(sliced);
        let n_data_bufs = compacted_sliced.data_buffers().len();
        let sliced_parts = compacted_sliced.into_data_parts();
        let sliced_views_cap = sliced_parts
            .views
            .unwrap_host()
            .try_into_mut()
            .expect("uniquely owned views")
            .capacity();
        let sliced_data_bufs: Vec<ByteBuffer> = sliced_parts
            .buffers
            .iter()
            .map(|h| h.as_host().clone())
            .collect();
        drop(sliced_parts.buffers);
        let sliced_data_cap: usize = sliced_data_bufs
            .into_iter()
            .map(|b| b.try_into_mut().expect("uniquely owned data").capacity())
            .sum();
        assert!(
            sliced_views_cap < 64 * 16,
            "compacted views buffer must drop the 4-element slice prefix, got {sliced_views_cap}"
        );
        let expected_sliced = size_of::<VarBinViewArray>()
            + n_data_bufs * size_of::<BufferHandle>()
            + sliced_views_cap
            + sliced_data_cap;
        assert_eq!(
            sliced_bytes, expected_sliced,
            "compacted nonzero-offset slice must drop retained prefix and match exact backing capacities"
        );

        // 3. Shared backing buffers (two handles referencing the same SegmentExternalOwner)
        //    must be deduplicated and never double-counted.
        let backing_raw = vec![b'x'; 16 * 1024];
        let tenant = *blake3::hash(b"tenants/t1/shared.vortex").as_bytes();
        let shared_buf = tag_bytes_with_origin(&backing_raw, tenant, 0);
        let sub_a = shared_buf.slice(0..4096);
        let sub_b = shared_buf.slice(4096..8192);
        let v_a = BinaryView::make_view(&backing_raw[..32], 0, 0);
        let v_b = BinaryView::make_view(&backing_raw[..32], 1, 0);
        let views_shared = vortex::buffer::Buffer::from_iter([v_a, v_b]).into_byte_buffer();
        let vbv_shared = VarBinViewArray::new_handle(
            BufferHandle::new_host(views_shared),
            Arc::from([BufferHandle::new_host(sub_a), BufferHandle::new_host(sub_b)]),
            DType::Utf8(Nullability::NonNullable),
            Validity::NonNullable,
        );
        let (_vbv_shared, shared_bytes) = measure_varbinview_retained_bytes(vbv_shared);
        assert!(
            (16 * 1024..24 * 1024).contains(&shared_bytes),
            "shared backing SegmentExternalOwner must be counted once (~16 KiB), got {shared_bytes}"
        );
    }

    /// Proves that stable `(DataTenantId, ObjectIdentity, SegmentId)` keying
    /// caches decoded dictionaries in O(1) without array-tree metadata
    /// formatting, isolates distinct tenants with identical object/segment
    /// identities, and populates [`ImmutableFileCache::flat_dicts`].
    ///
    /// # Panics
    ///
    /// Panics if tenant isolation fails, stable-key lookup misses, or
    /// `FlatDict` admission fails.
    #[test]
    fn stable_segment_identity_caches_decoded_dict_and_populates_flat_dict() {
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinArray;
        use vortex::dtype::{DType, Nullability};

        let session = vortex::session::VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let tenant_a = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant a");
        let tenant_b = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant b");
        let object = ObjectIdentity::from_path("warehouse/hits/part-000.vortex", None);

        let mut tag_varbin = |tenant_id: DataTenantId, segment_id: u32| -> VortexArrayRef {
            let raw_bytes = b"alphabeta".to_vec();
            let raw_offsets: Vec<u32> = vec![0, 5, 9];
            let offsets_bytes: Vec<u8> = raw_offsets.iter().flat_map(|v| v.to_le_bytes()).collect();
            let tag = |data: &[u8], file_offset: u64| -> ByteBuffer {
                let buf = ByteBuffer::copy_from(data);
                let align = buf.alignment();
                let origin = StorageOrigin {
                    path_hash: object.to_bytes(),
                    file_offset,
                    base_ptr: buf.as_ptr().addr(),
                    base_len: buf.len(),
                };
                let identity = SegmentIdentity {
                    tenant_id,
                    object,
                    segment_id,
                };
                ByteBuffer::from_external_owner(
                    SegmentExternalOwner::from_byte_buffer_with_identity(buf, origin, identity),
                    align,
                )
            };
            let offsets_prim = vortex::array::arrays::PrimitiveArray::from_byte_buffer(
                tag(&offsets_bytes, 0),
                vortex::dtype::PType::U32,
                Validity::NonNullable,
            );
            VarBinArray::try_new(
                offsets_prim.into_array(),
                tag(&raw_bytes, 64),
                DType::Utf8(Nullability::NonNullable),
                Validity::NonNullable,
                &mut ctx,
            )
            .expect("valid VarBinArray")
            .into_array()
        };

        let arr_a1 = tag_varbin(tenant_a, 7);
        let arr_a2 = tag_varbin(tenant_a, 7);
        let arr_b = tag_varbin(tenant_b, 7);

        let (key_a1, id_a1) =
            extract_stable_segment_dict_key(&arr_a1, DecodedDictRepr::Decoded).expect("key a1");
        let (key_a2, _) =
            extract_stable_segment_dict_key(&arr_a2, DecodedDictRepr::Decoded).expect("key a2");
        let (key_b, _) =
            extract_stable_segment_dict_key(&arr_b, DecodedDictRepr::Decoded).expect("key b");
        assert_eq!(
            key_a1, key_a2,
            "same (tenant, object, segment_id) must match"
        );
        assert_ne!(
            key_a1, key_b,
            "distinct tenants must never share a cache key"
        );
        assert_eq!(id_a1.tenant_id, tenant_a);
        assert_eq!(id_a1.segment_id, 7);

        let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, None));
        let onpair_cache = DecodedOnPairCache::new(4 << 20, None)
            .with_immutable_file_cache(Arc::clone(&file_cache));
        let first = onpair_cache
            .get_or_decode_varbinview(&arr_a1, &mut ctx)
            .expect("first decode");
        let second = onpair_cache
            .get_or_decode_varbinview(&arr_a2, &mut ctx)
            .expect("second decode");
        let flat_first = first
            .flat_dict()
            .expect("first lookup must borrow from ImmutableFileCache FlatDict");
        let flat_second = second
            .flat_dict()
            .expect("second lookup must borrow from ImmutableFileCache FlatDict");
        assert!(
            Arc::ptr_eq(flat_first, flat_second),
            "second lookup must hit ImmutableFileCache FlatDict via stable SegmentIdentity without duplicate legacy ownership"
        );
        let flat = file_cache
            .get_flat_dict(&FlatDictKey {
                tenant_id: tenant_a,
                object,
                col_id: 7,
                dict_slice_id: 7,
            })
            .expect("ImmutableFileCache flat_dicts must be populated");
        assert!(Arc::ptr_eq(flat_first, &flat));
        assert_eq!(flat.value().get_bytes(0), Some(b"alpha".as_slice()));
        assert_eq!(flat.value().get_bytes(1), Some(b"beta".as_slice()));
        assert!(
            file_cache
                .get_flat_dict(&FlatDictKey {
                    tenant_id: tenant_b,
                    object,
                    col_id: 7,
                    dict_slice_id: 7,
                })
                .is_none(),
            "tenant B must never see tenant A's FlatDict"
        );
    }

    /// Parameterized 4-case dictionary schema matrix on `DecodedOnPairCache` +
    /// `ImmutableFileCache` covering:
    /// (a) non-nullable `Utf8`,
    /// (b) nullable `Utf8` all-valid,
    /// (c) nullable `Utf8` with NULLs (clean `VarBinView` fallback without
    ///     corrupting NULLs or returning a hard execution error), and
    /// (d) `Binary` / `BinaryView` / `LargeBinary` with non-UTF-8 bytes,
    /// plus warm-read counter invariants and zero-copy Arrow/Vortex pointer
    /// identity.
    #[test]
    fn flat_dict_schema_matrix_invariants_and_zero_copy() {
        use arrow::array::{
            Array as _, BinaryArray, BinaryViewArray, LargeBinaryArray, StringArray,
        };
        use arrow::datatypes::{DataType, Field};
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinArray;
        use vortex::dtype::{DType, Nullability};

        let session = vortex::session::VortexSession::empty();
        let mut ctx = session.create_execution_ctx();
        let tenant = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant");
        let object = ObjectIdentity::from_path("warehouse/matrix/part-000.vortex", None);
        let file_cache = Arc::new(ImmutableFileCache::new(4 * 1024 * 1024, None));
        let dict_cache = DecodedOnPairCache::new(1024 * 1024, None)
            .with_immutable_file_cache(Arc::clone(&file_cache));

        let tag_buf = |data: &[u8], segment_id: u32, file_offset: u64| -> ByteBuffer {
            let buf = ByteBuffer::copy_from(data);
            let align = buf.alignment();
            let origin = StorageOrigin {
                path_hash: object.to_bytes(),
                file_offset,
                base_ptr: buf.as_ptr().addr(),
                base_len: buf.len(),
            };
            let identity = SegmentIdentity {
                tenant_id: tenant,
                object,
                segment_id,
            };
            ByteBuffer::from_external_owner(
                SegmentExternalOwner::from_byte_buffer_with_identity(buf, origin, identity),
                align,
            )
        };

        let make_tagged_varbin = |entries: &[&[u8]],
                                  dtype: DType,
                                  validity: Validity,
                                  segment_id: u32,
                                  ctx: &mut ExecutionCtx|
         -> VortexArrayRef {
            let mut raw_bytes = Vec::new();
            let mut raw_offsets = vec![0_u32];
            for e in entries {
                raw_bytes.extend_from_slice(e);
                raw_offsets.push(u32::try_from(raw_bytes.len()).expect("fits u32"));
            }
            let offsets_bytes: Vec<u8> = raw_offsets.iter().flat_map(|v| v.to_le_bytes()).collect();
            let offsets_prim = vortex::array::arrays::PrimitiveArray::from_byte_buffer(
                tag_buf(&offsets_bytes, segment_id, 0),
                vortex::dtype::PType::U32,
                Validity::NonNullable,
            );
            VarBinArray::new(
                offsets_prim.into_array(),
                tag_buf(&raw_bytes, segment_id, 64),
                dtype,
                validity,
                ctx,
            )
            .into_array()
        };

        // Cases (a) non-nullable Utf8 and (b) nullable Utf8 all-valid.
        for (idx, (nullable, segment_id)) in
            [(false, 10_u32), (true, 11_u32)].into_iter().enumerate()
        {
            let dtype = DType::Utf8(if nullable {
                Nullability::Nullable
            } else {
                Nullability::NonNullable
            });
            let validity = if nullable {
                Validity::AllValid
            } else {
                Validity::NonNullable
            };
            let src = make_tagged_varbin(
                &[b"alpha-long-value", b"beta-long-value"],
                dtype,
                validity,
                segment_id,
                &mut ctx,
            );
            let before_cold = file_cache.dict_hot_path_stats();
            let first = dict_cache
                .get_or_decode_varbinview(&src, &mut ctx)
                .expect("cold decode");
            let after_cold = file_cache.dict_hot_path_stats();
            assert_eq!(
                after_cold.flat_dict_builds - before_cold.flat_dict_builds,
                1,
                "case {idx}: cold decode must build exactly 1 FlatDict"
            );
            assert_eq!(
                after_cold.legacy_dict_fallbacks - before_cold.legacy_dict_fallbacks,
                0,
                "case {idx}: all-valid Utf8 must not fall back to legacy VarBinView"
            );
            let cached_flat = first
                .flat_dict()
                .expect("case (a)/(b) must be backed by cached FlatDict");
            let (bytes_before_warm, _) = file_cache.flat_dicts_accounted_bytes();

            // Warm lookup invariants: 0 builds, 0 fallbacks, 0 prefix scans, 0 byte delta, >0 hits.
            let second = dict_cache
                .get_or_decode_varbinview(&src, &mut ctx)
                .expect("warm decode");
            let after_warm = file_cache.dict_hot_path_stats();
            let (bytes_after_warm, _) = file_cache.flat_dicts_accounted_bytes();
            assert_eq!(after_warm.flat_dict_builds - after_cold.flat_dict_builds, 0);
            assert_eq!(
                after_warm.legacy_dict_fallbacks - after_cold.legacy_dict_fallbacks,
                0
            );
            assert_eq!(after_warm.prefix_scans - after_cold.prefix_scans, 0);
            assert!(after_warm.flat_dict_hits > after_cold.flat_dict_hits);
            assert_eq!(bytes_after_warm, bytes_before_warm);

            // Zero-copy Arrow pointer identity for both offsets and payload bytes.
            let field = Field::new("c", DataType::Utf8, nullable);
            let (arrow_arr, did_cast) = second
                .to_arrow_array(&DataType::Utf8, &field, &mut ctx)
                .expect("to_arrow_array Utf8");
            assert!(!did_cast);
            let str_arr = arrow_arr
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("StringArray");
            assert_eq!(
                str_arr.values().as_ptr(),
                cached_flat.value().bytes.as_ptr(),
                "Arrow StringArray values must share FlatDict::bytes zero-copy"
            );
            assert_eq!(
                str_arr.offsets().as_ptr().cast::<u32>(),
                cached_flat.value().offsets.as_ptr(),
                "Arrow StringArray offsets must share FlatDict::offsets zero-copy"
            );
            assert_eq!(str_arr.value(0), "alpha-long-value");
            assert_eq!(str_arr.value(1), "beta-long-value");
        }

        // Case (c): nullable Utf8 with NULLs -> clean fallback to VarBinView,
        // NULL mask preserved, no corrupt FlatDict admitted.
        let src_with_nulls = make_tagged_varbin(
            &[b"alpha", b"", b"gamma"],
            DType::Utf8(Nullability::Nullable),
            Validity::from_iter([true, false, true]),
            12,
            &mut ctx,
        );
        let before_nulls = file_cache.dict_hot_path_stats();
        let decoded_nulls = dict_cache
            .get_or_decode_varbinview(&src_with_nulls, &mut ctx)
            .expect("nullable dict with NULLs must fall back cleanly instead of erroring");
        let after_nulls = file_cache.dict_hot_path_stats();
        assert!(
            decoded_nulls.flat_dict().is_none(),
            "nullable dict with NULLs must not be stored in FlatDict"
        );
        assert_eq!(
            after_nulls.legacy_dict_fallbacks - before_nulls.legacy_dict_fallbacks,
            1,
            "NULL fallback must increment legacy_dict_fallbacks"
        );
        let mask = decoded_nulls
            .validity_mask(&mut ctx)
            .expect("validity mask");
        assert!(mask.value(0));
        assert!(!mask.value(1), "NULL entry at index 1 must stay NULL");
        assert!(mask.value(2));
        let (arrow_nulls, _) = decoded_nulls
            .to_arrow_array(
                &DataType::Utf8,
                &Field::new("c", DataType::Utf8, true),
                &mut ctx,
            )
            .expect("to_arrow_array nullable with NULLs");
        let str_nulls = arrow_nulls
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        assert!(!str_nulls.is_null(0));
        assert!(str_nulls.is_null(1));
        assert!(!str_nulls.is_null(2));
        assert_eq!(str_nulls.value(0), "alpha");
        assert_eq!(str_nulls.value(2), "gamma");

        // Case (d): Binary / BinaryView / LargeBinary with non-UTF-8 bytes.
        let non_utf8_a: &[u8] = b"\xff\xfe\x00\x80-bin-alpha-payload";
        let non_utf8_b: &[u8] = b"\x81\x82\xfe\xff-bin-beta-payload";
        let src_bin = make_tagged_varbin(
            &[non_utf8_a, non_utf8_b],
            DType::Binary(Nullability::NonNullable),
            Validity::NonNullable,
            13,
            &mut ctx,
        );
        let decoded_bin = dict_cache
            .get_or_decode_varbinview(&src_bin, &mut ctx)
            .expect("binary dict decode");
        let cached_bin = decoded_bin
            .flat_dict()
            .expect("all-valid Binary dict must admit FlatDict");
        assert!(
            cached_bin.value().is_binary,
            "Binary FlatDict must record is_binary = true"
        );

        // `array()` must canonicalize as DType::Binary without UTF-8 panic.
        let lazy_vbv = decoded_bin.array();
        assert!(matches!(lazy_vbv.dtype(), DType::Binary(_)));
        assert_eq!(lazy_vbv.bytes_at(0).as_slice(), non_utf8_a);
        assert_eq!(lazy_vbv.bytes_at(1).as_slice(), non_utf8_b);

        // `to_arrow_array` for Binary (zero-copy), BinaryView, and LargeBinary.
        let (arr_bin, did_cast_bin) = decoded_bin
            .to_arrow_array(
                &DataType::Binary,
                &Field::new("b", DataType::Binary, false),
                &mut ctx,
            )
            .expect("to_arrow_array Binary");
        assert!(!did_cast_bin);
        let bin_arr = arr_bin
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("BinaryArray");
        assert_eq!(
            bin_arr.values().as_ptr(),
            cached_bin.value().bytes.as_ptr(),
            "Arrow BinaryArray values must share FlatDict::bytes zero-copy"
        );
        assert_eq!(
            bin_arr.offsets().as_ptr().cast::<u32>(),
            cached_bin.value().offsets.as_ptr(),
            "Arrow BinaryArray offsets must share FlatDict::offsets zero-copy"
        );
        assert_eq!(bin_arr.value(0), non_utf8_a);
        assert_eq!(bin_arr.value(1), non_utf8_b);

        let (arr_bv, _) = decoded_bin
            .to_arrow_array(
                &DataType::BinaryView,
                &Field::new("b", DataType::BinaryView, true),
                &mut ctx,
            )
            .expect("to_arrow_array BinaryView with non-UTF-8 bytes");
        let bv_arr = arr_bv
            .as_any()
            .downcast_ref::<BinaryViewArray>()
            .expect("BinaryViewArray");
        assert_eq!(bv_arr.value(0), non_utf8_a);
        assert_eq!(bv_arr.value(1), non_utf8_b);

        let (arr_lb, _) = decoded_bin
            .to_arrow_array(
                &DataType::LargeBinary,
                &Field::new("b", DataType::LargeBinary, true),
                &mut ctx,
            )
            .expect("to_arrow_array LargeBinary with non-UTF-8 bytes");
        let lb_arr = arr_lb
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .expect("LargeBinaryArray");
        assert_eq!(lb_arr.value(0), non_utf8_a);
        assert_eq!(lb_arr.value(1), non_utf8_b);
    }

    /// Verifies that `CachedDecodedVarBinView::entry_hashes_or_init`:
    /// 1. Lazily computes canonical `LocalByteHasher::with_seed(BYTE_HASHER_SEED)`
    ///    hashes on first access and charges exact `len * 8` bytes against
    ///    [`OracleMetadataResources`];
    /// 2. Reuses cached hashes on warm hits with `computed == 0` and zero
    ///    additional ledger charge;
    /// 3. Releases both payload and hash reservations back to idle when the
    ///    final `Arc` drops;
    /// 4. Cleanly refuses hash allocation (`(None, 0)`) under metadata budget
    ///    exhaustion with zero uncharged cache growth;
    /// 5. Caches warehouse [`SegmentIdentity`]-tagged `VarBinView` arrays in
    ///    [`DecodedOnPairCache`] so warm queries reuse `entry_hashes`, while
    ///    untagged synthetic `VarBinView` arrays stay uncached.
    #[test]
    fn decoded_onpair_cache_varbinview_entry_hashes_caching_and_budget_enforcement() {
        use datafusion::common::hash_utils::LocalByteHasher;
        use vortex::array::IntoArray as _;
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::buffer::ByteBuffer;
        use vortex::dtype::{DType, Nullability};
        use vortex::session::VortexSession;

        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = DecodedOnPairCache::new(16 * 1024 * 1024, Some(oracle.metadata()));

        // 1. Warehouse SegmentIdentity-tagged VarBinView caches in DecodedOnPairCache
        //    and reuses lazily computed entry_hashes across warm lookups.
        let raw_strings: Vec<String> = (0..64)
            .map(|i| {
                if i % 2 == 0 {
                    format!("short-{i}")
                } else {
                    format!("longer-search-phrase-entry-{i:04}-payload")
                }
            })
            .collect();
        let plain_vbv = VarBinViewArray::from_iter_str(raw_strings.iter().map(String::as_str));
        let plain_arr = plain_vbv.clone().into_array();

        // Untagged synthetic VarBinView stays uncached and does not populate entry_hashes.
        let all_valid = Mask::AllTrue(raw_strings.len());
        let synthetic = cache
            .get_or_decode_varbinview(&plain_arr, &mut ctx)
            .expect("synthetic vbv");
        assert!(!synthetic.is_cache_charged());
        assert_eq!(
            cache.entry_hashes_or_init(&synthetic, &all_valid),
            (None, 0)
        );
        assert_eq!(synthetic.entry_hashes_bytes(), 0);
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(used(), idle);

        // Tag the VarBinView's buffers with a warehouse SegmentIdentity.
        let tenant_id = DataTenantId::new_v7();
        let object = ObjectIdentity::from_path("tenants/t1/hits/00001.vortex", None);
        let tag_vbv = |vbv: VarBinViewArray, segment_id: u32, dtype: DType| -> VortexArrayRef {
            let parts = vbv.into_data_parts();
            let seg_id = SegmentIdentity {
                tenant_id,
                object,
                segment_id,
            };
            let tag_handle = |h: &BufferHandle, file_offset: u64| -> BufferHandle {
                let host = h.as_host().clone();
                let align = host.alignment();
                let origin = StorageOrigin {
                    path_hash: seg_id.object.to_bytes(),
                    file_offset,
                    base_ptr: host.as_ptr().addr(),
                    base_len: host.len(),
                };
                BufferHandle::new_host(ByteBuffer::from_external_owner(
                    SegmentExternalOwner::from_byte_buffer_with_identity(host, origin, seg_id),
                    align,
                ))
            };
            let tagged_views = tag_handle(&parts.views, 0);
            let tagged_bufs: Arc<[BufferHandle]> = parts
                .buffers
                .iter()
                .enumerate()
                .map(|(i, h)| tag_handle(h, u64::try_from((i + 1) * 4096).expect("fits u64")))
                .collect();
            VarBinViewArray::new_handle(tagged_views, tagged_bufs, dtype, parts.validity)
                .into_array()
        };
        let tagged_vbv = tag_vbv(plain_vbv, 7, DType::Utf8(Nullability::NonNullable));

        let cold = cache
            .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
            .expect("cold tagged vbv");
        assert!(cold.is_cache_charged());
        assert_eq!(cold.entry_hashes_bytes(), 0);
        let used_before_hashes = used();
        let total_before_hashes = cache.total_bytes();

        let (hashes_opt, computed_cold) = cache.entry_hashes_or_init(&cold, &all_valid);
        let hashes = hashes_opt.expect("cached VarBinView must initialize entry_hashes");
        assert_eq!(computed_cold, raw_strings.len());
        let expected_hash_bytes = raw_strings.len() * size_of::<u64>();
        assert_eq!(cold.entry_hashes_bytes(), expected_hash_bytes);
        assert_eq!(
            used(),
            used_before_hashes + expected_hash_bytes,
            "entry_hashes must be charged to OracleMetadataResources"
        );
        assert_eq!(
            cache.total_bytes(),
            total_before_hashes + expected_hash_bytes,
            "entry_hashes must be accounted in DecodedOnPairCache::total_bytes"
        );

        let canonical_hasher =
            LocalByteHasher::with_seed(crate::oracle::fused::keys::strings::BYTE_HASHER_SEED);
        for (idx, s) in raw_strings.iter().enumerate() {
            assert_eq!(hashes[idx], canonical_hasher.hash_bytes(s.as_bytes()));
        }

        // Warm lookup hits the same Arc and reuses entry_hashes with computed == 0.
        let warm = cache
            .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
            .expect("warm tagged vbv");
        assert!(Arc::ptr_eq(&cold, &warm));
        let (warm_hashes, computed_warm) = cache.entry_hashes_or_init(&warm, &all_valid);
        assert_eq!(computed_warm, 0);
        assert_eq!(warm_hashes.expect("warm hashes"), hashes);
        assert_eq!(used(), used_before_hashes + expected_hash_bytes);
        assert_eq!(
            cache.total_bytes(),
            total_before_hashes + expected_hash_bytes
        );

        drop((cold, warm));
        cache.clear();
        assert_eq!(cache.total_bytes(), 0);
        assert_eq!(
            used(),
            idle,
            "clearing cache and dropping borrowers must release payload + entry_hashes"
        );

        // 2. Metadata budget exhaustion refuses entry_hashes allocation cleanly
        //    with zero uncharged cache growth AND preserves target residency/accounting.
        let cached_for_oom = cache
            .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
            .expect("admit vbv before budget exhaustion");
        let total_before_oom = cache.total_bytes();
        let evictions_before_oom = cache.stats().evictions;
        assert_eq!(cache.entry_count(), 1);
        assert!(cache.peek_decoded(&tagged_vbv));
        let snap = oracle.snapshot().expect("snapshot");
        let remaining = snap
            .plan
            .managed_memory_bytes
            .saturating_sub(snap.oracle_memory_used_bytes);
        let exhaust = oracle
            .metadata()
            .try_reserve_metadata(remaining)
            .expect("exhaust remaining metadata budget");
        assert_eq!(
            cache.entry_hashes_or_init(&cached_for_oom, &all_valid),
            (None, 0),
            "budget exhaustion must refuse entry_hashes allocation cleanly"
        );
        assert_eq!(cached_for_oom.entry_hashes_bytes(), 0);
        assert_eq!(
            cache.entry_count(),
            1,
            "OOM refusal must not self-evict the target entry"
        );
        assert!(
            cache.peek_decoded(&tagged_vbv),
            "target entry must remain resident after OOM refusal"
        );
        assert_eq!(
            cache.total_bytes(),
            total_before_oom,
            "cache total_bytes must remain unchanged after OOM refusal"
        );
        assert_eq!(
            cache.stats().evictions,
            evictions_before_oom,
            "no self-eviction should occur when target is the sole entry in shard"
        );
        drop(exhaust);
        drop(cached_for_oom);
        cache.clear();
        assert_eq!(cache.total_bytes(), 0);
        assert_eq!(used(), idle);

        // 3. Tight shard limit: refuses entry_hashes when charged_bytes + hash_bytes
        //    exceeds shard_limit, and evicts a peer entry in the same shard when
        //    combined bytes exceed shard_limit.
        let probe_entry = cache
            .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
            .expect("probe entry size");
        let single_charged = probe_entry.retained_bytes() + ENTRY_STRUCTURAL_BYTES;
        drop(probe_entry);
        cache.clear();

        // Limit fits payload + structural, but NOT + expected_hash_bytes -> must refuse.
        let too_tight_shard = single_charged + expected_hash_bytes.saturating_sub(1);
        let tight_cache = DecodedOnPairCache::new(
            too_tight_shard * DECODED_ONPAIR_SHARDS,
            Some(oracle.metadata()),
        );
        let tight_entry = tight_cache
            .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
            .expect("admit entry in tight shard");
        assert_eq!(
            tight_cache.entry_hashes_or_init(&tight_entry, &all_valid),
            (None, 0),
            "entry_hashes exceeding shard_limit must be refused without uncharged growth"
        );
        assert_eq!(tight_entry.entry_hashes_bytes(), 0);
        assert_eq!(tight_cache.total_bytes(), single_charged);
        drop(tight_entry);
        tight_cache.clear();
        assert_eq!(tight_cache.total_bytes(), 0);
        assert_eq!(used(), idle);

        // Find two distinct VarBinView segments landing in the same shard and
        // size shard_limit so both payloads fit, but initializing entry_hashes
        // on the second forces LRU eviction of the first.
        let target_shard =
            DecodedOnPairCache::shard_index(extract_decoded_dict_key(&tagged_vbv).expect("key"));
        let mut peer_vbv = None;
        for seg_id in 8_u32..512_u32 {
            let cand = tag_vbv(
                VarBinViewArray::from_iter_str(raw_strings.iter().map(String::as_str)),
                seg_id,
                DType::Utf8(Nullability::NonNullable),
            );
            let k = extract_decoded_dict_key(&cand).expect("peer key");
            if DecodedOnPairCache::shard_index(k) == target_shard {
                peer_vbv = Some(cand);
                break;
            }
        }
        let peer_vbv = peer_vbv.expect("found same-shard peer");
        let evict_shard_limit = single_charged * 2 + expected_hash_bytes.saturating_sub(1);
        let evict_cache = DecodedOnPairCache::new(
            evict_shard_limit * DECODED_ONPAIR_SHARDS,
            Some(oracle.metadata()),
        );
        let first_e = evict_cache
            .get_or_decode_varbinview(&tagged_vbv, &mut ctx)
            .expect("first entry");
        let second_e = evict_cache
            .get_or_decode_varbinview(&peer_vbv, &mut ctx)
            .expect("second entry");
        assert_eq!(evict_cache.entry_count(), 2);
        let (h2, c2) = evict_cache.entry_hashes_or_init(&second_e, &all_valid);
        assert!(h2.is_some());
        assert_eq!(c2, raw_strings.len());
        assert_eq!(
            evict_cache.entry_count(),
            1,
            "initializing entry_hashes must evict LRU peer in the same shard"
        );
        assert_eq!(evict_cache.stats().evictions, 1);
        assert_eq!(
            evict_cache.total_bytes(),
            single_charged + expected_hash_bytes
        );
        drop((first_e, second_e));
        evict_cache.clear();
        assert_eq!(evict_cache.total_bytes(), 0);
        assert_eq!(used(), idle);

        // 4. NULL slot carrying an invalid out-of-bounds buffer/range BinaryView
        //    must NEVER panic: validity mask skips it and stores positional 0_u64.
        let base_nullable = VarBinViewArray::from_iter_nullable_str([
            Some("valid-short"),
            Some("placeholder-will-become-null-corrupt-view"),
            Some("valid-long-out-of-line-payload-entry"),
        ]);
        let null_parts = base_nullable.into_data_parts();
        let mut corrupt_views = null_parts.views.as_host().to_vec();
        // Overwrite view[1] (bytes 16..32) with a non-inlined BinaryView pointing
        // to out-of-bounds buffer_index=99, offset=999_999, length=100.
        corrupt_views[16..20].copy_from_slice(&100_u32.to_le_bytes()); // length > 12 -> non-inlined
        corrupt_views[20..24].copy_from_slice(b"xxxx"); // prefix
        corrupt_views[24..28].copy_from_slice(&99_u32.to_le_bytes()); // invalid buffer_index
        corrupt_views[28..32].copy_from_slice(&999_999_u32.to_le_bytes()); // invalid offset
        let corrupt_validity_bytes = ByteBuffer::copy_from([0b0000_0101_u8]);
        let corrupt_validity_align = corrupt_validity_bytes.alignment();
        let corrupt_seg_id = SegmentIdentity {
            tenant_id,
            object,
            segment_id: 999,
        };
        let corrupt_validity_origin = StorageOrigin {
            path_hash: corrupt_seg_id.object.to_bytes(),
            file_offset: 65_536,
            base_ptr: corrupt_validity_bytes.as_ptr().addr(),
            base_len: corrupt_validity_bytes.len(),
        };
        let tagged_validity_buf = ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer_with_identity(
                corrupt_validity_bytes,
                corrupt_validity_origin,
                corrupt_seg_id,
            ),
            corrupt_validity_align,
        );
        let tagged_validity_bits = vortex::buffer::BitBuffer::new(tagged_validity_buf, 3);
        let corrupt_vbv = VarBinViewArray::new_handle(
            BufferHandle::new_host(ByteBuffer::copy_from(corrupt_views)),
            null_parts.buffers,
            DType::Utf8(Nullability::Nullable),
            Validity::Array(
                vortex::array::arrays::BoolArray::new(tagged_validity_bits, Validity::NonNullable)
                    .into_array(),
            ),
        );
        let tagged_corrupt = tag_vbv(corrupt_vbv, 999, DType::Utf8(Nullability::Nullable));
        let cached_corrupt = cache
            .get_or_decode_varbinview(&tagged_corrupt, &mut ctx)
            .expect("cache nullable vbv with invalid NULL-slot view");
        assert!(cached_corrupt.is_cache_charged());
        let mask = cached_corrupt
            .validity_mask(&mut ctx)
            .expect("validity mask");
        let (corrupt_hashes_opt, corrupt_computed) =
            cache.entry_hashes_or_init(&cached_corrupt, &mask);
        let corrupt_hashes =
            corrupt_hashes_opt.expect("NULL slot with invalid view must not fail or panic");
        assert_eq!(corrupt_computed, 2, "only 2 valid entries should be hashed");
        assert_eq!(
            corrupt_hashes[0],
            canonical_hasher.hash_bytes(b"valid-short")
        );
        assert_eq!(
            corrupt_hashes[1], 0_u64,
            "NULL slot must retain positional 0_u64"
        );
        assert_eq!(
            corrupt_hashes[2],
            canonical_hasher.hash_bytes(b"valid-long-out-of-line-payload-entry")
        );
        drop(cached_corrupt);
        cache.clear();
        assert_eq!(cache.total_bytes(), 0);
        assert_eq!(used(), idle);
    }

    /// Verifies zero-copy segment cache adoption for uniquely owned and staged
    /// charged segments (including nested [`SegmentExternalOwner`] provenance
    /// wrappers and alignment-padded coalesced slices), pins at most one
    /// aligned copy when alignment is incompatible or parent backing is
    /// oversized, and covers duplicate insertion, eviction while pinned,
    /// admission refusal, and cancellation settling [`OracleMetadataResources`]
    /// back to zero.
    ///
    /// # Panics
    ///
    /// Panics if zero-copy pointer identity, copy budget counts, alignment,
    /// provenance, or memory-ledger accounting deviate from contract.
    #[test]
    fn segment_cache_adoption_copy_budget() {
        use vortex::buffer::{Alignment, BufferMut};

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = RangeCache::new(1 << 20, oracle.metadata());
        let path: Arc<str> = Arc::from("tenant/spans/segment-adopt.vortex");
        let path_hash = *blake3::hash(path.as_bytes()).as_bytes();
        let tenant_id = DataTenantId::new_v7();
        let object = ObjectIdentity::from_path(path.as_ref(), None);

        // 1a. Bare uniquely owned ByteBuffer adopts zero-copy.
        let mut unique_raw = BufferMut::<u8>::with_capacity_aligned(1_024, Alignment::new(64));
        let unique_cap = unique_raw.capacity();
        unique_raw.extend_from_slice(&[0x11_u8; 1_024]);
        let unique_buf = unique_raw.freeze();
        let unique_ptr = unique_buf.as_ptr();
        cache.put_segment_buffer_arc(&path, 1, unique_buf);
        assert_eq!(cache.aligned_copy_count(), 0);
        let (hit1, align1, _) = cache.get_segment_arc(&path, 1).expect("seg 1 cached");
        assert_eq!(hit1.as_ptr(), unique_ptr);
        assert_eq!(align1, 64);
        assert_eq!(hit1.as_ptr().align_offset(64), 0);
        assert_eq!(hit1.as_ref(), &[0x11_u8; 1_024]);
        assert_eq!(used(), idle + unique_cap);
        drop(hit1);

        // 1b. Staged/shared charged segment wrapped in nested SegmentExternalOwner
        //     adopts zero-copy while active scan retains its clone.
        let mut staged_raw = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
        let staged_cap = staged_raw.capacity();
        staged_raw.extend_from_slice(&[0x33_u8; 2_048]);
        let staged_buf = staged_raw.freeze();
        let staged_ptr = staged_buf.as_ptr();
        let staged = cache.prepare_segment_read(staged_buf);
        assert_eq!(staged.as_ptr(), staged_ptr);
        let staged_origin = ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(
                staged,
                StorageOrigin {
                    path_hash,
                    file_offset: 8_192,
                    base_ptr: staged_ptr.addr(),
                    base_len: 2_048,
                },
            ),
            Alignment::new(64),
        );
        let held_staged = SegmentExternalOwner::tag_buffer(
            staged_origin,
            SegmentIdentity {
                tenant_id,
                object,
                segment_id: 3,
            },
            path_hash,
        );
        cache.put_segment_buffer_arc(&path, 3, held_staged.clone());
        assert_eq!(cache.aligned_copy_count(), 0);
        let (hit3, align3, origin3) = cache.get_segment_arc(&path, 3).expect("seg 3 cached");
        assert_eq!(hit3.as_ptr(), staged_ptr);
        assert_eq!(align3, 64);
        assert_eq!(origin3, Some((path_hash, 8_192)));
        assert_eq!(
            used(),
            idle + unique_cap + staged_cap,
            "staged adoption must share the single reservation"
        );

        // 1c. Staged coalesced read with leading alignment padding (parent <= 2 * len)
        //     adopts zero-copy with full parent backing charge.
        let mut padded_raw = BufferMut::<u8>::with_capacity_aligned(4_096, Alignment::new(64));
        let padded_cap = padded_raw.capacity();
        padded_raw.extend_from_slice(&[0x44_u8; 4_096]);
        let padded_staged = cache.prepare_segment_read(padded_raw.freeze());
        let padded_base_ptr = padded_staged.as_ptr();
        let padded_tagged = ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(
                padded_staged,
                StorageOrigin {
                    path_hash,
                    file_offset: 16_384,
                    base_ptr: padded_base_ptr.addr(),
                    base_len: 4_096,
                },
            ),
            Alignment::new(64),
        );
        let aligned_slice = padded_tagged.slice(64..4_096);
        let aligned_slice_ptr = aligned_slice.as_ptr();
        cache.put_segment_buffer_arc(&path, 4, aligned_slice);
        assert_eq!(
            cache.aligned_copy_count(),
            0,
            "non-oversized aligned slice of staged read must adopt zero-copy"
        );
        let (hit4, align4, origin4) = cache.get_segment_arc(&path, 4).expect("seg 4 cached");
        assert_eq!(hit4.as_ptr(), aligned_slice_ptr);
        assert_eq!(align4, 64);
        assert_eq!(hit4.len(), 4_032);
        assert_eq!(origin4, Some((path_hash, 16_384 + 64)));
        drop(padded_tagged);
        drop(hit4);

        // 2. Duplicate insertion performs 0 copies and preserves pointer + single charge.
        cache.put_segment_buffer_arc(&path, 3, held_staged.clone());
        assert_eq!(cache.aligned_copy_count(), 0);
        let (dup_hit, _, _) = cache.get_segment_arc(&path, 3).expect("seg 3 still cached");
        assert_eq!(dup_hit.as_ptr(), staged_ptr);
        assert_eq!(used(), idle + unique_cap + staged_cap + padded_cap);
        drop(dup_hit);

        // 3. Eviction while pinned by a borrower keeps reservation until all holders drop,
        //    and re-inserting a still-live staged handle adopts zero-copy again.
        let path_obj = Path::from(path.as_ref());
        cache.invalidate_for_test(&path_obj, Span::Segment(3));
        assert!(cache.peek_segment_arc(&path, 3).is_none());
        assert_eq!(
            used(),
            idle + unique_cap + staged_cap + padded_cap,
            "eviction must retain charge while borrower and scan handle live"
        );
        drop(hit3);
        cache.put_segment_buffer_arc(&path, 3, held_staged.clone());
        assert_eq!(
            cache.aligned_copy_count(),
            0,
            "re-inserting a live staged handle after eviction must still adopt zero-copy"
        );
        let (rehit3, _, _) = cache.get_segment_arc(&path, 3).expect("seg 3 re-cached");
        assert_eq!(rehit3.as_ptr(), staged_ptr);
        drop(rehit3);
        drop(held_staged);

        // 4. Incompatible alignment performs exactly 1 copy and produces aligned bytes.
        let mut align_src = BufferMut::<u8>::with_capacity_aligned(512, Alignment::new(64));
        align_src.extend_from_slice(
            &(0usize..512)
                .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
                .collect::<Vec<_>>(),
        );
        let unaligned_slice = align_src.freeze().slice_unaligned(1..257);
        let unaligned_ptr = unaligned_slice.as_ptr();
        assert_ne!(unaligned_ptr.align_offset(64), 0);
        cache.put_segment_buffer_with_alignment(&path, 5, unaligned_slice.clone(), 64);
        assert_eq!(
            cache.aligned_copy_count(),
            1,
            "incompatible alignment must perform exactly 1 copy"
        );
        let (hit5, align5, _) = cache.get_segment_arc(&path, 5).expect("seg 5 cached");
        assert_ne!(hit5.as_ptr(), unaligned_ptr);
        assert_eq!(align5, 64);
        assert_eq!(hit5.as_ptr().align_offset(64), 0);
        assert_eq!(hit5.as_ref(), unaligned_slice.as_slice());
        drop(hit5);

        // 5. Oversized parent backing performs exactly 1 copy so a tiny slice never
        //    pins a large parent read.
        let mut big_parent = BufferMut::<u8>::with_capacity_aligned(8_192, Alignment::new(64));
        big_parent.extend_from_slice(&[0x55_u8; 8_192]);
        let staged_big = cache.prepare_segment_read(big_parent.freeze());
        let tiny_slice = staged_big.slice(64..192);
        let tiny_ptr = tiny_slice.as_ptr();
        cache.put_segment_buffer_arc(&path, 6, tiny_slice);
        assert_eq!(
            cache.aligned_copy_count(),
            2,
            "oversized parent slice must perform exactly 1 copy (total 2)"
        );
        let (hit6, align6, _) = cache.get_segment_arc(&path, 6).expect("seg 6 cached");
        assert_ne!(hit6.as_ptr(), tiny_ptr);
        assert_eq!(align6, 64);
        assert_eq!(hit6.len(), 128);
        assert_eq!(hit6.as_ref(), &[0x55_u8; 128]);
        drop(staged_big);
        drop(hit6);

        // 6. Unique tail slice of a large Vec-backed buffer wrapped in
        //    SegmentExternalOwner must NOT be misclassified as a 128 B
        //    allocation: it must copy once into an exact aligned buffer so the
        //    8,192 B parent allocation is released and ledger charge is exact.
        let before_tail_used = used();
        let parent_vec = vec![0x99_u8; 8_192];
        let parent_buf = ByteBuffer::from(parent_vec);
        let tail_slice = parent_buf.slice(8_064..8_192);
        drop(parent_buf);
        let tail_ptr = tail_slice.as_ptr();
        let tail_origin = ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(
                tail_slice,
                StorageOrigin {
                    path_hash,
                    file_offset: 32_768 + 8_064,
                    base_ptr: tail_ptr.addr(),
                    base_len: 128,
                },
            ),
            Alignment::none(),
        );
        let tail_tagged = SegmentExternalOwner::tag_buffer(
            tail_origin,
            SegmentIdentity {
                tenant_id,
                object,
                segment_id: 9,
            },
            path_hash,
        );
        cache.put_segment_buffer_arc(&path, 9, tail_tagged);
        assert_eq!(
            cache.aligned_copy_count(),
            3,
            "unique tail slice with unknown leading offset must perform exactly 1 copy (total 3)"
        );
        let (hit9, align9, origin9) = cache.get_segment_arc(&path, 9).expect("seg 9 cached");
        assert_ne!(
            hit9.as_ptr(),
            tail_ptr,
            "unique tail slice must copy rather than pinning 8,192 B parent allocation"
        );
        assert_eq!(align9, 1);
        assert_eq!(hit9.len(), 128);
        assert_eq!(hit9.as_ref(), &[0x99_u8; 128]);
        assert_eq!(origin9, Some((path_hash, 32_768 + 8_064)));
        assert_eq!(
            used() - before_tail_used,
            128,
            "isolated tail copy must reserve exact 128 B backing allocation"
        );
        drop(hit9);

        // 7. Admission refusal under memory pressure leaves entries uncached,
        //    performs 0 copies, and leaks 0 bytes.
        let managed = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes;
        let current_used = used();
        let fill = oracle
            .metadata()
            .try_reserve_metadata(managed.saturating_sub(current_used).saturating_sub(256))
            .expect("fill ledger to force refusal");
        let mut refused_raw = BufferMut::<u8>::with_capacity_aligned(1_024, Alignment::new(64));
        refused_raw.extend_from_slice(&[0x66_u8; 1_024]);
        let refused_buf = refused_raw.freeze();
        cache.put_segment_buffer_arc(&path, 7, refused_buf);
        assert!(cache.peek_segment_arc(&path, 7).is_none());
        let refused_unaligned = ByteBuffer::copy_from(vec![0x77_u8; 512]);
        cache.put_segment_buffer_with_alignment(&path, 8, refused_unaligned, 64);
        assert!(cache.peek_segment_arc(&path, 8).is_none());
        assert_eq!(
            cache.aligned_copy_count(),
            3,
            "refused admissions must not allocate or copy"
        );
        drop(fill);

        // 8. Cancellation / drop of a staged read before cache admission settles
        //    its reservation cleanly, and clearing the cache returns ledger to idle.
        let before_cancel = used();
        let mut cancel_raw = BufferMut::<u8>::with_capacity_aligned(2_048, Alignment::new(64));
        let cancel_cap = cancel_raw.capacity();
        cancel_raw.extend_from_slice(&[0x88_u8; 2_048]);
        let cancelled = cache.prepare_segment_read(cancel_raw.freeze());
        assert_eq!(used(), before_cancel + cancel_cap);
        drop(cancelled);
        assert_eq!(used(), before_cancel);

        cache.clear_for_test();
        assert_eq!(cache.total_bytes(), 0);
        assert_eq!(used(), idle);
    }
}
