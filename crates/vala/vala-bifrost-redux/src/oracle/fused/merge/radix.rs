//! Unit tests verifying bounded source-run owner-fold grouped distinct + rider
//! merging under forced refinement thresholds and constrained memory pools.

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::datatypes::DataType;
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use crate::oracle::fused::distinct::{
        DistinctPartitionChunks, DistinctSwwcStage, DistinctWorkerStream,
    };
    use crate::oracle::fused::merge::{
        BYTE_HASHER_SEED, ByteArena, FusedGroupKey, MergeGroupKey, PartitionMergeContext,
        PartitionPlan, RiderChunk, RiderKind, RiderState, merge_partition_with_threshold,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::oracle::memory::MergePhaseGrant;

    type PartitionedRiders = Vec<Vec<RiderChunk<FusedGroupKey>>>;
    type PartitionedDistincts = Vec<Vec<(usize, DistinctPartitionChunks<FusedGroupKey>)>>;

    /// Helper building one partition's rider + distinct chunks from
    /// `(group, distinct_key_opt, value)` rows.
    fn build_partitioned_inputs(
        plan: PartitionPlan,
        rows: &[(&str, Option<&str>, i64)],
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
    ) -> (PartitionedRiders, PartitionedDistincts) {
        let num_parts = plan.num_partitions();
        let mut rider_parts: Vec<RiderChunk<FusedGroupKey>> =
            (0..num_parts).map(|_| RiderChunk::new(3)).collect();
        let mut dist_stream = DistinctWorkerStream::new(plan, false);
        let mut dist_stage = DistinctSwwcStage::new(plan);

        for &(group, dkey, val) in rows {
            let gk = FusedGroupKey::Str(Some(
                arena
                    .push_bytes(group.as_bytes(), hasher)
                    .expect("group bytes fit"),
            ));
            let gh = gk.hash_key(arena, hasher);
            let p = plan.partition_for_hash(gh);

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

            if let Some(dk) = dkey {
                let dv = arena
                    .push_bytes(dk.as_bytes(), hasher)
                    .expect("distinct bytes fit");
                dist_stage.push(gk, gh, dv, dv.hash, arena, &mut dist_stream);
            }
        }
        dist_stage.flush(&mut dist_stream);

        let dist_blocks = dist_stream.finish();
        let rider_out: PartitionedRiders = rider_parts
            .into_iter()
            .map(|chunk| {
                if chunk.is_empty() {
                    Vec::new()
                } else {
                    vec![chunk]
                }
            })
            .collect();
        let dist_out: PartitionedDistincts = dist_blocks
            .into_iter()
            .map(|blocks| {
                if blocks.is_empty() {
                    Vec::new()
                } else {
                    vec![(0usize, DistinctPartitionChunks::Bytes(blocks))]
                }
            })
            .collect();
        (rider_out, dist_out)
    }

    #[test]
    fn owner_fold_preserves_exact_distinct_counts_and_rider_multiplicity() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut arena = ByteArena::new();

        let mut rows: Vec<(&str, Option<&str>, i64)> = vec![
            ("a", Some("x"), 10),
            ("a", Some("x"), 20),
            ("a", Some("y"), 30),
            ("a", None, 40),
            ("b", None, 5),
        ];
        let extra_groups = ["g0", "g1", "g2", "g3", "g4", "g5", "g6", "g7"];
        for g in extra_groups {
            rows.push((g, Some("k1"), 7));
            rows.push((g, Some("k1"), 13));
            rows.push((g, Some("k2"), 20));
            rows.push((g, None, 10));
        }

        let plan = PartitionPlan::default_plan();
        let (rider_parts, dist_parts) = build_partitioned_inputs(plan, &rows, &mut arena, &hasher);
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
        let mut grant =
            MergePhaseGrant::acquire(&pool, "test_owner_fold_merge", 1, 0, None).expect("grant");
        let owner_share = grant.owner_share();
        grant.release_grant();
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
            partition_plan: plan,
            owner_share,
            phase_grant: None,
        };

        // Force bounded 8-way SubSplitFilter owner folding with threshold = 1.
        let mut by_group: HashMap<String, (u64, i64, i64, f64)> = HashMap::new();
        for (rc, dc) in rider_parts.into_iter().zip(dist_parts) {
            let merged = merge_partition_with_threshold(rc, dc, &ctx, 1)
                .expect("forced bounded owner-fold merge succeeds");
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
    fn owner_fold_oom_returns_error_and_releases_memory() {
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
        let plan = PartitionPlan::default_plan();
        let (rider_parts, dist_parts) = build_partitioned_inputs(plan, &rows, &mut arena, &hasher);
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
        let mut grant =
            MergePhaseGrant::acquire(&pool, "test_owner_fold_merge", 1, 0, None).expect("grant");
        let owner_share = grant.owner_share();
        grant.release_grant();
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
            partition_plan: plan,
            owner_share,
            phase_grant: None,
        };

        let mut saw_oom = false;
        for (rc, dc) in rider_parts.into_iter().zip(dist_parts) {
            if rc.is_empty() && dc.is_empty() {
                continue;
            }
            let err = merge_partition_with_threshold(rc, dc, &ctx, 1)
                .expect_err("64-byte pool must trigger OOM on bounded owner fold");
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
