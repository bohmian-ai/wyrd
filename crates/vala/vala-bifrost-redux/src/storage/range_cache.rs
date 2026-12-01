//! The node's warehouse byte cache: Parquet byte ranges and Vortex segments.

#[cfg(test)]
use std::ops::Range;

use bytes::Bytes;
use object_store::path::Path;

use crate::resources::{MetadataReservation, OracleMetadataResources};

/// Bytes Oracle scans read from warehouse objects, served again without a
/// store read.
///
/// Warehouse objects are written once under unique names and never
/// rewritten, so bytes read from one stay correct for as long as they are
/// cached. Each Parquet entry is one exact range a scan asked for: repeated
/// queries read the same column chunks and pages, so the same ranges recur.
/// Each Vortex entry is one segment, the unit a Vortex scan requests before
/// it coalesces reads, so a segment recurs however its reads were merged.
/// Entries
/// are weighed by their bytes against a byte limit, a ceiling rather than a
/// reservation. Each entry's allocation carries its own charge on the Oracle
/// memory root, so the cache withholds nothing while empty and an evicted
/// range a scan still holds stays charged until its last reference drops.
/// Lookups read a sharded map, so concurrent scans never serialize on the
/// cache.
pub(crate) struct RangeCache {
    /// Bytes by object path and span, weighed in bytes.
    entries: mini_moka::sync::Cache<(Path, Span), Entry>,
    /// The Oracle memory root every cached allocation is charged to.
    resources: OracleMetadataResources,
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

/// One cached entry: its bytes and the alignment their start meets.
#[derive(Clone)]
struct Entry {
    /// The cached bytes, backed by a [`ChargedRange`].
    bytes: Bytes,
    /// The byte alignment `bytes` was stored at.
    alignment: usize,
}

/// One cached entry's allocation and the charge it owns.
struct ChargedRange {
    /// The copied range.
    bytes: Vec<u8>,
    /// Ownership of `bytes` on the Oracle memory root.
    _reservation: MetadataReservation,
}

impl AsRef<[u8]> for ChargedRange {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl RangeCache {
    /// Builds an empty cache holding at most `limit` bytes of ranges, each
    /// charged to `resources` while it is retained.
    ///
    /// A range larger than `u32::MAX` bytes weighs `u32::MAX`, the most the
    /// cache can weigh one entry.
    pub(crate) fn new(limit: usize, resources: OracleMetadataResources) -> Self {
        let entries = mini_moka::sync::Cache::builder()
            .max_capacity(u64::try_from(limit).unwrap_or(u64::MAX))
            .weigher(|_, entry: &Entry| u32::try_from(entry.bytes.len()).unwrap_or(u32::MAX))
            .build();
        Self { entries, resources }
    }

    /// Returns the cached bytes of `range` in `path`.
    #[cfg(test)]
    ///
    /// Each lookup counts in `bifrost_range_cache_hits_total` or
    /// `bifrost_range_cache_misses_total`.
    pub(crate) fn get(&self, path: &Path, range: &Range<u64>) -> Option<Bytes> {
        self.lookup(path, Span::Range(range.clone()))
            .map(|entry| entry.bytes)
    }

    /// Returns the cached bytes of Vortex segment `segment` in `path` and
    /// the byte alignment they were stored at, counted as [`Self::get`]
    /// counts a range.
    pub(crate) fn get_segment(&self, path: &Path, segment: u32) -> Option<(Bytes, usize)> {
        self.lookup(path, Span::Segment(segment))
            .map(|entry| (entry.bytes, entry.alignment))
    }

    /// Caches a charged copy of `bytes` as Vortex segment `segment` of
    /// `path`, its start aligned to `alignment` bytes so a hit is served
    /// without another copy. Refused as [`Self::put`] refuses a range.
    pub(crate) fn put_segment(&self, path: &Path, segment: u32, bytes: &[u8], alignment: usize) {
        self.insert(path, Span::Segment(segment), bytes, alignment);
    }

    /// Looks up one entry, counting the hit or miss.
    fn lookup(&self, path: &Path, span: Span) -> Option<Entry> {
        let bytes = self.entries.get(&(path.clone(), span));
        let counter = if bytes.is_some() {
            "bifrost_range_cache_hits_total"
        } else {
            "bifrost_range_cache_misses_total"
        };
        metrics::counter!(counter).increment(1);
        bytes
    }

    /// Caches a charged copy of `bytes` as `range` of `path`.
    #[cfg(test)]
    ///
    /// The copy is what makes an entry's weight and charge its true size: a
    /// range a store returns may be a slice of a larger coalesced read, which
    /// the slice would otherwise keep alive. When the Oracle memory root
    /// cannot cover the copy, the range is not cached, so cache growth never
    /// displaces active work; the refusal counts in
    /// `bifrost_range_cache_refusals_total`.
    pub(crate) fn put(&self, path: &Path, range: Range<u64>, bytes: &[u8]) {
        self.insert(path, Span::Range(range), bytes, 1);
    }

    /// Caches a charged copy of `bytes` starting at an `alignment`-byte
    /// boundary; the padding that alignment needs is charged with it.
    fn insert(&self, path: &Path, span: Span, bytes: &[u8], alignment: usize) {
        let padded = bytes.len().saturating_add(alignment.saturating_sub(1));
        let Ok(reservation) = self.resources.try_reserve_metadata(padded) else {
            metrics::counter!("bifrost_range_cache_refusals_total").increment(1);
            return;
        };
        let mut copy = vec![0_u8; padded];
        let alignment = alignment.max(1);
        let start = copy.as_ptr().align_offset(alignment);
        copy[start..start + bytes.len()].copy_from_slice(bytes);
        let charged = ChargedRange {
            bytes: copy,
            _reservation: reservation,
        };
        let bytes = Bytes::from_owner(charged).slice(start..start + bytes.len());
        self.entries
            .insert((path.clone(), span), Entry { bytes, alignment });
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
        cache.put(&path, 4..8, b"abcd");
        assert_eq!(cache.get(&path, &(4..8)).as_deref(), Some(&b"abcd"[..]));
        assert_eq!(cache.get(&path, &(4..9)), None);
        assert_eq!(
            cache.get(&Path::from("tenant/spans/b.parquet"), &(4..8)),
            None
        );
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
            cache.put(&path, start * 512..(start + 1) * 512, &[0; 512]);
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
        cache.put(&path, 0..4_096, &[1; 4_096]);
        assert_eq!(used(), idle + 4_096);
        let held = cache.get(&path, &(0..4_096)).expect("the range is cached");
        cache
            .entries
            .invalidate(&(path.clone(), Span::Range(0..4_096)));
        cache.entries.sync();
        assert_eq!(used(), idle + 4_096, "a held evicted range stays charged");
        drop(held);
        assert_eq!(used(), idle, "the last reference returns the bytes");

        cache.put(&path, 0..2, &vec![0; 2 << 30]);
        assert!(
            cache.get(&path, &(0..2)).is_none(),
            "an uncovered range is not cached"
        );
        assert_eq!(used(), idle);
    }
}
