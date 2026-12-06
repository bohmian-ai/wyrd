//! Radix staging, software write-combining (SWWC) repartitioning, and bucket
//! ownership for high-cardinality merge partitions.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;

use super::super::count_distinct::DistinctPartitionChunks;
use super::super::german_str::StrStore;
use super::super::key_layout::GroupKey;
use super::super::memory::{ScatterAccounting, TrackedReservation};
use super::super::partitions::{FlushedPart, PartitionScatter, RadixSplitSpec};
use super::MergeContext;
use super::table::MergeScratch;

/// SWWC stack-staging burst width for narrow keys (`size_of::<K>() <= 16 B`)
/// at `<= 64` buckets: `64 × 8 × 16 B = 8 KiB` on stack.
const SWWC_BURST_NARROW: usize = 8;

/// SWWC stack-staging burst width for wide keys (`size_of::<K>() > 16 B`, e.g.
/// `(u128, HashedGermanStr)`) at `<= 64` buckets: `64 × 4 × 32 B = 8 KiB` on stack.
const SWWC_BURST_WIDE: usize = 4;

/// Standard sub-bucket fanout supported by 8/4-burst stack-allocated SWWC staging.
const SWWC_MAX_BUCKETS: usize = 64;

/// High-fanout 128-leaf sub-bucket count supported by 4/2-burst stack-allocated
/// SWWC staging (`128 × 4 × 16 B = 8 KiB` or `128 × 2 × 32 B = 8 KiB` on stack,
/// flushing one full 64 B cache line per bucket).
const SWWC_128_MAX_BUCKETS: usize = 128;

/// SWWC burst width for 128-leaf narrow keys (`size_of::<K>() <= 16 B`: 64 B/burst).
const SWWC_128_BURST_NARROW: usize = 4;

/// SWWC burst width for 128-leaf wide keys (`size_of::<K>() > 16 B`: 64 B/burst).
const SWWC_128_BURST_WIDE: usize = 2;

/// Per-bucket grouped `COUNT(DISTINCT)` chunks `(agg_idx, chunks, total_pairs)`.
pub(crate) type DistinctBucketList<K> = Vec<(usize, DistinctPartitionChunks<K>, usize)>;

/// One radix bucket holding flushed, scattered, and grouped `COUNT(DISTINCT)`
/// chunks routed by a slice of `group_hash` bits.
pub(crate) struct RadixBucket<K: GroupKey> {
    /// Pre-aggregated flushed rows routed to this bucket.
    pub(crate) flushed: FlushedPart<K>,
    /// Raw scattered rows routed to this bucket.
    pub(crate) scattered: PartitionScatter<K>,
    /// Grouped `COUNT(DISTINCT)` chunks routed to this bucket (`(agg_idx, chunks, total_pairs)`).
    pub(crate) distinct: DistinctBucketList<K>,
}

impl<K: GroupKey> RadixBucket<K> {
    /// Returns `true` when this bucket holds no rows and no distinct pairs.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.flushed.keys.is_empty() && self.scattered.keys.is_empty() && self.distinct.is_empty()
    }

    /// Estimates heap bytes retained by this bucket.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let dist_bytes: usize = self
            .distinct
            .iter()
            .map(|(_, d, _)| d.allocated_bytes())
            .sum();
        self.flushed
            .allocated_bytes()
            .saturating_add(self.scattered.allocated_bytes())
            .saturating_add(dist_bytes)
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

/// Shared stack-staged SWWC scatter loop over `keys` with concrete aligned
/// payload `P` (`u16` for RLE run lengths, `()` for non-RLE keys).
///
/// Optional `sb_indices` recording is dispatched strictly outside the row loop.
/// `key_mask` masks off inline payload bits before hashing while preserving the
/// full unmasked key in the destination bucket.
#[inline]
fn scatter_swwc_staged<K: GroupKey, P: Copy, const MAX_BUCKETS: usize, const BURST: usize>(
    keys: &[K],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
    sb_indices: Option<&mut Vec<u8>>,
    payload_at: impl Fn(usize) -> P,
    mut flush_bucket: impl FnMut(usize, &[K], &[P]),
) {
    let (store, hasher) = hash_ctx;
    let init_k = keys[0];
    let init_p = payload_at(0);
    let mut stage_k = [[init_k; BURST]; MAX_BUCKETS];
    let mut stage_p = [[init_p; BURST]; MAX_BUCKETS];
    let mut stage_len = [0u8; MAX_BUCKETS];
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
                flush_bucket(sb, &stage_k[sb], &stage_p[sb]);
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
                flush_bucket(sb, &stage_k[sb], &stage_p[sb]);
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    }
    for (sb, &cnt) in stage_len.iter().enumerate().take(spec.num_buckets) {
        let n = usize::from(cnt);
        if n > 0 {
            flush_bucket(sb, &stage_k[sb][..n], &stage_p[sb][..n]);
        }
    }
}

/// Dispatches narrow vs wide and 64- vs 128-bucket SWWC burst width for RLE
/// `(keys, run_lens)` scatter.
fn scatter_rle_swwc<K: GroupKey>(
    sp: &PartitionScatter<K>,
    sb_scattered: &mut [PartitionScatter<K>],
    key_mask: u128,
    spec: RadixSplitSpec,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
) {
    let flush = |sb: usize, ks: &[K], rls: &[u16]| {
        let dst = &mut sb_scattered[sb];
        dst.keys.extend_from_slice(ks);
        dst.run_lens.extend_from_slice(rls);
    };
    let hash_ctx = (store, hasher);
    if spec.num_buckets <= SWWC_MAX_BUCKETS {
        if size_of::<K>() <= 16 {
            scatter_swwc_staged::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
                &sp.keys,
                key_mask,
                spec,
                hash_ctx,
                None,
                |i| sp.run_lens[i],
                flush,
            );
        } else {
            scatter_swwc_staged::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
                &sp.keys,
                key_mask,
                spec,
                hash_ctx,
                None,
                |i| sp.run_lens[i],
                flush,
            );
        }
    } else if size_of::<K>() <= 16 {
        scatter_swwc_staged::<K, u16, SWWC_128_MAX_BUCKETS, SWWC_128_BURST_NARROW>(
            &sp.keys,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| sp.run_lens[i],
            flush,
        );
    } else {
        scatter_swwc_staged::<K, u16, SWWC_128_MAX_BUCKETS, SWWC_128_BURST_WIDE>(
            &sp.keys,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| sp.run_lens[i],
            flush,
        );
    }
}

/// Dispatches narrow vs wide and 64- vs 128-bucket SWWC burst width for
/// non-RLE key scatter, recording `sb_indices` only when `Some`.
fn scatter_keys_swwc<K: GroupKey>(
    keys: &[K],
    sb_scattered: &mut [PartitionScatter<K>],
    sb_indices: Option<&mut Vec<u8>>,
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    let flush = |sb: usize, ks: &[K], _: &[()]| {
        sb_scattered[sb].keys.extend_from_slice(ks);
    };
    if spec.num_buckets <= SWWC_MAX_BUCKETS {
        if size_of::<K>() <= 16 {
            scatter_swwc_staged::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
                keys,
                key_mask,
                spec,
                hash_ctx,
                sb_indices,
                |_| (),
                flush,
            );
        } else {
            scatter_swwc_staged::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
                keys,
                key_mask,
                spec,
                hash_ctx,
                sb_indices,
                |_| (),
                flush,
            );
        }
    } else if size_of::<K>() <= 16 {
        scatter_swwc_staged::<K, (), SWWC_128_MAX_BUCKETS, SWWC_128_BURST_NARROW>(
            keys,
            key_mask,
            spec,
            hash_ctx,
            sb_indices,
            |_| (),
            flush,
        );
    } else {
        scatter_swwc_staged::<K, (), SWWC_128_MAX_BUCKETS, SWWC_128_BURST_WIDE>(
            keys,
            key_mask,
            spec,
            hash_ctx,
            sb_indices,
            |_| (),
            flush,
        );
    }
}

/// Destination buffers borrowed for in-place radix repartitioning.
pub(crate) struct RadixScatterDst<'a, K: GroupKey> {
    /// Pre-cleared flushed sub-buckets (`len == spec.num_buckets`).
    pub(crate) flushed: &'a mut [FlushedPart<K>],
    /// Pre-cleared scatter sub-buckets (`len == spec.num_buckets`).
    pub(crate) scattered: &'a mut [PartitionScatter<K>],
    /// Reusable per-row destination bucket indices (`0..spec.num_buckets`).
    pub(crate) indices: &'a mut Vec<u8>,
}

/// Input chunks and radix pass parameters for owned or in-place radix scatter.
pub(crate) struct RadixScatterInput<K: GroupKey> {
    /// Flushed pre-aggregated chunks to repartition.
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Raw scattered chunks to repartition.
    pub(crate) scattered: Vec<PartitionScatter<K>>,
    /// Grouped `COUNT(DISTINCT)` chunks to repartition.
    pub(crate) distinct: DistinctBucketList<K>,
    /// Power-of-two radix bit-slice specification (`num_buckets`, `shift`).
    pub(crate) spec: RadixSplitSpec,
    /// Retained local heap bytes outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// `true` when drained input chunks release from `ctx.ingest_res`;
    /// `false` when they subtract from local `base_bytes`.
    pub(crate) release_ingest: bool,
}

/// Scatters `input` chunks into pre-cleared `dst` buffers (length `spec.num_buckets`,
/// power of two) by `(group_hash >> spec.shift) & (num_buckets - 1)`, stream-freeing
/// each input chunk and charging `+6%` headroom against `tracked`.
///
/// Returns `(sb_distinct, total_bytes_in_buckets)` where `total_bytes_in_buckets`
/// equals `estimate_sb_bytes(dst.flushed, dst.scattered) + distinct_bytes`.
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
) -> DataFusionResult<(Vec<DistinctBucketList<K>>, usize)> {
    let spec = input.spec;
    let num_buckets = spec.num_buckets;
    debug_assert_eq!(num_buckets, dst.flushed.len());
    debug_assert_eq!(num_buckets, dst.scattered.len());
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

    if flushed_cap > 0 {
        for fl in dst.flushed.iter_mut() {
            fl.keys.reserve(flushed_cap);
            fl.accs.reserve(flushed_cap * num_aggs);
        }
    }
    if scattered_cap > 0 {
        for sp in dst.scattered.iter_mut() {
            sp.keys.reserve(scattered_cap);
            if scattered_has_rle {
                sp.run_lens.reserve(scattered_cap);
            }
            for col in &mut sp.cols {
                col.reserve(scattered_cap);
            }
        }
    }

    let mut sb_bytes = estimate_sb_bytes(dst.flushed, dst.scattered);
    accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    for chunk in input.flushed.drain(..) {
        let freed = chunk.allocated_bytes();
        for (i, &k) in chunk.keys.iter().enumerate() {
            let h = k.mask_key(key_mask).hash_key(store, hasher);
            let sb = spec.bucket_for_hash(h);
            dst.flushed[sb].keys.push(k);
            if num_aggs > 0 {
                let base = i * num_aggs;
                dst.flushed[sb]
                    .accs
                    .extend_from_slice(&chunk.accs[base..base + num_aggs]);
            }
        }
        drop(chunk);
        accounting.release_drained(freed);
        sb_bytes = estimate_sb_bytes(dst.flushed, dst.scattered);
        accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    }

    for sp in input.scattered.drain(..) {
        let freed = sp.allocated_bytes();
        let has_rle = !sp.run_lens.is_empty();
        if !sp.keys.is_empty() {
            if has_rle {
                if num_buckets <= SWWC_128_MAX_BUCKETS {
                    scatter_rle_swwc(&sp, dst.scattered, key_mask, spec, store, hasher);
                } else {
                    for (i, &k) in sp.keys.iter().enumerate() {
                        let h = k.mask_key(key_mask).hash_key(store, hasher);
                        let sb = spec.bucket_for_hash(h);
                        let d = &mut dst.scattered[sb];
                        d.keys.push(k);
                        d.run_lens.push(sp.run_lens[i]);
                    }
                }
            } else if sp.cols.is_empty() {
                // Zero scatter columns (`COUNT(*)` or inline-in-key `u128`): skip `dst.indices` entirely.
                if num_buckets <= SWWC_128_MAX_BUCKETS {
                    scatter_keys_swwc(
                        &sp.keys,
                        dst.scattered,
                        None,
                        key_mask,
                        spec,
                        (store, hasher),
                    );
                } else {
                    for &k in &sp.keys {
                        let h = k.mask_key(key_mask).hash_key(store, hasher);
                        let sb = spec.bucket_for_hash(h);
                        dst.scattered[sb].keys.push(k);
                    }
                }
            } else {
                dst.indices.clear();
                dst.indices.reserve(sp.keys.len());
                accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
                if num_buckets <= SWWC_128_MAX_BUCKETS {
                    scatter_keys_swwc(
                        &sp.keys,
                        dst.scattered,
                        Some(dst.indices),
                        key_mask,
                        spec,
                        (store, hasher),
                    );
                } else {
                    for &k in &sp.keys {
                        let h = k.mask_key(key_mask).hash_key(store, hasher);
                        let sb = u8::try_from((h >> spec.shift) & mask).expect("bucket fits in u8");
                        dst.indices.push(sb);
                        dst.scattered[usize::from(sb)].keys.push(k);
                    }
                }
                for (ci, col) in sp.cols.iter().enumerate() {
                    col.scatter_by_indices(dst.indices, dst.scattered, ci);
                }
            }
        }
        drop(sp);
        accounting.release_drained(freed);
        sb_bytes = estimate_sb_bytes(dst.flushed, dst.scattered);
        accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    }
    accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;

    let mut sb_distinct: Vec<DistinctBucketList<K>> =
        (0..num_buckets).map(|_| Vec::new()).collect();
    for (agg_idx, dchunks, total_pairs) in input.distinct.drain(..) {
        let freed = dchunks.allocated_bytes();
        let mut dist_accounting = ScatterAccounting {
            tracked: accounting.tracked,
            base_bytes: accounting
                .base_bytes
                .saturating_add(sb_bytes)
                .saturating_add(dst.indices.capacity()),
            ingest_res: accounting.ingest_res,
        };
        let (per_sb, added_bytes) =
            dchunks.scatter_by_group_bits(spec, store, hasher, &mut dist_accounting)?;
        if !input.release_ingest {
            accounting.base_bytes = accounting.base_bytes.saturating_sub(freed);
        }
        sb_bytes = sb_bytes.saturating_add(added_bytes);
        for (sb, chunk) in per_sb.into_iter().enumerate() {
            if !chunk.is_empty() {
                sb_distinct[sb].push((agg_idx, chunk, total_pairs));
            }
        }
    }

    accounting.sync_with(sb_bytes.saturating_add(dst.indices.capacity()))?;
    Ok((sb_distinct, sb_bytes))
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
    let mut sb_scattered: Vec<PartitionScatter<K>> = (0..num_buckets)
        .map(|_| PartitionScatter::new(ctx.scatter_spec))
        .collect();
    let scratch_other = scratch
        .allocated_bytes()
        .saturating_sub(scratch.sb_indices.capacity());
    input.base_bytes = input.base_bytes.saturating_add(scratch_other);
    let (sb_distinct, _) = scatter_into_radix_buckets_in_place(
        input,
        RadixScatterDst {
            flushed: &mut sb_flushed,
            scattered: &mut sb_scattered,
            indices: &mut scratch.sb_indices,
        },
        ctx,
        tracked,
    )?;
    let buckets: Vec<RadixBucket<K>> = sb_flushed
        .into_iter()
        .zip(sb_scattered)
        .zip(sb_distinct)
        .map(|((fl, sc), dist)| RadixBucket {
            flushed: fl,
            scattered: sc,
            distinct: dist,
        })
        .collect();
    let actual_bytes = estimate_buckets_bytes(&buckets);
    Ok((buckets, actual_bytes))
}
