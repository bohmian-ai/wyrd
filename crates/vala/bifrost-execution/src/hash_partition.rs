//! Host cache topology and the shared table-probe hash rotation used by
//! Bifrost's local OLAP aggregation operators.

use std::sync::OnceLock;

/// Reference L2 cache size (`2 MiB`) used when host cache topology is unavailable.
const REFERENCE_L2_BYTES: u64 = 2 << 20;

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

#[cfg(test)]
mod tests {
    use super::*;

    /// Exclusive upper bound on hash bits consumed by partition and recursive
    /// radix routing.
    const ROUTE_BIT_END: u32 = 33;

    /// Checks `estimate_flat_tag_table_bytes` and `try_estimate_flat_tag_table_bytes`
    /// against `FlatTagTable::<u32>::with_capacity(n).allocation_size()`,
    /// delegation through `fused::admission`, and safe overflow refusal.
    #[test]
    fn flat_tag_estimator_matches_table_and_refuses_overflow() {
        use std::sync::Arc;

        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

        use crate::fused::admission::estimate_flat_tag_table_bytes as admission_est;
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

    /// Flips every routing bit `[0, 33)` and verifies that H1 `[0, 24)` and H2
    /// `[57, 64)` are invariant while the flip lands in the unused middle bits.
    #[test]
    fn table_hash_isolates_routing_bits_from_h1_and_h2() {
        const H1_MASK: u64 = (1u64 << 24) - 1;
        const H2_SHIFT: u32 = 57;

        for base in [
            0u64,
            u64::MAX,
            0x0123_4567_89AB_CDEF,
            0xFEDC_BA98_7654_3210,
            0xA5A5_5A5A_1357_2468,
        ] {
            let base_th = table_hash(base);
            for b in 0..ROUTE_BIT_END {
                let th = table_hash(base ^ (1u64 << b));
                assert_eq!(th & H1_MASK, base_th & H1_MASK, "bit {b} perturbed H1");
                assert_eq!(th >> H2_SHIFT, base_th >> H2_SHIFT, "bit {b} perturbed H2");
                assert_eq!(th ^ base_th, 1u64 << (b + TABLE_HASH_ROTATE_LEFT));
            }
        }
    }
}
