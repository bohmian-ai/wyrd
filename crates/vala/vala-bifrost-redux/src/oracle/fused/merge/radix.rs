//! Safe stack-staged software write-combining (SWWC) radix repartitioning and
//! bucket ownership for high-cardinality `oracle/fused/` merge partitions.
//!
//! Co-routes both rider rows (`RiderChunk<K>`) and `COUNT(DISTINCT)` pair
//! streams (`DistinctPartitionChunks<K>`) by the same group-hash bit slice so
//! every `(group_key, distinct_val)` pair lands in the exact same L2-resident
//! sub-bucket as its group's ordinary rider accumulators.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;

use crate::oracle::fused::distinct::DistinctPartitionChunks;

use super::{
    ByteArena, MergeGroupKey, RadixSplitSpec, RiderChunk, ScatterAccounting, vec_growth_bytes_for,
};

/// SWWC stack-staging burst width for narrow keys (`size_of::<K>() <= 16 B`)
/// at `<= 64` buckets.
const SWWC_BURST_NARROW: usize = 8;

/// SWWC stack-staging burst width for wider keys (`size_of::<K>() > 16 B`)
/// at `<= 64` buckets.
const SWWC_BURST_WIDE: usize = 4;

/// Maximum 1-pass radix sub-bucket fanout supported by stack-resident SWWC
/// staging (within L1 DTLB capacity).
pub(crate) const SWWC_MAX_BUCKETS: usize = 64;

/// Per-bucket grouped `COUNT(DISTINCT)` chunks `(distinct_idx, chunks, total_pairs)`.
pub(crate) type DistinctBucketList<K> = Vec<(usize, DistinctPartitionChunks<K>, usize)>;

/// One L2-resident radix sub-bucket holding co-routed rider rows and
/// `COUNT(DISTINCT)` pair chunks for a slice of `group_hash` bits.
pub(crate) struct RadixBucket<K: MergeGroupKey> {
    /// Ordinary rider rows routed to this sub-bucket.
    pub(crate) riders: RiderChunk<K>,
    /// Grouped `COUNT(DISTINCT)` pair chunks routed to this sub-bucket.
    pub(crate) distinct: DistinctBucketList<K>,
}

impl<K: MergeGroupKey> RadixBucket<K> {
    /// Returns `true` when this bucket holds neither rider rows nor distinct pairs.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.riders.is_empty() && self.distinct.is_empty()
    }

    /// Estimates heap bytes retained by this bucket.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let dist_bytes: usize = self
            .distinct
            .iter()
            .map(|(_, chunks, _)| chunks.allocated_bytes())
            .sum();
        self.riders.allocated_bytes().saturating_add(dist_bytes)
    }
}

/// Estimates total heap bytes held across a slice of radix buckets.
#[must_use]
pub(crate) fn estimate_buckets_bytes<K: MergeGroupKey>(buckets: &[RadixBucket<K>]) -> usize {
    buckets.iter().map(RadixBucket::allocated_bytes).sum()
}

/// Safe stack-staged SWWC scatter loop over `keys`, staging `(key, row_idx)`
/// bursts per destination radix bucket before flushing into `flush_bucket`,
/// polling `cancel` every 4,096 rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// error from `flush_bucket`.
///
/// # Panics
///
/// Panics if `spec.num_buckets > MAX_BUCKETS` or if `keys` is empty.
#[inline]
fn scatter_swwc_staged<K: MergeGroupKey, const MAX_BUCKETS: usize, const BURST: usize>(
    keys: &[K],
    spec: RadixSplitSpec,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    cancel: Option<&CancellationToken>,
    mut flush_bucket: impl FnMut(usize, &[K], &[usize]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    debug_assert!(!keys.is_empty());
    debug_assert!(spec.num_buckets <= MAX_BUCKETS);
    let init_k = keys[0];
    let mut stage_k = [[init_k; BURST]; MAX_BUCKETS];
    let mut stage_idx = [[0usize; BURST]; MAX_BUCKETS];
    let mut stage_len = [0u8; MAX_BUCKETS];

    for (row_idx, &k) in keys.iter().enumerate() {
        if row_idx.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let h = k.hash_key(arena, hasher);
        let sb = spec.bucket_for_hash(h);
        let cur = usize::from(stage_len[sb]);
        stage_k[sb][cur] = k;
        stage_idx[sb][cur] = row_idx;
        if cur + 1 == BURST {
            flush_bucket(sb, &stage_k[sb], &stage_idx[sb])?;
            stage_len[sb] = 0;
        } else {
            stage_len[sb] = u8::try_from(cur + 1).expect("SWWC burst length fits in u8");
        }
    }

    for (sb, &cnt) in stage_len.iter().enumerate().take(spec.num_buckets) {
        let n = usize::from(cnt);
        if n > 0 {
            flush_bucket(sb, &stage_k[sb][..n], &stage_idx[sb][..n])?;
        }
    }
    Ok(())
}

/// Scatters one [`RiderChunk`] into `buckets` using stack-resident SWWC staging,
/// pre-admitting any destination bucket growth through `accounting` BEFORE
/// pushing and polling `cancel` every 4,096 rows.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if destination growth
/// exceeds the query pool or [`DataFusionError::Execution`] on cancellation.
#[expect(
    clippy::too_many_arguments,
    reason = "internal rider scatter helper passing chunk, buckets, tracked byte total, spec, arena, hasher, accounting, and cancel token"
)]
fn scatter_rider_chunk<K: MergeGroupKey>(
    chunk: &RiderChunk<K>,
    buckets: &mut [RadixBucket<K>],
    bucket_bytes: &mut usize,
    spec: RadixSplitSpec,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    accounting: &mut ScatterAccounting<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    if chunk.is_empty() {
        return Ok(());
    }
    let num_riders = chunk.num_riders;
    let flush = |sb: usize, ks: &[K], row_indices: &[usize]| -> DataFusionResult<()> {
        let dst = &mut buckets[sb].riders;
        let key_growth = vec_growth_bytes_for(&dst.keys, ks.len());
        let rider_growth = vec_growth_bytes_for(&dst.riders, row_indices.len() * num_riders);
        let growth = key_growth.saturating_add(rider_growth);
        if growth > 0 {
            accounting.try_grow_with(bucket_bytes.saturating_add(growth))?;
        }
        let before = dst.allocated_bytes();
        dst.keys.extend_from_slice(ks);
        if num_riders > 0 {
            for &row_idx in row_indices {
                let start = row_idx * num_riders;
                dst.riders
                    .extend_from_slice(&chunk.riders[start..start + num_riders]);
            }
        }
        let after = dst.allocated_bytes();
        *bucket_bytes = bucket_bytes.saturating_add(after.saturating_sub(before));
        Ok(())
    };
    if spec.num_buckets <= SWWC_MAX_BUCKETS {
        if size_of::<K>() <= 16 {
            scatter_swwc_staged::<K, SWWC_MAX_BUCKETS, SWWC_BURST_NARROW>(
                &chunk.keys,
                spec,
                arena,
                hasher,
                cancel,
                flush,
            )?;
        } else {
            scatter_swwc_staged::<K, SWWC_MAX_BUCKETS, SWWC_BURST_WIDE>(
                &chunk.keys,
                spec,
                arena,
                hasher,
                cancel,
                flush,
            )?;
        }
    } else {
        for (row_idx, &k) in chunk.keys.iter().enumerate() {
            if row_idx.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let h = k.hash_key(arena, hasher);
            let sb = spec.bucket_for_hash(h);
            let dst = &mut buckets[sb].riders;
            let key_growth = vec_growth_bytes_for(&dst.keys, 1);
            let rider_growth = vec_growth_bytes_for(&dst.riders, num_riders);
            let growth = key_growth.saturating_add(rider_growth);
            if growth > 0 {
                accounting.try_grow_with(bucket_bytes.saturating_add(growth))?;
            }
            let before = dst.allocated_bytes();
            let start = row_idx * num_riders;
            dst.push_row(k, &chunk.riders[start..start + num_riders]);
            let after = dst.allocated_bytes();
            *bucket_bytes = bucket_bytes.saturating_add(after.saturating_sub(before));
        }
    }
    Ok(())
}

/// Scatters a partition's rider chunks and co-routed `COUNT(DISTINCT)` pair
/// chunks into `spec.num_buckets` power-of-two [`RadixBucket`]s, stream-freeing
/// drained chunks and charging actual bucket capacities through `accounting`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any bucket allocation
/// exceeds the query memory pool limit or [`DataFusionError::Execution`] on
/// cancellation.
///
/// # Panics
///
/// Panics in debug builds if `spec.num_buckets` is not a power of two.
#[expect(
    clippy::too_many_arguments,
    reason = "internal radix partition scatter passing rider chunks, distinct chunks, rider count, split spec, arena, hasher, accounting, and cancel token"
)]
pub(crate) fn scatter_partition_into_buckets<K: MergeGroupKey>(
    mut rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    num_riders: usize,
    spec: RadixSplitSpec,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    accounting: &mut ScatterAccounting<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<RadixBucket<K>>> {
    debug_assert!(spec.num_buckets.is_power_of_two());
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_rows: usize = rider_chunks.iter().map(RiderChunk::len).sum();
    let per_bucket_cap = if total_rows > 0 {
        total_rows.div_ceil(spec.num_buckets)
    } else {
        0
    };
    let est_bucket_bytes = spec
        .num_buckets
        .saturating_mul(per_bucket_cap)
        .saturating_mul(
            size_of::<K>()
                .saturating_add(num_riders.saturating_mul(size_of::<super::RiderState>())),
        );
    accounting.sync_with(est_bucket_bytes)?;

    let mut buckets: Vec<RadixBucket<K>> = (0..spec.num_buckets)
        .map(|_| RadixBucket {
            riders: RiderChunk::with_capacity(per_bucket_cap, num_riders),
            distinct: Vec::new(),
        })
        .collect();

    let mut rider_bucket_bytes = estimate_buckets_bytes(&buckets);
    accounting.sync_with(rider_bucket_bytes)?;

    for chunk in rider_chunks.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk.allocated_bytes();
        scatter_rider_chunk(
            &chunk,
            &mut buckets,
            &mut rider_bucket_bytes,
            spec,
            arena,
            hasher,
            accounting,
            cancel,
        )?;
        drop(chunk);
        accounting.release_drained(freed);
        accounting.sync_with(rider_bucket_bytes)?;
    }

    let saved_base = accounting.base_bytes;
    accounting.base_bytes = saved_base.saturating_add(rider_bucket_bytes);
    let mut dist_bucket_bytes = 0usize;

    for (distinct_idx, dchunks) in distinct_chunks {
        let (split_buckets, added_bytes) =
            dchunks.scatter_by_group_bits(spec, arena, hasher, accounting, cancel)?;
        for (sb, sub_chunks) in split_buckets.into_iter().enumerate() {
            let pairs = sub_chunks.total_pairs();
            if pairs > 0 {
                buckets[sb].distinct.push((distinct_idx, sub_chunks, pairs));
            }
        }
        dist_bucket_bytes = dist_bucket_bytes.saturating_add(added_bytes);
        accounting.base_bytes = saved_base
            .saturating_add(rider_bucket_bytes)
            .saturating_add(dist_bucket_bytes);
    }

    accounting.base_bytes = saved_base;
    accounting.sync_exact_with(estimate_buckets_bytes(&buckets))?;
    Ok(buckets)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::datatypes::DataType;
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use crate::oracle::fused::distinct::{
        DISTINCT_PARTITIONS, DistinctPartitionChunks, DistinctSwwcStage, DistinctWorkerStream,
    };
    use crate::oracle::fused::merge::{
        BYTE_HASHER_SEED, ByteArena, FusedGroupKey, MergeGroupKey, PartitionMergeContext,
        RiderChunk, RiderKind, RiderState, merge_partition_with_threshold,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;

    type PartitionedRiders = [Vec<RiderChunk<FusedGroupKey>>; DISTINCT_PARTITIONS];
    type PartitionedDistincts =
        [Vec<(usize, DistinctPartitionChunks<FusedGroupKey>)>; DISTINCT_PARTITIONS];

    /// Helper building one partition's rider + distinct chunks from
    /// `(group, distinct_key_opt, value)` rows.
    fn build_partitioned_inputs(
        rows: &[(&str, Option<&str>, i64)],
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
    ) -> (PartitionedRiders, PartitionedDistincts) {
        let mut rider_parts: [RiderChunk<FusedGroupKey>; DISTINCT_PARTITIONS] =
            std::array::from_fn(|_| RiderChunk::new(3));
        let mut dist_stream = DistinctWorkerStream::new(false);
        let mut dist_stage = DistinctSwwcStage::new();

        for &(group, dkey, val) in rows {
            let gk = FusedGroupKey::Str(Some(
                arena
                    .push_bytes(group.as_bytes(), hasher)
                    .expect("group bytes fit"),
            ));
            let gh = gk.hash_key(arena, hasher);
            let p =
                usize::try_from(gh & ((DISTINCT_PARTITIONS - 1) as u64)).expect("partition fits");

            // Riders: SUM(value), COUNT(*), AVG(value) — EVERY selected row updates riders!
            let row_riders = [
                RiderState::SumI64 {
                    sum: val,
                    has_value: true,
                },
                RiderState::Count(1),
                RiderState::Avg {
                    sum: val as f64,
                    count: 1,
                },
            ];
            rider_parts[p].push_row(gk, &row_riders);

            // Distinct stream: only non-NULL distinct keys enter the dedup stream.
            if let Some(dk) = dkey {
                let dv = arena
                    .push_bytes(dk.as_bytes(), hasher)
                    .expect("distinct bytes fit");
                dist_stage.push(gk, gh, dv, dv.hash, arena, &mut dist_stream);
            }
        }
        dist_stage.flush(&mut dist_stream);

        let dist_blocks = dist_stream.finish();
        let rider_out = std::array::from_fn(|p| {
            let chunk = std::mem::replace(&mut rider_parts[p], RiderChunk::new(3));
            if chunk.is_empty() {
                Vec::new()
            } else {
                vec![chunk]
            }
        });
        let dist_out = std::array::from_fn(|p| {
            let blocks = dist_blocks[p].clone();
            if blocks.is_empty() {
                Vec::new()
            } else {
                vec![(0usize, DistinctPartitionChunks::Bytes(blocks))]
            }
        });
        (rider_out, dist_out)
    }

    #[test]
    fn radix_scatter_preserves_exact_distinct_counts_and_rider_multiplicity() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut arena = ByteArena::new();

        // Acceptance 3.4 dataset + extra groups spanning multiple radix partitions.
        let mut rows: Vec<(&str, Option<&str>, i64)> = vec![
            ("a", Some("x"), 10),
            ("a", Some("x"), 20),
            ("a", Some("y"), 30),
            ("a", None, 40),
            ("b", None, 5),
        ];
        // Add repeated pairs across additional groups so multiple radix partitions are populated.
        let extra_groups = ["g0", "g1", "g2", "g3", "g4", "g5", "g6", "g7"];
        for g in extra_groups {
            rows.push((g, Some("k1"), 7));
            rows.push((g, Some("k1"), 13));
            rows.push((g, Some("k2"), 20));
            rows.push((g, None, 10));
        }

        let (rider_parts, dist_parts) = build_partitioned_inputs(&rows, &mut arena, &hasher);
        let rider_kinds = [
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
            RiderKind::CountStar,
            RiderKind::Avg {
                input_type: DataType::Int64,
            },
        ];
        let ctx = PartitionMergeContext {
            rider_kinds: &rider_kinds,
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
        };

        // Force radix sub-bucketing with threshold = 1 so EVERY non-empty partition exercises scatter.
        let mut by_group: HashMap<String, (u64, i64, i64, f64)> = HashMap::new();
        for (rc, dc) in rider_parts.into_iter().zip(dist_parts) {
            let merged = merge_partition_with_threshold(rc, dc, &ctx, 1)
                .expect("forced radix scatter merge succeeds");
            if !merged.groups.is_empty() {
                assert!(
                    merged.reserved_bytes() > 0 && pool.reserved() >= merged.reserved_bytes(),
                    "live merged groups must retain their memory reservation until dropped"
                );
            }
            for g in &merged.groups {
                let FusedGroupKey::Str(Some(s)) = g.key else {
                    panic!("expected non-null string group key");
                };
                let name = std::str::from_utf8(arena.as_bytes(s))
                    .expect("utf8 group")
                    .to_owned();
                let sum = match g.riders[0] {
                    RiderState::SumI64 { sum, has_value } if has_value => sum,
                    ref other => panic!("unexpected sum state: {other:?}"),
                };
                let cnt = match g.riders[1] {
                    RiderState::Count(c) => c,
                    ref other => panic!("unexpected count state: {other:?}"),
                };
                let avg = match g.riders[2] {
                    RiderState::Avg { sum, count } => sum / (count as f64),
                    ref other => panic!("unexpected avg state: {other:?}"),
                };
                by_group.insert(name, (g.distinct_counts[0], sum, cnt, avg));
            }
            drop(merged);
            assert_eq!(
                pool.reserved(),
                0,
                "dropping MergedPartition releases reservation"
            );
        }

        assert_eq!(by_group.get("a"), Some(&(2, 100, 4, 25.0)));
        assert_eq!(by_group.get("b"), Some(&(0, 5, 1, 5.0)));
        for g in extra_groups {
            assert_eq!(by_group.get(g), Some(&(2, 50, 4, 12.5)));
        }
        assert_eq!(pool.reserved(), 0, "all reservations released after merge");
    }

    #[test]
    fn radix_scatter_oom_returns_error_and_releases_memory() {
        // Tiny memory pool (64 bytes) guarantees OOM during radix scatter.
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut arena = ByteArena::new();

        let rows = [
            ("a", Some("x"), 10),
            ("a", Some("x"), 20),
            ("a", Some("y"), 30),
            ("a", None, 40),
            ("b", None, 5),
        ];
        let (rider_parts, dist_parts) = build_partitioned_inputs(&rows, &mut arena, &hasher);
        let rider_kinds = [
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
            RiderKind::CountStar,
            RiderKind::Avg {
                input_type: DataType::Int64,
            },
        ];
        let ctx = PartitionMergeContext {
            rider_kinds: &rider_kinds,
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
        };

        let mut saw_oom = false;
        for (rc, dc) in rider_parts.into_iter().zip(dist_parts) {
            if rc.is_empty() && dc.is_empty() {
                continue;
            }
            let err = merge_partition_with_threshold(rc, dc, &ctx, 1)
                .expect_err("64-byte pool must trigger OOM on radix scatter");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            saw_oom = true;
            break;
        }
        assert!(saw_oom, "expected at least one non-empty partition to OOM");
        assert_eq!(
            pool.reserved(),
            0,
            "all reservations must settle to 0 after OOM"
        );
    }
}
