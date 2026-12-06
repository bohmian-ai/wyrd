//! The node's warehouse byte cache: Parquet byte ranges and Vortex segments.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
#[cfg(test)]
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, Weak};

use bytes::{Bytes, BytesMut};
use datafusion::error::Result as DataFusionResult;
use lru::LruCache;
#[cfg(test)]
use object_store::path::Path;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::{Bool, Constant, Primitive, Slice};
use vortex::array::validity::Validity;
use vortex::array::{ArrayId, ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::buffer::ByteBuffer;
use vortex::encodings::fastlanes::{
    BitPacked, BitPackedArrayExt as _, Delta, DeltaArrayExt as _, FoR, FoRArrayExt as _,
};
use vortex_onpair::OnPair;

use crate::oracle::vortex_engine::german_str::CompressedOnPairDict;
use crate::resources::{MetadataReservation, OracleMetadataResources};

/// Maximum single byte range or Vortex segment admitted to [`RangeCache`] (`32 MiB`).
///
/// Covers large shared string dictionaries (such as `URL` `OnPair` dictionary
/// segments > 4 MiB) so hot queries avoid repeated `pread64` syscalls, while
/// [`RangeCache::max_entry_bytes`] also bounds single entries to `limit / 4`
/// on larger caches so one segment never evicts the entire cache.
pub(crate) const MAX_CACHED_RANGE_BYTES: usize = 32 * 1024 * 1024;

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
/// last reference drops. Lookups read a sharded map, so concurrent scans never
/// serialize on the cache.
pub(crate) struct RangeCache {
    /// Bytes by object path and span, weighed by actual retained bytes.
    entries: mini_moka::sync::Cache<(Arc<str>, Span), Entry>,
    /// Configured byte ceiling for this cache.
    limit: u64,
    /// The Oracle memory root every cached allocation is charged to.
    resources: OracleMetadataResources,
    /// In-flight Vortex read buffers already wrapped in a shared charged
    /// allocation by [`Self::prepare_segment_read`], keyed by `(ptr_addr, len)`
    /// so [`Self::put_segment_buffer_arc`] can adopt them zero-copy even while the
    /// Vortex cache adapter retains its handle for the active scan.
    staged_segments: Mutex<HashMap<(usize, usize), Weak<ChargedSegmentBacking>>>,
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

/// One cached entry: its bytes, the alignment their start meets, and the
/// exact retained backing allocation size charged to the memory ledger.
#[derive(Clone)]
struct Entry {
    /// The cached bytes, backed by a charged owner.
    bytes: Bytes,
    /// The byte alignment `bytes` was stored at.
    alignment: usize,
    /// Actual retained backing allocation bytes charged to the memory ledger.
    charged_bytes: usize,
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
    /// Ownership of `bytes` on the Oracle memory root.
    _reservation: MetadataReservation,
}

/// Shared owner adapter allowing `Arc<ChargedSegmentBacking>` to back
/// [`bytes::Bytes`] via [`Bytes::from_owner`].
struct SharedChargedSegment(Arc<ChargedSegmentBacking>);

impl AsRef<[u8]> for SharedChargedSegment {
    fn as_ref(&self) -> &[u8] {
        self.0.bytes.as_slice()
    }
}

/// Number of staged in-flight read entries before dead weak references are
/// swept.
const STAGED_SEGMENT_SWEEP_THRESHOLD: usize = 64;

impl RangeCache {
    /// Builds an empty cache holding at most `limit` bytes of ranges, each
    /// charged to `resources` while it is retained.
    ///
    /// A range larger than `u32::MAX` bytes weighs `u32::MAX`, the most the
    /// cache can weigh one entry.
    pub(crate) fn new(limit: usize, resources: OracleMetadataResources) -> Self {
        let limit = u64::try_from(limit).unwrap_or(u64::MAX);
        let entries = mini_moka::sync::Cache::builder()
            .max_capacity(limit)
            .weigher(|_, entry: &Entry| u32::try_from(entry.charged_bytes).unwrap_or(u32::MAX))
            .build();
        Self {
            entries,
            limit,
            resources,
            staged_segments: Mutex::new(HashMap::new()),
        }
    }

    /// Returns this cache's configured byte ceiling.
    #[must_use]
    pub(crate) const fn limit_bytes(&self) -> u64 {
        self.limit
    }

    /// Drops every cached range/segment entry so a test read barrier observes
    /// a real object-store ranged read instead of a warm-cache hit.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_for_test(&self) {
        use mini_moka::sync::ConcurrentCacheExt as _;

        self.entries.invalidate_all();
        self.entries.sync();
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
        self.entries
            .get(&(key, Span::Range(range.clone())))
            .map(|entry| entry.bytes)
    }

    /// Test convenience wrapper around [`Self::get_segment_arc`] accepting a
    /// [`Path`].
    #[cfg(test)]
    pub(crate) fn get_segment(&self, path: &Path, segment: u32) -> Option<(Bytes, usize)> {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.get_segment_arc(&key, segment)
    }

    /// Returns the cached bytes of Vortex segment `segment` in `path` and the
    /// byte alignment they were stored at, counted as a hit or miss in
    /// `bifrost_range_cache_hits_total` / `bifrost_range_cache_misses_total`.
    ///
    /// Accepts a pre-shared `Arc<str>` path so per-segment lookups avoid
    /// allocating a `String` on every hit.
    pub(crate) fn get_segment_arc(&self, path: &Arc<str>, segment: u32) -> Option<(Bytes, usize)> {
        self.lookup(path, Span::Segment(segment))
            .map(|entry| (entry.bytes, entry.alignment))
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
        self.entries
            .get(&(Arc::clone(path), Span::Segment(segment)))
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
    /// ledger-charged backing allocation so the active scan and
    /// [`Self::put_segment_buffer_arc`] can share the exact allocation zero-copy.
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
                let key = (frozen.as_ptr().addr(), frozen.len());
                let owner = Arc::new(ChargedSegmentBacking {
                    bytes: frozen,
                    charged_bytes: charge,
                    _reservation: reservation,
                });
                if let Ok(mut staged) = self.staged_segments.lock() {
                    if staged.len() >= STAGED_SEGMENT_SWEEP_THRESHOLD {
                        staged.retain(|_, weak| weak.strong_count() > 0);
                    }
                    staged.insert(key, Arc::downgrade(&owner));
                }
                let shared = Bytes::from_owner(SharedChargedSegment(owner));
                ByteBuffer::from(shared).aligned(alignment)
            }
            Ok(mut_buf) => mut_buf.freeze(),
            Err(shared) => shared,
        }
    }

    /// Removes and upgrades a staged zero-copy segment backing if `key`
    /// matches an active [`Self::prepare_segment_read`] allocation.
    fn take_staged_segment(&self, key: (usize, usize)) -> Option<Arc<ChargedSegmentBacking>> {
        let weak = self.staged_segments.lock().ok()?.remove(&key)?;
        weak.upgrade()
    }

    /// Caches `buffer` as Vortex segment `segment` of `path`, transferring
    /// ownership without copying when `buffer` was staged by
    /// [`Self::prepare_segment_read`] or is uniquely owned, aligned to its
    /// declared alignment, and its backing capacity is within `2 * len`,
    /// [`MAX_CACHED_RANGE_BYTES`], and [`Self::limit_bytes`].
    ///
    /// Shared slices (such as coalesced reads) or oversized backing buffers are
    /// copied into an exact-sized aligned allocation so a small segment never
    /// pins a larger read. Segments above [`MAX_CACHED_RANGE_BYTES`] or
    /// [`Self::limit_bytes`] are skipped without allocating; memory refusals
    /// count in `bifrost_range_cache_refusals_total`.
    #[cfg(test)]
    pub(crate) fn put_segment_buffer(&self, path: &Path, segment: u32, buffer: ByteBuffer) {
        let key: Arc<str> = Arc::from(path.as_ref());
        self.put_segment_buffer_arc(&key, segment, buffer);
    }

    /// Like `put_segment_buffer`, accepting a pre-shared `Arc<str>` path so
    /// segment admission avoids cloning `Path` per segment.
    pub(crate) fn put_segment_buffer_arc(&self, path: &Arc<str>, segment: u32, buffer: ByteBuffer) {
        let len = buffer.len();
        let max_entry = self.max_entry_bytes();
        if len > max_entry {
            return;
        }
        let alignment = usize::from(buffer.alignment()).max(1);
        let key = (buffer.as_ptr().addr(), len);
        if let Some(owner) = self.take_staged_segment(key)
            && owner.bytes.as_ptr() == buffer.as_ptr()
            && owner.bytes.len() == len
            && owner.bytes.as_ptr().align_offset(alignment) == 0
        {
            let charged_bytes = owner.charged_bytes;
            let cached = Bytes::from_owner(SharedChargedSegment(owner));
            self.entries.insert(
                (Arc::clone(path), Span::Segment(segment)),
                Entry {
                    bytes: cached,
                    alignment,
                    charged_bytes,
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
                    _reservation: reservation,
                });
                let cached = Bytes::from_owner(SharedChargedSegment(owner));
                self.entries.insert(
                    (Arc::clone(path), Span::Segment(segment)),
                    Entry {
                        bytes: cached,
                        alignment,
                        charged_bytes: charge,
                    },
                );
            }
            Ok(mut_buf) => {
                self.insert_aligned_copy(
                    path,
                    Span::Segment(segment),
                    mut_buf.as_slice(),
                    alignment,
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
                        self.entries.insert(
                            (Arc::clone(path), Span::Segment(segment)),
                            Entry {
                                bytes: cached,
                                alignment,
                                charged_bytes: charge,
                            },
                        );
                    }
                    Ok(mut_bytes) => {
                        self.insert_aligned_copy(
                            path,
                            Span::Segment(segment),
                            mut_bytes.as_ref(),
                            alignment,
                        );
                    }
                    Err(shared_bytes) => {
                        self.insert_aligned_copy(
                            path,
                            Span::Segment(segment),
                            shared_bytes.as_ref(),
                            alignment,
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
        self.insert_aligned_copy(&key, Span::Segment(segment), bytes, alignment);
    }

    /// Looks up one entry, counting the hit or miss.
    fn lookup(&self, path: &Arc<str>, span: Span) -> Option<Entry> {
        let entry = self.entries.get(&(Arc::clone(path), span));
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
        self.entries.insert(
            (Arc::from(path.as_ref()), Span::Range(range)),
            Entry {
                bytes: cached.clone(),
                alignment: 1,
                charged_bytes,
            },
        );
        cached
    }

    /// Caches a charged copy of `bytes` starting at an `alignment`-byte
    /// boundary; the padding that alignment needs is charged with it.
    fn insert_aligned_copy(&self, path: &Arc<str>, span: Span, bytes: &[u8], alignment: usize) {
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
        self.entries.insert(
            (Arc::clone(path), span),
            Entry {
                bytes,
                alignment,
                charged_bytes,
            },
        );
    }
}

impl std::fmt::Debug for RangeCache {
    /// Shows the cache's size, never its bytes.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RangeCache")
            .field("entries", &self.entries.entry_count())
            .field("bytes", &self.entries.weighted_size())
            .finish_non_exhaustive()
    }
}

/// Default upper bound for [`DecodedOnPairCache`] (`4 GiB` on 32+ GiB pods).
///
/// Actual cache ceiling is `min(data_cache_bytes, MAX_DECODED_ONPAIR_CACHE_BYTES)`
/// so smaller pods scale proportionally and every cached entry is dynamically
/// charged to [`OracleMetadataResources`].
pub(crate) const MAX_DECODED_ONPAIR_CACHE_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Number of independent LRU shards in [`DecodedOnPairCache`] to eliminate lock
/// contention across parallel scan/ingest workers.
const DECODED_ONPAIR_SHARDS: usize = 32;

/// Maximum Vortex array tree nodes inspected when building a [`DecodedOnPairKey`].
const MAX_ONPAIR_KEY_NODES: usize = 32;

/// Maximum host buffer handles pinned by one [`DecodedOnPairKey`].
const MAX_ONPAIR_KEY_BUFFERS: usize = 16;

/// ABA-safe, zero-content-hash structural key identifying an immutable
/// host-resident `OnPair` Vortex array.
///
/// Combines the exact tree structure (`encoding_id`, `len`, nullability, slot
/// presence, and encoding metadata such as BitPacked width/offset or FoR
/// reference) with the `(ptr_addr, len)` of every host buffer in the subtree.
/// Each cached entry retains lightweight `ByteBuffer` clones of those exact
/// host buffers so the backing allocations cannot be freed or reused at the
/// same address while cached.
#[derive(Clone, PartialEq, Eq, Hash)]
struct DecodedOnPairKey {
    /// Number of visible rows in the `OnPair` array.
    row_len: usize,
    /// Validity kind tag (`0` NonNullable, `1` AllValid, `2` AllInvalid, `3` Array).
    validity_tag: u8,
    /// Depth-first node descriptors `(encoding_id, len, is_nullable, slot_mask)`.
    nodes: Vec<(ArrayId, usize, bool, u32)>,
    /// Concatenated deterministic `metadata_fmt` descriptions separated by `\x1f`.
    metadata: String,
    /// Immutable host buffer identities `(ptr_addr, byte_len)` in traversal order.
    buffers: Vec<(usize, usize)>,
}

/// Estimated per-entry `LruCache` node overhead (linked-list pointers + map bucket).
const LRU_NODE_OVERHEAD_BYTES: usize = 64;

impl DecodedOnPairKey {
    /// Returns the heap bytes owned by this key's internal vectors and metadata string.
    #[inline]
    fn structural_bytes(&self) -> usize {
        self.nodes
            .capacity()
            .saturating_mul(size_of::<(ArrayId, usize, bool, u32)>())
            .saturating_add(self.metadata.capacity())
            .saturating_add(
                self.buffers
                    .capacity()
                    .saturating_mul(size_of::<(usize, usize)>()),
            )
    }
}

/// Computes the cache-owned structural overhead (excluding `RangeCache`-backed
/// byte payloads and `CompressedOnPairDict::allocated_bytes`) for one entry.
#[inline]
fn entry_structural_bytes(key: &DecodedOnPairKey, pinned_buffers: &[ByteBuffer]) -> usize {
    size_of::<DecodedOnPairKey>()
        .saturating_add(key.structural_bytes())
        .saturating_add(size_of::<DecodedOnPairEntry>())
        .saturating_add(pinned_buffers.len().saturating_mul(size_of::<ByteBuffer>()))
        .saturating_add(LRU_NODE_OVERHEAD_BYTES)
}

/// One cached unpacked [`CompressedOnPairDict`] entry inside a [`DecodedOnPairShard`].
struct DecodedOnPairEntry {
    /// Shared immutable zero-copy unpacked `OnPair` dictionary (carrying its
    /// own [`MetadataReservation`] until the final `Arc` drops).
    dict: Arc<CompressedOnPairDict>,
    /// Exact retained byte charge (`dict.allocated_bytes() + structural_bytes`)
    /// accounted against [`DecodedOnPairCache::limit_bytes`].
    charged_bytes: usize,
    /// Monotonic access sequence used for global LRU eviction across shards.
    last_access: u64,
    /// Retained lightweight `ByteBuffer` clones pinning every host buffer in the
    /// cache key so addresses can never suffer ABA reuse while cached.
    _pinned_buffers: Vec<ByteBuffer>,
    /// Optional Oracle memory-root reservation for this cache entry's structural
    /// overhead (key, metadata string, pinned-buffer handles, LRU node), released
    /// when evicted from the cache.
    _structural_reservation: Option<MetadataReservation>,
}

/// One lock-independent shard of [`DecodedOnPairCache`].
struct DecodedOnPairShard {
    /// Per-shard LRU table (eviction is driven by global byte budget).
    lru: LruCache<DecodedOnPairKey, DecodedOnPairEntry>,
}

/// Bounded, sharded, ledger-charged LRU cache of immutable unpacked
/// [`CompressedOnPairDict`] segments.
///
/// Eliminates repeated FastLanes BitPacked `u16` code and `u32` offset unpacks
/// across hot queries by keying on the immutable host buffer identities of
/// `RangeCache`-backed `OnPair` segments (O(1) lookup, zero content hashing,
/// 100% ABA-free via retained `ByteBuffer` pins).
pub(crate) struct DecodedOnPairCache {
    /// Independent LRU shards indexed by `(key_hash as usize) & (SHARDS - 1)`.
    shards: [Mutex<DecodedOnPairShard>; DECODED_ONPAIR_SHARDS],
    /// Hard byte ceiling across all shards combined.
    limit_bytes: usize,
    /// Current retained byte total across all shards.
    total_bytes: AtomicUsize,
    /// Monotonic access counter for global LRU victim selection across shards.
    access_clock: AtomicU64,
    /// Optional Oracle metadata-memory root charging every cached entry.
    resources: Option<OracleMetadataResources>,
}

impl DecodedOnPairCache {
    /// Builds an empty [`DecodedOnPairCache`] capped at `limit_bytes`, charging
    /// every cached entry to `resources` when present.
    #[must_use]
    pub(crate) fn new(limit_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                Mutex::new(DecodedOnPairShard {
                    lru: LruCache::unbounded(),
                })
            }),
            limit_bytes,
            total_bytes: AtomicUsize::new(0),
            access_clock: AtomicU64::new(1),
            resources,
        }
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

    /// Drops every cached unpacked `OnPair` entry and releases all associated
    /// memory-ledger reservations.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn clear(&self) {
        for shard in &self.shards {
            if let Ok(mut guard) = shard.lock() {
                while let Some((_, entry)) = guard.lru.pop_lru() {
                    self.total_bytes
                        .fetch_sub(entry.charged_bytes, AtomicOrdering::AcqRel);
                }
            }
        }
    }

    /// Computes the shard index for `key`.
    #[inline]
    fn shard_index(key: &DecodedOnPairKey) -> usize {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        usize::try_from(hasher.finish() & ((DECODED_ONPAIR_SHARDS - 1) as u64))
            .expect("shard mask fits in usize")
    }

    /// Looks up `key` in its owning shard, updating its LRU recency and access
    /// timestamp on hit.
    fn get(&self, key: &DecodedOnPairKey) -> Option<Arc<CompressedOnPairDict>> {
        let idx = Self::shard_index(key);
        let mut guard = self.shards[idx].lock().ok()?;
        let entry = guard.lru.get_mut(key)?;
        entry.last_access = self.access_clock.fetch_add(1, AtomicOrdering::Relaxed);
        Some(Arc::clone(&entry.dict))
    }

    /// Evicts the single globally oldest LRU entry across all shards.
    ///
    /// Acquires at most one shard lock at a time (never nested), guaranteeing
    /// deadlock freedom. Returns `true` if an entry was evicted.
    fn evict_one_lru(&self) -> bool {
        let mut oldest: Option<(usize, u64)> = None;
        for (idx, shard) in self.shards.iter().enumerate() {
            if let Ok(guard) = shard.lock()
                && let Some((_, entry)) = guard.lru.peek_lru()
            {
                let seq = entry.last_access;
                if oldest.is_none_or(|(_, best_seq)| seq < best_seq) {
                    oldest = Some((idx, seq));
                }
            }
        }
        let Some((victim_idx, _)) = oldest else {
            return false;
        };
        if let Ok(mut guard) = self.shards[victim_idx].lock()
            && let Some((_, evicted)) = guard.lru.pop_lru()
        {
            self.total_bytes
                .fetch_sub(evicted.charged_bytes, AtomicOrdering::AcqRel);
            return true;
        }
        false
    }

    /// Evicts globally oldest LRU entries until `total_bytes <= limit_bytes`
    /// or no entries remain.
    fn evict_to_limit(&self) {
        while self.total_bytes.load(AtomicOrdering::Acquire) > self.limit_bytes {
            if !self.evict_one_lru() {
                break;
            }
        }
    }

    /// Inserts `(key, dict, pinned_buffers)` into the cache if it fits within
    /// `limit_bytes` and the Oracle memory ledger, returning the canonical
    /// `Arc<CompressedOnPairDict>` (reusing an existing concurrent insertion if
    /// another worker beat us to the same key).
    ///
    /// When `resources` is configured, the dictionary's own [`MetadataReservation`]
    /// is attached directly to [`CompressedOnPairDict`] so it stays charged until
    /// the final `Arc` drops (even if evicted while a query still borrows it),
    /// while structural cache overhead is charged on [`DecodedOnPairEntry`].
    fn insert_or_get(
        &self,
        key: DecodedOnPairKey,
        mut dict: CompressedOnPairDict,
        mut pinned_buffers: Vec<ByteBuffer>,
    ) -> Arc<CompressedOnPairDict> {
        pinned_buffers.shrink_to_fit();
        let dict_bytes = dict.allocated_bytes();
        let structural_bytes = entry_structural_bytes(&key, &pinned_buffers);
        let charged_bytes = dict_bytes.saturating_add(structural_bytes);
        if self.limit_bytes == 0 || dict_bytes == 0 || charged_bytes > self.limit_bytes {
            return Arc::new(dict);
        }
        let idx = Self::shard_index(&key);
        // Fast check before reserving metadata bytes in case a peer already inserted.
        if let Ok(mut guard) = self.shards[idx].lock()
            && let Some(existing) = guard.lru.get_mut(&key)
        {
            existing.last_access = self.access_clock.fetch_add(1, AtomicOrdering::Relaxed);
            return Arc::clone(&existing.dict);
        }
        let (dict_reservation, structural_reservation) = if let Some(resources) = &self.resources {
            let dict_res = loop {
                match resources.try_reserve_metadata(dict_bytes) {
                    Ok(res) => break res,
                    Err(_) => {
                        if !self.evict_one_lru() {
                            return Arc::new(dict);
                        }
                    }
                }
            };
            let struct_res = loop {
                match resources.try_reserve_metadata(structural_bytes) {
                    Ok(res) => break res,
                    Err(_) => {
                        if !self.evict_one_lru() {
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
        let canonical = {
            let Ok(mut guard) = self.shards[idx].lock() else {
                return arc;
            };
            if let Some(existing) = guard.lru.get_mut(&key) {
                existing.last_access = self.access_clock.fetch_add(1, AtomicOrdering::Relaxed);
                return Arc::clone(&existing.dict);
            }
            let seq = self.access_clock.fetch_add(1, AtomicOrdering::Relaxed);
            guard.lru.put(
                key,
                DecodedOnPairEntry {
                    dict: Arc::clone(&arc),
                    charged_bytes,
                    last_access: seq,
                    _pinned_buffers: pinned_buffers,
                    _structural_reservation: structural_reservation,
                },
            );
            self.total_bytes
                .fetch_add(charged_bytes, AtomicOrdering::AcqRel);
            arc
        };
        if self.total_bytes.load(AtomicOrdering::Acquire) > self.limit_bytes {
            self.evict_to_limit();
        }
        canonical
    }

    /// Looks up or unpacks `source` into an immutable [`CompressedOnPairDict`].
    ///
    /// Returns `Ok(None)` when `source` is not an [`OnPair`] array. Host-resident
    /// `OnPair` arrays are cached by their structural + host-buffer-pointer key;
    /// non-host or oversized arrays bypass caching and unpack directly.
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
        let key_opt = if self.limit_bytes > 0 {
            extract_onpair_key(source)
        } else {
            None
        };
        if let Some(key) = &key_opt
            && let Some(hit) = self.get(key)
        {
            return Ok(Some(hit));
        }
        let Some(dict) = CompressedOnPairDict::try_new(source, ctx)? else {
            return Ok(None);
        };
        if let Some(key) = key_opt
            && let Some(pinned) = collect_pinned_buffers(source)
        {
            return Ok(Some(self.insert_or_get(key, dict, pinned)));
        }
        Ok(Some(Arc::new(dict)))
    }
}

impl std::fmt::Debug for DecodedOnPairCache {
    /// Shows the cache's byte usage and ceiling, never its dictionary contents.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DecodedOnPairCache")
            .field("limit_bytes", &self.limit_bytes)
            .field(
                "total_bytes",
                &self.total_bytes.load(AtomicOrdering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

/// Display adapter forwarding [`VortexArrayRef::metadata_fmt`] into `write!`.
struct NodeMetaDisplay<'a>(&'a VortexArrayRef);

impl std::fmt::Display for NodeMetaDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.metadata_fmt(f)
    }
}

/// Appends explicit semantic metadata for every audited Vortex encoding allowed
/// inside a cached `OnPair` subtree, returning `false` (fail-closed) for any
/// unknown encoding whose `metadata_fmt` might omit semantic state.
fn write_audited_node_metadata(node: &VortexArrayRef, out: &mut String) -> bool {
    if node.as_opt::<OnPair>().is_some() {
        let _ = write!(out, "\x1fonpair:{}", NodeMetaDisplay(node));
        true
    } else if let Some(prim) = node.as_opt::<Primitive>() {
        let _ = write!(out, "\x1fprim:{:?}", prim.ptype());
        true
    } else if let Some(bp) = node.as_opt::<BitPacked>() {
        let _ = write!(
            out,
            "\x1fbp:off={},meta={}",
            bp.offset(),
            NodeMetaDisplay(node),
        );
        if let Some(patches) = bp.patches() {
            let _ = write!(
                out,
                ",patches=(off={},len={},chunk_off={:?})",
                patches.offset(),
                patches.array_len(),
                patches.offset_within_chunk(),
            );
        }
        true
    } else if let Some(for_arr) = node.as_opt::<FoR>() {
        let _ = write!(
            out,
            "\x1ffor:refs={:?},meta={}",
            for_arr.references(),
            NodeMetaDisplay(node),
        );
        true
    } else if let Some(delta) = node.as_opt::<Delta>() {
        let _ = write!(out, "\x1fdelta:off={}", delta.offset());
        true
    } else if let Some(bool_arr) = node.as_opt::<Bool>() {
        let _ = write!(
            out,
            "\x1fbool:off={},meta={}",
            bool_arr.to_bit_buffer().offset(),
            NodeMetaDisplay(node),
        );
        true
    } else if let Some(constant) = node.as_opt::<Constant>() {
        let _ = write!(out, "\x1fconst:{:?}", constant.scalar());
        true
    } else if node.encoding_id().as_ref() == "vortex.shared" {
        let _ = write!(out, "\x1fshared");
        true
    } else if let Some(slice) = node.as_opt::<Slice>() {
        let _ = write!(out, "\x1fslice:{:?}", slice.slice_range());
        true
    } else {
        false
    }
}

/// Extracts an ABA-safe structural + host-buffer-pointer key from an [`OnPair`]
/// array without cloning any buffers or hashing buffer contents.
///
/// Returns `None` if `source` is not an `OnPair` array, contains non-host
/// buffers, contains an unaudited child encoding, has no host buffers to pin,
/// or exceeds the bounded node/buffer cap.
fn extract_onpair_key(source: &VortexArrayRef) -> Option<DecodedOnPairKey> {
    let onpair = source.as_opt::<OnPair>()?;
    let validity_tag = match onpair.array().validity().ok()? {
        Validity::NonNullable => 0u8,
        Validity::AllValid => 1u8,
        Validity::AllInvalid => 2u8,
        Validity::Array(_) => 3u8,
    };
    let mut nodes = Vec::with_capacity(8);
    let mut metadata = String::with_capacity(128);
    let mut buffers = Vec::with_capacity(8);
    for node in source.depth_first_traversal() {
        if nodes.len() >= MAX_ONPAIR_KEY_NODES {
            return None;
        }
        let mut slot_mask = 0u32;
        for (i, slot) in node.slots().iter().enumerate() {
            if i < 32 && slot.is_some() {
                slot_mask |= 1u32 << i;
            }
        }
        nodes.push((
            node.encoding_id(),
            node.len(),
            node.dtype().is_nullable(),
            slot_mask,
        ));
        if !write_audited_node_metadata(&node, &mut metadata) {
            return None;
        }
        for handle in node.buffer_handles() {
            let host = handle.as_host_opt()?;
            if buffers.len() >= MAX_ONPAIR_KEY_BUFFERS {
                return None;
            }
            buffers.push((host.as_ptr().addr(), host.len()));
        }
    }
    if buffers.is_empty() {
        return None;
    }
    nodes.shrink_to_fit();
    metadata.shrink_to_fit();
    buffers.shrink_to_fit();
    Some(DecodedOnPairKey {
        row_len: onpair.len(),
        validity_tag,
        nodes,
        metadata,
        buffers,
    })
}

/// Collects lightweight `ByteBuffer` clones of every host buffer in `source`'s
/// subtree so cached entries pin their backing allocations against ABA reuse.
fn collect_pinned_buffers(source: &VortexArrayRef) -> Option<Vec<ByteBuffer>> {
    let mut pinned = Vec::with_capacity(8);
    for node in source.depth_first_traversal() {
        for handle in node.buffer_handles() {
            let host = handle.as_host_opt()?;
            if pinned.len() >= MAX_ONPAIR_KEY_BUFFERS {
                return None;
            }
            pinned.push(host.clone());
        }
    }
    if pinned.is_empty() {
        return None;
    }
    Some(pinned)
}

#[cfg(test)]
mod tests {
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
        use mini_moka::sync::ConcurrentCacheExt as _;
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
        cache.entries.sync();
        assert_eq!(cache.entries.entry_count(), 1);

        // Oversized segment (> MAX_CACHED_RANGE_BYTES) is not admitted and does not evict hot segment 1.
        let oversized = ByteBuffer::copy_from(vec![8_u8; MAX_CACHED_RANGE_BYTES + 1]);
        cache.put_segment_buffer(&path, 2, oversized);
        cache.entries.sync();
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
        use mini_moka::sync::ConcurrentCacheExt as _;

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
        cache.entries.sync();
        assert!(cache.entries.weighted_size() <= 1_024);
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
        use mini_moka::sync::ConcurrentCacheExt as _;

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
        cache
            .entries
            .invalidate(&(Arc::from(path.as_ref()), Span::Range(0..4_096)));
        cache.entries.sync();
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
        use mini_moka::sync::ConcurrentCacheExt as _;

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
        cache.entries.sync();
        assert_eq!(
            cache.entries.weighted_size(),
            spare_cap as u64,
            "cache weight must match retained backing capacity"
        );

        cache
            .entries
            .invalidate(&(Arc::from(path.as_ref()), Span::Range(0..2_048)));
        cache.entries.sync();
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
        use mini_moka::sync::ConcurrentCacheExt as _;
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
        cache
            .entries
            .invalidate(&(Arc::from(path.as_ref()), Span::Segment(7)));
        cache.entries.sync();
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
        cache.entries.invalidate_all();
        cache.entries.sync();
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
        let before_1 = probe.total_bytes();
        let d1 = probe
            .get_or_try_build(&arr1, &mut ctx)
            .expect("build 1")
            .expect("is onpair");
        let b1 = probe.total_bytes() - before_1;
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

        let before_2 = probe.total_bytes();
        let _d2 = probe
            .get_or_try_build(&arr2, &mut ctx)
            .expect("build 2")
            .expect("is onpair");
        let b2 = probe.total_bytes() - before_2;
        probe.clear();
        assert_eq!(probe.total_bytes(), 0);
        assert_eq!(probe.entry_count(), 0);

        // Tight byte budget: fits arr0 + arr1, inserting arr2 must evict LRU (arr0).
        let tight_limit = b0 + b1 + b2.saturating_sub(1);
        let tight = DecodedOnPairCache::new(tight_limit, Some(oracle.metadata()));
        let t0 = tight
            .get_or_try_build(&arr0, &mut ctx)
            .expect("t0")
            .expect("onpair");
        let t1 = tight
            .get_or_try_build(&arr1, &mut ctx)
            .expect("t1")
            .expect("onpair");
        // Touch arr0 so arr1 becomes the oldest LRU victim.
        let t0_again = tight
            .get_or_try_build(&arr0, &mut ctx)
            .expect("t0 again")
            .expect("onpair");
        assert!(Arc::ptr_eq(&t0, &t0_again));
        let _t2 = tight
            .get_or_try_build(&arr2, &mut ctx)
            .expect("t2")
            .expect("onpair");
        assert!(
            tight.total_bytes() <= tight_limit,
            "total_bytes {} must stay within tight cap {tight_limit}",
            tight.total_bytes()
        );
        // arr0 and arr2 should remain resident; arr1 was evicted.
        let t0_after = tight
            .get_or_try_build(&arr0, &mut ctx)
            .expect("t0 after")
            .expect("onpair");
        assert!(
            Arc::ptr_eq(&t0, &t0_after),
            "recently touched arr0 must survive eviction"
        );
        let t1_rebuilt = tight
            .get_or_try_build(&arr1, &mut ctx)
            .expect("t1 rebuilt")
            .expect("onpair");
        assert!(
            !Arc::ptr_eq(&t1, &t1_rebuilt),
            "evicted LRU entry arr1 must have been rebuilt"
        );
        tight.clear();
        assert_eq!(tight.total_bytes(), 0);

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
}
