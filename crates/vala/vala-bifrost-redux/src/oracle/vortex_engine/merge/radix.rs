//! Radix staging, software write-combining (SWWC) repartitioning, and bucket
//! ownership for high-cardinality merge partitions.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;

use crate::oracle::memory::{oracle_region_depot, vec_growth_bytes_for};

use super::super::agg_state::{AccSlot, TypedScatterCol};
use super::super::german_str::StrStore;
use super::super::key_layout::GroupKey;
use super::super::memory::{ScatterAccounting, TrackedReservation};
use super::super::partitions::{
    FlushedPart, PartitionScatter, RadixSplitSpec, SWWC_BURST_NARROW, SWWC_BURST_WIDE,
    SWWC_MAX_BUCKETS, pooled_empty_vec_growth_bytes, reserve_empty_vec_pooled,
};
use super::MergeContext;
use super::table::MergeScratch;

/// Borrowed zero-copy view of one leaf bucket's scattered rows, unifying
/// [`PartitionScatter`] (columnar) and [`FlatScatterSlab`] (zero-column slab).
#[derive(Clone, Copy)]
pub(crate) struct ScatteredSlice<'a, K: GroupKey> {
    /// Scattered group keys for this leaf bucket.
    pub(crate) keys: &'a [K],
    /// Optional precomputed canonical 64-bit hashes aligned with [`Self::keys`]
    /// (`empty` when hashes are not carried).
    pub(crate) hashes: &'a [u64],
    /// Optional RLE run lengths aligned with [`Self::keys`].
    pub(crate) run_lens: &'a [u16],
    /// Optional SoA scatter columns (`empty` for zero-column / inline-payload plans).
    pub(crate) cols: &'a [TypedScatterCol],
}

impl<'a, K: GroupKey> ScatteredSlice<'a, K> {
    /// Borrows a [`PartitionScatter`] as a zero-copy [`ScatteredSlice`] without
    /// precomputed hashes.
    #[inline]
    pub(crate) fn from_scatter(sp: &'a PartitionScatter<K>) -> Self {
        Self {
            keys: &sp.keys,
            hashes: &[],
            run_lens: &sp.run_lens,
            cols: &sp.cols,
        }
    }

    /// Borrows a [`PartitionScatter`] together with its carried canonical hashes
    /// as a zero-copy [`ScatteredSlice`].
    #[inline]
    pub(crate) fn from_scatter_with_hashes(sp: &'a PartitionScatter<K>, hashes: &'a [u64]) -> Self {
        Self {
            keys: &sp.keys,
            hashes,
            run_lens: &sp.run_lens,
            cols: &sp.cols,
        }
    }

    /// Returns `true` when this slice holds no scattered rows.
    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        self.keys.is_empty()
    }
}

/// Contiguous single-slab radix scatter output for zero-column (`cols.is_empty()`)
/// partitions, eliminating per-bucket `Vec` allocations and allocator page churn.
///
/// Bucket `b ∈ 0..num_buckets` occupies `keys[offsets[b]..offsets[b + 1]]`,
/// `hashes[offsets[b]..offsets[b + 1]]` (when carried), and
/// `run_lens[offsets[b]..offsets[b + 1]]` (when RLE run lengths are active).
pub(crate) struct FlatScatterSlab<K: GroupKey> {
    /// Contiguous scattered keys across all buckets.
    pub(crate) keys: Vec<K>,
    /// Contiguous canonical 64-bit hashes aligned with [`Self::keys`].
    pub(crate) hashes: Vec<u64>,
    /// Optional contiguous RLE run lengths aligned with [`Self::keys`].
    pub(crate) run_lens: Vec<u16>,
    /// Prefix-sum bucket boundaries (`len == num_buckets + 1`).
    pub(crate) offsets: Vec<usize>,
}

impl<K: GroupKey> FlatScatterSlab<K> {
    /// Creates an empty [`FlatScatterSlab`] with `num_buckets` empty ranges.
    pub(crate) fn empty(num_buckets: usize) -> Self {
        Self {
            keys: Vec::new(),
            hashes: Vec::new(),
            run_lens: Vec::new(),
            offsets: vec![0; num_buckets + 1],
        }
    }

    /// Borrows bucket `b` as a zero-copy [`ScatteredSlice`].
    #[inline]
    pub(crate) fn bucket(&self, b: usize) -> ScatteredSlice<'_, K> {
        let start = self.offsets[b];
        let end = self.offsets[b + 1];
        let hashes = if self.hashes.is_empty() {
            &[]
        } else {
            &self.hashes[start..end]
        };
        let run_lens = if self.run_lens.is_empty() {
            &[]
        } else {
            &self.run_lens[start..end]
        };
        ScatteredSlice {
            keys: &self.keys[start..end],
            hashes,
            run_lens,
            cols: &[],
        }
    }

    /// Estimates heap bytes retained by this contiguous scatter slab.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.run_lens.capacity().saturating_mul(size_of::<u16>()))
            .saturating_add(self.offsets.capacity().saturating_mul(size_of::<usize>()))
    }
}

/// Result of zero-column (`cols.is_empty()`) single-slab radix repartitioning.
pub(crate) struct FlatRadixOutput<K: GroupKey> {
    /// Per-bucket flushed pre-aggregated chunks (`len == spec.num_buckets`).
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Per-bucket canonical hashes aligned with [`Self::flushed`].
    pub(crate) flushed_hashes: Vec<Vec<u64>>,
    /// Single contiguous slab of scattered keys, canonical hashes, and optional RLE run lengths.
    pub(crate) slab: FlatScatterSlab<K>,
    /// Total heap bytes retained across `flushed`, `flushed_hashes`, and `slab`.
    pub(crate) total_bytes: usize,
}

/// One radix bucket holding flushed and scattered chunks routed by a slice of
/// `group_hash` bits, together with their carried canonical hashes.
pub(crate) struct RadixBucket<K: GroupKey> {
    /// Pre-aggregated flushed rows routed to this bucket.
    pub(crate) flushed: FlushedPart<K>,
    /// Canonical hashes aligned with [`Self::flushed`].
    pub(crate) flushed_hashes: Vec<u64>,
    /// Raw scattered rows routed to this bucket.
    pub(crate) scattered: PartitionScatter<K>,
    /// Canonical hashes aligned with [`Self::scattered`].
    pub(crate) scattered_hashes: Vec<u64>,
}

impl<K: GroupKey> RadixBucket<K> {
    /// Returns `true` when this bucket holds no rows.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.flushed.keys.is_empty() && self.scattered.keys.is_empty()
    }

    /// Estimates heap bytes retained by this bucket.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.flushed
            .allocated_bytes()
            .saturating_add(
                self.flushed_hashes
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(self.scattered.allocated_bytes())
            .saturating_add(
                self.scattered_hashes
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
    }
}

/// Estimates total heap bytes held across a slice of radix buckets.
pub(crate) fn estimate_buckets_bytes<K: GroupKey>(buckets: &[RadixBucket<K>]) -> usize {
    buckets.iter().map(RadixBucket::allocated_bytes).sum()
}

/// Estimates total heap bytes held across sub-bucket scatter buffers.
pub(crate) fn estimate_sb_bytes<K: GroupKey>(
    sb_flushed: &[FlushedPart<K>],
    sb_scattered: &[PartitionScatter<K>],
) -> usize {
    let fl: usize = sb_flushed.iter().map(FlushedPart::allocated_bytes).sum();
    let sc: usize = sb_scattered
        .iter()
        .map(PartitionScatter::allocated_bytes)
        .sum();
    fl.saturating_add(sc)
}

/// Conservatively upper-bounds the additional heap bytes (value storage growth
/// for `reserve(target_len - prev_len)` plus worst-case `NullBufferBuilder`
/// bitmap growth) required for `col` to hold `target_len` rows without
/// unreserved allocation.
///
/// Accounts for the fact that [`TypedScatterCol::allocated_bytes`] includes
/// existing null-bitmap bytes on nullable variants by deriving a guaranteed
/// lower bound on current value-vector capacity from `prev_len`.
#[inline]
fn estimate_col_growth_bytes(col: &TypedScatterCol, prev_len: usize, target_len: usize) -> usize {
    if target_len == 0 {
        return 0;
    }
    let add = target_len.saturating_sub(prev_len);
    match col {
        TypedScatterCol::Bool(v) => vec_growth_bytes_for(v, add),
        TypedScatterCol::Str(v) => vec_growth_bytes_for(v, add),
        TypedScatterCol::I16(_)
        | TypedScatterCol::I32(_)
        | TypedScatterCol::I64(_)
        | TypedScatterCol::U64(_)
        | TypedScatterCol::F64(_) => {
            let elem_bytes = match col {
                TypedScatterCol::I16(_) => size_of::<i16>(),
                TypedScatterCol::I32(_) => size_of::<i32>(),
                _ => size_of::<u64>(),
            };
            let cur = col.allocated_bytes();
            let max_prev_bitmap = prev_len.div_ceil(8);
            let min_val_cap = cur.saturating_sub(max_prev_bitmap) / elem_bytes;
            let val_growth = if target_len <= min_val_cap {
                0
            } else {
                // `Vec::reserve(target_len - prev_len)` when `actual_cap < target_len`
                // grows to `max(2 * actual_cap, target_len) <= 2 * target_len`.
                let max_next_cap = target_len.saturating_mul(2).max(4);
                max_next_cap
                    .saturating_sub(min_val_cap)
                    .saturating_mul(elem_bytes)
            };
            let bitmap_growth = target_len
                .saturating_add(64)
                .div_ceil(8)
                .checked_next_power_of_two()
                .unwrap_or(usize::MAX)
                .max(64);
            val_growth.saturating_add(bitmap_growth)
        }
    }
}

/// Estimates total heap bytes held across per-bucket hash vectors.
#[inline]
fn estimate_hash_vecs_bytes(vecs: &[Vec<u64>]) -> usize {
    vecs.iter()
        .map(|v| v.capacity().saturating_mul(size_of::<u64>()))
        .sum()
}

/// Shared stack-staged SWWC scatter loop over `keys` with concrete aligned
/// payload `P` (`u16` for RLE run lengths, `()` for non-RLE keys), reusing
/// precomputed `src_hashes` when non-empty or computing canonical hashes once
/// and forwarding them alongside keys to `flush_bucket`.
///
/// Optional `sb_indices` recording is dispatched strictly outside the row loop.
/// `key_mask` masks off inline payload bits before hashing while preserving the
/// full unmasked key in the destination bucket.
///
/// # Preconditions
///
/// - `keys` must be non-empty.
/// - `spec.num_buckets` must be a power of two `<= MAX_BUCKETS` (and `<= 256`
///   when `sb_indices` is `Some`).
/// - `src_hashes` must either be empty or have `src_hashes.len() == keys.len()`.
/// - `payload_at(i)` must be valid for every `i in 0..keys.len()`.
///
/// # Errors
///
/// Propagates any [`datafusion::error::DataFusionError`] returned by
/// `flush_bucket` (for example, `ResourcesExhausted` during destination
/// pre-admission).
///
/// # Panics
///
/// Panics if `keys` is empty, if `spec.num_buckets > MAX_BUCKETS`, if
/// `src_hashes` is non-empty with length `< keys.len()`, or if a bucket index
/// does not fit in `u8` when `sb_indices` is `Some`.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "internal SWWC staged scatter passing keys, optional precomputed hashes, mask, spec, hash context, indices, payload accessor, and bucket flusher"
)]
fn scatter_swwc_with_hashes<K: GroupKey, P: Copy, const MAX_BUCKETS: usize, const BURST: usize>(
    keys: &[K],
    src_hashes: &[u64],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
    sb_indices: Option<&mut Vec<u8>>,
    payload_at: impl Fn(usize) -> P,
    mut flush_bucket: impl FnMut(usize, &[K], &[u64], &[P]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    debug_assert!(!keys.is_empty());
    debug_assert!(spec.num_buckets <= MAX_BUCKETS);
    let (store, hasher) = hash_ctx;
    let init_k = keys[0];
    let init_p = payload_at(0);
    let mut stage_k = [[init_k; BURST]; MAX_BUCKETS];
    let mut stage_p = [[init_p; BURST]; MAX_BUCKETS];
    let mut stage_len = [0u8; MAX_BUCKETS];
    if K::CHEAP_REHASH {
        if let Some(indices) = sb_indices {
            let mask = (spec.num_buckets - 1) as u64;
            for (i, &k) in keys.iter().enumerate() {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                let sb_u8 = u8::try_from((h >> spec.shift) & mask).expect("bucket fits in u8");
                indices.push(sb_u8);
                let sb = usize::from(sb_u8);
                let cur = usize::from(stage_len[sb]);
                stage_k[sb][cur] = k;
                stage_p[sb][cur] = payload_at(i);
                if cur + 1 == BURST {
                    flush_bucket(sb, &stage_k[sb], &[], &stage_p[sb])?;
                    stage_len[sb] = 0;
                } else {
                    stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
                }
            }
        } else {
            for (i, &k) in keys.iter().enumerate() {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                let sb = spec.bucket_for_hash(h);
                let cur = usize::from(stage_len[sb]);
                stage_k[sb][cur] = k;
                stage_p[sb][cur] = payload_at(i);
                if cur + 1 == BURST {
                    flush_bucket(sb, &stage_k[sb], &[], &stage_p[sb])?;
                    stage_len[sb] = 0;
                } else {
                    stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
                }
            }
        }
        for (sb, &cnt) in stage_len.iter().enumerate().take(spec.num_buckets) {
            let n = usize::from(cnt);
            if n > 0 {
                flush_bucket(sb, &stage_k[sb][..n], &[], &stage_p[sb][..n])?;
            }
        }
        return Ok(());
    }
    let use_precomputed = !src_hashes.is_empty();
    debug_assert!(!use_precomputed || src_hashes.len() == keys.len());
    let mut stage_h = [[0u64; BURST]; MAX_BUCKETS];
    if let Some(indices) = sb_indices {
        let mask = (spec.num_buckets - 1) as u64;
        for (i, &k) in keys.iter().enumerate() {
            let h = if use_precomputed {
                src_hashes[i]
            } else {
                k.mask_key(key_mask).hash_key(store, hasher)
            };
            let sb_u8 = u8::try_from((h >> spec.shift) & mask).expect("bucket fits in u8");
            indices.push(sb_u8);
            let sb = usize::from(sb_u8);
            let cur = usize::from(stage_len[sb]);
            stage_k[sb][cur] = k;
            stage_h[sb][cur] = h;
            stage_p[sb][cur] = payload_at(i);
            if cur + 1 == BURST {
                flush_bucket(sb, &stage_k[sb], &stage_h[sb], &stage_p[sb])?;
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    } else {
        for (i, &k) in keys.iter().enumerate() {
            let h = if use_precomputed {
                src_hashes[i]
            } else {
                k.mask_key(key_mask).hash_key(store, hasher)
            };
            let sb = spec.bucket_for_hash(h);
            let cur = usize::from(stage_len[sb]);
            stage_k[sb][cur] = k;
            stage_h[sb][cur] = h;
            stage_p[sb][cur] = payload_at(i);
            if cur + 1 == BURST {
                flush_bucket(sb, &stage_k[sb], &stage_h[sb], &stage_p[sb])?;
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    }
    for (sb, &cnt) in stage_len.iter().enumerate().take(spec.num_buckets) {
        let n = usize::from(cnt);
        if n > 0 {
            flush_bucket(sb, &stage_k[sb][..n], &stage_h[sb][..n], &stage_p[sb][..n])?;
        }
    }
    Ok(())
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) for RLE
/// `(keys, hashes, run_lens)` scatter into per-bucket [`PartitionScatter`]s,
/// pre-admitting any skew-driven destination growth before allocating.
#[expect(
    clippy::too_many_arguments,
    reason = "internal RLE SWWC dispatcher passing source chunk, optional hashes, destination buckets, hashes, accounting, mask, spec, and hash context"
)]
fn scatter_rle_swwc<K: GroupKey>(
    sp: &PartitionScatter<K>,
    src_hashes: &[u64],
    dst_flushed: &[FlushedPart<K>],
    dst_flushed_hashes: &[Vec<u64>],
    sb_scattered: &mut [PartitionScatter<K>],
    sb_hashes: &mut [Vec<u64>],
    indices_cap: usize,
    accounting: &mut ScatterAccounting<'_>,
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) -> DataFusionResult<()> {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let mut flush = |sb: usize, ks: &[K], hs: &[u64], rls: &[u16]| -> DataFusionResult<()> {
        let hash_growth = if K::CHEAP_REHASH {
            0
        } else {
            vec_growth_bytes_for(&sb_hashes[sb], hs.len())
        };
        let growth = vec_growth_bytes_for(&sb_scattered[sb].keys, ks.len())
            .saturating_add(vec_growth_bytes_for(&sb_scattered[sb].run_lens, rls.len()))
            .saturating_add(hash_growth);
        if growth > 0 {
            let live = estimate_sb_bytes(dst_flushed, sb_scattered)
                .saturating_add(estimate_hash_vecs_bytes(dst_flushed_hashes))
                .saturating_add(estimate_hash_vecs_bytes(sb_hashes))
                .saturating_add(indices_cap);
            accounting.try_grow_with(live.saturating_add(growth))?;
        }
        let dst = &mut sb_scattered[sb];
        dst.keys.extend_from_slice(ks);
        dst.run_lens.extend_from_slice(rls);
        if !K::CHEAP_REHASH {
            sb_hashes[sb].extend_from_slice(hs);
        }
        Ok(())
    };
    if size_of::<K>() <= 16 {
        scatter_swwc_with_hashes::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
            &sp.keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| sp.run_lens[i],
            &mut flush,
        )
    } else {
        scatter_swwc_with_hashes::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
            &sp.keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| sp.run_lens[i],
            &mut flush,
        )
    }
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) for non-RLE
/// `(keys, hashes)` scatter into per-bucket [`PartitionScatter`]s, recording
/// `sb_indices` only when `Some` and pre-admitting any skew-driven destination
/// growth before allocating.
#[expect(
    clippy::too_many_arguments,
    reason = "internal key SWWC dispatcher passing keys, optional hashes, destination buckets, hashes, optional indices, accounting, mask, spec, and hash context"
)]
fn scatter_keys_swwc<K: GroupKey>(
    keys: &[K],
    src_hashes: &[u64],
    dst_flushed: &[FlushedPart<K>],
    dst_flushed_hashes: &[Vec<u64>],
    sb_scattered: &mut [PartitionScatter<K>],
    sb_hashes: &mut [Vec<u64>],
    sb_indices: Option<&mut Vec<u8>>,
    accounting: &mut ScatterAccounting<'_>,
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) -> DataFusionResult<()> {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let indices_cap = sb_indices.as_ref().map_or(0, |v| v.capacity());
    let mut flush = |sb: usize, ks: &[K], hs: &[u64], _: &[()]| -> DataFusionResult<()> {
        let hash_growth = if K::CHEAP_REHASH {
            0
        } else {
            vec_growth_bytes_for(&sb_hashes[sb], hs.len())
        };
        let growth =
            vec_growth_bytes_for(&sb_scattered[sb].keys, ks.len()).saturating_add(hash_growth);
        if growth > 0 {
            let live = estimate_sb_bytes(dst_flushed, sb_scattered)
                .saturating_add(estimate_hash_vecs_bytes(dst_flushed_hashes))
                .saturating_add(estimate_hash_vecs_bytes(sb_hashes))
                .saturating_add(indices_cap);
            accounting.try_grow_with(live.saturating_add(growth))?;
        }
        sb_scattered[sb].keys.extend_from_slice(ks);
        if !K::CHEAP_REHASH {
            sb_hashes[sb].extend_from_slice(hs);
        }
        Ok(())
    };
    if size_of::<K>() <= 16 {
        scatter_swwc_with_hashes::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
            keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            sb_indices,
            |_| (),
            &mut flush,
        )
    } else {
        scatter_swwc_with_hashes::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
            keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            sb_indices,
            |_| (),
            &mut flush,
        )
    }
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) to scatter
/// non-RLE `(keys, hashes)` directly into pre-sized contiguous slabs at
/// per-bucket `cursors`, reusing `src_hashes` with zero key re-hashing.
fn scatter_keys_to_slab_swwc<K: GroupKey>(
    keys: &[K],
    src_hashes: &[u64],
    dst_slabs: (&mut [K], &mut [u64]),
    cursors: &mut [usize; SWWC_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let (keys_slab, hashes_slab) = dst_slabs;
    let flush = |sb: usize, ks: &[K], hs: &[u64], _: &[()]| -> DataFusionResult<()> {
        let pos = cursors[sb];
        let end = pos + ks.len();
        keys_slab[pos..end].copy_from_slice(ks);
        if !K::CHEAP_REHASH {
            hashes_slab[pos..end].copy_from_slice(hs);
        }
        cursors[sb] = end;
        Ok(())
    };
    let res = if size_of::<K>() <= 16 {
        scatter_swwc_with_hashes::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
            keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            None,
            |_| (),
            flush,
        )
    } else {
        scatter_swwc_with_hashes::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
            keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            None,
            |_| (),
            flush,
        )
    };
    debug_assert!(res.is_ok());
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) to scatter
/// RLE `(keys, hashes, run_lens)` directly into pre-sized contiguous slabs at
/// per-bucket `cursors`, reusing `src_hashes` with zero key re-hashing.
#[expect(
    clippy::too_many_arguments,
    reason = "internal RLE slab SWWC dispatcher passing keys, precomputed hashes, run lengths, destination slabs, cursors, mask, spec, and hash context"
)]
fn scatter_rle_to_slab_swwc<K: GroupKey>(
    keys: &[K],
    src_hashes: &[u64],
    run_lens: &[u16],
    dst_slabs: (&mut [K], &mut [u64], &mut [u16]),
    cursors: &mut [usize; SWWC_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let (keys_slab, hashes_slab, run_lens_slab) = dst_slabs;
    let flush = |sb: usize, ks: &[K], hs: &[u64], rls: &[u16]| -> DataFusionResult<()> {
        let pos = cursors[sb];
        let end = pos + ks.len();
        keys_slab[pos..end].copy_from_slice(ks);
        if !K::CHEAP_REHASH {
            hashes_slab[pos..end].copy_from_slice(hs);
        }
        run_lens_slab[pos..end].copy_from_slice(rls);
        cursors[sb] = end;
        Ok(())
    };
    let has_run_lens = !run_lens.is_empty();
    let res = if size_of::<K>() <= 16 {
        scatter_swwc_with_hashes::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
            keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| if has_run_lens { run_lens[i] } else { 1 },
            flush,
        )
    } else {
        scatter_swwc_with_hashes::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
            keys,
            src_hashes,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| if has_run_lens { run_lens[i] } else { 1 },
            flush,
        )
    };
    debug_assert!(res.is_ok());
}

/// Destination buffers borrowed for in-place radix repartitioning.
pub(crate) struct RadixScatterDst<'a, K: GroupKey> {
    /// Pre-cleared flushed sub-buckets (`len == spec.num_buckets`).
    pub(crate) flushed: &'a mut [FlushedPart<K>],
    /// Pre-cleared flushed canonical hashes (`len == spec.num_buckets`).
    pub(crate) flushed_hashes: &'a mut [Vec<u64>],
    /// Pre-cleared scatter sub-buckets (`len == spec.num_buckets`).
    pub(crate) scattered: &'a mut [PartitionScatter<K>],
    /// Pre-cleared scatter canonical hashes (`len == spec.num_buckets`).
    pub(crate) scattered_hashes: &'a mut [Vec<u64>],
    /// Reusable per-row destination bucket indices (`0..spec.num_buckets`).
    pub(crate) indices: &'a mut Vec<u8>,
}

/// Input chunks and radix pass parameters for owned or in-place radix scatter.
pub(crate) struct RadixScatterInput<K: GroupKey> {
    /// Flushed pre-aggregated chunks to repartition.
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Optional precomputed canonical hashes aligned with [`Self::flushed`].
    pub(crate) flushed_hashes: Vec<Vec<u64>>,
    /// Raw scattered chunks to repartition.
    pub(crate) scattered: Vec<PartitionScatter<K>>,
    /// Optional precomputed canonical hashes aligned with [`Self::scattered`].
    pub(crate) scattered_hashes: Vec<Vec<u64>>,
    /// Power-of-two radix bit-slice specification (`num_buckets`, `shift`).
    pub(crate) spec: RadixSplitSpec,
    /// Retained local heap bytes outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// `true` when drained input chunks release from `ctx.ingest_res`;
    /// `false` when they subtract from local `base_bytes`.
    pub(crate) release_ingest: bool,
}

/// Scatters `input` chunks into pre-cleared `dst` buffers (length `spec.num_buckets`,
/// power of two) by `(group_hash >> spec.shift) & (num_buckets - 1)`, carrying
/// canonical hashes into `dst.{flushed_hashes,scattered_hashes}`, stream-freeing
/// each input chunk and charging `+6%` headroom against `tracked`.
///
/// Returns `total_bytes_in_buckets` equal to `estimate_sb_bytes(dst.flushed, dst.scattered)`
/// plus carried hash buffer bytes.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
pub(crate) fn scatter_into_radix_buckets_in_place<K: GroupKey>(
    mut input: RadixScatterInput<K>,
    dst: RadixScatterDst<'_, K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<usize> {
    let spec = input.spec;
    let num_buckets = spec.num_buckets;
    debug_assert_eq!(num_buckets, dst.flushed.len());
    debug_assert!(K::CHEAP_REHASH || num_buckets == dst.flushed_hashes.len());
    debug_assert_eq!(num_buckets, dst.scattered.len());
    debug_assert!(K::CHEAP_REHASH || num_buckets == dst.scattered_hashes.len());
    debug_assert!(num_buckets.is_power_of_two());
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        hasher,
        ingest_res,
        ..
    } = *ctx;
    let num_aggs = aggs.len();
    let key_mask = scatter_spec.key_mask();
    let mask = (num_buckets - 1) as u64;

    let mut accounting = ScatterAccounting {
        tracked,
        base_bytes: input.base_bytes,
        ingest_res: input.release_ingest.then_some(ingest_res),
    };

    let total_flushed: usize = input.flushed.iter().map(|f| f.keys.len()).sum();
    let total_scattered: usize = input.scattered.iter().map(|s| s.keys.len()).sum();
    let flushed_cap = if total_flushed > 0 {
        let base = total_flushed.div_ceil(num_buckets);
        base + base / 16 + 32
    } else {
        0
    };
    let scattered_cap = if total_scattered > 0 {
        let base = total_scattered.div_ceil(num_buckets);
        base + base / 16 + 64
    } else {
        0
    };
    let scattered_has_rle = input.scattered.iter().any(|s| !s.run_lens.is_empty());

    let calc_sb_bytes =
        |fl: &[FlushedPart<K>], fh: &[Vec<u64>], sc: &[PartitionScatter<K>], sh: &[Vec<u64>]| {
            estimate_sb_bytes(fl, sc)
                .saturating_add(estimate_hash_vecs_bytes(fh))
                .saturating_add(estimate_hash_vecs_bytes(sh))
        };

    // Pre-admit initial destination reservations (including carried hash vectors
    // only when `!K::CHEAP_REHASH`) BEFORE allocating any bucket buffer while
    // all input chunks remain charged.
    let mut init_growth = 0usize;
    if flushed_cap > 0 {
        for (b, fl) in dst.flushed.iter().enumerate() {
            init_growth = init_growth
                .saturating_add(pooled_empty_vec_growth_bytes(&fl.keys, flushed_cap))
                .saturating_add(pooled_empty_vec_growth_bytes(
                    &fl.accs,
                    flushed_cap.saturating_mul(num_aggs),
                ));
            if !K::CHEAP_REHASH {
                init_growth = init_growth.saturating_add(pooled_empty_vec_growth_bytes(
                    &dst.flushed_hashes[b],
                    flushed_cap,
                ));
            }
        }
    }
    if scattered_cap > 0 {
        for (b, sp) in dst.scattered.iter().enumerate() {
            init_growth =
                init_growth.saturating_add(pooled_empty_vec_growth_bytes(&sp.keys, scattered_cap));
            if !K::CHEAP_REHASH {
                init_growth = init_growth.saturating_add(pooled_empty_vec_growth_bytes(
                    &dst.scattered_hashes[b],
                    scattered_cap,
                ));
            }
            if scattered_has_rle {
                init_growth = init_growth
                    .saturating_add(pooled_empty_vec_growth_bytes(&sp.run_lens, scattered_cap));
            }
            for col in &sp.cols {
                init_growth = init_growth.saturating_add(estimate_col_growth_bytes(
                    col,
                    sp.keys.len(),
                    scattered_cap,
                ));
            }
        }
    }
    let pre_sb_bytes = calc_sb_bytes(
        dst.flushed,
        dst.flushed_hashes,
        dst.scattered,
        dst.scattered_hashes,
    );
    if init_growth > 0 {
        accounting.try_grow_with(
            pre_sb_bytes
                .saturating_add(dst.indices.capacity())
                .saturating_add(init_growth),
        )?;
    }

    if flushed_cap > 0 {
        for (b, fl) in dst.flushed.iter_mut().enumerate() {
            reserve_empty_vec_pooled(&mut fl.keys, flushed_cap);
            reserve_empty_vec_pooled(&mut fl.accs, flushed_cap * num_aggs);
            if !K::CHEAP_REHASH {
                reserve_empty_vec_pooled(&mut dst.flushed_hashes[b], flushed_cap);
            }
        }
    }
    if scattered_cap > 0 {
        for (b, sp) in dst.scattered.iter_mut().enumerate() {
            reserve_empty_vec_pooled(&mut sp.keys, scattered_cap);
            if !K::CHEAP_REHASH {
                reserve_empty_vec_pooled(&mut dst.scattered_hashes[b], scattered_cap);
            }
            if scattered_has_rle {
                reserve_empty_vec_pooled(&mut sp.run_lens, scattered_cap);
            }
            for col in &mut sp.cols {
                col.reserve(scattered_cap);
            }
        }
    }

    let mut sb_bytes = calc_sb_bytes(
        dst.flushed,
        dst.flushed_hashes,
        dst.scattered,
        dst.scattered_hashes,
    );
    accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    let mut flushed_hashes_iter = input.flushed_hashes.into_iter();
    for chunk in input.flushed.drain(..) {
        let src_fh = flushed_hashes_iter.next().unwrap_or_default();
        let freed = chunk
            .allocated_bytes()
            .saturating_add(src_fh.capacity().saturating_mul(size_of::<u64>()));
        let has_precomputed =
            !K::CHEAP_REHASH && src_fh.len() == chunk.keys.len() && !src_fh.is_empty();
        for (i, &k) in chunk.keys.iter().enumerate() {
            let h = if has_precomputed {
                src_fh[i]
            } else {
                k.mask_key(key_mask).hash_key(store, hasher)
            };
            let sb = spec.bucket_for_hash(h);
            let hash_growth = if K::CHEAP_REHASH {
                0
            } else {
                vec_growth_bytes_for(&dst.flushed_hashes[sb], 1)
            };
            let growth = vec_growth_bytes_for(&dst.flushed[sb].keys, 1)
                .saturating_add(vec_growth_bytes_for(&dst.flushed[sb].accs, num_aggs))
                .saturating_add(hash_growth);
            if growth > 0 {
                sb_bytes = calc_sb_bytes(
                    dst.flushed,
                    dst.flushed_hashes,
                    dst.scattered,
                    dst.scattered_hashes,
                );
                accounting.try_grow_with(
                    sb_bytes
                        .saturating_add(dst.indices.capacity())
                        .saturating_add(growth),
                )?;
            }
            dst.flushed[sb].keys.push(k);
            if !K::CHEAP_REHASH {
                dst.flushed_hashes[sb].push(h);
            }
            if num_aggs > 0 {
                let base = i * num_aggs;
                dst.flushed[sb]
                    .accs
                    .extend_from_slice(&chunk.accs[base..base + num_aggs]);
            }
        }
        // Charge overlapping destination growth BEFORE releasing the drained input chunk.
        sb_bytes = calc_sb_bytes(
            dst.flushed,
            dst.flushed_hashes,
            dst.scattered,
            dst.scattered_hashes,
        );
        accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
        drop(chunk);
        oracle_region_depot().put_vec(src_fh);
        accounting.release_drained(freed);
        accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    }

    let mut scattered_hashes_iter = input.scattered_hashes.into_iter();
    for sp in input.scattered.drain(..) {
        let src_sh = scattered_hashes_iter.next().unwrap_or_default();
        let freed = sp
            .allocated_bytes()
            .saturating_add(src_sh.capacity().saturating_mul(size_of::<u64>()));
        let has_precomputed =
            !K::CHEAP_REHASH && src_sh.len() == sp.keys.len() && !src_sh.is_empty();
        let src_h_slice: &[u64] = if has_precomputed { &src_sh } else { &[] };
        let has_rle = !sp.run_lens.is_empty();
        if !sp.keys.is_empty() {
            if has_rle {
                if num_buckets <= SWWC_MAX_BUCKETS {
                    scatter_rle_swwc(
                        &sp,
                        src_h_slice,
                        dst.flushed,
                        dst.flushed_hashes,
                        dst.scattered,
                        dst.scattered_hashes,
                        dst.indices.capacity(),
                        &mut accounting,
                        key_mask,
                        spec,
                        (store, hasher),
                    )?;
                } else {
                    for (i, &k) in sp.keys.iter().enumerate() {
                        let h = if has_precomputed {
                            src_h_slice[i]
                        } else {
                            k.mask_key(key_mask).hash_key(store, hasher)
                        };
                        let sb = spec.bucket_for_hash(h);
                        let hash_growth = if K::CHEAP_REHASH {
                            0
                        } else {
                            vec_growth_bytes_for(&dst.scattered_hashes[sb], 1)
                        };
                        let growth = vec_growth_bytes_for(&dst.scattered[sb].keys, 1)
                            .saturating_add(vec_growth_bytes_for(&dst.scattered[sb].run_lens, 1))
                            .saturating_add(hash_growth);
                        if growth > 0 {
                            sb_bytes = calc_sb_bytes(
                                dst.flushed,
                                dst.flushed_hashes,
                                dst.scattered,
                                dst.scattered_hashes,
                            );
                            accounting.try_grow_with(
                                sb_bytes
                                    .saturating_add(dst.indices.capacity())
                                    .saturating_add(growth),
                            )?;
                        }
                        let d = &mut dst.scattered[sb];
                        d.keys.push(k);
                        d.run_lens.push(sp.run_lens[i]);
                        if !K::CHEAP_REHASH {
                            dst.scattered_hashes[sb].push(h);
                        }
                    }
                }
            } else if sp.cols.is_empty() {
                // Zero scatter columns (`COUNT(*)` or inline-in-key `u128`): skip `dst.indices` entirely.
                if num_buckets <= SWWC_MAX_BUCKETS {
                    scatter_keys_swwc(
                        &sp.keys,
                        src_h_slice,
                        dst.flushed,
                        dst.flushed_hashes,
                        dst.scattered,
                        dst.scattered_hashes,
                        None,
                        &mut accounting,
                        key_mask,
                        spec,
                        (store, hasher),
                    )?;
                } else {
                    for (i, &k) in sp.keys.iter().enumerate() {
                        let h = if has_precomputed {
                            src_h_slice[i]
                        } else {
                            k.mask_key(key_mask).hash_key(store, hasher)
                        };
                        let sb = spec.bucket_for_hash(h);
                        let hash_growth = if K::CHEAP_REHASH {
                            0
                        } else {
                            vec_growth_bytes_for(&dst.scattered_hashes[sb], 1)
                        };
                        let growth = vec_growth_bytes_for(&dst.scattered[sb].keys, 1)
                            .saturating_add(hash_growth);
                        if growth > 0 {
                            sb_bytes = calc_sb_bytes(
                                dst.flushed,
                                dst.flushed_hashes,
                                dst.scattered,
                                dst.scattered_hashes,
                            );
                            accounting.try_grow_with(
                                sb_bytes
                                    .saturating_add(dst.indices.capacity())
                                    .saturating_add(growth),
                            )?;
                        }
                        dst.scattered[sb].keys.push(k);
                        if !K::CHEAP_REHASH {
                            dst.scattered_hashes[sb].push(h);
                        }
                    }
                }
            } else {
                let prev_lens: Vec<usize> = dst.scattered.iter().map(|b| b.keys.len()).collect();
                dst.indices.clear();
                let idx_growth = pooled_empty_vec_growth_bytes(dst.indices, sp.keys.len());
                if idx_growth > 0 {
                    sb_bytes = calc_sb_bytes(
                        dst.flushed,
                        dst.flushed_hashes,
                        dst.scattered,
                        dst.scattered_hashes,
                    );
                    accounting.try_grow_with(
                        sb_bytes
                            .saturating_add(dst.indices.capacity())
                            .saturating_add(idx_growth),
                    )?;
                }
                reserve_empty_vec_pooled(dst.indices, sp.keys.len());
                accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
                if num_buckets <= SWWC_MAX_BUCKETS {
                    scatter_keys_swwc(
                        &sp.keys,
                        src_h_slice,
                        dst.flushed,
                        dst.flushed_hashes,
                        dst.scattered,
                        dst.scattered_hashes,
                        Some(dst.indices),
                        &mut accounting,
                        key_mask,
                        spec,
                        (store, hasher),
                    )?;
                } else {
                    for (i, &k) in sp.keys.iter().enumerate() {
                        let h = if has_precomputed {
                            src_h_slice[i]
                        } else {
                            k.mask_key(key_mask).hash_key(store, hasher)
                        };
                        let sb = u8::try_from((h >> spec.shift) & mask).expect("bucket fits in u8");
                        dst.indices.push(sb);
                        let sb_idx = usize::from(sb);
                        let hash_growth = if K::CHEAP_REHASH {
                            0
                        } else {
                            vec_growth_bytes_for(&dst.scattered_hashes[sb_idx], 1)
                        };
                        let growth = vec_growth_bytes_for(&dst.scattered[sb_idx].keys, 1)
                            .saturating_add(hash_growth);
                        if growth > 0 {
                            sb_bytes = calc_sb_bytes(
                                dst.flushed,
                                dst.flushed_hashes,
                                dst.scattered,
                                dst.scattered_hashes,
                            );
                            accounting.try_grow_with(
                                sb_bytes
                                    .saturating_add(dst.indices.capacity())
                                    .saturating_add(growth),
                            )?;
                        }
                        dst.scattered[sb_idx].keys.push(k);
                        if !K::CHEAP_REHASH {
                            dst.scattered_hashes[sb_idx].push(h);
                        }
                    }
                }
                // Pre-admit any skew-driven value + validity bitmap growth across
                // destination typed scatter columns and reserve value capacity
                // once BEFORE `scatter_by_indices` runs row-wise pushes.
                let mut col_growth = 0usize;
                for (dst_bucket, &prev_len) in dst.scattered.iter().zip(prev_lens.iter()) {
                    let target_len = dst_bucket.keys.len();
                    if target_len > prev_len {
                        for dst_col in &dst_bucket.cols {
                            col_growth = col_growth.saturating_add(estimate_col_growth_bytes(
                                dst_col, prev_len, target_len,
                            ));
                        }
                    }
                }
                if col_growth > 0 {
                    sb_bytes = calc_sb_bytes(
                        dst.flushed,
                        dst.flushed_hashes,
                        dst.scattered,
                        dst.scattered_hashes,
                    );
                    accounting.try_grow_with(
                        sb_bytes
                            .saturating_add(dst.indices.capacity())
                            .saturating_add(col_growth),
                    )?;
                }
                for (dst_bucket, &prev_len) in dst.scattered.iter_mut().zip(prev_lens.iter()) {
                    let add = dst_bucket.keys.len().saturating_sub(prev_len);
                    if add > 0 {
                        for dst_col in &mut dst_bucket.cols {
                            dst_col.reserve(add);
                        }
                    }
                }
                for (ci, col) in sp.cols.iter().enumerate() {
                    col.scatter_by_indices(dst.indices, dst.scattered, ci);
                }
            }
        }
        // Charge overlapping destination growth BEFORE releasing the drained input chunk.
        sb_bytes = calc_sb_bytes(
            dst.flushed,
            dst.flushed_hashes,
            dst.scattered,
            dst.scattered_hashes,
        );
        accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
        drop(sp);
        oracle_region_depot().put_vec(src_sh);
        accounting.release_drained(freed);
        accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    }
    accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    Ok(sb_bytes)
}

/// Scatters `input` chunks into freshly owned [`RadixBucket`]s (used by the
/// 2-pass `16 -> 16` path so mid-buckets stream-free as each mid-bucket is processed).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
pub(crate) fn scatter_into_owned_buckets<K: GroupKey>(
    mut input: RadixScatterInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
    scratch: &mut MergeScratch<K>,
) -> DataFusionResult<(Vec<RadixBucket<K>>, usize)> {
    let num_buckets = input.spec.num_buckets;
    let mut sb_flushed: Vec<FlushedPart<K>> = (0..num_buckets)
        .map(|_| FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        })
        .collect();
    let mut sb_flushed_hashes: Vec<Vec<u64>> = if K::CHEAP_REHASH {
        Vec::new()
    } else {
        (0..num_buckets).map(|_| Vec::new()).collect()
    };
    let mut sb_scattered: Vec<PartitionScatter<K>> = (0..num_buckets)
        .map(|_| PartitionScatter::new(ctx.scatter_spec))
        .collect();
    let mut sb_scattered_hashes: Vec<Vec<u64>> = if K::CHEAP_REHASH {
        Vec::new()
    } else {
        (0..num_buckets).map(|_| Vec::new()).collect()
    };
    let scratch_other = scratch
        .allocated_bytes()
        .saturating_sub(scratch.sb_indices.capacity());
    input.base_bytes = input.base_bytes.saturating_add(scratch_other);
    let _ = scatter_into_radix_buckets_in_place(
        input,
        RadixScatterDst {
            flushed: &mut sb_flushed,
            flushed_hashes: &mut sb_flushed_hashes,
            scattered: &mut sb_scattered,
            scattered_hashes: &mut sb_scattered_hashes,
            indices: &mut scratch.sb_indices,
        },
        ctx,
        tracked,
    )?;
    let buckets: Vec<RadixBucket<K>> = if K::CHEAP_REHASH {
        sb_flushed
            .into_iter()
            .zip(sb_scattered)
            .map(|(fl, sc)| RadixBucket {
                flushed: fl,
                flushed_hashes: Vec::new(),
                scattered: sc,
                scattered_hashes: Vec::new(),
            })
            .collect()
    } else {
        sb_flushed
            .into_iter()
            .zip(sb_flushed_hashes)
            .zip(sb_scattered.into_iter().zip(sb_scattered_hashes))
            .map(|((fl, fh), (sc, sh))| RadixBucket {
                flushed: fl,
                flushed_hashes: fh,
                scattered: sc,
                scattered_hashes: sh,
            })
            .collect()
    };
    let actual_bytes = estimate_buckets_bytes(&buckets);
    Ok((buckets, actual_bytes))
}

/// Scattered per-bucket flushed chunks paired with their canonical hashes and
/// retained byte total.
struct ScatteredFlushedBuckets<K: GroupKey> {
    /// Per-bucket pre-aggregated flushed chunks.
    flushed: Vec<FlushedPart<K>>,
    /// Per-bucket canonical hashes aligned with [`Self::flushed`].
    hashes: Vec<Vec<u64>>,
    /// Total retained heap bytes across `flushed` and `hashes`.
    bytes: usize,
}

/// Scatters `flushed` pre-aggregated chunks into `spec.num_buckets` owned
/// [`FlushedPart`] buckets and aligned canonical hash vectors, reusing
/// `flushed_hashes` when provided and stream-freeing each input chunk against
/// `accounting`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
fn scatter_flushed_into_buckets<K: GroupKey>(
    flushed: &mut Vec<FlushedPart<K>>,
    flushed_hashes: &mut Vec<Vec<u64>>,
    spec: RadixSplitSpec,
    num_aggs: usize,
    key_mask: u128,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
    accounting: &mut ScatterAccounting<'_>,
) -> DataFusionResult<ScatteredFlushedBuckets<K>> {
    let (store, hasher) = hash_ctx;
    let num_buckets = spec.num_buckets;
    let mut sb_flushed: Vec<FlushedPart<K>> = (0..num_buckets)
        .map(|_| FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        })
        .collect();
    let mut sb_flushed_hashes: Vec<Vec<u64>> = if K::CHEAP_REHASH {
        Vec::new()
    } else {
        (0..num_buckets).map(|_| Vec::new()).collect()
    };
    let total_flushed: usize = flushed.iter().map(|f| f.keys.len()).sum();
    if total_flushed > 0 {
        let base = total_flushed.div_ceil(num_buckets);
        let cap = base + base / 16 + 32;
        let hash_init = if K::CHEAP_REHASH {
            0
        } else {
            cap.saturating_mul(size_of::<u64>())
        };
        let est_init = num_buckets.saturating_mul(
            cap.saturating_mul(size_of::<K>())
                .saturating_add(
                    cap.saturating_mul(num_aggs)
                        .saturating_mul(size_of::<AccSlot>()),
                )
                .saturating_add(hash_init),
        );
        accounting.try_grow_with(est_init)?;
        for (b, fl) in sb_flushed.iter_mut().enumerate() {
            fl.keys.reserve(cap);
            fl.accs.reserve(cap * num_aggs);
            if !K::CHEAP_REHASH {
                sb_flushed_hashes[b].reserve(cap);
            }
        }
    }
    let mut flushed_bytes: usize = sb_flushed
        .iter()
        .map(FlushedPart::allocated_bytes)
        .sum::<usize>()
        .saturating_add(estimate_hash_vecs_bytes(&sb_flushed_hashes));
    accounting.sync_with(flushed_bytes)?;
    let mut src_hashes_iter = flushed_hashes.drain(..);
    for chunk in flushed.drain(..) {
        let src_fh = src_hashes_iter.next().unwrap_or_default();
        let freed = chunk
            .allocated_bytes()
            .saturating_add(src_fh.capacity().saturating_mul(size_of::<u64>()));
        let has_precomputed =
            !K::CHEAP_REHASH && src_fh.len() == chunk.keys.len() && !src_fh.is_empty();
        for (i, &k) in chunk.keys.iter().enumerate() {
            let h = if has_precomputed {
                src_fh[i]
            } else {
                k.mask_key(key_mask).hash_key(store, hasher)
            };
            let sb = spec.bucket_for_hash(h);
            let hash_growth = if K::CHEAP_REHASH {
                0
            } else {
                vec_growth_bytes_for(&sb_flushed_hashes[sb], 1)
            };
            let growth = vec_growth_bytes_for(&sb_flushed[sb].keys, 1)
                .saturating_add(vec_growth_bytes_for(&sb_flushed[sb].accs, num_aggs))
                .saturating_add(hash_growth);
            if growth > 0 {
                flushed_bytes = sb_flushed
                    .iter()
                    .map(FlushedPart::allocated_bytes)
                    .sum::<usize>()
                    .saturating_add(estimate_hash_vecs_bytes(&sb_flushed_hashes));
                accounting.try_grow_with(flushed_bytes.saturating_add(growth))?;
            }
            sb_flushed[sb].keys.push(k);
            if !K::CHEAP_REHASH {
                sb_flushed_hashes[sb].push(h);
            }
            if num_aggs > 0 {
                let base = i * num_aggs;
                sb_flushed[sb]
                    .accs
                    .extend_from_slice(&chunk.accs[base..base + num_aggs]);
            }
        }
        // Charge overlapping destination growth BEFORE releasing the drained input chunk.
        flushed_bytes = sb_flushed
            .iter()
            .map(FlushedPart::allocated_bytes)
            .sum::<usize>()
            .saturating_add(estimate_hash_vecs_bytes(&sb_flushed_hashes));
        accounting.sync_with(flushed_bytes)?;
        drop(chunk);
        oracle_region_depot().put_vec(src_fh);
        accounting.release_drained(freed);
        accounting.sync_with(flushed_bytes)?;
    }
    Ok(ScatteredFlushedBuckets {
        flushed: sb_flushed,
        hashes: sb_flushed_hashes,
        bytes: flushed_bytes,
    })
}

/// Scatters zero-column (`cols.is_empty()`) `input` chunks into a single
/// contiguous [`FlatScatterSlab`] using 2-pass count-then-scatter with
/// stack-resident SWWC bursts (`<= 64` buckets, 1 key slab + 1 canonical hash
/// slab allocation, zero `Vec` doubling reallocs, single key-hash computation).
///
/// Reserves the exact slab size against `tracked` before allocating so OOM
/// fails cleanly with `pool.reserved() == 0` on unwind.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
pub(crate) fn scatter_into_flat_slab<K: GroupKey>(
    mut input: RadixScatterInput<K>,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<FlatRadixOutput<K>> {
    let spec = input.spec;
    let num_buckets = spec.num_buckets;
    debug_assert!(num_buckets.is_power_of_two() && num_buckets <= SWWC_MAX_BUCKETS);
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        hasher,
        ingest_res,
        ..
    } = *ctx;
    debug_assert!(scatter_spec.cols.is_empty());
    let key_mask = scatter_spec.key_mask();

    let mut accounting = ScatterAccounting {
        tracked,
        base_bytes: input.base_bytes,
        ingest_res: input.release_ingest.then_some(ingest_res),
    };

    let ScatteredFlushedBuckets {
        flushed: sb_flushed,
        hashes: sb_flushed_hashes,
        bytes: flushed_bytes,
    } = scatter_flushed_into_buckets(
        &mut input.flushed,
        &mut input.flushed_hashes,
        spec,
        aggs.len(),
        key_mask,
        (store, hasher),
        &mut accounting,
    )?;

    let total_scattered: usize = input.scattered.iter().map(|s| s.keys.len()).sum();
    let has_rle = input.scattered.iter().any(|s| !s.run_lens.is_empty());

    let slab = if total_scattered == 0 {
        for sp in input.scattered.drain(..) {
            let freed = sp.allocated_bytes();
            drop(sp);
            accounting.release_drained(freed);
        }
        FlatScatterSlab::empty(num_buckets)
    } else {
        // Pass 1: build exact per-bucket histogram (caching hashes only when `!K::CHEAP_REHASH`).
        let src_hashes_bytes = if K::CHEAP_REHASH {
            0
        } else {
            total_scattered.saturating_mul(size_of::<u64>())
        };
        let mut src_hashes: Vec<u64> = if K::CHEAP_REHASH {
            Vec::new()
        } else {
            accounting.tracked.sync_exact(
                accounting
                    .base_bytes
                    .saturating_add(flushed_bytes)
                    .saturating_add(src_hashes_bytes),
            )?;
            Vec::with_capacity(total_scattered)
        };
        let mut counts = [0usize; SWWC_MAX_BUCKETS];
        for sp in &input.scattered {
            for &k in &sp.keys {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                if !K::CHEAP_REHASH {
                    src_hashes.push(h);
                }
                counts[spec.bucket_for_hash(h)] += 1;
            }
        }
        let mut offsets = Vec::with_capacity(num_buckets + 1);
        let mut acc = 0usize;
        for &c in &counts[..num_buckets] {
            offsets.push(acc);
            acc += c;
        }
        offsets.push(acc);
        debug_assert_eq!(acc, total_scattered);

        let mut cursors = [0usize; SWWC_MAX_BUCKETS];
        cursors[..num_buckets].copy_from_slice(&offsets[..num_buckets]);

        let per_row_slab_bytes = if K::CHEAP_REHASH {
            size_of::<K>()
        } else {
            size_of::<K>().saturating_add(size_of::<u64>())
        };
        let slab_est_bytes = total_scattered
            .saturating_mul(per_row_slab_bytes)
            .saturating_add(if has_rle {
                total_scattered.saturating_mul(size_of::<u16>())
            } else {
                0
            })
            .saturating_add(offsets.capacity().saturating_mul(size_of::<usize>()));
        accounting.tracked.sync_exact(
            accounting
                .base_bytes
                .saturating_add(flushed_bytes)
                .saturating_add(src_hashes_bytes)
                .saturating_add(slab_est_bytes),
        )?;

        // Single contiguous key (+ optional hash when `!K::CHEAP_REHASH` + optional RLE) slab.
        let mut keys_slab = vec![K::ZERO; total_scattered];
        let mut hashes_slab = if K::CHEAP_REHASH {
            Vec::new()
        } else {
            vec![0u64; total_scattered]
        };
        let mut run_lens_slab = if has_rle {
            vec![0u16; total_scattered]
        } else {
            Vec::new()
        };

        // Pass 2: SWWC-staged scatter directly into pre-sized slabs.
        let mut hash_cursor = 0usize;
        for sp in input.scattered.drain(..) {
            let freed = sp.allocated_bytes();
            let chunk_len = sp.keys.len();
            if chunk_len > 0 {
                let chunk_hashes: &[u64] = if K::CHEAP_REHASH {
                    &[]
                } else {
                    let slice = &src_hashes[hash_cursor..hash_cursor + chunk_len];
                    hash_cursor += chunk_len;
                    slice
                };
                if has_rle {
                    scatter_rle_to_slab_swwc(
                        &sp.keys,
                        chunk_hashes,
                        &sp.run_lens,
                        (&mut keys_slab, &mut hashes_slab, &mut run_lens_slab),
                        &mut cursors,
                        key_mask,
                        spec,
                        (store, hasher),
                    );
                } else {
                    scatter_keys_to_slab_swwc(
                        &sp.keys,
                        chunk_hashes,
                        (&mut keys_slab, &mut hashes_slab),
                        &mut cursors,
                        key_mask,
                        spec,
                        (store, hasher),
                    );
                }
            }
            drop(sp);
            accounting.release_drained(freed);
            accounting.sync_with(
                flushed_bytes
                    .saturating_add(src_hashes_bytes)
                    .saturating_add(slab_est_bytes),
            )?;
        }
        drop(src_hashes);
        for b in 0..num_buckets {
            debug_assert_eq!(cursors[b], offsets[b + 1]);
        }
        FlatScatterSlab {
            keys: keys_slab,
            hashes: hashes_slab,
            run_lens: run_lens_slab,
            offsets,
        }
    };

    let total_bytes = flushed_bytes.saturating_add(slab.allocated_bytes());
    accounting.sync_with(total_bytes)?;
    Ok(FlatRadixOutput {
        flushed: sb_flushed,
        flushed_hashes: sb_flushed_hashes,
        slab,
        total_bytes,
    })
}

/// Scatters one borrowed zero-column mid-bucket slice into a single contiguous
/// [`FlatScatterSlab`] for Pass 2 of 2-level (`16 -> 16`) radix repartitioning,
/// reusing `scattered.hashes` (and `flushed_hashes`) with zero key re-hashing.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
pub(crate) fn scatter_slice_into_flat_slab<K: GroupKey>(
    flushed: Option<(FlushedPart<K>, Vec<u64>)>,
    scattered: ScatteredSlice<'_, K>,
    spec: RadixSplitSpec,
    base_bytes: usize,
    ctx: &MergeContext<'_>,
    tracked: &mut TrackedReservation,
) -> DataFusionResult<FlatRadixOutput<K>> {
    let num_buckets = spec.num_buckets;
    debug_assert!(num_buckets.is_power_of_two() && num_buckets <= SWWC_MAX_BUCKETS);
    debug_assert!(scattered.cols.is_empty());
    let MergeContext {
        aggs,
        scatter_spec,
        store,
        hasher,
        ..
    } = *ctx;
    let key_mask = scatter_spec.key_mask();

    let mut accounting = ScatterAccounting {
        tracked,
        base_bytes,
        ingest_res: None,
    };

    let (mut flushed_vec, mut flushed_hashes_vec) = match flushed {
        Some((f, fh)) if !f.keys.is_empty() => (vec![f], vec![fh]),
        _ => (Vec::new(), Vec::new()),
    };
    let ScatteredFlushedBuckets {
        flushed: sb_flushed,
        hashes: sb_flushed_hashes,
        bytes: flushed_bytes,
    } = scatter_flushed_into_buckets(
        &mut flushed_vec,
        &mut flushed_hashes_vec,
        spec,
        aggs.len(),
        key_mask,
        (store, hasher),
        &mut accounting,
    )?;

    let total_scattered = scattered.keys.len();
    let has_rle = !scattered.run_lens.is_empty();
    let has_precomputed = !K::CHEAP_REHASH
        && scattered.hashes.len() == total_scattered
        && !scattered.hashes.is_empty();
    let slab = if total_scattered == 0 {
        FlatScatterSlab::empty(num_buckets)
    } else {
        let mut counts = [0usize; SWWC_MAX_BUCKETS];
        if has_precomputed {
            for &h in scattered.hashes {
                counts[spec.bucket_for_hash(h)] += 1;
            }
        } else {
            for &k in scattered.keys {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                counts[spec.bucket_for_hash(h)] += 1;
            }
        }
        let mut offsets = Vec::with_capacity(num_buckets + 1);
        let mut acc = 0usize;
        for &c in &counts[..num_buckets] {
            offsets.push(acc);
            acc += c;
        }
        offsets.push(acc);
        debug_assert_eq!(acc, total_scattered);

        let mut cursors = [0usize; SWWC_MAX_BUCKETS];
        cursors[..num_buckets].copy_from_slice(&offsets[..num_buckets]);

        let per_row_slab_bytes = if K::CHEAP_REHASH {
            size_of::<K>()
        } else {
            size_of::<K>().saturating_add(size_of::<u64>())
        };
        let slab_est_bytes = total_scattered
            .saturating_mul(per_row_slab_bytes)
            .saturating_add(if has_rle {
                total_scattered.saturating_mul(size_of::<u16>())
            } else {
                0
            })
            .saturating_add(offsets.capacity().saturating_mul(size_of::<usize>()));
        accounting.tracked.sync_exact(
            accounting
                .base_bytes
                .saturating_add(flushed_bytes)
                .saturating_add(slab_est_bytes),
        )?;

        let mut keys_slab = vec![K::ZERO; total_scattered];
        let mut hashes_slab = if K::CHEAP_REHASH {
            Vec::new()
        } else {
            vec![0u64; total_scattered]
        };
        let mut run_lens_slab = if has_rle {
            vec![0u16; total_scattered]
        } else {
            Vec::new()
        };
        let src_h_slice = if has_precomputed {
            scattered.hashes
        } else {
            &[]
        };
        if has_rle {
            scatter_rle_to_slab_swwc(
                scattered.keys,
                src_h_slice,
                scattered.run_lens,
                (&mut keys_slab, &mut hashes_slab, &mut run_lens_slab),
                &mut cursors,
                key_mask,
                spec,
                (store, hasher),
            );
        } else {
            scatter_keys_to_slab_swwc(
                scattered.keys,
                src_h_slice,
                (&mut keys_slab, &mut hashes_slab),
                &mut cursors,
                key_mask,
                spec,
                (store, hasher),
            );
        }
        for b in 0..num_buckets {
            debug_assert_eq!(cursors[b], offsets[b + 1]);
        }
        FlatScatterSlab {
            keys: keys_slab,
            hashes: hashes_slab,
            run_lens: run_lens_slab,
            offsets,
        }
    };

    let total_bytes = flushed_bytes.saturating_add(slab.allocated_bytes());
    accounting.sync_with(total_bytes)?;
    Ok(FlatRadixOutput {
        flushed: sb_flushed,
        flushed_hashes: sb_flushed_hashes,
        slab,
        total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Float64Array, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};

    use super::*;
    use crate::oracle::vortex_engine::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use crate::oracle::vortex_engine::german_str::{BYTE_HASHER_SEED, StrStore};
    use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};
    use crate::oracle::vortex_engine::memory::IngestReservationPool;
    use crate::oracle::vortex_engine::merge::{
        MERGE_RADIX_SHIFT, MergeContext, execute_merge_partition_with_all_thresholds,
    };
    use crate::oracle::vortex_engine::partitions::PartitionInput;

    /// Verifies 2-pass count-then-scatter single-slab bucket routing, multiset
    /// parity, and reservation release for both non-RLE and mixed RLE chunks.
    #[test]
    fn flat_slab_count_then_scatter_parity_non_rle_and_rle() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::new(Vec::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("c", DataType::Int64, false),
        ]));
        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &schema,
            ingest_res: &ingest_res,
        };

        // 1. Non-RLE 64-way single-slab scatter over multiple chunks.
        let mut expected_non_rle: BTreeMap<u128, usize> = BTreeMap::new();
        let mut chunks = Vec::new();
        for chunk_idx in 0u128..4 {
            let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0u128..300 {
                let k = (chunk_idx * 1000 + i * 7 + 3) % 197;
                sp.keys.push(k);
                *expected_non_rle.entry(k).or_insert(0) += 1;
            }
            chunks.push(sp);
        }
        let spec = RadixSplitSpec {
            num_buckets: 64,
            shift: MERGE_RADIX_SHIFT,
        };
        let mut tracked = TrackedReservation::new("test_flat_non_rle", &pool);
        let out = scatter_into_flat_slab(
            RadixScatterInput {
                flushed: Vec::new(),
                flushed_hashes: Vec::new(),
                scattered: chunks,
                scattered_hashes: Vec::new(),
                spec,
                base_bytes: 0,
                release_ingest: false,
            },
            &ctx,
            &mut tracked,
        )
        .expect("flat slab non-RLE scatter must succeed");

        assert_eq!(out.slab.keys.len(), 1200);
        assert_eq!(out.slab.hashes.capacity(), 0);
        assert!(out.slab.hashes.is_empty());
        assert!(out.slab.run_lens.is_empty());
        assert_eq!(out.slab.offsets.len(), 65);
        let mut actual_non_rle: BTreeMap<u128, usize> = BTreeMap::new();
        for b in 0..64 {
            let slice = out.slab.bucket(b);
            assert!(slice.run_lens.is_empty());
            assert!(slice.hashes.is_empty());
            for &k in slice.keys {
                let h = k.hash_key(&store, &hasher);
                assert_eq!(spec.bucket_for_hash(h), b);
                *actual_non_rle.entry(k).or_insert(0) += 1;
            }
        }
        assert_eq!(actual_non_rle, expected_non_rle);
        drop(out);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);

        // 2. RLE 64-way single-slab scatter (including mixed RLE + non-RLE chunks).
        let mut expected_rle: BTreeMap<u64, u64> = BTreeMap::new();
        let mut sp_rle = PartitionScatter::<u64>::new(&scatter_spec);
        for i in 0u64..250 {
            let k = (i * 13) % 89;
            let rl = u16::try_from((i % 5) + 1).expect("fits in u16");
            sp_rle.keys.push(k);
            sp_rle.run_lens.push(rl);
            *expected_rle.entry(k).or_insert(0) += u64::from(rl);
        }
        let mut sp_plain = PartitionScatter::<u64>::new(&scatter_spec);
        for i in 0u64..75 {
            let k = (i * 11) % 89;
            sp_plain.keys.push(k);
            *expected_rle.entry(k).or_insert(0) += 1;
        }
        let mut tracked_rle = TrackedReservation::new("test_flat_rle", &pool);
        let out_rle = scatter_into_flat_slab(
            RadixScatterInput {
                flushed: Vec::new(),
                flushed_hashes: Vec::new(),
                scattered: vec![sp_rle, sp_plain],
                scattered_hashes: Vec::new(),
                spec,
                base_bytes: 0,
                release_ingest: false,
            },
            &ctx,
            &mut tracked_rle,
        )
        .expect("flat slab RLE scatter must succeed");

        assert_eq!(out_rle.slab.keys.len(), 325);
        assert_eq!(out_rle.slab.run_lens.len(), 325);
        let mut actual_rle: BTreeMap<u64, u64> = BTreeMap::new();
        for b in 0..64 {
            let slice = out_rle.slab.bucket(b);
            assert_eq!(slice.keys.len(), slice.run_lens.len());
            for (&k, &rl) in slice.keys.iter().zip(slice.run_lens.iter()) {
                let h = k.hash_key(&store, &hasher);
                assert_eq!(spec.bucket_for_hash(h), b);
                *actual_rle.entry(k).or_insert(0) += u64::from(rl);
            }
        }
        assert_eq!(actual_rle, expected_rle);
        drop(out_rle);
        drop(tracked_rle);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that the 2-level `16 -> 8` (128-leaf) flat-slab merge path
    /// matches direct-path results identically and releases all reservations.
    #[test]
    fn two_level_16_by_8_128_leaf_parity_and_reservation_cleanup() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let ingest_res = IngestReservationPool::new(Vec::new());
        let key_field = Arc::new(Field::new("k", DataType::Int64, false));
        let key_cols = vec![(0usize, Arc::clone(&key_field))];
        let mut layout = KeyLayout::FixedU64(
            FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
                .expect("FixedU64 schema"),
        );
        let aggs = vec![
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 1,
                input_type: DataType::Int32,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 2,
                input_type: DataType::Int32,
                input_nullable: false,
            },
        ];
        let scatter_spec = ScatterSpec::build_with_inline(
            &aggs,
            &[None, Some((-100, 100)), Some((0, 4096))],
            &key_cols,
            &mut layout,
        );
        let inline = scatter_spec
            .inline_payload
            .as_ref()
            .expect("inline payload active");
        let sum_shift = inline.cols[0].fixed_col.bit_offset;
        let avg_shift = inline.cols[1].fixed_col.bit_offset;

        let output_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("cnt", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &output_schema,
            ingest_res: &ingest_res,
        };

        let make_input = || {
            let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
            for i in 0..1024usize {
                let key = i64::try_from(i % 97).expect("key fits in i64");
                let s_val = i8::try_from(i % 21).expect("s_val fits in i8") - 10;
                let a_val = u16::try_from((i * 17) % 1920).expect("a_val fits in u16");
                let packed = u128::from(key.cast_unsigned())
                    | (u128::from(s_val.cast_unsigned()) << sum_shift)
                    | (u128::from(a_val) << avg_shift);
                sp.keys.push(packed);
            }
            PartitionInput {
                flushed: Vec::new(),
                scattered: vec![sp],
                null_acc: None,
            }
        };

        let KeyLayout::FixedU128(fixed_schema) = &layout else {
            panic!("expected promoted FixedU128 layout");
        };
        let key_sort = |k_opt: Option<u128>, ci: usize| {
            fixed_schema.borrowed_sort_val(k_opt.expect("non-null key"), ci)
        };
        let decode_keys = |ks: &[Option<u128>]| Ok(fixed_schema.decode_u128_keys_opt(ks));

        let collect_map = |batches: &[arrow::record_batch::RecordBatch]| {
            let mut map: BTreeMap<i64, (i64, i64, u64)> = BTreeMap::new();
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                let cs = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("cnt");
                let ss = b
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum");
                let av = b
                    .column(3)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("avg");
                for r in 0..b.num_rows() {
                    assert!(!ss.is_null(r) && !av.is_null(r));
                    let prev = map.insert(
                        ks.value(r),
                        (cs.value(r), ss.value(r), av.value(r).to_bits()),
                    );
                    assert!(prev.is_none(), "duplicate group key in output");
                }
            }
            map
        };

        let mut tracked_direct = TrackedReservation::new("direct", &pool);
        let direct = execute_merge_partition_with_all_thresholds(
            make_input(),
            &ctx,
            &mut tracked_direct,
            (usize::MAX, usize::MAX, usize::MAX),
            &key_sort,
            &decode_keys,
        )
        .expect("direct path");
        drop(tracked_direct);

        let mut tracked_128 = TrackedReservation::new("two_level_16_8", &pool);
        let two_level_128 = execute_merge_partition_with_all_thresholds(
            make_input(),
            &ctx,
            &mut tracked_128,
            (8, 16, usize::MAX),
            &key_sort,
            &decode_keys,
        )
        .expect("2-level 16->8 path");
        drop(tracked_128);

        assert_eq!(collect_map(&two_level_128), collect_map(&direct));
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that OOM during Pass 1 or Pass 2 flat-slab reservation returns
    /// `ResourcesExhausted` and leaves `pool.reserved() == 0` on drop.
    #[test]
    fn flat_slab_oom_releases_all_reservations() {
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
        let ingest_res = IngestReservationPool::new(Vec::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, false),
            Field::new("c", DataType::Int64, false),
        ]));
        let aggs = vec![AggKind::CountStar];
        let scatter_spec = ScatterSpec::build(&aggs);
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            store: &store,
            hasher: &hasher,
            output_schema: &schema,
            ingest_res: &ingest_res,
        };

        let mut sp = PartitionScatter::<u128>::new(&scatter_spec);
        for i in 0u128..512 {
            sp.keys.push(i);
        }
        let spec = RadixSplitSpec {
            num_buckets: 16,
            shift: MERGE_RADIX_SHIFT,
        };
        let mut tracked = TrackedReservation::new("oom_flat", &tight_pool);
        let err = scatter_into_flat_slab(
            RadixScatterInput {
                flushed: Vec::new(),
                flushed_hashes: Vec::new(),
                scattered: vec![sp],
                scattered_hashes: Vec::new(),
                spec,
                base_bytes: 0,
                release_ingest: false,
            },
            &ctx,
            &mut tracked,
        );
        assert!(
            matches!(err, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted on tight pool"
        );
        drop(tracked);
        assert_eq!(tight_pool.reserved(), 0);

        let keys: Vec<u128> = (0u128..512).collect();
        let mut tracked2 = TrackedReservation::new("oom_flat_slice", &tight_pool);
        let err2 = scatter_slice_into_flat_slab(
            None,
            ScatteredSlice {
                keys: &keys,
                hashes: &[],
                run_lens: &[],
                cols: &[],
            },
            RadixSplitSpec {
                num_buckets: 8,
                shift: MERGE_RADIX_SHIFT + 4,
            },
            0,
            &ctx,
            &mut tracked2,
        );
        assert!(
            matches!(err2, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted on Pass 2 tight pool"
        );
        drop(tracked2);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies that [`estimate_col_growth_bytes`] conservatively covers Arrow's
    /// 64-byte-aligned `NullBufferBuilder` allocation when the first `NULL`
    /// arrives at row 512 (`511` non-nulls + `1` null).
    #[test]
    fn estimate_col_growth_bytes_covers_null_bitmap_at_512_row_boundary() {
        let mut col =
            TypedScatterCol::new(crate::oracle::vortex_engine::agg_state::ScatterColKind::I64);
        col.reserve(512);
        let before = col.allocated_bytes();
        let est = estimate_col_growth_bytes(&col, 0, 512);
        let TypedScatterCol::I64(ref mut vec) = col else {
            panic!("expected TypedScatterCol::I64");
        };
        for _ in 0..511 {
            vec.push_opt(Some(7));
        }
        vec.push_opt(None);
        let actual_growth = col.allocated_bytes().saturating_sub(before);
        assert!(
            est >= 128 && est >= actual_growth,
            "expected estimate ({est}) >= 128 and >= actual growth ({actual_growth})"
        );
    }
}
