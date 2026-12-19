//! Shared runtime hash-partition planning and radix sub-split routing for
//! Bifrost's local OLAP aggregation engines (`vortex_engine` and `fused`).
//!
//! Replaces compile-time fixed partition counts and fixed record-count scatter
//! blocks with byte-derived partition fanout (`8..=2,048` partitions,
//! `3..=11` radix bits) and byte-derived scatter block sizing (`32 KiB` target
//! blocks, halved down to `8 KiB` when partition chains hold fewer than 6 full
//! blocks).

use std::sync::OnceLock;

/// Reference L2 cache size (`2 MiB`) used when host cache topology is unavailable.
const REFERENCE_L2_BYTES: u64 = 2 << 20;

/// Minimum host L2 cache floor (`64 KiB`) used when deriving [`t1_default_bytes`].
const MIN_HOST_L2_BYTES: u64 = 64 << 10;

/// Upper bound (`2^40`) on estimated group counts considered by [`t1_open_bytes_with_default`].
const MAX_T1_GROUPS_BOUND: u64 = 1u64 << 40;

/// Reference phase-1 hash table footprint (`512 KiB`) used as the fallback
/// default and upper fit preference in [`t1_open_bytes_with_default`].
pub const T1_DEFAULT_BYTES: u64 = 512 << 10;

/// Parses a cache size string such as `"1024K"` or `"2M"` into bytes.
fn parse_cache_size_bytes(raw: &str) -> Option<u64> {
    let split = raw
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len();
    let (num, unit) = raw.split_at(split);
    let n: u64 = num.parse().ok()?;
    match unit {
        "K" | "k" => n.checked_shl(10),
        "M" | "m" => n.checked_shl(20),
        "" => Some(n),
        _ => None,
    }
}

/// Reads cpu0's first non-instruction cache at `level` in bytes from sysfs,
/// or `None` when the topology files are unavailable.
fn host_cache_bytes(level: u32) -> Option<u64> {
    for index in 0..8 {
        let dir = format!("/sys/devices/system/cpu/cpu0/cache/index{index}");
        let Ok(found) = std::fs::read_to_string(format!("{dir}/level")) else {
            break;
        };
        if found.trim().parse::<u32>().ok() != Some(level)
            || std::fs::read_to_string(format!("{dir}/type"))
                .is_ok_and(|t| t.trim() == "Instruction")
        {
            continue;
        }
        if let Ok(size) = std::fs::read_to_string(format!("{dir}/size"))
            && let Some(bytes) = parse_cache_size_bytes(size.trim())
            && bytes > 0
        {
            return Some(bytes);
        }
    }
    None
}

/// Reads the host CPU's L1 data-cache size in bytes once per process, or
/// `None` when topology files are unavailable.
#[must_use]
pub fn host_l1d_bytes() -> Option<u64> {
    static L1D_BYTES: OnceLock<Option<u64>> = OnceLock::new();
    *L1D_BYTES.get_or_init(|| host_cache_bytes(1))
}

/// Reads the host CPU's L2 cache size in bytes once per process, falling back
/// to [`REFERENCE_L2_BYTES`] (`2 MiB`) when topology files are unavailable.
#[must_use]
pub fn host_l2_bytes() -> u64 {
    static L2_BYTES: OnceLock<u64> = OnceLock::new();
    *L2_BYTES.get_or_init(|| host_cache_bytes(2).unwrap_or(REFERENCE_L2_BYTES))
}

/// Counts CPU indices in a sysfs list such as `"0,2"` or `"0-1"`.
fn parse_cpu_list_count(raw: &str) -> Option<u32> {
    let mut total = 0_u32;
    for part in raw.split(',') {
        total = total.checked_add(match part.split_once('-') {
            Some((a, b)) => {
                let lo: u32 = a.trim().parse().ok()?;
                let hi: u32 = b.trim().parse().ok()?;
                hi.checked_sub(lo)?.checked_add(1)?
            }
            None => 1,
        })?;
    }
    (total > 0).then_some(total)
}

/// Reads cpu0's SMT sibling count once per process, falling back to `1`.
#[must_use]
pub fn host_smt_siblings() -> u32 {
    static SMT: OnceLock<u32> = OnceLock::new();
    *SMT.get_or_init(|| {
        std::fs::read_to_string("/sys/devices/system/cpu/cpu0/topology/thread_siblings_list")
            .ok()
            .and_then(|s| parse_cpu_list_count(s.trim()))
            .unwrap_or(1)
    })
}

/// Derives the default phase-1 opening byte budget from host L2 cache size:
/// `floor_pow2(max(host_l2_bytes(), 64 KiB) / 4)`.
#[must_use]
pub fn t1_default_bytes() -> u64 {
    let quarter = host_l2_bytes().max(MIN_HOST_L2_BYTES) / 4;
    1u64 << quarter.ilog2()
}

/// Computes the preferred phase-1 table opening byte budget for `groups`
/// estimated groups of `record_bytes` width given a host default `default_bytes`.
///
/// Returns `default_bytes` when `record_bytes == 0`, `groups == 0`,
/// `groups > 2^40`, or `groups == default_bytes / record_bytes` (the unknown-bound
/// sentinel). Otherwise computes `fit = ceil_pow2(2 * groups) * record_bytes`
/// and uses `fit` when `default_bytes < fit <= max(default_bytes, 512 KiB)`.
#[inline]
#[must_use]
pub const fn t1_open_bytes_with_default(default_bytes: u64, groups: u64, record_bytes: u64) -> u64 {
    if record_bytes == 0
        || groups == default_bytes / record_bytes
        || groups == 0
        || groups > MAX_T1_GROUPS_BOUND
    {
        return default_bytes;
    }
    let doubled = groups.saturating_mul(2);
    let fit = match doubled.checked_next_power_of_two() {
        Some(slots) => slots.saturating_mul(record_bytes),
        None => u64::MAX,
    };
    let upper = if default_bytes > T1_DEFAULT_BYTES {
        default_bytes
    } else {
        T1_DEFAULT_BYTES
    };
    if fit > default_bytes && fit <= upper {
        fit
    } else {
        default_bytes
    }
}

/// Computes the preferred phase-1 table opening byte budget using the detected
/// host [`t1_default_bytes`].
#[inline]
#[must_use]
pub fn t1_open_bytes(groups: u64, record_bytes: u64) -> u64 {
    t1_open_bytes_with_default(t1_default_bytes(), groups, record_bytes)
}

/// Target L2-resident byte slice per phase-1 partition (`512 KiB`).
pub const PARTITION_SLICE_BYTES: u64 = 512 << 10;

/// Minimum runtime partition bit width (`2^3 = 8` partitions).
pub(crate) const PARTITION_MIN_BITS: u8 = 3;

/// Default runtime partition bit width when no row estimate is available
/// (`2^4 = 16` partitions).
pub(crate) const PARTITION_DEFAULT_BITS: u8 = 4;

/// Minimum opened partition bit width when execution width is at least
/// [`PARTITION_WIDE_WIDTH`] (`2^6 = 64` partitions).
pub(crate) const PARTITION_WIDE_MIN_BITS: u8 = 6;

/// Worker/output-partition width threshold at which [`opened_bits`] enforces
/// [`PARTITION_WIDE_MIN_BITS`] so every worker has sufficient merge work.
pub(crate) const PARTITION_WIDE_WIDTH: usize = 8;

/// Maximum runtime partition bit width (`2^11 = 2,048` partitions).
pub(crate) const PARTITION_MAX_BITS: u8 = 11;

/// Expected load-factor divisor (`2` = 50% load factor) used by [`fit_bits`]
/// when sizing per-partition merge tables inside a shared memory region.
pub(crate) const PARTITION_FIT_FACTOR: u64 = 2;

/// Target byte size of one full scatter block (`32 KiB`).
pub(crate) const SCATTER_BLOCK_BYTES: usize = 32 << 10;

/// Minimum number of full blocks per partition chain before blocks use the full
/// [`SCATTER_BLOCK_BYTES`] size rather than halved blocks.
pub(crate) const SCATTER_BLOCK_FULL_CHAIN: usize = 6;

/// Minimum halved scatter block byte size (`8 KiB`); halving stops at this
/// floor so per-block switching overhead does not outweigh partial-block savings.
pub(crate) const SCATTER_BLOCK_HALVED_MIN: usize = 8 << 10;

/// Left-rotation applied before probing `FlatTagTable` to isolate routing bits
/// from H1 bucket-index bits and 7-bit H2 SIMD tags.
pub(crate) const TABLE_HASH_ROTATE_LEFT: u32 = 24;

/// Rotates a 64-bit key/pair hash left by 24 bits before probing
/// [`datafusion::physical_expr_common::binary_view_map::FlatTagTable`].
///
/// Ingest partitioning (`h[0..5]`), level-1 sub-bucketing (`h[5..11]`), and
/// recursive radix splits up to depth 4 (`h[11..29]`) stay strictly inside
/// `h[0..33]`. Rotating left by 24 maps `h[0..33]` into `th[24..57]`, leaving
/// `FlatTagTable`'s 24 low H1 bucket-index bits (`th[0..24] = h[40..64]`) and
/// full 7-bit H2 SIMD tag (`th[57..64] = h[33..40]`) completely independent of
/// all partition and sub-bucket bits.
#[inline]
#[must_use]
pub(crate) const fn table_hash(h: u64) -> u64 {
    h.rotate_left(TABLE_HASH_ROTATE_LEFT)
}

/// Exposes [`table_hash`] for `test-support` verification harnesses.
#[cfg(feature = "test-support")]
#[inline]
#[must_use]
pub const fn table_hash_for_test(h: u64) -> u64 {
    table_hash(h)
}

/// Exclusive upper bound on hash bits consumed by ingest partitioning
/// (`0..opened_bits`) plus recursive sub-split routing (`opened_bits..end`).
///
/// Rotating a 64-bit hash left by [`TABLE_HASH_ROTATE_LEFT`] (`24`) maps all
/// routing bits `0..33` into `th[24..57]`, leaving `FlatTagTable`'s low H1
/// bucket-index bits (`th[0..24]`) and 7-bit H2 SIMD tag (`th[57..64]`)
/// completely independent of partition and sub-split selection.
pub const MAX_ROUTE_BIT_END: u32 = 33;

/// Number of hash bits added per 8-way [`SubSplitFilter`] refinement level.
pub const SUB_SPLIT_STEP_BITS: u32 = 3;

const _: () = {
    const FLAT_TAG_TABLE_H1_BIT_END: u32 = 24;
    const FLAT_TAG_TABLE_H2_BIT_START: u32 = 57;

    assert!(PARTITION_MIN_BITS >= 1);
    assert!(PARTITION_MIN_BITS <= PARTITION_DEFAULT_BITS);
    assert!(PARTITION_DEFAULT_BITS <= PARTITION_WIDE_MIN_BITS);
    assert!(PARTITION_WIDE_MIN_BITS <= PARTITION_MAX_BITS);
    assert!((PARTITION_MAX_BITS as u32) + SUB_SPLIT_STEP_BITS <= MAX_ROUTE_BIT_END);
    assert!(FLAT_TAG_TABLE_H1_BIT_END == 24);
    assert!(TABLE_HASH_ROTATE_LEFT >= FLAT_TAG_TABLE_H1_BIT_END);
    assert!(TABLE_HASH_ROTATE_LEFT + MAX_ROUTE_BIT_END <= FLAT_TAG_TABLE_H2_BIT_START);
    assert!(FLAT_TAG_TABLE_H2_BIT_START < 64);
    assert!(SCATTER_BLOCK_HALVED_MIN > 0);
    assert!(SCATTER_BLOCK_HALVED_MIN <= SCATTER_BLOCK_BYTES);
    assert!(SCATTER_BLOCK_FULL_CHAIN >= 1);
};

/// Clamps a partition bit count into `[PARTITION_MIN_BITS, PARTITION_MAX_BITS]`.
#[inline]
#[must_use]
const fn clamp_partition_bits(bits: u8) -> u8 {
    if bits < PARTITION_MIN_BITS {
        PARTITION_MIN_BITS
    } else if bits > PARTITION_MAX_BITS {
        PARTITION_MAX_BITS
    } else {
        bits
    }
}

/// Computes the planned partition bit width for `estimated_records` records of
/// `record_width` bytes targeting `slice_bytes` per partition.
///
/// Returns [`PARTITION_DEFAULT_BITS`] (`4`, 16 partitions) when
/// `estimated_records == 0`. Uses saturating arithmetic so arbitrary estimates
/// never overflow, and clamps the result to
/// `[PARTITION_MIN_BITS, PARTITION_MAX_BITS]` (`3..=11`, `8..=2,048` partitions).
#[inline]
#[must_use]
pub const fn partition_bits(estimated_records: u64, record_width: u64, slice_bytes: u64) -> u8 {
    if estimated_records == 0 {
        return PARTITION_DEFAULT_BITS;
    }
    let slice = if slice_bytes == 0 { 1 } else { slice_bytes };
    let bytes = estimated_records.saturating_mul(record_width);
    let parts = bytes.div_ceil(slice);
    let mut bits = PARTITION_MIN_BITS;
    while bits < PARTITION_MAX_BITS && (1u64 << bits) < parts {
        bits += 1;
    }
    bits
}

/// Computes the opened partition bit width for execution width `width`.
///
/// Enforces a floor of [`PARTITION_WIDE_MIN_BITS`] (`6`, 64 partitions) when
/// `width >= PARTITION_WIDE_WIDTH` (`8`) so wide parallel merge phases always
/// have enough partitions to distribute across workers. Clamps the result to
/// `[PARTITION_MIN_BITS, PARTITION_MAX_BITS]`.
#[inline]
#[must_use]
pub const fn opened_bits(planned_bits: u8, width: usize) -> u8 {
    let clamped = clamp_partition_bits(planned_bits);
    if width >= PARTITION_WIDE_WIDTH && clamped < PARTITION_WIDE_MIN_BITS {
        PARTITION_WIDE_MIN_BITS
    } else {
        clamped
    }
}

/// Caps partition bits at the largest value `<= bits` (and `>= PARTITION_MIN_BITS`)
/// whose scatter-block footprint (`SCATTER_BLOCK_BYTES << b`) fits alongside a
/// `t1_bytes` pre-aggregation table inside a `share_bytes` memory region.
///
/// Returns `bits` unchanged when `share_bytes == 0` or `bits <= PARTITION_MIN_BITS`.
#[inline]
#[must_use]
pub const fn granted_bits(bits: u8, share_bytes: u64, t1_bytes: u64) -> u8 {
    if share_bytes == 0 || bits <= PARTITION_MIN_BITS {
        return bits;
    }
    let mut b = if bits > PARTITION_MAX_BITS {
        PARTITION_MAX_BITS
    } else {
        bits
    };
    let room = share_bytes.saturating_sub(t1_bytes);
    while b > PARTITION_MIN_BITS && ((SCATTER_BLOCK_BYTES as u64) << b) > room {
        b -= 1;
    }
    b
}

/// Computes the fewest partition bits in `[PARTITION_MIN_BITS, bits]` at which
/// one partition's expected merge table (`(groups >> k).max(1) * 2` power-of-two
/// slots of `record_width` bytes) fits inside `share_bytes`.
///
/// Returns `bits` unchanged when `groups == 0`, `record_width == 0`,
/// `share_bytes == 0`, or `bits <= PARTITION_MIN_BITS`.
#[inline]
#[must_use]
pub const fn fit_bits(bits: u8, groups: u64, record_width: u64, share_bytes: u64) -> u8 {
    if groups == 0 || record_width == 0 || share_bytes == 0 || bits <= PARTITION_MIN_BITS {
        return bits;
    }
    let clamped = if bits > PARTITION_MAX_BITS {
        PARTITION_MAX_BITS
    } else {
        bits
    };
    let mut k = PARTITION_MIN_BITS;
    while k < clamped {
        let per = groups >> k;
        let slots = if per == 0 { 1 } else { per }.saturating_mul(PARTITION_FIT_FACTOR);
        match slots.checked_next_power_of_two() {
            Some(n) if n.saturating_mul(record_width) <= share_bytes => break,
            _ => k += 1,
        }
    }
    k
}

/// Estimates the 8-byte-aligned merge-region footprint required to fold and
/// emit one batch holding `held_bytes` of records of `record_bytes` width.
#[inline]
#[must_use]
pub const fn batch_region_bytes(held_bytes: u64, record_bytes: usize, floor_bytes: u64) -> u64 {
    let rec = if record_bytes == 0 {
        1u64
    } else {
        record_bytes as u64
    };
    let rows = held_bytes.div_ceil(rec);
    let table_bytes = if rows == 0 {
        0
    } else {
        let min_buckets = rows.saturating_mul(4).div_ceil(3);
        let clamped = if min_buckets < 16 { 16 } else { min_buckets };
        let buckets = match clamped.checked_next_power_of_two() {
            Some(b) => b,
            None => u64::MAX / 5,
        };
        buckets.saturating_mul(5).saturating_add(16)
    };
    let gather_bytes = rows.saturating_mul(8);
    let sum = held_bytes
        .saturating_add(table_bytes)
        .saturating_add(gather_bytes);
    let total = if sum < floor_bytes { floor_bytes } else { sum };
    total.div_ceil(8).saturating_mul(8)
}

/// Packs consecutive partitions `[lo, hi)` into merge batches whose estimated
/// [`batch_region_bytes`] footprint stays within `budget_bytes`.
///
/// Any single partition that exceeds `budget_bytes` on its own forms a
/// singleton batch `[p, p + 1)`. Empty partitions join their neighbors; all-empty
/// input yields an empty plan.
pub fn pack_partitions_within_budget(
    part_bytes: &[u64],
    record_bytes: usize,
    floor_bytes: u64,
    budget_bytes: u64,
    out: &mut Vec<(u32, u32)>,
) {
    out.clear();
    let (mut lo, mut held) = (0u32, 0u64);
    for (part, &bytes) in part_bytes.iter().enumerate() {
        let part = u32::try_from(part).unwrap_or(u32::MAX);
        if held != 0
            && batch_region_bytes(held.saturating_add(bytes), record_bytes, floor_bytes)
                > budget_bytes
        {
            out.push((lo, part));
            lo = part;
            held = 0;
        }
        held = held.saturating_add(bytes);
    }
    if held != 0 {
        out.push((lo, u32::try_from(part_bytes.len()).unwrap_or(u32::MAX)));
    }
}

/// Payload after reserving the cache-line stagger in a full block.
const SCATTER_PAYLOAD_BYTES: usize = SCATTER_BLOCK_BYTES - 64;

/// Subtract the fixed header, three chain words per partition, power-of-two
/// record slots, slot routes, opened-slot indices and three side words.
fn scatter_pool_bytes(share: u64, table: u64, width: u64, parts: usize) -> u64 {
    let available = share.saturating_sub(160 + 12 * parts as u64);
    let slots = (table.min(available / 2) / width.max(1)).max(2);
    let capacity = 1_u64 << slots.ilog2();
    let side = capacity
        .saturating_mul(4)
        .saturating_add(4 * (capacity / 8).max(2) + 24);
    available
        .saturating_sub(capacity.saturating_mul(width))
        .saturating_sub(side)
}

/// Budget four blocks per chain, or eight when short chains would waste
/// space and the smaller blocks still hold at least 8 KiB before alignment.
fn scatter_payload_bytes(pool: usize, partitions: usize) -> usize {
    let per_chain = pool / partitions;
    let blocks = if per_chain < SCATTER_BLOCK_FULL_CHAIN * SCATTER_PAYLOAD_BYTES
        && per_chain / 8 >= SCATTER_BLOCK_HALVED_MIN
    {
        8
    } else {
        4
    };
    SCATTER_PAYLOAD_BYTES.min(per_chain / blocks)
}

/// Derives the number of records per scatter block from `record_width` bytes
/// and `block_bytes`, always returning at least `1`.
#[inline]
#[must_use]
pub(crate) const fn block_records_for_width(record_width: usize, block_bytes: usize) -> usize {
    let width = if record_width == 0 { 1 } else { record_width };
    let records = block_bytes / width;
    if records == 0 { 1 } else { records }
}

/// Runtime hash-partitioning plan shared by ingest workers and merge owners.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartitionPlan {
    /// Partition bit width derived from the estimated input bytes before
    /// execution-width and memory-share adjustments (`3..=11`).
    pub(crate) planned_bits: u8,
    /// Actual opened partition bit width after memory-share and width floors
    /// (`3..=11`).
    pub(crate) opened_bits: u8,
    /// Power-of-two partition count (`1usize << opened_bits`, `8..=2,048`).
    pub(crate) num_partitions: usize,
    /// Bitmask `(num_partitions as u64) - 1` applied to 64-bit group hashes.
    pub(crate) mask: u64,
    /// Scatter payload before record alignment and the one-record minimum.
    pub(crate) block_bytes: usize,
}

impl PartitionPlan {
    /// Builds a runtime [`PartitionPlan`] from an optional record estimate,
    /// per-record byte width, execution `width` (worker/output partition count),
    /// per-worker memory `share_bytes` (`0` when unbounded/unknown), and
    /// phase-1 pre-aggregation table bytes `t1_bytes`.
    ///
    /// Below [`PARTITION_WIDE_WIDTH`], raise the grant to fit each merge table.
    /// Wider executions apply only the width floor to the grant.
    #[inline]
    #[must_use]
    pub(crate) fn for_estimate(
        estimated_records: u64,
        record_width: u64,
        width: usize,
        share_bytes: u64,
        t1_bytes: u64,
    ) -> Self {
        let planned_bits = partition_bits(estimated_records, record_width, PARTITION_SLICE_BYTES);
        let granted = granted_bits(planned_bits, share_bytes, t1_bytes);
        let budgeted = if width < PARTITION_WIDE_WIDTH {
            granted.max(fit_bits(
                planned_bits,
                estimated_records,
                record_width,
                share_bytes,
            ))
        } else {
            granted
        };
        let opened = opened_bits(budgeted, width);
        let num_partitions = 1usize << opened;
        let mask = (num_partitions as u64) - 1;
        let block_bytes = if share_bytes > 0 {
            let room = scatter_pool_bytes(share_bytes, t1_bytes, record_width, num_partitions);
            let pool_usize = usize::try_from(room).unwrap_or(usize::MAX);
            scatter_payload_bytes(pool_usize, num_partitions)
        } else {
            SCATTER_PAYLOAD_BYTES
        };
        Self {
            planned_bits,
            opened_bits: opened,
            num_partitions,
            mask,
            block_bytes,
        }
    }

    /// Builds a [`PartitionPlan`] with an explicit partition bit width (clamped
    /// to `[PARTITION_MIN_BITS, PARTITION_MAX_BITS]`) and default
    /// [`SCATTER_PAYLOAD_BYTES`].
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn with_bits(bits: u8) -> Self {
        let clamped = clamp_partition_bits(bits);
        let num_partitions = 1usize << clamped;
        Self {
            planned_bits: clamped,
            opened_bits: clamped,
            num_partitions,
            mask: (num_partitions as u64) - 1,
            block_bytes: SCATTER_PAYLOAD_BYTES,
        }
    }

    /// Returns the default [`PartitionPlan`] used when no estimate or width is
    /// supplied ([`PARTITION_DEFAULT_BITS`] = 16 partitions, `32 KiB` blocks).
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn default_plan() -> Self {
        Self::with_bits(PARTITION_DEFAULT_BITS)
    }

    /// Returns the power-of-two number of partitions (`8..=2,048`).
    #[inline]
    #[must_use]
    pub const fn num_partitions(&self) -> usize {
        self.num_partitions
    }

    /// Routes a 64-bit group hash to its partition index `0..self.num_partitions`.
    ///
    /// # Panics
    ///
    /// Panics only if `self.mask` exceeds `usize::MAX` (unreachable because
    /// `self.mask <= 2,047`).
    #[inline]
    #[must_use]
    pub fn partition_for_hash(&self, hash: u64) -> usize {
        usize::try_from(hash & self.mask).expect("partition index fits in usize")
    }

    /// Returns the right-shift past ingest's partition routing bits
    /// (`self.opened_bits as u32`).
    #[inline]
    #[must_use]
    pub(crate) const fn radix_shift(&self) -> u32 {
        self.opened_bits as u32
    }

    /// Derives the number of records per scatter block for a record of
    /// `record_width` bytes using this plan's [`Self::block_bytes`].
    #[inline]
    #[must_use]
    pub(crate) const fn block_records(&self, record_width: usize) -> usize {
        block_records_for_width(record_width, self.block_bytes)
    }

    /// Constructs the root [`SubSplitFilter`] shifted past this plan's ingest
    /// partition routing bits.
    #[inline]
    #[must_use]
    pub(crate) const fn root_sub_split(&self) -> SubSplitFilter {
        SubSplitFilter::root(self.radix_shift())
    }
}

/// Hash-prefix split filter selecting a disjoint subset of records directly
/// from source partition runs without allocating or scattering destination key
/// slabs.
///
/// Starts at `bits == 0` (matching every record in the partition) and refines
/// 8-way (`+3` hash bits per level) whenever the bounded owner merge table
/// reaches its group capacity, stopping cleanly before routing bits encroach on
/// `FlatTagTable`'s H1/H2 hash-bit region (`max_route_bit_end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubSplitFilter {
    /// Right-shift past the ingest partition routing bits.
    pub(crate) base_shift: u32,
    /// Number of active sub-split bits (`0` at root matches all keys).
    pub(crate) bits: u32,
    /// Active bitmask `(1u64 << bits) - 1` (`0` when `bits == 0`).
    pub(crate) mask: u64,
    /// Target bit pattern `(hash >> base_shift) & mask == target`.
    pub(crate) target: u64,
    /// Exclusive upper bound on consumed route bits (`base_shift + bits <= max_route_bit_end`).
    pub(crate) max_route_bit_end: u32,
}

impl SubSplitFilter {
    /// Constructs the root filter matching all keys in a partition with the
    /// canonical H1/H2-isolated route limit [`MAX_ROUTE_BIT_END`] (`33`).
    #[inline]
    #[must_use]
    pub const fn root(base_shift: u32) -> Self {
        Self::root_with_limit(base_shift, MAX_ROUTE_BIT_END)
    }

    /// Constructs the root filter with an explicit exclusive upper bit bound
    /// `max_route_bit_end` (clamped to `<= 64`).
    #[inline]
    #[must_use]
    pub const fn root_with_limit(base_shift: u32, max_route_bit_end: u32) -> Self {
        let limit = if max_route_bit_end > 64 {
            64
        } else {
            max_route_bit_end
        };
        Self {
            base_shift,
            bits: 0,
            mask: 0,
            target: 0,
            max_route_bit_end: limit,
        }
    }

    /// Returns `true` when `hash` belongs to this split slice.
    #[inline]
    #[must_use]
    pub const fn matches(self, hash: u64) -> bool {
        self.mask == 0 || ((hash >> self.base_shift) & self.mask) == self.target
    }

    /// Returns `true` when at least [`SUB_SPLIT_STEP_BITS`] (`3`) unconsumed
    /// routing bits remain below [`Self::max_route_bit_end`] for 8-way
    /// subdivision on bounded merge-table overflow.
    #[inline]
    #[must_use]
    pub const fn can_refine(self) -> bool {
        self.base_shift
            .saturating_add(self.bits)
            .saturating_add(SUB_SPLIT_STEP_BITS)
            <= self.max_route_bit_end
    }

    /// Advance depth-first using the prefix itself as the stack of child indices.
    /// Completed rightmost children unwind at most one step per route level.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn next_after_subtree(mut self) -> Option<Self> {
        while self.bits >= SUB_SPLIT_STEP_BITS {
            self.bits -= SUB_SPLIT_STEP_BITS;
            let child = self.target >> self.bits;
            self.mask >>= SUB_SPLIT_STEP_BITS;
            self.target &= self.mask;
            if child < 7 {
                return Some(self.refine_child(child + 1));
            }
        }
        None
    }

    /// Returns child sub-split `sub ∈ 0..8` adding 3 finer hash bits.
    #[inline]
    #[must_use]
    pub const fn refine_child(self, sub: u64) -> Self {
        let next_bits = self.bits + SUB_SPLIT_STEP_BITS;
        let next_mask = if next_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << next_bits) - 1
        };
        Self {
            base_shift: self.base_shift,
            bits: next_bits,
            mask: next_mask,
            target: self.target | ((sub & 7) << self.bits),
            max_route_bit_end: self.max_route_bit_end,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_bits_handles_absent_small_large_and_overflow_estimates() {
        // Absent / zero estimate -> PARTITION_DEFAULT_BITS (4 => 16 partitions).
        assert_eq!(
            partition_bits(0, 32, PARTITION_SLICE_BYTES),
            PARTITION_DEFAULT_BITS
        );
        // Tiny non-zero estimate -> clamped up to PARTITION_MIN_BITS (3 => 8 partitions).
        assert_eq!(
            partition_bits(1, 16, PARTITION_SLICE_BYTES),
            PARTITION_MIN_BITS
        );
        assert_eq!(
            partition_bits(1_000, 32, PARTITION_SLICE_BYTES),
            PARTITION_MIN_BITS
        );
        // Exactly 32 slices -> 5 bits (32 partitions).
        let rows_for_32_slices = (32 * PARTITION_SLICE_BYTES) / 32;
        assert_eq!(
            partition_bits(rows_for_32_slices, 32, PARTITION_SLICE_BYTES),
            5
        );
        // 100M rows * 32 B = 3.2 GiB -> ~6,104 slices -> clamped to PARTITION_MAX_BITS (11 => 2,048).
        assert_eq!(
            partition_bits(100_000_000, 32, PARTITION_SLICE_BYTES),
            PARTITION_MAX_BITS
        );
        // Saturating overflow protection on u64::MAX inputs and zero slice_bytes.
        assert_eq!(
            partition_bits(u64::MAX, u64::MAX, PARTITION_SLICE_BYTES),
            PARTITION_MAX_BITS
        );
        assert_eq!(partition_bits(1_000, 32, 0), PARTITION_MAX_BITS);
    }

    #[test]
    fn opened_bits_enforces_wide_floor_at_width_eight() {
        assert_eq!(opened_bits(3, 1), 3);
        assert_eq!(opened_bits(4, 7), 4);
        assert_eq!(opened_bits(3, 8), PARTITION_WIDE_MIN_BITS);
        assert_eq!(opened_bits(4, 16), PARTITION_WIDE_MIN_BITS);
        assert_eq!(opened_bits(8, 16), 8);
        assert_eq!(opened_bits(15, 16), PARTITION_MAX_BITS);
        assert_eq!(opened_bits(1, 2), PARTITION_MIN_BITS);
    }

    #[test]
    fn granted_and_fit_bits_respect_memory_share_bounds() {
        // Unbounded share (0) preserves bits.
        assert_eq!(granted_bits(9, 0, 256 << 10), 9);
        assert_eq!(fit_bits(9, 1_000_000, 32, 0), 9);

        // Tight 4 MiB share with 256 KiB t1 -> room = 3.75 MiB -> 32 KiB << 6 = 2 MiB fits,
        // 32 KiB << 7 = 4 MiB exceeds room -> granted_bits = 6.
        assert_eq!(granted_bits(10, 4 << 20, 256 << 10), 6);

        // Very tight share still floors at PARTITION_MIN_BITS (3).
        assert_eq!(granted_bits(10, 64 << 10, 0), PARTITION_MIN_BITS);

        // fit_bits: 1M groups * 32 B * load factor 2 => needs 64 MiB total;
        // inside a 4 MiB share, k=4 gives 62,500 * 2 = 125,000 -> next_pow2 = 131,072 * 32 = 4 MiB.
        assert_eq!(fit_bits(10, 1_000_000, 32, 4 << 20), 4);
        // Inside a 1 MiB share, needs k=6 (15,625 * 2 -> 32,768 * 32 = 1 MiB).
        assert_eq!(fit_bits(10, 1_000_000, 32, 1 << 20), 6);
    }

    /// The eight-block transition is measured after all resident table bytes.
    #[test]
    fn scatter_pressure_respects_table_layout() {
        for (share, pool, aligned, records) in [
            (4_718_592, 4_119_624, 16_064, 502),
            (4_793_271, 4_194_303, 16_352, 511),
            (4_793_272, 4_194_304, 8_192, 256),
        ] {
            let plan = PartitionPlan::for_estimate(1_000_000, 32, 1, share, T1_DEFAULT_BYTES);
            assert_eq!(plan.num_partitions(), 64);
            assert_eq!(plan.block_records(32), records);
            assert_eq!(plan.block_records(32) * 32, aligned);
            assert_eq!(scatter_pool_bytes(share, T1_DEFAULT_BYTES, 32, 64), pool);
            assert_eq!(
                scatter_payload_bytes(usize::try_from(pool).expect("small pool"), 64),
                plan.block_bytes
            );
        }
    }

    /// Narrow folds must fit a merge table. Wide folds use the grant and width floor.
    #[test]
    fn partition_plan_applies_fit_only_below_width_eight() {
        for (share_mib, width, expected) in [
            (1, 7, 2_048),
            (1, 8, 64),
            (1, 16, 64),
            (16, 7, 512),
            (16, 8, 256),
            (16, 16, 256),
        ] {
            let plan = PartitionPlan::for_estimate(
                100_000_000,
                32,
                width,
                share_mib << 20,
                T1_DEFAULT_BYTES,
            );
            assert_eq!(
                plan.num_partitions(),
                expected,
                "{share_mib} MiB, width {width}"
            );
        }
    }

    #[test]
    fn partition_plan_supports_fanout_from_8_to_2048_and_block_sizing() {
        // Absent estimate at width 1 -> 16 partitions.
        let p_default = PartitionPlan::for_estimate(0, 32, 1, 0, T1_DEFAULT_BYTES);
        assert_eq!(p_default.opened_bits, 4);
        assert_eq!(p_default.num_partitions(), 16);
        assert_eq!(p_default.radix_shift(), 4);
        assert_eq!(p_default.block_bytes, SCATTER_PAYLOAD_BYTES);

        // Absent estimate at width 8 -> 64 partitions.
        let p_wide = PartitionPlan::for_estimate(0, 32, 8, 0, T1_DEFAULT_BYTES);
        assert_eq!(p_wide.opened_bits, 6);
        assert_eq!(p_wide.num_partitions(), 64);

        // High cardinality estimate -> 2,048 partitions (fanout > 64).
        let p_max = PartitionPlan::for_estimate(100_000_000, 32, 16, 0, T1_DEFAULT_BYTES);
        assert_eq!(p_max.opened_bits, PARTITION_MAX_BITS);
        assert_eq!(p_max.num_partitions(), 2_048);
        assert_eq!(p_max.mask, 2_047);
        assert_eq!(p_max.partition_for_hash(0xFFFF_FFFF_FFFF_FFFF), 2_047);
        assert_eq!(p_max.partition_for_hash(0x1234_5678_0000_03AB), 0x3AB);

        // Block sizing by record width and chain halving policy.
        assert_eq!(block_records_for_width(32, SCATTER_BLOCK_BYTES), 1_024);
        assert_eq!(block_records_for_width(64, SCATTER_BLOCK_BYTES), 512);
        assert_eq!(block_records_for_width(0, SCATTER_BLOCK_BYTES), 32_768);
        assert_eq!(block_records_for_width(65_536, SCATTER_BLOCK_BYTES), 1);
    }

    /// Checks both pressure thresholds before record alignment.
    #[test]
    fn scatter_blocks_follow_pool_budget() {
        for (per_chain, expected) in [
            (6 * 32_704, 32_704),
            (6 * 32_704 - 1, 24_527),
            (96 << 10, 12 << 10),
            (64 << 10, 8 << 10),
            ((64 << 10) - 1, 16_383),
            (4_096, 1_024),
            (0, 0),
        ] {
            assert_eq!(scatter_payload_bytes(64 * per_chain, 64), expected);
        }
        let plan = PartitionPlan::with_bits(3);
        assert_eq!(plan.block_records(32), 1_022);
        assert_eq!(plan.block_records(48), 681);
    }

    #[test]
    fn sub_split_filter_respects_route_exhaustion_and_disjoint_coverage() {
        let plan = PartitionPlan::with_bits(PARTITION_MAX_BITS);
        let mut filter = plan.root_sub_split();
        assert_eq!(filter.base_shift, 11);
        assert_eq!(filter.max_route_bit_end, MAX_ROUTE_BIT_END);

        // Verify all 8 children partition any hash space disjointly and completely.
        let children: [SubSplitFilter; 8] = std::array::from_fn(|s| filter.refine_child(s as u64));
        for sample in 0u64..1_024 {
            let h = sample.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let matches: usize = children.iter().filter(|c| c.matches(h)).count();
            assert_eq!(
                matches, 1,
                "every hash must match exactly one 8-way sub-split child"
            );
        }

        // Refine until route bits are exhausted: 11 + 7*3 = 32 <= 33, then 32 + 3 = 35 > 33.
        let mut levels = 0u32;
        while filter.can_refine() {
            filter = filter.refine_child(u64::from(levels));
            levels += 1;
        }
        assert_eq!(levels, 7);
        assert_eq!(filter.base_shift + filter.bits, 32);
        assert!(!filter.can_refine());
    }

    /// Verifies flat-tag table size estimation (including exact `FlatTagTable`
    /// parity, delegation from `fused::admission`, and checked overflow refusal)
    /// and complete disjointness between routing bits `[0, 33)`, H1 `[0, 24)`,
    /// and H2 `[57, 64)` across every legal recursive subdivision depth.
    #[test]
    fn g4_flat_tag_estimator_and_routing_disjoint() {
        verify_flat_tag_estimator_boundaries_and_overflow();
        verify_routing_h1_h2_bit_disjointness();
        verify_all_legal_subdivision_depths();
    }

    /// Checks `estimate_flat_tag_table_bytes` and `try_estimate_flat_tag_table_bytes`
    /// against `FlatTagTable::<u32>::with_capacity(n).allocation_size()`,
    /// delegation through `fused::admission`, and safe overflow refusal.
    fn verify_flat_tag_estimator_boundaries_and_overflow() {
        use std::sync::Arc;

        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

        use crate::oracle::fused::admission::estimate_flat_tag_table_bytes as admission_est;
        use crate::resources::memory::{
            TrackedReservation, estimate_flat_tag_table_bytes, try_estimate_flat_tag_table_bytes,
        };

        for n in [
            0, 1, 7, 8, 11, 12, 13, 15, 16, 24, 63, 64, 100, 1_024, 4_096,
        ] {
            let expected = FlatTagTable::<u32>::with_capacity(n).allocation_size();
            let est = estimate_flat_tag_table_bytes(n);
            assert_eq!(est, expected, "mismatch at n={n}");
            assert_eq!(try_estimate_flat_tag_table_bytes(n), Some(expected));
            assert_eq!(admission_est(n), expected);
            if n == 0 {
                assert_eq!(est, 0);
            } else {
                let scaled = (n * 4).div_ceil(3);
                let buckets = scaled.max(16).next_power_of_two();
                assert_eq!(est, 5 * buckets + 16);
            }
        }

        // Largest representable power-of-two bucket tier fits, one entry more overflows.
        let max_safe_buckets = (usize::MAX - 16) / 5;
        let max_pow2_buckets = 1usize << max_safe_buckets.ilog2();
        let max_safe_groups = (max_pow2_buckets / 4) * 3;
        assert_eq!(
            try_estimate_flat_tag_table_bytes(max_safe_groups),
            Some(5 * max_pow2_buckets + 16)
        );

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let mut res = TrackedReservation::new("flat_tag_overflow", &pool);
        for overflow_n in [
            max_safe_groups + 1,
            usize::MAX / 4 + 1,
            usize::MAX / 2,
            usize::MAX,
        ] {
            assert_eq!(
                try_estimate_flat_tag_table_bytes(overflow_n),
                None,
                "expected checked overflow at n={overflow_n}"
            );
            let sat = estimate_flat_tag_table_bytes(overflow_n);
            assert_eq!(sat, usize::MAX);
            assert_eq!(admission_est(overflow_n), usize::MAX);
            let err = res
                .sync_exact(sat)
                .expect_err("overflow estimate must fail admission safely");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// Flips every routing bit `[0, 33)` independently and verifies H1 `[0, 24)`
    /// and H2 `[57, 64)` are invariant; varies every H1/H2 input bit `[33, 64)`
    /// and verifies partition and legal child routing are invariant.
    fn verify_routing_h1_h2_bit_disjointness() {
        const H1_MASK: u64 = (1u64 << 24) - 1;
        const H2_SHIFT: u32 = 57;

        let base_hashes = [
            0u64,
            u64::MAX,
            0x0123_4567_89AB_CDEF,
            0xFEDC_BA98_7654_3210,
            0xA5A5_5A5A_1357_2468,
        ];

        for base in base_hashes {
            let base_th = table_hash(base);
            let base_h1 = base_th & H1_MASK;
            let base_h2 = base_th >> H2_SHIFT;

            // Flip every routing bit b in [0, 33): H1 and H2 must not change,
            // and the rotated flip must appear at bit b + 24 in [24, 57).
            for b in 0..MAX_ROUTE_BIT_END {
                let flipped = base ^ (1u64 << b);
                let th = table_hash(flipped);
                assert_eq!(th & H1_MASK, base_h1, "routing bit {b} perturbed H1");
                assert_eq!(th >> H2_SHIFT, base_h2, "routing bit {b} perturbed H2");
                assert_eq!(th ^ base_th, 1u64 << (b + TABLE_HASH_ROTATE_LEFT));
            }

            // Flip every H2 input bit [33, 40) and H1 input bit [40, 64):
            // partition index and all legal SubSplitFilter matches must not change.
            for opened in PARTITION_MIN_BITS..=PARTITION_MAX_BITS {
                let plan = PartitionPlan::with_bits(opened);
                let base_part = plan.partition_for_hash(base);
                let mut deepest = plan.root_sub_split();
                while deepest.can_refine() {
                    let child = (base >> (deepest.base_shift + deepest.bits)) & 7;
                    deepest = deepest.refine_child(child);
                }
                assert!(deepest.matches(base));

                for b in MAX_ROUTE_BIT_END..64 {
                    let varied = base ^ (1u64 << b);
                    assert_eq!(
                        plan.partition_for_hash(varied),
                        base_part,
                        "H1/H2 bit {b} perturbed partition at opened_bits={opened}"
                    );
                    assert!(
                        deepest.matches(varied),
                        "H1/H2 bit {b} perturbed deepest sub-split at opened_bits={opened}"
                    );
                }
            }
        }
    }

    /// Exercises every legal recursive subdivision depth across every valid
    /// `opened_bits` in `PARTITION_MIN_BITS..=PARTITION_MAX_BITS`, verifying
    /// exact depth limits, disjoint 8-way child partitioning, and DFS traversal.
    fn verify_all_legal_subdivision_depths() {
        for opened in PARTITION_MIN_BITS..=PARTITION_MAX_BITS {
            let plan = PartitionPlan::with_bits(opened);
            let expected_levels = (MAX_ROUTE_BIT_END - u32::from(opened)) / SUB_SPLIT_STEP_BITS;
            let mut filter = plan.root_sub_split();
            let mut levels = 0u32;

            while filter.can_refine() {
                let children: [SubSplitFilter; 8] =
                    std::array::from_fn(|s| filter.refine_child(s as u64));
                for sample in 0u64..128 {
                    let h = (sample.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                        & !(filter.mask << filter.base_shift))
                        | (filter.target << filter.base_shift);
                    assert!(filter.matches(h));
                    let matched: usize = children.iter().filter(|c| c.matches(h)).count();
                    assert_eq!(
                        matched, 1,
                        "children must partition parent disjointly at opened={opened}, level={levels}"
                    );
                }
                filter = children[(levels as usize) & 7];
                levels += 1;
            }
            assert_eq!(levels, expected_levels);
            assert!(filter.base_shift + filter.bits <= MAX_ROUTE_BIT_END);
            assert!(filter.base_shift + filter.bits + SUB_SPLIT_STEP_BITS > MAX_ROUTE_BIT_END);

            // Verify depth-1 DFS visits all 8 children cleanly and terminates.
            let mut cursor = Some(plan.root_sub_split().refine_child(0));
            let mut visited = 0usize;
            while let Some(node) = cursor {
                visited += 1;
                cursor = node.next_after_subtree();
            }
            assert_eq!(visited, 8);
        }
    }
}
