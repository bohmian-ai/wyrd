//! Exact stored-record contracts for integer distinct tile ingestion and
//! worker lane storage admission.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use arrow::array::{Int32Array, Int64Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::memory_pool::GreedyMemoryPool;

use super::*;
use crate::fused::distinct_exec::spec::{DistinctColSpec, FusedDistinctSpec, RiderColSpec};
use crate::fused::merge::RiderKind;
use crate::fused::spec::AggregateOutputMode;
use crate::storage::dictionary::key::KeyHash;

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
    Ok(ingest_int_distinct_with_pushes(grouped, riders, batches)?.0)
}

/// Exact output records and worker-owned fixed-batch push counters for one
/// integer distinct run.
///
/// # Errors
///
/// Propagates setup, ingest, finish, or visit failures.
fn ingest_int_distinct_with_pushes(
    grouped: bool,
    riders: &[RiderColSpec],
    batches: &[(&[Option<i32>], &ArrayRef)],
) -> DataFusionResult<(Stored, [usize; 3])> {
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
    let d = layout.fold.record.clone();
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
    let pushes = res.fixed_batch_pushes;
    let mut stored = Stored::new();
    for part in 0..1_u32 << res.pbits {
        let recs = stored.entry(part).or_default();
        let mut f = |s: &[u64]| {
            recs.extend(s.chunks_exact(rw).map(<[u64]>::to_vec));
            Ok(ControlFlow::Continue(()))
        };
        res.visit_partition(&d, part, &mut f)?;
        recs.sort_unstable();
        let routed = |r: &Vec<u64>| KeyHash::of(&r[..route]).partition(res.pbits.into());
        assert!(recs.iter().all(|r| routed(r) == part), "partition {part}");
    }
    drop(res);
    assert_eq!(pool.reserved(), 0, "dropped result releases the pool");
    Ok((stored, pushes))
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
    let session = crate::vortex_scan::oracle_vortex_session();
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
    let region = crate::resources::memory::RegionDepot::region_bytes;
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
    assert_eq!(res.emitted_pairs, unique.len());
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
        res.visit_partition(&layout.fold.record, part, &mut f)?;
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

/// Builds a Vortex chunk of `(grp: DictArray<u32, VarBinView>, uid: Int64)` rows.
fn make_dict_int_chunk(
    codes: &[u32],
    dict: &[&str],
    g_valid: &[bool],
    uids: &[Option<i64>],
) -> VortexArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;

    let dict_arr = DictArray::try_new(
        PrimitiveArray::new(
            Buffer::from_iter(codes.iter().copied()),
            Validity::from_iter(g_valid.iter().copied()),
        )
        .into_array(),
        VarBinViewArray::from_iter_str(dict.iter().copied()).into_array(),
    )
    .expect("dict")
    .into_array();
    let uid_arr = PrimitiveArray::new(
        Buffer::from_iter(uids.iter().map(|u| u.unwrap_or(0))),
        Validity::from_iter(uids.iter().map(Option::is_some)),
    )
    .into_array();
    StructArray::try_new(
        FieldNames::from(["grp", "uid"]),
        vec![dict_arr, uid_arr],
        codes.len(),
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array()
}

/// Verifies `15/16/17` and `31/32/33` closed-record counts flush partial and
/// full `T1FixedBatch` chunks identically to the reference set for no-rider
/// grouped integer tiles, mid-batch `T1` bypass preserves every suffix record,
/// and global integer distinct stays outside the fixed batcher.
///
/// # Errors
///
/// Propagates fixture ingest failures.
///
/// # Panics
///
/// Panics if stored records, bypass parity, or batch participation counters
/// diverge from expected.
#[test]
fn batched_grouped_int_boundaries_bypass_and_excluded_global() -> DataFusionResult<()> {
    for &n in &[15_usize, 16, 17, 31, 32, 33, 64] {
        let g: Vec<Option<i32>> = (0..n)
            .map(|i| Some(i32::try_from(i).expect("i32")))
            .collect();
        let d: Vec<Option<i64>> = (0..n)
            .map(|i| Some(i64::try_from(i * 31 + 7).expect("i64")))
            .collect();
        let v: ArrayRef = Arc::new(Int64Array::from(d.clone()));
        let (got, pushes) = ingest_int_distinct_with_pushes(true, &[], &[(&g, &v)])?;
        let mut actual: Vec<Vec<u64>> = got.into_values().flatten().collect();
        actual.sort_unstable();
        let mut expect: Vec<Vec<u64>> = g
            .iter()
            .zip(&d)
            .map(|(gi, di)| {
                vec![
                    i64::from(gi.expect("g")).cast_unsigned(),
                    di.expect("d").cast_unsigned(),
                    0,
                    1,
                ]
            })
            .collect();
        expect.sort_unstable();
        assert_eq!(actual, expect, "n={n}");
        assert_eq!(pushes, [n, 0, 0], "grouped int n={n} must batch");
    }

    // Trigger T1 bypass mid-chunk with many distinct keys.
    let n = 40_000_usize;
    let g: Vec<Option<i32>> = (0..n)
        .map(|i| Some(i32::try_from(i % 257).expect("i32")))
        .collect();
    let d: Vec<Option<i64>> = (0..n)
        .map(|i| Some(i64::try_from(i).expect("i64")))
        .collect();
    let v: ArrayRef = Arc::new(Int64Array::from(d.clone()));
    let (got, pushes) = ingest_int_distinct_with_pushes(true, &[], &[(&g, &v)])?;
    let mut actual: Vec<Vec<u64>> = got.into_values().flatten().collect();
    actual.sort_unstable();
    let mut expect: Vec<Vec<u64>> = g
        .iter()
        .zip(&d)
        .map(|(gi, di)| {
            vec![
                i64::from(gi.expect("g")).cast_unsigned(),
                di.expect("d").cast_unsigned(),
                0,
                1,
            ]
        })
        .collect();
    expect.sort_unstable();
    assert_eq!(actual, expect);
    assert_eq!(pushes[0], n, "mid-batch bypass keeps batching contract");

    // Global integer distinct is intentionally excluded from T1FixedBatch.
    let nulls = vec![None; 33];
    let v33: ArrayRef = Arc::new(Int64Array::from((0..33_i64).map(Some).collect::<Vec<_>>()));
    let (_, global_pushes) = ingest_int_distinct_with_pushes(false, &[], &[(&nulls, &v33)])?;
    assert_eq!(global_pushes, [0, 0, 0], "global int stays unbatched");
    Ok(())
}

/// Verifies batched closed rider runs across `15/16/17` and `31/32/33`
/// boundaries, cross-tile carried pairs (never flushed early at tile end),
/// widened `SUM`/`AVG`/`COUNT(*)` folding, `SUM` overflow error propagation,
/// and unlifted (`> 8` word) exclusion.
///
/// # Errors
///
/// Propagates non-overflow ingest failures.
///
/// # Panics
///
/// Panics if run counts, rider sums/counts, overflow refusal, or batch
/// participation counters diverge.
#[test]
fn batched_grouped_int_riders_carry_boundaries_and_overflow() -> DataFusionResult<()> {
    let sum_count = [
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
    let avg_count = [
        RiderColSpec {
            col_idx: Some(1),
            kind: RiderKind::Avg {
                input_type: DataType::Int64,
            },
        },
        RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        },
    ];
    for &closed in &[15_usize, 16, 17, 31, 32, 33] {
        let total_runs = closed + 1;
        let g: Vec<Option<i32>> = (0..total_runs)
            .map(|i| Some(i32::try_from(i).expect("i32")))
            .collect();
        let d: Vec<Option<i64>> = (0..total_runs)
            .map(|i| Some(i64::try_from(i + 1).expect("i64")))
            .collect();
        let v: ArrayRef = Arc::new(Int64Array::from(d));
        for riders in [&sum_count[..], &avg_count[..]] {
            let (got, pushes) = ingest_int_distinct_with_pushes(true, riders, &[(&g, &v)])?;
            assert_eq!(got.values().map(Vec::len).sum::<usize>(), total_runs);
            assert_eq!(
                pushes[1], closed,
                "closed={closed} stages only closed runs, never open carry"
            );
        }
    }

    // Cross-tile repeated pair with SUM + COUNT(*) (width 7) and AVG + COUNT(*) (width 8):
    // tile 1 ends with (7, 70), tile 2 continues (7, 70) for 3 more rows then (8, 80).
    let g1 = [Some(1), Some(7), Some(7)];
    let d1: ArrayRef = Arc::new(Int64Array::from(vec![Some(10), Some(70), Some(70)]));
    let g2 = [Some(7), Some(7), Some(7), Some(8)];
    let d2: ArrayRef = Arc::new(Int64Array::from(vec![
        Some(70),
        Some(70),
        Some(70),
        Some(80),
    ]));
    let (got, pushes) =
        ingest_int_distinct_with_pushes(true, &sum_count, &[(&g1, &d1), (&g2, &d2)])?;
    let all: Vec<Vec<u64>> = got.into_values().flatten().collect();
    assert_eq!(all.len(), 3, "cross-tile pair folds to one record");
    let rec7 = all
        .iter()
        .find(|r| r[0] == 7 && r[1] == 70)
        .expect("pair (7,70)");
    assert_eq!(rec7[3], 350, "SUM across both tiles");
    assert_eq!(rec7[4], 5, "COUNT(*) across both tiles");
    assert_eq!(pushes[1], 2, "only (1,10) and (7,70) closed via batch");

    let (got_avg, avg_pushes) =
        ingest_int_distinct_with_pushes(true, &avg_count, &[(&g1, &d1), (&g2, &d2)])?;
    let avg_all: Vec<Vec<u64>> = got_avg.into_values().flatten().collect();
    let avg7 = avg_all
        .iter()
        .find(|r| r[0] == 7 && r[1] == 70)
        .expect("avg pair (7,70)");
    assert_eq!(f64::from_bits(avg7[3]).to_bits(), 350.0_f64.to_bits());
    assert_eq!((avg7[4], avg7[5], avg_pushes[1]), (5, 5, 2));

    // SUM(i64) overflow wraps identically to the scalar rider fold.
    let g_ov = [Some(1), Some(1), Some(2)];
    let d_ov: ArrayRef = Arc::new(Int64Array::from(vec![
        Some(i64::MAX),
        Some(i64::MAX),
        Some(1),
    ]));
    let (ov, _) = ingest_int_distinct_with_pushes(true, &sum_count[..1], &[(&g_ov, &d_ov)])?;
    let ov_rec = ov
        .values()
        .flatten()
        .find(|r| r[0] == 1)
        .expect("overflow pair");
    assert_eq!(ov_rec[3], i64::MAX.wrapping_add(i64::MAX).cast_unsigned());

    // Unlifted (> 8 word) rider record (SUM + AVG + COUNT(*)) stays off T1FixedBatch.
    let wide_riders = [
        sum_count[0].clone(),
        avg_count[0].clone(),
        sum_count[1].clone(),
    ];
    let g_w = [Some(1), Some(2), Some(3)];
    let d_w: ArrayRef = Arc::new(Int64Array::from(vec![Some(10), Some(20), Some(30)]));
    let (got_w, pushes_w) = ingest_int_distinct_with_pushes(true, &wide_riders, &[(&g_w, &d_w)])?;
    assert_eq!(got_w.values().map(Vec::len).sum::<usize>(), 3);
    assert_eq!(pushes_w[1], 0, "unlifted width stays off T1FixedBatch");
    Ok(())
}

/// Verifies `TypedPairTile::push_batched` over `15/16/17` and `31/32/33`
/// distinct pairs, forced hash collisions, cross-part equal strings with
/// different dictionary codes, and nullable group/argument flags.
///
/// # Errors
///
/// Propagates Vortex fixture or ingest failures.
///
/// # Panics
///
/// Panics if stored records, representative counts, or batch pushes diverge.
#[test]
fn batched_dict_group_pairs_collisions_reps_and_boundaries() -> DataFusionResult<()> {
    use vortex::array::VortexSessionExecute as _;

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false)?);
    let rw = layout.fold.record.words();
    let kw = layout.fold.record.key_words;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();

    for &n in &[15_usize, 16, 17, 31, 32, 33] {
        let words: Vec<String> = (0..n).map(|i| format!("k{i:03}")).collect();
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let codes: Vec<u32> = (0..n).map(|i| u32::try_from(i).expect("u32")).collect();
        let g_valid = vec![true; n];
        let uids: Vec<Option<i64>> = (0..n)
            .map(|i| Some(i64::try_from(i).expect("i64")))
            .collect();
        let chunk = make_dict_int_chunk(&codes, &refs, &g_valid, &uids);
        let mut w = EngineIngestWorker::try_new(
            Arc::clone(&layout),
            0,
            64,
            0,
            1,
            &pool,
            CancellationToken::new(),
        )?;
        w.consume_vortex_chunk(chunk, &session, &mut ctx)?;
        let res = w.finish()?;
        let pushes = res.fixed_batch_pushes;
        let mut count = 0_usize;
        for p in 0..1_u32 << res.pbits {
            res.visit_partition(&layout.fold.record, p, &mut |s| {
                count += s.chunks_exact(rw).len();
                Ok(ControlFlow::Continue(()))
            })?;
        }
        assert_eq!(count, n, "n={n}");
        assert_eq!(pushes[2], n, "dict pair n={n} must batch");
    }

    // Forced hash collision + equal strings under reversed dictionary codes + nulls.
    let mut w = EngineIngestWorker::try_new(
        Arc::clone(&layout),
        0,
        64,
        0,
        1,
        &pool,
        CancellationToken::new(),
    )?;
    w.set_forced_composite_hash(Some(0xDEAD_BEEF));
    let c1 = make_dict_int_chunk(
        &[0, 1, 0, 2],
        &["alpha", "beta", "gamma"],
        &[true, true, false, true],
        &[Some(1), Some(2), Some(3), None],
    );
    let c2 = make_dict_int_chunk(
        &[2, 1, 0],
        &["gamma", "beta", "alpha"],
        &[true, true, true],
        &[Some(1), Some(2), Some(4)],
    );
    w.consume_vortex_chunk(c1, &session, &mut ctx)?;
    w.consume_vortex_chunk(c2, &session, &mut ctx)?;
    let res = w.finish()?;
    let pushes = res.fixed_batch_pushes;
    let mut keys = BTreeSet::new();
    for p in 0..1_u32 << res.pbits {
        res.visit_partition(&layout.fold.record, p, &mut |s| {
            for r in s.chunks_exact(rw) {
                keys.insert(r[..kw].to_vec());
            }
            Ok(ControlFlow::Continue(()))
        })?;
    }
    assert_eq!(keys.len(), 5, "distinct (fp, arg, flags) under collision");
    assert!(pushes[2] >= 5, "dict collision path must batch");
    drop(res);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Builds a [`WorkerPartitions`] holding either one resident-only record or
/// one spill-only record at `part`, or an empty worker when `rec` is `None`.
fn make_worker_partitions(
    desc: &crate::engine::RecordDesc,
    pbits: u8,
    pool: &Arc<dyn MemoryPool>,
    part: u32,
    rec: Option<&[u64]>,
    resident_only: bool,
) -> DataFusionResult<WorkerPartitions> {
    use crate::engine::owner::PartitionInput as _;
    use crate::engine::t1::BlockSink as _;

    let num_parts = 1_usize << pbits;
    let rw = desc.words();
    let mut store = BlockStore::new(num_parts, rw, TrackedReservation::new("TestStore", pool))?;
    let depot = RegionDepot::governing(pool);
    let mut buf = Vec::new();
    let mut res = TrackedReservation::new("TestT1", pool);
    let words = 1_usize << 20;
    buf.resize(words, 0);
    res.sync_exact(words * 8)?;
    let plan = T1Plan {
        partition_bits: Some(pbits),
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut buf, desc, plan)?;
    if let Some(r) = rec {
        if resident_only {
            t1.writer(None).push(r, &mut store)?;
            assert_eq!(store.estimated_records(part), 0, "must stay resident-only");
        } else {
            store.flush_block(part, r, 1)?;
        }
    }
    let state = t1.suspend();
    let guard = T1StorageGuard {
        buf,
        res,
        region: depot,
    };
    WorkerPartitions::retain(store, guard, state, desc, &CancellationToken::new())
}

/// Collects every record across `num_parts` partitions of `stores`.
fn collect_store_records(stores: &[BlockStore], num_parts: u32, rw: usize) -> BTreeSet<Vec<u64>> {
    use crate::engine::owner::PartitionInput as _;

    let mut set = BTreeSet::new();
    for s in stores {
        for p in 0..num_parts {
            s.visit_partition(p, &mut |b| {
                set.extend(b.chunks_exact(rw).map(<[u64]>::to_vec));
                Ok(ControlFlow::Continue(()))
            })
            .expect("visit");
        }
    }
    set
}

/// Verifies sparse 2,048-partition skew resplit filters `nonempty_parts` to
/// only populated roots across resident-only and spill-only shards, skips
/// batcher and recovery on empty shards, falls back cleanly to the full
/// directory when the identifier list reservation is refused, and cancels
/// promptly with zero leaked pool bytes.
///
/// # Errors
///
/// Propagates unexpected setup or resplit failures.
///
/// # Panics
///
/// Panics if filtering, empty-shard skipping, fallback parity, cancellation,
/// or pool settlement differs from expected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sparse_2048_resplit_filters_roots_skips_empty_falls_back_and_cancels()
-> DataFusionResult<()> {
    use super::super::merge::{MergeShape, MergeStores, ShardedBlockStores};
    use crate::engine::topk::CancelFlag;

    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int32)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let layout = Arc::new(DistinctEngineLayout::try_new(&spec, None, false)?);
    let desc = &layout.fold.record;
    let (pbits, num_parts) = (11_u8, 2_048_usize);
    let (rw, route) = (desc.words(), desc.route_words.min(desc.key_words));
    let (rec_res, rec_spill) = ([11_u64, 101, 0, 1], [22_u64, 202, 0, 1]);
    let part_res = KeyHash::of(&rec_res[..route]).partition(u32::from(pbits));
    let part_spill = KeyHash::of(&rec_spill[..route]).partition(u32::from(pbits));

    let base_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let stores = Arc::new(MergeStores::Workers(vec![
        make_worker_partitions(desc, pbits, &base_pool, part_res, Some(&rec_res), true)?,
        make_worker_partitions(desc, pbits, &base_pool, part_spill, Some(&rec_spill), false)?,
        make_worker_partitions(desc, pbits, &base_pool, 0, None, false)?,
        make_worker_partitions(desc, pbits, &base_pool, 0, None, false)?,
    ]));
    let all_parts: Vec<u32> = (0..2_048_u32).collect();
    let live_cancel = CancelFlag::new(CancellationToken::new());
    for (owner_id, expect) in [vec![part_res], vec![part_spill], Vec::new(), Vec::new()]
        .iter()
        .enumerate()
    {
        let shard = ShardedBlockStores {
            stores: &stores,
            desc,
            cancel: &live_cancel,
            owner_id,
            owners: 4,
        };
        let mut r = TrackedReservation::new("NonemptyTest", &base_pool);
        assert_eq!(&shard.nonempty_parts(&all_parts, &mut r)?, expect);
    }
    let cancelled_token = CancellationToken::new();
    cancelled_token.cancel();
    let cancelled = CancelFlag::new(cancelled_token);
    let shard0 = ShardedBlockStores {
        stores: &stores,
        desc,
        cancel: &cancelled,
        owner_id: 0,
        owners: 4,
    };
    let mut r_cancel = TrackedReservation::new("CancelFilter", &base_pool);
    assert!(shard0.nonempty_parts(&all_parts, &mut r_cancel).is_err());
    drop(r_cancel);

    let shape = MergeShape {
        pbits,
        num_parts,
        owners: 4,
        est_groups: 4,
        total_rows: 2,
    };
    assert!(
        super::super::merge::resplit_skewed_group_stores(
            Arc::clone(&layout),
            Arc::clone(&stores),
            shape,
            &base_pool,
            &cancelled,
            None,
            None,
        )
        .await
        .is_err()
    );
    assert_sparse_resplit_and_fallback(
        layout,
        stores,
        shape,
        (part_res, part_spill, rw),
        base_pool,
        &live_cancel,
    )
    .await
}

/// Exercises normal sparse resplit (resident-only, spill-only, empty shards)
/// and refused list-reservation fallback to the full 2,048-part directory.
async fn assert_sparse_resplit_and_fallback(
    layout: Arc<DistinctEngineLayout>,
    stores: Arc<super::super::merge::MergeStores>,
    shape: super::super::merge::MergeShape,
    (part_res, part_spill, rw): (u32, u32, usize),
    base_pool: Arc<dyn MemoryPool>,
    live_cancel: &crate::engine::topk::CancelFlag,
) -> DataFusionResult<()> {
    use super::super::merge::{ResplitTrace, resplit_skewed_group_stores};
    use crate::fused::test_support::PeakTrackingPool;

    let (trace, trace_fb): (ResplitTrace, ResplitTrace) = (Arc::default(), Arc::default());
    let out_sparse = resplit_skewed_group_stores(
        Arc::clone(&layout),
        Arc::clone(&stores),
        shape,
        &base_pool,
        live_cancel,
        None,
        Some(Arc::clone(&trace)),
    )
    .await?;
    let mut seen = trace.lock().expect("trace").clone();
    seen.sort_by_key(|e| e.0);
    assert_eq!(
        seen,
        vec![
            (0, false, vec![part_res], true),
            (1, false, vec![part_spill], true),
            (2, false, Vec::new(), false),
            (3, false, Vec::new(), false),
        ]
    );
    let expect_recs = collect_store_records(&out_sparse, 2_048, rw);
    assert_eq!(expect_recs.len(), 2);
    let refuse_pool: Arc<dyn MemoryPool> = Arc::new(
        PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(128 << 20)))
            .with_consumer_cap("DistinctSkewResplitParts", 0),
    );
    let out_fb = resplit_skewed_group_stores(
        layout,
        Arc::clone(&stores),
        shape,
        &refuse_pool,
        live_cancel,
        None,
        Some(Arc::clone(&trace_fb)),
    )
    .await?;
    let fb_seen = trace_fb.lock().expect("trace").clone();
    assert!(fb_seen.iter().all(|e| e.1 && e.2.len() == 2_048 && e.3));
    assert_eq!(collect_store_records(&out_fb, 2_048, rw), expect_recs);
    drop((out_sparse, out_fb, stores));
    assert_eq!((refuse_pool.reserved(), base_pool.reserved()), (0, 0));
    Ok(())
}
