//! Sharded, ledger-charged LRU cache for unpacked compressed and canonical decoded string dictionaries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use lru::LruCache;
use vortex::array::arrays::{VarBinView, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::mask::Mask;
use vortex_onpair::OnPair;

use super::decoded_view::{
    CachedDecodedVarBinView, CachedVarBinViewHashes, DecodedDictBacking,
    compute_varbinview_entry_hashes, measure_varbinview_retained_bytes,
};
use super::dict_key::{
    BuiltVarBinFlatDict, FlatDictBuildErr, build_flat_dict_from_varbinview,
    extract_decoded_dict_key, extract_onpair_key, extract_stable_segment_dict_key,
};
use crate::oracle::vortex_engine::german_str::CompressedOnPairDict;
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::file_cache::{
    CacheAdmissionError, CacheOutcome, DictSliceCoordEntry, DictSliceCoords, DictSliceSegmentKey,
    FlatDict, FlatDictKey, ImmutableFileCache, NullableFlatDict, ObjectIdentity, RetainedFlatDict,
    UncachedFlatDictReservation, UncachedNullableFlatDictReservation,
    extract_retained_flat_dict_any,
};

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
pub(super) const DECODED_ONPAIR_SHARDS: usize = 32;

/// Explicit representation discriminator stored in [`DecodedOnPairKey`] so
/// compressed [`CompressedOnPairDict`] entries and canonical decoded
/// [`VarBinViewArray`] entries for the same source array never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(super) enum DecodedDictRepr {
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
pub(super) struct DecodedOnPairKey {
    /// 32-byte BLAKE3 digest over the source Vortex array's identity.
    pub(super) digest: [u8; 32],
    /// Explicit representation discriminator (`Compressed = 1`, `Decoded = 2`).
    pub(super) repr: DecodedDictRepr,
}

/// Estimated per-entry `LruCache` node overhead (linked-list pointers + map bucket).
const LRU_NODE_OVERHEAD_BYTES: usize = 64;

/// Cache-owned structural overhead (excluding payload bytes) for one
/// [`DecodedOnPairEntry`].
pub(super) const ENTRY_STRUCTURAL_BYTES: usize =
    size_of::<DecodedOnPairKey>() + size_of::<DecodedOnPairEntry>() + LRU_NODE_OVERHEAD_BYTES;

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
    pub(super) fn shard_index(key: DecodedOnPairKey) -> usize {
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

    /// Handles the fast-path when `source` is already a canonical
    /// [`VarBinViewArray`], serving or admitting by stable segment identity when
    /// available.
    fn decode_varbinview_source(
        &self,
        vbv: &vortex::array::ArrayView<'_, VarBinView>,
        source: &VortexArrayRef,
    ) -> Arc<CachedDecodedVarBinView> {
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
                return hit;
            }
            self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
            metrics::counter!(
                "bifrost_decoded_dict_cache_misses_total",
                "repr" => "decoded"
            )
            .increment(1);
            let (decoded, payload_bytes) = measure_varbinview_retained_bytes(vbv.into_owned());
            return self.insert_or_get_decoded(key, decoded, payload_bytes);
        }
        Arc::new(CachedDecodedVarBinView::new_uncached(vbv.into_owned()))
    }

    /// Admits a nullable [`NullableFlatDict`] into `file_cache` under `flat_key`
    /// and wraps the resulting cached or uncached handle.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` fires while waiting on
    /// an in-flight leader.
    fn admit_nullable_flat_dict(
        &self,
        file_cache: &ImmutableFileCache,
        flat_key: FlatDictKey,
        nullable: NullableFlatDict,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> DataFusionResult<Arc<CachedDecodedVarBinView>> {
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
                CacheAdmissionError::Cancelled => {
                    DataFusionError::Execution("dictionary preparation cancelled".to_owned())
                }
                CacheAdmissionError::Build(never) => match never {},
            })?;
        match null_outcome {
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
        }
    }

    /// Resolves or builds a single-owner [`FlatDict`] (or [`NullableFlatDict`])
    /// inside `file_cache` for a warehouse dictionary identified by `identity`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding fails or `cancel` fires.
    fn get_or_decode_via_flat_dict(
        &self,
        file_cache: &ImmutableFileCache,
        identity: super::provenance::SegmentIdentity,
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
        col_id: Option<u32>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> DataFusionResult<Arc<CachedDecodedVarBinView>> {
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
                    .map_err(|e| FlatDictBuildErr::Error(DataFusionError::External(Box::new(e))))?;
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
                return self.admit_nullable_flat_dict(file_cache, flat_key, nullable, cancel);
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
                Ok(Arc::new(CachedDecodedVarBinView::from_charged_flat_dict(
                    entry,
                )))
            }
            CacheOutcome::Uncached(flat) => {
                self.decoded_misses.fetch_add(1, AtomicOrdering::Relaxed);
                Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                    RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                        flat,
                        reservation: None,
                    })),
                )))
            }
        }
    }

    /// Legacy fallback decoding `source` to [`VarBinViewArray`] and admitting
    /// into this cache's sharded LRU when a decoded key is available.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex execution fails.
    fn decode_varbinview_legacy(
        &self,
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Arc<CachedDecodedVarBinView>> {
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
            return Ok(self.decode_varbinview_source(&vbv, source));
        }
        let stable_identity = if self.shard_limit > 0 {
            extract_stable_segment_dict_key(source, DecodedDictRepr::Decoded)
                .map(|(_, identity)| identity)
        } else {
            None
        };
        if let (Some(file_cache), Some(identity)) = (&self.immutable_file_cache, stable_identity) {
            return self
                .get_or_decode_via_flat_dict(file_cache, identity, source, ctx, col_id, cancel);
        }
        self.decode_varbinview_legacy(source, ctx)
    }

    /// Reserves `hash_bytes` on [`OracleMetadataResources`] when attached,
    /// evicting peer entries in shard `idx` on pool pressure.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` when metadata reservation is refused even after
    /// exhausting peer evictions in shard `idx`.
    fn reserve_entry_hashes_metadata(
        &self,
        idx: usize,
        key: DecodedOnPairKey,
        hash_bytes: usize,
    ) -> Result<Option<MetadataReservation>, ()> {
        let Some(resources) = &self.resources else {
            return Ok(None);
        };
        loop {
            match resources.try_reserve_metadata(hash_bytes) {
                Ok(res) => return Ok(Some(res)),
                Err(_) => {
                    if !self.evict_one_in_shard_except(idx, key) {
                        return Err(());
                    }
                }
            }
        }
    }

    /// Commits computed `VarBinView` entry hashes under shard `idx`'s lock,
    /// enforcing `shard_limit` via LRU eviction and updating charged byte
    /// totals.
    fn commit_varbinview_entry_hashes<'a>(
        &self,
        idx: usize,
        key: DecodedOnPairKey,
        cached: &'a CachedDecodedVarBinView,
        entry_hashes: CachedVarBinViewHashes,
        computed: usize,
        hash_bytes: usize,
    ) -> (Option<&'a [u64]>, usize) {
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
        while guard.lru.len() > 1 && guard.bytes.saturating_add(hash_bytes) > self.shard_limit {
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
        if guard.bytes.saturating_add(hash_bytes) > self.shard_limit {
            return (None, 0);
        }
        if cached.vbv_entry_hashes.set(entry_hashes).is_ok() {
            if let Some(entry_mut) = guard.lru.get_mut(&key) {
                entry_mut.charged_bytes = entry_mut.charged_bytes.saturating_add(hash_bytes);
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
                let Ok(reservation) = self.reserve_entry_hashes_metadata(idx, key, hash_bytes)
                else {
                    return (None, 0);
                };
                let Some((hashes, computed)) = compute_varbinview_entry_hashes(arr, validity)
                else {
                    return (None, 0);
                };
                self.commit_varbinview_entry_hashes(
                    idx,
                    key,
                    cached,
                    CachedVarBinViewHashes {
                        hashes,
                        _reservation: reservation,
                    },
                    computed,
                    hash_bytes,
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
