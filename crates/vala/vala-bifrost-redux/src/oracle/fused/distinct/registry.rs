use super::{
    Arc, ArenaStr, ByteArena, CachedDecodedVarBinView, DataFusionError, DataFusionResult, DataType,
    FlatDict, IngestBudget, IngestReservationPool, LocalByteHasher, MemoryPool, NULL_KEY_HASH,
    RetainedFlatDict, TrackedReservation, vec_growth_bytes_for,
};
#[cfg(test)]
use super::{SCALAR_COPIES, mix_u64};

/// Reusable left/right front-coded resolution scratch pair owned once per
/// worker, owner-fold traversal, or Top-K ranking traversal.
#[derive(Default)]
pub(crate) struct DictComparisonScratch {
    /// Left-hand front-coded entry resolution scratch.
    pub(super) left: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Right-hand front-coded entry resolution scratch.
    pub(super) right: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
}

impl DictComparisonScratch {
    /// Creates an empty comparison scratch without upfront allocation.
    #[inline]
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            left: None,
            right: None,
        }
    }
}

/// Compact native distinct value trait eliminating enum tag padding in ingest
/// and merge buffers.
pub trait DistinctValue: Copy + Send + Sync + 'static {
    /// Zero/placeholder value used to initialize stack SWWC staging slots
    /// using safe Rust.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    #[cfg(test)]
    fn hash_val(self, arena: &ByteArena, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same distinct value.
    fn eq_val(self, other: Self, arena: &ByteArena) -> bool;

    /// Returns the extra heap bytes that [`Self::to_scalar`] will allocate
    /// so callers can pre-admit the payload BEFORE materializing owned bytes.
    #[inline]
    fn scalar_extra_heap_bytes(self, _arena: &ByteArena) -> usize {
        0
    }

    /// Materializes `self` into an owned [`DistinctScalar`] for `Partial`
    /// state emission and cross-partition handoff.
    fn to_scalar(self, arena: &ByteArena) -> DistinctScalar;
}

impl DistinctValue for i32 {
    const ZERO: Self = 0;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(u64::from(self.cast_unsigned()))
    }

    #[inline]
    fn eq_val(self, other: Self, _arena: &ByteArena) -> bool {
        self == other
    }

    #[inline]
    fn to_scalar(self, _arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::I32(self)
    }
}

impl DistinctValue for i64 {
    const ZERO: Self = 0;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self.cast_unsigned())
    }

    #[inline]
    fn eq_val(self, other: Self, _arena: &ByteArena) -> bool {
        self == other
    }

    #[inline]
    fn to_scalar(self, _arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::I64(self)
    }
}

impl DistinctValue for u64 {
    const ZERO: Self = 0;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self)
    }

    #[inline]
    fn eq_val(self, other: Self, _arena: &ByteArena) -> bool {
        self == other
    }

    #[inline]
    fn to_scalar(self, _arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::U64(self)
    }
}

impl DistinctValue for ArenaStr {
    const ZERO: Self = Self::ZERO;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        self.hash
    }

    #[inline]
    fn eq_val(self, other: Self, arena: &ByteArena) -> bool {
        arena.eq_str(self, other)
    }

    #[inline]
    fn scalar_extra_heap_bytes(self, _arena: &ByteArena) -> usize {
        self.len as usize
    }

    #[inline]
    fn to_scalar(self, arena: &ByteArena) -> DistinctScalar {
        #[cfg(test)]
        SCALAR_COPIES.with(|n| n.set(n.get() + 1));
        DistinctScalar::Bytes(arena.as_bytes(self).to_vec())
    }
}

/// Owned distinct value used for `Partial -> Final` state handoff and Arrow
/// `ListArray` partial emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistinctScalar {
    /// 32-bit signed integer value.
    I32(i32),
    /// 64-bit signed integer value.
    I64(i64),
    /// 64-bit unsigned integer value.
    U64(u64),
    /// UTF-8 or binary byte sequence.
    Bytes(Vec<u8>),
}

impl DistinctScalar {
    /// Estimates extra heap bytes owned by this scalar beyond `size_of::<Self>()`.
    #[inline]
    #[must_use]
    pub(crate) fn extra_heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(v) => v.capacity(),
            Self::I32(_) | Self::I64(_) | Self::U64(_) => 0,
        }
    }
}

/// Physical value representation for a `COUNT(DISTINCT col)` input column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctValKind {
    /// 32-bit signed integer (`Int8`, `Int16`, `Int32`, `UInt8`, `UInt16`, `Date32`).
    I32,
    /// 64-bit signed integer (`Int64`, `UInt32`, `Date64`, `Timestamp`).
    I64,
    /// 64-bit unsigned integer (`UInt64`).
    U64,
    /// UTF-8 or binary byte value stored in [`ByteArena`].
    Bytes,
}

impl DistinctValKind {
    /// Maps an Arrow [`DataType`] (including `Dictionary(_, value_type)`) to a
    /// [`DistinctValKind`], or `None` if unsupported.
    #[must_use]
    pub(crate) fn from_data_type(dt: &DataType) -> Option<Self> {
        let logical = match dt {
            DataType::Dictionary(_, val_type) => val_type.as_ref(),
            other => other,
        };
        match logical {
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Some(Self::Bytes),
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::Date32 => Some(Self::I32),
            DataType::Int64 | DataType::UInt32 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Some(Self::I64)
            }
            DataType::UInt64 => Some(Self::U64),
            _ => None,
        }
    }
}

/// Bit width for per-worker local dictionary indices packed inside
/// [`DictCodeRef::dict_id`]. Allows up to `1,048,576` dictionaries per worker
/// and `4,094` workers while reserving `u32::MAX` as the SQL `NULL` sentinel.
const DICT_LOCAL_BITS: u32 = 20;

/// Bit mask extracting the per-worker local dictionary index from
/// [`DictCodeRef::dict_id`].
const DICT_LOCAL_MASK: u32 = (1u32 << DICT_LOCAL_BITS) - 1;

/// Maximum worker identifier representable inside [`DictCodeRef::dict_id`]
/// (`(1 << (32 - DICT_LOCAL_BITS)) - 2`, leaving `u32::MAX` for `NULL`).
const MAX_DICT_WORKER_ID: u32 = (1u32 << (32 - DICT_LOCAL_BITS)) - 2;

/// Compact 8-byte reference to an immutable dictionary-encoded string/binary
/// value inside a query-scoped [`DictRegistry`], eliminating per-value
/// [`ByteArena`] copies and shrinking scatter/dedup pair traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DictCodeRef {
    /// Packed `(worker_id << DICT_LOCAL_BITS) | local_idx`, or `u32::MAX` for SQL `NULL`.
    pub(crate) dict_id: u32,
    /// Dictionary entry index within the registered dictionary, or `u32::MAX` for SQL `NULL`.
    pub(crate) code: u32,
}

const _: () = assert!(size_of::<DictCodeRef>() == 8);

impl DictCodeRef {
    /// Sentinel representing SQL `NULL` (never collides with any registered dictionary).
    pub(crate) const NULL: Self = Self {
        dict_id: u32::MAX,
        code: u32::MAX,
    };

    /// Constructs a non-null [`DictCodeRef`] for `(dict_id, code)`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(dict_id: u32, code: u32) -> Self {
        Self { dict_id, code }
    }

    /// Returns `true` when this reference represents SQL `NULL`.
    #[inline]
    #[must_use]
    pub(crate) const fn is_null(self) -> bool {
        self.dict_id == u32::MAX
    }
}

/// One typed component of a two-column composite group key stored in a
/// worker-local [`RetainedDict::Composite`] table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompositePart {
    /// SQL `NULL` in this grouping column.
    Null,
    /// Signed 64-bit integer key (`Int32`, `Int64`, etc.).
    Signed(i64),
    /// Unsigned 64-bit integer key (`UInt64`, etc.).
    Unsigned(u64),
    /// Dictionary- or owned-bytes-backed byte reference (never recursive composite).
    Bytes(DictCodeRef),
}

/// Ordered two-component composite group identity paired with its canonical
/// 64-bit group hash.
#[derive(Clone, Copy, Debug)]
pub(super) struct CompositeIdentity {
    /// Ordered grouping column components.
    pub(super) parts: [CompositePart; 2],
    /// Canonical 64-bit composite group hash (`combine_pair_hash(h0, h1)`).
    pub(super) hash: u64,
}

/// Combines two component hashes into one canonical 64-bit composite group hash.
#[inline]
#[must_use]
pub(super) fn composite_group_hash(left: u64, right: u64) -> u64 {
    super::combine_pair_hash(left, right)
}

/// Immutable dictionary handle retained in a query-scoped [`DictRegistry`]
/// until merge and output batch emission complete.
pub(super) enum RetainedDict {
    /// Borrower-pinned or uncached [`RetainedFlatDict`].
    Flat(RetainedFlatDict),
    /// Shared cached or uncached [`CachedDecodedVarBinView`].
    VarBinView(Arc<CachedDecodedVarBinView>),
    /// Retained front-coded fingerprint dictionary resolved lazily on demand
    /// through a caller-owned [`FrontCodedResolveScratch`].
    FrontCoded(Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>),
    /// Governed worker-local owned byte backing for non-dictionary fallback
    /// string/binary composite components.
    OwnedBytes {
        /// Byte offsets into `payload` (`len == num_entries + 1` once populated).
        offsets: Vec<usize>,
        /// Contiguous owned byte payload for retained fallback groups.
        payload: Vec<u8>,
    },
    /// Worker-local composite group identity table indexed by `DictCodeRef::code`.
    Composite(Vec<CompositeIdentity>),
}

impl RetainedDict {
    /// Resolves the raw bytes for `code` without allocating or copying.
    ///
    /// # Panics
    ///
    /// Panics if `code` is out of bounds, or if called on a composite or
    /// front-coded dictionary entry (use [`DictRegistry::try_with_bytes`] for
    /// front-coded entries).
    #[inline]
    fn get_bytes(&self, code: u32) -> &[u8] {
        match self {
            Self::Flat(f) => f
                .flat()
                .get_bytes(code)
                .expect("registered FlatDict code validated at ingest"),
            Self::VarBinView(v) => v.bytes_at(code as usize),
            Self::OwnedBytes { offsets, payload } => {
                let idx = code as usize;
                let start = offsets[idx];
                let end = offsets[idx + 1];
                &payload[start..end]
            }
            Self::FrontCoded(_) => {
                panic!("get_bytes called on FrontCoded dict; use try_with_bytes")
            }
            Self::Composite(_) => panic!("get_bytes called on Composite identity table"),
        }
    }

    /// Invokes `f` with the exact byte slice for `code`, resolving front-coded
    /// entries lazily through caller-owned `scratch` without full-dictionary
    /// expansion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    fn try_with_bytes<R>(
        &self,
        code: u32,
        scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> DataFusionResult<R> {
        match self {
            Self::FrontCoded(entry) => {
                let s = scratch.get_or_insert_with(|| entry.resolution_scratch());
                entry.with_resolved_entry_bytes(code, s, |opt| {
                    f(opt.expect("registered FrontCoded code validated at ingest"))
                })
            }
            other => Ok(f(other.get_bytes(code))),
        }
    }

    /// Fallibly returns the canonical 64-bit hash for `code`, reusing
    /// precomputed [`RetainedFlatDict::entry_hashes`] in `O(1)` when available
    /// and resolving front-coded entries lazily through caller-owned `scratch`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    fn try_hash_code(
        &self,
        code: u32,
        hasher: &LocalByteHasher,
        scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<u64> {
        match self {
            Self::Flat(f) => {
                if let Some(h) = f
                    .entry_hashes()
                    .and_then(|hs| hs.get(code as usize).copied())
                {
                    return Ok(h);
                }
                Ok(hasher.hash_bytes(
                    f.flat()
                        .get_bytes(code)
                        .expect("registered FlatDict code validated at ingest"),
                ))
            }
            Self::VarBinView(v) => Ok(hasher.hash_bytes(v.bytes_at(code as usize))),
            Self::OwnedBytes { .. } => Ok(hasher.hash_bytes(self.get_bytes(code))),
            Self::FrontCoded(entry) => {
                let s = scratch.get_or_insert_with(|| entry.resolution_scratch());
                entry.with_resolved_entry_bytes(code, s, |opt| {
                    opt.map_or(NULL_KEY_HASH, |b| hasher.hash_bytes(b))
                })
            }
            Self::Composite(entries) => Ok(entries[code as usize].hash),
        }
    }

    /// Returns heap bytes of this dictionary that are NOT already charged
    /// against an external metadata cache and must therefore be governed by the
    /// query memory pool while retained.
    #[inline]
    fn uncharged_bytes(&self) -> usize {
        match self {
            Self::Flat(f) => {
                if f.is_charged() {
                    0
                } else {
                    f.flat().retained_bytes()
                }
            }
            Self::VarBinView(v) => {
                if v.is_cache_charged() {
                    0
                } else {
                    v.retained_bytes()
                }
            }
            Self::FrontCoded(_) | Self::OwnedBytes { .. } | Self::Composite(_) => 0,
        }
    }

    /// Returns dynamic capacity bytes owned directly by this entry.
    #[inline]
    fn owned_capacity_bytes(&self) -> usize {
        match self {
            Self::Composite(entries) => entries
                .capacity()
                .saturating_mul(size_of::<CompositeIdentity>()),
            Self::OwnedBytes { offsets, payload } => offsets
                .capacity()
                .saturating_mul(size_of::<usize>())
                .saturating_add(payload.capacity()),
            Self::Flat(_) | Self::VarBinView(_) | Self::FrontCoded(_) => 0,
        }
    }

    /// Returns `true` when this handle points to the exact same [`FlatDict`].
    #[inline]
    pub(super) fn ptr_eq_flat(&self, flat: &FlatDict) -> bool {
        match self {
            Self::Flat(f) => std::ptr::eq(f.flat(), flat),
            _ => false,
        }
    }

    /// Returns `true` when this handle points to the exact same
    /// [`CachedDecodedVarBinView`].
    #[inline]
    pub(super) fn ptr_eq_cached(&self, cached: &Arc<CachedDecodedVarBinView>) -> bool {
        match self {
            Self::VarBinView(v) => Arc::ptr_eq(v, cached),
            _ => false,
        }
    }

    /// Returns `true` when this handle points to the exact same
    /// [`CachedFrontCodedFingerprintsEntry`].
    #[inline]
    pub(super) fn ptr_eq_front_coded(
        &self,
        entry: &Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
    ) -> bool {
        match self {
            Self::FrontCoded(e) => Arc::ptr_eq(e, entry),
            _ => false,
        }
    }
}

/// Query-scoped registry retaining immutable [`RetainedFlatDict`] and
/// [`CachedDecodedVarBinView`] handles across workers so scattered
/// [`DictCodeRef`] entries can be deduplicated and emitted without copying
/// string bytes into [`ByteArena`].
pub(crate) struct DictRegistry {
    /// Starting worker id owned by `shards[0]` (`worker_id` during ingest,
    /// `0` after [`Self::combine`]).
    base_worker: u32,
    /// Per-worker dictionary handle tables (`len == 1` during ingest,
    /// `len == W` after `O(W)` [`Self::combine`]).
    shards: Vec<Vec<RetainedDict>>,
    /// Sum of [`RetainedDict::uncharged_bytes`] across all retained handles.
    uncharged_bytes: usize,
}

impl DictRegistry {
    /// Creates an empty single-worker [`DictRegistry`] tagged with `worker_id`
    /// with zero upfront heap allocation.
    #[must_use]
    pub(crate) fn for_worker(worker_id: u32) -> Self {
        Self {
            base_worker: worker_id,
            shards: Vec::new(),
            uncharged_bytes: 0,
        }
    }

    /// Combines multiple worker-local [`DictRegistry`] instances into one
    /// read-only multi-worker registry in `O(W)` time with zero copying or
    /// `dict_id` rewriting, pre-admitting the combined outer spine against
    /// `memory_pool` before allocation while old worker spines remain live.
    ///
    /// Skips outer-spine allocation completely when all worker registries are
    /// empty.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// combined outer spine exceeds `memory_pool`.
    ///
    /// # Panics
    ///
    /// Panics if a worker `base_worker` cannot fit in `usize`.
    pub(crate) fn try_combine(
        registries: Vec<Self>,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_pool: &IngestReservationPool,
    ) -> DataFusionResult<Self> {
        if registries.iter().all(|r| r.shards.is_empty()) {
            return Ok(Self::for_worker(0));
        }
        let max_worker = registries
            .iter()
            .filter(|r| !r.shards.is_empty())
            .map(|r| usize::try_from(r.base_worker).expect("worker id fits in usize"))
            .max()
            .unwrap_or(0);
        let new_outer_len = max_worker.saturating_add(1);
        let new_outer_bytes = new_outer_len.saturating_mul(size_of::<Vec<RetainedDict>>());
        let mut spine_res =
            TrackedReservation::new("FusedDistinct::dict_registry_combine", memory_pool);
        spine_res.try_grow_to(new_outer_bytes)?;

        let mut shards: Vec<Vec<RetainedDict>> = Vec::with_capacity(new_outer_len);
        shards.resize_with(new_outer_len, Vec::new);
        let mut uncharged_bytes = 0usize;
        let mut old_outer_bytes = 0usize;
        for mut reg in registries {
            old_outer_bytes = old_outer_bytes.saturating_add(
                reg.shards
                    .capacity()
                    .saturating_mul(size_of::<Vec<RetainedDict>>()),
            );
            uncharged_bytes = uncharged_bytes.saturating_add(reg.uncharged_bytes);
            if let Some(shard) = reg.shards.pop() {
                let idx = usize::try_from(reg.base_worker).expect("worker id fits in usize");
                shards[idx] = shard;
            }
            drop(reg.shards);
        }
        let actual_outer_bytes = shards
            .capacity()
            .saturating_mul(size_of::<Vec<RetainedDict>>());
        spine_res.sync_exact(actual_outer_bytes)?;
        ingest_pool.push_reservation(spine_res)?;
        ingest_pool.release(old_outer_bytes);
        Ok(Self {
            base_worker: 0,
            shards,
            uncharged_bytes,
        })
    }

    /// Registers `dict` in this worker's shard, reusing the last handle in
    /// `O(1)` if it points to the exact same [`FlatDict`], and pre-admitting
    /// any vector growth plus uncharged dictionary bytes via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `budget` refuses
    /// admission, or [`DataFusionError::Internal`] if worker/local dictionary
    /// capacity overflows [`DictCodeRef`] bit packing.
    pub(super) fn register_flat(
        &mut self,
        dict: &RetainedFlatDict,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        if let Some(shard) = self.shards.first()
            && let Some(last) = shard.last()
            && last.ptr_eq_flat(dict.flat())
        {
            let local_idx = u32::try_from(shard.len() - 1).map_err(|_| {
                DataFusionError::Internal("dictionary registry index overflow".to_owned())
            })?;
            return Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx);
        }
        if self.base_worker > MAX_DICT_WORKER_ID {
            return Err(DataFusionError::Internal(format!(
                "worker_id {} exceeds DictRegistry limit {MAX_DICT_WORKER_ID}",
                self.base_worker
            )));
        }
        let local_len = self.shards.first().map_or(0, Vec::len);
        let local_idx = u32::try_from(local_len).map_err(|_| {
            DataFusionError::Internal("dictionary registry index overflow".to_owned())
        })?;
        if local_idx > DICT_LOCAL_MASK {
            return Err(DataFusionError::Internal(format!(
                "worker registered more than {} dictionaries",
                DICT_LOCAL_MASK + 1
            )));
        }
        let handle = RetainedDict::Flat(dict.clone());
        let uncharged = handle.uncharged_bytes();
        let outer_growth = if self.shards.is_empty() {
            size_of::<Vec<RetainedDict>>()
        } else {
            0
        };
        let inner_growth = self
            .shards
            .first()
            .map_or(4 * size_of::<RetainedDict>(), |s| {
                vec_growth_bytes_for(s, 1)
            });
        budget.pre_admit(
            outer_growth
                .saturating_add(inner_growth)
                .saturating_add(uncharged),
        )?;
        if self.shards.is_empty() {
            self.shards.reserve_exact(1);
            self.shards.push(Vec::with_capacity(4));
        }
        self.shards[0].push(handle);
        self.uncharged_bytes = self.uncharged_bytes.saturating_add(uncharged);
        Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx)
    }

    /// Registers `cached` in this worker's shard, reusing the last handle in
    /// `O(1)` if it points to the exact same [`CachedDecodedVarBinView`], and
    /// pre-admitting any vector growth plus uncharged bytes via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `budget` refuses
    /// admission, or [`DataFusionError::Internal`] if worker/local dictionary
    /// capacity overflows [`DictCodeRef`] bit packing.
    pub(super) fn register_cached_vbv(
        &mut self,
        cached: &Arc<CachedDecodedVarBinView>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        if let Some(shard) = self.shards.first()
            && let Some(last) = shard.last()
            && last.ptr_eq_cached(cached)
        {
            let local_idx = u32::try_from(shard.len() - 1).map_err(|_| {
                DataFusionError::Internal("dictionary registry index overflow".to_owned())
            })?;
            return Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx);
        }
        if self.base_worker > MAX_DICT_WORKER_ID {
            return Err(DataFusionError::Internal(format!(
                "worker_id {} exceeds DictRegistry limit {MAX_DICT_WORKER_ID}",
                self.base_worker
            )));
        }
        let local_len = self.shards.first().map_or(0, Vec::len);
        let local_idx = u32::try_from(local_len).map_err(|_| {
            DataFusionError::Internal("dictionary registry index overflow".to_owned())
        })?;
        if local_idx > DICT_LOCAL_MASK {
            return Err(DataFusionError::Internal(format!(
                "worker registered more than {} dictionaries",
                DICT_LOCAL_MASK + 1
            )));
        }
        let handle = RetainedDict::VarBinView(Arc::clone(cached));
        let uncharged = handle.uncharged_bytes();
        let outer_growth = if self.shards.is_empty() {
            size_of::<Vec<RetainedDict>>()
        } else {
            0
        };
        let inner_growth = self
            .shards
            .first()
            .map_or(4 * size_of::<RetainedDict>(), |s| {
                vec_growth_bytes_for(s, 1)
            });
        budget.pre_admit(
            outer_growth
                .saturating_add(inner_growth)
                .saturating_add(uncharged),
        )?;
        if self.shards.is_empty() {
            self.shards.reserve_exact(1);
            self.shards.push(Vec::with_capacity(4));
        }
        self.shards[0].push(handle);
        self.uncharged_bytes = self.uncharged_bytes.saturating_add(uncharged);
        Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx)
    }

    /// Appends one `handle` into this worker's shard with pre-admitted growth
    /// and returns its packed `dict_id`.
    fn push_retained_dict(
        &mut self,
        handle: RetainedDict,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        if self.base_worker > MAX_DICT_WORKER_ID {
            return Err(DataFusionError::Internal(format!(
                "worker_id {} exceeds DictRegistry limit {MAX_DICT_WORKER_ID}",
                self.base_worker
            )));
        }
        let local_len = self.shards.first().map_or(0, Vec::len);
        let local_idx = u32::try_from(local_len).map_err(|_| {
            DataFusionError::Internal("dictionary registry index overflow".to_owned())
        })?;
        if local_idx > DICT_LOCAL_MASK {
            return Err(DataFusionError::Internal(format!(
                "worker registered more than {} dictionaries",
                DICT_LOCAL_MASK + 1
            )));
        }
        let uncharged = handle.uncharged_bytes();
        let outer_growth = if self.shards.is_empty() {
            size_of::<Vec<RetainedDict>>()
        } else {
            0
        };
        let inner_growth = self
            .shards
            .first()
            .map_or(4 * size_of::<RetainedDict>(), |s| {
                vec_growth_bytes_for(s, 1)
            });
        budget.pre_admit(
            outer_growth
                .saturating_add(inner_growth)
                .saturating_add(uncharged),
        )?;
        if self.shards.is_empty() {
            self.shards.reserve_exact(1);
            self.shards.push(Vec::with_capacity(4));
        }
        self.shards[0].push(handle);
        self.uncharged_bytes = self.uncharged_bytes.saturating_add(uncharged);
        Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx)
    }

    /// Registers a lazily-created worker-local composite identity table and
    /// returns its packed `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    pub(super) fn register_composite(
        &mut self,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        self.push_retained_dict(RetainedDict::Composite(Vec::new()), budget)
    }

    /// Registers a lazily-created worker-local owned byte backing for
    /// non-dictionary fallback composite string components.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    pub(super) fn register_owned_bytes_dict(
        &mut self,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        self.push_retained_dict(
            RetainedDict::OwnedBytes {
                offsets: Vec::new(),
                payload: Vec::new(),
            },
            budget,
        )
    }

    /// Registers a front-coded fingerprint dictionary in this worker's shard,
    /// reusing the last handle when identical.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    pub(super) fn register_front_coded(
        &mut self,
        entry: &Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        if let Some(shard) = self.shards.first()
            && let Some(last) = shard.last()
            && last.ptr_eq_front_coded(entry)
        {
            let local_idx = u32::try_from(shard.len() - 1).map_err(|_| {
                DataFusionError::Internal("dictionary registry index overflow".to_owned())
            })?;
            return Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx);
        }
        self.push_retained_dict(RetainedDict::FrontCoded(Arc::clone(entry)), budget)
    }

    /// Returns the retained [`CompositeIdentity`] referenced by `key`.
    ///
    /// # Panics
    ///
    /// Panics if `key` is `NULL`, out of bounds, or does not reference a
    /// [`RetainedDict::Composite`] entry.
    #[inline]
    #[must_use]
    pub(super) fn composite(&self, key: DictCodeRef) -> &CompositeIdentity {
        debug_assert!(!key.is_null(), "composite called on DictCodeRef::NULL");
        let worker = key.dict_id >> DICT_LOCAL_BITS;
        let local = (key.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        match &self.shards[shard_idx][local] {
            RetainedDict::Composite(entries) => &entries[key.code as usize],
            _ => panic!("composite called on non-composite DictCodeRef"),
        }
    }

    /// Returns `true` when `key` references a [`RetainedDict::Composite`] entry.
    #[inline]
    #[must_use]
    pub(super) fn is_composite(&self, key: DictCodeRef) -> bool {
        if key.is_null() {
            return false;
        }
        let worker = key.dict_id >> DICT_LOCAL_BITS;
        let local = (key.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        matches!(self.shards[shard_idx][local], RetainedDict::Composite(_))
    }

    /// Estimates additional bytes required to push one [`CompositeIdentity`]
    /// into `dict_id` without mutating it.
    #[inline]
    #[must_use]
    pub(super) fn composite_growth_bytes_for_one(&self, dict_id: u32) -> usize {
        let local = (dict_id & DICT_LOCAL_MASK) as usize;
        match &self.shards[0][local] {
            RetainedDict::Composite(entries) => vec_growth_bytes_for(entries, 1),
            _ => 0,
        }
    }

    /// Appends `identity` to the worker-local composite table `dict_id` and
    /// returns its compact [`DictCodeRef`].
    ///
    /// The caller owns combined pre-admission of `identity` vector growth
    /// before invoking this method.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on code overflow or invalid
    /// `dict_id`.
    pub(super) fn try_push_composite(
        &mut self,
        dict_id: u32,
        identity: CompositeIdentity,
    ) -> DataFusionResult<DictCodeRef> {
        let local = (dict_id & DICT_LOCAL_MASK) as usize;
        let RetainedDict::Composite(entries) = &mut self.shards[0][local] else {
            return Err(DataFusionError::Internal(
                "expected composite dictionary".to_owned(),
            ));
        };
        let code = u32::try_from(entries.len()).map_err(|_| {
            DataFusionError::Internal("composite group identity count exceeds u32".to_owned())
        })?;
        entries.push(identity);
        Ok(DictCodeRef::new(dict_id, code))
    }

    /// Copies fallback `bytes` into the worker-local owned byte backing
    /// `dict_id`, pre-admitting offset and payload growth through `budget`,
    /// and returns its compact [`DictCodeRef`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on code overflow or invalid `dict_id`.
    pub(super) fn try_register_owned_bytes(
        &mut self,
        dict_id: u32,
        bytes: &[u8],
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<DictCodeRef> {
        let local = (dict_id & DICT_LOCAL_MASK) as usize;
        let RetainedDict::OwnedBytes { offsets, payload } = &mut self.shards[0][local] else {
            return Err(DataFusionError::Internal(
                "try_register_owned_bytes called on non-OwnedBytes dict_id".to_owned(),
            ));
        };
        let extra_offsets = if offsets.is_empty() { 2 } else { 1 };
        let code_usize = if offsets.is_empty() {
            0
        } else {
            offsets.len() - 1
        };
        let code = u32::try_from(code_usize).map_err(|_| {
            DataFusionError::Internal("owned fallback string count exceeds u32".to_owned())
        })?;
        let off_growth = vec_growth_bytes_for(offsets, extra_offsets);
        let pay_growth = vec_growth_bytes_for(payload, bytes.len());
        let total = off_growth.saturating_add(pay_growth);
        if total > 0 {
            budget.pre_admit(total)?;
        }
        if offsets.is_empty() {
            offsets.push(0);
        }
        payload.extend_from_slice(bytes);
        offsets.push(payload.len());
        Ok(DictCodeRef::new(dict_id, code))
    }

    /// Resolves the raw bytes for a non-null [`DictCodeRef`] without copying.
    ///
    /// # Panics
    ///
    /// Panics if `r` is `NULL` or out of bounds.
    #[inline]
    #[must_use]
    pub(crate) fn get_bytes(&self, r: DictCodeRef) -> &[u8] {
        debug_assert!(!r.is_null(), "get_bytes called on DictCodeRef::NULL");
        let worker = r.dict_id >> DICT_LOCAL_BITS;
        let local = (r.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        self.shards[shard_idx][local].get_bytes(r.code)
    }

    /// Invokes `f` with the exact byte slice for non-null scalar reference `r`,
    /// resolving front-coded entries lazily through caller-owned `scratch`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    pub(super) fn try_with_bytes<R>(
        &self,
        r: DictCodeRef,
        scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> DataFusionResult<R> {
        debug_assert!(!r.is_null(), "try_with_bytes called on DictCodeRef::NULL");
        let worker = r.dict_id >> DICT_LOCAL_BITS;
        let local = (r.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        self.shards[shard_idx][local].try_with_bytes(r.code, scratch, f)
    }

    /// Fallibly returns the canonical 64-bit hash for `r` (`NULL_KEY_HASH` for
    /// `NULL`), reusing precomputed dictionary entry hashes and stored
    /// composite hashes when available and resolving front-coded scalars
    /// through `scratch`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    pub(crate) fn try_hash_ref(
        &self,
        r: DictCodeRef,
        hasher: &LocalByteHasher,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<u64> {
        if r.is_null() {
            return Ok(NULL_KEY_HASH);
        }
        let worker = r.dict_id >> DICT_LOCAL_BITS;
        let local = (r.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        self.shards[shard_idx][local].try_hash_code(r.code, hasher, &mut scratch.left)
    }

    /// Fallibly compares two [`CompositePart`] values for exact SQL grouping
    /// equality using reusable [`DictComparisonScratch`] buffers for any
    /// front-coded byte references.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    pub(super) fn try_composite_part_eq(
        &self,
        left: CompositePart,
        right: CompositePart,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<bool> {
        match (left, right) {
            (CompositePart::Null, CompositePart::Null) => Ok(true),
            (CompositePart::Signed(a), CompositePart::Signed(b)) => Ok(a == b),
            (CompositePart::Unsigned(a), CompositePart::Unsigned(b)) => Ok(a == b),
            (CompositePart::Bytes(a), CompositePart::Bytes(b)) => self.try_eq_ref(a, b, scratch),
            _ => Ok(false),
        }
    }

    /// Fallibly compares two [`DictCodeRef`] values (scalar or composite) for
    /// exact SQL grouping equality, resolving front-coded byte collisions via
    /// caller-owned [`DictComparisonScratch`] buffers without full-dictionary
    /// string conversion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    pub(super) fn try_eq_ref(
        &self,
        a: DictCodeRef,
        b: DictCodeRef,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<bool> {
        if a == b {
            return Ok(true);
        }
        if a.is_null() || b.is_null() {
            return Ok(false);
        }
        if self.is_composite(a) {
            let ca = self.composite(a);
            let cb = self.composite(b);
            if ca.hash != cb.hash {
                return Ok(false);
            }
            if !self.try_composite_part_eq(ca.parts[0], cb.parts[0], scratch)? {
                return Ok(false);
            }
            return self.try_composite_part_eq(ca.parts[1], cb.parts[1], scratch);
        }
        let DictComparisonScratch { left, right } = scratch;
        self.try_with_bytes(a, left, |ab| self.try_with_bytes(b, right, |bb| ab == bb))?
    }

    /// Fallibly orders two [`CompositePart`] values according to
    /// `(descending, nulls_first)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    fn try_cmp_composite_part(
        &self,
        a: CompositePart,
        b: CompositePart,
        descending: bool,
        nulls_first: bool,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<std::cmp::Ordering> {
        match (a, b) {
            (CompositePart::Null, CompositePart::Null) => Ok(std::cmp::Ordering::Equal),
            (CompositePart::Null, _) => Ok(if nulls_first {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }),
            (_, CompositePart::Null) => Ok(if nulls_first {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }),
            (CompositePart::Signed(x), CompositePart::Signed(y)) => {
                let ord = x.cmp(&y);
                Ok(if descending { ord.reverse() } else { ord })
            }
            (CompositePart::Unsigned(x), CompositePart::Unsigned(y)) => {
                let ord = x.cmp(&y);
                Ok(if descending { ord.reverse() } else { ord })
            }
            (CompositePart::Bytes(x), CompositePart::Bytes(y)) => {
                self.try_cmp_ref(x, y, descending, nulls_first, scratch)
            }
            _ => Ok(std::cmp::Ordering::Equal),
        }
    }

    /// Fallibly orders `a` against `b` using SQL `(descending, nulls_first)`
    /// semantics, resolving front-coded entries lazily through `scratch`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    pub(super) fn try_cmp_ref(
        &self,
        a: DictCodeRef,
        b: DictCodeRef,
        descending: bool,
        nulls_first: bool,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<std::cmp::Ordering> {
        match (a.is_null(), b.is_null()) {
            (true, true) => Ok(std::cmp::Ordering::Equal),
            (true, false) => Ok(if nulls_first {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }),
            (false, true) => Ok(if nulls_first {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }),
            (false, false) => {
                if a == b {
                    return Ok(std::cmp::Ordering::Equal);
                }
                if self.is_composite(a) {
                    let ca = self.composite(a);
                    let cb = self.composite(b);
                    let first = self.try_cmp_composite_part(
                        ca.parts[0],
                        cb.parts[0],
                        descending,
                        nulls_first,
                        scratch,
                    )?;
                    if first != std::cmp::Ordering::Equal {
                        return Ok(first);
                    }
                    return self.try_cmp_composite_part(
                        ca.parts[1],
                        cb.parts[1],
                        descending,
                        nulls_first,
                        scratch,
                    );
                }
                let DictComparisonScratch { left, right } = scratch;
                let ord = self.try_with_bytes(a, left, |ab| {
                    self.try_with_bytes(b, right, |bb| ab.cmp(bb))
                })??;
                Ok(if descending { ord.reverse() } else { ord })
            }
        }
    }

    /// Estimates heap bytes governed by the query memory pool for this
    /// registry (handle spines, composite/owned backing capacities, plus
    /// uncharged dictionary payload bytes).
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let outer = self
            .shards
            .capacity()
            .saturating_mul(size_of::<Vec<RetainedDict>>());
        let inner: usize = self
            .shards
            .iter()
            .map(|s| {
                s.capacity()
                    .saturating_mul(size_of::<RetainedDict>())
                    .saturating_add(
                        s.iter()
                            .map(RetainedDict::owned_capacity_bytes)
                            .sum::<usize>(),
                    )
            })
            .sum();
        outer
            .saturating_add(inner)
            .saturating_add(self.uncharged_bytes)
    }
}
