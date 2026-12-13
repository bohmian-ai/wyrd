use super::{
    Arc, ArenaStr, ByteArena, CachedDecodedVarBinView, DataFusionError, DataFusionResult, DataType,
    FlatDict, IngestBudget, IngestReservationPool, LocalByteHasher, MemoryPool, NULL_KEY_HASH,
    RetainedFlatDict, TrackedReservation, vec_growth_bytes_for,
};
#[cfg(test)]
use super::{SCALAR_COPIES, mix_u64};

/// Compact native distinct value trait eliminating enum tag padding in ingest
/// and merge buffers.
pub(crate) trait DistinctValue: Copy + Send + Sync + 'static {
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
pub(crate) enum DistinctScalar {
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

/// Immutable dictionary handle retained in a query-scoped [`DictRegistry`]
/// until merge and output batch emission complete.
pub(super) enum RetainedDict {
    /// Borrower-pinned or uncached [`RetainedFlatDict`].
    Flat(RetainedFlatDict),
    /// Shared cached or uncached [`CachedDecodedVarBinView`].
    VarBinView(Arc<CachedDecodedVarBinView>),
}

impl RetainedDict {
    /// Resolves the raw bytes for `code` without allocating or copying.
    ///
    /// # Panics
    ///
    /// Panics if `code` is out of bounds for the underlying dictionary (all
    /// codes are bounds-checked at ingest).
    #[inline]
    fn get_bytes(&self, code: u32) -> &[u8] {
        match self {
            Self::Flat(f) => f
                .flat()
                .get_bytes(code)
                .expect("registered FlatDict code validated at ingest"),
            Self::VarBinView(v) => v.bytes_at(code as usize),
        }
    }

    /// Returns the canonical 64-bit hash for `code`, reusing precomputed
    /// [`RetainedFlatDict::entry_hashes`] in `O(1)` when available.
    #[inline]
    fn hash_code(&self, code: u32, hasher: &LocalByteHasher) -> u64 {
        match self {
            Self::Flat(f) => {
                if let Some(h) = f
                    .entry_hashes()
                    .and_then(|hs| hs.get(code as usize).copied())
                {
                    return h;
                }
                hasher.hash_bytes(
                    f.flat()
                        .get_bytes(code)
                        .expect("registered FlatDict code validated at ingest"),
                )
            }
            Self::VarBinView(v) => hasher.hash_bytes(v.bytes_at(code as usize)),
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
        }
    }

    /// Returns `true` when this handle points to the exact same [`FlatDict`].
    #[inline]
    pub(super) fn ptr_eq_flat(&self, flat: &FlatDict) -> bool {
        match self {
            Self::Flat(f) => std::ptr::eq(f.flat(), flat),
            Self::VarBinView(_) => false,
        }
    }

    /// Returns `true` when this handle points to the exact same
    /// [`CachedDecodedVarBinView`].
    #[inline]
    pub(super) fn ptr_eq_cached(&self, cached: &Arc<CachedDecodedVarBinView>) -> bool {
        match self {
            Self::VarBinView(v) => Arc::ptr_eq(v, cached),
            Self::Flat(_) => false,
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

    /// Returns the canonical 64-bit hash for `r` (`NULL_KEY_HASH` for `NULL`),
    /// reusing precomputed dictionary entry hashes when available.
    #[inline]
    #[must_use]
    pub(crate) fn hash_ref(&self, r: DictCodeRef, hasher: &LocalByteHasher) -> u64 {
        if r.is_null() {
            return NULL_KEY_HASH;
        }
        let worker = r.dict_id >> DICT_LOCAL_BITS;
        let local = (r.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        self.shards[shard_idx][local].hash_code(r.code, hasher)
    }

    /// Returns `true` when `a` and `b` represent the same SQL value (treating
    /// `NULL == NULL` for grouping), resolving bytes only on cross-dictionary
    /// or distinct-code comparisons.
    #[inline]
    #[must_use]
    pub(crate) fn eq_ref(&self, a: DictCodeRef, b: DictCodeRef) -> bool {
        if a == b {
            return true;
        }
        if a.is_null() || b.is_null() {
            return false;
        }
        self.get_bytes(a) == self.get_bytes(b)
    }

    /// Orders `a` against `b` using SQL `(descending, nulls_first)` semantics.
    #[inline]
    #[must_use]
    pub(crate) fn cmp_ref(
        &self,
        a: DictCodeRef,
        b: DictCodeRef,
        descending: bool,
        nulls_first: bool,
    ) -> std::cmp::Ordering {
        match (a.is_null(), b.is_null()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => {
                if nulls_first {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            }
            (false, true) => {
                if nulls_first {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            }
            (false, false) => {
                if a == b {
                    return std::cmp::Ordering::Equal;
                }
                let ord = self.get_bytes(a).cmp(self.get_bytes(b));
                if descending { ord.reverse() } else { ord }
            }
        }
    }

    /// Estimates heap bytes governed by the query memory pool for this
    /// registry (handle spines plus uncharged dictionary payload bytes).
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
            .map(|s| s.capacity().saturating_mul(size_of::<RetainedDict>()))
            .sum();
        outer
            .saturating_add(inner)
            .saturating_add(self.uncharged_bytes)
    }
}
