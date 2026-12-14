//! Immutable, cached, bucket-ordered dictionary-owner runs for global
//! `COUNT(DISTINCT bytes)`.
//!
//! One [`DictOwnerRuns`] stores every non-null entry of one proven fully
//! referenced, cache-resident string dictionary as 16-byte `(val_hash, code)`
//! records ordered by `(partition, sub_bucket)` owner bucket
//! (`hash & 31`, `(hash >> 5) & 63`, yielding `2^11 = 2,048` buckets).
//!
//! On warm global `COUNT(DISTINCT bytes)` executions, workers admit the
//! prepared [`Arc<DictOwnerRuns>`] in `O(1)` per dictionary slice instead of
//! re-iterating and re-scattering every dictionary entry on every query, and
//! the merge phase reads each partition's 64 pre-bucketed L2-resident slices
//! directly with batched bounds prefetching and exact collision verification.
//!
//! [`DictOwnerRunCache`] enforces a strict byte ceiling, charges every
//! retained run to the shared [`OracleMetadataResources`] owner (when
//! configured), evicts least-recently-used runs on ceiling or pool refusal,
//! and supports explicit invalidation/clearing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use datafusion::common::hash_utils::LocalByteHasher;
use lru::LruCache;
use vortex::mask::Mask;

use crate::oracle::fused::keys::strings::BYTE_HASHER_SEED;
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::CachedDecodedVarBinView;
use crate::storage::file_cache::RetainedFlatDict;

/// Number of top-level radix partitions in an owner run
/// (`val_hash & (OWNER_RUN_PARTITIONS - 1)`).
pub(crate) const OWNER_RUN_PARTITIONS: usize = 32;

/// Number of L2-resident sub-buckets per partition in an owner run
/// (`(val_hash >> 5) & (OWNER_RUN_SUB_BUCKETS - 1)`).
pub(crate) const OWNER_RUN_SUB_BUCKETS: usize = 64;

/// Total owner buckets (`2^11 = 2,048`) per prepared run.
pub(crate) const OWNER_RUN_BUCKETS: usize = OWNER_RUN_PARTITIONS * OWNER_RUN_SUB_BUCKETS;

/// Bit shift from partition bits to sub-bucket bits.
const OWNER_RUN_SUB_SHIFT: u32 = OWNER_RUN_PARTITIONS.trailing_zeros();

/// Exact retained cache-entry overhead per [`DictOwnerRunCache`] slot
/// excluding the shared `lru` hashbrown bucket table (which is tracked
/// separately by high-water map capacity because `lru::LruCache` retains
/// its hashbrown backing across individual `pop` calls until replaced):
/// `Arc<DictOwnerRuns>` inner (`2 * usize + DictOwnerRuns`),
/// `Arc<OwnerRunSlot>` inner (`2 * usize + OwnerRunSlot`), and
/// `lru` doubly-linked list node (`OwnerRunKey + Arc<OwnerRunSlot> + 2 * ptr`).
const OWNER_RUN_NODE_OVERHEAD_BYTES: usize = (2 * size_of::<usize>() + size_of::<DictOwnerRuns>())
    + (2 * size_of::<usize>() + size_of::<OwnerRunSlot>())
    + (size_of::<OwnerRunKey>() + size_of::<Arc<OwnerRunSlot>>() + 2 * size_of::<usize>());

/// Computes the retained `hashbrown` bucket/control-byte table bytes held by
/// `lru::LruCache` for a high-water entry count `peak_entries`.
#[inline]
#[must_use]
fn lru_map_table_bytes(peak_entries: usize) -> usize {
    if peak_entries == 0 {
        return 0;
    }
    let buckets = peak_entries
        .saturating_mul(8)
        .div_ceil(7)
        .max(4)
        .next_power_of_two();
    buckets
        .saturating_mul(size_of::<OwnerRunKey>() + size_of::<usize>() + 1)
        .saturating_add(16)
}

/// Tenant-qualified immutable dictionary identity for [`OwnerRunKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum OwnerRunDictId {
    /// Address of a pinned cache-resident [`RetainedFlatDict`] admitted from
    /// the tenant-isolated `ImmutableFileCache`. Because [`DictOwnerRuns`]
    /// pins a clone of the [`RetainedFlatDict`] while cached, this address
    /// cannot be reused by any other dictionary until the run is evicted or
    /// invalidated.
    FlatPtr(usize),
    /// Tenant-qualified 32-byte BLAKE3 digest from `DecodedOnPairCache` for a
    /// cache-resident [`CachedDecodedVarBinView`].
    VarBinViewDigest([u8; 32]),
}

/// Physical dictionary layout encoded in [`OwnerRunKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum OwnerRunLayout {
    /// Contiguous flat byte dictionary ([`RetainedFlatDict`]).
    FlatBytes,
    /// Decoded Arrow/Vortex `VarBinView` dictionary ([`CachedDecodedVarBinView`]).
    VarBinViewBytes,
}

/// Cache key identifying one prepared dictionary-owner run by tenant-qualified
/// immutable dictionary identity, physical layout, and partition specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OwnerRunKey {
    /// Tenant-qualified immutable dictionary identity.
    dict_id: OwnerRunDictId,
    /// Physical dictionary layout.
    layout: OwnerRunLayout,
    /// Number of top-level radix partitions.
    partitions: u16,
    /// Number of sub-buckets per partition.
    sub_buckets: u16,
}

impl OwnerRunKey {
    /// Derives the key for a cache-resident [`RetainedFlatDict`], returning
    /// `None` for uncached query-scoped dictionaries so they never enter the
    /// shared cache.
    #[must_use]
    fn for_flat(dict: &RetainedFlatDict) -> Option<Self> {
        match dict {
            RetainedFlatDict::Cached(_) | RetainedFlatDict::CachedNullable(_) => Some(Self {
                dict_id: OwnerRunDictId::FlatPtr(std::ptr::from_ref(dict.flat()) as usize),
                layout: OwnerRunLayout::FlatBytes,
                partitions: u16::try_from(OWNER_RUN_PARTITIONS).ok()?,
                sub_buckets: u16::try_from(OWNER_RUN_SUB_BUCKETS).ok()?,
            }),
            RetainedFlatDict::Uncached(_) | RetainedFlatDict::UncachedNullable(_) => None,
        }
    }

    /// Derives the key for a cache-resident [`CachedDecodedVarBinView`] using
    /// its tenant-qualified `DecodedOnPairCache` digest (or its pinned
    /// cache-resident [`RetainedFlatDict`] identity when backed directly by
    /// `ImmutableFileCache`), returning `None` for uncached or origin-free
    /// dictionaries.
    #[must_use]
    fn for_varbinview(cached: &CachedDecodedVarBinView) -> Option<Self> {
        if let Some(digest) = cached.cache_key_digest() {
            return Some(Self {
                dict_id: OwnerRunDictId::VarBinViewDigest(digest),
                layout: OwnerRunLayout::VarBinViewBytes,
                partitions: u16::try_from(OWNER_RUN_PARTITIONS).ok()?,
                sub_buckets: u16::try_from(OWNER_RUN_SUB_BUCKETS).ok()?,
            });
        }
        let flat = cached.retained_flat_dict()?;
        let flat_key = Self::for_flat(flat)?;
        Some(Self {
            dict_id: flat_key.dict_id,
            layout: OwnerRunLayout::VarBinViewBytes,
            partitions: flat_key.partitions,
            sub_buckets: flat_key.sub_buckets,
        })
    }
}

/// Compact 16-byte owner-run entry pairing a canonical 64-bit entry hash with
/// its dictionary code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct OwnerRunEntry {
    /// Canonical 64-bit hash of the dictionary entry bytes.
    pub(crate) val_hash: u64,
    /// Dictionary entry code within the owning dictionary.
    pub(crate) code: u32,
    /// Reserved alignment padding (zeroed).
    _pad: u32,
}

const _: () = assert!(size_of::<OwnerRunEntry>() == 16);

/// Pinned dictionary backing kept alive by a cached [`DictOwnerRuns`] so its
/// key identity remains valid while resident.
enum PinnedDict {
    /// Pinned cache-resident [`RetainedFlatDict`].
    Flat {
        /// Retained dictionary handle keeping the flat address pinned.
        _dict: RetainedFlatDict,
    },
    /// Pinned cache-resident [`CachedDecodedVarBinView`].
    VarBinView {
        /// Retained decoded dictionary handle keeping the backing alive.
        _dict: Arc<CachedDecodedVarBinView>,
    },
}

/// Immutable, bucket-ordered owner run containing every non-null entry of one
/// proven fully referenced dictionary.
pub(crate) struct DictOwnerRuns {
    /// Tenant-qualified immutable dictionary identity, layout, and partition spec.
    key: OwnerRunKey,
    /// Non-null dictionary entries ordered by `(partition, sub_bucket)`.
    entries: Box<[OwnerRunEntry]>,
    /// `OWNER_RUN_BUCKETS + 1` exclusive bucket start offsets into `entries`.
    bucket_starts: Box<[u32]>,
    /// Exact heap bytes charged to [`OracleMetadataResources`] and the cache
    /// byte ceiling.
    charged_bytes: usize,
    /// Pinned dictionary handle preserving key uniqueness while cached.
    _pinned: PinnedDict,
    /// Metadata pool reservation returned when the last `Arc` drops.
    _reservation: Option<MetadataReservation>,
}

impl DictOwnerRuns {
    /// Maps a canonical 64-bit `val_hash` to its owner bucket index
    /// `partition * OWNER_RUN_SUB_BUCKETS + sub_bucket`.
    ///
    /// # Panics
    ///
    /// Never panics because the masked indices are strictly `< 32` and `< 64`.
    #[inline]
    #[must_use]
    pub(crate) fn bucket_of(val_hash: u64) -> usize {
        let partition = usize::try_from(val_hash & (OWNER_RUN_PARTITIONS as u64 - 1))
            .expect("partition index fits in usize");
        let sub =
            usize::try_from((val_hash >> OWNER_RUN_SUB_SHIFT) & (OWNER_RUN_SUB_BUCKETS as u64 - 1))
                .expect("sub-bucket index fits in usize");
        partition * OWNER_RUN_SUB_BUCKETS + sub
    }

    /// Computes the exact heap bytes that a run with `valid_entries` non-null
    /// entries will charge to the cache and resource owner.
    #[inline]
    #[must_use]
    fn estimate_charged_bytes(valid_entries: usize) -> usize {
        valid_entries
            .saturating_mul(size_of::<OwnerRunEntry>())
            .saturating_add((OWNER_RUN_BUCKETS + 1).saturating_mul(size_of::<u32>()))
            .saturating_add(OWNER_RUN_NODE_OVERHEAD_BYTES)
    }

    /// Builds prefix-sum bucket boundaries, mutable scatter cursors, and a
    /// zero-initialized entry buffer for `valid_count` entries.
    fn alloc_scatter_buffers(
        counts: &[u32; OWNER_RUN_BUCKETS],
        valid_count: u32,
    ) -> (Vec<u32>, [u32; OWNER_RUN_BUCKETS], Vec<OwnerRunEntry>) {
        let mut bucket_starts = vec![0u32; OWNER_RUN_BUCKETS + 1];
        for b in 0..OWNER_RUN_BUCKETS {
            bucket_starts[b + 1] = bucket_starts[b] + counts[b];
        }
        let mut cursors = [0u32; OWNER_RUN_BUCKETS];
        cursors.copy_from_slice(&bucket_starts[..OWNER_RUN_BUCKETS]);
        let entries = vec![
            OwnerRunEntry {
                val_hash: 0,
                code: 0,
                _pad: 0,
            };
            valid_count as usize
        ];
        (bucket_starts, cursors, entries)
    }

    /// Writes one `(val_hash, code)` entry into its owner bucket slot and
    /// advances that bucket's cursor.
    #[inline]
    fn scatter_entry(
        entries: &mut [OwnerRunEntry],
        cursors: &mut [u32; OWNER_RUN_BUCKETS],
        val_hash: u64,
        code: u32,
    ) {
        let b = Self::bucket_of(val_hash);
        let pos = cursors[b] as usize;
        entries[pos] = OwnerRunEntry {
            val_hash,
            code,
            _pad: 0,
        };
        cursors[b] += 1;
    }

    /// Finalizes a constructed [`DictOwnerRuns`] from populated scatter buffers
    /// and its pinned dictionary handle.
    fn finish(
        key: OwnerRunKey,
        entries: Vec<OwnerRunEntry>,
        bucket_starts: Vec<u32>,
        pinned: PinnedDict,
        reservation: Option<MetadataReservation>,
    ) -> Self {
        let charged_bytes = Self::estimate_charged_bytes(entries.len());
        Self {
            key,
            entries: entries.into_boxed_slice(),
            bucket_starts: bucket_starts.into_boxed_slice(),
            charged_bytes,
            _pinned: pinned,
            _reservation: reservation,
        }
    }

    /// Pass 1 of [`Self::build_flat`]: tallies non-null entries per owner
    /// bucket, reusing cached dictionary hashes when present.
    fn count_flat_buckets(
        dict: &RetainedFlatDict,
        entry_count: u32,
        hasher: &LocalByteHasher,
    ) -> Option<([u32; OWNER_RUN_BUCKETS], u32)> {
        let flat = dict.flat();
        let has_nulls = dict.has_nulls();
        let mut counts = [0u32; OWNER_RUN_BUCKETS];
        let mut valid_count = 0u32;
        if let Some(hashes) = dict.entry_hashes() {
            if has_nulls {
                for (idx, &h) in hashes.iter().enumerate() {
                    let code = u32::try_from(idx).ok()?;
                    if !dict.is_valid(code) {
                        continue;
                    }
                    counts[Self::bucket_of(h)] += 1;
                    valid_count += 1;
                }
            } else {
                for &h in hashes {
                    counts[Self::bucket_of(h)] += 1;
                }
                valid_count = entry_count;
            }
        } else {
            for code in 0..entry_count {
                if has_nulls && !dict.is_valid(code) {
                    continue;
                }
                let h = hasher.hash_bytes(flat.get_bytes(code)?);
                counts[Self::bucket_of(h)] += 1;
                valid_count += 1;
            }
        }
        Some((counts, valid_count))
    }

    /// Pass 2 of [`Self::build_flat`]: scatters non-null `(val_hash, code)`
    /// entries into bucket-contiguous positions.
    fn scatter_flat_entries(
        dict: &RetainedFlatDict,
        entry_count: u32,
        hasher: &LocalByteHasher,
        entries: &mut [OwnerRunEntry],
        cursors: &mut [u32; OWNER_RUN_BUCKETS],
    ) -> Option<()> {
        let flat = dict.flat();
        let has_nulls = dict.has_nulls();
        if let Some(hashes) = dict.entry_hashes() {
            for (idx, &h) in hashes.iter().enumerate() {
                let code = u32::try_from(idx).ok()?;
                if has_nulls && !dict.is_valid(code) {
                    continue;
                }
                Self::scatter_entry(entries, cursors, h, code);
            }
        } else {
            for code in 0..entry_count {
                if has_nulls && !dict.is_valid(code) {
                    continue;
                }
                let h = hasher.hash_bytes(flat.get_bytes(code)?);
                Self::scatter_entry(entries, cursors, h, code);
            }
        }
        Some(())
    }

    /// Builds a bucket-ordered [`DictOwnerRuns`] for every non-null entry of
    /// `dict` in two passes (count, scatter), reusing cached
    /// [`RetainedFlatDict::entry_hashes`] when available.
    ///
    /// Returns `None` if `dict.flat().len()` exceeds `u32::MAX`.
    #[must_use]
    fn build_flat(
        key: OwnerRunKey,
        dict: &RetainedFlatDict,
        reservation: Option<MetadataReservation>,
    ) -> Option<Self> {
        let entry_count = u32::try_from(dict.flat().len()).ok()?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let (counts, valid_count) = Self::count_flat_buckets(dict, entry_count, &hasher)?;
        let (bucket_starts, mut cursors, mut entries) =
            Self::alloc_scatter_buffers(&counts, valid_count);
        Self::scatter_flat_entries(dict, entry_count, &hasher, &mut entries, &mut cursors)?;
        Some(Self::finish(
            key,
            entries,
            bucket_starts,
            PinnedDict::Flat {
                _dict: dict.clone(),
            },
            reservation,
        ))
    }

    /// Pass 1 of [`Self::build_varbinview`]: tallies non-null entries per owner
    /// bucket, reusing `entry_hashes` when provided.
    fn count_varbinview_buckets(
        cached: &CachedDecodedVarBinView,
        validity: &Mask,
        entry_hashes: Option<&[u64]>,
        entry_count: u32,
        hasher: &LocalByteHasher,
    ) -> ([u32; OWNER_RUN_BUCKETS], u32) {
        let len = cached.len();
        let all_valid = matches!(validity, Mask::AllTrue(_));
        let mut counts = [0u32; OWNER_RUN_BUCKETS];
        let mut valid_count = 0u32;
        if let Some(hashes) = entry_hashes {
            if all_valid {
                for &h in hashes.iter().take(len) {
                    counts[Self::bucket_of(h)] += 1;
                }
                valid_count = entry_count;
            } else {
                for (idx, &h) in hashes.iter().take(len).enumerate() {
                    if !validity.value(idx) {
                        continue;
                    }
                    counts[Self::bucket_of(h)] += 1;
                    valid_count += 1;
                }
            }
        } else {
            for idx in 0..len {
                if !all_valid && !validity.value(idx) {
                    continue;
                }
                let h = hasher.hash_bytes(cached.bytes_at(idx));
                counts[Self::bucket_of(h)] += 1;
                valid_count += 1;
            }
        }
        (counts, valid_count)
    }

    /// Pass 2 of [`Self::build_varbinview`]: scatters non-null `(val_hash, code)`
    /// entries into bucket-contiguous positions.
    fn scatter_varbinview_entries(
        cached: &CachedDecodedVarBinView,
        validity: &Mask,
        entry_hashes: Option<&[u64]>,
        hasher: &LocalByteHasher,
        entries: &mut [OwnerRunEntry],
        cursors: &mut [u32; OWNER_RUN_BUCKETS],
    ) -> Option<()> {
        let len = cached.len();
        let all_valid = matches!(validity, Mask::AllTrue(_));
        if let Some(hashes) = entry_hashes {
            for (idx, &h) in hashes.iter().take(len).enumerate() {
                if !all_valid && !validity.value(idx) {
                    continue;
                }
                let code = u32::try_from(idx).ok()?;
                Self::scatter_entry(entries, cursors, h, code);
            }
        } else {
            for idx in 0..len {
                if !all_valid && !validity.value(idx) {
                    continue;
                }
                let code = u32::try_from(idx).ok()?;
                let h = hasher.hash_bytes(cached.bytes_at(idx));
                Self::scatter_entry(entries, cursors, h, code);
            }
        }
        Some(())
    }

    /// Builds a bucket-ordered [`DictOwnerRuns`] for every non-null entry of
    /// `cached` in two passes (count, scatter) using stack-allocated
    /// `[u32; OWNER_RUN_BUCKETS]` histograms and cursors, reusing `entry_hashes`
    /// when provided.
    ///
    /// Returns `None` if `cached.len()` exceeds `u32::MAX`.
    #[must_use]
    fn build_varbinview(
        key: OwnerRunKey,
        cached: &Arc<CachedDecodedVarBinView>,
        validity: &Mask,
        entry_hashes: Option<&[u64]>,
        reservation: Option<MetadataReservation>,
    ) -> Option<Self> {
        let len = cached.len();
        let entry_count = u32::try_from(len).ok()?;
        let pinned = PinnedDict::VarBinView {
            _dict: Arc::clone(cached),
        };
        if matches!(validity, Mask::AllFalse(_)) || len == 0 {
            return Some(Self::finish(
                key,
                Vec::new(),
                vec![0u32; OWNER_RUN_BUCKETS + 1],
                pinned,
                reservation,
            ));
        }

        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let (counts, valid_count) =
            Self::count_varbinview_buckets(cached, validity, entry_hashes, entry_count, &hasher);
        let (bucket_starts, mut cursors, mut entries) =
            Self::alloc_scatter_buffers(&counts, valid_count);
        Self::scatter_varbinview_entries(
            cached,
            validity,
            entry_hashes,
            &hasher,
            &mut entries,
            &mut cursors,
        )?;
        Some(Self::finish(
            key,
            entries,
            bucket_starts,
            pinned,
            reservation,
        ))
    }

    /// Returns the immutable tenant-qualified [`OwnerRunKey`] identifying this
    /// prepared dictionary run.
    #[inline]
    #[must_use]
    pub(crate) const fn key(&self) -> OwnerRunKey {
        self.key
    }

    /// Constructs a synthetic bucket-ordered [`DictOwnerRuns`] from explicit
    /// `(val_hash, code)` pairs (tests only; used to exercise forced hash
    /// collisions directly through the owner-run dedup path).
    ///
    /// # Panics
    ///
    /// Panics if `pairs.len()` exceeds `u32::MAX`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_forced_hashes_for_test(
        dict: &RetainedFlatDict,
        pairs: &[(u64, u32)],
    ) -> Self {
        let mut counts = [0u32; OWNER_RUN_BUCKETS];
        for &(h, _) in pairs {
            counts[Self::bucket_of(h)] += 1;
        }
        let mut bucket_starts = vec![0u32; OWNER_RUN_BUCKETS + 1];
        for b in 0..OWNER_RUN_BUCKETS {
            bucket_starts[b + 1] = bucket_starts[b] + counts[b];
        }
        let mut cursors = [0u32; OWNER_RUN_BUCKETS];
        cursors.copy_from_slice(&bucket_starts[..OWNER_RUN_BUCKETS]);
        let mut entries = vec![
            OwnerRunEntry {
                val_hash: 0,
                code: 0,
                _pad: 0,
            };
            pairs.len()
        ];
        for &(h, code) in pairs {
            let b = Self::bucket_of(h);
            let pos = cursors[b] as usize;
            entries[pos] = OwnerRunEntry {
                val_hash: h,
                code,
                _pad: 0,
            };
            cursors[b] += 1;
        }
        let key = OwnerRunKey {
            dict_id: OwnerRunDictId::FlatPtr(std::ptr::from_ref(dict.flat()) as usize),
            layout: OwnerRunLayout::FlatBytes,
            partitions: u16::try_from(OWNER_RUN_PARTITIONS).expect("fits in u16"),
            sub_buckets: u16::try_from(OWNER_RUN_SUB_BUCKETS).expect("fits in u16"),
        };
        let charged_bytes = Self::estimate_charged_bytes(entries.len());
        Self {
            key,
            entries: entries.into_boxed_slice(),
            bucket_starts: bucket_starts.into_boxed_slice(),
            charged_bytes,
            _pinned: PinnedDict::Flat {
                _dict: dict.clone(),
            },
            _reservation: None,
        }
    }

    /// Returns the `[start, end)` bounds of bucket `(partition, sub_bucket)`.
    ///
    /// # Panics
    ///
    /// Panics if `partition >= OWNER_RUN_PARTITIONS` or
    /// `sub_bucket >= OWNER_RUN_SUB_BUCKETS`.
    #[inline]
    #[must_use]
    pub(crate) fn bucket_bounds(&self, partition: usize, sub_bucket: usize) -> (usize, usize) {
        debug_assert!(partition < OWNER_RUN_PARTITIONS && sub_bucket < OWNER_RUN_SUB_BUCKETS);
        let b = partition * OWNER_RUN_SUB_BUCKETS + sub_bucket;
        (
            self.bucket_starts[b] as usize,
            self.bucket_starts[b + 1] as usize,
        )
    }

    /// Returns the entry slice for pre-loaded `(lo, hi)` bounds.
    ///
    /// # Panics
    ///
    /// Panics if `lo > hi` or `hi > self.entries.len()`.
    #[inline]
    #[must_use]
    pub(crate) fn slice(&self, lo: usize, hi: usize) -> &[OwnerRunEntry] {
        &self.entries[lo..hi]
    }

    /// Returns all entries in `partition` (its 64 sub-buckets are contiguous).
    ///
    /// # Panics
    ///
    /// Panics if `partition >= OWNER_RUN_PARTITIONS`.
    #[inline]
    #[must_use]
    pub(crate) fn partition(&self, partition: usize) -> &[OwnerRunEntry] {
        assert!(partition < OWNER_RUN_PARTITIONS);
        let first = partition * OWNER_RUN_SUB_BUCKETS;
        let lo = self.bucket_starts[first] as usize;
        let hi = self.bucket_starts[first + OWNER_RUN_SUB_BUCKETS] as usize;
        &self.entries[lo..hi]
    }

    /// Returns the total number of non-null entries in this run.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns the exact bytes charged for this run.
    #[inline]
    #[must_use]
    pub(crate) const fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }
}

/// Single-flight slot sharing one build across concurrent callers of the same
/// [`OwnerRunKey`].
struct OwnerRunSlot {
    /// Completed run or `None` if admission was refused.
    cell: OnceLock<Option<Arc<DictOwnerRuns>>>,
}

/// Mutable LRU state guarded by [`DictOwnerRunCache::state`].
struct OwnerRunState {
    /// Cached slots in least-recently-used order.
    lru: LruCache<OwnerRunKey, Arc<OwnerRunSlot>>,
    /// High-water entry count of `lru` since last [`DictOwnerRunCache::clear`],
    /// tracking residual hashbrown map capacity retained across pops.
    map_peak_entries: usize,
    /// Sum of [`DictOwnerRuns::charged_bytes`] across live admitted runs
    /// (excluding residual `lru_map_table_bytes(map_peak_entries)`).
    entry_bytes: usize,
    /// Incremental [`MetadataReservation`] slices charging the retained
    /// `lru` hashbrown map table against [`OracleMetadataResources`] until
    /// [`DictOwnerRunCache::clear`] replaces `lru` or the cache drops.
    map_res: Vec<MetadataReservation>,
}

impl OwnerRunState {
    /// Returns total bytes currently retained by live entries plus the
    /// residual `lru` hashbrown map table.
    #[inline]
    fn total_used_bytes(&self) -> usize {
        self.entry_bytes
            .saturating_add(lru_map_table_bytes(self.map_peak_entries))
    }

    /// Returns bytes currently reserved on [`OracleMetadataResources`] for the
    /// retained `lru` hashbrown map table.
    #[inline]
    fn map_reserved_bytes(&self) -> usize {
        self.map_res.iter().map(MetadataReservation::bytes).sum()
    }
}

/// RAII guard for an in-flight [`OwnerRunSlot`], publishing `None` to wake
/// waiters and removing the uninitialized slot from the LRU map on early
/// return or unwind.
struct InFlightGuard<'a> {
    /// Owning cache whose state holds `key`.
    cache: &'a DictOwnerRunCache,
    /// Key of the in-flight slot.
    key: OwnerRunKey,
    /// Shared in-flight slot handle.
    slot: Arc<OwnerRunSlot>,
    /// Set to `true` once committed atomically under `cache.state`.
    committed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.slot.cell.set(None);
            if let Ok(mut state) = self.cache.state.lock()
                && state
                    .lru
                    .peek(&self.key)
                    .is_some_and(|live| Arc::ptr_eq(live, &self.slot))
            {
                state.lru.pop(&self.key);
            }
        }
    }
}

/// Bounded, resource-charged, tenant-isolated cache of prepared
/// [`DictOwnerRuns`] for global `COUNT(DISTINCT bytes)`.
pub(crate) struct DictOwnerRunCache {
    /// LRU slot table and byte accounting.
    state: Mutex<OwnerRunState>,
    /// Maximum retained bytes across all cached runs.
    limit_bytes: usize,
    /// Optional shared Oracle metadata resource owner charging every run.
    resources: Option<OracleMetadataResources>,
    /// Total LRU evictions since construction.
    evictions: AtomicU64,
    /// Total runs built since construction.
    builds: AtomicU64,
}

impl DictOwnerRunCache {
    /// Creates an empty [`DictOwnerRunCache`] bounded by `limit_bytes` and
    /// charging every retained run to `resources` when present.
    #[must_use]
    pub(crate) fn new(limit_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        Self {
            state: Mutex::new(OwnerRunState {
                lru: LruCache::unbounded(),
                map_peak_entries: 0,
                entry_bytes: 0,
                map_res: Vec::new(),
            }),
            limit_bytes,
            resources,
            evictions: AtomicU64::new(0),
            builds: AtomicU64::new(0),
        }
    }

    /// Returns the cached [`DictOwnerRuns`] for a cache-resident
    /// [`RetainedFlatDict`], building and charging it once on miss.
    ///
    /// Returns `None` when `dict` is uncached, exceeds `limit_bytes`, or
    /// `resources` refuses admission after exhausting evictions, allowing the
    /// caller to retain the exact per-entry fallback.
    #[must_use]
    pub(crate) fn get_or_build_flat(&self, dict: &RetainedFlatDict) -> Option<Arc<DictOwnerRuns>> {
        if self.limit_bytes == 0 {
            return None;
        }
        let key = OwnerRunKey::for_flat(dict)?;
        let estimated_entries = dict.flat().len();
        self.get_or_build_with(key, estimated_entries, |reservation| {
            DictOwnerRuns::build_flat(key, dict, reservation)
        })
    }

    /// Returns the cached [`DictOwnerRuns`] for a cache-resident
    /// [`CachedDecodedVarBinView`], building and charging it once on miss.
    ///
    /// Returns `None` when `cached` has no tenant-qualified cache key, exceeds
    /// `limit_bytes`, or `resources` refuses admission after exhausting
    /// evictions.
    #[must_use]
    pub(crate) fn get_or_build_varbinview(
        &self,
        cached: &Arc<CachedDecodedVarBinView>,
        validity: &Mask,
        entry_hashes: Option<&[u64]>,
    ) -> Option<Arc<DictOwnerRuns>> {
        if self.limit_bytes == 0 {
            return None;
        }
        let key = OwnerRunKey::for_varbinview(cached)?;
        let estimated_entries = cached.len();
        self.get_or_build_with(key, estimated_entries, |reservation| {
            DictOwnerRuns::build_varbinview(key, cached, validity, entry_hashes, reservation)
        })
    }

    /// Pre-admits `est_bytes` against `self.resources`, evicting completed
    /// entries other than `key` until space is available or returning `Err(())`.
    fn try_reserve_entry_bytes(
        &self,
        key: OwnerRunKey,
        est_bytes: usize,
    ) -> Result<Option<MetadataReservation>, ()> {
        if est_bytes > self.limit_bytes {
            return Err(());
        }
        let Some(resources) = &self.resources else {
            return Ok(None);
        };
        loop {
            match resources.try_reserve_metadata(est_bytes) {
                Ok(res) => return Ok(Some(res)),
                Err(_) => {
                    if !self.evict_one_completed_except(key) {
                        return Err(());
                    }
                }
            }
        }
    }

    /// Acquires an existing live/in-flight slot or pre-admits LRU map growth
    /// and installs a fresh in-flight [`OwnerRunSlot`] for `key`.
    ///
    /// Returns `Ok(slot)` when the caller owns building `key`, or `Err(existing)`
    /// when another thread already installed a slot whose result should be awaited.
    fn acquire_or_install_slot(
        &self,
        key: OwnerRunKey,
    ) -> Option<Result<Arc<OwnerRunSlot>, Arc<OwnerRunSlot>>> {
        loop {
            let mut state = self.state.lock().ok()?;
            if let Some(existing) = state.lru.get(&key) {
                return Some(Err(Arc::clone(existing)));
            }
            let next_peak = state
                .map_peak_entries
                .max(state.lru.len().saturating_add(1));
            let map_delta =
                lru_map_table_bytes(next_peak).saturating_sub(state.map_reserved_bytes());
            if map_delta > 0
                && let Some(resources) = &self.resources
            {
                if let Ok(res) = resources.try_reserve_metadata(map_delta) {
                    state.map_res.push(res);
                } else {
                    let victim_bytes = Self::pop_lru_completed_except(&mut state, key)?;
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                    state.entry_bytes = state.entry_bytes.saturating_sub(victim_bytes);
                    continue;
                }
            }
            let slot = Arc::new(OwnerRunSlot {
                cell: OnceLock::new(),
            });
            state.lru.put(key, Arc::clone(&slot));
            state.map_peak_entries = state.map_peak_entries.max(state.lru.len());
            return Some(Ok(slot));
        }
    }

    /// Single-flight lookup, resource pre-admission (covering payload plus LRU
    /// map/slot overhead before inserting into the cache), build, and atomic
    /// publish + byte-accounting update under the cache lock.
    fn get_or_build_with(
        &self,
        key: OwnerRunKey,
        estimated_entries: usize,
        build_fn: impl FnOnce(Option<MetadataReservation>) -> Option<DictOwnerRuns>,
    ) -> Option<Arc<DictOwnerRuns>> {
        if let Some(existing_slot) = self
            .state
            .lock()
            .ok()
            .and_then(|mut s| s.lru.get(&key).cloned())
        {
            return existing_slot.cell.wait().clone();
        }

        let est_bytes = DictOwnerRuns::estimate_charged_bytes(estimated_entries);
        let reservation = self.try_reserve_entry_bytes(key, est_bytes).ok()?;
        let slot = match self.acquire_or_install_slot(key)? {
            Ok(slot) => slot,
            Err(existing) => {
                drop(reservation);
                return existing.cell.wait().clone();
            }
        };

        let mut guard = InFlightGuard {
            cache: self,
            key,
            slot: Arc::clone(&slot),
            committed: false,
        };

        let runs = build_fn(reservation)?;
        let actual_bytes = runs.charged_bytes();
        if actual_bytes > self.limit_bytes {
            return None;
        }
        let arc = Arc::new(runs);

        let mut state = self.state.lock().ok()?;
        while state.total_used_bytes().saturating_add(actual_bytes) > self.limit_bytes {
            let Some(victim_bytes) = Self::pop_lru_completed_except(&mut state, key) else {
                break;
            };
            self.evictions.fetch_add(1, Ordering::Relaxed);
            state.entry_bytes = state.entry_bytes.saturating_sub(victim_bytes);
        }
        if state.total_used_bytes().saturating_add(actual_bytes) > self.limit_bytes {
            return None;
        }
        let _ = slot.cell.set(Some(Arc::clone(&arc)));
        state.entry_bytes = state.entry_bytes.saturating_add(actual_bytes);
        guard.committed = true;
        self.builds.fetch_add(1, Ordering::Relaxed);
        Some(arc)
    }

    /// Evicts the least-recently-used *completed* run other than `keep`
    /// (skipping in-flight uninitialized slots), returning `true` if a victim
    /// was removed.
    fn evict_one_completed_except(&self, keep: OwnerRunKey) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(victim_bytes) = Self::pop_lru_completed_except(&mut state, keep) else {
            return false;
        };
        self.evictions.fetch_add(1, Ordering::Relaxed);
        state.entry_bytes = state.entry_bytes.saturating_sub(victim_bytes);
        true
    }

    /// Pops the least-recently-used *completed* slot (`cell.get().is_some()`)
    /// other than `keep`, never evicting in-flight slots, and returns its
    /// accounted bytes.
    fn pop_lru_completed_except(state: &mut OwnerRunState, keep: OwnerRunKey) -> Option<usize> {
        let victim_key = state
            .lru
            .iter()
            .rev()
            .find(|(k, slot)| **k != keep && slot.cell.get().is_some())
            .map(|(k, _)| *k)?;
        let slot = state.lru.pop(&victim_key)?;
        Some(
            slot.cell
                .get()
                .and_then(Option::as_ref)
                .map_or(0, |runs| runs.charged_bytes()),
        )
    }

    /// Invalidates the cached run for `dict`, if present, releasing its pinned
    /// dictionary handle and metadata reservation once all active borrowers drop.
    #[cfg(test)]
    pub(crate) fn invalidate_flat(&self, dict: &RetainedFlatDict) {
        let Some(key) = OwnerRunKey::for_flat(dict) else {
            return;
        };
        if let Ok(mut state) = self.state.lock()
            && let Some(slot) = state.lru.pop(&key)
        {
            let freed = slot
                .cell
                .get()
                .and_then(Option::as_ref)
                .map_or(0, |runs| runs.charged_bytes());
            state.entry_bytes = state.entry_bytes.saturating_sub(freed);
        }
    }

    /// Clears all cached runs synchronously and replaces the backing
    /// `LruCache` so its retained hashbrown table is freed immediately,
    /// returning every [`MetadataReservation`] to [`OracleMetadataResources`]
    /// once active borrowers drop.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.lru = LruCache::unbounded();
            state.map_peak_entries = 0;
            state.entry_bytes = 0;
            state.map_res.clear();
        }
    }

    /// Returns bytes currently reserved on [`OracleMetadataResources`] for the
    /// retained `lru` hashbrown map table (tests only).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn map_reserved_bytes(&self) -> usize {
        self.state.lock().map_or(0, |s| s.map_reserved_bytes())
    }

    /// Returns the total number of runs built since construction.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn owner_run_builds(&self) -> u64 {
        self.builds.load(Ordering::Relaxed)
    }

    /// Returns the total number of LRU evictions since construction.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn owner_run_evictions(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }

    /// Returns bytes currently retained against the cache ceiling (live
    /// entries plus residual `lru` map table capacity).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn used_bytes(&self) -> usize {
        self.state.lock().map_or(0, |s| s.total_used_bytes())
    }
}

impl std::fmt::Debug for DictOwnerRunCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DictOwnerRunCache")
            .field("limit_bytes", &self.limit_bytes)
            .field("builds", &self.builds.load(Ordering::Relaxed))
            .field("evictions", &self.evictions.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}
