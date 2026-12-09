//! Cache-aware radix merge stage, memory-tracked reservations, and shared
//! group-key / rider-accumulator types for `oracle/fused/` grouped
//! `COUNT(DISTINCT)` + ordinary aggregate execution.
//!
//! Each radix partition `p ∈ 0..NUM_PARTITIONS` holds both rider rows and
//! co-routed `COUNT(DISTINCT)` pair chunks keyed by the same group hash.
//! Small partitions (`<= MERGE_DIRECT_THRESHOLD` rows) probe directly into one
//! L2-resident [`table::MergeTable`]; larger partitions scatter into
//! power-of-two L2-resident radix sub-buckets via [`radix`] while stream-freeing
//! drained ingest chunks so peak memory stays bounded under [`TrackedReservation`].

pub(crate) mod radix;
pub(crate) mod table;

use std::cmp::Ordering;
use std::sync::{Arc, Mutex};

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};

use crate::oracle::fused::distinct::{
    DISTINCT_PARTITIONS, DistinctPartitionChunks, DistinctScalar,
};
use crate::oracle::fused::memory::MEMORY_SYNC_GRANULARITY;
use crate::oracle::fused::spec::AggregateOutputMode;

use self::radix::scatter_partition_into_buckets;
use self::table::MergeTable;

/// Number of ingest radix partitions shared by rider rows and `COUNT(DISTINCT)`
/// pair streams.
pub(crate) const NUM_PARTITIONS: usize = DISTINCT_PARTITIONS;

/// Maximum total rows in a merge partition for direct probing before splitting
/// into L2-resident radix sub-buckets.
pub(crate) const MERGE_DIRECT_THRESHOLD: usize = 32_768;

/// Sub-bucket fanout for narrow rider payloads (`<= 2` riders).
pub(crate) const MERGE_SUB_BUCKETS_NARROW: usize = 64;

/// Sub-bucket fanout for wider rider payloads (`> 2` riders).
pub(crate) const MERGE_SUB_BUCKETS_WIDE: usize = 32;

/// Bit shift past ingest's `NUM_PARTITIONS` radix bits (`log2(32) = 5`).
pub(crate) const MERGE_RADIX_SHIFT: u32 = NUM_PARTITIONS.trailing_zeros();

/// Fixed seed shared across hashers so identical keys always route to the same
/// radix partition and sub-bucket.
pub(crate) const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` keys.
pub(crate) const NULL_KEY_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// SplitMix64 avalanche finalizer for fast, well-distributed integer hashing.
#[inline]
#[must_use]
pub(crate) const fn mix_u64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Rotates a 64-bit key/pair hash before probing [`datafusion::physical_expr_common::binary_view_map::FlatTagTable`]
/// so low radix-partition bits do not bias table tag/bucket selection.
#[inline]
#[must_use]
pub(crate) const fn table_hash(h: u64) -> u64 {
    h.rotate_right(13)
}

/// Tracks partition or operator heap usage and syncs against a DataFusion
/// [`MemoryReservation`] at [`MEMORY_SYNC_GRANULARITY`], releasing all bytes
/// automatically on drop.
pub(crate) struct TrackedReservation {
    /// Underlying DataFusion pool reservation released on drop.
    reservation: MemoryReservation,
    /// Bytes currently reserved against [`Self::reservation`].
    reserved: usize,
}

impl TrackedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Returns the number of bytes currently reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    /// Syncs `current_bytes` against the pool on the first non-zero allocation
    /// or whenever the delta reaches [`MEMORY_SYNC_GRANULARITY`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the growth delta.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            if self.reserved == 0 || delta >= MEMORY_SYNC_GRANULARITY {
                self.reservation.try_grow(delta)?;
                self.reserved = current_bytes;
            }
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Forces an exact sync to `current_bytes` (used at stage boundaries and
    /// cleanup).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit `current_bytes`.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            self.reservation.try_grow(current_bytes - self.reserved)?;
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            self.reservation.shrink(self.reserved - current_bytes);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub(crate) fn shrink_up_to(&mut self, bytes: usize) -> usize {
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            self.reservation.shrink(delta);
            self.reserved -= delta;
        }
        delta
    }
}

/// Thread-safe holder for ingest [`TrackedReservation`]s that shrinks
/// incrementally as the merge stage drains and drops ingest chunks.
pub(crate) struct IngestReservationPool {
    /// Per-worker ingest reservations awaiting release.
    reservations: Mutex<Vec<TrackedReservation>>,
}

impl IngestReservationPool {
    /// Creates a new [`IngestReservationPool`] owning all ingest reservations.
    #[must_use]
    pub(crate) fn new(reservations: Vec<TrackedReservation>) -> Self {
        Self {
            reservations: Mutex::new(reservations),
        }
    }

    /// Releases up to `bytes` from the remaining ingest reservations as the
    /// merge stage stream-frees drained chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Ok(mut guard) = self.reservations.lock() {
            for res in guard.iter_mut() {
                if bytes == 0 {
                    break;
                }
                bytes -= res.shrink_up_to(bytes);
            }
        }
    }
}

/// Borrowed reservation provenance for radix repartitioning.
///
/// Releases drained ingest chunks against [`Self::ingest_res`] when present, or
/// subtracts local retained bytes from [`Self::base_bytes`] otherwise.
pub(crate) struct ScatterAccounting<'a> {
    /// Live merge-stage reservation receiving bucket growth/shrink syncs.
    pub(crate) tracked: &'a mut TrackedReservation,
    /// Retained local bytes held outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// Optional ingest reservation pool drained as ingest chunks are freed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
}

impl ScatterAccounting<'_> {
    /// Accounts for `freed` bytes from a drained input chunk.
    #[inline]
    pub(crate) fn release_drained(&mut self, freed: usize) {
        if let Some(ingest) = self.ingest_res {
            ingest.release(freed);
        } else {
            self.base_bytes = self.base_bytes.saturating_sub(freed);
        }
    }

    /// Syncs `self.base_bytes + active_bytes` against [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync(self.base_bytes.saturating_add(active_bytes))
    }

    /// Forces an exact sync of `self.base_bytes + active_bytes` against
    /// [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_exact_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync_exact(self.base_bytes.saturating_add(active_bytes))
    }
}

/// Power-of-two radix bit-slice specification shared by merge sub-bucketing and
/// `COUNT(DISTINCT)` repartitioning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RadixSplitSpec {
    /// Number of destination buckets (must be a power of two).
    pub(crate) num_buckets: usize,
    /// Right-shift applied to the 64-bit group hash before masking.
    pub(crate) shift: u32,
}

impl RadixSplitSpec {
    /// Computes the destination bucket index `0..self.num_buckets` for `hash`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `self.num_buckets` is not a power of two.
    #[inline]
    #[must_use]
    pub(crate) fn bucket_for_hash(self, hash: u64) -> usize {
        debug_assert!(self.num_buckets.is_power_of_two());
        let mask = (self.num_buckets - 1) as u64;
        usize::try_from((hash >> self.shift) & mask).expect("bucket index fits in usize")
    }
}

/// Compact 16-byte copyable byte-slice reference stored inside a [`ByteArena`]
/// with a precomputed 64-bit hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArenaStr {
    /// Byte offset into the owning [`ByteArena`].
    pub(crate) offset: u32,
    /// Byte length inside the owning [`ByteArena`].
    pub(crate) len: u32,
    /// Precomputed 64-bit hash of the byte slice.
    pub(crate) hash: u64,
}

impl ArenaStr {
    /// Zero placeholder value for safe stack-buffer initialization.
    pub(crate) const ZERO: Self = Self {
        offset: 0,
        len: 0,
        hash: 0,
    };
}

/// Contiguous, safe, append-only byte arena backing [`ArenaStr`] group keys and
/// string/binary `COUNT(DISTINCT)` values.
#[derive(Debug, Default)]
pub(crate) struct ByteArena {
    /// Contiguous byte buffer.
    bytes: Vec<u8>,
}

impl ByteArena {
    /// Creates an empty [`ByteArena`].
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// Appends `slice` into the arena and returns its compact [`ArenaStr`]
    /// handle with a precomputed 64-bit hash.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// arena byte offsets or slice lengths exceed `u32::MAX`.
    pub(crate) fn push_bytes(
        &mut self,
        slice: &[u8],
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<ArenaStr> {
        let offset = u32::try_from(self.bytes.len()).map_err(|_| {
            datafusion::error::DataFusionError::ResourcesExhausted(
                "fused distinct byte arena offset exceeded u32::MAX".to_owned(),
            )
        })?;
        let len = u32::try_from(slice.len()).map_err(|_| {
            datafusion::error::DataFusionError::ResourcesExhausted(
                "fused distinct byte slice length exceeded u32::MAX".to_owned(),
            )
        })?;
        self.bytes.extend_from_slice(slice);
        let hash = hasher.hash_bytes(slice);
        Ok(ArenaStr { offset, len, hash })
    }

    /// Returns the borrowed byte slice referenced by `handle`.
    #[inline]
    #[must_use]
    pub(crate) fn as_bytes(&self, handle: ArenaStr) -> &[u8] {
        let start = handle.offset as usize;
        let end = start + handle.len as usize;
        &self.bytes[start..end]
    }

    /// Returns `true` when `a` and `b` reference identical byte sequences.
    #[inline]
    #[must_use]
    pub(crate) fn eq_str(&self, a: ArenaStr, b: ArenaStr) -> bool {
        a.hash == b.hash && a.len == b.len && self.as_bytes(a) == self.as_bytes(b)
    }

    /// Returns total heap bytes allocated by this arena.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.bytes.capacity()
    }
}

/// Group-key contract shared by `oracle/fused/distinct.rs` and
/// `oracle/fused/merge/`.
pub(crate) trait MergeGroupKey: Copy + Send + Sync + 'static {
    /// Whether hash tables should store a side `u64` hash for `Self`.
    const STORES_HASH: bool = false;

    /// Zero placeholder value for safe stack-buffer initialization.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    fn hash_key(self, arena: &ByteArena, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same SQL group key
    /// (treating `NULL == NULL` for grouping).
    fn eq_key(self, other: Self, arena: &ByteArena) -> bool;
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
}

/// Typed copyable group key supporting global (`Empty`), signed/unsigned
/// integer, and arena-backed string/binary group columns (including SQL `NULL`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum FusedGroupKey {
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
}

/// Ordinary aggregate rider descriptor co-occurring with `COUNT(DISTINCT)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RiderKind {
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
    /// `MIN(col)` over UTF-8 or binary string types.
    MinBytes {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
    /// `MAX(col)` over UTF-8 or binary string types.
    MaxBytes {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
}

/// Per-group accumulator state for one ordinary rider aggregate (`SUM`, `COUNT`,
/// `AVG`, `MIN`, `MAX`).
#[derive(Debug, Clone)]
pub(crate) enum RiderState {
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
    /// Lexicographic byte-slice `MIN` accumulator.
    MinBytes(Option<Vec<u8>>),
    /// Lexicographic byte-slice `MAX` accumulator.
    MaxBytes(Option<Vec<u8>>),
}

impl RiderState {
    /// Creates an initial empty accumulator state for `kind`.
    #[must_use]
    pub(crate) fn for_kind(kind: &RiderKind) -> Self {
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
            RiderKind::MinBytes { .. } => Self::MinBytes(None),
            RiderKind::MaxBytes { .. } => Self::MaxBytes(None),
        }
    }

    /// Merges `other` into `self` for combining per-row, per-partition, or
    /// `Partial -> Final` rider states.
    pub(crate) fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Count(dst), Self::Count(src)) => {
                *dst = dst.wrapping_add(*src);
            }
            (
                Self::SumI64 { sum, has_value },
                Self::SumI64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum = sum.wrapping_add(*s_sum);
                    *has_value = true;
                }
            }
            (
                Self::SumU64 { sum, has_value },
                Self::SumU64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum = sum.wrapping_add(*s_sum);
                    *has_value = true;
                }
            }
            (
                Self::SumF64 { sum, has_value },
                Self::SumF64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum += *s_sum;
                    *has_value = true;
                }
            }
            (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: s_sum,
                    count: s_count,
                },
            ) => {
                if *s_count > 0 {
                    *sum += *s_sum;
                    *count = count.saturating_add(*s_count);
                }
            }
            (
                Self::MinI64 { value, has_value },
                Self::MinI64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val < *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxI64 { value, has_value },
                Self::MaxI64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val > *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MinU64 { value, has_value },
                Self::MinU64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val < *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxU64 { value, has_value },
                Self::MaxU64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val > *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MinF64 { value, has_value },
                Self::MinF64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || s_val.total_cmp(value) == Ordering::Less {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxF64 { value, has_value },
                Self::MaxF64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || s_val.total_cmp(value) == Ordering::Greater {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (Self::MinBytes(dst), Self::MinBytes(Some(src))) => match dst {
                Some(cur) if src.as_slice() < cur.as_slice() => {
                    cur.clear();
                    cur.extend_from_slice(src);
                }
                None => *dst = Some(src.clone()),
                Some(_) => {}
            },
            (Self::MaxBytes(dst), Self::MaxBytes(Some(src))) => match dst {
                Some(cur) if src.as_slice() > cur.as_slice() => {
                    cur.clear();
                    cur.extend_from_slice(src);
                }
                None => *dst = Some(src.clone()),
                Some(_) => {}
            },
            _ => {}
        }
    }

    /// Estimates extra heap bytes owned by variable-length `MIN`/`MAX` byte
    /// buffers beyond `size_of::<Self>()`.
    #[inline]
    #[must_use]
    pub(crate) fn extra_heap_bytes(&self) -> usize {
        match self {
            Self::MinBytes(Some(v)) | Self::MaxBytes(Some(v)) => v.capacity(),
            _ => 0,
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
}

impl<K: MergeGroupKey> RiderChunk<K> {
    /// Creates an empty [`RiderChunk`] for `num_riders` rider aggregates.
    #[must_use]
    pub(crate) const fn new(num_riders: usize) -> Self {
        Self {
            keys: Vec::new(),
            riders: Vec::new(),
            num_riders,
        }
    }

    /// Creates an empty [`RiderChunk`] pre-sized for `cap` rows.
    #[must_use]
    pub(crate) fn with_capacity(cap: usize, num_riders: usize) -> Self {
        Self {
            keys: Vec::with_capacity(cap),
            riders: Vec::with_capacity(cap.saturating_mul(num_riders)),
            num_riders,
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

    /// Estimates heap bytes retained by this chunk.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let extra: usize = self.riders.iter().map(RiderState::extra_heap_bytes).sum();
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(extra)
    }
}

/// One merged group produced by [`merge_partition`] containing its exact
/// `COUNT(DISTINCT)` counts (or deduplicated values in `Partial` mode) and
/// merged rider accumulator states.
#[derive(Debug, Clone)]
pub(crate) struct MergedGroup<K: MergeGroupKey> {
    /// Group key.
    pub(crate) key: K,
    /// Exact per-distinct-aggregate unique counts (`Single`/`Final` mode).
    pub(crate) distinct_counts: Vec<u64>,
    /// Deduplicated per-distinct-aggregate non-null values (`Partial` mode).
    pub(crate) distinct_values: Vec<Vec<DistinctScalar>>,
    /// Merged rider accumulator states matching `rider_kinds`.
    pub(crate) riders: Vec<RiderState>,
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
        let rider_extra: usize = self.riders.iter().map(RiderState::extra_heap_bytes).sum();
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
            .saturating_add(rider_extra)
    }
}

/// Estimates total heap bytes retained by a slice of [`MergedGroup`]s.
#[must_use]
pub(crate) fn merged_groups_bytes<K: MergeGroupKey>(groups: &[MergedGroup<K>]) -> usize {
    groups.iter().map(MergedGroup::allocated_bytes).sum()
}

/// Merged partition output paired with its live [`TrackedReservation`],
/// ensuring returned groups remain governed by the query memory pool until
/// consumed or dropped.
pub(crate) struct MergedPartition<K: MergeGroupKey> {
    /// Merged groups produced for this partition.
    pub(crate) groups: Vec<MergedGroup<K>>,
    /// Live query-pool reservation covering [`Self::groups`] until drop.
    reservation: TrackedReservation,
}

impl<K: MergeGroupKey> std::fmt::Debug for MergedPartition<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergedPartition")
            .field("groups_len", &self.groups.len())
            .field("reserved_bytes", &self.reservation.reserved_bytes())
            .finish()
    }
}

impl<K: MergeGroupKey> MergedPartition<K> {
    /// Splits this merged partition into its groups and live reservation so
    /// callers can retain memory governance through final output emission.
    #[must_use]
    pub(crate) fn into_parts(self) -> (Vec<MergedGroup<K>>, TrackedReservation) {
        (self.groups, self.reservation)
    }

    /// Returns bytes currently reserved for this partition's live groups.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reservation.reserved_bytes()
    }
}

/// Shared immutable context for merging one radix partition.
pub(crate) struct PartitionMergeContext<'a> {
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
}

/// Merges one radix partition's rider chunks and co-routed `COUNT(DISTINCT)`
/// pair chunks using [`MERGE_DIRECT_THRESHOLD`] to choose between direct
/// probing and L2-resident radix sub-bucketing.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
pub(crate) fn merge_partition<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
) -> DataFusionResult<MergedPartition<K>> {
    merge_partition_with_threshold(rider_chunks, distinct_chunks, ctx, MERGE_DIRECT_THRESHOLD)
}

/// Merges one radix partition with an explicit `direct_threshold` so unit tests
/// can deterministically exercise the radix sub-bucket path.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
pub(crate) fn merge_partition_with_threshold<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: usize,
) -> DataFusionResult<MergedPartition<K>> {
    let total_rows: usize = rider_chunks.iter().map(RiderChunk::len).sum();
    let total_pairs: usize = distinct_chunks.iter().map(|(_, c)| c.total_pairs()).sum();
    let mut tracked = TrackedReservation::new("FusedDistinct::merge_partition", ctx.memory_pool);
    if total_rows == 0 && total_pairs == 0 {
        return Ok(MergedPartition {
            groups: Vec::new(),
            reservation: tracked,
        });
    }

    let collect_values = ctx.mode.is_partial();

    if total_rows <= direct_threshold {
        let init_cap = total_rows.min(16_384);
        let est_bytes = MergeTable::<K>::estimate_capacity_bytes(
            init_cap,
            ctx.rider_kinds.len(),
            ctx.num_distincts,
            collect_values,
        );
        tracked.sync_exact(est_bytes)?;

        let mut table =
            MergeTable::with_capacity(init_cap, ctx.rider_kinds, ctx.num_distincts, collect_values);
        let mut prev_alloc = table.allocated_bytes();
        tracked.sync_exact(prev_alloc)?;

        for chunk in rider_chunks {
            let freed = chunk.allocated_bytes();
            table.merge_rider_chunk(&chunk, ctx, &mut tracked, 0, &mut prev_alloc)?;
            drop(chunk);
            if let Some(ingest) = ctx.ingest_res {
                ingest.release(freed);
            }
        }

        apply_distinct_chunks(&mut table, distinct_chunks, ctx, &mut tracked, 0)?;
        let out = table.drain_groups();
        drop(table);
        tracked.sync_exact(merged_groups_bytes(&out))?;
        return Ok(MergedPartition {
            groups: out,
            reservation: tracked,
        });
    }

    // High-cardinality path: scatter rider rows and co-routed distinct pairs
    // into L2-resident radix sub-buckets by the next group-hash bits.
    let num_buckets = if ctx.rider_kinds.len() <= 2 {
        MERGE_SUB_BUCKETS_NARROW
    } else {
        MERGE_SUB_BUCKETS_WIDE
    };
    let spec = RadixSplitSpec {
        num_buckets,
        shift: MERGE_RADIX_SHIFT,
    };
    let mut accounting = ScatterAccounting {
        tracked: &mut tracked,
        base_bytes: 0,
        ingest_res: ctx.ingest_res,
    };
    let mut buckets = scatter_partition_into_buckets(
        rider_chunks,
        distinct_chunks,
        ctx.rider_kinds.len(),
        spec,
        ctx.arena,
        ctx.hasher,
        &mut accounting,
    )?;

    let mut remaining_bucket_bytes: usize = buckets
        .iter()
        .map(radix::RadixBucket::allocated_bytes)
        .sum();
    tracked.sync_exact(remaining_bucket_bytes)?;

    let mut table = MergeTable::new(ctx.rider_kinds, ctx.num_distincts, collect_values);
    let mut all_groups = Vec::new();
    let mut all_groups_bytes = 0usize;
    for bucket in buckets.drain(..) {
        let bucket_bytes = bucket.allocated_bytes();
        if bucket.is_empty() {
            remaining_bucket_bytes = remaining_bucket_bytes.saturating_sub(bucket_bytes);
            continue;
        }
        table.clear();
        let mut prev_alloc = table.allocated_bytes();
        let base_bytes = remaining_bucket_bytes.saturating_add(all_groups_bytes);
        tracked.sync(base_bytes.saturating_add(prev_alloc))?;

        table.merge_rider_chunk(
            &bucket.riders,
            ctx,
            &mut tracked,
            base_bytes,
            &mut prev_alloc,
        )?;
        let bucket_distincts: Vec<(usize, DistinctPartitionChunks<K>)> = bucket
            .distinct
            .into_iter()
            .map(|(agg_idx, chunks, _)| (agg_idx, chunks))
            .collect();
        apply_distinct_chunks(&mut table, bucket_distincts, ctx, &mut tracked, base_bytes)?;
        let drained = table.drain_groups();
        all_groups_bytes = all_groups_bytes.saturating_add(merged_groups_bytes(&drained));
        all_groups.extend(drained);
        remaining_bucket_bytes = remaining_bucket_bytes.saturating_sub(bucket_bytes);
        tracked.sync(
            remaining_bucket_bytes
                .saturating_add(all_groups_bytes)
                .saturating_add(table.allocated_bytes()),
        )?;
    }
    drop(table);
    tracked.sync_exact(merged_groups_bytes(&all_groups))?;
    Ok(MergedPartition {
        groups: all_groups,
        reservation: tracked,
    })
}

/// Deduplicates each distinct aggregate's chunks and records either exact counts
/// (`Single`/`Final`) or unique values (`Partial`) into `table`.
fn apply_distinct_chunks<K: MergeGroupKey>(
    table: &mut MergeTable<K>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
) -> DataFusionResult<()> {
    let mut prev_alloc = table.allocated_bytes();
    for (distinct_idx, chunks) in distinct_chunks {
        if ctx.mode.is_partial() {
            chunks.dedup_values(
                ctx.arena,
                ctx.hasher,
                ctx.memory_pool,
                ctx.ingest_res,
                |group_key, val| {
                    let h = group_key.hash_key(ctx.arena, ctx.hasher);
                    let (slot, _) =
                        table.probe_or_insert(group_key, h, ctx.rider_kinds, ctx.arena, ctx.hasher);
                    table.add_distinct_value(slot, distinct_idx, val);
                    let cur = table.allocated_bytes();
                    if cur > prev_alloc {
                        prev_alloc = cur;
                        tracked.sync(base_bytes.saturating_add(cur))?;
                    }
                    Ok(())
                },
            )?;
        } else {
            chunks.dedup_counts(
                ctx.arena,
                ctx.hasher,
                ctx.memory_pool,
                ctx.ingest_res,
                |group_key, delta| {
                    let h = group_key.hash_key(ctx.arena, ctx.hasher);
                    let (slot, _) =
                        table.probe_or_insert(group_key, h, ctx.rider_kinds, ctx.arena, ctx.hasher);
                    table.add_distinct_count(slot, distinct_idx, delta);
                    let cur = table.allocated_bytes();
                    if cur > prev_alloc {
                        prev_alloc = cur;
                        tracked.sync(base_bytes.saturating_add(cur))?;
                    }
                    Ok(())
                },
            )?;
        }
    }
    Ok(())
}
