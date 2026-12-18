//! Exact stored-record contracts for integer distinct tile ingestion and
//! worker lane storage admission.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use arrow::array::{Int32Array, Int64Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::memory_pool::GreedyMemoryPool;

use super::*;
use crate::oracle::engine::key::KeyHash;
use crate::oracle::engine::owner::PartitionInput as _;
use crate::oracle::fused::distinct_exec::spec::{DistinctColSpec, FusedDistinctSpec, RiderColSpec};
use crate::oracle::fused::merge::RiderKind;
use crate::oracle::fused::spec::AggregateOutputMode;

/// Every stored record of one finished worker, sorted within its partition.
type Stored = BTreeMap<u32, Vec<Vec<u64>>>;

/// Ingests `(groups, v)` batches through one worker, grouping by `groups`
/// only when `grouped` and carrying `riders` on every pair, and returns the
/// full stored records by partition.
///
/// # Errors
///
/// Returns setup, ingest, finish, or visit failures, and
/// [`DataFusionError::Internal`] when the value type has no distinct kind.
///
/// # Panics
///
/// Panics if the input row count is wrong, if a record is stored outside
/// its routed partition, or if dropping the result leaves any reservation
/// on the pool.
fn ingest_int_distinct(
    grouped: bool,
    riders: &[RiderColSpec],
    batches: &[(&[Option<i32>], &ArrayRef)],
) -> DataFusionResult<Stored> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let data_type = batches[0].1.data_type().clone();
    let spec = FusedDistinctSpec {
        group_cols: [(0, DataType::Int32)][..usize::from(grouped)].to_vec(),
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::from_data_type(&data_type)
                .ok_or_else(|| DataFusionError::Internal("int kind".to_owned()))?,
            data_type: data_type.clone(),
        }],
        riders: riders.to_vec(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false)?);
    let d = &layout.fold.record;
    let (rw, route) = (d.words(), d.route_words.min(d.key_words));
    let mut worker =
        EngineIngestWorker::try_new(layout, 0, 300, 0, 1, &pool, CancellationToken::new())?;
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, true),
        Field::new("v", data_type, true),
    ]));
    let rows: usize = batches.iter().map(|b| b.0.len()).sum();
    for (g, v) in batches {
        let cols: Vec<ArrayRef> = vec![Arc::new(Int32Array::from(g.to_vec())), Arc::clone(v)];
        let batch = RecordBatch::try_new(Arc::clone(&schema), cols)?;
        worker.consume_arrow_batch(&batch)?;
    }
    let res = worker.finish()?;
    assert_eq!(res.input_rows, rows);
    let mut stored = Stored::new();
    for part in 0..1_u32 << res.pbits {
        let recs = stored.entry(part).or_default();
        let mut f = |s: &[u64]| {
            recs.extend(s.chunks_exact(rw).map(<[u64]>::to_vec));
            Ok(ControlFlow::Continue(()))
        };
        res.block_store.visit_partition(part, &mut f)?;
        recs.sort_unstable();
        let routed = |r: &Vec<u64>| KeyHash::of(&r[..route]).partition(res.pbits.into());
        assert!(recs.iter().all(|r| routed(r) == part), "partition {part}");
    }
    drop(res);
    assert_eq!(pool.reserved(), 0, "dropped result releases the pool");
    Ok(stored)
}

/// Signed `(i32 group, i64 distinct)` tiles with null groups and args,
/// duplicate runs, and enough unique pairs to leave table mode store
/// exactly the distinct `[group, distinct, flags, 1]` records.
///
/// # Errors
///
/// Propagates fixture ingest failures.
///
/// # Panics
///
/// Panics if fixture setup fails or stored records differ from expected.
#[test]
fn grouped_int_distinct_tiles_store_exact_records() -> DataFusionResult<()> {
    let groups: Vec<Option<i32>> = (0..60_000)
        .map(|i| (i % 17 != 0).then_some(i % 300 - 150))
        .collect();
    let d: Vec<Option<i64>> = (0..60_000)
        .map(|i| (i % 23 != 0).then_some(i64::from(i / 2) * 7_919 - 9_000))
        .collect();
    let word = |x: Option<i64>| x.map_or(0, i64::cast_unsigned);
    let mut expect = BTreeSet::new();
    for (g, d) in groups.iter().zip(&d) {
        for g in [Some(1), *g] {
            let flags = u64::from(g.is_none()) | (u64::from(d.is_none()) << 1);
            expect.insert(vec![word(g.map(i64::from)), word(*d), flags, 1]);
        }
    }
    let v: ArrayRef = Arc::new(Int64Array::from(d));
    let ones = vec![Some(1); groups.len()];
    let got = ingest_int_distinct(true, &[], &[(&ones, &v), (&groups, &v)])?;
    assert_eq!(got.into_values().flatten().collect::<BTreeSet<_>>(), expect);
    Ok(())
}

/// Global signed and unsigned (above `i64::MAX`) integer distinct tiles
/// with null args and duplicate runs store exactly `[arg, null_flag, 1]`.
///
/// # Errors
///
/// Propagates fixture ingest failures.
///
/// # Panics
///
/// Panics if fixture setup fails or stored records differ from expected.
#[test]
fn global_int_distinct_tiles_store_exact_records() -> DataFusionResult<()> {
    let mix = |i: u64| (i / 3).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let u: Vec<Option<u64>> = (0..60_000).map(|i| (i % 29 != 0).then(|| mix(i))).collect();
    let s: Vec<Option<i64>> = u.iter().map(|x| x.map(u64::cast_signed)).collect();
    let arrays: [ArrayRef; 2] = [
        Arc::new(UInt64Array::from(u.clone())),
        Arc::new(Int64Array::from(s)),
    ];
    let expect: BTreeSet<Vec<u64>> = u
        .iter()
        .map(|x| vec![x.unwrap_or(0), u64::from(x.is_none()), 1])
        .collect();
    assert!(expect.iter().any(|k| k[0] > i64::MAX.cast_unsigned()));
    let nulls = vec![None; u.len()];
    for v in &arrays {
        let got = ingest_int_distinct(false, &[], &[(&nulls, v), (&nulls, v)])?;
        let got: BTreeSet<_> = got.into_values().flatten().collect();
        assert_eq!(got, expect, "{}", v.data_type());
    }
    Ok(())
}

/// All-valid grouped and global integer tiles take the all-valid fast
/// paths and store the same per-partition records, multiplicities, and
/// payloads as the masked paths, which the same rows take when one
/// trailing null-arg row in its own tile gives the column a null buffer;
/// that row adds exactly its one null record.
///
/// # Errors
///
/// Propagates fixture ingest failures.
///
/// # Panics
///
/// Panics if fixture setup fails or fast/masked outputs disagree.
#[test]
fn all_valid_int_distinct_tiles_match_masked_tiles() -> DataFusionResult<()> {
    let rows =
        0..i32::try_from(60 * TILE_ROWS).map_err(|e| DataFusionError::External(Box::new(e)))?;
    let groups: Vec<Option<i32>> = rows.clone().map(|i| Some(i % 300 - 150)).collect();
    let d: Vec<_> = rows
        .map(|i| Some(i64::from(i / 2) * 7_919 - 9_000))
        .collect();
    let masked_groups = [&groups[..], &[Some(1)]].concat();
    let all_valid: ArrayRef = Arc::new(Int64Array::from(d.clone()));
    let masked: ArrayRef = Arc::new(Int64Array::from([d, vec![None]].concat()));
    for (grouped, null_rec) in [(true, vec![1, 0, 2, 1]), (false, vec![0, 1, 1])] {
        let fast = ingest_int_distinct(grouped, &[], &[(&groups, &all_valid)])?;
        let mut slow = ingest_int_distinct(grouped, &[], &[(&masked_groups, &masked)])?;
        let nulls = slow.values().flatten().filter(|r| **r == null_rec).count();
        assert_eq!(nulls, 1, "grouped={grouped}");
        for recs in slow.values_mut() {
            recs.retain(|r| *r != null_rec);
        }
        assert_eq!(slow, fast, "grouped={grouped}");
    }
    Ok(())
}

/// All-valid `(i32 group, i64 distinct)` tiles carrying `SUM` and `COUNT(*)`
/// riders fold runs crossing tile boundaries and pairs repeating across tiles
/// through the typed run loop into exactly the records, rider sums, and row
/// counts the masked per-row loop stores for the same rows; the masked run's
/// one trailing NULL-argument row adds only its own record.
///
/// # Errors
///
/// Propagates fixture ingest failures.
///
/// # Panics
///
/// Panics if ingestion fails, a run stores more than one record, or the
/// typed and masked runs store different records.
#[test]
fn all_valid_grouped_int_rider_runs_match_masked_runs() -> DataFusionResult<()> {
    let riders = [
        RiderColSpec {
            col_idx: Some(1),
            kind: RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
        },
        RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        },
    ];
    let rows =
        0..i32::try_from(60 * TILE_ROWS + 3).map_err(|e| DataFusionError::External(Box::new(e)))?;
    let groups: Vec<Option<i32>> = rows.clone().map(|i| Some((i / 8) % 300 - 150)).collect();
    let d: Vec<_> = rows.map(|i| Some(i64::from((i / 4) % 5_000))).collect();
    let masked_groups = [&groups[..], &[Some(1)]].concat();
    let all_valid: ArrayRef = Arc::new(Int64Array::from(d.clone()));
    let masked: ArrayRef = Arc::new(Int64Array::from([d, vec![None]].concat()));
    let fast = ingest_int_distinct(true, &riders, &[(&groups, &all_valid)])?;
    let mut slow = ingest_int_distinct(true, &riders, &[(&masked_groups, &masked)])?;
    let is_null_arg = |r: &Vec<u64>| r[..3] == [1, 0, 2];
    assert_eq!(
        slow.values().flatten().filter(|r| is_null_arg(r)).count(),
        1
    );
    for recs in slow.values_mut() {
        recs.retain(|r| !is_null_arg(r));
    }
    let stored: usize = fast.values().map(Vec::len).sum();
    assert!(stored <= groups.len() / 4 + 1, "runs fold: {stored}");
    assert_eq!(slow, fast);
    Ok(())
}

/// A worker's prepared lane storage charges the query pool: an ample pool
/// charges the lanes on the first chunk and reuses them unchanged on the
/// next, a pool that admits the opened worker but not its first lane
/// decode refuses on the lane reservation, and dropping either worker
/// settles the pool to zero.
///
/// # Errors
///
/// Propagates a failed fixture, layout, budget, worker, or admitted ingest.
///
/// # Panics
///
/// Panics if a lane charge, refusal, or pool balance differs from the
/// expectation.
#[test]
fn worker_lane_storage_charges_query_pool_on_first_use() -> Result<(), Box<dyn std::error::Error>> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};

    let n = 2 * TILE_ROWS;
    let codes = PrimitiveArray::from_iter((0..n).map(|i| u32::from(i % 2 == 1)));
    let names = VarBinViewArray::from_iter_str(["alpha", "beta"]).into_array();
    let grp = DictArray::try_new(codes.into_array(), names)?;
    let k = PrimitiveArray::from_iter((0_i64..).take(n).map(|i| i / 2 % 4));
    let cols = vec![grp.into_array(), k.into_array()];
    let chunk =
        StructArray::try_new(["grp", "k"].into(), cols, n, Validity::NonNullable)?.into_array();
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false)?);
    let session = crate::oracle::vortex_scan::oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let budget = plan_t1_budget(&layout, 16, 64, 1, &pool)?;
    let open = |pool: &Arc<dyn MemoryPool>| {
        let cancel = CancellationToken::new();
        EngineIngestWorker::try_new_with_budget(Arc::clone(&layout), 0, 16, 1, budget, pool, cancel)
    };
    let lanes = |w: &EngineIngestWorker| -> usize {
        w.col_storages
            .iter()
            .map(PreparedLaneStorage::reserved_bytes)
            .sum()
    };
    let mut worker = open(&pool)?;
    let opened = pool.reserved();
    assert_eq!(lanes(&worker), 0);
    worker.consume_vortex_chunk(chunk.clone(), &session, &mut ctx)?;
    let (charged, cold) = (lanes(&worker), pool.reserved());
    assert!(charged > 0 && cold >= opened + charged, "{charged} {cold}");
    worker.consume_vortex_chunk(chunk.clone(), &session, &mut ctx)?;
    assert_eq!((lanes(&worker), pool.reserved()), (charged, cold));
    drop(worker);
    assert_eq!(pool.reserved(), 0);

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(opened + charged - 1));
    let mut worker = open(&tight)?;
    let err = worker
        .consume_vortex_chunk(chunk, &session, &mut ctx)
        .expect_err("tight pool refuses the first lane decode");
    assert!(err.to_string().contains("DistinctPreparedLane[0]"), "{err}");
    drop(worker);
    assert_eq!(tight.reserved(), 0);
    Ok(())
}

/// A worker on a pool far below the phase's worker storage backs off only
/// through admitted openings: it keeps the fitted partition bits, never
/// opens below the fitted multi-record minimum, and stores every distinct
/// `(group, value)` record exactly once.
///
/// # Errors
///
/// Propagates a failed plan, floor admission, ballast, opening, or ingest.
///
/// # Panics
///
/// Panics if a geometry or record-count assertion fails.
#[test]
fn tight_pool_worker_opens_only_admitted_phase_geometry() -> Result<(), Box<dyn std::error::Error>>
{
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false)?);
    let desc = layout.fold.record.clone();
    let roomy: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let phase = plan_t1_budget(&layout, 1_000_000, 5_000_000, 1, &roomy)?;
    let floor = phase
        .admit_open_bytes(&desc, 0)
        .ok_or("multi-record floor")?;
    assert!(floor >= phase.min_open_bytes.max(T1_PHASE_MIN_BYTES));
    assert!(phase.worker_storage_bytes > 2 * floor, "{phase:?}");
    let region = crate::oracle::memory::RegionDepot::region_bytes;
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(region(floor) + (8 << 20)));
    let ballast =
        datafusion::execution::memory_pool::MemoryConsumer::new("ballast").register(&tight);
    ballast.try_grow(7 << 20)?;
    let mut worker = EngineIngestWorker::try_new_with_budget(
        Arc::clone(&layout),
        0,
        1_000_000,
        1,
        phase,
        &tight,
        CancellationToken::new(),
    )?;
    let opened = worker.t1_storage.0.len() * 8;
    assert!(
        opened >= floor && opened < phase.worker_storage_bytes,
        "{opened}"
    );
    assert_eq!(phase.admit_open_bytes(&desc, opened), Some(opened));
    drop(ballast);
    let n = 4_096_i32;
    let g: Vec<Option<i32>> = (0..n).map(|i| Some(i % 7)).collect();
    let v: ArrayRef = Arc::new(Int64Array::from(
        (0..n).map(|i| i64::from(i % 1_000)).collect::<Vec<_>>(),
    ));
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let cols: Vec<ArrayRef> = vec![Arc::new(Int32Array::from(g)), v];
    let batch = RecordBatch::try_new(schema, cols)?;
    worker.consume_arrow_batch(&batch)?;
    let res = worker.finish()?;
    assert_eq!(res.pbits, phase.common_pbits);
    let unique: BTreeSet<(i32, i32)> = (0..n).map(|i| (i % 7, i % 1_000)).collect();
    assert_eq!(res.block_store.total_records(), unique.len());
    drop(res);
    assert_eq!(tight.reserved(), 0);
    Ok(())
}

/// Recycling per-row and per-tile scratch across element lifetimes keeps
/// the admitted allocation and empties it, so reuse never reallocates.
///
/// # Panics
///
/// Panics if the recycled buffer is not the original, emptied allocation.
#[test]
fn recycle_vec_keeps_allocation_across_lifetimes() {
    let row = String::from("row");
    let mut buf: Vec<&str> = Vec::with_capacity(16);
    buf.push(&row);
    let (ptr, cap) = (buf.as_ptr().cast::<u8>(), buf.capacity());
    let reused: Vec<&'static str> = super::recycle_vec(buf);
    assert!(reused.is_empty());
    assert_eq!(
        (reused.as_ptr().cast::<u8>(), reused.capacity()),
        (ptr, cap)
    );
}

/// Layout, stored records, and `(qualifying_rows, pushed_pairs,
/// hashes_computed)` of one [`ingest_global_text_domains`] run.
type TextDomainRun = (
    Arc<DistinctEngineLayout>,
    BTreeSet<Vec<u64>>,
    (usize, usize, usize),
);

/// Ingests each nullable string slice as a proven full-dictionary domain of
/// one global text `COUNT(DISTINCT)` worker and returns the layout with the
/// stored records and `(qualifying_rows, pushed_pairs, hashes_computed)`,
/// where pushed pairs are stored pairs plus local duplicate hits.
///
/// # Errors
///
/// Propagates a failed setup, ingest, finish, or partition visit.
async fn ingest_global_text_domains(slices: &[&[Option<&str>]]) -> DataFusionResult<TextDomainRun> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false)?);
    let rw = layout.fold.record.words();
    let mut worker = EngineIngestWorker::try_new(
        Arc::clone(&layout),
        0,
        16,
        1024,
        1,
        &pool,
        CancellationToken::new(),
    )?;
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    for slice in slices {
        let values = VarBinViewArray::from_iter_nullable_str(slice.iter().copied()).into_array();
        worker
            .ingest_full_dict_domain_values(&values, 100, false, &mut ctx)
            .await?;
    }
    let res = worker.finish()?;
    let pushed = res.emitted_pairs + res.local_duplicate_hits;
    let counts = (res.qualifying_rows, pushed, res.hashes_computed);
    let mut stored = BTreeSet::new();
    for part in 0..1_u32 << res.pbits {
        let mut f = |s: &[u64]| {
            stored.extend(s.chunks_exact(rw).map(<[u64]>::to_vec));
            Ok(ControlFlow::Continue(()))
        };
        res.block_store.visit_partition(part, &mut f)?;
    }
    Ok((layout, stored, counts))
}

/// Full-dictionary text domains with duplicates across slices, empty
/// strings, and null entries store exactly the records the generic pair
/// emitter writes for every non-null entry, and nulls never qualify.
///
/// # Errors
///
/// Propagates a failed ingestion or emission.
///
/// # Panics
///
/// Panics if a stored record or counter differs from the generic emitter's.
#[tokio::test]
async fn global_text_domain_stores_generic_records_and_skips_nulls() -> DataFusionResult<()> {
    let first: &[Option<&str>] = &[Some("alpha"), Some(""), None, Some("beta")];
    let second: &[Option<&str>] = &[Some("beta"), None, Some("gamma"), Some("")];
    let (layout, stored, (qualifying, pushed, hashed)) =
        ingest_global_text_domains(&[first, second]).await?;
    let mut scratch = vec![0_u64; layout.fold.record.words()];
    let mut expect = BTreeSet::new();
    for text in ["alpha", "", "beta", "gamma"] {
        let fp = layout.fp_keys.fingerprint(text.as_bytes());
        let arg = [DistinctArg {
            words: &fp,
            is_null: false,
        }];
        let fold = &layout.fold;
        emit_distinct_pairs(
            fold,
            &[],
            0,
            &arg,
            &RiderInput::empty(),
            &mut scratch,
            |r| {
                expect.insert(r.to_vec());
                Ok(())
            },
        )?;
    }
    assert_eq!(stored, expect);
    assert_eq!((qualifying, pushed), (6, 6), "one pair per non-null entry");
    assert_eq!(hashed, 6, "only non-null entries are hashed");
    Ok(())
}

/// The domain walk visits valid codes in order, skips invalid ones,
/// refuses a valid code past the fingerprint slice while accepting an
/// invalid one there, and stops on cancellation even past the slice.
///
/// # Errors
///
/// Propagates a walk expected to succeed.
///
/// # Panics
///
/// Panics if a walk result, its visited codes, or its refusal differs from
/// the expected outcome.
#[test]
fn dict_fingerprint_domain_walk_skips_nulls_and_refuses_missing_fps() -> DataFusionResult<()> {
    let fps = [[1, 10], [2, 20], [3, 30], [4, 40]];
    let cancel = CancellationToken::new();
    let walk = |dict_len: usize, valid: fn(u32) -> bool| {
        let domain = DictFingerprintDomain {
            fps: &fps,
            dict_len,
            hashed: 0,
        };
        let mut seen = Vec::new();
        let n = domain.for_each_valid(&cancel, valid, |fp| {
            seen.push(fp[0]);
            Ok(())
        });
        n.map(|n| (n, seen))
    };
    assert_eq!(walk(4, |c| c != 2)?, (3, vec![1, 2, 4]));
    assert_eq!(walk(5, |c| c < 4)?, (4, vec![1, 2, 3, 4]));
    let err = walk(5, |_| true).expect_err("valid code without fingerprint");
    assert!(
        err.to_string().contains("full-dict code 4 missing fp"),
        "{err}"
    );
    cancel.cancel();
    assert!(walk(4, |_| true).is_err(), "cancelled walk stops");
    let unhashed = DictFingerprintDomain {
        fps: &[],
        dict_len: 3 * TILE_ROWS,
        hashed: 0,
    };
    let err = unhashed
        .for_each_valid(&cancel, |_| false, |_| Ok(()))
        .expect_err("cancelled walk past the fingerprints stops");
    assert!(err.to_string().contains("query cancelled"), "{err}");
    Ok(())
}
