//! Radix staging, software write-combining (SWWC) repartitioning, and bucket
//! ownership for high-cardinality merge partitions.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;

use super::super::agg_state::TypedScatterCol;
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

/// Maximum 1-pass radix sub-bucket fanout, strictly within L1 DTLB capacity
/// (64 entries) and supported by 8/4-burst stack-allocated SWWC staging.
pub(crate) const SWWC_MAX_BUCKETS: usize = 64;

/// Borrowed zero-copy view of one leaf bucket's scattered rows, unifying
/// [`PartitionScatter`] (columnar) and [`FlatScatterSlab`] (zero-column slab).
#[derive(Clone, Copy)]
pub(crate) struct ScatteredSlice<'a, K: GroupKey> {
    /// Scattered group keys for this leaf bucket.
    pub(crate) keys: &'a [K],
    /// Optional RLE run lengths aligned with [`Self::keys`].
    pub(crate) run_lens: &'a [u16],
    /// Optional SoA scatter columns (`empty` for zero-column / inline-payload plans).
    pub(crate) cols: &'a [TypedScatterCol],
}

impl<'a, K: GroupKey> ScatteredSlice<'a, K> {
    /// Borrows a [`PartitionScatter`] as a zero-copy [`ScatteredSlice`].
    #[inline]
    pub(crate) fn from_scatter(sp: &'a PartitionScatter<K>) -> Self {
        Self {
            keys: &sp.keys,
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
/// Bucket `b ∈ 0..num_buckets` occupies `keys[offsets[b]..offsets[b + 1]]`
/// (and `run_lens[offsets[b]..offsets[b + 1]]` when RLE run lengths are active).
pub(crate) struct FlatScatterSlab<K: GroupKey> {
    /// Contiguous scattered keys across all buckets.
    pub(crate) keys: Vec<K>,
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
            run_lens: Vec::new(),
            offsets: vec![0; num_buckets + 1],
        }
    }

    /// Borrows bucket `b` as a zero-copy [`ScatteredSlice`].
    #[inline]
    pub(crate) fn bucket(&self, b: usize) -> ScatteredSlice<'_, K> {
        let start = self.offsets[b];
        let end = self.offsets[b + 1];
        let run_lens = if self.run_lens.is_empty() {
            &[]
        } else {
            &self.run_lens[start..end]
        };
        ScatteredSlice {
            keys: &self.keys[start..end],
            run_lens,
            cols: &[],
        }
    }

    /// Estimates heap bytes retained by this contiguous scatter slab.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(self.run_lens.capacity().saturating_mul(size_of::<u16>()))
            .saturating_add(self.offsets.capacity().saturating_mul(size_of::<usize>()))
    }
}

/// Result of zero-column (`cols.is_empty()`) single-slab radix repartitioning.
pub(crate) struct FlatRadixOutput<K: GroupKey> {
    /// Per-bucket flushed pre-aggregated chunks (`len == spec.num_buckets`).
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Single contiguous slab of scattered keys (and optional RLE run lengths).
    pub(crate) slab: FlatScatterSlab<K>,
    /// Per-bucket grouped `COUNT(DISTINCT)` chunks (`len == spec.num_buckets`).
    pub(crate) distinct: Vec<DistinctBucketList<K>>,
    /// Total heap bytes retained across `flushed`, `slab`, and `distinct`.
    pub(crate) total_bytes: usize,
}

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

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) for RLE
/// `(keys, run_lens)` scatter into per-bucket [`PartitionScatter`]s.
fn scatter_rle_swwc<K: GroupKey>(
    sp: &PartitionScatter<K>,
    sb_scattered: &mut [PartitionScatter<K>],
    key_mask: u128,
    spec: RadixSplitSpec,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
) {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let flush = |sb: usize, ks: &[K], rls: &[u16]| {
        let dst = &mut sb_scattered[sb];
        dst.keys.extend_from_slice(ks);
        dst.run_lens.extend_from_slice(rls);
    };
    let hash_ctx = (store, hasher);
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
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) for non-RLE
/// key scatter into per-bucket [`PartitionScatter`]s, recording `sb_indices`
/// only when `Some`.
fn scatter_keys_swwc<K: GroupKey>(
    keys: &[K],
    sb_scattered: &mut [PartitionScatter<K>],
    sb_indices: Option<&mut Vec<u8>>,
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let flush = |sb: usize, ks: &[K], _: &[()]| {
        sb_scattered[sb].keys.extend_from_slice(ks);
    };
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
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) to scatter
/// non-RLE `keys` directly into a pre-sized contiguous `keys_slab` at
/// per-bucket `cursors`.
fn scatter_keys_to_slab_swwc<K: GroupKey>(
    keys: &[K],
    keys_slab: &mut [K],
    cursors: &mut [usize; SWWC_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let flush = |sb: usize, ks: &[K], _: &[()]| {
        let pos = cursors[sb];
        let end = pos + ks.len();
        keys_slab[pos..end].copy_from_slice(ks);
        cursors[sb] = end;
    };
    if size_of::<K>() <= 16 {
        scatter_swwc_staged::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
            keys,
            key_mask,
            spec,
            hash_ctx,
            None,
            |_| (),
            flush,
        );
    } else {
        scatter_swwc_staged::<K, (), SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
            keys,
            key_mask,
            spec,
            hash_ctx,
            None,
            |_| (),
            flush,
        );
    }
}

/// Dispatches narrow vs wide SWWC burst width (`<= 64` buckets) to scatter
/// RLE `(keys, run_lens)` directly into pre-sized contiguous slabs at
/// per-bucket `cursors`.
fn scatter_rle_to_slab_swwc<K: GroupKey>(
    keys: &[K],
    run_lens: &[u16],
    dst_slabs: (&mut [K], &mut [u16]),
    cursors: &mut [usize; SWWC_MAX_BUCKETS],
    key_mask: u128,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
) {
    debug_assert!(spec.num_buckets <= SWWC_MAX_BUCKETS);
    let (keys_slab, run_lens_slab) = dst_slabs;
    let flush = |sb: usize, ks: &[K], rls: &[u16]| {
        let pos = cursors[sb];
        let end = pos + ks.len();
        keys_slab[pos..end].copy_from_slice(ks);
        run_lens_slab[pos..end].copy_from_slice(rls);
        cursors[sb] = end;
    };
    let has_run_lens = !run_lens.is_empty();
    if size_of::<K>() <= 16 {
        scatter_swwc_staged::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
            keys,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| if has_run_lens { run_lens[i] } else { 1 },
            flush,
        );
    } else {
        scatter_swwc_staged::<K, u16, SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
            keys,
            key_mask,
            spec,
            hash_ctx,
            None,
            |i| if has_run_lens { run_lens[i] } else { 1 },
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
                if num_buckets <= SWWC_MAX_BUCKETS {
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
                if num_buckets <= SWWC_MAX_BUCKETS {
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
                if num_buckets <= SWWC_MAX_BUCKETS {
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

/// Scatters `flushed` pre-aggregated chunks into `spec.num_buckets` owned
/// [`FlushedPart`] buckets, stream-freeing each input chunk against `accounting`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
fn scatter_flushed_into_buckets<K: GroupKey>(
    flushed: &mut Vec<FlushedPart<K>>,
    spec: RadixSplitSpec,
    num_aggs: usize,
    key_mask: u128,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
    accounting: &mut ScatterAccounting<'_>,
) -> DataFusionResult<(Vec<FlushedPart<K>>, usize)> {
    let (store, hasher) = hash_ctx;
    let num_buckets = spec.num_buckets;
    let mut sb_flushed: Vec<FlushedPart<K>> = (0..num_buckets)
        .map(|_| FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        })
        .collect();
    let total_flushed: usize = flushed.iter().map(|f| f.keys.len()).sum();
    if total_flushed > 0 {
        let base = total_flushed.div_ceil(num_buckets);
        let cap = base + base / 16 + 32;
        for fl in &mut sb_flushed {
            fl.keys.reserve(cap);
            fl.accs.reserve(cap * num_aggs);
        }
    }
    let mut flushed_bytes: usize = sb_flushed.iter().map(FlushedPart::allocated_bytes).sum();
    accounting.sync_with(flushed_bytes)?;
    for chunk in flushed.drain(..) {
        let freed = chunk.allocated_bytes();
        for (i, &k) in chunk.keys.iter().enumerate() {
            let h = k.mask_key(key_mask).hash_key(store, hasher);
            let sb = spec.bucket_for_hash(h);
            sb_flushed[sb].keys.push(k);
            if num_aggs > 0 {
                let base = i * num_aggs;
                sb_flushed[sb]
                    .accs
                    .extend_from_slice(&chunk.accs[base..base + num_aggs]);
            }
        }
        drop(chunk);
        accounting.release_drained(freed);
        flushed_bytes = sb_flushed.iter().map(FlushedPart::allocated_bytes).sum();
        accounting.sync_with(flushed_bytes)?;
    }
    Ok((sb_flushed, flushed_bytes))
}

/// Scatters grouped `COUNT(DISTINCT)` chunks into `spec.num_buckets` buckets,
/// accounting for newly allocated distinct bytes against `accounting`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
fn scatter_distinct_into_buckets<K: GroupKey>(
    distinct: &mut DistinctBucketList<K>,
    spec: RadixSplitSpec,
    hash_ctx: (&StrStore<'_>, &LocalByteHasher),
    accounting: &mut ScatterAccounting<'_>,
    active_bytes: usize,
    release_ingest: bool,
) -> DataFusionResult<(Vec<DistinctBucketList<K>>, usize)> {
    let (store, hasher) = hash_ctx;
    let num_buckets = spec.num_buckets;
    let mut sb_distinct: Vec<DistinctBucketList<K>> =
        (0..num_buckets).map(|_| Vec::new()).collect();
    let mut distinct_bytes = 0usize;
    for (agg_idx, dchunks, total_pairs) in distinct.drain(..) {
        let freed = dchunks.allocated_bytes();
        let mut dist_accounting = ScatterAccounting {
            tracked: accounting.tracked,
            base_bytes: accounting
                .base_bytes
                .saturating_add(active_bytes)
                .saturating_add(distinct_bytes),
            ingest_res: accounting.ingest_res,
        };
        let (per_sb, added_bytes) =
            dchunks.scatter_by_group_bits(spec, store, hasher, &mut dist_accounting)?;
        if !release_ingest {
            accounting.base_bytes = accounting.base_bytes.saturating_sub(freed);
        }
        distinct_bytes = distinct_bytes.saturating_add(added_bytes);
        for (sb, chunk) in per_sb.into_iter().enumerate() {
            if !chunk.is_empty() {
                sb_distinct[sb].push((agg_idx, chunk, total_pairs));
            }
        }
    }
    Ok((sb_distinct, distinct_bytes))
}

/// Scatters zero-column (`cols.is_empty()`) `input` chunks into a single
/// contiguous [`FlatScatterSlab`] using 2-pass count-then-scatter with
/// stack-resident SWWC bursts (`<= 64` buckets, 1 key slab allocation, zero
/// `Vec` doubling reallocs).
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

    let (sb_flushed, flushed_bytes) = scatter_flushed_into_buckets(
        &mut input.flushed,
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
        // Pass 1: exact per-bucket histogram over input chunks.
        let mut counts = [0usize; SWWC_MAX_BUCKETS];
        for sp in &input.scattered {
            for &k in &sp.keys {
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

        let slab_est_bytes = total_scattered
            .saturating_mul(size_of::<K>())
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

        // Single contiguous allocation (plus optional single RLE run_lens allocation).
        let mut keys_slab = vec![K::ZERO; total_scattered];
        let mut run_lens_slab = if has_rle {
            vec![0u16; total_scattered]
        } else {
            Vec::new()
        };

        // Pass 2: SWWC-staged scatter directly into the pre-sized slab, stream-freeing inputs.
        for sp in input.scattered.drain(..) {
            let freed = sp.allocated_bytes();
            if !sp.keys.is_empty() {
                if has_rle {
                    scatter_rle_to_slab_swwc(
                        &sp.keys,
                        &sp.run_lens,
                        (&mut keys_slab, &mut run_lens_slab),
                        &mut cursors,
                        key_mask,
                        spec,
                        (store, hasher),
                    );
                } else {
                    scatter_keys_to_slab_swwc(
                        &sp.keys,
                        &mut keys_slab,
                        &mut cursors,
                        key_mask,
                        spec,
                        (store, hasher),
                    );
                }
            }
            drop(sp);
            accounting.release_drained(freed);
            accounting.sync_with(flushed_bytes.saturating_add(slab_est_bytes))?;
        }
        for b in 0..num_buckets {
            debug_assert_eq!(cursors[b], offsets[b + 1]);
        }
        FlatScatterSlab {
            keys: keys_slab,
            run_lens: run_lens_slab,
            offsets,
        }
    };

    let active_bytes = flushed_bytes.saturating_add(slab.allocated_bytes());
    let (sb_distinct, distinct_bytes) = scatter_distinct_into_buckets(
        &mut input.distinct,
        spec,
        (store, hasher),
        &mut accounting,
        active_bytes,
        input.release_ingest,
    )?;
    let total_bytes = active_bytes.saturating_add(distinct_bytes);
    accounting.sync_with(total_bytes)?;
    Ok(FlatRadixOutput {
        flushed: sb_flushed,
        slab,
        distinct: sb_distinct,
        total_bytes,
    })
}

/// Scatters one borrowed zero-column mid-bucket slice into a single contiguous
/// [`FlatScatterSlab`] for Pass 2 of 2-level (`16 -> 8` / `16 -> 16`) radix
/// repartitioning.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if memory reservation hits
/// the task pool limit.
pub(crate) fn scatter_slice_into_flat_slab<K: GroupKey>(
    flushed: Option<FlushedPart<K>>,
    scattered: ScatteredSlice<'_, K>,
    mut distinct: DistinctBucketList<K>,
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

    let mut flushed_vec = match flushed {
        Some(f) if !f.keys.is_empty() => vec![f],
        _ => Vec::new(),
    };
    let (sb_flushed, flushed_bytes) = scatter_flushed_into_buckets(
        &mut flushed_vec,
        spec,
        aggs.len(),
        key_mask,
        (store, hasher),
        &mut accounting,
    )?;

    let total_scattered = scattered.keys.len();
    let has_rle = !scattered.run_lens.is_empty();
    let slab = if total_scattered == 0 {
        FlatScatterSlab::empty(num_buckets)
    } else {
        let mut counts = [0usize; SWWC_MAX_BUCKETS];
        for &k in scattered.keys {
            let h = k.mask_key(key_mask).hash_key(store, hasher);
            counts[spec.bucket_for_hash(h)] += 1;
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

        let slab_est_bytes = total_scattered
            .saturating_mul(size_of::<K>())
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
        let mut run_lens_slab = if has_rle {
            vec![0u16; total_scattered]
        } else {
            Vec::new()
        };
        if has_rle {
            scatter_rle_to_slab_swwc(
                scattered.keys,
                scattered.run_lens,
                (&mut keys_slab, &mut run_lens_slab),
                &mut cursors,
                key_mask,
                spec,
                (store, hasher),
            );
        } else {
            scatter_keys_to_slab_swwc(
                scattered.keys,
                &mut keys_slab,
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
            run_lens: run_lens_slab,
            offsets,
        }
    };

    let active_bytes = flushed_bytes.saturating_add(slab.allocated_bytes());
    let (sb_distinct, distinct_bytes) = scatter_distinct_into_buckets(
        &mut distinct,
        spec,
        (store, hasher),
        &mut accounting,
        active_bytes,
        false,
    )?;
    let total_bytes = active_bytes.saturating_add(distinct_bytes);
    accounting.sync_with(total_bytes)?;
    Ok(FlatRadixOutput {
        flushed: sb_flushed,
        slab,
        distinct: sb_distinct,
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
            memory_pool: &pool,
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
                scattered: chunks,
                distinct: Vec::new(),
                spec,
                base_bytes: 0,
                release_ingest: false,
            },
            &ctx,
            &mut tracked,
        )
        .expect("flat slab non-RLE scatter must succeed");

        assert_eq!(out.slab.keys.len(), 1200);
        assert!(out.slab.run_lens.is_empty());
        assert_eq!(out.slab.offsets.len(), 65);
        let mut actual_non_rle: BTreeMap<u128, usize> = BTreeMap::new();
        for b in 0..64 {
            let slice = out.slab.bucket(b);
            assert!(slice.run_lens.is_empty());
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
                scattered: vec![sp_rle, sp_plain],
                distinct: Vec::new(),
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
            memory_pool: &pool,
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
                distinct: Vec::new(),
                null_acc: None,
                null_distinct: Vec::new(),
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
            memory_pool: &tight_pool,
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
                scattered: vec![sp],
                distinct: Vec::new(),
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
                run_lens: &[],
                cols: &[],
            },
            Vec::new(),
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
}
