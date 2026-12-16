//! Shared bounded byte-arena helpers and rider/Top-K specification types for
//! `oracle/fused/` execution.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};

pub(crate) use crate::oracle::memory::{REGION_MIN, RegionDepot};

/// Fixed seed shared across hashers so identical keys always route to the same
/// partition and sub-bucket.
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

/// Compares `a` and `b` handles by string bytes? Kept only as `ByteArena`.
pub struct ByteArena {
    /// Starting arena id owned by `buffers[0]`.
    base_id: u32,
    /// Contiguous byte buffers (`len == 1` per worker during ingest).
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
            base_id: worker_id,
            buffers: vec![Vec::new()],
            depot,
        }
    }

    /// Appends `slice` into the active buffer using a precomputed 64-bit `hash`
    /// and returns its compact [`ArenaStr`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the extent overflows
    /// `usize`/`u64` or if `slice.len()` exceeds `u32::MAX`.
    pub(crate) fn push_bytes_with_hash(
        &mut self,
        slice: &[u8],
        hash: u64,
    ) -> DataFusionResult<ArenaStr> {
        let buf = &mut self.buffers[0];
        let end = buf.len().checked_add(slice.len()).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "fused byte arena extent exceeded usize::MAX".to_owned(),
            )
        })?;
        let offset = u64::try_from(buf.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused byte arena offset exceeded u64::MAX".to_owned(),
            )
        })?;
        let _ = u64::try_from(end).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused byte arena extent exceeded u64::MAX".to_owned(),
            )
        })?;
        let len = u32::try_from(slice.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused byte slice length exceeded u32::MAX".to_owned(),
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
    /// Returns [`DataFusionError::ResourcesExhausted`] on arena extent overflow.
    pub fn push_bytes(
        &mut self,
        slice: &[u8],
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<ArenaStr> {
        let hash = hasher.hash_bytes(slice);
        self.push_bytes_with_hash(slice, hash)
    }

    /// Returns the borrowed byte slice referenced by `handle`.
    ///
    /// # Panics
    ///
    /// Panics if `handle.offset` cannot fit in `usize` on the target platform.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self, handle: ArenaStr) -> &[u8] {
        let buf_idx = handle.arena_id.wrapping_sub(self.base_id) as usize;
        let start = usize::try_from(handle.offset).expect("arena offset fits in usize");
        let end = start + handle.len as usize;
        &self.buffers[buf_idx][start..end]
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

/// Target aggregate column driving primary ordering in [`DistinctTopKSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctTopKOrderBy {
    /// Order by `distinct_counts[idx]` (`COUNT(DISTINCT col)`).
    DistinctCount(usize),
    /// Order by finalized `riders[idx]` (`COUNT(*)`, `COUNT(col)`, `SUM`, `AVG`, `MIN`, `MAX`).
    Rider(usize),
}

/// Bounded Top-K ordering specification pushed into fused `COUNT(DISTINCT)` +
/// rider execution (`Single`/`Final` mode only; never applied in `Partial` mode).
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
    /// Returns the total heap retention count `limit + offset` (saturated).
    #[inline]
    #[must_use]
    pub(crate) const fn keep_count(self) -> usize {
        self.limit.saturating_add(self.offset)
    }
}
