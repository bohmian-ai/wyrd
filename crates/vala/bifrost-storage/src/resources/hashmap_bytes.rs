//! Physical `HashMap` backing-allocation sizing for memory reservations.
//!
//! Callers reserve a table's true backing bytes (entries, control bytes, and
//! SIMD group padding) before growing it, so a reservation never undercounts
//! the allocation it admits.

/// Returns the physical bucket count of a `HashMap` with usable capacity `cap`.
#[inline]
#[must_use]
pub const fn hashmap_buckets_for_cap(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    if cap < 8 {
        return if cap <= 3 { 4 } else { 8 };
    }
    cap.saturating_mul(8).div_ceil(7).next_power_of_two()
}

/// Returns the physical backing allocation size in bytes (entries, per-bucket
/// control bytes, and 16-byte SIMD control group padded to entry alignment)
/// for a `HashMap<K, V>` with `buckets` physical buckets.
#[inline]
#[must_use]
pub const fn hashmap_phys_bytes<K, V>(buckets: usize) -> usize {
    if buckets == 0 {
        return 0;
    }
    let ctrl = buckets.saturating_add(16);
    let padded_ctrl = ctrl.next_multiple_of(align_of::<(K, V)>());
    buckets
        .saturating_mul(size_of::<(K, V)>())
        .saturating_add(padded_ctrl)
}

/// Returns the physical backing allocation size in bytes for a `HashMap<K, V>`
/// with usable capacity `cap`.
#[inline]
#[must_use]
pub const fn hashmap_backing_bytes<K, V>(cap: usize) -> usize {
    hashmap_phys_bytes::<K, V>(hashmap_buckets_for_cap(cap))
}

/// Returns the prospective physical backing allocation size in bytes for the
/// next power-of-two table allocated when growing a `HashMap<K, V>` from
/// usable capacity `old_cap`.
#[inline]
#[must_use]
pub const fn hashmap_next_backing_bytes<K, V>(old_cap: usize) -> usize {
    let cur = hashmap_buckets_for_cap(old_cap);
    let next = if cur == 0 { 4 } else { cur.saturating_mul(2) };
    hashmap_phys_bytes::<K, V>(next)
}
