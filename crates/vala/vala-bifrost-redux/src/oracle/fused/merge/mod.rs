//! Bounded source-run owner-fold merge stage, memory-tracked reservations, and
//! shared group-key / rider-accumulator types for `oracle/fused/` grouped
//! `COUNT(DISTINCT)` + ordinary aggregate execution.
//!
//! Each radix partition `p ∈ 0..plan.num_partitions()` holds both rider rows and
//! co-routed `COUNT(DISTINCT)` pair chunks keyed by the same group hash.
//! Small partitions probe directly into one L2-resident [`table::MergeTable`];
//! larger partitions fold the same read-only source runs directly through
//! progressively refined 8-way [`SubSplitFilter`] slices with zero physical pair
//! scatter while keeping working memory bounded under [`TrackedReservation`]
//! and [`MergePhaseGrant`].

pub(crate) mod owner_runs;
#[cfg(test)]
pub(crate) mod radix;
pub mod table;

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use crate::oracle::fused::distinct::{
    DictCodeRef, DictRegistry, DistinctPartitionChunks, DistinctScalar, GroupFoldScratch,
};
use crate::oracle::fused::spec::AggregateOutputMode;
pub(crate) use crate::oracle::hash_partition::{
    MAX_ROUTE_BIT_END, PartitionPlan, SubSplitFilter, TABLE_HASH_ROTATE_LEFT,
};
pub(crate) use crate::oracle::memory::{
    IngestReservationPool, MergePhaseGrant, OwnerRegionShare, PooledVec, REGION_MIN, RegionDepot,
    TrackedReservation, flat_tag_table_next_growth_peak, vec_growth_bytes_for,
};

use self::table::MergeTable;

const _: () = {
    const FLAT_TAG_TABLE_H1_BIT_END: u32 = 16;
    const FLAT_TAG_TABLE_H2_BIT_START: u32 = 57;

    // After `table_hash(h) = h.rotate_left(TABLE_HASH_ROTATE_LEFT)`, radix bits
    // `0..MAX_ROUTE_BIT_END` land in
    // `TABLE_HASH_ROTATE_LEFT..(TABLE_HASH_ROTATE_LEFT + MAX_ROUTE_BIT_END)`,
    // strictly disjoint from FlatTagTable H1 (`0..16`) and H2 (`57..64`).
    assert!(TABLE_HASH_ROTATE_LEFT >= FLAT_TAG_TABLE_H1_BIT_END);
    assert!(TABLE_HASH_ROTATE_LEFT + MAX_ROUTE_BIT_END <= FLAT_TAG_TABLE_H2_BIT_START);
};

/// Fixed seed shared across hashers so identical keys always route to the same
/// radix partition and sub-bucket.
pub const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` keys.
pub const NULL_KEY_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// SplitMix64 avalanche finalizer for fast, well-distributed integer hashing.
#[inline]
#[must_use]
pub const fn mix_u64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

pub(crate) use crate::oracle::hash_partition::table_hash;

/// Computes the exact heap byte size allocated by
/// `FlatTagTable::<u32>::with_capacity(cap)`, delegated to
/// [`crate::oracle::memory::estimate_flat_tag_table_bytes`].
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) const fn flat_tag_table_allocation_bytes(cap: usize) -> usize {
    crate::oracle::memory::estimate_flat_tag_table_bytes(cap)
}

/// Compact copyable byte-slice reference stored inside a [`ByteArena`]
/// with its owning worker `arena_id`, 64-bit byte offset, and precomputed
/// 64-bit hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaStr {
    /// 64-bit byte offset into the owning worker buffer of [`ByteArena`],
    /// avoiding any 4 GiB per-worker arena ceiling.
    pub(crate) offset: u64,
    /// Precomputed 64-bit hash of the byte slice.
    pub hash: u64,
    /// Byte length inside the owning worker buffer of [`ByteArena`].
    pub(crate) len: u32,
    /// Worker buffer index within a combined [`ByteArena`].
    pub(crate) arena_id: u32,
}

impl ArenaStr {
    /// Zero placeholder value for safe stack-buffer initialization.
    pub(crate) const ZERO: Self = Self {
        offset: 0,
        hash: 0,
        len: 0,
        arena_id: 0,
    };
}

/// Contiguous, safe, append-only byte arena backing [`ArenaStr`] group keys and
/// string/binary `COUNT(DISTINCT)` values across single- or multi-worker scans.
pub struct ByteArena {
    /// Mixed group handles borrow immutable dictionary bytes through emission.
    group_dicts: Option<Arc<DictRegistry>>,
    /// Starting arena id owned by `buffers[0]` (`worker_idx` during parallel
    /// ingest, `0` after [`Self::combine`]).
    base_id: u32,
    /// Contiguous byte buffers (`len == 1` per worker during ingest, `len == W`
    /// after zero-copy [`Self::combine`]).
    buffers: Vec<Vec<u8>>,
    /// Optional query-scoped pool-backed [`RegionDepot`] governing resident
    /// byte buffer reuse.
    depot: Option<Arc<RegionDepot>>,
}

impl Default for ByteArena {
    fn default() -> Self {
        Self::new()
    }
}

impl ByteArena {
    /// Creates an empty single-worker [`ByteArena`] with `arena_id = 0`.
    #[must_use]
    pub fn new() -> Self {
        Self::for_worker(0)
    }

    /// Creates an empty worker-local [`ByteArena`] tagging every interned
    /// [`ArenaStr`] with `worker_id` so multiple worker arenas can be combined
    /// in `O(W)` with zero byte copies.
    #[must_use]
    pub(crate) fn for_worker(worker_id: u32) -> Self {
        Self::for_worker_in(worker_id, None)
    }

    /// Creates an empty worker-local [`ByteArena`] backed by `depot` when
    /// provided.
    #[must_use]
    pub(crate) fn for_worker_in(worker_id: u32, depot: Option<Arc<RegionDepot>>) -> Self {
        Self {
            group_dicts: None,
            base_id: worker_id,
            buffers: vec![Vec::new()],
            depot,
        }
    }

    /// Combines multiple worker-local [`ByteArena`]s into one read-only multi-
    /// buffer arena in `O(W)` time with zero byte copies.
    ///
    /// # Panics
    ///
    /// Panics if a worker `base_id` cannot fit in `usize` on the target platform.
    #[must_use]
    pub(crate) fn combine(arenas: Vec<Self>) -> Self {
        if arenas.is_empty() {
            return Self::new();
        }
        let depot = arenas.iter().find_map(|a| a.depot.clone());
        let max_id = arenas
            .iter()
            .map(|a| usize::try_from(a.base_id).expect("arena base_id fits in usize"))
            .max()
            .unwrap_or(0);
        let mut buffers = vec![Vec::new(); max_id.saturating_add(1)];
        for mut arena in arenas {
            let slot = usize::try_from(arena.base_id).expect("arena base_id fits in usize");
            if let Some(buf) = std::mem::take(&mut arena.buffers).into_iter().next() {
                buffers[slot] = buf;
            }
        }
        Self {
            group_dicts: None,
            base_id: 0,
            buffers,
            depot,
        }
    }

    /// Returns the additional capacity bytes required if `slice_len` bytes are
    /// appended to the active buffer, or `0` when existing capacity suffices.
    ///
    /// On initial allocation (`capacity == 0`) at or above [`REGION_MIN`], the
    /// buffer is leased from [`oracle_region_depot`] at its power-of-two class
    /// size; subsequent growths reserve in-place so the delta is always exact
    /// (`next_cap - old_cap`) with zero overlap drift.
    #[inline]
    #[must_use]
    pub(crate) fn growth_bytes_for(&self, slice_len: usize) -> usize {
        let buf = &self.buffers[0];
        let needed_len = buf.len().saturating_add(slice_len);
        if needed_len <= buf.capacity() {
            return 0;
        }
        let doubled = buf.capacity().saturating_mul(2).max(64);
        let target = doubled.max(needed_len);
        let next_cap = if buf.capacity() == 0 && target >= REGION_MIN {
            RegionDepot::region_bytes(target)
        } else if buf.capacity() == 0 {
            target.next_power_of_two().max(64)
        } else {
            target
        };
        next_cap.saturating_sub(buf.capacity())
    }

    /// Appends `slice` into the active buffer using a precomputed 64-bit `hash`
    /// and returns its compact [`ArenaStr`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the full append extent overflows `usize`/`u64` or if a single slice
    /// length exceeds `u32::MAX`.
    pub(crate) fn push_bytes_with_hash(
        &mut self,
        slice: &[u8],
        hash: u64,
    ) -> DataFusionResult<ArenaStr> {
        let buf = &mut self.buffers[0];
        let end = buf.len().checked_add(slice.len()).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte arena extent exceeded usize::MAX".to_owned(),
            )
        })?;
        let offset = u64::try_from(buf.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte arena offset exceeded u64::MAX".to_owned(),
            )
        })?;
        let _ = u64::try_from(end).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte arena extent exceeded u64::MAX".to_owned(),
            )
        })?;
        let len = u32::try_from(slice.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte slice length exceeded u32::MAX".to_owned(),
            )
        })?;
        if buf.capacity() == 0 && end > 0 {
            if end >= REGION_MIN {
                let bound = RegionDepot::region_bytes(end);
                if let Some(depot) = self.depot.as_ref() {
                    *buf = depot.take_bounded(end, bound);
                } else {
                    buf.reserve_exact(bound);
                }
            } else {
                buf.reserve_exact(end.next_power_of_two().max(64));
            }
        }
        buf.extend_from_slice(slice);
        Ok(ArenaStr {
            offset,
            hash,
            len,
            arena_id: self.base_id,
        })
    }

    /// Appends `slice` into the active buffer and returns its compact
    /// [`ArenaStr`] handle with a precomputed 64-bit hash.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the full append extent overflows `usize`/`u64` or if a single slice
    /// length exceeds `u32::MAX`.
    pub fn push_bytes(
        &mut self,
        slice: &[u8],
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<ArenaStr> {
        let hash = hasher.hash_bytes(slice);
        self.push_bytes_with_hash(slice, hash)
    }

    /// Pins the worker dictionaries for mixed source folds and output.
    pub(super) fn bind_group_dicts(&mut self, dicts: Arc<DictRegistry>) {
        self.group_dicts = Some(dicts);
    }

    /// Projects a compact key without copying bytes. Worker ids are bounded by
    /// the packed dictionary id, leaving the last arena id for borrowed handles.
    ///
    /// # Panics
    /// Mixed folds require a bound registry and a valid dictionary code.
    pub(super) fn dictionary_group(
        &self,
        key: DictCodeRef,
        hasher: &LocalByteHasher,
    ) -> FusedGroupKey {
        if key.is_null() {
            return FusedGroupKey::Str(None);
        }
        let dicts = self.group_dicts.as_ref().expect("mixed group registry");
        let mut scratch = super::distinct::DictComparisonScratch::default();
        FusedGroupKey::Str(Some(ArenaStr {
            arena_id: u32::MAX,
            offset: (u64::from(key.dict_id) << 32) | u64::from(key.code),
            hash: dicts
                .try_hash_ref(key, hasher, &mut scratch)
                .expect("resident mixed group dictionary hash"),
            len: u32::try_from(dicts.get_bytes(key).len())
                .expect("dictionary value length fits u32"),
        }))
    }

    /// Returns the borrowed byte slice referenced by `handle`.
    ///
    /// # Panics
    ///
    /// Panics if `handle.offset` cannot fit in `usize` on the target platform.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self, handle: ArenaStr) -> &[u8] {
        if handle.arena_id == u32::MAX {
            let key = DictCodeRef::new(
                (handle.offset >> 32) as u32,
                u32::try_from(handle.offset & u64::from(u32::MAX)).expect("masked dictionary code"),
            );
            return self
                .group_dicts
                .as_ref()
                .expect("mixed group registry")
                .get_bytes(key);
        }
        let buf_idx = handle.arena_id.wrapping_sub(self.base_id) as usize;
        let start = usize::try_from(handle.offset).expect("arena offset fits in usize");
        let end = start + handle.len as usize;
        &self.buffers[buf_idx][start..end]
    }

    /// Returns `true` when `a` and `b` reference identical byte sequences.
    #[inline]
    #[must_use]
    pub(crate) fn eq_str(&self, a: ArenaStr, b: ArenaStr) -> bool {
        a.hash == b.hash && a.len == b.len && self.as_bytes(a) == self.as_bytes(b)
    }

    /// Returns total heap bytes allocated by this arena across all buffers.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.buffers.iter().map(Vec::capacity).sum()
    }

    /// Returns total used byte length across all buffers.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn len_bytes(&self) -> usize {
        self.buffers.iter().map(Vec::len).sum()
    }
}

impl Drop for ByteArena {
    fn drop(&mut self) {
        if let Some(depot) = self.depot.take() {
            for buf in self.buffers.drain(..) {
                depot.put(buf);
            }
        }
    }
}

/// Compares two optional values with SQL `(descending, nulls_first)` semantics.
#[inline]
#[must_use]
pub(crate) fn cmp_option_sql<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_some: impl FnOnce(T, T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(va), Some(vb)) => {
            let ord = cmp_some(va, vb);
            if descending { ord.reverse() } else { ord }
        }
    }
}

/// Group-key contract shared by `oracle/fused/distinct.rs` and
/// `oracle/fused/merge/`.
pub trait MergeGroupKey: Copy + Send + Sync + 'static {
    /// Whether hash tables should store a side `u64` hash for `Self`.
    const STORES_HASH: bool = false;

    /// Zero placeholder value for safe stack-buffer initialization.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    fn hash_key(self, arena: &ByteArena, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same SQL group key
    /// (treating `NULL == NULL` for grouping).
    fn eq_key(self, other: Self, arena: &ByteArena) -> bool;

    /// Orders `self` against `other` using SQL `(descending, nulls_first)`
    /// semantics for deterministic Top-K tie-breaking.
    fn cmp_key(
        self,
        other: Self,
        arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering;
}

impl MergeGroupKey for () {
    const ZERO: Self = ();

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        0
    }

    #[inline]
    fn eq_key(self, _other: Self, _arena: &ByteArena) -> bool {
        true
    }

    #[inline]
    fn cmp_key(
        self,
        _other: Self,
        _arena: &ByteArena,
        _descending: bool,
        _nulls_first: bool,
    ) -> Ordering {
        Ordering::Equal
    }
}

/// Compact specialized signed 32-bit integer group key (`None` = SQL `NULL`)
/// preserving physical narrow-integer width (`8` bytes vs `16` bytes for
/// [`Int64GroupKey`]) through ingest, scatter, and merge for
/// `Int8`/`Int16`/`Int32`/`UInt8`/`UInt16`/`Date32` group columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Int32GroupKey(pub Option<i32>);

impl From<Int32GroupKey> for FusedGroupKey {
    #[inline]
    fn from(k: Int32GroupKey) -> Self {
        Self::Int64(k.0.map(i64::from))
    }
}

impl MergeGroupKey for Int32GroupKey {
    const STORES_HASH: bool = false;
    const ZERO: Self = Self(None);

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        match self.0 {
            Some(v) => mix_u64(i64::from(v).cast_unsigned()),
            None => NULL_KEY_HASH,
        }
    }

    #[inline]
    fn eq_key(self, other: Self, _arena: &ByteArena) -> bool {
        self.0 == other.0
    }

    #[inline]
    fn cmp_key(
        self,
        other: Self,
        _arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        cmp_option_sql(self.0, other.0, descending, nulls_first, |a, b| a.cmp(&b))
    }
}

/// Compact specialized signed 64-bit integer group key (`None` = SQL `NULL`)
/// eliminating [`FusedGroupKey`] enum tag dispatch and shrinking per-pair
/// distinct buffers for `Int64`/`UInt32`/`Date64`/`Timestamp` group columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Int64GroupKey(pub Option<i64>);

impl From<Int64GroupKey> for FusedGroupKey {
    #[inline]
    fn from(k: Int64GroupKey) -> Self {
        Self::Int64(k.0)
    }
}

impl MergeGroupKey for Int64GroupKey {
    const STORES_HASH: bool = false;
    const ZERO: Self = Self(None);

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        match self.0 {
            Some(v) => mix_u64(v.cast_unsigned()),
            None => NULL_KEY_HASH,
        }
    }

    #[inline]
    fn eq_key(self, other: Self, _arena: &ByteArena) -> bool {
        self.0 == other.0
    }

    #[inline]
    fn cmp_key(
        self,
        other: Self,
        _arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        cmp_option_sql(self.0, other.0, descending, nulls_first, |a, b| a.cmp(&b))
    }
}

/// Typed copyable group key supporting global (`Empty`), signed/unsigned
/// integer, and arena-backed string/binary group columns (including SQL `NULL`).
#[derive(Clone, Copy, Debug)]
pub enum FusedGroupKey {
    /// Global zero-group-key aggregate.
    Empty,
    /// Signed 64-bit integer group key (`None` = SQL `NULL`).
    Int64(Option<i64>),
    /// Unsigned 64-bit integer group key (`None` = SQL `NULL`).
    UInt64(Option<u64>),
    /// Arena-backed UTF-8 or binary group key (`None` = SQL `NULL`).
    Str(Option<ArenaStr>),
}

impl MergeGroupKey for FusedGroupKey {
    const STORES_HASH: bool = true;
    const ZERO: Self = Self::Empty;

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Int64(Some(v)) => mix_u64(v.cast_unsigned()),
            Self::UInt64(Some(v)) => mix_u64(v),
            Self::Str(Some(s)) => s.hash,
            Self::Int64(None) | Self::UInt64(None) | Self::Str(None) => NULL_KEY_HASH,
        }
    }

    #[inline]
    fn eq_key(self, other: Self, arena: &ByteArena) -> bool {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::UInt64(a), Self::UInt64(b)) => a == b,
            (Self::Str(Some(a)), Self::Str(Some(b))) => arena.eq_str(a, b),
            (Self::Empty, Self::Empty) | (Self::Str(None), Self::Str(None)) => true,
            _ => false,
        }
    }

    #[inline]
    fn cmp_key(
        self,
        other: Self,
        arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => {
                cmp_option_sql(a, b, descending, nulls_first, |x, y| x.cmp(&y))
            }
            (Self::UInt64(a), Self::UInt64(b)) => {
                cmp_option_sql(a, b, descending, nulls_first, |x, y| x.cmp(&y))
            }
            (Self::Str(a), Self::Str(b)) => {
                cmp_option_sql(a, b, descending, nulls_first, |x, y| {
                    arena.as_bytes(x).cmp(arena.as_bytes(y))
                })
            }
            _ => Ordering::Equal,
        }
    }
}

/// Ordinary aggregate rider descriptor co-occurring with `COUNT(DISTINCT)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiderKind {
    /// `COUNT(*)` counting every selected row in the group.
    CountStar,
    /// `COUNT(col)` counting non-null values of `col`.
    Count {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `SUM(col)` accumulating into `Int64`, `UInt64`, or `Float64`.
    Sum {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
        /// Output Arrow data type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)` in both `Single` and
    /// `Partial -> Final` modes.
    Avg {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
}

/// Per-group accumulator state for one ordinary rider aggregate (`SUM`, `COUNT`,
/// `AVG`, `MIN`, `MAX`).
#[derive(Debug, Clone)]
pub enum RiderState {
    /// Non-null row count for `COUNT(*)` or `COUNT(col)`.
    Count(i64),
    /// Signed 64-bit integer sum with explicit non-empty flag.
    SumI64 {
        /// Running wrapping sum of non-null values.
        sum: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit integer sum with explicit non-empty flag.
    SumU64 {
        /// Running wrapping sum of non-null values.
        sum: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Double-precision floating-point sum with explicit non-empty flag.
    SumF64 {
        /// Running sum of non-null values.
        sum: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Average accumulator storing `(sum: f64, count: u64)` matching
    /// DataFusion's `AvgAccumulator` intermediate state.
    Avg {
        /// Running sum of non-null values cast to `f64`.
        sum: f64,
        /// Count of non-null values accumulated.
        count: u64,
    },
    /// Signed 64-bit `MIN` accumulator.
    MinI64 {
        /// Minimum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Signed 64-bit `MAX` accumulator.
    MaxI64 {
        /// Maximum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MIN` accumulator.
    MinU64 {
        /// Minimum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MAX` accumulator.
    MaxU64 {
        /// Maximum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MIN` accumulator using `f64::total_cmp`.
    MinF64 {
        /// Minimum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MAX` accumulator using `f64::total_cmp`.
    MaxF64 {
        /// Maximum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
}

impl RiderState {
    /// Creates an initial empty accumulator state for `kind`.
    #[must_use]
    pub fn for_kind(kind: &RiderKind) -> Self {
        match kind {
            RiderKind::CountStar | RiderKind::Count { .. } => Self::Count(0),
            RiderKind::Sum { output_type, .. } => match output_type {
                DataType::UInt64 => Self::SumU64 {
                    sum: 0,
                    has_value: false,
                },
                DataType::Float64 => Self::SumF64 {
                    sum: 0.0,
                    has_value: false,
                },
                _ => Self::SumI64 {
                    sum: 0,
                    has_value: false,
                },
            },
            RiderKind::Avg { .. } => Self::Avg { sum: 0.0, count: 0 },
            RiderKind::Min { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MinU64 {
                        value: u64::MAX,
                        has_value: false,
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MinF64 {
                    value: f64::INFINITY,
                    has_value: false,
                },
                _ => Self::MinI64 {
                    value: i64::MAX,
                    has_value: false,
                },
            },
            RiderKind::Max { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MaxU64 {
                        value: 0,
                        has_value: false,
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MaxF64 {
                    value: f64::NEG_INFINITY,
                    has_value: false,
                },
                _ => Self::MaxI64 {
                    value: i64::MIN,
                    has_value: false,
                },
            },
        }
    }

    /// Updates an optional running sum when `src_has` is true.
    #[inline]
    fn merge_opt_sum<T: Copy>(
        dst: &mut T,
        dst_has: &mut bool,
        src: T,
        src_has: bool,
        combine: impl FnOnce(T, T) -> T,
    ) {
        if src_has {
            *dst = combine(*dst, src);
            *dst_has = true;
        }
    }

    /// Updates an optional running extremum when `src_has` is true and either
    /// `dst_has` is false or `replaces(src, *dst)` holds.
    #[inline]
    fn merge_opt_extremum<T: Copy>(
        dst: &mut T,
        dst_has: &mut bool,
        src: T,
        src_has: bool,
        replaces: impl FnOnce(T, T) -> bool,
    ) {
        if src_has {
            if !*dst_has || replaces(src, *dst) {
                *dst = src;
            }
            *dst_has = true;
        }
    }

    /// Merges `other` into `self` for combining per-row, per-partition, or
    /// `Partial -> Final` rider states.
    pub fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Count(dst), Self::Count(src)) => *dst = dst.wrapping_add(*src),
            (
                Self::SumI64 { sum, has_value },
                Self::SumI64 {
                    sum: s,
                    has_value: sh,
                },
            ) => Self::merge_opt_sum(sum, has_value, *s, *sh, i64::wrapping_add),
            (
                Self::SumU64 { sum, has_value },
                Self::SumU64 {
                    sum: s,
                    has_value: sh,
                },
            ) => Self::merge_opt_sum(sum, has_value, *s, *sh, u64::wrapping_add),
            (
                Self::SumF64 { sum, has_value },
                Self::SumF64 {
                    sum: s,
                    has_value: sh,
                },
            ) => Self::merge_opt_sum(sum, has_value, *s, *sh, |a, b| a + b),
            (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: s_sum,
                    count: s_count,
                },
            ) if *s_count > 0 => {
                *sum += *s_sum;
                *count = count.saturating_add(*s_count);
            }
            (
                Self::MinI64 { value, has_value },
                Self::MinI64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s < d),
            (
                Self::MaxI64 { value, has_value },
                Self::MaxI64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s > d),
            (
                Self::MinU64 { value, has_value },
                Self::MinU64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s < d),
            (
                Self::MaxU64 { value, has_value },
                Self::MaxU64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s > d),
            (
                Self::MinF64 { value, has_value },
                Self::MinF64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| {
                s.total_cmp(&d) == Ordering::Less
            }),
            (
                Self::MaxF64 { value, has_value },
                Self::MaxF64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| {
                s.total_cmp(&d) == Ordering::Greater
            }),
            _ => {}
        }
    }
}

/// Chunk of pre-tagged `(key, rider_states)` rows routed to one radix partition.
///
/// Every selected row—including repeated `(group, distinct_key)` pairs and rows
/// with `NULL` distinct keys—appears here so ordinary riders preserve exact SQL
/// multiplicity and groups with only `NULL` distinct keys are never lost.
pub(crate) struct RiderChunk<K: MergeGroupKey> {
    /// Group keys, one per row.
    pub(crate) keys: Vec<K>,
    /// Flat row-major rider states (`keys.len() * num_riders`).
    pub(crate) riders: Vec<RiderState>,
    /// Number of rider aggregates per row.
    pub(crate) num_riders: usize,
    /// Optional query-scoped pool-backed [`RegionDepot`] governing resident
    /// chunk buffer reuse.
    pub(crate) depot: Option<Arc<RegionDepot>>,
}

impl<K: MergeGroupKey> RiderChunk<K> {
    /// Creates an empty [`RiderChunk`] for `num_riders` rider aggregates.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new(num_riders: usize) -> Self {
        Self {
            keys: Vec::new(),
            riders: Vec::new(),
            num_riders,
            depot: None,
        }
    }

    /// Estimates the exact heap bytes allocated by
    /// [`Self::with_pooled_capacity`] (including [`RegionDepot`] size-class
    /// rounding at or above [`REGION_MIN`]).
    #[inline]
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn estimate_pooled_capacity_bytes(cap: usize, num_riders: usize) -> usize {
        RegionDepot::pooled_vec_capacity_bytes::<K>(cap).saturating_add(
            RegionDepot::pooled_vec_capacity_bytes::<RiderState>(cap.saturating_mul(num_riders)),
        )
    }

    /// Creates an empty [`RiderChunk`] pre-sized for `cap` rows without
    /// exceeding `cap * (size_of::<K>() + num_riders * size_of::<RiderState>())`
    /// bytes.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_capacity(cap: usize, num_riders: usize) -> Self {
        Self::with_capacity_in(cap, num_riders, None)
    }

    /// Creates an empty [`RiderChunk`] pre-sized for `cap` rows using `depot`
    /// when provided, without exceeding `cap * (size_of::<K>() + num_riders *
    /// size_of::<RiderState>())` bytes.
    #[must_use]
    pub(crate) fn with_capacity_in(
        cap: usize,
        num_riders: usize,
        depot: Option<Arc<RegionDepot>>,
    ) -> Self {
        let rider_elems = cap.saturating_mul(num_riders);
        let (keys, riders) = if let Some(ref d) = depot {
            (
                d.take_vec_bounded(cap, cap.saturating_mul(size_of::<K>())),
                d.take_vec_bounded(
                    rider_elems,
                    rider_elems.saturating_mul(size_of::<RiderState>()),
                ),
            )
        } else {
            (Vec::with_capacity(cap), Vec::with_capacity(rider_elems))
        };
        Self {
            keys,
            riders,
            num_riders,
            depot,
        }
    }

    /// Creates an empty [`RiderChunk`] pre-sized for `cap` rows using
    /// class-rounded resident buffers for callers that pre-admitted
    /// [`Self::estimate_pooled_capacity_bytes`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_pooled_capacity(cap: usize, num_riders: usize) -> Self {
        let key_bytes = RegionDepot::pooled_vec_capacity_bytes::<K>(cap);
        let rider_elems = cap.saturating_mul(num_riders);
        let rider_bytes = RegionDepot::pooled_vec_capacity_bytes::<RiderState>(rider_elems);
        let key_cap = key_bytes.div_ceil(size_of::<K>().max(1)).max(cap);
        let rider_cap = rider_bytes
            .div_ceil(size_of::<RiderState>().max(1))
            .max(rider_elems);
        Self {
            keys: Vec::with_capacity(key_cap),
            riders: Vec::with_capacity(rider_cap),
            num_riders,
            depot: None,
        }
    }

    /// Appends one row's key and `self.num_riders` rider states.
    #[inline]
    pub(crate) fn push_row(&mut self, key: K, row_riders: &[RiderState]) {
        debug_assert_eq!(row_riders.len(), self.num_riders);
        self.keys.push(key);
        self.riders.extend_from_slice(row_riders);
    }

    /// Returns `true` when this chunk contains no rows.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Returns the number of rows in this chunk.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Estimates heap bytes retained by this chunk in `O(1)` (`RiderState`
    /// owns no heap buffers).
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
    }
}

impl<K: MergeGroupKey> Drop for RiderChunk<K> {
    fn drop(&mut self) {
        if let Some(depot) = self.depot.take() {
            depot.put_vec(std::mem::take(&mut self.keys));
            depot.put_vec(std::mem::take(&mut self.riders));
        }
    }
}

/// One merged group produced by [`merge_partition`] containing its exact
/// `COUNT(DISTINCT)` counts (or deduplicated values in `Partial` mode) and
/// merged rider accumulator states.
#[derive(Debug, Clone)]
pub struct MergedGroup<K: MergeGroupKey> {
    /// Group key.
    pub key: K,
    /// Exact per-distinct-aggregate unique counts (`Single`/`Final` mode).
    pub distinct_counts: Vec<u64>,
    /// Deduplicated per-distinct-aggregate non-null values (`Partial` mode).
    pub distinct_values: Vec<Vec<DistinctScalar>>,
    /// Merged rider accumulator states matching `rider_kinds`.
    pub riders: Vec<RiderState>,
}

impl<K: MergeGroupKey> MergedGroup<K> {
    /// Estimates heap bytes retained by this merged group (including
    /// deduplicated partial distinct scalars and variable-length byte riders).
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let distinct_val_bytes: usize = self
            .distinct_values
            .iter()
            .map(|vals| {
                vals.capacity()
                    .saturating_mul(size_of::<DistinctScalar>())
                    .saturating_add(
                        vals.iter()
                            .map(DistinctScalar::extra_heap_bytes)
                            .sum::<usize>(),
                    )
            })
            .sum();
        size_of::<Self>()
            .saturating_add(
                self.distinct_counts
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.distinct_values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(distinct_val_bytes)
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
    }
}

/// Estimates total heap bytes retained by a [`Vec`] of [`MergedGroup`]s,
/// including unused outer [`Vec::capacity`] slack.
#[must_use]
pub(crate) fn merged_groups_bytes<K: MergeGroupKey>(groups: &Vec<MergedGroup<K>>) -> usize {
    let items_bytes: usize = groups.iter().map(MergedGroup::allocated_bytes).sum();
    let slack_bytes = groups
        .capacity()
        .saturating_sub(groups.len())
        .saturating_mul(size_of::<MergedGroup<K>>());
    items_bytes.saturating_add(slack_bytes)
}

/// Test-only radix split diagnostics recorded during
/// [`merge_partition_with_threshold`] to verify pair-count guards and recursive
/// sub-bucket splitting without affecting production code paths.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeSplitDiagnostics {
    /// Total radix scatter splits executed (level-1 + recursive splits).
    pub(crate) radix_splits: usize,
    /// Maximum split depth reached (`0` = direct leaf, `1` = level-1 split,
    /// `>= 2` = recursive split).
    pub(crate) max_split_depth: u8,
    /// Maximum leaf [`MergeTable`] allocated key capacity observed across all
    /// leaf merges in this partition.
    pub(crate) max_leaf_table_cap: usize,
    /// `true` when the parallel sub-bucket merge worker pool ran.
    pub(crate) used_parallel: bool,
    /// Minimum `base_bytes` passed to leaf admission across all radix leaf
    /// merges (`None` when no radix leaf merge ran).
    pub(crate) min_leaf_base_bytes: Option<usize>,
    /// Post-dedup group re-probes performed against [`MergeTable`] (`0` on
    /// direct and serial integrated owner-folding paths).
    pub(crate) post_dedup_group_reprobes: usize,
    /// Total actual post-dedup group-table lookups performed against
    /// [`MergeTable`] across `find_slot`, `try_fold_distinct_one`,
    /// `try_fold_distinct_value`, and post-dedup `try_probe_or_insert` calls.
    pub(crate) group_table_lookups: usize,
}

#[cfg(test)]
impl MergeSplitDiagnostics {
    /// Combines another worker's split diagnostics into `self`.
    fn merge_from(&mut self, other: Self) {
        self.radix_splits = self.radix_splits.saturating_add(other.radix_splits);
        self.max_split_depth = self.max_split_depth.max(other.max_split_depth);
        self.max_leaf_table_cap = self.max_leaf_table_cap.max(other.max_leaf_table_cap);
        self.used_parallel |= other.used_parallel;
        self.min_leaf_base_bytes = match (self.min_leaf_base_bytes, other.min_leaf_base_bytes) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        self.post_dedup_group_reprobes = self
            .post_dedup_group_reprobes
            .saturating_add(other.post_dedup_group_reprobes);
        self.group_table_lookups = self
            .group_table_lookups
            .saturating_add(other.group_table_lookups);
    }
}

/// Group payload credits and the backing of their directory travel together.
pub(super) struct GroupReservations {
    /// Credits for the group spine and nested payloads.
    entries: Vec<TrackedReservation>,
    /// Kept separate so releasing a consumed spine cannot spend directory bytes.
    directory: TrackedReservation,
}

impl GroupReservations {
    /// Start empty without allocating slots.
    pub(super) fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            entries: Vec::new(),
            directory: TrackedReservation::new("FusedDistinct::group reservations", pool),
        }
    }

    /// Admit all known slots before constructing a consolidation directory.
    ///
    /// # Errors
    /// Returns pool exhaustion before allocation.
    pub(super) fn with_capacity(
        pool: &Arc<dyn MemoryPool>,
        slots: usize,
    ) -> DataFusionResult<Self> {
        let mut result = Self::new(pool);
        result
            .directory
            .try_grow_to(slots.saturating_mul(size_of::<TrackedReservation>()))?;
        result.entries = Vec::with_capacity(slots);
        Ok(result)
    }

    /// Retain a single output with exactly one admitted slot.
    ///
    /// # Errors
    /// Returns pool exhaustion before allocation.
    pub(super) fn single(
        pool: &Arc<dyn MemoryPool>,
        charge: TrackedReservation,
    ) -> DataFusionResult<Self> {
        let mut result = Self::with_capacity(pool, 1)?;
        result.entries.push(charge);
        Ok(result)
    }

    /// Number of credits retained for consolidation.
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Allocated slots, including unused capacity retained through emission.
    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.entries.capacity()
    }

    /// Group storage excluding directory backing.
    pub(super) fn group_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(TrackedReservation::reserved_bytes)
            .sum()
    }

    /// Return consumed spine bytes without spending the directory charge.
    pub(super) fn release_spine(&mut self, mut bytes: usize) {
        for entry in &mut self.entries {
            if bytes == 0 {
                break;
            }
            bytes -= entry.shrink_up_to(bytes);
        }
        self.entries.retain(|entry| entry.reserved() != 0);
    }

    /// Admit replacement storage while the old directory remains charged.
    ///
    /// # Errors
    /// Returns pool exhaustion without changing the directory.
    pub(super) fn push(&mut self, charge: TrackedReservation) -> DataFusionResult<()> {
        self.directory.reserve_list(&mut self.entries, 1)?;
        self.entries.push(charge);
        Ok(())
    }

    /// Move live credits before releasing their old directory.
    ///
    /// # Errors
    /// Returns pool exhaustion before extending the destination.
    pub(super) fn append(&mut self, source: Self) -> DataFusionResult<()> {
        self.directory
            .reserve_list(&mut self.entries, source.entries.len())?;
        self.entries.extend(source.entries);
        Ok(())
    }
}

/// Merged partition output paired with its live [`TrackedReservation`]s,
/// ensuring returned groups remain governed by the query memory pool until
/// consumed or dropped with zero release/reacquire gap.
pub(crate) struct MergedPartition<K: MergeGroupKey> {
    /// Merged groups produced for this partition.
    pub(crate) groups: Vec<MergedGroup<K>>,
    /// Live query-pool reservations covering [`Self::groups`] until drop.
    reservations: GroupReservations,
    /// Test-only radix split diagnostics.
    #[cfg(test)]
    pub(crate) split_diag: MergeSplitDiagnostics,
}

impl<K: MergeGroupKey> std::fmt::Debug for MergedPartition<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reserved: usize =
            self.reservations.group_bytes() + self.reservations.directory.reserved();
        let mut ds = f.debug_struct("MergedPartition");
        ds.field("groups_len", &self.groups.len())
            .field("reserved_bytes", &reserved);
        #[cfg(test)]
        ds.field("split_diag", &self.split_diag);
        ds.finish()
    }
}

impl<K: MergeGroupKey> MergedPartition<K> {
    /// Splits this merged partition into its groups and live reservations so
    /// callers can retain memory governance through final output emission.
    #[must_use]
    pub(super) fn into_parts(self) -> (Vec<MergedGroup<K>>, GroupReservations) {
        (self.groups, self.reservations)
    }

    /// Returns bytes currently reserved for this partition's live groups.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservations.group_bytes() + self.reservations.directory.reserved()
    }

    /// Returns the test-only radix split diagnostics recorded for this partition.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn split_diagnostics(&self) -> MergeSplitDiagnostics {
        self.split_diag
    }
}

/// Target aggregate column driving primary ordering in [`DistinctTopKSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctTopKOrderBy {
    /// Order by `distinct_counts[idx]` (`COUNT(DISTINCT col)`).
    DistinctCount(usize),
    /// Order by finalized `riders[idx]` (`COUNT(*)`, `COUNT(col)`, `SUM`, `AVG`, `MIN`, `MAX`).
    Rider(usize),
}

/// Bounded Top-K ordering specification pushed into fused `COUNT(DISTINCT)` +
/// rider merge (`Single`/`Final` mode only; never applied in `Partial` mode).
///
/// Feeds each completed radix partition's folded groups directly into a bounded
/// per-partition Top-K heap of capacity `limit + offset`, immediately drops the
/// full partition's group vector and reservation, merges the bounded
/// per-partition heaps, and emits only the winning `<= limit` rows in exact SQL
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DistinctTopKSpec {
    /// Maximum number of winning rows to emit (`LIMIT K`).
    pub(crate) limit: usize,
    /// Number of leading winning rows to skip (`OFFSET O`).
    pub(crate) offset: usize,
    /// Primary sort column (distinct count or ordinary rider aggregate).
    pub(crate) order_by: DistinctTopKOrderBy,
    /// Primary sort direction (`true` = `DESC`, `false` = `ASC`).
    pub(crate) descending: bool,
    /// Primary sort `NULLS FIRST` (`true`) vs `NULLS LAST` (`false`).
    pub(crate) nulls_first: bool,
    /// Optional secondary group-key tie-break `(descending, nulls_first)`.
    /// `None` uses deterministic `(false, false)` (`key ASC NULLS LAST`).
    pub(crate) key_tie_break: Option<(bool, bool)>,
}

impl DistinctTopKSpec {
    /// Reserves the fitting prefix of the possible winners before allocation.
    ///
    /// # Errors
    ///
    /// Propagates refusal to admit the heap alongside the caller's live state.
    ///
    /// # Panics
    ///
    /// Panics for a zero-sized entry. Both heap layouts contain a group and sort metadata.
    pub(super) fn admit_capacity(
        self,
        expected: usize,
        budget: usize,
        entry_bytes: usize,
        tracked: &mut TrackedReservation,
        base: usize,
    ) -> DataFusionResult<usize> {
        let capacity = self.keep_count().min(expected).min(budget / entry_bytes);
        tracked.try_grow_to(base.saturating_add(capacity * entry_bytes))?;
        Ok(capacity)
    }

    /// Returns the total heap retention count `limit + offset` (saturated).
    #[inline]
    #[must_use]
    pub(crate) const fn keep_count(self) -> usize {
        self.limit.saturating_add(self.offset)
    }
}

/// Compares two `Min*` / `Max*` [`RiderState`] values using finalized SQL
/// semantics with `(descending, nulls_first)` ordering.
#[inline]
fn cmp_rider_minmax_sql(
    a: &RiderState,
    b: &RiderState,
    descending: bool,
    nulls_first: bool,
) -> Ordering {
    match (a, b) {
        (
            RiderState::MinI64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinI64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxI64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxI64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::MinU64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinU64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxU64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxU64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::MinF64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinF64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxF64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxF64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        _ => Ordering::Equal,
    }
}

/// Compares two [`RiderState`] values using finalized SQL semantics with
/// `(descending, nulls_first)` ordering.
#[inline]
fn cmp_rider_state_sql(
    a: &RiderState,
    b: &RiderState,
    descending: bool,
    nulls_first: bool,
) -> Ordering {
    match (a, b) {
        (RiderState::Count(va), RiderState::Count(vb)) => {
            let ord = va.cmp(vb);
            if descending { ord.reverse() } else { ord }
        }
        (
            RiderState::SumI64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumI64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::SumU64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumU64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::SumF64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumF64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        (RiderState::Avg { sum: sa, count: ca }, RiderState::Avg { sum: sb, count: cb }) => {
            cmp_option_sql(
                (*ca > 0).then(|| *sa / (*ca as f64)),
                (*cb > 0).then(|| *sb / (*cb as f64)),
                descending,
                nulls_first,
                |x, y| x.total_cmp(&y),
            )
        }
        _ => cmp_rider_minmax_sql(a, b, descending, nulls_first),
    }
}

/// Compares two [`MergedGroup`]s according to `spec` (`Ordering::Less` means
/// `a` ranks earlier / better in the final SQL output than `b`).
#[inline]
#[must_use]
pub(crate) fn cmp_merged_group<K: MergeGroupKey>(
    a: &MergedGroup<K>,
    b: &MergedGroup<K>,
    spec: DistinctTopKSpec,
    arena: &ByteArena,
) -> Ordering {
    let primary = match spec.order_by {
        DistinctTopKOrderBy::DistinctCount(idx) => {
            let ca = a.distinct_counts.get(idx).copied().unwrap_or(0);
            let cb = b.distinct_counts.get(idx).copied().unwrap_or(0);
            let ord = ca.cmp(&cb);
            if spec.descending { ord.reverse() } else { ord }
        }
        DistinctTopKOrderBy::Rider(idx) => match (a.riders.get(idx), b.riders.get(idx)) {
            (Some(ra), Some(rb)) => cmp_rider_state_sql(ra, rb, spec.descending, spec.nulls_first),
            _ => Ordering::Equal,
        },
    };
    if primary != Ordering::Equal {
        return primary;
    }
    let (key_desc, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));
    a.key.cmp_key(b.key, arena, key_desc, key_nulls_first)
}

/// Heap element wrapping one [`MergedGroup<K>`] ordered so the WORST current
/// winner sits at the top of a max-[`BinaryHeap`] (`a < b` means `a` ranks
/// earlier / better in SQL output order).
struct TopKHeapEntry<'a, K: MergeGroupKey> {
    /// Candidate merged group.
    group: MergedGroup<K>,
    /// Ordering specification shared across entries in the heap.
    spec: DistinctTopKSpec,
    /// Shared byte arena for string/binary group-key tie-breaking.
    arena: &'a ByteArena,
}

impl<K: MergeGroupKey> PartialEq for TopKHeapEntry<'_, K> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<K: MergeGroupKey> Eq for TopKHeapEntry<'_, K> {}

impl<K: MergeGroupKey> PartialOrd for TopKHeapEntry<'_, K> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: MergeGroupKey> Ord for TopKHeapEntry<'_, K> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_merged_group(&self.group, &other.group, self.spec, self.arena)
    }
}

/// Bounded Top-K max-heap retaining at most `spec.keep_count()` (`limit + offset`)
/// winning [`MergedGroup<K>`]s while tracking exact retained heap bytes in `O(1)`.
pub(crate) struct BoundedTopKHeap<'a, K: MergeGroupKey> {
    /// Ordering specification (`limit`, `offset`, primary key, tie-break).
    spec: DistinctTopKSpec,
    /// Maximum number of winning groups retained (`limit + offset`).
    keep: usize,
    /// Shared byte arena for string/binary group-key tie-breaking.
    arena: &'a ByteArena,
    /// Max-heap whose top is the worst retained winner.
    heap: BinaryHeap<TopKHeapEntry<'a, K>>,
    /// Owned payloads only. The heap slots already include each inline group.
    group_bytes: usize,
}

impl<'a, K: MergeGroupKey> BoundedTopKHeap<'a, K> {
    /// Bytes reserved per heap slot, excluding owned group payloads.
    pub(super) const fn entry_bytes() -> usize {
        size_of::<TopKHeapEntry<'a, K>>()
    }

    /// Pre-admits only slots supported by the input and the available region.
    /// Later offers charge growth before inserting additional winners.
    ///
    /// # Errors
    ///
    /// Returns a resource error if the initial container cannot be admitted.
    pub(super) fn try_new(
        spec: DistinctTopKSpec,
        arena: &'a ByteArena,
        expected: usize,
        budget: usize,
        tracked: &mut TrackedReservation,
        base: usize,
    ) -> DataFusionResult<Self> {
        let capacity = spec.admit_capacity(expected, budget, Self::entry_bytes(), tracked, base)?;
        Ok(Self {
            spec,
            arena,
            heap: BinaryHeap::with_capacity(capacity),
            keep: spec.keep_count(),
            group_bytes: 0,
        })
    }

    /// Offers `group` to this bounded heap, strictly pre-admitting any heap
    /// container growth and retained
    /// group payload delta against `tracked` BEFORE mutating `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the heap
    /// container or retained group exceeds the query memory pool.
    #[inline]
    pub(crate) fn try_offer(
        &mut self,
        group: MergedGroup<K>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.keep == 0 {
            return Ok(());
        }
        if self.heap.len() < self.keep {
            let payload = self
                .group_bytes
                .saturating_add(group.allocated_bytes() - size_of::<MergedGroup<K>>());
            tracked.reserve_heap_entry(&mut self.heap, base_bytes.saturating_add(payload))?;
            self.group_bytes = payload;
            self.heap.push(TopKHeapEntry {
                group,
                spec: self.spec,
                arena: self.arena,
            });
            return Ok(());
        }
        let cur_alloc = self.allocated_bytes();
        if let Some(mut worst) = self.heap.peek_mut()
            && cmp_merged_group(&group, &worst.group, self.spec, self.arena) == Ordering::Less
        {
            let old_bytes = worst.group.allocated_bytes() - size_of::<MergedGroup<K>>();
            let new_bytes = group.allocated_bytes() - size_of::<MergedGroup<K>>();
            if new_bytes > old_bytes {
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(cur_alloc)
                        .saturating_add(new_bytes - old_bytes),
                )?;
            }
            self.group_bytes = self
                .group_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            worst.group = group;
        }
        Ok(())
    }

    /// Offers every group in `groups` into this bounded heap, strictly
    /// pre-admitting growth against `tracked` and polling `cancel` every
    /// 4,096 groups.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(crate) fn try_offer_all(
        &mut self,
        groups: impl IntoIterator<Item = MergedGroup<K>>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        for (i, g) in groups.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            self.try_offer(g, tracked, base_bytes)?;
        }
        Ok(())
    }

    /// Estimates heap bytes currently retained by this bounded Top-K heap.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.group_bytes.saturating_add(
            self.heap
                .capacity()
                .saturating_mul(size_of::<TopKHeapEntry<'a, K>>()),
        )
    }

    /// Consumes this heap and returns all retained `<= limit + offset` groups
    /// in exact SQL output order, polling `cancel` every 4,096 pops and swaps.
    ///
    /// # Errors
    ///
    /// Returns a resource error before allocating the winners or an execution error on cancellation.
    pub(crate) fn try_into_sorted_groups(
        mut self,
        tracked: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<MergedGroup<K>>> {
        // Entries wrap each group with ordering state. Both buffers coexist
        // during extraction, while the payloads move without copying.
        let winners = self.heap.len().saturating_mul(size_of::<MergedGroup<K>>());
        tracked.try_grow_to(self.allocated_bytes().saturating_add(winners))?;
        let mut out = Vec::with_capacity(self.heap.len());
        let mut i = 0usize;
        while let Some(entry) = self.heap.pop() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            out.push(entry.group);
            i += 1;
        }
        // `BinaryHeap` pops worst-to-best; reverse in-place with bounded
        // cancellation polling into exact SQL output order.
        let len = out.len();
        let half = len / 2;
        for s in 0..half {
            if s.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            out.swap(s, len - 1 - s);
        }
        Ok(out)
    }

    /// Consumes this heap, sorts retained winners into exact SQL output order
    /// while polling `cancel` every 4,096 extractions, skips `spec.offset`, and
    /// returns at most `spec.limit` winning groups.
    ///
    /// # Errors
    ///
    /// Returns a resource error before allocating the winners or an execution error on cancellation.
    pub(crate) fn try_into_final_groups(
        self,
        tracked: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<MergedGroup<K>>> {
        let offset = self.spec.offset;
        let limit = self.spec.limit;
        let mut sorted = self.try_into_sorted_groups(tracked, cancel)?;
        sorted.drain(..offset.min(sorted.len()));
        sorted.truncate(limit);
        Ok(sorted)
    }
}

/// Shared immutable context for merging one radix partition.
pub struct PartitionMergeContext<'a> {
    /// Ordinary rider aggregate kinds.
    pub(crate) rider_kinds: &'a [RiderKind],
    /// Number of `COUNT(DISTINCT)` aggregates.
    pub(crate) num_distincts: usize,
    /// Output emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) mode: AggregateOutputMode,
    /// Shared byte arena backing string/binary keys and distinct values.
    pub(crate) arena: &'a ByteArena,
    /// Fixed-seed byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Query-owned DataFusion memory pool.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
    /// Optional ingest reservation pool drained as chunks are consumed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
    /// Maximum worker threads permitted for parallel large-bucket dedup /
    /// sub-bucket merging (`1` disables nested thread fanout).
    pub(crate) max_dedup_threads: usize,
    /// Optional query cancellation token checked across merge and dedup granules.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional Top-K ordering contract applied during `Single`/`Final` merge
    /// so each completed sub-bucket/partition retains at most `limit + offset`
    /// winning groups. Ignored in `Partial` mode.
    pub(crate) top_k: Option<DistinctTopKSpec>,
    /// Runtime hash-partitioning plan shared across ingest and merge.
    pub(crate) partition_plan: PartitionPlan,
    /// Immutable per-owner working-set share derived from the phase's
    /// [`crate::oracle::memory::MergePhaseGrant`].
    pub(crate) owner_share: OwnerRegionShare,
    /// Optional live phase-owned [`MergePhaseGrant`] governing working-set
    /// allocations without double-charging `memory_pool`.
    pub(crate) phase_grant: Option<&'a Arc<MergePhaseGrant>>,
}

#[cfg(any(test, feature = "test-support"))]
impl<'a> PartitionMergeContext<'a> {
    /// Builds a minimal [`PartitionMergeContext`] for direct unit tests over
    /// [`MergeTable`] probe and fold methods.
    #[must_use]
    pub fn for_table_test(
        rider_kinds: &'a [RiderKind],
        arena: &'a ByteArena,
        hasher: &'a LocalByteHasher,
        memory_pool: &'a Arc<dyn MemoryPool>,
    ) -> Self {
        Self {
            rider_kinds,
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena,
            hasher,
            memory_pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
            partition_plan: PartitionPlan::default_plan(),
            owner_share: OwnerRegionShare::with_budget(1 << 20, 1),
            phase_grant: None,
        }
    }
}

impl PartitionMergeContext<'_> {
    /// Caps initial slots for grant-backed workers. Independent reservations
    /// admit the input-sized heap directly against the pool.
    fn heap_budget(&self) -> usize {
        self.phase_grant
            .map_or(usize::MAX, |_| self.owner_share.bytes() / 2)
    }
}

/// Derives the largest [`MergeTable`] group capacity whose estimated footprint
/// fits within `region_bytes`, returning `None` if even one group cannot fit.
#[inline]
#[must_use]
fn owner_region_max_groups<K: MergeGroupKey>(
    num_riders: usize,
    num_distincts: usize,
    collect_values: bool,
    region_bytes: usize,
) -> Option<usize> {
    if MergeTable::<K>::working_bytes(1, num_riders, num_distincts, collect_values) > region_bytes {
        return None;
    }
    let mut lo = 1usize;
    let min_entry_bytes = size_of::<K>().max(1);
    let mut hi = (region_bytes / min_entry_bytes).max(1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if MergeTable::<K>::working_bytes(mid, num_riders, num_distincts, collect_values)
            <= region_bytes
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// Observes grant ownership at the exact pool admission boundary.
#[test]
fn retained_handoff_blocks_sibling_until_admission() {
    use datafusion::execution::memory_pool::{
        GreedyMemoryPool, MemoryReservation, UnboundedMemoryPool,
    };

    /// Forwards retained charges to the query pool after racing a sibling.
    struct ObservedPool {
        /// Shared working grant from the same query pool.
        grant: Arc<MergePhaseGrant>,
        /// Pool enforcing the combined working and output limit.
        pool: Arc<dyn MemoryPool>,
    }
    impl std::fmt::Debug for ObservedPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ObservedPool")
        }
    }
    impl std::fmt::Display for ObservedPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.name())
        }
    }
    impl MemoryPool for ObservedPool {
        fn name(&self) -> &'static str {
            "ObservedPool"
        }
        fn grow(&self, res: &MemoryReservation, bytes: usize) {
            self.pool.grow(res, bytes);
        }
        fn shrink(&self, res: &MemoryReservation, bytes: usize) {
            self.pool.shrink(res, bytes);
        }
        fn reserved(&self) -> usize {
            self.pool.reserved()
        }
        fn try_grow(&self, res: &MemoryReservation, bytes: usize) -> DataFusionResult<()> {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut sibling = TrackedReservation::within_grant(Arc::clone(&self.grant));
                    assert!(matches!(
                        sibling.sync_exact(1),
                        Err(DataFusionError::ResourcesExhausted(_))
                    ));
                });
            });
            assert_eq!(self.grant.charged_bytes(), bytes);
            assert_eq!(self.pool.reserved(), bytes);
            self.pool.try_grow(res, bytes)
        }
    }

    for limit in [Some(127), Some(128), None] {
        let pool: Arc<dyn MemoryPool> = match limit {
            Some(bytes) => Arc::new(GreedyMemoryPool::new(bytes)),
            None => Arc::new(UnboundedMemoryPool::default()),
        };
        {
            let grant = Arc::new(
                MergePhaseGrant::acquire(&pool, "working", 1, 0, Some(64)).expect("grant"),
            );
            let output: Arc<dyn MemoryPool> = Arc::new(ObservedPool {
                grant: Arc::clone(&grant),
                pool: Arc::clone(&pool),
            });
            let mut working = TrackedReservation::within_grant(Arc::clone(&grant));
            working.sync_exact(64).expect("working groups");
            let result = working.transfer_retained_groups(64, &output);
            if limit == Some(127) {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
                assert_eq!(grant.charged_bytes(), 64);
                assert_eq!(pool.reserved(), 64);
            } else {
                result.expect("retained output");
                assert_eq!(grant.charged_bytes(), 0);
                assert_eq!(pool.reserved(), if limit.is_some() { 128 } else { 64 });
                let mut sibling = TrackedReservation::within_grant(Arc::clone(&grant));
                sibling.sync_exact(64).expect("released credits");
            }
            drop(working);
            assert_eq!(grant.charged_bytes(), 0);
        }
        assert_eq!(pool.reserved(), 0);
    }
}

/// Retires the handoff directory with its allocation. Streaming consumers
/// have already released each payload and pass zero remaining bytes.
pub(super) fn release_rider_list<T>(
    chunks: Vec<T>,
    payload: usize,
    ingest: Option<&IngestReservationPool>,
) {
    let bytes = payload.saturating_add(chunks.capacity() * size_of::<T>());
    drop(chunks);
    if let Some(pool) = ingest {
        pool.release(bytes);
    }
}

/// Releases ingest reservations for drained `rider_chunks` and
/// `distinct_chunks`.
fn release_partition_source_chunks<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ingest_res: Option<&IngestReservationPool>,
) {
    let freed: usize = rider_chunks
        .iter()
        .map(RiderChunk::allocated_bytes)
        .sum::<usize>()
        .saturating_add(
            distinct_chunks
                .iter()
                .map(|(_, c)| c.allocated_bytes())
                .sum(),
        );
    drop(distinct_chunks);
    release_rider_list(rider_chunks, freed, ingest_res);
}

/// Merges one radix partition's rider chunks and co-routed `COUNT(DISTINCT)`
/// pair chunks, probing directly when the estimated table fits the owner share.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
pub(super) fn merge_partition<K: MergeGroupKey>(
    scratch: &mut GroupFoldScratch<K>,
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
) -> DataFusionResult<MergedPartition<K>> {
    merge_partition_impl(rider_chunks, distinct_chunks, ctx, None, None, scratch)
}

/// Merges one radix partition with an explicit `direct_threshold` so unit tests
/// can deterministically exercise the radix sub-bucket path.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
#[cfg(test)]
pub(crate) fn merge_partition_with_threshold<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: usize,
) -> DataFusionResult<MergedPartition<K>> {
    let mut scratch = GroupFoldScratch::new(&distinct_chunks, ctx.owner_share);
    merge_partition_impl(
        rider_chunks,
        distinct_chunks,
        ctx,
        Some(direct_threshold),
        None,
        &mut scratch,
    )
}

/// Test-only entry point allowing unit tests to override both
/// `direct_threshold` and `parallel_threshold` so the parallel radix sub-bucket
/// merge path can be exercised with small deterministic fixtures.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
#[cfg(test)]
pub(crate) fn merge_partition_with_thresholds<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: usize,
    parallel_threshold: usize,
) -> DataFusionResult<MergedPartition<K>> {
    let mut scratch = GroupFoldScratch::new(&distinct_chunks, ctx.owner_share);
    merge_partition_impl(
        rider_chunks,
        distinct_chunks,
        ctx,
        Some(direct_threshold),
        Some(parallel_threshold),
        &mut scratch,
    )
}

/// Charges the complete fitting owner table before allocating any of its columns.
///
/// # Errors
///
/// Returns a resource error when the owner cannot reserve the table.
fn admitted_table<K: MergeGroupKey>(
    capacity: usize,
    ctx: &PartitionMergeContext<'_>,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<MergeTable<K>> {
    let partial = ctx.mode.is_partial();
    tracked.sync_exact(MergeTable::<K>::estimate_capacity_bytes(
        capacity,
        ctx.rider_kinds.len(),
        ctx.num_distincts,
        partial,
    ))?;
    Ok(MergeTable::with_capacity(
        capacity,
        ctx.rider_kinds,
        ctx.num_distincts,
        partial,
    ))
}

include!("partition_merge.rs");

#[cfg(test)]
mod tests;
