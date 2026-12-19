//! The node's warehouse byte cache: Parquet byte ranges and Vortex segments.

mod decoded_onpair;
mod decoded_view;
mod dict_key;
mod provenance;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
#[cfg(any(test, feature = "test-support"))]
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
#[cfg(any(test, feature = "test-support"))]
use bytes::BytesMut;
use lru::LruCache;
#[cfg(any(test, feature = "test-support"))]
use object_store::path::Path;
use vortex::buffer::ByteBuffer;

use crate::profile_v2::{CacheOwnerCounterSnapshot, CacheOwnerCounters};
use crate::resources::{MetadataReservation, OracleMetadataResources};
pub use decoded_onpair::{DecodedOnPairCache, MAX_DECODED_ONPAIR_CACHE_BYTES};
pub use decoded_view::CachedDecodedVarBinView;
pub use provenance::{
    SegmentExternalOwner, SegmentIdentity, StorageOrigin, buffer_segment_identity,
    buffer_storage_origin,
};
use provenance::{SegmentOrigin, find_charged_segment_backing};

/// Maximum single byte range or Vortex segment admitted to [`RangeCache`] (`32 MiB`).
///
/// Covers large shared string dictionaries (such as `URL` `OnPair` dictionary
/// segments > 4 MiB) so hot queries avoid repeated `pread64` syscalls, while
/// [`RangeCache::max_entry_bytes`] also bounds single entries to `limit / 4`
/// on larger caches so one segment never evicts the entire cache.
pub(crate) const MAX_CACHED_RANGE_BYTES: usize = 32 * 1024 * 1024;

/// Spare backing bytes past a segment's length that [`RangeCache`] always
/// retains without compaction (`4 KiB`); see [`RangeCache::retains_slack`].
const MIN_RETAINED_SLACK_BYTES: usize = 4 * 1024;

/// Most spare backing bytes past a segment's length that [`RangeCache`] ever
/// retains, and so the most it zero-fills in place (`64 KiB`); see
/// [`RangeCache::retains_slack`].
const MAX_RETAINED_SLACK_BYTES: usize = 64 * 1024;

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

/// Cached segment lookup result exposed under `test-support`: `(bytes,
/// alignment, optional (path_hash, file_offset))`.
#[cfg(feature = "test-support")]
pub type CachedSegmentHit = (Bytes, usize, Option<([u8; 32], u64)>);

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
pub struct RangeCache {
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
    /// Set once by [`Self::retire`]; a retired cache admits no entry, so a
    /// scan still running after its Oracle retired cannot refill it.
    retired: AtomicBool,
    /// Opt-in v2 cache-owner telemetry counters (no-op when disabled).
    profile: CacheOwnerCounters,
    /// Test-only counter tracking how many times [`Self::insert_aligned_copy`]
    /// allocated and copied a segment buffer.
    #[cfg(any(test, feature = "test-support"))]
    aligned_copy_count: AtomicUsize,
}

/// What one entry holds of its object.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Span {
    /// An exact byte range of a Parquet object, read only by the Parquet
    /// reference scan tests.
    #[cfg(any(test, feature = "test-support"))]
    Range(Range<u64>),
    /// One segment of a Vortex object, by its footer segment ID.
    Segment(u32),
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
#[cfg(any(test, feature = "test-support"))]
pub struct ChargedBytesMut {
    /// The cached range bytes.
    bytes: BytesMut,
    /// Ownership of `bytes` on the Oracle memory root.
    _reservation: MetadataReservation,
}

#[cfg(any(test, feature = "test-support"))]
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
pub(super) struct ChargedSegmentBacking {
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
pub(super) struct SharedChargedSegment(Arc<ChargedSegmentBacking>);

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
    pub fn new(limit: usize, resources: OracleMetadataResources) -> Self {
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
            retired: AtomicBool::new(false),
            profile: CacheOwnerCounters::new(),
            #[cfg(any(test, feature = "test-support"))]
            aligned_copy_count: AtomicUsize::new(0),
        }
    }

    /// Returns this cache's configured byte ceiling.
    #[must_use]
    pub const fn limit_bytes(&self) -> u64 {
        self.limit
    }

    /// Captures a cumulative v2 profile snapshot for [`CacheOwner::Range`].
    #[must_use]
    pub fn profile_snapshot(&self) -> CacheOwnerCounterSnapshot {
        let retained =
            u64::try_from(self.total_bytes.load(AtomicOrdering::Relaxed)).unwrap_or(u64::MAX);
        self.profile.snapshot(retained)
    }

    /// Drops every cached range/segment entry synchronously, returning each
    /// entry's charge; a retiring Oracle owner and a test read barrier that
    /// must observe a real object-store ranged read both use it. Borrowed
    /// buffers keep their own bytes until they drop.
    pub fn clear(&self) {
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

    /// Retires this cache for a retiring Oracle owner: fences admission
    /// first, then drops every entry, so a scan still running cannot
    /// repopulate the cleared cache. Inserts check the fence under their
    /// shard lock and `clear` takes every shard lock after setting it, so
    /// an insert either lands before the clear reaches its shard and is
    /// dropped, or observes the fence and is refused. Borrowed buffers keep
    /// their own bytes until they drop. Never undone.
    pub fn retire(&self) {
        self.retired.store(true, AtomicOrdering::Release);
        self.clear();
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
    /// byte ceilings. A retired cache drops `entry` instead.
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
            if self.retired.load(AtomicOrdering::Acquire) {
                return;
            }
            if let Some(previous) = guard.lru.pop(&key) {
                guard.used_bytes = guard.used_bytes.saturating_sub(previous.charged_bytes);
                self.total_bytes
                    .fetch_sub(previous.charged_bytes, AtomicOrdering::AcqRel);
                self.profile.record_rebuild();
            }
            while guard.used_bytes.saturating_add(charged_bytes) > self.shard_limit {
                let Some((_, evicted)) = guard.lru.pop_lru() else {
                    break;
                };
                guard.used_bytes = guard.used_bytes.saturating_sub(evicted.charged_bytes);
                self.total_bytes
                    .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
                self.profile.record_eviction(1);
            }
            guard.lru.put(key, entry);
            guard.used_bytes = guard.used_bytes.saturating_add(charged_bytes);
            let total = self
                .total_bytes
                .fetch_add(charged_bytes, AtomicOrdering::AcqRel)
                .saturating_add(charged_bytes);
            self.profile.record_admission();
            self.profile
                .observe_retained_bytes(u64::try_from(total).unwrap_or(u64::MAX));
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
                    self.profile.record_eviction(1);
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
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn entry_count(&self) -> usize {
        let active_shards = self.shard_mask + 1;
        self.shards[..active_shards]
            .iter()
            .map(|shard| shard.lock().map_or(0, |guard| guard.lru.len()))
            .sum()
    }

    /// Returns the total retained backing bytes currently cached across all
    /// shards.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes.load(AtomicOrdering::Acquire)
    }

    /// Returns the number of aligned copies performed by
    /// [`Self::insert_aligned_copy`] on this cache.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn aligned_copy_count(&self) -> usize {
        self.aligned_copy_count.load(AtomicOrdering::Acquire)
    }

    /// Creates a [`RangeCache`] under `test-support` using the production
    /// constructor.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn new_for_test(limit: usize, resources: OracleMetadataResources) -> Self {
        Self::new(limit, resources)
    }

    /// Stages a segment read buffer for zero-copy adoption under `test-support`.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn prepare_segment_read_for_test(&self, buffer: ByteBuffer) -> ByteBuffer {
        self.prepare_segment_read(buffer)
    }

    /// Inserts a segment buffer using the production adoption path under
    /// `test-support`.
    #[cfg(feature = "test-support")]
    pub fn put_segment_buffer_arc_for_test(
        &self,
        path: &Arc<str>,
        segment: u32,
        buffer: ByteBuffer,
    ) {
        self.put_segment_buffer_arc(path, segment, buffer);
    }

    /// Inserts a segment buffer requiring explicit `alignment` under
    /// `test-support`.
    #[cfg(feature = "test-support")]
    pub fn put_segment_buffer_with_alignment_for_test(
        &self,
        path: &Arc<str>,
        segment: u32,
        buffer: ByteBuffer,
        alignment: usize,
    ) {
        self.put_segment_buffer_with_alignment(path, segment, buffer, alignment);
    }

    /// Looks up a cached segment under `test-support`.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn get_segment_arc_for_test(
        &self,
        path: &Arc<str>,
        segment: u32,
    ) -> Option<CachedSegmentHit> {
        self.get_segment_arc(path, segment)
    }

    /// Synchronously evicts one specific `(path, span)` entry for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn invalidate_for_test(&self, path: &Path, span: Span) {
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn get(&self, path: &Path, range: &Range<u64>) -> Option<Bytes> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.lookup(&key, Span::Range(range.clone()))
            .map(|entry| entry.bytes)
    }

    /// Returns the cached bytes of `range` in `path` without recording a cache
    /// hit or miss counter.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn peek(&self, path: &Path, range: &Range<u64>) -> Option<Bytes> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.peek_entry(&key, Span::Range(range.clone()))
            .map(|entry| entry.bytes)
    }

    /// Test convenience wrapper around [`Self::get_segment_arc`] accepting a
    /// [`Path`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn get_segment(&self, path: &Path, segment: u32) -> Option<(Bytes, usize)> {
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
    pub fn get_segment_arc(
        &self,
        path: &Arc<str>,
        segment: u32,
    ) -> Option<(Bytes, usize, Option<SegmentOrigin>)> {
        self.lookup(path, Span::Segment(segment))
            .map(|entry| (entry.bytes, entry.alignment, entry.origin))
    }

    /// Test convenience wrapper around [`Self::peek_segment_arc`] accepting a
    /// [`Path`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn peek_segment(&self, path: &Path, segment: u32) -> Option<(Bytes, usize)> {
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
    pub fn peek_segment_arc(&self, path: &Arc<str>, segment: u32) -> Option<(Bytes, usize)> {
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

    /// Bytes charged for the backing a `ByteBufferMut` retains after
    /// [`Self::bound_retained_backing`]: its exact `capacity()` (data plus
    /// retained slack) plus a fixed ceiling on the hidden prefix Vortex keeps
    /// before the data, `max(DEFAULT_ALIGNMENT, align) + 2 * (align - 1)`
    /// (`max_offset` plus a moving-shrink realignment shift; `<= 382 B` at
    /// 64-byte alignment).
    ///
    /// `vortex-buffer` does not expose the prefix length, so the prefix is
    /// charged at its ceiling rather than exactly: reservations never
    /// under-charge retained memory, over-charge by at most that ceiling,
    /// and release exactly what they charged, so retirement settles to `0 B`.
    #[inline]
    fn retained_byte_buffer_charge(mut_buf: &vortex::buffer::ByteBufferMut) -> usize {
        let buf_align = usize::from(mut_buf.alignment()).max(1);
        let default_align = usize::from(vortex::buffer::Alignment::DEFAULT_ALIGNMENT);
        let max_prefix = buf_align
            .max(default_align)
            .saturating_add(buf_align.saturating_sub(1).saturating_mul(2));
        mut_buf.capacity().saturating_add(max_prefix)
    }

    /// Bounds the backing `mut_buf` retains before it is charged, so no
    /// backing whose slack violates [`Self::retains_slack`] is ever charged
    /// or cached.
    ///
    /// Spare capacity within the policy is kept in place: the slack (at most
    /// [`MAX_RETAINED_SLACK_BYTES`]) is zero-filled so
    /// [`vortex::buffer::ByteBufferMut::shrink_to_fit`] has no tail to trim
    /// and only relocates data behind a hidden prefix larger than Vortex's
    /// `max_offset` (a slice turned back into a buffer), then the length is
    /// restored. Exact reads therefore keep their address with zero copies.
    /// Larger slack is compacted by `shrink_to_fit`; because an allocator may
    /// refuse to shrink, slack still outside the policy afterwards is dropped
    /// by copying the data into a fresh allocation sized to `len` plus alignment
    /// padding. Either way
    /// the result satisfies [`Self::retained_byte_buffer_charge`]'s bound.
    fn bound_retained_backing(mut_buf: &mut vortex::buffer::ByteBufferMut) {
        let len = mut_buf.len();
        let slack = mut_buf.capacity().saturating_sub(len);
        if Self::retains_slack(len, slack) {
            mut_buf.push_n(0, slack);
            mut_buf.shrink_to_fit();
            mut_buf.truncate(len);
        } else {
            mut_buf.shrink_to_fit();
        }
        if !Self::retains_slack(len, mut_buf.capacity().saturating_sub(len)) {
            *mut_buf = vortex::buffer::ByteBufferMut::copy_from_aligned(
                mut_buf.as_slice(),
                mut_buf.alignment(),
            );
        }
    }

    /// Slack retention policy: a backing may keep `slack` spare bytes past
    /// `len` when they are at most [`MAX_RETAINED_SLACK_BYTES`] and either at
    /// most a quarter of `len` or at most [`MIN_RETAINED_SLACK_BYTES`].
    /// Object-store reads carry only alignment slack (`<= 256 B`), so they
    /// always qualify.
    #[inline]
    const fn retains_slack(len: usize, slack: usize) -> bool {
        slack <= MAX_RETAINED_SLACK_BYTES && (slack <= len / 4 || slack <= MIN_RETAINED_SLACK_BYTES)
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
    pub fn prepare_segment_read(&self, buffer: ByteBuffer) -> ByteBuffer {
        let len = buffer.len();
        let max_entry = self.max_entry_bytes();
        if len == 0 || len > max_entry {
            return buffer;
        }
        let alignment = buffer.alignment();
        let align_bytes = usize::from(alignment).max(1);
        match buffer.try_into_mut() {
            Ok(mut mut_buf)
                if mut_buf.as_ptr().align_offset(align_bytes) == 0
                    && mut_buf.capacity() <= len.saturating_mul(2)
                    && mut_buf.capacity() <= max_entry =>
            {
                Self::bound_retained_backing(&mut mut_buf);
                let charge = Self::retained_byte_buffer_charge(&mut_buf);
                if mut_buf.as_ptr().align_offset(align_bytes) != 0
                    || mut_buf.capacity() > len.saturating_mul(2)
                    || charge > max_entry
                {
                    return mut_buf.freeze();
                }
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
    /// [`Self::prepare_segment_read`] or is uniquely owned as a Vortex
    /// [`ByteBuffer`] (including when wrapped in [`SegmentExternalOwner`]),
    /// aligned to its declared alignment, and its backing capacity is within
    /// `2 * len`, [`MAX_CACHED_RANGE_BYTES`], and [`Self::limit_bytes`].
    ///
    /// Shared slices, `Bytes`-backed buffers (which cannot prove zero
    /// uncharged prefix), oversized parent backings, or incompatible
    /// alignments are copied at most once into an exact-sized aligned
    /// allocation so a small segment never pins a larger or uncharged parent
    /// read. Segments above [`MAX_CACHED_RANGE_BYTES`] or [`Self::limit_bytes`]
    /// are skipped without allocating; memory refusals count in
    /// `bifrost_range_cache_refusals_total`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put_segment_buffer(&self, path: &Path, segment: u32, buffer: ByteBuffer) {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.put_segment_buffer_arc(&key, segment, buffer);
    }

    /// Like `put_segment_buffer`, accepting a pre-shared `Arc<str>` path so
    /// segment admission avoids cloning `Path` per segment.
    pub fn put_segment_buffer_arc(&self, path: &Arc<str>, segment: u32, buffer: ByteBuffer) {
        let alignment = usize::from(buffer.alignment()).max(1);
        self.put_segment_buffer_with_alignment(path, segment, buffer, alignment);
    }

    /// Admits a uniquely owned, admissible, aligned [`vortex::buffer::ByteBufferMut`]
    /// zero-copy under its exact backing capacity.
    fn adopt_unique_byte_buffer(
        &self,
        path: &Arc<str>,
        segment: u32,
        mut_buf: vortex::buffer::ByteBufferMut,
        alignment: usize,
        seg_origin: Option<SegmentOrigin>,
    ) {
        let charge = Self::retained_byte_buffer_charge(&mut_buf);
        let Ok(reservation) = self.resources.try_reserve_metadata(charge) else {
            self.profile.record_refusal();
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

    /// Shares an existing [`ChargedSegmentBacking`] owned by this cache when
    /// checked bounds, alignment, backing-capacity ratio, and entry cap match;
    /// falls back to one aligned copy otherwise without pinning foreign charges.
    fn insert_charged_segment_backing(
        &self,
        path: &Arc<str>,
        segment: u32,
        buffer: &ByteBuffer,
        owner: &Arc<ChargedSegmentBacking>,
        alignment: usize,
        seg_origin: Option<SegmentOrigin>,
    ) {
        let len = buffer.len();
        let max_entry = self.max_entry_bytes();
        if owner.cache_id == self.cache_id
            && let Some(rel) = buffer
                .as_ptr()
                .addr()
                .checked_sub(owner.bytes.as_ptr().addr())
            && rel
                .checked_add(len)
                .is_some_and(|end| end <= owner.bytes.len())
            && buffer.as_ptr().align_offset(alignment) == 0
            && (len == owner.bytes.len() || owner.bytes.len() <= len.saturating_mul(2))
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
        self.insert_aligned_copy(
            path,
            Span::Segment(segment),
            buffer.as_slice(),
            alignment,
            seg_origin,
        );
    }

    /// Admits `buffer` as Vortex segment `segment` of `path` requiring at least
    /// `alignment`-byte pointer alignment, applying the ownership decision table:
    ///
    /// - Already compatible resident entry -> no replacement and no copy.
    /// - Entry too large or cache ceiling zero -> no copy and no insertion.
    /// - Compatible charged backing from this cache -> share charge, zero copies.
    /// - Incompatible charged owner, excess backing, or misaligned -> at most one
    ///   aligned copy after reserving padded capacity.
    /// - Unique admissible aligned backing -> adopt original address, zero copies.
    /// - Shared or incompatible representation -> at most one aligned copy.
    fn put_segment_buffer_with_alignment(
        &self,
        path: &Arc<str>,
        segment: u32,
        buffer: ByteBuffer,
        alignment: usize,
    ) {
        let len = buffer.len();
        let max_entry = self.max_entry_bytes();
        if max_entry == 0 || len > max_entry {
            return;
        }
        let seg_origin = buffer_storage_origin(&buffer);
        let alignment = alignment.max(1);
        if self.has_compatible_segment_entry(path, segment, len, alignment, seg_origin) {
            return;
        }
        if let Some(owner) = find_charged_segment_backing(&buffer) {
            self.insert_charged_segment_backing(
                path, segment, &buffer, owner, alignment, seg_origin,
            );
            return;
        }
        match buffer.try_into_mut() {
            Ok(mut mut_buf)
                if mut_buf.as_ptr().align_offset(alignment) == 0
                    && mut_buf.capacity() <= len.saturating_mul(2)
                    && mut_buf.capacity() <= max_entry =>
            {
                Self::bound_retained_backing(&mut mut_buf);
                let charge = Self::retained_byte_buffer_charge(&mut_buf);
                if mut_buf.as_ptr().align_offset(alignment) == 0
                    && mut_buf.capacity() <= len.saturating_mul(2)
                    && charge <= max_entry
                {
                    self.adopt_unique_byte_buffer(path, segment, mut_buf, alignment, seg_origin);
                } else {
                    self.insert_aligned_copy(
                        path,
                        Span::Segment(segment),
                        mut_buf.as_slice(),
                        alignment,
                        seg_origin,
                    );
                }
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
                // `Bytes::try_into_mut` reports `cap - prefix_offset` as
                // `capacity()`, which hides any retained uncharged prefix in
                // `bytes` 1.12.1. Copy to an exact aligned allocation so a
                // suffix slice never pins an uncharged parent buffer.
                self.insert_aligned_copy(
                    path,
                    Span::Segment(segment),
                    shared_buf.as_slice(),
                    alignment,
                    seg_origin,
                );
            }
        }
    }

    /// Caches a charged copy of `bytes` as Vortex segment `segment` of
    /// `path`, its start aligned to `alignment` bytes so a hit is served
    /// without another copy.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put_segment(&self, path: &Path, segment: u32, bytes: &[u8], alignment: usize) {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.insert_aligned_copy(&key, Span::Segment(segment), bytes, alignment, None);
    }

    /// Looks up one entry, counting the hit or miss.
    fn lookup(&self, path: &Arc<str>, span: Span) -> Option<Entry> {
        let entry = self.get_entry(path, span);
        let counter = if entry.is_some() {
            self.profile.record_hit();
            "bifrost_range_cache_hits_total"
        } else {
            self.profile.record_miss();
            "bifrost_range_cache_misses_total"
        };
        metrics::counter!(counter).increment(1);
        entry
    }

    /// Caches `bytes` as `range` of `path` and returns the shared handle.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put(&self, path: &Path, range: Range<u64>, bytes: Bytes) -> Bytes {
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
    /// boundary; reserves padded capacity before allocating and charges the
    /// actual backing capacity with it.
    fn insert_aligned_copy(
        &self,
        path: &Arc<str>,
        span: Span,
        bytes: &[u8],
        alignment: usize,
        origin: Option<SegmentOrigin>,
    ) {
        let max_entry = self.max_entry_bytes();
        if max_entry == 0 || bytes.len() > max_entry {
            return;
        }
        let alignment = alignment.max(1);
        let Some(padded) = bytes.len().checked_add(alignment.saturating_sub(1)) else {
            return;
        };
        if padded > max_entry {
            return;
        }
        let Ok(reservation) = self.resources.try_reserve_metadata(padded) else {
            self.profile.record_refusal();
            metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
            return;
        };
        let mut copy: Vec<u8> = Vec::new();
        if copy.try_reserve_exact(padded).is_err() {
            self.profile.record_refusal();
            metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        self.aligned_copy_count.fetch_add(1, AtomicOrdering::AcqRel);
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
